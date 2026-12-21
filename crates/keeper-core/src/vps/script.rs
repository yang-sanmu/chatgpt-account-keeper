use super::{model::*, validate};
use crate::{error::CoreError, KeeperCore};
const SETUP: &str = include_str!("../../scripts/setup-vpn.sh");
pub(crate) fn setup(
    c: &VpsConfig,
    d: Option<&Deployment>,
    keep: bool,
) -> Result<String, CoreError> {
    let mut c = c.clone();
    validate::config(&mut c)?;
    let mut input = format!(
        "HOST={}\nVLESS_PORT={}\nHY2_PORT={}\nSNI_DOMAIN={}\nOPTIMIZE={}\nKEEP_CLIENT={}",
        c.host, c.vless_port, c.hy2_port, c.sni_domain, c.optimize_system as u8, keep as u8
    );
    if let Some(d) = d {
        d.validate()?;
        input.push_str(&format!("\nUUID={}\nPRIVATE_KEY={}\nPUBLIC_KEY={}\nSHORT_ID={}\nHY2_PASS={}\nCERT_B64={}\nKEY_B64={}",d.uuid,d.private_key,d.public_key,d.short_id,d.hy2_pass,d.cert_b64,d.key_b64));
    }
    Ok(SETUP
        .replace("\r\n", "\n")
        .replace("__KEEPER_INPUT__", &input))
}
impl KeeperCore {
    pub fn vps_manual(&self, c: VpsConfig) -> Result<String, CoreError> {
        Ok(format!(
            "if [ \"$(id -u)\" = 0 ]; then runner=bash; else runner='sudo bash'; fi\n$runner -s -- --manual <<'KEEPER_SETUP'\n{}\nKEEPER_SETUP",
            setup(&c, None, true)?
        ))
    }
    pub fn vps_clone_command(&self, id: String, confirmed: bool) -> Result<String, CoreError> {
        if !confirmed {
            return Err(CoreError::validation("请确认私钥导出风险"));
        }
        let repo = self.lock_repo()?;
        let d = repo.vps_credentials(&id, &self.sealing)?;
        let mut c = repo.vps_node(&id)?.config;
        c.host = "new-host.example.com".into();
        Ok(format!("# 请先将 new-host.example.com 改为新机公网 IP\nif [ \"$(id -u)\" = 0 ]; then runner=bash; else runner='sudo bash'; fi\n$runner -s -- --manual <<'KEEPER_SETUP'\n{}\nKEEPER_SETUP",setup(&c,Some(&d),true)?))
    }
}
pub(crate) const DIAGNOSE: &str = r#"set -u
systemctl is-active sing-box
sing-box version
ss -tulnp | grep sing-box
sing-box check -c /etc/sing-box/config.json >/dev/null 2>&1 && echo '配置检查通过' || echo '配置检查失败'
timedatectl status
journalctl -u sing-box -n 30 --no-pager
"#;
pub(crate) fn tls_server(port: u16) -> String {
    format!(
        r#"set -eu
umask 077
for tool in openssl ss timeout; do
  command -v "$tool" >/dev/null || {{ echo "环境检查失败，TLS 验机缺少命令 $tool" >&2; exit 78; }}
done
d=$(mktemp -d)
pid=''
cleanup() {{ if [[ -n "$pid" ]]; then kill "$pid" 2>/dev/null || true; fi; rm -rf -- "$d"; }}
trap cleanup EXIT
trap 'exit 130' TERM INT HUP
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 -subj /CN=test -keyout "$d/key" -out "$d/crt" 2>/dev/null
timeout 25 openssl s_server -accept 0.0.0.0:{port} -key "$d/key" -cert "$d/crt" -www -quiet >/dev/null 2>&1 &
pid=$!
for i in {{1..30}}; do
  sleep 0.1
  kill -0 "$pid" 2>/dev/null || {{ echo '临时 TLS 端口已占用或无法监听' >&2; exit 1; }}
  if ss -Hltn "sport = :{port}" | grep -q .; then
    printf '@@PIN:%s\n' "$(openssl x509 -in "$d/crt" -outform DER | sha256sum | cut -d' ' -f1)"
    read -r -t 24 _ || true
    exit 0
  fi
done
exit 1"#
    )
}

// Parse complete lines, never pass the raw result or an unterminated private block to logs.
#[derive(Default)]
pub(crate) struct Output {
    pub result: Option<Deployment>,
    inside: bool,
    finished: bool,
    pem: bool,
    secrets: Vec<String>,
}
impl Output {
    pub fn new(s: &VpsSecret, d: Option<&Deployment>) -> Self {
        let mut secrets = vec![];
        for v in [
            &s.password,
            &s.passphrase,
            &s.sudo_password,
            &s.private_key_pem,
        ]
        .into_iter()
        .flatten()
        {
            secrets.extend(v.lines().filter(|l| !l.is_empty()).map(String::from));
        }
        if let Some(d) = d {
            secrets.extend([
                d.uuid.clone(),
                d.hy2_pass.clone(),
                d.private_key.clone(),
                d.cert_b64.clone(),
                d.key_b64.clone(),
            ]);
        }
        Self {
            secrets,
            ..Default::default()
        }
    }
    pub fn filter(&mut self, line: &str, stderr: bool) -> Result<Option<String>, CoreError> {
        let invalid = || CoreError::validation("远端结果格式不正确");
        if !stderr {
            match line {
                "@@KEEPER_RESULT_JSON_BEGIN@@" if !self.inside && !self.finished => {
                    self.inside = true;
                    return Ok(None);
                }
                "@@KEEPER_RESULT_JSON_END@@" if self.inside && self.result.is_some() => {
                    self.inside = false;
                    self.finished = true;
                    return Ok(None);
                }
                _ if self.inside => {
                    if self.result.is_some() {
                        return Err(invalid());
                    }
                    let d: Deployment = serde_json::from_str(line).map_err(|_| invalid())?;
                    d.validate()?;
                    self.result = Some(d);
                    return Ok(None);
                }
                _ if self.finished => return Ok(None),
                _ => {}
            }
        }
        if line.contains("-----BEGIN ") {
            self.pem = true
        }
        if self.pem {
            self.pem = !line.contains("-----END ");
            return Ok(None);
        }
        let mut clean = line.to_owned();
        for v in &self.secrets {
            clean = clean.replace(v, "[REDACTED]")
        }
        let lower = clean.to_ascii_lowercase();
        if [
            "privatekey",
            "private_key",
            "password",
            "uuid",
            "hy2pass",
            "keyb64",
            "certb64",
            "vless://",
            "hysteria2://",
            "authorization:",
        ]
        .iter()
        .any(|s| lower.contains(s))
        {
            return Ok(Some("[REDACTED]".into()));
        }
        Ok(Some(
            clean
                .chars()
                .filter(|c| !c.is_control())
                .take(2048)
                .collect(),
        ))
    }
    pub fn finish(self) -> Result<Option<Deployment>, CoreError> {
        if self.inside {
            return Err(CoreError::validation("部署结果不完整，请检查远端服务"));
        }
        Ok(self.result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protect_log() {
        let mut o = Output::new(
            &VpsSecret {
                password: Some("example-secret".into()),
                ..Default::default()
            },
            None,
        );
        assert_eq!(
            o.filter("apt example-secret", true).unwrap().unwrap(),
            "apt [REDACTED]"
        );
        assert!(o
            .filter("@@KEEPER_RESULT_JSON_BEGIN@@", false)
            .unwrap()
            .is_none());
        assert!(o.filter("sensitive-invalid", false).is_err());
        assert!(o.finish().is_err());
    }
}
