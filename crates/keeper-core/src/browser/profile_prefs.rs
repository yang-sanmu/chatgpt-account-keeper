//! Chrome / Edge Profile 偏好配置写入（WebRTC 防直连 UDP 泄漏）。

use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::CoreError;

pub const WEBRTC_IP_HANDLING_POLICY: &str = "disable_non_proxied_udp";

/// 确保 Profile `Default/Preferences` 启用 `webrtc.ip_handling_policy = "disable_non_proxied_udp"`。
/// 采用同目录临时文件 + 原子替换；若已有 Preferences 文件损坏则保留原文件不做覆盖。
pub fn apply_webrtc_profile_policy(user_data_dir: &Path) -> Result<(), CoreError> {
    let default_dir = user_data_dir.join("Default");
    let prefs_path = default_dir.join("Preferences");

    let mut root: Map<String, Value> = if prefs_path.exists() {
        let raw = fs::read_to_string(&prefs_path)
            .map_err(|e| CoreError::internal(format!("读取 Profile Preferences 失败：{e}")))?;
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            _ => return Ok(()),
        }
    } else {
        fs::create_dir_all(&default_dir)
            .map_err(|e| CoreError::internal(format!("创建 Profile Default 目录失败：{e}")))?;
        Map::new()
    };

    let already_applied = root
        .get("webrtc")
        .and_then(Value::as_object)
        .and_then(|w| w.get("ip_handling_policy"))
        .and_then(Value::as_str)
        == Some(WEBRTC_IP_HANDLING_POLICY);
    if already_applied {
        return Ok(());
    }

    let webrtc_obj = match root.get_mut("webrtc") {
        Some(Value::Object(map)) => map,
        _ => {
            root.insert("webrtc".into(), json!({}));
            root.get_mut("webrtc")
                .and_then(Value::as_object_mut)
                .unwrap()
        }
    };
    webrtc_obj.insert(
        "ip_handling_policy".into(),
        Value::String(WEBRTC_IP_HANDLING_POLICY.into()),
    );

    let serialized = serde_json::to_string(&Value::Object(root))
        .map_err(|e| CoreError::internal(format!("序列化 Preferences 失败：{e}")))?;
    let tmp_path = default_dir.join(format!("Preferences.tmp.{}", Uuid::new_v4().simple()));
    fs::write(&tmp_path, serialized)
        .map_err(|e| CoreError::internal(format!("写入临时 Preferences 失败：{e}")))?;

    if let Err(err) = replace_file(&tmp_path, &prefs_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::internal(format!(
            "更新 Profile Preferences 失败：{err}"
        )));
    }
    Ok(())
}

fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            #[cfg(windows)]
            {
                let _ = fs::remove_file(dst);
                fs::rename(src, dst)
            }
            #[cfg(not(windows))]
            {
                fs::rename(src, dst)
            }
        }
    }
}
