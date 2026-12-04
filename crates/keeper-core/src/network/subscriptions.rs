//! 代理订阅拉取（`reqwest`）、节点规范化、槽位稳定分配与多订阅合并。
//!
//! 对齐 `src/proxyUtils.js` 与 `src/proxySubscriptions.js`。

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;
use uuid::Uuid;

use crate::error::CoreError;
use crate::network::connection_mode::StoredProxyNode;
use crate::network::yaml_codec::{parse_yaml_to_json, stable_json};

pub const MAX_SUBSCRIPTION_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SUBSCRIPTION_NODES: usize = 10_000;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSubscription {
    pub id: String,
    pub name: String,
    pub url: Option<String>,
    pub link_revision: i32,
    pub updated_at: Option<String>,
    pub attempted_at: Option<String>,
    pub error: Option<String>,
}

/// 解析合法端口（1..=65535），兼容数字或纯数字字符串（例如旧库迁移节点）。
pub fn normalize_proxy_port(value: &Value) -> Option<u16> {
    match value {
        Value::Number(n) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .filter(|&p| p >= 1),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            trimmed.parse::<u16>().ok().filter(|&p| p >= 1)
        }
        _ => None,
    }
}

/// 校验并规范化单条 Clash 节点，确保 `name`/`type`/`server`/`port` 均为合法类型。
pub fn normalize_proxy_node(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let name = obj.get("name").and_then(Value::as_str)?.trim();
    let node_type = obj.get("type").and_then(Value::as_str)?.trim();
    let server = obj.get("server").and_then(Value::as_str)?.trim();
    let port = normalize_proxy_port(obj.get("port")?)?;
    if name.is_empty() || node_type.is_empty() || server.is_empty() {
        return None;
    }
    let mut next = obj.clone();
    next.insert("name".into(), Value::String(name.to_string()));
    next.insert("type".into(), Value::String(node_type.to_string()));
    next.insert("server".into(), Value::String(server.to_string()));
    next.insert("port".into(), Value::Number(port.into()));
    Some(Value::Object(next))
}

/// 兼容旧版单订阅确定性节点 ID（精确复现 JS `(hash * 31 + charCode) >>> 0` + base36）。
pub fn proxy_node_id(name: &str) -> String {
    let mut hash: u32 = 0;
    for unit in name.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(unit as u32);
    }
    format!("px_{}", to_base36(hash))
}

fn to_base36(mut value: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".into();
    }
    let mut buf = Vec::new();
    while value > 0 {
        buf.push(DIGITS[(value % 36) as usize] as char);
        value /= 36;
    }
    buf.into_iter().rev().collect()
}

/// 校验并规范化 HTTP(S) 订阅地址（剥离 fragment、拒绝内嵌账密和控制字符）。
pub fn subscription_url(value: &str) -> Option<String> {
    let text = value.trim();
    if text.is_empty() || text.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let mut url = Url::parse(text).ok()?;
    let scheme = url.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    url.set_fragment(None);
    Some(url.to_string())
}

pub fn subscription_host(value: &str) -> Option<String> {
    let normalized = subscription_url(value)?;
    let url = Url::parse(&normalized).ok()?;
    let host = url.host_str()?;
    match url.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_string()),
    }
}

#[derive(Debug, Clone)]
pub struct FetchSubscriptionTextResult {
    pub ok: bool,
    pub status: u16,
    pub text: String,
}

