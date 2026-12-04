//! RFC 5322 / MIME 邮件解析（基于 `mail-parser`）、iCloud/Cloudflare VERP 收件人匹配与多语言 OpenAI 6 位验证码提取。
//!
//! 对齐 `src/mail/otpParser.js`。

use std::collections::HashSet;
use std::sync::OnceLock;

use mail_parser::{HeaderValue, MessageParser};
use regex::Regex;

const RECIPIENT_HEADERS: &[&str] = &[
    "to",
    "delivered-to",
    "x-original-to",
    "x-forwarded-to",
    "envelope-to",
    "sender",
    "x-qq-csender",
    "return-path",
    "authentication-results",
    "received-spf",
    "received",
];

#[derive(Debug, Clone)]
pub struct ParsedEmail {
    pub subject: String,
    pub from: String,
    pub message_id: String,
    pub date_ms: Option<i64>,
    pub recipient_emails: HashSet<String>,
    pub recipient_raw_lower: String,
    pub text: String,
}

fn email_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}").unwrap())
}

fn verp_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)([a-z0-9._%+-]+)=([a-z0-9.-]+\.[a-z]{2,})(?:@|[;\s>"]|$)"#).unwrap()
    })
}

fn style_script_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<(?:style|script|head)\b[^>]*>.*?</(?:style|script|head)>").unwrap()
    })
}

fn br_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").unwrap())
}

fn block_close_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</(?:p|div|li|tr|h[1-6])>").unwrap())
}

fn html_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>").unwrap())
}

fn html_entity_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)&([a-z]+|#\d+|#x[0-9a-f]+);").unwrap())
}

fn ws_horiz_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t\x0c\x0b]+").unwrap())
}

fn blank_lines_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").unwrap())
}

pub fn strip_html(html: &str) -> String {
    let step1 = style_script_re().replace_all(html, " ");
    let step2 = br_tag_re().replace_all(&step1, "\n");
    let step3 = block_close_re().replace_all(&step2, "\n");
    let step4 = html_tag_re().replace_all(&step3, " ");
    let decoded = html_entity_re().replace_all(&step4, |caps: &regex::Captures<'_>| {
        let entity = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let lower = entity.to_ascii_lowercase();
        match lower.as_str() {
            "nbsp" => " ".to_string(),
            "amp" => "&".to_string(),
            "lt" => "<".to_string(),
            "gt" => ">".to_string(),
            "quot" => "\"".to_string(),
            "apos" | "#39" => "'".to_string(),
            s if s.starts_with("#x") => u32::from_str_radix(&s[2..], 16)
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string()),
            s if s.starts_with('#') => s[1..]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string()),
            _ => caps[0].to_string(),
        }
    });
    let compact = ws_horiz_re().replace_all(&decoded, " ");
    blank_lines_re()
        .replace_all(&compact, "\n\n")
        .trim()
        .to_string()
}

/// 解析原始 RFC 5322 邮件（利用 `mail-parser` 解码 RFC 2047、MIME 多段、Base64/QP 与多字符集）。
pub fn parse_raw_email(raw: &[u8]) -> ParsedEmail {
    let mut recipient_texts = Vec::new();
    let mut recipient_emails = HashSet::new();

    // 从原始邮件头提取全部收件人/转发头原文（保留 Received / X-QQ-CSender / Return-Path 等 VERP 线索）
    collect_raw_recipient_headers(raw, &mut recipient_texts, &mut recipient_emails);

    let Some(message) = MessageParser::default().parse(raw) else {
        let fallback_text = String::from_utf8_lossy(raw).into_owned();
        return ParsedEmail {
            subject: String::new(),
            from: String::new(),
            message_id: String::new(),
            date_ms: None,
            recipient_emails,
            recipient_raw_lower: recipient_texts.join("\n"),
            text: fallback_text,
        };
    };

    let subject = message.subject().unwrap_or("").trim().to_string();
    let from = format_from_header(&message);
    let message_id = message.message_id().unwrap_or("").trim().to_string();
    let date_ms = message.date().map(|dt| dt.to_timestamp() * 1000);

    // 同时补采 mail-parser 已解码的地址与头（覆盖 RFC 2047 编码的收件人头）
    if let Some(to) = message.to() {
        for addr in to.iter() {
            if let Some(email) = addr.address() {
                let lower = email.trim().to_ascii_lowercase();
                if !lower.is_empty() {
                    recipient_emails.insert(lower.clone());
                    recipient_texts.push(lower);
                }
            }
        }
    }
    for header in message.headers() {
        let name = header.name().to_ascii_lowercase();
        if !RECIPIENT_HEADERS.contains(&name.as_str()) {
            continue;
        }
        if let Some(val_text) = header_value_to_text(header.value()) {
            let lower = val_text.to_ascii_lowercase();
            extract_emails_and_verp(&lower, &mut recipient_emails);
            recipient_texts.push(lower);
        }
    }

    let mut sections = Vec::new();
    for part in message.text_bodies() {
        let text = part.to_string();
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            sections.push(trimmed.to_string());
        }
    }
    for part in message.html_bodies() {
        let stripped = strip_html(&part.to_string());
        if !stripped.is_empty() {
            sections.push(stripped);
        }
    }

    ParsedEmail {
        subject,
        from,
        message_id,
        date_ms,
        recipient_emails,
        recipient_raw_lower: recipient_texts.join("\n"),
        text: sections.join("\n\n").trim().to_string(),
    }
}

