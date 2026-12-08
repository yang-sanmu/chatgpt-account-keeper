//! ChatGPT 自动对话引擎：DOM 快照、延迟回显单次提交确认、流式稳定等待、追问提取、轮换选集与历史落盘。
//!
//! 严格对齐 `src/chat.js`、`src/agent.js`、`src/rotation.js` 与 `src/scheduler.js:runOnce`。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::LazyLock;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::browser::health::{
    check_session_on_automation, merge_status_observation, HealthProbeOptions, SESSION_OK,
    SESSION_OUT, SESSION_REAUTH, SESSION_UNKNOWN,
};
use crate::browser::humanize::{
    build_first_prompt, build_followup_prompt, pre_send_pause_ms, random_int, round_pause_ms,
};
use crate::browser::inspection::{should_backfill_plan, status_dto_from_account_view};
use crate::browser::launcher::{AccountLaunchRequest, BrowserLauncher};
use crate::browser::locks::AccountLockRegistry;
use crate::browser::open_page::OpenPageManager;
use crate::browser::page_scripts::{
    build_script_invocation, load_page_script, load_raw_selectors_json, CHATGPT_CHAT_SCRIPT_NAME,
    DEFAULT_CHATGPT_URL,
};
use crate::browser::promo::probe_promo_and_plan_on_automation;
use crate::cdp::{CdpClient, CdpError, WaitUntil};
use crate::dto::{
    AccountView, ConversationSetDto, HistoryEntryDto, HistoryRoundDto, RotationState, SwitchRule,
};
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::mail::PromoCheckOutcome;
use crate::runtime::queue::{QueueExecutionContext, QueueStage};
use crate::storage::repository::{now_iso, KeeperRepository};
use crate::storage::sealing::SealingBox;

pub const REPLY_STORE_LIMIT: usize = 20_000;
const MAX_QUESTION_LEN: usize = 500;
const DEFAULT_POLL_MS: u64 = 500;
const DEFAULT_STABLE_MS: u64 = 3_000;
const DEFAULT_FALLBACK_STABLE_MS: u64 = 5_000;
const DEFAULT_RESPONSE_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_SUBMIT_CONFIRM_MS: u64 = 15_000;
const DEFAULT_SEND_BUTTON_WAIT_MS: u64 = 4_000;
const DEFAULT_COMPOSER_WAIT_MS: u64 = 30_000;
const DEFAULT_DOM_READ_TIMEOUT: Duration = Duration::from_secs(10);

const REQUIRED_SELECTOR_GROUPS: &[&str] =
    &["composer", "sendButton", "stopButton", "assistantMessage"];

const DEFAULT_USER_MESSAGE_SELECTORS: &[&str] = &[
    "[data-message-author-role='user']",
    "[data-turn='user']",
    "[data-content-search-unit-key$=':user']",
    "[data-chatgpt-search-unit-key$=':user']",
    "[data-user-message-bubble]",
];

fn default_login_indicators() -> Vec<String> {
    vec![
        "#prompt-textarea".into(),
        "form[data-chatgpt-composer] [contenteditable='true'][role='textbox']".into(),
        "div[contenteditable='true']".into(),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectorsConfig {
    pub url: String,
    #[serde(default)]
    pub new_chat_url: Option<String>,
    #[serde(default = "default_login_indicators")]
    pub login_indicators: Vec<String>,
    pub composer: Vec<String>,
    pub send_button: Vec<String>,
    pub stop_button: Vec<String>,
    pub assistant_message: Vec<String>,
    #[serde(default)]
    pub user_message: Vec<String>,
    #[serde(default)]
    pub new_chat: Vec<String>,
}

impl Default for SelectorsConfig {
    fn default() -> Self {
        Self {
            url: DEFAULT_CHATGPT_URL.to_string(),
            new_chat_url: None,
            login_indicators: default_login_indicators(),
            composer: vec![
                "#prompt-textarea".into(),
                "div.ProseMirror[contenteditable='true']".into(),
                "div[contenteditable='true'][role='textbox']".into(),
                "textarea[name='prompt-textarea']".into(),
            ],
            send_button: vec![
                "button[data-testid='send-button']".into(),
                "button#composer-submit-button".into(),
                "button[aria-label='Send prompt']".into(),
                "button[aria-label='发送提示']".into(),
                "button[aria-label='发送']".into(),
            ],
            stop_button: vec![
                "button[data-testid='stop-button']".into(),
                "button[aria-label='Stop streaming']".into(),
                "button[aria-label='停止流式传输']".into(),
                "button[aria-label='停止生成']".into(),
            ],
            assistant_message: vec![
                "[data-message-author-role='assistant']".into(),
                "article[data-turn='assistant']".into(),
                "div[data-turn='assistant']".into(),
                "[data-content-search-unit-key$=':assistant']".into(),
                "[data-chatgpt-search-unit-key$=':assistant']".into(),
                "article[data-testid^='conversation-turn-']:has(.markdown)".into(),
            ],
            user_message: DEFAULT_USER_MESSAGE_SELECTORS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            new_chat: vec![
                "a[data-testid='create-new-chat-button']".into(),
                "a[href='/']".into(),
            ],
        }
    }
}

impl SelectorsConfig {
    pub fn load(data_dir: &Path, resource_root: &Path) -> Self {
        let Some(raw) = load_raw_selectors_json(data_dir, resource_root) else {
            return Self::default();
        };
        let fallback = Self::default();
        let read_vec = |key: &str, default: Vec<String>| -> Vec<String> {
            match raw.get(key) {
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        default
                    } else {
                        vec![trimmed.to_string()]
                    }
                }
                Some(Value::Array(arr)) => {
                    let items: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .collect();
                    if items.is_empty() {
                        default
                    } else {
                        items
                    }
                }
                _ => default,
            }
        };
        let url = raw
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .map(ToString::to_string)
            .unwrap_or(fallback.url);
        let new_chat_url = raw
            .get("newChatUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .map(ToString::to_string);
        Self {
            url,
            new_chat_url,
            login_indicators: read_vec("loginIndicators", fallback.login_indicators),
            composer: read_vec("composer", fallback.composer),
            send_button: read_vec("sendButton", fallback.send_button),
            stop_button: read_vec("stopButton", fallback.stop_button),
            assistant_message: read_vec("assistantMessage", fallback.assistant_message),
            user_message: read_vec("userMessage", fallback.user_message),
            new_chat: read_vec("newChat", fallback.new_chat),
        }
    }

    /// 优先使用非空 `newChatUrl`，缺省或空串时回落到 `url`（对齐 `src/scheduler.js:91,224`）。
    pub fn entry_url(&self) -> &str {
        self.new_chat_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(&self.url)
    }

    pub fn to_script_value(&self) -> Value {
        json!({
            "composer": self.composer,
            "sendButton": self.send_button,
            "stopButton": self.stop_button,
            "assistantMessage": self.assistant_message,
            "userMessage": if self.user_message.is_empty() {
                DEFAULT_USER_MESSAGE_SELECTORS.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()
            } else {
                self.user_message.clone()
            },
        })
    }

    pub fn group(&self, name: &str) -> &[String] {
        match name {
            "loginIndicators" => &self.login_indicators,
            "composer" => &self.composer,
            "sendButton" => &self.send_button,
            "stopButton" => &self.stop_button,
            "assistantMessage" => &self.assistant_message,
            "userMessage" => &self.user_message,
            "newChat" => &self.new_chat,
            _ => &[],
        }
    }
}

pub fn validate_selector_config(raw: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(obj) = raw.as_object() else {
        errors.push("selectors.json 顶层必须是对象".into());
        return errors;
    };
    let valid_url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"));
    if !valid_url {
        errors.push("selectors.json 缺少有效的 url 配置".into());
    }
    if let Some(new_chat_val) = obj.get("newChatUrl") {
        if !new_chat_val.is_null() && new_chat_val.as_str() != Some("") {
            let valid_new = new_chat_val
                .as_str()
                .map(str::trim)
                .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"));
            if !valid_new {
                errors.push("selectors.newChatUrl 必须为空或有效的 http(s) URL".into());
            }
        }
    }
    if let Some(login_val) = obj.get("loginIndicators") {
        let valid_login = match login_val {
            Value::String(s) => !s.trim().is_empty(),
            Value::Array(arr) => {
                !arr.is_empty()
                    && arr
                        .iter()
                        .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            }
            _ => false,
        };
        if !valid_login {
            errors.push("selectors.loginIndicators 必须是非空字符串或非空字符串数组".into());
        }
    }
    for key in REQUIRED_SELECTOR_GROUPS {
        match obj.get(*key) {
            Some(Value::String(s)) if !s.trim().is_empty() => {}
            Some(Value::Array(arr))
                if !arr.is_empty()
                    && arr
                        .iter()
                        .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) => {}
            _ => errors.push(format!("selectors.{key} 必须是非空字符串或非空字符串数组")),
        }
    }
    errors
}

