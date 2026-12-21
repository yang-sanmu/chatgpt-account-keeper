use super::{model::*, probe::public_ip};
use crate::error::CoreError;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use std::net::Ipv4Addr;
pub(crate) fn domain(s: &str) -> bool {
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
pub(crate) fn config(c: &mut VpsConfig) -> Result<(), CoreError> {
    c.host = c.host.trim().to_ascii_lowercase();
    c.sni_domain = c
        .sni_domain
        .trim()
        .trim_start_matches("https://")
        .to_ascii_lowercase();
    if !c
        .host
        .parse::<Ipv4Addr>()
        .map(public_ip)
        .unwrap_or_else(|_| domain(&c.host))
        || !domain(&c.sni_domain)
    {
        return Err(CoreError::validation(
            "请输入公网 IPv4 或域名，SNI 仅支持完整域名",
        ));
    }
    if c.tag.is_empty() {
        c.tag = format!(
            "VPS-{}",
            c.host
                .rsplit('.')
                .take(2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("-")
        );
    }
    if c.tag.chars().count() > 32
        || !c
            .tag
            .chars()
            .all(|b| b.is_alphanumeric() || "-_.".contains(b))
        || c.note.len() > 2048
    {
        return Err(CoreError::validation(
            "标签限 32 个字母、数字、汉字或 -_.，备注不超过 2048 字节",
        ));
    }
    if [c.ssh_port, c.vless_port, c.hy2_port].contains(&0) || c.ssh_port == c.vless_port {
        return Err(CoreError::validation(
            "端口必须在 1–65535 之间，两个 TCP 端口不能相同",
        ));
    }
    if c.ssh_user.len() > 32
        || !matches!(c.ssh_user.as_bytes().first(), Some(b'a'..=b'z' | b'_'))
        || !c
            .ssh_user
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return Err(CoreError::validation("SSH 用户名无效"));
    }
    if !matches!(
        c.ssh_auth_type.as_str(),
        "key_file" | "key_text" | "password" | "ssh_config"
    ) {
        return Err(CoreError::validation("不支持的认证方式"));
    }
    if c.ssh_auth_type != "key_file" {
        c.ssh_key_path = None
    }
    if c.id.is_some() && c.id == c.clone_source_id {
        return Err(CoreError::validation("不能选择自身为母机"));
    }
    Ok(())
}
pub(crate) fn secret(s: &VpsSecret) -> Result<(), CoreError> {
    if [&s.password, &s.sudo_password, &s.passphrase]
        .into_iter()
        .flatten()
        .any(|s| s.len() > 4096 || s.contains(['\0', '\r', '\n']))
        || s.private_key_pem.as_ref().is_some_and(|p| p.len() > 65536)
    {
        return Err(CoreError::validation("凭据过长或密码包含换行符"));
    }
    Ok(())
}

impl Deployment {
    pub(crate) fn validate(&self) -> Result<(), CoreError> {
        let key = |s: &str| URL_SAFE_NO_PAD.decode(s).is_ok_and(|v| v.len() == 32);
        let pem = |s: &str, kind: &str| {
            s.len() < 32768
                && STANDARD
                    .decode(s)
                    .ok()
                    .and_then(|v| String::from_utf8(v).ok())
                    .is_some_and(|p| {
                        p.starts_with(&format!("-----BEGIN {kind}-----"))
                            && p.trim().ends_with(&format!("-----END {kind}-----"))
                    })
        };
        if uuid::Uuid::parse_str(&self.uuid).is_err()
            || self.uuid.len() != 36
            || !key(&self.private_key)
            || !key(&self.public_key)
            || !(2..=16).contains(&self.short_id.len())
            || hex::decode(&self.short_id).is_err()
            || !(8..=128).contains(&self.hy2_pass.len())
            || !self
                .hy2_pass
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b'\\'))
            || self.cert_fingerprint.len() != 64
            || hex::decode(&self.cert_fingerprint).is_err()
            || !pem(&self.cert_b64, "CERTIFICATE")
            || !(pem(&self.key_b64, "EC PRIVATE KEY") || pem(&self.key_b64, "PRIVATE KEY"))
            || self.sing_box_version.len() > 64
            || !self
                .sing_box_version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        {
            return Err(CoreError::validation("服务器返回的凭据或证书格式不正确"));
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn injection_rejected() {
        let mut c = VpsConfig {
            tag: "东京".into(),
            host: "203.0.113.10".into(),
            ssh_port: 22,
            vless_port: 443,
            hy2_port: 443,
            ssh_auth_type: "password".into(),
            ssh_user: "root".into(),
            sni_domain: "https://example.com".into(),
            ..Default::default()
        };
        config(&mut c).unwrap();
        for bad in ["abc#", "$HOME", "abc\nfoo", "x;id", "x'", "x/"] {
            c.tag = bad.into();
            assert!(config(&mut c).is_err())
        }
        c.tag.clear();
        c.vless_port = 22;
        assert!(config(&mut c).is_err());
    }
}
