use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use curve25519_dalek::MontgomeryPoint;
use rand::RngCore;
use sha2::{Digest, Sha256};

use super::model::DoPresetSecrets;
use crate::error::CoreError;

#[derive(Clone)]
pub(crate) struct GeneratedPresetMaterial {
    pub reality_public_key: String,
    pub reality_short_id: String,
    pub cert_fingerprint: String,
    pub key_fingerprint: String,
    pub secrets: DoPresetSecrets,
}

pub(crate) fn validate_domain(s: &str) -> bool {
    s.len() <= 253
        && s.contains('.')
        && s.rsplit('.')
            .next()
            .is_some_and(|x| x.bytes().any(|b| b.is_ascii_alphabetic()))
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub(crate) fn validate_base_image(image: &str) -> Result<String, CoreError> {
    let trimmed = image.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(CoreError::validation("基础镜像名称格式不正确"));
    }
    Ok(trimmed.to_string())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep fingerprint fields in their serialized order"
)]
pub(crate) fn compute_preset_key_fingerprint(
    vless_port: u16,
    hy2_port: u16,
    sni_domain: &str,
    uuid: &str,
    hy2_pass: &str,
    reality_public_key: &str,
    reality_short_id: &str,
    cert_fingerprint: &str,
) -> String {
    let material = format!(
        "{vless_port}|{hy2_port}|{}|{}|{}|{reality_public_key}|{reality_short_id}|{cert_fingerprint}",
        sni_domain.trim().to_ascii_lowercase(),
        uuid.trim(),
        hy2_pass.trim(),
    );
    hex::encode(Sha256::digest(material.as_bytes()))
}

/// 按 RFC 7748 / sing-box Reality 规范从 Base64URL 私钥推算公钥。
pub(crate) fn derive_x25519_public_key(private_key_b64: &str) -> Result<String, CoreError> {
    let raw = URL_SAFE_NO_PAD
        .decode(private_key_b64.trim())
        .map_err(|_| CoreError::validation("Reality 私钥不是合法的 Base64URL 格式"))?;
    let bytes: [u8; 32] = raw
        .try_into()
        .map_err(|_| CoreError::validation("Reality 私钥长度必须为 32 字节"))?;
    let pub_bytes = MontgomeryPoint::mul_base_clamped(bytes).to_bytes();
    Ok(URL_SAFE_NO_PAD.encode(pub_bytes))
}

/// 从 Base64 编码的 PEM 证书提取 DER 并计算 64 位小写 SHA-256 指纹。
pub(crate) fn compute_cert_fingerprint_from_b64(cert_b64: &str) -> Result<String, CoreError> {
    let pem_bytes = STANDARD
        .decode(cert_b64.trim())
        .map_err(|_| CoreError::validation("certB64 不是合法的标准 Base64"))?;
    let pem = String::from_utf8(pem_bytes)
        .map_err(|_| CoreError::validation("certB64 解码后不是合法 UTF-8 PEM 文本"))?;
    let trimmed = pem.trim();
    if !trimmed.starts_with("-----BEGIN CERTIFICATE-----")
        || !trimmed.ends_with("-----END CERTIFICATE-----")
    {
        return Err(CoreError::validation(
            "证书内容缺少标准 PEM CERTIFICATE 头尾",
        ));
    }
    let body: String = trimmed
        .lines()
        .filter(|line| {
            let l = line.trim();
            !l.is_empty() && !l.starts_with("-----")
        })
        .map(str::trim)
        .collect();
    let der = STANDARD
        .decode(&body)
        .map_err(|_| CoreError::validation("证书 PEM 主体 Base64 解析失败"))?;
    if der.is_empty() {
        return Err(CoreError::validation("证书 DER 数据为空"));
    }
    Ok(hex::encode(Sha256::digest(&der)))
}