#[derive(Debug, Clone)]
pub struct ChatError {
    pub code: &'static str,
    pub message: String,
    pub need_reauth: bool,
}

impl ChatError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            need_reauth: code == "LOGIN_REQUIRED",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotMessage {
    pub id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub after_user: bool,
    #[serde(default)]
    pub streaming: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationSnapshot {
    #[serde(default)]
    pub replies: Vec<SnapshotMessage>,
    #[serde(default)]
    pub users: Vec<SnapshotMessage>,
    #[serde(default)]
    pub assistant_count: usize,
    #[serde(default)]
    pub user_count: usize,
    #[serde(default)]
    pub generating: bool,
    #[serde(default)]
    pub stop_button_matched: Option<String>,
    #[serde(default)]
    pub stop_button_matched_index: Option<i32>,
    #[serde(default)]
    pub composer_text: Option<String>,
    #[serde(default)]
    pub login_required: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SendPromptOptions {
    pub timeout_ms: u64,
    pub stable_ms: u64,
    pub poll_ms: u64,
    pub submit_confirm_timeout_ms: u64,
    pub send_button_wait_ms: u64,
    pub composer_wait_ms: u64,
    pub pre_send_pause_ms: Option<u64>,
}

impl Default for SendPromptOptions {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_RESPONSE_TIMEOUT_MS,
            stable_ms: DEFAULT_STABLE_MS,
            poll_ms: DEFAULT_POLL_MS,
            submit_confirm_timeout_ms: DEFAULT_SUBMIT_CONFIRM_MS,
            send_button_wait_ms: DEFAULT_SEND_BUTTON_WAIT_MS,
            composer_wait_ms: DEFAULT_COMPOSER_WAIT_MS,
            pre_send_pause_ms: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendPromptOutcome {
    pub reply: String,
    pub reply_id: Option<String>,
    pub observed_generating: bool,
    pub observed_stop_button: Option<(String, i32)>,
    pub used_send_button: Option<String>,
    pub used_composer: String,
}

static NEXT_QUESTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?P<open>[【\[])?\s*(?:下一个问题|下一问|next\s+question)\s*[:：]\s*(?P<q>[^\n]*)",
    )
    .unwrap()
});

