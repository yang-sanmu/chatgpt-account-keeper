//! RFC 6238 TOTP 动态口令与 Base32 密钥规范化（支持 `otpauth://` URI）。
//!
//! 对齐 `src/totp.js`。

use std::time::{SystemTime, UNIX_EPOCH};

use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::{Sha256, Sha512};
use url::Url;

use crate::error::CoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TotpAlgorithm {
    #[default]
    Sha1,
    Sha256,
    Sha512,
}

/// 规范化 Base32 TOTP 密钥（支持 `otpauth://` URI 或带空格/连字符的字符串）。
pub fn normalize_totp_secret(raw_secret: &str) -> Result<String, CoreError> {
    let mut candidate = raw_secret.trim().to_string();
    if candidate
        .get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("otpauth://"))
    {
        let parsed = Url::parse(&candidate)
            .map_err(|e| CoreError::validation(format!("无效的 otpauth URI：{e}")))?;
        let param_secret = parsed
            .query_pairs()
            .find(|(k, _)| k == "secret")
            .map(|(_, v)| v.into_owned())
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                CoreError::validation("无效的 otpauth URI：otpauth URI 缺少 secret 参数")
            })?;
        candidate = param_secret;
    }

    let cleaned: String = candidate
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let cleaned = cleaned.trim_end_matches('=').to_string();
    if cleaned.is_empty() {
        return Err(CoreError::validation("TOTP 密钥不能为空"));
    }
    for ch in cleaned.chars() {
        if !matches!(ch, 'A'..='Z' | '2'..='7') {
            return Err(CoreError::validation(format!(
                "TOTP 密钥包含非 Base32 字符：{ch}"
            )));
        }
    }
    Ok(cleaned)
}

/// 解码规范化后的 RFC 4648 Base32 字符串。
pub fn decode_base32(raw_secret: &str) -> Result<Vec<u8>, CoreError> {
    let normalized = normalize_totp_secret(raw_secret)?;
    // data_encoding::BASE32_NOPAD 严格校验尾部非零位；为与既有 JS 实现完全兼容（逐 5-bit 拼接），
    // 先尝试标准解码，失败时按 5-bit 流解码。
    let bytes = BASE32_NOPAD
        .decode(normalized.as_bytes())
        .unwrap_or_else(|_| decode_base32_relaxed(&normalized));
    if bytes.is_empty() {
        return Err(CoreError::validation("TOTP 密钥长度不足"));
    }
    Ok(bytes)
}

fn decode_base32_relaxed(normalized: &str) -> Vec<u8> {
    let mut bits: u32 = 0;
    let mut value: u32 = 0;
    let mut out = Vec::with_capacity((normalized.len() * 5) / 8);
    for b in normalized.bytes() {
        let idx = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'2'..=b'7' => (b - b'2' + 26) as u32,
            _ => continue,
        };
        value = (value << 5) | idx;
        bits += 5;
        if bits >= 8 {
            out.push(((value >> (bits - 8)) & 0xff) as u8);
            bits -= 8;
        }
    }
    out
}

/// 计算当前 RFC 6238 时间片剩余秒数，避免踩在 30 秒边界提交过期码。
pub fn totp_seconds_remaining(now_ms: u64, step_seconds: u64) -> u64 {
    let step = step_seconds.max(1);
    let epoch_seconds = now_ms / 1000;
    step - (epoch_seconds % step)
}

/// 使用当前系统时间生成 6 位 / 30 秒 / HMAC-SHA1 TOTP 动态口令。
pub fn generate_totp_now(secret: &str) -> Result<String, CoreError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    generate_totp(secret, now_ms, 30, 6, TotpAlgorithm::Sha1)
}

/// 生成 RFC 6238 TOTP 动态口令。
pub fn generate_totp(
    secret: &str,
    now_ms: u64,
    step_seconds: u64,
    digits: u32,
    algorithm: TotpAlgorithm,
) -> Result<String, CoreError> {
    let key = decode_base32(secret)?;
    let step = step_seconds.max(1);
    let counter = (now_ms / 1000) / step;
    let counter_buf = counter.to_be_bytes();

    let digest: Vec<u8> = match algorithm {
        TotpAlgorithm::Sha1 => {
            let mut mac = Hmac::<Sha1>::new_from_slice(&key)
                .map_err(|e| CoreError::internal(format!("HMAC-SHA1 初始化失败：{e}")))?;
            mac.update(&counter_buf);
            mac.finalize().into_bytes().to_vec()
        }
        TotpAlgorithm::Sha256 => {
            let mut mac = Hmac::<Sha256>::new_from_slice(&key)
                .map_err(|e| CoreError::internal(format!("HMAC-SHA256 初始化失败：{e}")))?;
            mac.update(&counter_buf);
            mac.finalize().into_bytes().to_vec()
        }
        TotpAlgorithm::Sha512 => {
            let mut mac = Hmac::<Sha512>::new_from_slice(&key)
                .map_err(|e| CoreError::internal(format!("HMAC-SHA512 初始化失败：{e}")))?;
            mac.update(&counter_buf);
            mac.finalize().into_bytes().to_vec()
        }
    };

    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    let binary = (((digest[offset] & 0x7f) as u32) << 24)
        | ((digest[offset + 1] as u32) << 16)
        | ((digest[offset + 2] as u32) << 8)
        | (digest[offset + 3] as u32);

    let modulo = 10u32.saturating_pow(digits.clamp(1, 9));
    let code = binary % modulo;
    Ok(format!("{code:0width$}", width = digits as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_test_vector_matches() {
        // RFC 6238 Appendix B: secret = "12345678901234567890" (Base32: GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ)
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(
            generate_totp(secret, 59_000, 30, 8, TotpAlgorithm::Sha1).unwrap(),
            "94287082"
        );
        assert_eq!(
            generate_totp(secret, 59_000, 30, 6, TotpAlgorithm::Sha1).unwrap(),
            "287082"
        );
        assert_eq!(
            generate_totp(secret, 1_111_111_109_000, 30, 8, TotpAlgorithm::Sha1).unwrap(),
            "07081804"
        );
    }

    #[test]
    fn normalizes_otpauth_uri_and_spaces_and_rejects_invalid() {
        assert_eq!(
            normalize_totp_secret(" jbsw-y3dp ehpk 3pxp == ").unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
        assert_eq!(
            normalize_totp_secret(
                "otpauth://totp/OpenAI:alice@example.com?secret=jbsw-y3dp%20ehpk3pxp&issuer=OpenAI"
            )
            .unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
        assert!(normalize_totp_secret("not-base32-0189!").is_err());
        assert!(normalize_totp_secret("临时测试密钥").is_err());
        assert!(normalize_totp_secret("otpauth://totp/OpenAI?issuer=OpenAI").is_err());
        assert_eq!(totp_seconds_remaining(29_000, 30), 1);
        assert_eq!(totp_seconds_remaining(30_000, 30), 30);
    }
}
