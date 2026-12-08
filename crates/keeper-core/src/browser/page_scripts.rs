//! 纯浏览器侧页面脚本加载器（内置 `include_str!` 默认值，允许 `{data_dir}/page-scripts/<name>` 覆盖）。

use std::path::Path;

use serde_json::Value;

pub const DEFAULT_CHATGPT_URL: &str = "https://chatgpt.com/";
pub const CHATGPT_HEALTH_SCRIPT_NAME: &str = "chatgpt-health.js";
pub const CHATGPT_PROMO_SCRIPT_NAME: &str = "chatgpt-promo.js";
pub const CHATGPT_CHAT_SCRIPT_NAME: &str = "chatgpt-chat.js";
pub const CHATGPT_RELOGIN_SCRIPT_NAME: &str = "chatgpt-relogin.js";
pub const ICLOUD_HME_SCRIPT_NAME: &str = "icloud-hme.js";

const BUILTIN_CHATGPT_HEALTH_JS: &str = include_str!("../../page-scripts/chatgpt-health.js");
const BUILTIN_CHATGPT_PROMO_JS: &str = include_str!("../../page-scripts/chatgpt-promo.js");
const BUILTIN_CHATGPT_CHAT_JS: &str = include_str!("../../page-scripts/chatgpt-chat.js");
const BUILTIN_CHATGPT_RELOGIN_JS: &str = include_str!("../../page-scripts/chatgpt-relogin.js");
const BUILTIN_ICLOUD_HME_JS: &str = include_str!("../../page-scripts/icloud-hme.js");

/// 加载页面脚本源码：若 `{data_dir}/page-scripts/<name>` 存在且非空则优先使用，否则使用编译内置版本。
pub fn load_page_script(data_dir: &Path, name: &str) -> String {
    let override_path = data_dir.join("page-scripts").join(name);
    if let Ok(custom) = std::fs::read_to_string(&override_path) {
        if !custom.trim().is_empty() {
            return custom;
        }
    }
    match name {
        CHATGPT_HEALTH_SCRIPT_NAME => BUILTIN_CHATGPT_HEALTH_JS.to_string(),
        CHATGPT_PROMO_SCRIPT_NAME => BUILTIN_CHATGPT_PROMO_JS.to_string(),
        CHATGPT_CHAT_SCRIPT_NAME => BUILTIN_CHATGPT_CHAT_JS.to_string(),
        CHATGPT_RELOGIN_SCRIPT_NAME => BUILTIN_CHATGPT_RELOGIN_JS.to_string(),
        ICLOUD_HME_SCRIPT_NAME => BUILTIN_ICLOUD_HME_JS.to_string(),
        _ => String::new(),
    }
}

/// 组装 CDP `Runtime.evaluate` 调用表达式：`(<script>)(<args_json>)`。
pub fn build_script_invocation(script_source: &str, args: &Value) -> String {
    let args_json = serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string());
    format!("({})({args_json})", script_source.trim())
}

/// 读取 ChatGPT 目标首页 URL（优先 `{data_dir}/config/selectors.json`，其次 `{resource_root}/config/selectors.json`）。
pub fn read_chatgpt_url(data_dir: &Path, resource_root: &Path) -> String {
    if let Some(parsed) = load_raw_selectors_json(data_dir, resource_root) {
        if let Some(url) = parsed
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            return url.to_string();
        }
    }
    DEFAULT_CHATGPT_URL.to_string()
}

/// 读取原始 `selectors.json`（优先 `{data_dir}/config/selectors.json`，其次 `{resource_root}/config/selectors.json`）。
pub fn load_raw_selectors_json(data_dir: &Path, resource_root: &Path) -> Option<Value> {
    for base in [data_dir, resource_root] {
        let path = base.join("config").join("selectors.json");
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                return Some(parsed);
            }
        }
    }
    None
}
