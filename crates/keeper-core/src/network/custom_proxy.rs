//! 自定义代理批量解析与 Clash YAML / 分享链接配置解析。
//!
//! 对齐 `src/customProxyInput.js`、`src/customProxy.js` 与 `src/customProxyConfig.js`：
//! - 批量格式：`IP:PORT:USER:PWD`、`host:port@user:pass`（兼容 `\@`）、HTTP/HTTPS/SOCKS5 URL、`curl` 命令片段；
//! - 配置格式：完整 Clash YAML / 节点数组 / 单节点 YAML（含自动去公共缩进），以及
//!   `vless://`、`hysteria2://`/`hy2://`、`trojan://`、`vmess://`、`ss://`、`http(s)://`、`socks5(h)://` 分享链接；
//! - 严禁在任何错误信息中回显凭据（UUID / 密码 / 公钥）；自动剥离 `dialer-proxy` / `interface-name` / `routing-mark`。

use base64::Engine;
use percent_encoding::percent_decode_str;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::error::CoreError;
use crate::network::subscriptions::normalize_proxy_port;
use crate::network::yaml_codec::{emit_json_as_yaml, parse_yaml_to_json, stable_json};

const MAX_SIMPLE_INPUT_LEN: usize = 65_536;
const MAX_CONFIG_INPUT_LEN: usize = 262_144;
const MAX_CUSTOM_NODES: usize = 100;
const MAX_SERIALIZED_BYTES: usize = 512 * 1024;
const MAX_SINGLE_YAML_LEN: usize = 32_768;
const MAX_SINGLE_SERIALIZED_BYTES: usize = 65_536;
const STRIPPED_ROUTING_FIELDS: &[&str] = &["dialer-proxy", "interface-name", "routing-mark"];
const SIMPLE_CUSTOM_KEYS: &[&str] = &[
    "name", "type", "server", "port", "tls", "username", "password",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSimpleProxy {
    pub name: String,
    pub protocol: String,
    pub server: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CustomProxyNode {
    pub id: String,
    pub name: String,
    pub raw: Value,
    pub enabled: bool,
    pub missing: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedConfigNode {
    pub name: String,
    pub node_type: String,
    pub server: String,
    pub port: u16,
    pub yaml: String,
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedConfigBatch {
    pub nodes: Vec<ParsedConfigNode>,
    pub skipped: usize,
}

fn invalid_simple() -> CoreError {
    CoreError::validation(
        "代理格式无效：请填写 IP:PORT:USER:PWD、主机:端口@用户名:密码，或带端口的 HTTP/SOCKS5 代理 URL、curl -x 主机:端口 -U \"用户名:密码\"",
    )
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn has_invalid_server_chars(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_whitespace() || matches!(c, '\0' | '/' | '@' | '?' | '#' | '\\'))
}

fn is_valid_protocol_type(t: &str) -> bool {
    let bytes = t.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn validate_node_display_name(
    value: Option<&str>,
    allow_empty: bool,
) -> Result<Option<String>, CoreError> {
    let Some(raw) = value else {
        if allow_empty {
            return Ok(None);
        }
        return Err(CoreError::validation(
            "节点名称须为 1–200 个字符，且不能包含控制字符",
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        if allow_empty {
            return Ok(None);
        }
        return Err(CoreError::validation(
            "节点名称须为 1–200 个字符，且不能包含控制字符",
        ));
    }
    if trimmed.chars().count() > 200 || has_control_chars(trimmed) {
        return Err(CoreError::validation(
            "节点名称须为 1–200 个字符，且不能包含控制字符",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

pub fn custom_node_kind(raw: &Value) -> &'static str {
    let Some(obj) = raw.as_object() else {
        return "yaml";
    };
    let node_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    if node_type != "http" && node_type != "socks5" {
        return "yaml";
    }
    if node_type == "socks5" && obj.get("tls").and_then(Value::as_bool) == Some(true) {
        return "yaml";
    }
    for key in obj.keys() {
        if !SIMPLE_CUSTOM_KEYS.contains(&key.as_str()) {
            return "yaml";
        }
    }
    "simple"
}

fn sha256_hex_20(data: &str) -> String {
    let digest = Sha256::digest(data.as_bytes());
    hex::encode(digest)[..20].to_string()
}

pub fn custom_config_node_id(raw: &Value) -> String {
    let mut fields = raw.as_object().cloned().unwrap_or_default();
    fields.remove("name");
    for key in STRIPPED_ROUTING_FIELDS {
        fields.remove(*key);
    }
    let mut check = fields.clone();
    check.insert("name".into(), Value::String("x".into()));
    if custom_node_kind(&Value::Object(check)) == "simple" {
        let node_type = if fields.get("type").and_then(Value::as_str) == Some("socks5") {
            "socks5"
        } else {
            "http"
        };
        let tls = fields.get("tls").and_then(Value::as_bool).unwrap_or(false);
        let server = fields.get("server").and_then(Value::as_str).unwrap_or("");
        let port = fields
            .get("port")
            .and_then(normalize_proxy_port)
            .unwrap_or(0);
        let username = fields.get("username").and_then(Value::as_str).unwrap_or("");
        let password = fields.get("password").and_then(Value::as_str).unwrap_or("");
        let identity =
            serde_json::to_string(&json!([node_type, server, port, tls, username, password]))
                .unwrap_or_default();
        return format!("custom_{}", sha256_hex_20(&identity));
    }
    format!(
        "custom_{}",
        sha256_hex_20(&stable_json(&Value::Object(fields)))
    )
}

pub fn stringify_custom_node_yaml(raw: &Value) -> String {
    let Some(mut fields) = raw.as_object().cloned() else {
        return String::new();
    };
    fields.remove("name");
    for key in STRIPPED_ROUTING_FIELDS {
        fields.remove(*key);
    }
    emit_json_as_yaml(&Value::Object(fields))
        .unwrap_or_default()
        .trim_end()
        .to_string()
}

// -----------------------------------------------------------------------------
// 简单批量格式解析（customProxyInput.js / customProxy.js）
// -----------------------------------------------------------------------------

fn split_curl_words(text: &str) -> Result<Vec<String>, CoreError> {
    let chars: Vec<char> = text.chars().collect();
    let mut result = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if q == '"' && ch == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '"' | '\\') {
                i += 1;
                word.push(chars[i]);
            } else if ch == q {
                quote = None;
            } else {
                word.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            started = true;
        } else if ch.is_whitespace() {
            if started {
                result.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(ch);
            started = true;
        }
        i += 1;
    }
    if quote.is_some() {
        return Err(invalid_simple());
    }
    if started {
        result.push(word);
    }
    Ok(result)
}

fn is_curl_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    for prefix in ["curl.exe", "curl"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.chars().next().is_some_and(char::is_whitespace) {
                return true;
            }
        }
    }
    false
}

fn has_scheme_prefix(line: &str) -> bool {
    let Some(idx) = line.find("://") else {
        return false;
    };
    let scheme = &line[..idx];
    let bytes = scheme.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

fn is_valid_host_port(endpoint: &str) -> bool {
    if endpoint.starts_with('[') {
        let Some((host, port_str)) = endpoint.rsplit_once(':') else {
            return false;
        };
        host.starts_with('[')
            && host.ends_with(']')
            && host.len() > 2
            && !host.chars().any(char::is_whitespace)
            && !port_str.is_empty()
            && port_str.bytes().all(|b| b.is_ascii_digit())
    } else {
        let Some((host, port_str)) = endpoint.split_once(':') else {
            return false;
        };
        !host.is_empty()
            && !host
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, ':' | '/' | '?' | '#' | '@' | '\\'))
            && !port_str.is_empty()
            && port_str.bytes().all(|b| b.is_ascii_digit())
    }
}

fn match_colon_credentials(line: &str) -> Option<(String, String)> {
    // 匹配 `([ipv6]|host):port:user:password`
    let (host, rest) = if line.starts_with('[') {
        let close = line.find(']')?;
        let host = &line[..=close];
        if host.chars().any(char::is_whitespace) || close <= 1 {
            return None;
        }
        let after = line.get(close + 1..)?;
        let after = after.strip_prefix(':')?;
        (host, after)
    } else {
        let colon = line.find(':')?;
        let host = &line[..colon];
        if host.is_empty()
            || host
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '@' | '\\'))
        {
            return None;
        }
        (host, &line[colon + 1..])
    };

    let (port_str, rest) = rest.split_once(':')?;
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (user, pass) = rest.split_once(':')?;
    if user.is_empty() {
        return None;
    }
    Some((format!("{host}:{port_str}"), format!("{user}:{pass}")))
}

fn extract_explicit_port(raw_url: &str) -> Option<u16> {
    let after_scheme = raw_url.split_once("://").map(|(_, r)| r).unwrap_or(raw_url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, r)| r)
        .unwrap_or(authority);
    let (_, port_str) = host_port.rsplit_once(':')?;
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port_str.parse::<u16>().ok()?;
    (port >= 1).then_some(port)
}

fn strict_percent_decode(raw: &str) -> Result<String, CoreError> {
    // 校验所有 `%` 后均跟合法两位十六进制，对齐 JS `decodeURIComponent` 拒绝 `%ZZ`。
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return Err(invalid_simple());
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    percent_decode_str(raw)
        .decode_utf8()
        .map(|cow| cow.into_owned())
        .map_err(|_| invalid_simple())
}

fn safe_percent_decode(raw: &str) -> String {
    percent_decode_str(raw)
        .decode_utf8()
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| raw.to_string())
}

pub fn parse_custom_proxy_input(
    input: &str,
    selected_protocol: &str,
) -> Result<Vec<ParsedSimpleProxy>, CoreError> {
    if !matches!(selected_protocol, "http" | "https" | "socks5") {
        return Err(invalid_simple());
    }
    if input.len() > MAX_SIMPLE_INPUT_LEN {
        return Err(invalid_simple());
    }
    let lines: Vec<&str> = input
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() || lines.len() > MAX_CUSTOM_NODES {
        return Err(invalid_simple());
    }

    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        out.push(parse_single_simple_line(line, selected_protocol).map_err(|_| invalid_simple())?);
    }
    Ok(out)
}

fn parse_single_simple_line(
    line: &str,
    selected_protocol: &str,
) -> Result<ParsedSimpleProxy, CoreError> {
    let mut address = line.to_string();
    let mut credentials: Option<String> = None;
    let mut scheme: Option<&str> = None;

    if !is_curl_line(line) && !has_scheme_prefix(line) {
        if let Some((addr, creds)) = match_colon_credentials(line) {
            address = addr;
            credentials = Some(creds);
        } else if let Some(sep) = line.find('@') {
            address = line[..sep].trim_end_matches('\\').to_string();
            credentials = Some(line[sep + 1..].to_string());
        }
        if !is_valid_host_port(&address) {
            return Err(invalid_simple());
        }
        scheme = Some(selected_protocol);
    } else if is_curl_line(line) {
        let args = split_curl_words(line)?;
        let mut parsed_addr: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            let arg = &args[i];
            let (flag, inline_val) = if let Some((f, v)) = arg.split_once('=') {
                if matches!(
                    f,
                    "--proxy" | "--proxy-user" | "--socks5" | "--socks5-hostname"
                ) {
                    (f, Some(v.to_string()))
                } else {
                    (arg.as_str(), None)
                }
            } else {
                (arg.as_str(), None)
            };

            if matches!(
                flag,
                "-x" | "--proxy" | "-U" | "--proxy-user" | "--socks5" | "--socks5-hostname"
            ) {
                let value = match inline_val {
                    Some(v) => v,
                    None => {
                        i += 1;
                        args.get(i).cloned().unwrap_or_default()
                    }
                };
                if value.is_empty() {
                    return Err(invalid_simple());
                }
                if matches!(flag, "-U" | "--proxy-user") {
                    credentials = Some(value);
                } else {
                    if parsed_addr.is_some() {
                        return Err(invalid_simple());
                    }
                    parsed_addr = Some(value);
                    if flag.starts_with("--socks5") {
                        scheme = Some("socks5");
                    }
                }
            } else if arg.starts_with('-') {
                return Err(invalid_simple());
            }
            i += 1;
        }
        address = parsed_addr.ok_or_else(invalid_simple)?;
    }

    if !address.contains("://") {
        address = format!("{}://{address}", scheme.unwrap_or(selected_protocol));
    }

    let url = Url::parse(&address).map_err(|_| invalid_simple())?;
    let protocol = url.scheme().to_ascii_lowercase();
    if !matches!(protocol.as_str(), "http" | "https" | "socks5" | "socks5h") {
        return Err(invalid_simple());
    }
    if scheme == Some("socks5") && !protocol.starts_with("socks5") {
        return Err(invalid_simple());
    }
    if url.query().is_some() || (!url.path().is_empty() && url.path() != "/") {
        return Err(invalid_simple());
    }
    let port = extract_explicit_port(&address).ok_or_else(invalid_simple)?;
    let host_str = url.host_str().ok_or_else(invalid_simple)?;
    let server = host_str.trim_matches(['[', ']']).to_string();
    if server.is_empty() {
        return Err(invalid_simple());
    }

    let mut username = strict_percent_decode(url.username())?;
    let mut password = match url.password() {
        Some(p) => strict_percent_decode(p)?,
        None => String::new(),
    };
    if let Some(creds) = credentials {
        let Some((u, p)) = creds.split_once(':') else {
            return Err(invalid_simple());
        };
        if u.is_empty() {
            return Err(invalid_simple());
        }
        username = u.to_string();
        password = p.to_string();
    }
    if !password.is_empty() && username.is_empty() {
        return Err(invalid_simple());
    }

    let node_type = if protocol.starts_with("socks5") {
        "socks5"
    } else {
        "http"
    };
    let tls = protocol == "https";
    let name = match url.fragment() {
        Some(frag) => strict_percent_decode(frag)?.trim().to_string(),
        None => String::new(),
    };
    if name.chars().count() > 200 || has_control_chars(&name) {
        return Err(invalid_simple());
    }

    Ok(ParsedSimpleProxy {
        name,
        protocol: if tls {
            "https".to_string()
        } else {
            node_type.to_string()
        },
        server,
        port,
        username,
        password,
    })
}

