#!/usr/bin/env bash
set -Eeuo pipefail
umask 077
export LC_ALL=C DEBIAN_FRONTEND=noninteractive
[[ $EUID == 0 ]] || { echo '需要 root 权限' >&2; exit 77; }
fail_env() { echo "环境检查失败，$1" >&2; exit 78; }
[[ -r /etc/os-release ]] || fail_env '无法读取 /etc/os-release，无法识别系统版本'
os=$(sed -n 's/^ID=//p' /etc/os-release | tr -d '"')
release=$(sed -n 's/^VERSION_ID=//p' /etc/os-release | tr -d '"')
system="${os^} ${release:-版本未知}"
[[ -n "$os" ]] || fail_env '/etc/os-release 缺少系统 ID'
case "$os:$release" in
  debian:11|debian:12|debian:13|ubuntu:20.04|ubuntu:22.04|ubuntu:24.04) ;;
  *) fail_env "检测到 $system，仅支持 Debian 11/12/13 或 Ubuntu 20.04/22.04/24.04" ;;
esac
[[ -d /run/systemd/system ]] || fail_env "$system 未运行 systemd"
for tool in apt-get systemctl flock; do
  command -v "$tool" >/dev/null || fail_env "$system 缺少命令 $tool"
done
exec 9>/run/keeper-vps.lock
flock -n 9 || { echo '主机上已有部署运行' >&2; exit 1; }
work=$(mktemp -d)
target=/etc/sing-box
rollback=0
active=0
enabled=0
cleanup() {
  rc=$?
  trap - EXIT INT HUP TERM
  set +e
  if ((rollback)); then
    echo '服务端校验失败，正在恢复原配置' >&2
    systemctl stop sing-box
    for f in config.json cert.crt cert.key; do
      if [[ -f "$work/backup/$f" ]]; then
        cp -p "$work/backup/$f" "$target/$f" || echo '恢复文件失败' >&2
      else
        rm -f -- "$target/$f"
      fi
    done
    if ((enabled==0)); then systemctl disable sing-box >/dev/null 2>&1; fi
    if ((active)); then systemctl restart sing-box || echo '原服务重启失败，请人工检查' >&2; fi
  fi
  [[ -z "${stage:-}" ]] || rm -rf -- "$stage"
  rm -rf -- "$work"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT HUP TERM

cat >"$work/input" <<'KEEPER_KV'
__KEEPER_INPUT__
KEEPER_KV
UUID='' PRIVATE_KEY='' PUBLIC_KEY='' SHORT_ID='' HY2_PASS='' CERT_B64='' KEY_B64=''
# Split only at the first '='. Bash field splitting can strip a single Base64 pad.
while IFS= read -r entry; do
  k=${entry%%=*}
  v=${entry#*=}
  case "$k" in
    VLESS_PORT|HY2_PORT|SNI_DOMAIN|HOST|OPTIMIZE|KEEP_CLIENT|UUID|PRIVATE_KEY|PUBLIC_KEY|SHORT_ID|HY2_PASS|CERT_B64|KEY_B64) printf -v "$k" '%s' "$v" ;;
    *) echo '部署参数不受支持' >&2; exit 1 ;;
  esac
done <"$work/input"
rm -f -- "$work/input"
[[ "${1:-}" != --skip-system-opt ]] || OPTIMIZE=0
[[ $VLESS_PORT =~ ^[1-9][0-9]{0,4}$ && $HY2_PORT =~ ^[1-9][0-9]{0,4}$ && $SNI_DOMAIN =~ ^[a-zA-Z0-9.-]+$ ]]
((VLESS_PORT<=65535 && HY2_PORT<=65535))
echo '@@KEEPER_STAGE:1/6:system_optimize@@'
if [[ $OPTIMIZE == 1 ]]; then
  if ! swapon --show --noheadings | grep -q . && [[ ! -e /swapfile && ! -L /swapfile ]]; then
    if (set -o noclobber; : >/swapfile); then
      if (fallocate -l 1G /swapfile || dd if=/dev/zero of=/swapfile bs=1M count=1024 status=none) &&
         chmod 600 /swapfile && mkswap /swapfile >/dev/null && swapon /swapfile; then
        grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >>/etc/fstab
      else
        rm -f -- /swapfile
        echo '跳过无法启用的 Swap'
      fi
    fi
  fi
  printf 'vm.swappiness=10\nnet.core.default_qdisc=fq\nnet.ipv4.tcp_congestion_control=bbr\n' >/etc/sysctl.d/99-keeper-vpn.conf
  sysctl -p /etc/sysctl.d/99-keeper-vpn.conf >/dev/null || echo '部分内核参数不受支持'
  mkdir -p /etc/systemd/journald.conf.d
  printf '[Journal]\nSystemMaxUse=50M\n' >/etc/systemd/journald.conf.d/keeper-vpn.conf
  systemctl restart systemd-journald || true