/// 使用 `reqwest` 拉取订阅文本（支持显式 HTTP(S) 代理、8MB 流式上限与最多 5 次重定向）。
pub async fn fetch_subscription_text(
    target_url: &str,
    proxy_url: Option<&str>,
    timeout: Duration,
) -> Result<FetchSubscriptionTextResult, CoreError> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_secs(15)))
        .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
        .user_agent("clash-verge/mihomo");

    if let Some(proxy) = proxy_url {
        let parsed =
            Url::parse(proxy).map_err(|_| CoreError::validation("订阅拉取代理地址无效"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::validation("订阅拉取代理地址无效"));
        }
        builder = builder.proxy(
            reqwest::Proxy::all(proxy)
                .map_err(|_| CoreError::validation("订阅拉取代理地址无效"))?,
        );
    } else {
        builder = builder.no_proxy();
    }

    let client = builder
        .build()
        .map_err(|e| CoreError::internal(format!("构造订阅 HTTP 客户端失败：{e}")))?;

    let response = client.get(target_url).send().await.map_err(|e| {
        CoreError::proxy_unavailable(format!(
            "无法拉取订阅，请检查网络和链接：{}",
            e.without_url()
        ))
    })?;

    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Ok(FetchSubscriptionTextResult {
            ok: false,
            status,
            text: String::new(),
        });
    }

    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| CoreError::proxy_unavailable("订阅内容过大或下载中断"))?
    {
        if body.len() + chunk.len() > MAX_SUBSCRIPTION_BYTES {
            return Err(CoreError::validation("订阅内容过大或下载中断"));
        }
        body.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&body).trim().to_string();
    Ok(FetchSubscriptionTextResult {
        ok: true,
        status,
        text,
    })
}

#[derive(Debug, Clone)]
pub struct FetchedSubscription {
    pub nodes: Vec<Value>,
    pub skipped: usize,
}

/// 解码可能是 Base64 编码的 Clash YAML 订阅并提取合法 `proxies` 列表。
pub fn parse_subscription_yaml_text(raw_text: &str) -> Result<FetchedSubscription, String> {
    let trimmed = raw_text.trim();
    let decoded_storage: String;
    let yaml_text = if !trimmed.contains("proxies:")
        && trimmed.len() > 40
        && trimmed.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'+' | b'/' | b'=' | b' ' | b'\t' | b'\r' | b'\n')
        }) {
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD
            .decode(&compact)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&compact))
        {
            if let Ok(s) = String::from_utf8(bytes) {
                decoded_storage = s;
                decoded_storage.as_str()
            } else {
                trimmed
            }
        } else {
            trimmed
        }
    } else {
        trimmed
    };

    let doc =
        parse_yaml_to_json(yaml_text).map_err(|_| "订阅内容不是有效的 Clash YAML".to_string())?;
    let list = doc
        .get("proxies")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| "订阅没有可用的 proxies 节点".to_string())?;
    if list.len() > MAX_SUBSCRIPTION_NODES {
        return Err("单条订阅的节点数量超过上限".to_string());
    }
    let mut nodes = Vec::new();
    for item in list {
        if let Some(norm) = normalize_proxy_node(item) {
            nodes.push(norm);
        }
    }
    if nodes.is_empty() {
        return Err("订阅没有有效的代理节点".to_string());
    }
    let serialized =
        serde_json::to_string(&nodes).map_err(|_| "订阅内容不是有效的 Clash YAML".to_string())?;
    if serialized.len() > MAX_SUBSCRIPTION_BYTES {
        return Err("订阅内容过大".to_string());
    }
    Ok(FetchedSubscription {
        skipped: list.len() - nodes.len(),
        nodes,
    })
}

pub async fn fetch_subscription(
    value: &str,
    proxy_url: Option<&str>,
) -> Result<FetchedSubscription, String> {
    let Some(url) = subscription_url(value) else {
        return Err("请输入有效的 HTTP(S) 订阅链接".to_string());
    };
    let resp = fetch_subscription_text(&url, proxy_url, Duration::from_secs(45))
        .await
        .map_err(|err| {
            if err.message.contains("订阅内容过大") {
                "订阅内容过大或下载中断".to_string()
            } else {
                "无法拉取订阅，请检查网络和链接".to_string()
            }
        })?;
    if !resp.ok {
        return Err(format!("订阅拉取失败（HTTP {}）", resp.status));
    }
    parse_subscription_yaml_text(&resp.text)
}

fn connection_key(raw: &Value) -> String {
    let mut obj = raw.as_object().cloned().unwrap_or_default();
    obj.remove("name");
    obj.remove("dialer-proxy");
    stable_json(&Value::Object(obj))
}

#[derive(Debug, Clone)]
pub struct MergedSubscriptionResult {
    pub nodes: Vec<StoredProxyNode>,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub duplicates: usize,
    pub missing: Vec<(String, String)>,
}