pub fn parse_custom_proxies(
    input: &str,
    selected_protocol: &str,
) -> Result<Vec<CustomProxyNode>, CoreError> {
    let parsed = parse_custom_proxy_input(input, selected_protocol)?;
    let mut nodes = Vec::with_capacity(parsed.len());
    for details in parsed {
        let node_type = if details.protocol == "socks5" {
            "socks5"
        } else {
            "http"
        };
        let tls = details.protocol == "https";
        let identity = serde_json::to_string(&json!([
            node_type,
            details.server,
            details.port,
            tls,
            details.username,
            details.password
        ]))
        .unwrap_or_default();
        let suffix = sha256_hex_20(&identity);
        let id = format!("custom_{suffix}");
        let host_display = if details.server.contains(':') {
            format!("[{}]", details.server)
        } else {
            details.server.clone()
        };
        let name = if details.name.is_empty() {
            format!(
                "{} {}:{} · {}",
                node_type.to_ascii_uppercase(),
                host_display,
                details.port,
                &suffix[..6]
            )
        } else {
            details.name.clone()
        };
        if name.chars().count() > 200 {
            return Err(CoreError::validation(
                "代理节点名称过长，请通过 URL 的 #名称 指定最多 200 个字符的名称",
            ));
        }

        let mut raw = Map::new();
        raw.insert("name".into(), Value::String(id.clone()));
        raw.insert("type".into(), Value::String(node_type.into()));
        raw.insert("server".into(), Value::String(details.server));
        raw.insert("port".into(), Value::Number(details.port.into()));
        if tls {
            raw.insert("tls".into(), Value::Bool(true));
        }
        if !details.username.is_empty() {
            raw.insert("username".into(), Value::String(details.username));
            raw.insert("password".into(), Value::String(details.password));
        }
        nodes.push(CustomProxyNode {
            id,
            name,
            raw: Value::Object(raw),
            enabled: true,
            missing: false,
        });
    }
    Ok(nodes)
}