fi
echo '@@KEEPER_STAGE:2/6:install@@'
umask 022
apt-get update -qq
apt-get install -y -qq curl openssl ca-certificates iproute2
if ! command -v sing-box >/dev/null; then
  mkdir -p /etc/apt/keyrings
  curl --max-time 30 -fsSL https://sing-box.app/gpg.key -o "$work/sagernet.asc"
  install -m 644 "$work/sagernet.asc" /etc/apt/keyrings/sagernet.asc
  cat >/etc/apt/sources.list.d/sagernet.sources <<'REPO'
Types: deb
URIs: https://deb.sagernet.org/
Suites: *
Components: *
Enabled: yes
Signed-By: /etc/apt/keyrings/sagernet.asc
REPO
  apt-get update -qq
  apt-get install -y -qq sing-box
fi
umask 077
version=$(sing-box version | awk 'NR==1 {print $3}')
[[ $version =~ ^[a-zA-Z0-9.+-]+$ ]]
echo '@@KEEPER_STAGE:3/6:credentials@@'
if [[ -z "$UUID" ]]; then
  UUID=$(sing-box generate uuid)
  pair=$(sing-box generate reality-keypair)
  PRIVATE_KEY=$(printf '%s\n' "$pair" | awk '/PrivateKey:/ {print $2}')
  PUBLIC_KEY=$(printf '%s\n' "$pair" | awk '/PublicKey:/ {print $2}')
  SHORT_ID=$(openssl rand -hex 8)
  HY2_PASS=$(openssl rand -hex 16)
  openssl ecparam -name prime256v1 -genkey -noout -out "$work/cert.key"
  openssl req -new -x509 -key "$work/cert.key" -out "$work/cert.crt" -days 3650 -subj "/CN=$SNI_DOMAIN" -addext "subjectAltName=DNS:$SNI_DOMAIN"
else
  printf '%s' "$CERT_B64" | base64 -d >"$work/cert.crt"
  printf '%s' "$KEY_B64" | base64 -d >"$work/cert.key"
fi
[[ $PRIVATE_KEY =~ ^[a-zA-Z0-9_-]{43}$ && $PUBLIC_KEY =~ ^[a-zA-Z0-9_-]{43}$ && $SHORT_ID =~ ^[0-9a-fA-F]{2,16}$ && $UUID =~ ^[a-fA-F0-9-]{36}$ && $HY2_PASS =~ ^[a-zA-Z0-9_-]{8,128}$ ]]
fingerprint=$(openssl x509 -in "$work/cert.crt" -outform DER | sha256sum | cut -d' ' -f1)
CERT_B64=$(base64 -w0 "$work/cert.crt")
KEY_B64=$(base64 -w0 "$work/cert.key")
echo '@@KEEPER_STAGE:4/6:service@@'
if [[ ! -d "$target" ]]; then mkdir -m 755 -p "$target"; fi
mkdir -p "$work/backup"
stage=$(mktemp -d "$target/.keeper-XXXXXXXX")
systemctl is-active --quiet sing-box && active=1
systemctl is-enabled --quiet sing-box && enabled=1
for file in config.json cert.crt cert.key; do
  [[ ! -L "$target/$file" ]] || { echo '配置为符号链接，停止覆盖' >&2; exit 1; }
  if [[ -f "$target/$file" ]]; then cp -p "$target/$file" "$work/backup/"; fi