/// 挖空围栏代码块（` ``` ` / `~~~`）与行内代码（`` `...` `` / `` ``...`` ``），保留换行维持行结构（对齐 `src/chat.js:417`）。
fn strip_code_spans(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;

    // 第一趟：剥离 ``` 或 ~~~ 围栏代码块
    while i < len {
        if (bytes[i] == b'`' && i + 2 < len && bytes[i + 1] == b'`' && bytes[i + 2] == b'`')
            || (bytes[i] == b'~' && i + 2 < len && bytes[i + 1] == b'~' && bytes[i + 2] == b'~')
        {
            let fence = &bytes[i..i + 3];
            out.push_str("   ");
            i += 3;
            while i < len {
                if i + 3 <= len && &bytes[i..i + 3] == fence {
                    out.push_str("   ");
                    i += 3;
                    break;
                }
                let ch = input[i..].chars().next().unwrap();
                if ch == '\n' {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i += ch.len_utf8();
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    // 第二趟：剥离同行内反引号代码片段（支持单/多反引号）
    let mut final_out = String::with_capacity(out.len());
    let ob = out.as_bytes();
    let olen = ob.len();
    let mut j = 0usize;
    while j < olen {
        if ob[j] == b'`' {
            let mut ticks = 0usize;
            while j + ticks < olen && ob[j + ticks] == b'`' {
                ticks += 1;
            }
            let search_start = j + ticks;
            let line_end = out[search_start..]
                .find('\n')
                .map(|off| search_start + off)
                .unwrap_or(olen);
            let mut k = search_start;
            let mut found_close = None;
            while k + ticks <= line_end {
                if ob[k..k + ticks].iter().all(|&b| b == b'`') {
                    let prev_ok = k == search_start || ob[k - 1] != b'`';
                    let next_ok = k + ticks == line_end || ob[k + ticks] != b'`';
                    if prev_ok && next_ok {
                        found_close = Some(k + ticks);
                        break;
                    }
                }
                k += 1;
            }
            if let Some(end) = found_close {
                let char_count = out[j..end].chars().count();
                for _ in 0..char_count {
                    final_out.push(' ');
                }
                j = end;
            } else {
                for _ in 0..ticks {
                    final_out.push('`');
                }
                j += ticks;
            }
        } else {
            let ch = out[j..].chars().next().unwrap();
            final_out.push(ch);
            j += ch.len_utf8();
        }
    }
    final_out
}

fn unwrap_question(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    for _ in 0..4 {
        let before = text.clone();
        // 独立剥离前缀/整行残留的 Markdown 强调符号（如 "**下一个问题：**问题" 或 "**下一个问题：问题**"）
        for marker in ["***", "**", "*", "___", "__", "_"] {
            if let Some(rest) = text.strip_prefix(marker) {
                text = rest.trim().to_string();
                break;
            }
        }
        for marker in ["***", "**", "*", "___", "__", "_"] {
            if let Some(rest) = text.strip_suffix(marker) {
                text = rest.trim().to_string();
                break;
            }
        }
        for (open, close) in [
            ("「", "」"),
            ("『", "』"),
            ("“", "”"),
            ("‘", "’"),
            ("\"", "\""),
            ("'", "'"),
        ] {
            if text.len() >= open.len() + close.len()
                && text.starts_with(open)
                && text.ends_with(close)
            {
                text = text[open.len()..text.len() - close.len()]
                    .trim()
                    .to_string();
            }
        }
        text = text.trim().to_string();
        if text == before {
            break;
        }
    }
    text
}

/// 从模型回复中提取最后一个有效追问（兼容 `下一个问题：` / `下一问：` / `Next question:` / `【下一问：…】`；
/// 忽略代码块与行内代码中的示例前缀，解包外层 Markdown 与成对引号，超长截断至 500 字符；严格对齐 `src/chat.js:462`）。
pub fn extract_next_question(reply: &str) -> Option<String> {
    if reply.trim().is_empty() {
        return None;
    }
    let searchable = strip_code_spans(reply);
    let mut candidate: Option<String> = None;
    for cap in NEXT_QUESTION_RE.captures_iter(&searchable) {
        let Some(raw_q) = cap.name("q").map(|m| m.as_str()) else {
            continue;
        };
        let sliced = match cap.name("open").map(|m| m.as_str()) {
            Some("【") => raw_q.split('】').next().unwrap_or(raw_q),
            Some("[") => raw_q.split(']').next().unwrap_or(raw_q),
            _ => raw_q,
        };
        let question = unwrap_question(sliced);
        if !question.is_empty() {
            candidate = Some(question);
        }
    }
    let text = candidate?;
    if text.chars().count() > MAX_QUESTION_LEN {
        Some(truncate_chars(&text, MAX_QUESTION_LEN).trim().to_string())
    } else {
        Some(text)
    }
}

pub fn normalize_input_text(s: &str) -> String {
    s.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\u{00a0}', " ")
        .trim()
        .to_string()
}

pub async fn eval_chat_script(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<Value, CdpError> {
    let script = load_page_script(data_dir, CHATGPT_CHAT_SCRIPT_NAME);
    let expr = build_script_invocation(&script, args);
    client
        .evaluate(session_id, &expr, false, DEFAULT_DOM_READ_TIMEOUT, cancel)
        .await
}

pub async fn read_conversation_state(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    selectors: &SelectorsConfig,
    latest_only: bool,
    cancel: &CancellationToken,
) -> Result<ConversationSnapshot, CdpError> {
    let raw = eval_chat_script(
        client,
        session_id,
        data_dir,
        &json!({
            "action": "snapshot",
            "selectors": selectors.to_script_value(),
            "latestOnly": latest_only,
        }),
        cancel,
    )
    .await?;
    serde_json::from_value(raw)
        .map_err(|e| CdpError::Transport(format!("解析对话 DOM 快照失败：{e}")))
}

/// 严格对齐 `src/chat.js:sendPrompt`：延迟回显单次提交确认，绝不重复发送。
pub async fn send_prompt(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    selectors: &SelectorsConfig,
    prompt_text: &str,
    options: &SendPromptOptions,
    cancel: &CancellationToken,
) -> Result<SendPromptOutcome, ChatError> {
    if cancel.is_cancelled() {
        return Err(ChatError::new(codes::CANCELLED, "自动对话已取消"));
    }

    // 1. 清理 Memory NUX 弹窗并检查未登录弹窗
    if let Ok(overlays) = eval_chat_script(
        client,
        session_id,
        data_dir,
        &json!({ "action": "detectOverlays" }),
        cancel,
    )
    .await
    {
        if overlays.get("memoryNux").and_then(Value::as_bool) == Some(true) {
            let _ = client
                .press_key(session_id, "Escape", "Escape", 27, 0, None, cancel)
                .await;
            sleep_cancellable(Duration::from_millis(200), cancel).await?;
        }
        if overlays.get("loginModal").and_then(Value::as_bool) == Some(true) {
            return Err(ChatError::new(
                "LOGIN_REQUIRED",
                "检测到登录弹窗，需要重新登录",
            ));
        }
    }

    // 2. 等待输入框可见并聚焦
    let composer_deadline = Instant::now() + Duration::from_millis(options.composer_wait_ms);
    let (used_composer, cx, cy) = loop {
        if cancel.is_cancelled() {
            return Err(ChatError::new(codes::CANCELLED, "自动对话已取消"));
        }
        match eval_chat_script(
            client,
            session_id,
            data_dir,
            &json!({
                "action": "focusComposer",
                "selectors": selectors.composer,
            }),
            cancel,
        )
        .await
        {
            Ok(found) => {
                if found.get("found").and_then(Value::as_bool) == Some(true) {
                    let matched = found
                        .get("matched")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let x = found.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                    let y = found.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                    break (matched, x, y);
                }
            }
            Err(CdpError::Cancelled) => {
                return Err(ChatError::new(codes::CANCELLED, "自动对话已取消"));
            }
            Err(err) if !client.is_connected() || err.is_missing_session() => {
                return Err(ChatError::new(
                    "PAGE_CLOSED",
                    format!("对话页面已关闭：{err}"),
                ));
            }
            Err(_) => {}
        }
        if Instant::now() >= composer_deadline {
            return Err(ChatError::new(
                "COMPOSER_NOT_FOUND",
                "未找到可见的 ChatGPT 对话输入框",
            ));
        }
        sleep_cancellable(Duration::from_millis(250), cancel).await?;
    };

    // 3. 采集发送前基线
    let baseline = read_conversation_state(client, session_id, data_dir, selectors, false, cancel)
        .await
        .map_err(|e| ChatError::new("DOM_READ_FAILED", format!("读取对话基线失败：{e}")))?;
    if baseline.login_required {
        return Err(ChatError::new("LOGIN_REQUIRED", "页面要求登录"));
    }
    if baseline.generating {
        return Err(ChatError::new(
            "CHAT_BUSY",
            "上一轮仍在生成，未发送新的问题",
        ));
    }
    let baseline_url = client
        .current_url(session_id, cancel)
        .await
        .unwrap_or_default();

    // 4. 点击输入框、清空并单次输入内容（兼容多行文本）
    client
        .click_at(session_id, cx, cy, cancel)
        .await
        .map_err(|e| ChatError::new("INPUT_FAILED", format!("点击输入框失败：{e}")))?;
    client
        .select_all_and_delete(session_id, cancel)
        .await
        .map_err(|e| ChatError::new("INPUT_FAILED", format!("清空输入框失败：{e}")))?;
    client
        .insert_multiline_text(session_id, prompt_text, cancel)
        .await
        .map_err(|e| ChatError::new("INPUT_FAILED", format!("写入提示词失败：{e}")))?;

    let pause = options.pre_send_pause_ms.unwrap_or_else(pre_send_pause_ms);
    if pause > 0 {
        sleep_cancellable(Duration::from_millis(pause), cancel).await?;
    }

    // 5. 发送前复核输入框内容，不一致直接拒发（防误发截断/串行文本）
    let readback = eval_chat_script(
        client,
        session_id,
        data_dir,
        &json!({
            "action": "readComposer",
            "selectors": selectors.composer,
        }),
        cancel,
    )
    .await
    .map_err(|e| ChatError::new("DOM_READ_FAILED", format!("复核输入框内容失败：{e}")))?;
    let actual_text = readback
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if normalize_input_text(actual_text) != normalize_input_text(prompt_text) {
        return Err(ChatError::new(
            "COMPOSER_INPUT_MISMATCH",
            "输入框回读内容与待发送提示词不一致，已取消提交",
        ));
    }

    // 6. 单次提交：优先等待并点击可见且可用的发送按钮，否则按一次 Enter
    let send_deadline = Instant::now() + Duration::from_millis(options.send_button_wait_ms);
    let mut used_send_button = None;
    loop {
        if cancel.is_cancelled() {
            return Err(ChatError::new(codes::CANCELLED, "自动对话已取消"));
        }
        if let Ok(found) = eval_chat_script(
            client,
            session_id,
            data_dir,
            &json!({
                "action": "findVisible",
                "selectors": selectors.send_button,
                "requireEnabled": true,
            }),
            cancel,
        )
        .await
        {
            if found.get("found").and_then(Value::as_bool) == Some(true) {
                let sx = found.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                let sy = found.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                let matched = found
                    .get("matched")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                client
                    .click_at(session_id, sx, sy, cancel)
                    .await
                    .map_err(|e| {
                        ChatError::new("SUBMIT_FAILED", format!("点击发送按钮失败：{e}"))
                    })?;
                used_send_button = matched;
                break;
            }
        }
        if Instant::now() >= send_deadline {
            client
                .press_key(session_id, "Enter", "Enter", 13, 0, Some("\r"), cancel)
                .await
                .map_err(|e| ChatError::new("SUBMIT_FAILED", format!("回车发送失败：{e}")))?;
            break;
        }
        sleep_cancellable(Duration::from_millis(120), cancel).await?;
    }

    // 7. 等待提交确认与完整流式回复稳定（期间绝不再重发）
    let waited = wait_for_reply(
        client,
        session_id,
        data_dir,
        selectors,
        &baseline,
        &baseline_url,
        prompt_text,
        options,
        cancel,
    )
    .await?;

    Ok(SendPromptOutcome {
        reply: waited.reply,
        reply_id: waited.reply_id,
        observed_generating: waited.observed_generating,
        observed_stop_button: waited.observed_stop_button,
        used_send_button,
        used_composer,
    })
}

struct WaitReplyResult {
    reply: String,
    reply_id: Option<String>,
    observed_generating: bool,
    observed_stop_button: Option<(String, i32)>,
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_reply(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    selectors: &SelectorsConfig,
    baseline: &ConversationSnapshot,
    baseline_url: &str,
    prompt_text: &str,
    options: &SendPromptOptions,
    cancel: &CancellationToken,
) -> Result<WaitReplyResult, ChatError> {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(options.timeout_ms);
    let submit_deadline = start + Duration::from_millis(options.submit_confirm_timeout_ms);
    let stable_window = Duration::from_millis(options.stable_ms);
    let fallback_stable_window =
        Duration::from_millis(options.stable_ms.max(DEFAULT_FALLBACK_STABLE_MS));
    let poll_interval = Duration::from_millis(options.poll_ms.max(50));

    let norm_prompt = normalize_input_text(prompt_text);
    let base_user_count = baseline.user_count;
    let base_last_user_id = baseline.users.last().and_then(|u| u.id.clone());
    let base_last_user_text = baseline
        .users
        .last()
        .map(|u| normalize_input_text(&u.text))
        .unwrap_or_default();
    let base_assistant_count = baseline.assistant_count;
    let base_last_reply_id = baseline.replies.last().and_then(|r| r.id.clone());
    let base_last_reply_text = baseline
        .replies
        .last()
        .map(|r| r.text.clone())
        .unwrap_or_default();

    let mut submitted = false;
    let mut saw_user_change = false;
    let mut observed_generating = false;
    let mut observed_stop_button: Option<(String, i32)> = None;
    let mut saw_new_reply = false;
    let mut last_text = String::new();
    let mut last_change_at: Option<Instant> = None;

    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err(ChatError::new(codes::CANCELLED, "自动对话已取消"));
        }

        // 导航切换（如 `/` -> `/c/xxx`）期间上下文瞬态销毁属于正常现象，绝不重发
        let snap =
            match read_conversation_state(client, session_id, data_dir, selectors, true, cancel)
                .await
            {
                Ok(s) => s,
                Err(CdpError::Cancelled) => {
                    return Err(ChatError::new(codes::CANCELLED, "自动对话已取消"));
                }
                Err(err) if !client.is_connected() || err.is_missing_session() => {
                    return Err(ChatError::new(
                        "PAGE_CLOSED",
                        format!("对话页面已关闭：{err}"),
                    ));
                }
                Err(_) => {
                    sleep_cancellable(poll_interval, cancel).await?;
                    continue;
                }
            };

        if snap.login_required {
            return Err(ChatError::new("LOGIN_REQUIRED", "对话期间页面要求重新登录"));
        }
        if let Some(ref err_text) = snap.error {
            return Err(ChatError::new(
                "CHAT_PAGE_ERROR",
                format!("ChatGPT 页面报错：{err_text}"),
            ));
        }

        let current_url = client
            .current_url(session_id, cancel)
            .await
            .unwrap_or_default();
        let navigated_to_conversation = current_url != baseline_url && current_url.contains("/c/");

        let latest_user = snap.users.last();
        let user_changed = snap.user_count > base_user_count
            || latest_user.is_some_and(|u| {
                u.id != base_last_user_id
                    || (normalize_input_text(&u.text) == norm_prompt
                        && normalize_input_text(&u.text) != base_last_user_text)
            });

        if user_changed {
            saw_user_change = true;
        }

        let composer_cleared = snap
            .composer_text
            .as_deref()
            .is_some_and(|t| normalize_input_text(t).is_empty());

        let has_current_user_node = latest_user.is_some() && (user_changed || saw_user_change);
        let latest_reply = snap.replies.last();
        // 当前快照已识别本轮用户节点时，先排除位于本轮问题之前的历史回复（after_user == false），避免误记作本轮答案
        let reply_is_new = latest_reply.is_some_and(|r| {
            if has_current_user_node && !r.after_user {
                return false;
            }
            snap.assistant_count > base_assistant_count
                || (r.id.is_some() && r.id != base_last_reply_id)
                || (has_current_user_node && r.after_user)
                || (!r.text.is_empty() && r.text != base_last_reply_text)
        });

        if snap.generating {
            observed_generating = true;
        }
        if observed_stop_button.is_none() {
            if let (Some(sel), Some(idx)) = (
                snap.stop_button_matched.as_ref(),
                snap.stop_button_matched_index,
            ) {
                observed_stop_button = Some((sel.clone(), idx));
            }
        }
        if user_changed
            || composer_cleared
            || snap.generating
            || reply_is_new
            || navigated_to_conversation
        {
            submitted = true;
        }
        if reply_is_new {
            saw_new_reply = true;
        }

        if !submitted && Instant::now() >= submit_deadline {
            return Err(ChatError::new(
                "MESSAGE_NOT_SUBMITTED",
                "发送后未检测到消息提交确认，请检查发送按钮选择器或页面状态",
            ));
        }

        if let Some(reply) = latest_reply.filter(|_| reply_is_new) {
            if reply.text != last_text {
                last_text = reply.text.clone();
                last_change_at = Some(Instant::now());
            }
            let busy = snap.generating || reply.streaming;
            if !busy {
                let required_stable = if observed_generating {
                    stable_window
                } else {
                    fallback_stable_window
                };
                if !reply.text.trim().is_empty() {
                    let settled_since = last_change_at.get_or_insert_with(Instant::now);
                    if settled_since.elapsed() >= required_stable {
                        return Ok(WaitReplyResult {
                            reply: reply.text.trim().to_string(),
                            reply_id: reply.id.clone(),
                            observed_generating,
                            observed_stop_button,
                        });
                    }
                } else if observed_generating {
                    let settled_since = last_change_at.get_or_insert_with(Instant::now);
                    if settled_since.elapsed() >= stable_window {
                        return Err(ChatError::new("REPLY_EMPTY", "模型停止生成后回复内容为空"));
                    }
                }
            } else {
                last_change_at = Some(Instant::now());
            }
        } else if submitted && observed_generating && !snap.generating {
            let settled_since = last_change_at.get_or_insert_with(Instant::now);
            if settled_since.elapsed() >= stable_window {
                return Err(ChatError::new(
                    "REPLY_NOT_FOUND",
                    "消息已提交但未能读取到助手回复节点，请运行选择器自检",
                ));
            }
        }

        sleep_cancellable(poll_interval, cancel).await?;
    }

    if !submitted {
        Err(ChatError::new(
            "MESSAGE_NOT_SUBMITTED",
            "发送后超时未确认消息已提交",
        ))
    } else if !saw_new_reply {
        Err(ChatError::new(
            "REPLY_NOT_FOUND",
            "等待助手回复超时：未找到新回复节点",
        ))
    } else {
        Err(ChatError::new(
            "RESPONSE_TIMEOUT",
            "等待 ChatGPT 回复完成超时",
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunResult {
    pub ok: bool,
    pub set_name: Option<String>,
    pub topic: Option<String>,
    pub rounds: Vec<HistoryRoundDto>,
    pub total_rounds: u32,
    pub target_rounds: u32,
    pub stop_reason: String,
    pub error: Option<String>,
    pub code: Option<String>,
    pub need_reauth: bool,
}

/// 在已打开且登录有效的 ChatGPT 页面上执行多轮自动对话（对齐 `src/agent.js:runAgent`）。
pub async fn run_agent(
    client: &CdpClient,
    session_id: &str,
    data_dir: &Path,
    selectors: &SelectorsConfig,
    topic: &str,
    target_rounds: u32,
    cancel: &CancellationToken,
) -> AgentRunResult {
    let topic_trimmed = topic.trim();
    if topic_trimmed.is_empty() {
        return AgentRunResult {
            ok: false,
            set_name: None,
            topic: None,
            rounds: Vec::new(),
            total_rounds: 0,
            target_rounds,
            stop_reason: "no-topic".into(),
            error: Some("会话集主题为空".into()),
            code: Some(codes::VALIDATION_FAILED.into()),
            need_reauth: false,
        };
    }

    let total_target = target_rounds.max(1);
    let mut rounds: Vec<HistoryRoundDto> = Vec::new();
    let mut next_question: Option<String> = None;

    for idx in 0..total_target {
        if cancel.is_cancelled() {
            return AgentRunResult {
                ok: false,
                set_name: None,
                topic: Some(topic_trimmed.to_string()),
                total_rounds: rounds.len() as u32,
                rounds,
                target_rounds: total_target,
                stop_reason: "cancelled".into(),
                error: Some("自动对话已取消".into()),
                code: Some(codes::CANCELLED.into()),
                need_reauth: false,
            };
        }
        let need_next = idx + 1 < total_target;
        let (display_question, prompt) = if idx == 0 {
            (
                topic_trimmed.to_string(),
                build_first_prompt(topic_trimmed, need_next),
            )
        } else {
            let Some(ref q) = next_question else {
                return AgentRunResult {
                    ok: !rounds.is_empty(),
                    set_name: None,
                    topic: Some(topic_trimmed.to_string()),
                    total_rounds: rounds.len() as u32,
                    rounds,
                    target_rounds: total_target,
                    stop_reason: "no-next-question".into(),
                    error: None,
                    code: None,
                    need_reauth: false,
                };
            };
            (q.clone(), build_followup_prompt(q, need_next))
        };

        match send_prompt(
            client,
            session_id,
            data_dir,
            selectors,
            &prompt,
            &SendPromptOptions::default(),
            cancel,
        )
        .await
        {
            Ok(outcome) => {
                let stored_answer = truncate_chars(&outcome.reply, REPLY_STORE_LIMIT);
                rounds.push(HistoryRoundDto {
                    question: Some(display_question),
                    answer: Some(stored_answer),
                    at: Some(now_iso()),
                });
                if need_next {
                    next_question = extract_next_question(&outcome.reply);
                    if next_question.is_none() {
                        return AgentRunResult {
                            ok: true,
                            set_name: None,
                            topic: Some(topic_trimmed.to_string()),
                            total_rounds: rounds.len() as u32,
                            rounds,
                            target_rounds: total_target,
                            stop_reason: "no-next-question".into(),
                            error: None,
                            code: None,
                            need_reauth: false,
                        };
                    }
                    let pause = round_pause_ms();
                    if sleep_cancellable(Duration::from_millis(pause), cancel)
                        .await
                        .is_err()
                    {
                        return AgentRunResult {
                            ok: false,
                            set_name: None,
                            topic: Some(topic_trimmed.to_string()),
                            total_rounds: rounds.len() as u32,
                            rounds,
                            target_rounds: total_target,
                            stop_reason: "cancelled".into(),
                            error: Some("自动对话已取消".into()),
                            code: Some(codes::CANCELLED.into()),
                            need_reauth: false,
                        };
                    }
                }
            }
            Err(err) => {
                return AgentRunResult {
                    ok: false,
                    set_name: None,
                    topic: Some(topic_trimmed.to_string()),
                    total_rounds: rounds.len() as u32,
                    rounds,
                    target_rounds: total_target,
                    stop_reason: if err.code == codes::CANCELLED {
                        "cancelled".into()
                    } else {
                        "send-failed".into()
                    },
                    error: Some(err.message),
                    code: Some(err.code.to_string()),
                    need_reauth: err.need_reauth,
                };
            }
        }
    }

    AgentRunResult {
        ok: true,
        set_name: None,
        topic: Some(topic_trimmed.to_string()),
        total_rounds: rounds.len() as u32,
        rounds,
        target_rounds: total_target,
        stop_reason: "completed".into(),
        error: None,
        code: None,
        need_reauth: false,
    }
}

/// 按账号轮换策略选择本次会话集（对齐 `src/rotation.js`）。
pub fn select_set_for_account(
    account: &AccountView,
    sets: &BTreeMap<String, ConversationSetDto>,
) -> Option<(String, ConversationSetDto, RotationState)> {
    let mut ordered: Vec<(&String, &ConversationSetDto)> = sets.iter().collect();
    ordered.sort_by_key(|(name, dto)| (dto.sort_order.unwrap_or(i32::MAX), (*name).clone()));
    if ordered.is_empty() {
        return None;
    }

    let mut rot = account.rotation.clone();
    let current_valid = rot
        .current_set
        .as_deref()
        .is_some_and(|name| sets.contains_key(name));
    let need_switch =
        !current_valid || rot.windows_target == 0 || rot.windows_done >= rot.windows_target;

    if need_switch {
        let next_name = match account.switch_rule {
            SwitchRule::Sequential => {
                let idx = rot
                    .current_set
                    .as_deref()
                    .and_then(|cur| ordered.iter().position(|(n, _)| n.as_str() == cur))
                    .map(|i| (i + 1) % ordered.len())
                    .unwrap_or(0);
                ordered[idx].0.clone()
            }
            SwitchRule::Random => {
                let candidates: Vec<&String> = if ordered.len() > 1 {
                    ordered
                        .iter()
                        .filter(|(n, _)| Some(n.as_str()) != rot.current_set.as_deref())
                        .map(|(n, _)| *n)
                        .collect()
                } else {
                    ordered.iter().map(|(n, _)| *n).collect()
                };
                let pick = random_int(0, candidates.len().saturating_sub(1) as u64) as usize;
                candidates[pick].clone()
            }
        };
        let min_w = account.min_windows.max(1);
        let max_w = account.max_windows.max(min_w);
        rot.current_set = Some(next_name);
        rot.windows_done = 0;
        rot.windows_target = random_int(min_w as u64, max_w as u64) as u32;
    }

    let chosen_name = rot.current_set.clone()?;
    let chosen_set = sets.get(&chosen_name)?.clone();
    Some((chosen_name, chosen_set, rot))
}

pub fn commit_window(rot: &RotationState) -> RotationState {
    RotationState {
        current_set: rot.current_set.clone(),
        windows_done: rot.windows_done.saturating_add(1),
        windows_target: rot.windows_target,
    }
}

pub struct RunAccountContext<'a> {
    pub repo: &'a Arc<Mutex<KeeperRepository>>,
    pub sealing: &'a SealingBox,
    pub locks: &'a Arc<AccountLockRegistry>,
    pub launcher: &'a Arc<BrowserLauncher>,
    pub open_pages: &'a Arc<OpenPageManager>,
    pub events_tx: &'a broadcast::Sender<CoreEvent>,
    pub data_dir: &'a Path,
    pub resource_root: &'a Path,
}

pub struct RunAccountOptions<'a> {
    pub already_locked: bool,
    pub purpose: &'static str,
    pub effective_source: String,
    pub history_source: &'static str,
    pub check_promo_override: Option<bool>,
    pub headless_override: Option<bool>,
    pub queue_ctx: Option<&'a QueueExecutionContext>,
}

impl Default for RunAccountOptions<'_> {
    fn default() -> Self {
        Self {
            already_locked: false,
            purpose: "manual-run",
            effective_source: "manual".into(),
            history_source: "manual",
            check_promo_override: None,
            headless_override: None,
            queue_ctx: None,
        }
    }
}

/// 完整单账号立即运行一次自动对话（`accounts.runNow`）。
pub async fn run_account_once(
    ctx: &RunAccountContext<'_>,
    account_id: &str,
    operation_id: Option<String>,
    cancel: &CancellationToken,
) -> Result<Value, CoreError> {
    run_account_once_with_options(
        ctx,
        account_id,
        operation_id,
        RunAccountOptions::default(),
        cancel,
    )
    .await
}

/// 支持统一后台队列调用（外部已持有账号锁、按阶段更新 Operation、同步 BrowserRun 归属）的自动对话入口。
pub async fn run_account_once_with_options(
    ctx: &RunAccountContext<'_>,
    account_id: &str,
    operation_id: Option<String>,
    options: RunAccountOptions<'_>,
    cancel: &CancellationToken,
) -> Result<Value, CoreError> {
    let (account, settings, conversations) = {
        let repo = ctx
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;
        let account = repo
            .get_account(account_id, ctx.sealing)?
            .ok_or_else(|| CoreError::not_found("账号不存在"))?;
        let settings = repo.get_settings()?;
        let conversations = repo.list_conversations()?;
        (account, settings, conversations)
    };

    let _lock_guard = if options.already_locked {
        None
    } else {
        Some(ctx.locks.try_acquire(account_id)?)
    };

    let Some((set_name, set_dto, next_rot)) = select_set_for_account(&account, &conversations)
    else {
        return Err(CoreError::validation(
            "尚未配置任何会话集，请先添加会话主题",
        ));
    };

    let target_rounds = random_int(
        set_dto.min_rounds.max(1) as u64,
        set_dto.max_rounds.max(set_dto.min_rounds.max(1)) as u64,
    ) as u32;
    let check_promo = options
        .check_promo_override
        .unwrap_or(settings.promo_check_enabled);
    let headless = options.headless_override.unwrap_or(settings.headless);

    let pre_acquired_slot = if let Some(qctx) = options.queue_ctx {
        qctx.set_stage(QueueStage::WaitingChrome, Some("等待 Chrome 槽".into()));
        let slot = qctx
            .slots
            .acquire_chrome_slot(false, cancel, Some(account_id.to_string()))
            .await?;
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "自动对话已取消", false));
        }
        qctx.revalidate()?;
        qctx.set_stage(QueueStage::Launching, Some("正在启动 Chrome".into()));
        Some(slot)
    } else {
        None
    };

    let (_, spec) = ctx
        .launcher
        .prepare_account_spec(
            AccountLaunchRequest {
                account_id,
                headless,
                purpose: options.purpose,
                effective_source: Some(options.effective_source.clone()),
                operation_id,
                override_proxy_url: None,
                proxy_bypass: Vec::new(),
            },
            cancel,
        )
        .await?;

    let handle = ctx
        .launcher
        .launch_automation_with_slot(spec, pre_acquired_slot, cancel)
        .await
        .map_err(|(err, _)| err)?;
    let run_id = handle.run_id.clone();
    if let Some(qctx) = options.queue_ctx {
        qctx.attach_browser_run(&run_id);
        qctx.set_stage(QueueStage::Running, Some("正在执行".into()));
    }
    let selectors = SelectorsConfig::load(ctx.data_dir, ctx.resource_root);

    let (health, promo_eval, mut run_result) = async {
        if let Err(err) = handle
            .client
            .navigate_and_wait(
                &handle.primary_session_id,
                selectors.entry_url(),
                WaitUntil::DomContentLoaded,
                Duration::from_secs(45),
                cancel,
            )
            .await
        {
            return (
                None,
                None,
                AgentRunResult {
                    ok: false,
                    set_name: Some(set_name.clone()),
                    topic: Some(set_dto.topic.clone()),
                    rounds: Vec::new(),
                    total_rounds: 0,
                    target_rounds,
                    stop_reason: "navigate-failed".into(),
                    error: Some(format!("打开 ChatGPT 页面失败：{err}")),
                    code: Some(codes::INTERNAL.into()),
                    need_reauth: false,
                },
            );
        }

        let health = check_session_on_automation(
            &handle.client,
            &handle.primary_session_id,
            ctx.data_dir,
            &HealthProbeOptions {
                capture_access_token: true,
                ..HealthProbeOptions::default()
            },
            cancel,
        )
        .await;

        // 仅明确 out / reauth 时跳过发送；临时探测失败（unknown / 503 等）保留 unknown 状态并继续尝试发送
        if health.state != SESSION_OK && health.state != SESSION_UNKNOWN {
            let need_reauth = health.state == SESSION_REAUTH;
            let reason = health
                .detail
                .clone()
                .unwrap_or_else(|| "账号未登录或会话已失效".into());
            return (
                Some(health),
                None,
                AgentRunResult {
                    ok: false,
                    set_name: Some(set_name.clone()),
                    topic: Some(set_dto.topic.clone()),
                    rounds: Vec::new(),
                    total_rounds: 0,
                    target_rounds,
                    stop_reason: "not-logged-in".into(),
                    error: Some(reason),
                    code: Some("LOGIN_REQUIRED".into()),
                    need_reauth,
                },
            );
        }

        // 优惠探测继续限定于已确认登录态（SESSION_OK）
        let promo_eval = if check_promo && health.state == SESSION_OK {
            Some(
                probe_promo_and_plan_on_automation(
                    &handle.client,
                    &handle.primary_session_id,
                    ctx.data_dir,
                    true,
                    cancel,
                )
                .await,
            )
        } else {
            None
        };

        let mut agent_res = run_agent(
            &handle.client,
            &handle.primary_session_id,
            ctx.data_dir,
            &selectors,
            &set_dto.topic,
            target_rounds,
            cancel,
        )
        .await;
        agent_res.set_name = Some(set_name.clone());
        (Some(health), promo_eval, agent_res)
    }
    .await;

    if let Some(qctx) = options.queue_ctx {
        qctx.set_stage(QueueStage::Closing, Some("正在关闭 Chrome".into()));
    }
    let close_reason = if cancel.is_cancelled() {
        "task-cancelled"
    } else {
        "task-complete"
    };
    handle.close(close_reason).await;

    if let Some(closed_run) = ctx.launcher.runs().get(&run_id) {
        if closed_run.state == "close_failed" && run_result.ok {
            run_result.ok = false;
            run_result.error = Some(format!(
                "Chrome 未能确认回收：{}",
                closed_run.close_error.as_deref().unwrap_or("unknown")
            ));
        }
    }

    let finished_at = now_iso();
    let history_entry = HistoryEntryDto {
        time: Some(finished_at.clone()),
        ok: Some(run_result.ok),
        set_name: run_result.set_name.clone(),
        topic: run_result.topic.clone(),
        total_rounds: run_result.total_rounds,
        target_rounds: Some(run_result.target_rounds),
        stop_reason: Some(run_result.stop_reason.clone()),
        error: run_result.error.clone(),
        need_reauth: run_result.need_reauth,
        rounds: run_result.rounds.clone(),
    };

    if let Some(qctx) = options.queue_ctx {
        qctx.mark_history_attempted();
    }

    let updated_view = {
        let repo = ctx
            .repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏"))?;

        let rotation_to_commit = run_result.ok.then(|| commit_window(&next_rot));
        // 将本轮账号状态、令牌/身份同步、轮换进度与历史记录放入同一 SQLite 事务，任一写入失败整体回滚且不发事件
        repo.in_transaction(|repo| {
            if run_result.need_reauth {
                // 对话中途或前置明确要求重登：覆盖运行前 ok 观测，保存 reauth 并立即清旧 Token
                let prev = repo.get_account_status(account_id)?;
                let reauth_email = health.as_ref().and_then(|h| h.email.as_deref());
                let reauth_detail = run_result
                    .error
                    .as_deref()
                    .or_else(|| health.as_ref().and_then(|h| h.detail.as_deref()))
                    .or(Some("对话期间会话已失效，需重新登录"));
                let unconfirmed_promo = check_promo.then(|| PromoCheckOutcome {
                    ok: false,
                    eligibility: None,
                    detail: Some("账号会话未确认，本次未检查优惠资格".into()),
                });
                let next_st = merge_status_observation(
                    prev.as_ref(),
                    SESSION_REAUTH,
                    reauth_email,
                    reauth_detail,
                    unconfirmed_promo.as_ref(),
                    None,
                );
                repo.save_account_status(account_id, &next_st)?;
                repo.clear_access_token(account_id)?;
            } else if let Some(ref h) = health {
                if h.state == SESSION_OK {
                    repo.update_account_profile_identity(
                        account_id,
                        h.email.as_deref(),
                        h.name.as_deref(),
                    )?;
                    if let (Some(email), Some(token)) =
                        (h.email.as_deref(), h.access_token.as_deref())
                    {
                        if let Some(sealed) =
                            repo.save_access_token_for_email(ctx.sealing, account_id, email, token)?
                        {
                            if let Some(ref pe) = promo_eval {
                                if let Some(ref plan_type) = pe.plan_type {
                                    if should_backfill_plan(
                                        email,
                                        token,
                                        pe.email.as_deref(),
                                        pe.account_id.as_deref(),
                                    ) {
                                        repo.save_plan(account_id, &sealed, Some(plan_type), None)?;
                                    }
                                }
                            }
                        }
                    }
                } else if matches!(h.state.as_str(), SESSION_OUT | SESSION_REAUTH) {
                    repo.clear_access_token(account_id)?;
                }
                let prev = repo.get_account_status(account_id)?;
                let unconfirmed_promo =
                    (check_promo && h.state != SESSION_OK).then(|| PromoCheckOutcome {
                        ok: false,
                        eligibility: None,
                        detail: Some("账号会话未确认，本次未检查优惠资格".into()),
                    });
                let promo_outcome = promo_eval
                    .as_ref()
                    .and_then(|e| e.promo.as_ref())
                    .or(unconfirmed_promo.as_ref());
                let next_st = merge_status_observation(
                    prev.as_ref(),
                    &h.state,
                    h.email.as_deref(),
                    h.detail.as_deref(),
                    promo_outcome,
                    None,
                );
                repo.save_account_status(account_id, &next_st)?;
            }

            if let Some(ref rot) = rotation_to_commit {
                repo.update_account_rotation(account_id, rot)?;
            }
            repo.append_history(account_id, &history_entry, options.history_source)?;
            repo.get_account(account_id, ctx.sealing)
        })?
    };

    let _ = ctx.events_tx.send(CoreEvent::new(
        "history.appended",
        json!({
            "accountId": account_id,
            "entry": history_entry,
        }),
    ));
    if let Some(mut view) = updated_view {
        view.page_open = ctx.open_pages.is_page_open(account_id);
        if let Ok(dto_payload) =
            serde_json::to_value(status_dto_from_account_view(&view, false, None, None))
        {
            let _ = ctx
                .events_tx
                .send(CoreEvent::new("accountStatus.changed", dto_payload));
        }
        if let Ok(payload) = serde_json::to_value(&view) {
            let _ = ctx
                .events_tx
                .send(CoreEvent::new("account.changed", payload));
        }
    }

    if !run_result.ok {
        return Err(CoreError::new(
            static_run_error_code(run_result.code.as_deref()),
            run_result
                .error
                .unwrap_or_else(|| "自动对话执行失败".into()),
            false,
        ));
    }

    serde_json::to_value(&run_result)
        .map_err(|e| CoreError::internal(format!("序列化对话结果失败：{e}")))
}

fn static_run_error_code(code: Option<&str>) -> &'static str {
    match code {
        Some("LOGIN_REQUIRED") => "LOGIN_REQUIRED",
        Some("CHAT_BUSY") => "CHAT_BUSY",
        Some("CANCELLED") => codes::CANCELLED,
        Some("PAGE_CLOSED") => "PAGE_CLOSED",
        Some("CHAT_PAGE_ERROR") => "CHAT_PAGE_ERROR",
        Some("COMPOSER_NOT_FOUND") => "COMPOSER_NOT_FOUND",
        Some("COMPOSER_INPUT_MISMATCH") => "COMPOSER_INPUT_MISMATCH",
        Some("INPUT_FAILED") => "INPUT_FAILED",
        Some("DOM_READ_FAILED") => "DOM_READ_FAILED",
        Some("SUBMIT_FAILED") => "SUBMIT_FAILED",
        Some("MESSAGE_NOT_SUBMITTED") => "MESSAGE_NOT_SUBMITTED",
        Some("REPLY_EMPTY") => "REPLY_EMPTY",
        Some("REPLY_NOT_FOUND") => "REPLY_NOT_FOUND",
        Some("RESPONSE_TIMEOUT") => "RESPONSE_TIMEOUT",
        Some("TIMEOUT") => codes::TIMEOUT,
        _ => codes::INTERNAL,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

async fn sleep_cancellable(
    duration: Duration,
    cancel: &CancellationToken,
) -> Result<(), ChatError> {
    tokio::select! {
        _ = tokio::time::sleep(duration) => Ok(()),
        _ = cancel.cancelled() => Err(ChatError::new(codes::CANCELLED, "自动对话已取消")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_next_question_unwraps_nested_formatting_and_skips_code_spans() {
        let reply = "示例格式 `【下一问：不要匹配这段】`\n\n正文结束。\n【下一问：**「Rust 的 Pin 为什么重要？」**】";
        assert_eq!(
            extract_next_question(reply).as_deref(),
            Some("Rust 的 Pin 为什么重要？")
        );

        // 旧版追问格式（无括号、中英文前缀、加粗/标题/列表/引用/代码块与空尾随前缀）
        assert_eq!(
            extract_next_question("讲解了索引。\n\n下一个问题：什么是覆盖索引？").as_deref(),
            Some("什么是覆盖索引？")
        );
        assert_eq!(
            extract_next_question("内容\n\n**下一个问题：**什么是覆盖索引？").as_deref(),
            Some("什么是覆盖索引？")
        );
        assert_eq!(
            extract_next_question("内容\n\n**下一个问题：什么是覆盖索引？**").as_deref(),
            Some("什么是覆盖索引？")
        );
        assert_eq!(
            extract_next_question("content\n\nNext question: what is a covering index?").as_deref(),
            Some("what is a covering index?")
        );
        assert_eq!(
            extract_next_question("内容\n下一个问题：什么是覆盖索引？\n\n**下一个问题：**")
                .as_deref(),
            Some("什么是覆盖索引？")
        );
        assert_eq!(
            extract_next_question("演示模板：\n```\n下一个问题：这里是占位符\n```"),
            None
        );
        assert_eq!(
            extract_next_question("演示模板：\n~~~text\n下一个问题：这里是占位符\n~~~"),
            None
        );
        assert_eq!(
            extract_next_question("用 ``下一个问题：占位符`` 演示。"),
            None
        );
        assert_eq!(extract_next_question("内容\n下一个问题：**"), None);
        assert_eq!(extract_next_question("内容\n下一个问题：「」"), None);

        let too_long = format!("下一个问题：{}", "长".repeat(600));
        let truncated = extract_next_question(&too_long).unwrap();
        assert_eq!(truncated.chars().count(), MAX_QUESTION_LEN);
        assert_eq!(extract_next_question("没有下一问标记"), None);
    }

    #[test]
    fn validate_selector_config_checks_required_groups() {
        let valid = json!({
            "url": "https://chatgpt.com/",
            "composer": ["#prompt-textarea"],
            "sendButton": ["button[data-testid='send-button']"],
            "stopButton": ["button[data-testid='stop-button']"],
            "assistantMessage": ["[data-message-author-role='assistant']"]
        });
        assert!(validate_selector_config(&valid).is_empty());

        let invalid = json!({ "url": "ftp://bad", "composer": [] });
        assert!(validate_selector_config(&invalid).len() >= 4);

        // 单字符串选择器、loginIndicators 与 newChatUrl 均应合法并被正确加载
        let single_str = json!({
            "url": "http://127.0.0.1:8000/chat",
            "newChatUrl": "http://127.0.0.1:8000/new",
            "loginIndicators": "#login-ready",
            "composer": "#only-mine",
            "sendButton": "#send",
            "stopButton": "#stop",
            "assistantMessage": ".reply"
        });
        assert!(validate_selector_config(&single_str).is_empty());

        let bad_login = json!({
            "url": "http://127.0.0.1:8000/chat",
            "loginIndicators": [],
            "composer": "#only-mine",
            "sendButton": "#send",
            "stopButton": "#stop",
            "assistantMessage": ".reply"
        });
        assert!(!validate_selector_config(&bad_login).is_empty());

        let tmp = std::env::temp_dir().join(format!("sel-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join("config")).unwrap();
        std::fs::write(
            tmp.join("config").join("selectors.json"),
            serde_json::to_string(&single_str).unwrap(),
        )
        .unwrap();
        let loaded = SelectorsConfig::load(&tmp, &tmp);
        assert_eq!(loaded.login_indicators, vec!["#login-ready".to_string()]);
        assert_eq!(loaded.composer, vec!["#only-mine".to_string()]);
        assert_eq!(loaded.entry_url(), "http://127.0.0.1:8000/new");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