/// 多订阅增量合并（双阶段匹配：先按 `(matchName, connectionKey)` 精确匹配，再按唯一 `connectionKey`
/// 追踪改名节点；保留已绑定但消失的节点为 `missing: true` 且不丢失 `id`/`port_slot`/`custom_name`/`direct_outbound`）。
pub fn merge_subscription_nodes(
    source_id: &str,
    incoming: &[Value],
    previous: &[StoredProxyNode],
    referenced: &HashSet<String>,
) -> MergedSubscriptionResult {
    struct Candidate<'a> {
        raw: &'a Value,
        match_name: String,
        conn_key: String,
        named_key: String,
    }

    let mut seen_named = HashSet::new();
    let mut unique: Vec<Candidate<'_>> = Vec::new();
    for raw in incoming {
        let match_name = raw
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let conn_key = connection_key(raw);
        let named_key = serde_json::to_string(&(&match_name, &conn_key)).unwrap_or_default();
        if seen_named.insert(named_key.clone()) {
            unique.push(Candidate {
                raw,
                match_name,
                conn_key,
                named_key,
            });
        }
    }
    let duplicates = incoming.len() - unique.len();

    struct OldEntry<'a> {
        node: &'a StoredProxyNode,
        match_name: String,
        conn_key: String,
        named_key: String,
    }

    let old_entries: Vec<OldEntry<'_>> = previous
        .iter()
        .map(|node| {
            let match_name = node
                .raw
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(node.name.as_str())
                .to_string();
            let mut normalized_raw = node.raw.as_object().cloned().unwrap_or_default();
            normalized_raw.insert("name".into(), Value::String(match_name.clone()));
            let norm = normalize_proxy_node(&Value::Object(normalized_raw))
                .unwrap_or_else(|| Value::Object(Map::new()));
            let conn_key = connection_key(&norm);
            let named_key = serde_json::to_string(&(&match_name, &conn_key)).unwrap_or_default();
            OldEntry {
                node,
                match_name,
                conn_key,
                named_key,
            }
        })
        .collect();

    let mut matched_old_for_new: HashMap<usize, usize> = HashMap::new();
    let mut used_old: HashSet<usize> = HashSet::new();

    // Pass 1: exact named_key; Pass 2: unique conn_key
    for use_named in [true, false] {
        let mut before_index: HashMap<&str, Vec<usize>> = HashMap::new();
        for (old_idx, entry) in old_entries.iter().enumerate() {
            if used_old.contains(&old_idx) {
                continue;
            }
            let key = if use_named {
                entry.named_key.as_str()
            } else {
                entry.conn_key.as_str()
            };
            before_index.entry(key).or_default().push(old_idx);
        }

        let mut after_index: HashMap<&str, Vec<usize>> = HashMap::new();
        for (new_idx, cand) in unique.iter().enumerate() {
            if matched_old_for_new.contains_key(&new_idx) {
                continue;
            }
            let key = if use_named {
                cand.named_key.as_str()
            } else {
                cand.conn_key.as_str()
            };
            after_index.entry(key).or_default().push(new_idx);
        }

        for (key, next_indices) in after_index {
            if next_indices.len() != 1 {
                continue;
            }
            let Some(prior_indices) = before_index.get(key) else {
                continue;
            };
            if prior_indices.len() != 1 {
                continue;
            }
            matched_old_for_new.insert(next_indices[0], prior_indices[0]);
            used_old.insert(prior_indices[0]);
        }
    }

    let mut updated = 0usize;
    let mut nodes = Vec::with_capacity(unique.len());
    for (new_idx, cand) in unique.iter().enumerate() {
        let prior = matched_old_for_new
            .get(&new_idx)
            .map(|&old_idx| &old_entries[old_idx]);
        if let Some(p) = prior {
            if p.node.missing || p.match_name != cand.match_name {
                updated += 1;
            }
        }
        let custom_name = prior
            .and_then(|p| p.node.custom_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let display_name = custom_name
            .clone()
            .unwrap_or_else(|| cand.match_name.clone());
        nodes.push(StoredProxyNode {
            id: prior
                .map(|p| p.node.id.clone())
                .unwrap_or_else(|| format!("px_{}", Uuid::new_v4())),
            sort_order: 0,
            name: display_name,
            custom_name,
            source_id: Some(source_id.to_string()),
            port_slot: prior.and_then(|p| p.node.port_slot),
            raw: cand.raw.clone(),
            enabled: prior.map(|p| p.node.enabled).unwrap_or(true),
            missing: false,
            direct_outbound: prior.map(|p| p.node.direct_outbound).unwrap_or(false),
        });
    }

    let mut missing_nodes = Vec::new();
    let mut unmatched_count = 0usize;
    let mut retained_missing_count = 0usize;
    for (old_idx, entry) in old_entries.iter().enumerate() {
        if used_old.contains(&old_idx) {
            continue;
        }
        unmatched_count += 1;
        if referenced.contains(&entry.node.id) {
            retained_missing_count += 1;
            if !entry.node.missing {
                missing_nodes.push((entry.node.id.clone(), entry.node.name.clone()));
            }
            let mut copy = entry.node.clone();
            copy.missing = true;
            nodes.push(copy);
        }
    }

    MergedSubscriptionResult {
        added: unique.len() - matched_old_for_new.len(),
        updated,
        removed: unmatched_count - retained_missing_count,
        duplicates,
        missing: missing_nodes,
        nodes,
    }
}