done
# Stage on the destination filesystem so the final config rename is atomic.
cat >"$stage/config.json.new" <<JSON
{
  "log":{"level":"warn","timestamp":true},
  "inbounds":[
    {"type":"vless","tag":"vless-in","listen":"0.0.0.0","listen_port":$VLESS_PORT,
     "users":[{"uuid":"$UUID","flow":"xtls-rprx-vision"}],
     "tls":{"enabled":true,"server_name":"$SNI_DOMAIN","reality":{"enabled":true,
       "handshake":{"server":"$SNI_DOMAIN","server_port":443},"private_key":"$PRIVATE_KEY","short_id":["$SHORT_ID"]}}},
    {"type":"hysteria2","tag":"hy2-in","listen":"0.0.0.0","listen_port":$HY2_PORT,
     "users":[{"password":"$HY2_PASS"}],
     "masquerade":{"type":"proxy","url":"https://$SNI_DOMAIN","rewrite_host":true},
     "tls":{"enabled":true,"alpn":["h3"],"certificate_path":"$target/cert.crt","key_path":"$target/cert.key"}}
  ],
  "outbounds":[{"type":"direct","tag":"direct"}],
  "route":{"rules":[{"action":"sniff"},{"ip_is_private":true,"action":"reject"}]}
}
JSON
owner=$(systemctl show sing-box -p User --value)
owner=${owner:-root}
for file in cert.crt cert.key; do install -m 600 -o "$owner" "$work/$file" "$stage/$file"; done
chown "$owner" "$stage/config.json.new"
rollback=1
mv -f "$stage/cert.crt" "$stage/cert.key" "$target/"
sing-box check -c "$stage/config.json.new" >"$work/check" 2>&1 || { echo 'sing-box check 失败，检查版本、证书与入站配置' >&2; exit 1; }
mv -f "$stage/config.json.new" "$target/config.json"
systemctl enable sing-box
systemctl restart sing-box
echo '@@KEEPER_STAGE:5/6:loopback@@'
ok=0
for attempt in 1 2 3; do
  sleep 1
  if systemctl is-active --quiet sing-box && ss -ulnp "sport = :$HY2_PORT" | grep -q sing-box &&
      ss -tlnp "sport = :$VLESS_PORT" | grep -q sing-box &&
      curl --noproxy '*' --max-time 7 -sS --resolve "$SNI_DOMAIN:$VLESS_PORT:127.0.0.1" "https://$SNI_DOMAIN:$VLESS_PORT/" -o /dev/null; then
    ok=1; break
  fi
done
((ok)) || { echo '服务端回环自检失败' >&2; exit 1; }
rollback=0
if command -v ufw >/dev/null && ufw status | grep -q 'Status: active'; then
  ufw allow "$VLESS_PORT/tcp" || echo '请手动放行 TCP'
  ufw allow "$HY2_PORT/udp" || echo '请手动放行 UDP'
fi
if [[ $KEEP_CLIENT == 1 ]] && mkdir -p -m 700 /root/vpn-client-configs; then
  printf 'vless://%s@%s:%s?encryption=none&flow=xtls-rprx-vision&security=reality&sni=%s&fp=chrome&pbk=%s&sid=%s&type=tcp\nhysteria2://%s@%s:%s/?sni=%s&insecure=0&pinSHA256=%s\n' "$UUID" "$HOST" "$VLESS_PORT" "$SNI_DOMAIN" "$PUBLIC_KEY" "$SHORT_ID" "$HY2_PASS" "$HOST" "$HY2_PORT" "$SNI_DOMAIN" "$fingerprint" >"$work/links"
  install -m 600 "$work/links" /root/vpn-client-configs/shadowrocket-links.txt || echo '客户端链接未保存'
fi
if [[ "${1:-}" == --manual ]]; then
  echo '客户端链接保存在 /root/vpn-client-configs/shadowrocket-links.txt'
  exit 0
fi
echo '@@KEEPER_RESULT_JSON_BEGIN@@'
printf '{"uuid":"%s","privateKey":"%s","publicKey":"%s","shortId":"%s","hy2Pass":"%s","certFingerprint":"%s","certB64":"%s","keyB64":"%s","singBoxVersion":"%s"}\n' "$UUID" "$PRIVATE_KEY" "$PUBLIC_KEY" "$SHORT_ID" "$HY2_PASS" "$fingerprint" "$CERT_B64" "$KEY_B64" "$version"
echo '@@KEEPER_RESULT_JSON_END@@'