fn wrap_pem(kind: &str, der: &[u8]) -> String {
    let b64 = STANDARD.encode(der);
    let mut out = format!("-----BEGIN {kind}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("-----END {kind}-----\n"));
    out
}

/// 纯 Rust 本地一键生成全套合法 sing-box VLESS-Reality + Hysteria2 预设密钥。
pub(crate) fn generate_local_preset_material(
    vless_port: u16,
    hy2_port: u16,
    sni_domain: &str,
) -> Result<GeneratedPresetMaterial, CoreError> {
    let sni = sni_domain
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_ascii_lowercase();
    if !validate_domain(&sni) {
        return Err(CoreError::validation(
            "SNI 仅支持完整域名，例如 aws.amazon.com",
        ));
    }
    if vless_port == 0 || hy2_port == 0 {
        return Err(CoreError::validation("端口必须在 1–65535 之间"));
    }

    let uuid = uuid::Uuid::new_v4().to_string();

    let mut priv_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut priv_bytes);
    // 与 sing-box generate reality-keypair 保持完全一致的 Curve25519 clamping
    priv_bytes[0] &= 248;
    priv_bytes[31] &= 127;
    priv_bytes[31] |= 64;
    let pub_bytes = MontgomeryPoint::mul_base_clamped(priv_bytes).to_bytes();
    let private_key = URL_SAFE_NO_PAD.encode(priv_bytes);
    let reality_public_key = URL_SAFE_NO_PAD.encode(pub_bytes);

    let mut sid_bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut sid_bytes);
    let reality_short_id = hex::encode(sid_bytes);

    let mut hy2_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut hy2_bytes);
    let hy2_pass = hex::encode(hy2_bytes);

    let mut params = rcgen::CertificateParams::new(vec![sni.clone()])
        .map_err(|e| CoreError::internal(format!("生成自签证书参数失败：{e}")))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, sni.clone());
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(3650);
    let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CoreError::internal(format!("生成 ECDSA P-256 私钥失败：{e}")))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| CoreError::internal(format!("签发自签证书失败：{e}")))?;

    let cert_der = cert.der();
    let cert_fingerprint = hex::encode(Sha256::digest(cert_der.as_ref()));
    let cert_pem = wrap_pem("CERTIFICATE", cert_der.as_ref());
    let key_pem = wrap_pem("PRIVATE KEY", &key_pair.serialize_der());
    let cert_b64 = STANDARD.encode(cert_pem.as_bytes());
    let key_b64 = STANDARD.encode(key_pem.as_bytes());

    let key_fingerprint = compute_preset_key_fingerprint(
        vless_port,
        hy2_port,
        &sni,
        &uuid,
        &hy2_pass,
        &reality_public_key,
        &reality_short_id,
        &cert_fingerprint,
    );

    Ok(GeneratedPresetMaterial {
        reality_public_key,
        reality_short_id,
        cert_fingerprint,
        key_fingerprint,
        secrets: DoPresetSecrets {
            uuid,
            private_key,
            hy2_pass,
            cert_b64,
            key_b64,
        },
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Validate individual borrowed fields before constructing the preset"
)]
pub(crate) fn validate_and_normalize_manual_material(
    vless_port: u16,
    hy2_port: u16,
    sni_domain: &str,
    uuid_raw: &str,
    private_key_raw: &str,
    public_key_opt: Option<&str>,
    short_id_raw: &str,
    hy2_pass_raw: &str,
    cert_b64_raw: &str,
    key_b64_raw: &str,
) -> Result<GeneratedPresetMaterial, CoreError> {
    let sni = sni_domain
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_ascii_lowercase();
    if !validate_domain(&sni) {
        return Err(CoreError::validation("SNI 仅支持完整域名"));
    }
    if vless_port == 0 || hy2_port == 0 {
        return Err(CoreError::validation("端口必须在 1–65535 之间"));
    }

    let uuid = uuid_raw.trim().to_string();
    if uuid::Uuid::parse_str(&uuid).is_err() || uuid.len() != 36 {
        return Err(CoreError::validation("UUID 格式不正确"));
    }

    let private_key = private_key_raw.trim().to_string();
    let derived_pub = derive_x25519_public_key(&private_key)?;
    let reality_public_key = match public_key_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(provided) => {
            if provided != derived_pub {
                return Err(CoreError::validation(
                    "提供的 Reality 公钥与私钥不匹配，请留空自动推算或核对密钥对",
                ));
            }
            provided.to_string()
        }
        None => derived_pub,
    };

    let reality_short_id = short_id_raw.trim().to_string();
    if !(2..=16).contains(&reality_short_id.len()) || hex::decode(&reality_short_id).is_err() {
        return Err(CoreError::validation("shortId 必须为 2–16 位十六进制字符"));
    }

    let hy2_pass = hy2_pass_raw.trim().to_string();
    if !(8..=128).contains(&hy2_pass.len())
        || !hy2_pass
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b'\\'))
    {
        return Err(CoreError::validation(
            "Hysteria2 密码长度需为 8–128 且不含引号或反斜杠",
        ));
    }

    let cert_b64 = cert_b64_raw.trim().to_string();
    let key_b64 = key_b64_raw.trim().to_string();
    let cert_fingerprint = compute_cert_fingerprint_from_b64(&cert_b64)?;

    let key_pem = STANDARD
        .decode(&key_b64)
        .ok()
        .and_then(|v| String::from_utf8(v).ok())
        .ok_or_else(|| CoreError::validation("keyB64 不是合法的标准 Base64 PEM 文本"))?;
    let key_trimmed = key_pem.trim();
    let key_pem_ok = (key_trimmed.starts_with("-----BEGIN PRIVATE KEY-----")
        && key_trimmed.ends_with("-----END PRIVATE KEY-----"))
        || (key_trimmed.starts_with("-----BEGIN EC PRIVATE KEY-----")
            && key_trimmed.ends_with("-----END EC PRIVATE KEY-----"));
    if !key_pem_ok {
        return Err(CoreError::validation("证书私钥 PEM 格式不正确"));
    }

    let key_fingerprint = compute_preset_key_fingerprint(
        vless_port,
        hy2_port,
        &sni,
        &uuid,
        &hy2_pass,
        &reality_public_key,
        &reality_short_id,
        &cert_fingerprint,
    );

    Ok(GeneratedPresetMaterial {
        reality_public_key,
        reality_short_id,
        cert_fingerprint,
        key_fingerprint,
        secrets: DoPresetSecrets {
            uuid,
            private_key,
            hy2_pass,
            cert_b64,
            key_b64,
        },
    })
}