/// 兼容旧版单订阅合并（对齐 `mergeProxyNodes`）。
pub fn merge_proxy_nodes(
    raw_nodes: &[Value],
    previous_nodes: &[StoredProxyNode],
    referenced_ids: &HashSet<String>,
) -> Vec<StoredProxyNode> {
    let prev_by_id: HashMap<&str, &StoredProxyNode> =
        previous_nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();

    for candidate in raw_nodes {
        let Some(raw) = normalize_proxy_node(candidate) else {
            continue;
        };
        let raw_name = raw["name"].as_str().unwrap_or("");
        let id = proxy_node_id(raw_name);
        if !seen.insert(id.clone()) {
            continue;
        }
        let old = prev_by_id.get(id.as_str()).copied();
        let custom_name = old
            .and_then(|n| n.custom_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        nodes.push(StoredProxyNode {
            id,
            sort_order: 0,
            name: custom_name.clone().unwrap_or_else(|| raw_name.to_string()),
            custom_name,
            source_id: None,
            port_slot: old.and_then(|n| n.port_slot),
            raw,
            enabled: old.map(|n| n.enabled).unwrap_or(true),
            missing: false,
            direct_outbound: old.map(|n| n.direct_outbound).unwrap_or(false),
        });
    }

    for old in previous_nodes {
        if old.id.starts_with("custom_") {
            nodes.push(old.clone());
        } else if !seen.contains(&old.id) && referenced_ids.contains(&old.id) {
            let mut copy = old.clone();
            copy.missing = true;
            nodes.push(copy);
        }
    }
    nodes
}

/// 为尚未分配 `port_slot` 的节点按最低空闲槽位补齐，保证已有节点端口永不偏移。
pub fn allocate_proxy_slots(mut nodes: Vec<StoredProxyNode>) -> Vec<StoredProxyNode> {
    let mut occupied: HashSet<u32> = nodes.iter().filter_map(|n| n.port_slot).collect();
    let mut slot = 0u32;
    for node in &mut nodes {
        if node.port_slot.is_some() {
            continue;
        }
        while occupied.contains(&slot) {
            slot += 1;
        }
        node.port_slot = Some(slot);
        occupied.insert(slot);
        slot += 1;
    }
    nodes
}

pub fn select_runtime_proxy_nodes<'a>(
    nodes: &'a [StoredProxyNode],
    referenced: &HashSet<String>,
) -> Vec<&'a StoredProxyNode> {
    nodes
        .iter()
        .filter(|n| referenced.contains(&n.id) && n.enabled && !n.missing)
        .collect()
}