fn format_from_header(message: &mail_parser::Message<'_>) -> String {
    if let Some(from) = message.from() {
        let mut parts = Vec::new();
        for addr in from.iter() {
            match (addr.name(), addr.address()) {
                (Some(name), Some(email)) => parts.push(format!("{name} <{email}>")),
                (None, Some(email)) => parts.push(email.to_string()),
                (Some(name), None) => parts.push(name.to_string()),
                (None, None) => {}
            }
        }
        if !parts.is_empty() {
            return parts.join(", ");
        }
    }
    String::new()
}

fn header_value_to_text(value: &HeaderValue<'_>) -> Option<String> {
    match value {
        HeaderValue::Text(s) => Some(s.to_string()),
        HeaderValue::TextList(list) => Some(
            list.iter()
                .map(|s| s.as_ref())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        HeaderValue::Address(addr) => {
            let mut out = Vec::new();
            for item in addr.iter() {
                if let Some(name) = item.name() {
                    out.push(name.to_string());
                }
                if let Some(email) = item.address() {
                    out.push(email.to_string());
                }
            }
            (!out.is_empty()).then(|| out.join(" "))
        }
        _ => None,
    }
}

fn collect_raw_recipient_headers(
    raw: &[u8],
    recipient_texts: &mut Vec<String>,
    recipient_emails: &mut HashSet<String>,
) {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n"))
        .unwrap_or(raw.len());
    let header_str = String::from_utf8_lossy(&raw[..header_end]);
    let mut unfolded_lines: Vec<String> = Vec::new();
    for line in header_str.lines() {
        let clean = line.trim_end_matches('\r');
        if (clean.starts_with(' ') || clean.starts_with('\t')) && !unfolded_lines.is_empty() {
            if let Some(last) = unfolded_lines.last_mut() {
                last.push(' ');
                last.push_str(clean.trim());
            }
        } else {
            unfolded_lines.push(clean.to_string());
        }
    }
    for line in unfolded_lines {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        if !RECIPIENT_HEADERS.contains(&key.as_str()) {
            continue;
        }
        let lower = val.trim().to_ascii_lowercase();
        if lower.is_empty() {
            continue;
        }
        extract_emails_and_verp(&lower, recipient_emails);
        recipient_texts.push(lower);
    }
}

fn extract_emails_and_verp(lower: &str, recipient_emails: &mut HashSet<String>) {
    for m in email_re().find_iter(lower) {
        recipient_emails.insert(m.as_str().to_string());
    }
    // 解析 iCloud / Cloudflare VERP 转发格式，如 bounces+1234-foo=icloud.com@relay
    for caps in verp_re().captures_iter(lower) {
        let local_token = &caps[1];
        let domain = &caps[2];
        recipient_emails.insert(format!("{local_token}@{domain}"));
        let split_plus: Vec<&str> = local_token.split('+').collect();
        for i in 1..split_plus.len() {
            recipient_emails.insert(format!("{}@{domain}", split_plus[i..].join("+")));
        }
        if let Some(tail_plus) = split_plus.last() {
            let dash_parts: Vec<&str> = tail_plus.split('-').collect();
            for i in 1..dash_parts.len() {
                recipient_emails.insert(format!("{}@{domain}", dash_parts[i..].join("-")));
            }
        }
    }
}

pub fn normalize_email_address(email: &str) -> String {
    email
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_ascii_lowercase()
}

/// 判断邮件是否属于目标邮箱（兼容直接投递与 iCloud / Cloudflare VERP 转发头）。
pub fn matches_recipient(parsed: &ParsedEmail, target_email: &str) -> bool {
    let target = normalize_email_address(target_email);
    let Some((local, domain)) = target.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    if parsed.recipient_emails.contains(&target) {
        return true;
    }
    let verp_needle = format!("{local}={domain}");
    let haystack = parsed.recipient_raw_lower.as_str();
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(&verp_needle) {
        let idx = start + rel;
        let left_ok = idx == 0 || {
            let prev = bytes[idx - 1];
            prev == b'+'
                || prev == b'-'
                || !(prev.is_ascii_alphanumeric() || prev == b'.' || prev == b'_')
        };
        let after = idx + verp_needle.len();
        let right_ok = after >= bytes.len() || {
            let next = bytes[after];
            next == b'@' || !(next.is_ascii_alphanumeric() || next == b'.' || next == b'-')
        };
        if left_ok && right_ok {
            return true;
        }
        start = after;
    }
    false
}

fn openai_sender_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:openai\.com|chatgpt\.com|tm\d*\.openai\.com|email\.openai\.com|auth\.openai\.com)\b")
            .unwrap()
    })
}

