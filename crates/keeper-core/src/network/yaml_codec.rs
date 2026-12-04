//! 基于 `yaml-rust2` 的 YAML 解析、生成与确定性规范化 JSON 工具。
//!
//! 严禁使用已归档的 `serde_yml`（RUSTSEC-2025-0068），全量采用活跃维护的 `yaml-rust2`。

use std::collections::HashMap;

use serde_json::{Map, Number, Value};
use yaml_rust2::{
    parser::{Event, Parser},
    yaml::Hash as YamlHash,
    Yaml, YamlEmitter, YamlLoader,
};

use crate::error::CoreError;

const MAX_YAML_DEPTH: usize = 32;
const MAX_YAML_NODES: usize = 250_000;
const MAX_YAML_EXPANDED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
struct AnchorStats {
    nodes: usize,
    bytes: usize,
    depth: usize,
}

struct ContainerFrame {
    anchor_id: usize,
    nodes: usize,
    bytes: usize,
    max_sub_depth: usize,
}

/// 在 `YamlLoader` 克隆展开别名之前按事件流校验深度、展开节点数与标量字节规模，防止小体积别名炸弹耗尽内存。
fn validate_yaml_limits(text: &str) -> Result<(), CoreError> {
    let mut parser = Parser::new_from_str(text);
    let mut stack: Vec<ContainerFrame> = Vec::new();
    let mut anchors: HashMap<usize, AnchorStats> = HashMap::new();
    let mut total_nodes: usize = 0;
    let mut total_bytes: usize = 0;

    loop {
        let (event, _) = parser
            .next_token()
            .map_err(|err| CoreError::validation(format!("YAML 语法无效：{err}")))?;
        match event {
            Event::StreamEnd => break,
            Event::Nothing | Event::StreamStart | Event::DocumentEnd => {}
            Event::DocumentStart => {
                anchors.clear();
            }
            Event::Scalar(value, _, anchor_id, _) => {
                let bytes = value.len();
                total_nodes = total_nodes.saturating_add(1);
                total_bytes = total_bytes.saturating_add(bytes);
                if total_nodes > MAX_YAML_NODES {
                    return Err(CoreError::validation("YAML 节点规模超过上限"));
                }
                if total_bytes > MAX_YAML_EXPANDED_BYTES {
                    return Err(CoreError::validation("YAML 展开内容超过上限"));
                }
                if anchor_id > 0 {
                    anchors.insert(
                        anchor_id,
                        AnchorStats {
                            nodes: 1,
                            bytes,
                            depth: 0,
                        },
                    );
                }
                if let Some(parent) = stack.last_mut() {
                    parent.nodes = parent.nodes.saturating_add(1);
                    parent.bytes = parent.bytes.saturating_add(bytes);
                }
            }
            Event::SequenceStart(anchor_id, _) | Event::MappingStart(anchor_id, _) => {
                if stack.len() + 1 > MAX_YAML_DEPTH {
                    return Err(CoreError::validation("YAML 嵌套层级超过上限"));
                }
                total_nodes = total_nodes.saturating_add(1);
                if total_nodes > MAX_YAML_NODES {
                    return Err(CoreError::validation("YAML 节点规模超过上限"));
                }
                stack.push(ContainerFrame {
                    anchor_id,
                    nodes: 1,
                    bytes: 0,
                    max_sub_depth: 0,
                });
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some(frame) = stack.pop() {
                    let stats = AnchorStats {
                        nodes: frame.nodes,
                        bytes: frame.bytes,
                        depth: frame.max_sub_depth.saturating_add(1),
                    };
                    if frame.anchor_id > 0 {
                        anchors.insert(frame.anchor_id, stats);
                    }
                    if let Some(parent) = stack.last_mut() {
                        parent.nodes = parent.nodes.saturating_add(stats.nodes);
                        parent.bytes = parent.bytes.saturating_add(stats.bytes);
                        parent.max_sub_depth = parent.max_sub_depth.max(stats.depth);
                    }
                }
            }
            Event::Alias(anchor_id) => {
                let Some(&stats) = anchors.get(&anchor_id) else {
                    return Err(CoreError::validation("YAML 包含未解析或循环引用"));
                };
                if stack.len().saturating_add(stats.depth) > MAX_YAML_DEPTH {
                    return Err(CoreError::validation("YAML 嵌套层级超过上限"));
                }
                total_nodes = total_nodes.saturating_add(stats.nodes);
                total_bytes = total_bytes.saturating_add(stats.bytes);
                if total_nodes > MAX_YAML_NODES {
                    return Err(CoreError::validation("YAML 节点规模超过上限"));
                }
                if total_bytes > MAX_YAML_EXPANDED_BYTES {
                    return Err(CoreError::validation("YAML 展开内容超过上限"));
                }
                if let Some(parent) = stack.last_mut() {
                    parent.nodes = parent.nodes.saturating_add(stats.nodes);
                    parent.bytes = parent.bytes.saturating_add(stats.bytes);
                    parent.max_sub_depth = parent.max_sub_depth.max(stats.depth);
                }
            }
        }
    }
    Ok(())
}