/// 按节点顺序稳定分配本地监听端口，自动跳过 `reserved_ports`（如控制口）。
pub fn assign_stable_ports(
    node_ids: &[&str],
    base_port: u16,
    reserved_ports: &[u16],
) -> Result<HashMap<String, u16>, CoreError> {
    let reserved: HashSet<u16> = reserved_ports.iter().copied().collect();
    let mut ports = HashMap::with_capacity(node_ids.len());
    let mut port = base_port as u32;
    for &id in node_ids {
        while reserved.contains(&(port as u16)) && port <= 65535 {
            port += 1;
        }
        if port > 65535 {
            return Err(CoreError::validation("代理节点过多，本地监听端口已用尽"));
        }
        ports.insert(id.to_string(), port as u16);
        port += 1;
    }
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_subscription_nodes_preserving_identity_custom_name_and_missing_bindings() {
        let old_raw =
            json!({"name": "香港 01", "type": "http", "server": "a.example.test", "port": 1234});
        let first = merge_subscription_nodes(
            "sub-1",
            std::slice::from_ref(&old_raw),
            &[],
            &HashSet::new(),
        );
        assert_eq!(first.added, 1);
        let mut prev = allocate_proxy_slots(first.nodes);
        prev[0].custom_name = Some("主力香港".into());
        prev[0].name = "主力香港".into();
        prev[0].direct_outbound = true;
        let saved_id = prev[0].id.clone();

        // 上游改名但连接不变：保留 id / port_slot / custom_name / direct_outbound
        let renamed_raw =
            json!({"name": "香港 02", "type": "http", "server": "a.example.test", "port": 1234});
        let second = merge_subscription_nodes("sub-1", &[renamed_raw], &prev, &HashSet::new());
        assert_eq!(second.updated, 1);
        assert_eq!(second.nodes[0].id, saved_id);
        assert_eq!(second.nodes[0].name, "主力香港");
        assert_eq!(second.nodes[0].port_slot, Some(0));
        assert!(second.nodes[0].direct_outbound);

        // 节点消失但被分组引用：保留并标记 missing
        let other_raw =
            json!({"name": "日本 01", "type": "http", "server": "jp.example.test", "port": 1234});
        let refs = HashSet::from([saved_id.clone()]);
        let third = merge_subscription_nodes("sub-1", &[other_raw], &second.nodes, &refs);
        assert_eq!(third.missing.len(), 1);
        let kept = third.nodes.iter().find(|n| n.id == saved_id).unwrap();
        assert!(kept.missing);
    }

    #[test]
    fn proxy_node_id_matches_legacy_js_hash() {
        // JS: proxyNodeId("HK") -> hash = (0*31 + 72)*31 + 75 = 2307 -> base36 = "1s3"
        assert_eq!(proxy_node_id("HK"), "px_1s3");
    }

    #[test]
    fn parses_base64_encoded_subscription_yaml() {
        let yaml =
            "proxies:\n  - name: N1\n    type: http\n    server: 198.51.100.1\n    port: 8080\n";
        let b64 = base64::engine::general_purpose::STANDARD.encode(yaml);
        let parsed = parse_subscription_yaml_text(&b64).unwrap();
        assert_eq!(parsed.nodes.len(), 1);
        assert_eq!(parsed.nodes[0]["name"], "N1");

        // 省略末尾 `=` 填充的 Base64 订阅同样应正常解码
        let b64_no_pad = base64::engine::general_purpose::STANDARD_NO_PAD.encode(yaml);
        assert!(!b64_no_pad.ends_with('='));
        let parsed_no_pad = parse_subscription_yaml_text(&b64_no_pad).unwrap();
        assert_eq!(parsed_no_pad.nodes.len(), 1);
        assert_eq!(parsed_no_pad.nodes[0]["name"], "N1");
    }

    #[tokio::test]
    async fn fetch_subscription_text_redacts_secret_url_from_transport_errors() {
        // 绑定后立即释放得到关闭的回环端口，触发连接拒绝错误
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let secret = "SECRET_SUB_TOKEN_987654";
        let url = format!("http://127.0.0.1:{closed_port}/sub/{secret}?token={secret}");
        let err = fetch_subscription_text(&url, None, Duration::from_secs(3))
            .await
            .unwrap_err();
        assert!(
            !err.message.contains(secret),
            "subscription error leaked URL secret: {}",
            err.message
        );
    }
}