fn brand_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:openai|chatgpt)\b").unwrap())
}

fn openai_text_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:openai|chatgpt|verification code|one[- ]time|log ?in code|anmeldecode|bestätigungscode|código|code de vérification|codice|mã đăng nhập|mã openai|tạm thời|認証コード|確認コード|인증 코드|验证码|一次性代码)")
            .unwrap()
    })
}

fn auth_subject_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:code|verify|verification|log ?in|sign ?in|otp|anmeldecode|bestätigungscode|código|codice|mã|đăng nhập|tạm thời|認証|確認|인증|验证|代码|登录)")
            .unwrap()
    })
}

fn negative_subject_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:password was changed|email(?: address)? was changed|new (?:login|sign[- ]?in) to|security alert|password reset complete|got a question\?|start here|welkom bij|welcome to chatgpt|登录提醒)")
            .unwrap()
    })
}

fn six_digit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(\d{6})\b").unwrap())
}

fn subject_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:code|otp|pin|anmeldecode|bestätigungscode|código|codice|mã|인증\s*코드|認証コード|確認コード|验证码|代码)[^0-9]{0,24}(\d{6})\b")
            .unwrap()
    })
}

fn explicit_body_patterns() -> &'static Vec<Regex> {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            Regex::new(r"(?i)(?:your\s+(?:temporary\s+|one[- ]time\s+)?(?:verification|log ?in|sign ?in)?\s*code\s*(?:is)?[:：\s]*)(\d{6})\b").unwrap(),
            Regex::new(r"(?i)(?:enter\s+(?:this\s+)?(?:verification\s+)?code[:：\s]*)(\d{6})\b").unwrap(),
            Regex::new(r"(?i)(?:one[- ]time\s+code[:：\s]*)(\d{6})\b").unwrap(),
            Regex::new(r"(?i)(?:dein\s+(?:temporärer\s+)?(?:anmeldecode|bestätigungscode)[^\d]{0,24})(\d{6})\b").unwrap(),
            Regex::new(r"(?i)(?:(?:código|code|codice|mã(?:\s+xác\s+minh|\s+đăng\s+nhập)?(?:\s+tạm\s+thời)?)[^\d]{0,30})(\d{6})\b").unwrap(),
            Regex::new(r"(?i)(?:(?:認証コード|確認コード|인증\s*코드|验证码|动态密码)(?:为|是|：|:)?\s*)(\d{6})\b").unwrap(),
        ]
    })
}

fn context_keyword_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:code|verify|verification|otp|chatgpt|openai|mã|xác minh|anmeldecode|bestätigungscode|código|codice|認証|確認|인증|验证|代码)")
            .unwrap()
    })
}

/// 判断邮件是否为 OpenAI / ChatGPT 登录验证邮件。
pub fn is_openai_auth_message(parsed: &ParsedEmail) -> bool {
    if negative_subject_re().is_match(&parsed.subject) && !six_digit_re().is_match(&parsed.subject)
    {
        return false;
    }
    let body_prefix: String = parsed.text.chars().take(4000).collect();
    let combined = format!("{}\n{body_prefix}", parsed.subject);
    let has_brand = openai_sender_re().is_match(&parsed.from) || brand_re().is_match(&combined);
    if !has_brand {
        return false;
    }
    auth_subject_re().is_match(&parsed.subject) || openai_text_re().is_match(&combined)
}