/// 将 YAML 文本解析为 `serde_json::Value`（默认取首文档；支持别名展开前流式规模与深度防护）。
pub fn parse_yaml_to_json(text: &str) -> Result<Value, CoreError> {
    validate_yaml_limits(text)?;
    let docs = YamlLoader::load_from_str(text)
        .map_err(|err| CoreError::validation(format!("YAML 语法无效：{err}")))?;
    let Some(doc) = docs.into_iter().next() else {
        return Ok(Value::Null);
    };
    let mut visited = 0usize;
    yaml_to_json(&doc, 0, &mut visited)
}

/// 将 `serde_json::Value` 通过 `yaml-rust2` 序列化为 YAML 文本（去除首行 `---` 文档头）。
pub fn emit_json_as_yaml(value: &Value) -> Result<String, CoreError> {
    let yaml = json_to_yaml(value, 0)?;
    let mut out = String::new();
    let mut emitter = YamlEmitter::new(&mut out);
    emitter
        .dump(&yaml)
        .map_err(|err| CoreError::internal(format!("生成 YAML 失败：{err}")))?;
    let cleaned = out
        .strip_prefix("---\r\n")
        .or_else(|| out.strip_prefix("---\n"))
        .unwrap_or(&out);
    Ok(cleaned.to_string())
}

fn yaml_to_json(node: &Yaml, depth: usize, visited: &mut usize) -> Result<Value, CoreError> {
    if depth > MAX_YAML_DEPTH {
        return Err(CoreError::validation("YAML 嵌套层级超过上限"));
    }
    *visited += 1;
    if *visited > MAX_YAML_NODES {
        return Err(CoreError::validation("YAML 节点规模超过上限"));
    }
    match node {
        Yaml::Null | Yaml::BadValue => Ok(Value::Null),
        Yaml::Boolean(b) => Ok(Value::Bool(*b)),
        Yaml::Integer(i) => Ok(Value::Number((*i).into())),
        Yaml::Real(s) => {
            if let Ok(f) = s.parse::<f64>() {
                if let Some(n) = Number::from_f64(f) {
                    return Ok(Value::Number(n));
                }
            }
            Ok(Value::String(s.clone()))
        }
        Yaml::String(s) => Ok(Value::String(s.clone())),
        Yaml::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(yaml_to_json(item, depth + 1, visited)?);
            }
            Ok(Value::Array(out))
        }
        Yaml::Hash(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let key = yaml_key_to_string(k)?;
                out.insert(key, yaml_to_json(v, depth + 1, visited)?);
            }
            Ok(Value::Object(out))
        }
        Yaml::Alias(_) => Err(CoreError::validation("YAML 包含未解析或循环引用")),
    }
}

fn yaml_key_to_string(key: &Yaml) -> Result<String, CoreError> {
    match key {
        Yaml::String(s) => Ok(s.clone()),
        Yaml::Integer(i) => Ok(i.to_string()),
        Yaml::Boolean(b) => Ok(b.to_string()),
        Yaml::Real(s) => Ok(s.clone()),
        Yaml::Null => Ok("null".to_string()),
        _ => Err(CoreError::validation("YAML 映射键必须为标量值")),
    }
}

