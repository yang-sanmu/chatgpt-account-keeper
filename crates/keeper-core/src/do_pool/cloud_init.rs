use super::model::DoPresetResolved;

/// 生成与 `scripts/setup-vpn.sh` 和 `do-pool.ps1` 同源的 DigitalOcean `user_data`（cloud-init）脚本。
///
/// 当 `poweroff_after_install` 为 `true`（`build-snapshots` 构建母机快照场景）时，
/// 安装并校验通过后清理 apt/journald 缓存并执行 `sync && poweroff`。
pub(crate) fn build_preset_user_data(
    resolved: &DoPresetResolved,
    poweroff_after_install: bool,
) -> String {
    let p = &resolved.preset;
    let s = &resolved.secrets;
    let tail = if poweroff_after_install {
        "apt-get clean && journalctl --vacuum-size=10M >/dev/null 2>&1 || true\nsync\npoweroff"
    } else {
        "apt-get clean"
    };

    let script = format!(
        r#"#!/usr/bin/env bash
set -euo pipefail
umask 077
export LC_ALL=C DEBIAN_FRONTEND=noninteractive
export PATH="/usr/local/sbin:/usr/sbin:/sbin:${{PATH}}"

if ! swapon --show --noheadings | grep -q . && [[ ! -e /swapfile && ! -L /swapfile ]]; then
  if (fallocate -l 1G /swapfile 2>/dev/null || dd if=/dev/zero of=/swapfile bs=1M count=1024 status=none) &&
     chmod 600 /swapfile && mkswap /swapfile >/dev/null && swapon /swapfile 2>/dev/null; then
    grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
  else
    rm -f /swapfile
  fi
fi

modprobe tcp_bbr 2>/dev/null || true
printf 'vm.swappiness=10\nnet.core.default_qdisc=fq\nnet.ipv4.tcp_congestion_control=bbr\n' > /etc/sysctl.d/99-keeper-vpn.conf
sysctl -p /etc/sysctl.d/99-keeper-vpn.conf >/dev/null 2>&1 || true
mkdir -p /etc/systemd/journald.conf.d
printf '[Journal]\nSystemMaxUse=50M\n' > /etc/systemd/journald.conf.d/keeper-vpn.conf
systemctl restart systemd-journald || true

umask 022
apt-get update -qq
apt-get install -y -qq curl ca-certificates iproute2
mkdir -p /etc/apt/keyrings
curl --max-time 30 -fsSL https://sing-box.app/gpg.key -o /etc/apt/keyrings/sagernet.asc
chmod a+r /etc/apt/keyrings/sagernet.asc
cat << 'REPO' > /etc/apt/sources.list.d/sagernet.sources
Types: deb
URIs: https://deb.sagernet.org/
Suites: *
Components: *
Enabled: yes
Signed-By: /etc/apt/keyrings/sagernet.asc
REPO
apt-get update -qq
apt-get install -y -qq sing-box
umask 077

mkdir -m 755 -p /etc/sing-box
printf '%s' '{cert_b64}' | base64 -d > /etc/sing-box/cert.crt
printf '%s' '{key_b64}' | base64 -d > /etc/sing-box/cert.key

cat << 'CFG' > /etc/sing-box/config.json
{{
  "log": {{ "level": "warn", "timestamp": true }},
  "inbounds": [
    {{
      "type": "vless",
      "tag": "vless-reality-in",
      "listen": "0.0.0.0",
      "listen_port": {vless_port},
      "users": [{{ "uuid": "{uuid}", "flow": "xtls-rprx-vision" }}],
      "tls": {{
        "enabled": true,
        "server_name": "{sni}",
        "reality": {{
          "enabled": true,
          "handshake": {{ "server": "{sni}", "server_port": 443 }},
          "private_key": "{private_key}",
          "short_id": ["{short_id}"]
        }}
      }}
    }},
    {{
      "type": "hysteria2",
      "tag": "hy2-in",
      "listen": "0.0.0.0",
      "listen_port": {hy2_port},
      "users": [{{ "password": "{hy2_pass}" }}],
      "masquerade": {{ "type": "proxy", "url": "https://{sni}", "rewrite_host": true }},
      "tls": {{
        "enabled": true,
        "alpn": ["h3"],
        "certificate_path": "/etc/sing-box/cert.crt",
        "key_path": "/etc/sing-box/cert.key"
      }}
    }}
  ],
  "outbounds": [{{ "type": "direct", "tag": "direct" }}],
  "route": {{ "rules": [{{ "action": "sniff" }}, {{ "ip_is_private": true, "action": "reject" }}] }}
}}
CFG

owner=$(systemctl show sing-box -p User --value 2>/dev/null || true)
owner=${{owner:-root}}
if id "$owner" >/dev/null 2>&1; then chown -R "$owner" /etc/sing-box; fi
chmod 600 /etc/sing-box/cert.crt /etc/sing-box/cert.key /etc/sing-box/config.json
sing-box check -c /etc/sing-box/config.json
systemctl enable --now sing-box
sleep 1
systemctl is-active --quiet sing-box
if command -v ufw >/dev/null && ufw status | grep -q 'Status: active'; then
  ufw allow "{vless_port}/tcp" || true
  ufw allow "{hy2_port}/udp" || true
fi
{tail}
"#,
        cert_b64 = s.cert_b64.trim(),
        key_b64 = s.key_b64.trim(),
        vless_port = p.vless_port,
        uuid = s.uuid.trim(),
        sni = p.sni_domain.trim(),
        private_key = s.private_key.trim(),
        short_id = p.reality_short_id.trim(),
        hy2_port = p.hy2_port,
        hy2_pass = s.hy2_pass.trim(),
        tail = tail,
    );

    script.replace("\r\n", "\n").replace('\r', "\n")
}