/// 提取邮件中的 6 位 OpenAI 验证码；无匹配时返回 `None`。
pub fn extract_openai_otp(parsed: &ParsedEmail) -> Option<String> {
    if let Some(caps) = subject_code_re().captures(&parsed.subject) {
        return Some(caps[1].to_string());
    }
    if auth_subject_re().is_match(&parsed.subject) {
        if let Some(caps) = six_digit_re().captures(&parsed.subject) {
            return Some(caps[1].to_string());
        }
    }
    for pattern in explicit_body_patterns() {
        if let Some(caps) = pattern.captures(&parsed.text) {
            return Some(caps[1].to_string());
        }
    }
    for line in parsed.text.lines() {
        let trimmed = line.trim();
        if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Some(trimmed.to_string());
        }
    }
    for caps in six_digit_re().captures_iter(&parsed.text) {
        let Some(m) = caps.get(1) else { continue };
        let start = floor_char_boundary(&parsed.text, m.start().saturating_sub(80));
        let end = ceil_char_boundary(&parsed.text, (m.end() + 80).min(parsed.text.len()));
        if context_keyword_re().is_match(&parsed.text[start..end]) {
            return Some(m.as_str().to_string());
        }
    }
    None
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multilingual_otp_and_rejects_negative_security_alerts() {
        let german = concat!(
            "From: OpenAI <noreply@tm.openai.com>\r\n",
            "To: alias-de@icloud.com\r\n",
            "Subject: Dein ChatGPT-Code lautet 482910\r\n",
            "Date: Fri, 04 Dec 2026 08:00:00 +0000\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Dein temporärer Anmeldecode lautet 482910."
        );
        let parsed = parse_raw_email(german.as_bytes());
        assert!(is_openai_auth_message(&parsed));
        assert!(matches_recipient(&parsed, "alias-de@icloud.com"));
        assert_eq!(extract_openai_otp(&parsed).as_deref(), Some("482910"));

        let vietnamese_html = concat!(
            "From: OpenAI <noreply@email.openai.com>\r\n",
            "To: catchall@qq.com\r\n",
            "Return-Path: <bounces+279124-d4a2-alice.example=icloud.com@relay.icloud.com>\r\n",
            "Subject: =?UTF-8?B?TcOjIMSRxINuZyBuaOG6rXAgQ2hhdEdQVA==?=\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<html><body><p>Mã xác minh tạm thời của bạn:</p><div><strong>739201</strong></div></body></html>"
        );
        let parsed_vi = parse_raw_email(vietnamese_html.as_bytes());
        assert!(is_openai_auth_message(&parsed_vi));
        assert!(matches_recipient(&parsed_vi, "alice.example@icloud.com"));
        assert!(!matches_recipient(&parsed_vi, "bob.example@icloud.com"));
        assert_eq!(extract_openai_otp(&parsed_vi).as_deref(), Some("739201"));

        let alert = concat!(
            "From: OpenAI <noreply@openai.com>\r\n",
            "To: alice@example.com\r\n",
            "Subject: New login to ChatGPT\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "We noticed a new sign in to your account."
        );
        let parsed_alert = parse_raw_email(alert.as_bytes());
        assert!(!is_openai_auth_message(&parsed_alert));
    }

    #[test]
    fn matches_cloudflare_verp_and_chinese_japanese_korean_codes() {
        let zh = concat!(
            "From: OpenAI <noreply@auth.openai.com>\r\n",
            "X-Original-To: cf-user=example.org@forward.cloudflare.net\r\n",
            "Subject: =?UTF-8?B?Q2hhdEdQVCDpqozor4HnoIE=?=\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "您的验证码是：615243，10 分钟内有效。"
        );
        let parsed = parse_raw_email(zh.as_bytes());
        assert!(is_openai_auth_message(&parsed));
        assert!(matches_recipient(&parsed, "cf-user@example.org"));
        assert_eq!(extract_openai_otp(&parsed).as_deref(), Some("615243"));

        let ko = concat!(
            "From: ChatGPT <noreply@chatgpt.com>\r\n",
            "To: kr@example.com\r\n",
            "Subject: OpenAI 인증 코드\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "인증 코드: 904312"
        );
        let parsed_ko = parse_raw_email(ko.as_bytes());
        assert!(is_openai_auth_message(&parsed_ko));
        assert_eq!(extract_openai_otp(&parsed_ko).as_deref(), Some("904312"));
    }
}