fn json_to_yaml(value: &Value, depth: usize) -> Result<Yaml, CoreError> {
    if depth > MAX_YAML_DEPTH {
        return Err(CoreError::validation("配置嵌套层级超过上限"));
    }
    match value {
        Value::Null => Ok(Yaml::Null),
        Value::Bool(b) => Ok(Yaml::Boolean(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Yaml::Integer(i))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    Ok(Yaml::Integer(i))
                } else {
                    Ok(Yaml::Real(u.to_string()))
                }
            } else {
                Ok(Yaml::Real(n.to_string()))
            }
        }
        Value::String(s) => Ok(Yaml::String(s.clone())),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_yaml(item, depth + 1)?);
            }
            Ok(Yaml::Array(out))
        }
        Value::Object(map) => {
            let mut hash = YamlHash::new();
            for (k, v) in map {
                hash.insert(Yaml::String(k.clone()), json_to_yaml(v, depth + 1)?);
            }
            Ok(Yaml::Hash(hash))
        }
    }
}

/// 递归按字典序排列所有对象键生成规范 JSON，用于节点去重哈希与边车配置指纹（对齐 `stableJson`）。
pub fn stable_json(value: &Value) -> String {
    let mut out = String::new();
    write_stable_json(value, &mut out);
    out
}

fn write_stable_json(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_stable_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()));
                out.push(':');
                write_stable_json(&map[key], out);
            }
            out.push('}');
        }
        other => {
            out.push_str(&serde_json::to_string(other).unwrap_or_else(|_| "null".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_clash_yaml_and_produces_deterministic_stable_json() {
        let cfg = json!({
            "mixed-port": 0,
            "allow-lan": false,
            "mode": "rule",
            "proxies": [
                {
                    "name": "out-px_1",
                    "type": "vless",
                    "server": "198.51.100.10",
                    "port": 443,
                    "tls": true,
                    "reality-opts": {
                        "public-key": "abc123",
                        "short-id": "01234567"
                    }
                }
            ],
            "rules": ["MATCH,DIRECT"]
        });

        let yaml = emit_json_as_yaml(&cfg).unwrap();
        assert!(!yaml.starts_with("---"));
        let reparsed = parse_yaml_to_json(&yaml).unwrap();
        assert_eq!(stable_json(&cfg), stable_json(&reparsed));
    }

    #[test]
    fn stable_json_sorts_nested_keys() {
        let a = json!({"b": 1, "a": {"z": true, "m": "x"}});
        let b = json!({"a": {"m": "x", "z": true}, "b": 1});
        assert_eq!(stable_json(&a), stable_json(&b));
        assert_eq!(stable_json(&a), r#"{"a":{"m":"x","z":true},"b":1}"#);
    }

    #[test]
    fn supports_normal_anchors_and_rejects_alias_bomb_before_expansion() {
        let normal = r#"
defaults: &def
  udp: true
  tls: true
proxies:
  - name: n1
    opts: *def
  - name: n2
    opts: *def
"#;
        let parsed = parse_yaml_to_json(normal).unwrap();
        assert_eq!(parsed["proxies"][0]["opts"]["udp"], json!(true));
        assert_eq!(parsed["proxies"][1]["opts"]["tls"], json!(true));

        let bomb = r#"
a: &a ["lol", "lol", "lol", "lol", "lol", "lol", "lol", "lol", "lol"]
b: &b [*a, *a, *a, *a, *a, *a, *a, *a, *a]
c: &c [*b, *b, *b, *b, *b, *b, *b, *b, *b]
d: &d [*c, *c, *c, *c, *c, *c, *c, *c, *c]
e: &e [*d, *d, *d, *d, *d, *d, *d, *d, *d]
f: &f [*e, *e, *e, *e, *e, *e, *e, *e, *e]
g: &g [*f, *f, *f, *f, *f, *f, *f, *f, *f]
"#;
        let err = parse_yaml_to_json(bomb).unwrap_err();
        assert!(
            err.message.contains("上限"),
            "unexpected error: {}",
            err.message
        );
    }
}