// -----------------------------------------------------------------------------
// Clash YAML 与多协议分享链接解析（customProxyConfig.js）
// -----------------------------------------------------------------------------

fn decode_base64_flexible(input: &str) -> Result<String, CoreError> {
    let cleaned: String = input
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    if cleaned.is_empty()
        || !cleaned
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err(CoreError::validation("分享链接的 Base64 编码无效"));
    }
    let rem = cleaned.len() % 4;
    let padded = if rem == 0 {
        cleaned
    } else {
        format!("{cleaned}{}", "=".repeat(4 - rem))
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .map_err(|_| CoreError::validation("分享链接的 Base64 编码无效"))?;
    String::from_utf8(bytes).map_err(|_| CoreError::validation("分享链接的 Base64 编码无效"))
}

fn decode_fragment(hash: &str) -> String {
    let Some(rest) = hash.strip_prefix('#') else {
        return String::new();
    };
    safe_percent_decode(rest).trim().to_string()
}

fn parse_bool_param(value: Option<&str>) -> Option<bool> {
    let normalized = value?.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn parse_list_param(value: Option<&str>) -> Option<Vec<String>> {
    let raw = value?;
    let items: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    (!items.is_empty()).then_some(items)
}

fn fallback_node_name(node_type: &str, server: &str, port: u16) -> String {
    let host = if server.contains(':') {
        format!("[{server}]")
    } else {
        server.to_string()
    };
    let full = format!("{} {host}:{port}", node_type.to_ascii_uppercase());
    full.chars().take(200).collect()
}

fn query_map(query: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn query_get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn apply_transport_params(
    node: &mut Map<String, Value>,
    network: &str,
    params: &[(String, String)],
) {
    if network.is_empty() || network == "tcp" || network == "raw" {
        return;
    }
    node.insert("network".into(), Value::String(network.to_string()));
    let path = query_get(params, "path")
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let host = query_get(params, "host")
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    match network {
        "ws" => {
            let mut ws_opts = Map::new();
            if !path.is_empty() {
                ws_opts.insert("path".into(), Value::String(path));
            }
            if !host.is_empty() {
                ws_opts.insert("headers".into(), json!({ "Host": host }));
            }
            if !ws_opts.is_empty() {
                node.insert("ws-opts".into(), Value::Object(ws_opts));
            }
        }
        "grpc" => {
            let service_name = query_get(params, "serviceName")
                .or_else(|| query_get(params, "service-name"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(path.as_str())
                .to_string();
            if !service_name.is_empty() {
                node.insert(
                    "grpc-opts".into(),
                    json!({ "grpc-service-name": service_name }),
                );
            }
        }
        "h2" => {
            let mut h2_opts = Map::new();
            if !path.is_empty() {
                h2_opts.insert("path".into(), Value::String(path));
            }
            if !host.is_empty() {
                let hosts = parse_list_param(Some(&host)).unwrap_or_else(|| vec![host]);
                h2_opts.insert("host".into(), json!(hosts));
            }
            if !h2_opts.is_empty() {
                node.insert("h2-opts".into(), Value::Object(h2_opts));
            }
        }
        "httpupgrade" => {
            let mut opts = Map::new();
            if !path.is_empty() {
                opts.insert("path".into(), Value::String(path));
            }
            if !host.is_empty() {
                opts.insert("headers".into(), json!({ "Host": host }));
            }
            if !opts.is_empty() {
                opts.insert("v2ray-http-upgrade".into(), Value::Bool(true));
                node.insert("ws-opts".into(), Value::Object(opts));
            }
        }
        _ => {}
    }
}

struct AuthorityParts {
    user_info: String,
    host_port: String,
    query: String,
    hash: String,
}

fn split_authority_before_query(raw_url: &str, scheme_len: usize) -> Option<AuthorityParts> {
    let after_scheme = raw_url.get(scheme_len..)?;
    let (before_hash, hash) = match after_scheme.find('#') {
        Some(idx) => (&after_scheme[..idx], after_scheme[idx..].to_string()),
        None => (after_scheme, String::new()),
    };
    let (authority_and_path, query) = match before_hash.find('?') {
        Some(idx) => (&before_hash[..idx], before_hash[idx + 1..].to_string()),
        None => (before_hash, String::new()),
    };
    let at_idx = authority_and_path.rfind('@')?;
    if at_idx == 0 {
        return None;
    }
    let user_info = authority_and_path[..at_idx].to_string();
    let host_port_path = &authority_and_path[at_idx + 1..];
    let host_port = host_port_path
        .split_once('/')
        .map(|(h, _)| h)
        .unwrap_or(host_port_path)
        .to_string();
    Some(AuthorityParts {
        user_info,
        host_port,
        query,
        hash,
    })
}

fn parse_host_port(host_port: &str, default_port: Option<u16>) -> Option<(String, u16)> {
    let fake_str = format!("http://{host_port}");
    let parsed = Url::parse(&fake_str).ok()?;
    let server = parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .trim()
        .to_string();
    let port = extract_explicit_port(&fake_str).or(default_port)?;
    if server.is_empty() {
        return None;
    }
    Some((server, port))
}

fn parse_vless_uri(line: &str) -> Result<Value, CoreError> {
    let url = Url::parse(line).map_err(|_| CoreError::validation("VLESS 分享链接格式无效"))?;
    let uuid = safe_percent_decode(url.username()).trim().to_string();
    let server = url
        .host_str()
        .unwrap_or("")
        .trim_matches(['[', ']'])
        .trim()
        .to_string();
    let port = extract_explicit_port(line);
    let Some(port) = port else {
        return Err(CoreError::validation(
            "VLESS 分享链接缺少有效的 UUID、服务器或端口",
        ));
    };
    if uuid.is_empty() || server.is_empty() {
        return Err(CoreError::validation(
            "VLESS 分享链接缺少有效的 UUID、服务器或端口",
        ));
    }

    let params = query_map(url.query().unwrap_or(""));
    let raw_type = query_get(&params, "type")
        .unwrap_or("tcp")
        .trim()
        .to_ascii_lowercase();
    let network = if raw_type == "raw" {
        "tcp".to_string()
    } else {
        raw_type
    };
    let security = query_get(&params, "security")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let frag_name = url
        .fragment()
        .map(|f| safe_percent_decode(f).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_node_name("vless", &server, port));

    let mut node = Map::new();
    node.insert("name".into(), Value::String(frag_name));
    node.insert("type".into(), Value::String("vless".into()));
    node.insert("server".into(), Value::String(server));
    node.insert("port".into(), Value::Number(port.into()));
    node.insert("uuid".into(), Value::String(uuid));
    node.insert("network".into(), Value::String(network.clone()));
    node.insert(
        "udp".into(),
        Value::Bool(parse_bool_param(query_get(&params, "udp")).unwrap_or(true)),
    );

    if let Some(flow) = query_get(&params, "flow")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("flow".into(), Value::String(flow.to_string()));
    }
    if let Some(pe) = query_get(&params, "packetEncoding")
        .or_else(|| query_get(&params, "packet-encoding"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("packet-encoding".into(), Value::String(pe.to_string()));
    }

    if security == "tls" || security == "reality" {
        node.insert("tls".into(), Value::Bool(true));
        if let Some(sni) = query_get(&params, "sni")
            .or_else(|| query_get(&params, "servername"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            node.insert("servername".into(), Value::String(sni.to_string()));
        }
        if let Some(fp) = query_get(&params, "fp")
            .or_else(|| query_get(&params, "client-fingerprint"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            node.insert("client-fingerprint".into(), Value::String(fp.to_string()));
        }
        if let Some(alpn) = parse_list_param(query_get(&params, "alpn")) {
            node.insert("alpn".into(), json!(alpn));
        }
        if let Some(insecure) = parse_bool_param(
            query_get(&params, "allowInsecure").or_else(|| query_get(&params, "insecure")),
        ) {
            node.insert("skip-cert-verify".into(), Value::Bool(insecure));
        }
        if security == "reality" {
            let Some(pbk) = query_get(&params, "pbk")
                .or_else(|| query_get(&params, "public-key"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(CoreError::validation(
                    "VLESS Reality 链接缺少公钥（pbk）参数",
                ));
            };
            let mut reality_opts = Map::new();
            reality_opts.insert("public-key".into(), Value::String(pbk.to_string()));
            if let Some(sid) = query_get(&params, "sid")
                .or_else(|| query_get(&params, "short-id"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                reality_opts.insert("short-id".into(), Value::String(sid.to_string()));
            }
            node.insert("reality-opts".into(), Value::Object(reality_opts));
        }
    }
    apply_transport_params(&mut node, &network, &params);
    Ok(Value::Object(node))
}

fn parse_hysteria2_uri(line: &str) -> Result<Value, CoreError> {
    let normalized = if line.len() >= 6 && line[..6].eq_ignore_ascii_case("hy2://") {
        format!("hysteria2://{}", &line[6..])
    } else {
        line.to_string()
    };
    let parts = split_authority_before_query(&normalized, "hysteria2://".len())
        .ok_or_else(|| CoreError::validation("Hysteria2 分享链接格式无效"))?;
    let password = safe_percent_decode(&parts.user_info).trim().to_string();
    let Some((server, port)) = parse_host_port(&parts.host_port, Some(443)) else {
        return Err(CoreError::validation(
            "Hysteria2 分享链接缺少有效的认证密码、服务器或端口",
        ));
    };
    if password.is_empty() {
        return Err(CoreError::validation(
            "Hysteria2 分享链接缺少有效的认证密码、服务器或端口",
        ));
    }
    let params = query_map(&parts.query);
    let name = {
        let f = decode_fragment(&parts.hash);
        if f.is_empty() {
            fallback_node_name("hysteria2", &server, port)
        } else {
            f
        }
    };
    let mut node = Map::new();
    node.insert("name".into(), Value::String(name));
    node.insert("type".into(), Value::String("hysteria2".into()));
    node.insert("server".into(), Value::String(server));
    node.insert("port".into(), Value::Number(port.into()));
    node.insert("password".into(), Value::String(password));

    if let Some(sni) = query_get(&params, "sni")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("sni".into(), Value::String(sni.to_string()));
    }
    if let Some(alpn) = parse_list_param(query_get(&params, "alpn")) {
        node.insert("alpn".into(), json!(alpn));
    }
    if let Some(insecure) = parse_bool_param(
        query_get(&params, "insecure").or_else(|| query_get(&params, "allowInsecure")),
    ) {
        node.insert("skip-cert-verify".into(), Value::Bool(insecure));
    }
    if let Some(pin) = query_get(&params, "pinSHA256")
        .or_else(|| query_get(&params, "pinsha256"))
        .or_else(|| query_get(&params, "fingerprint"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let stripped = pin
            .strip_prefix("sha256:")
            .or_else(|| pin.strip_prefix("SHA256:"))
            .unwrap_or(pin);
        node.insert(
            "fingerprint".into(),
            Value::String(stripped.replace(':', "").to_ascii_lowercase()),
        );
    }
    if let Some(obfs) = query_get(&params, "obfs")
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
    {
        node.insert("obfs".into(), Value::String(obfs.to_string()));
        if let Some(obfs_pw) = query_get(&params, "obfs-password")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            node.insert("obfs-password".into(), Value::String(obfs_pw.to_string()));
        }
    }
    if let Some(ports) = query_get(&params, "mport")
        .or_else(|| query_get(&params, "ports"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("ports".into(), Value::String(ports.to_string()));
    }
    if let Some(up) = query_get(&params, "up")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("up".into(), Value::String(up.to_string()));
    }
    if let Some(down) = query_get(&params, "down")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("down".into(), Value::String(down.to_string()));
    }
    Ok(Value::Object(node))
}

fn parse_trojan_uri(line: &str) -> Result<Value, CoreError> {
    let parts = split_authority_before_query(line, "trojan://".len())
        .ok_or_else(|| CoreError::validation("Trojan 分享链接格式无效"))?;
    let password = safe_percent_decode(&parts.user_info).trim().to_string();
    let Some((server, port)) = parse_host_port(&parts.host_port, Some(443)) else {
        return Err(CoreError::validation(
            "Trojan 分享链接缺少有效的密码、服务器或端口",
        ));
    };
    if password.is_empty() {
        return Err(CoreError::validation(
            "Trojan 分享链接缺少有效的密码、服务器或端口",
        ));
    }
    let params = query_map(&parts.query);
    let name = {
        let f = decode_fragment(&parts.hash);
        if f.is_empty() {
            fallback_node_name("trojan", &server, port)
        } else {
            f
        }
    };
    let mut node = Map::new();
    node.insert("name".into(), Value::String(name));
    node.insert("type".into(), Value::String("trojan".into()));
    node.insert("server".into(), Value::String(server));
    node.insert("port".into(), Value::Number(port.into()));
    node.insert("password".into(), Value::String(password));
    node.insert(
        "udp".into(),
        Value::Bool(parse_bool_param(query_get(&params, "udp")).unwrap_or(true)),
    );

    if let Some(sni) = query_get(&params, "sni")
        .or_else(|| query_get(&params, "peer"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("sni".into(), Value::String(sni.to_string()));
    }
    if let Some(insecure) = parse_bool_param(
        query_get(&params, "allowInsecure").or_else(|| query_get(&params, "insecure")),
    ) {
        node.insert("skip-cert-verify".into(), Value::Bool(insecure));
    }
    if let Some(fp) = query_get(&params, "fp")
        .or_else(|| query_get(&params, "client-fingerprint"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        node.insert("client-fingerprint".into(), Value::String(fp.to_string()));
    }
    if let Some(alpn) = parse_list_param(query_get(&params, "alpn")) {
        node.insert("alpn".into(), json!(alpn));
    }
    let network = query_get(&params, "type")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    apply_transport_params(&mut node, &network, &params);
    Ok(Value::Object(node))
}

fn parse_vmess_uri(line: &str) -> Result<Value, CoreError> {
    let payload = line["vmess://".len()..]
        .split('#')
        .next()
        .unwrap_or("")
        .trim();
    let decoded = decode_base64_flexible(payload)
        .map_err(|_| CoreError::validation("VMess 分享链接格式无效"))?;
    let json_val: Value = serde_json::from_str(&decoded)
        .map_err(|_| CoreError::validation("VMess 分享链接格式无效"))?;
    let obj = json_val
        .as_object()
        .ok_or_else(|| CoreError::validation("VMess 分享链接格式无效"))?;

    let server = obj
        .get("add")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let port = obj.get("port").and_then(normalize_proxy_port);
    let uuid = obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let Some(port) = port else {
        return Err(CoreError::validation(
            "VMess 分享链接缺少有效的服务器、端口或 UUID",
        ));
    };
    if server.is_empty() || uuid.is_empty() {
        return Err(CoreError::validation(
            "VMess 分享链接缺少有效的服务器、端口或 UUID",
        ));
    }

    let alter_id = obj
        .get("aid")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .filter(|&v| v >= 0)
        .unwrap_or(0);
    let cipher = obj
        .get("scy")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto")
        .to_string();
    let network = obj
        .get("net")
        .and_then(Value::as_str)
        .unwrap_or("tcp")
        .trim()
        .to_ascii_lowercase();
    let name = obj
        .get("ps")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| fallback_node_name("vmess", &server, port));

    let mut node = Map::new();
    node.insert("name".into(), Value::String(name));
    node.insert("type".into(), Value::String("vmess".into()));
    node.insert("server".into(), Value::String(server));
    node.insert("port".into(), Value::Number(port.into()));
    node.insert("uuid".into(), Value::String(uuid));
    node.insert("alterId".into(), Value::Number(alter_id.into()));
    node.insert("cipher".into(), Value::String(cipher));
    node.insert("udp".into(), Value::Bool(true));

    if obj
        .get("tls")
        .and_then(Value::as_str)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("tls"))
    {
        node.insert("tls".into(), Value::Bool(true));
        let sni = obj
            .get("sni")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("host")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(sni) = sni {
            node.insert("servername".into(), Value::String(sni.to_string()));
        }
        if let Some(fp) = obj
            .get("fp")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            node.insert("client-fingerprint".into(), Value::String(fp.to_string()));
        }
        if let Some(alpn) = parse_list_param(obj.get("alpn").and_then(Value::as_str)) {
            node.insert("alpn".into(), json!(alpn));
        }
    }

    let mut params = Vec::new();
    if let Some(p) = obj.get("path").and_then(Value::as_str) {
        params.push(("path".into(), p.to_string()));
    }
    if let Some(h) = obj.get("host").and_then(Value::as_str) {
        params.push(("host".into(), h.to_string()));
    }
    apply_transport_params(&mut node, &network, &params);
    Ok(Value::Object(node))
}

fn parse_shadowsocks_uri(line: &str) -> Result<Value, CoreError> {
    let (without_hash, name_from_hash) = match line.find('#') {
        Some(idx) => (&line[..idx], decode_fragment(&line[idx..])),
        None => (line, String::new()),
    };
    let (before_query, query) = match without_hash.find('?') {
        Some(idx) => (&without_hash[..idx], &without_hash[idx + 1..]),
        None => (without_hash, ""),
    };
    if !query.is_empty() {
        let params = query_map(query);
        if query_get(&params, "plugin").is_some_and(|v| !v.trim().is_empty()) {
            return Err(CoreError::validation(
                "暂不支持解析带 plugin 参数的 Shadowsocks 分享链接，请直接粘贴 Clash YAML 节点配置",
            ));
        }
    }
    let body = before_query["ss://".len()..].trim();
    if body.is_empty() {
        return Err(CoreError::validation("Shadowsocks 分享链接格式无效"));
    }

    let (user_info_decoded, host_port) = if let Some(at_idx) = body.rfind('@') {
        let user_info = &body[..at_idx];
        let hp = &body[at_idx + 1..];
        let decoded = if user_info.contains(':') {
            safe_percent_decode(user_info)
        } else {
            decode_base64_flexible(user_info)?
        };
        (decoded, hp.to_string())
    } else {
        let decoded = decode_base64_flexible(body)?;
        let at_idx = decoded
            .rfind('@')
            .filter(|&idx| idx > 0)
            .ok_or_else(|| CoreError::validation("Shadowsocks 分享链接格式无效"))?;
        (
            decoded[..at_idx].to_string(),
            decoded[at_idx + 1..].to_string(),
        )
    };

    let (cipher_raw, password) = user_info_decoded
        .split_once(':')
        .filter(|(c, _)| !c.is_empty())
        .ok_or_else(|| CoreError::validation("Shadowsocks 分享链接缺少有效的加密方式或密码"))?;
    let cipher = cipher_raw.trim().to_string();
    let (server, port) = parse_host_port(&host_port, None)
        .ok_or_else(|| CoreError::validation("Shadowsocks 分享链接服务器或端口无效"))?;
    if cipher.is_empty() || password.is_empty() || server.is_empty() {
        return Err(CoreError::validation(
            "Shadowsocks 分享链接缺少有效的服务器、端口或认证信息",
        ));
    }

    let name = if name_from_hash.is_empty() {
        fallback_node_name("ss", &server, port)
    } else {
        name_from_hash
    };
    Ok(json!({
        "name": name,
        "type": "ss",
        "server": server,
        "port": port,
        "cipher": cipher,
        "password": password,
        "udp": true,
    }))
}

fn parse_simple_scheme_uri(line: &str) -> Result<Value, CoreError> {
    let mut parsed = parse_custom_proxy_input(line, "http")?;
    let item = parsed.remove(0);
    let node_type = if item.protocol == "socks5" {
        "socks5"
    } else {
        "http"
    };
    let tls = item.protocol == "https";
    let name = if item.name.is_empty() {
        fallback_node_name(&item.protocol, &item.server, item.port)
    } else {
        item.name
    };
    let mut node = Map::new();
    node.insert("name".into(), Value::String(name));
    node.insert("type".into(), Value::String(node_type.into()));
    node.insert("server".into(), Value::String(item.server));
    node.insert("port".into(), Value::Number(item.port.into()));
    if tls {
        node.insert("tls".into(), Value::Bool(true));
    }
    if !item.username.is_empty() {
        node.insert("username".into(), Value::String(item.username));
        node.insert("password".into(), Value::String(item.password));
    }
    Ok(Value::Object(node))
}

fn is_supported_share_uri(line: &str) -> bool {
    let Some((scheme, _)) = line.split_once("://") else {
        return false;
    };
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "vless"
            | "hysteria2"
            | "hy2"
            | "trojan"
            | "vmess"
            | "ss"
            | "http"
            | "https"
            | "socks5"
            | "socks5h"
    )
}

fn parse_share_uri_line(line: &str) -> Result<Value, CoreError> {
    let scheme = line
        .split_once("://")
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();
    match scheme.as_str() {
        "vless" => parse_vless_uri(line),
        "hysteria2" | "hy2" => parse_hysteria2_uri(line),
        "trojan" => parse_trojan_uri(line),
        "vmess" => parse_vmess_uri(line),
        "ss" => parse_shadowsocks_uri(line),
        "http" | "https" | "socks5" | "socks5h" => parse_simple_scheme_uri(line),
        _ => Err(CoreError::validation("不支持的代理链接协议")),
    }
}

fn sanitize_raw_proxy(candidate: &Value, allow_missing_name: bool) -> Option<Value> {
    let obj = candidate.as_object()?;
    let node_type = obj.get("type").and_then(Value::as_str)?.trim();
    let server = obj
        .get("server")
        .and_then(Value::as_str)?
        .trim()
        .trim_matches(['[', ']']);
    let port = obj.get("port").and_then(normalize_proxy_port)?;
    if !is_valid_protocol_type(node_type) || server.is_empty() || has_invalid_server_chars(server) {
        return None;
    }

    let raw_name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let name = if !raw_name.is_empty() {
        raw_name.to_string()
    } else if allow_missing_name {
        fallback_node_name(node_type, server, port)
    } else {
        return None;
    };
    if name.is_empty() || name.chars().count() > 200 || has_control_chars(&name) {
        return None;
    }

    let mut cleaned = obj.clone();
    for field in STRIPPED_ROUTING_FIELDS {
        cleaned.remove(*field);
    }
    cleaned.insert("name".into(), Value::String(name));
    cleaned.insert("type".into(), Value::String(node_type.to_string()));
    cleaned.insert("server".into(), Value::String(server.to_string()));
    cleaned.insert("port".into(), Value::Number(port.into()));
    Some(Value::Object(cleaned))
}

fn strip_blank_boundary_lines(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map(|i| i + 1)
        .unwrap_or(start);
    lines[start..end].join("\n")
}

fn dedent_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|&b| b == b' ').count())
        .min()
        .unwrap_or(0);
    if min_indent == 0 {
        return text.to_string();
    }
    lines
        .into_iter()
        .map(|l| {
            if l.trim().is_empty() {
                ""
            } else {
                &l[min_indent..]
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_yaml_candidates(text: &str) -> Result<Vec<Value>, CoreError> {
    let doc = parse_yaml_to_json(&dedent_lines(text))
        .map_err(|_| CoreError::validation("YAML 格式无效，请检查缩进与语法"))?;
    match doc {
        Value::Array(arr) => Ok(arr),
        Value::Object(ref map) => {
            if let Some(Value::Array(proxies)) = map.get("proxies") {
                Ok(proxies.clone())
            } else if map.get("type").is_some_and(Value::is_string)
                || map.get("server").is_some_and(Value::is_string)
            {
                Ok(vec![doc])
            } else {
                Err(CoreError::validation(
                    "未找到 proxies 列表或单节点配置（需包含 type、server 和 port）",
                ))
            }
        }
        _ => Err(CoreError::validation(
            "未能从内容中解析到有效的 Clash 节点配置",
        )),
    }
}

pub fn parse_custom_config_input(input: &str) -> Result<ParsedConfigBatch, CoreError> {
    let cleaned = strip_blank_boundary_lines(input);
    if cleaned.trim().is_empty() {
        return Err(CoreError::validation("请输入 Clash YAML 或代理分享链接"));
    }
    if cleaned.len() > MAX_CONFIG_INPUT_LEN {
        return Err(CoreError::validation("输入内容过大（上限 256 KB）"));
    }

    let lines: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let looks_like_uri_batch =
        !lines.is_empty() && lines.iter().all(|line| is_supported_share_uri(line));

    let raw_candidates = if looks_like_uri_batch {
        if lines.len() > MAX_CUSTOM_NODES {
            return Err(CoreError::validation(format!(
                "单次最多导入 {MAX_CUSTOM_NODES} 条节点"
            )));
        }
        let mut items = Vec::with_capacity(lines.len());
        for line in lines {
            items.push(parse_share_uri_line(line)?);
        }
        items
    } else {
        let items = parse_yaml_candidates(&cleaned)?;
        if items.is_empty() {
            return Err(CoreError::validation("配置里没有可用的节点"));
        }
        if items.len() > MAX_CUSTOM_NODES {
            return Err(CoreError::validation(format!(
                "单次最多导入 {MAX_CUSTOM_NODES} 条节点"
            )));
        }
        items
    };

    let mut normalized = Vec::new();
    let mut skipped = 0usize;
    for candidate in &raw_candidates {
        if let Some(clean) = sanitize_raw_proxy(candidate, true) {
            normalized.push(clean);
        } else {
            skipped += 1;
        }
    }
    if normalized.is_empty() {
        return Err(CoreError::validation(
            "未识别到有效的代理节点（每个节点须包含合法的 type、server 和 1–65535 端口）",
        ));
    }

    let serialized = serde_json::to_string(&normalized)
        .map_err(|_| CoreError::validation("节点配置包含不受支持的引用结构"))?;
    if serialized.len() > MAX_SERIALIZED_BYTES {
        return Err(CoreError::validation("解析后的节点配置过大，请分批导入"));
    }

    let nodes = normalized
        .into_iter()
        .map(|raw| {
            let name = raw["name"].as_str().unwrap_or("").to_string();
            let node_type = raw["type"].as_str().unwrap_or("").to_string();
            let server = raw["server"].as_str().unwrap_or("").to_string();
            let port = raw["port"].as_u64().unwrap_or(1) as u16;
            let yaml = stringify_custom_node_yaml(&raw);
            ParsedConfigNode {
                name,
                node_type,
                server,
                port,
                yaml,
                raw,
            }
        })
        .collect();

    Ok(ParsedConfigBatch { nodes, skipped })
}

pub fn parse_single_custom_node_yaml(
    yaml_text: &str,
    display_name: &str,
) -> Result<(String, Value), CoreError> {
    let name = validate_node_display_name(Some(display_name), false)?
        .ok_or_else(|| CoreError::validation("节点名称不能为空"))?;
    if yaml_text.trim().is_empty() {
        return Err(CoreError::validation("节点 YAML 配置不能为空"));
    }
    if yaml_text.len() > MAX_SINGLE_YAML_LEN {
        return Err(CoreError::validation("单个节点 YAML 配置过大"));
    }
    let doc = parse_yaml_to_json(&dedent_lines(&strip_blank_boundary_lines(yaml_text)))
        .map_err(|_| CoreError::validation("节点 YAML 语法无效，请检查缩进与字段格式"))?;

    let candidate = match doc {
        Value::Array(mut arr) => {
            if arr.len() != 1 {
                return Err(CoreError::validation("每个条目只能包含 1 个节点配置"));
            }
            arr.remove(0)
        }
        Value::Object(mut map) => {
            if let Some(Value::Array(mut proxies)) = map.remove("proxies") {
                if proxies.len() != 1 {
                    return Err(CoreError::validation("每个条目只能包含 1 个节点配置"));
                }
                proxies.remove(0)
            } else {
                Value::Object(map)
            }
        }
        other => other,
    };

    let mut merged = candidate.as_object().cloned().unwrap_or_default();
    merged.insert("name".into(), Value::String(name.clone()));
    let clean = sanitize_raw_proxy(&Value::Object(merged), false).ok_or_else(|| {
        CoreError::validation("节点配置无效：须包含合法的 type、server 和端口（1–65535）")
    })?;
    let serialized = serde_json::to_string(&clean)
        .map_err(|_| CoreError::validation("节点配置包含不受支持的引用结构"))?;
    if serialized.len() > MAX_SINGLE_SERIALIZED_BYTES {
        return Err(CoreError::validation("单个节点配置过大"));
    }
    Ok((name, clean))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colon_host_first_url_and_curl_formats_match_identities() {
        for protocol in ["http", "socks5"] {
            let nodes = parse_custom_proxies("192.0.2.1:1080:user:p@ss:word/#?", protocol).unwrap();
            assert_eq!(nodes.len(), 1);
            assert_eq!(nodes[0].raw["type"], protocol);
            assert_eq!(nodes[0].raw["server"], "192.0.2.1");
            assert_eq!(nodes[0].raw["username"], "user");
            assert_eq!(nodes[0].raw["password"], "p@ss:word/#?");

            let from_url = parse_custom_proxies(
                &format!("{protocol}://user:p%40ss%3Aword%2F%23%3F@192.0.2.1:1080"),
                "http",
            )
            .unwrap();
            assert_eq!(nodes[0].id, from_url[0].id);
        }

        // IPv6 + 空密码
        assert_eq!(
            parse_custom_proxies("[::1]:1080:user:pass", "http").unwrap()[0].raw["server"],
            "::1"
        );
        assert_eq!(
            parse_custom_proxies("proxy.example.com:80:user:", "http").unwrap()[0].raw["password"],
            ""
        );

        // host:port@user:pass 与 host:port\@user:pass
        for sep in ["@", "\\@"] {
            let n = &parse_custom_proxies(
                &format!("proxy.example.com:3000{sep}user-sid:p@ss:word"),
                "socks5",
            )
            .unwrap()[0];
            assert_eq!(n.raw["type"], "socks5");
            assert_eq!(n.raw["username"], "user-sid");
            assert_eq!(n.raw["password"], "p@ss:word");
        }

        // curl 命令解析（含转义引号、--socks5-hostname）
        let c1 = &parse_custom_proxies(
            r#"curl -x localhost:3000 -U "user:pa\"ss\\word" example.com"#,
            "http",
        )
        .unwrap()[0];
        assert_eq!(c1.raw["password"], r#"pa"ss\word"#);

        let c2 = &parse_custom_proxies(
            "curl.exe --socks5-hostname localhost:1080 --proxy-user='u:p' https://example.com",
            "http",
        )
        .unwrap()[0];
        let u2 = &parse_custom_proxies("socks5h://u:p@localhost:1080", "http").unwrap()[0];
        assert_eq!(c2.id, u2.id);

        // 非法输入原子拒绝且绝不回显密码
        for bad in [
            "",
            "http://u:secret@localhost",
            "http://u:secret@localhost:0",
            "socks5://u:secret@localhost:65536",
            "ftp://u:secret@localhost:21",
            "http://u:secret@localhost:80/path",
            r#"curl -x localhost:80 -U "u:secret"#,
            "curl -x localhost:80 --output secret",
            "http://u:%ZZsecret@localhost:80",
            "http://localhost:80\nbad-secret",
        ] {
            let err = parse_custom_proxies(bad, "http").unwrap_err();
            assert!(!err.message.contains("secret"), "错误回显了密码：{err}");
        }
    }

    #[test]
    fn parses_clash_yaml_and_share_uris_and_strips_routing_overrides() {
        let yaml = r#"
proxies:
  - name: "VPS-VLESS-Reality"
    type: vless
    server: 198.51.100.10
    port: 56702
    uuid: 11111111-2222-3333-4444-555555555555
    network: tcp
    tls: true
    servername: aws.amazon.com
    dialer-proxy: should-be-stripped
    interface-name: eth0
    reality-opts:
      public-key: secret-pbk
      short-id: 0123abcd
"#;
        let batch = parse_custom_config_input(yaml).unwrap();
        assert_eq!(batch.skipped, 0);
        assert_eq!(batch.nodes.len(), 1);
        let n = &batch.nodes[0];
        assert_eq!(n.name, "VPS-VLESS-Reality");
        assert!(n.raw.get("dialer-proxy").is_none());
        assert!(n.raw.get("interface-name").is_none());
        assert_eq!(custom_node_kind(&n.raw), "yaml");

        // 分享链接
        let vmess_b64 = base64::engine::general_purpose::STANDARD.encode(
            r#"{"v":"2","ps":"自建VMess","add":"vmess.example.test","port":"443","id":"aaaa","aid":"0","scy":"auto","net":"ws","host":"cdn.example.test","path":"/ws","tls":"tls","sni":"cdn.example.test"}"#,
        );
        let ss_user = base64::engine::general_purpose::STANDARD.encode("aes-256-gcm:ss-pass");
        let uris = [
            "vless://11111111-2222-3333-4444-555555555555@198.51.100.10:56702?security=reality&sni=aws.amazon.com&fp=chrome&pbk=pubKey123&sid=abcd1234&type=tcp#%E8%87%AA%E5%BB%BA-VLESS".to_string(),
            "hy2://secret/with+slash@198.51.100.10:443?sni=aws.amazon.com&alpn=h3&insecure=0&pinSHA256=AA:BB:CC:DD#%E8%87%AA%E5%BB%BA-Hy2".to_string(),
            "trojan://trojan-pass@trojan.example.test:443?sni=trojan.example.test&type=grpc&serviceName=svc#Trojan".to_string(),
            format!("vmess://{vmess_b64}"),
            format!("ss://{ss_user}@ss.example.test:8388#SS"),
        ]
        .join("\n");
        let parsed = parse_custom_config_input(&uris).unwrap();
        assert_eq!(parsed.nodes.len(), 5);
        assert_eq!(parsed.nodes[0].name, "自建-VLESS");
        assert_eq!(
            parsed.nodes[0].raw["reality-opts"]["public-key"],
            "pubKey123"
        );
        assert_eq!(parsed.nodes[1].raw["password"], "secret/with+slash");
        assert_eq!(parsed.nodes[1].raw["fingerprint"], "aabbccdd");
        assert_eq!(parsed.nodes[2].raw["grpc-opts"]["grpc-service-name"], "svc");
        assert_eq!(parsed.nodes[3].raw["ws-opts"]["path"], "/ws");
        assert_eq!(parsed.nodes[4].raw["cipher"], "aes-256-gcm");

        // Reality 缺 pbk 拒绝且不回显 UUID
        let err =
            parse_custom_config_input("vless://my-secret-uuid@198.51.100.10:443?security=reality")
                .unwrap_err();
        assert!(!err.message.contains("my-secret-uuid"));

        // 单节点缩进 YAML
        let (name, raw) = parse_single_custom_node_yaml(
            "  type: hysteria2\n  server: 198.51.100.10\n  port: 443\n  password: p",
            "单节点",
        )
        .unwrap();
        assert_eq!(name, "单节点");
        assert_eq!(raw["type"], "hysteria2");
    }
}
