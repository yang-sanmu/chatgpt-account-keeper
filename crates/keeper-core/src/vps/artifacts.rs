use super::{model::*, store::encode, validate};
use crate::{error::CoreError, network::yaml_codec::emit_json_as_yaml, KeeperCore};
use base64::{engine::general_purpose::STANDARD, Engine};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use qrcode::{render::svg, QrCode};
use serde_json::{json, Value};
use std::net::Ipv4Addr;

const PROVIDER: &str = include_str!("../../scripts/clash-verge-provider-override.js");

pub(crate) fn clients(c: &VpsConfig, d: &Deployment) -> [Value; 2] {
    [
        json!({"name":format!("{}-Reality",c.tag),"type":"vless","server":c.host,"port":c.vless_port,"uuid":d.uuid,"udp":true,"network":"tcp","tls":true,"flow":"xtls-rprx-vision","packet-encoding":"xudp","servername":c.sni_domain,"client-fingerprint":"chrome","reality-opts":{"public-key":d.public_key,"short-id":d.short_id}}),
        json!({"name":format!("{}-Hy2",c.tag),"type":"hysteria2","server":c.host,"port":c.hy2_port,"password":d.hy2_pass,"sni":c.sni_domain,"alpn":["h3"],"skip-cert-verify":false,"fingerprint":d.cert_fingerprint}),
    ]
}
fn links(c: &VpsConfig, d: &Deployment) -> Vec<String> {
    let enc = |s: &str| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string();
    vec![
        format!("vless://{}@{}:{}?encryption=none&flow=xtls-rprx-vision&security=reality&sni={}&fp=chrome&pbk={}&sid={}&type=tcp#{}-Reality",d.uuid,c.host,c.vless_port,c.sni_domain,d.public_key,d.short_id,enc(&c.tag)),
        format!("hysteria2://{}@{}:{}/?sni={}&alpn=h3&insecure=0&pinSHA256={}#{}-Hy2",enc(&d.hy2_pass),c.host,c.hy2_port,c.sni_domain,d.cert_fingerprint,enc(&c.tag))
    ]
}

fn full_yaml(nodes: &[Value], r: &VpsRender) -> Result<String, CoreError> {
    let mut filters = vec![
        "*.lan".to_string(),
        "*.local".into(),
        "+.home.arpa".into(),
        "time.*.com".into(),
        "ntp.*.com".into(),
    ];
    let mut policy = json!({"rule-set:private_domain":["system"],"rule-set:cn_domain":["https://223.5.5.5/dns-query"]});
    let mut rules = vec![];
    let mut excludes = vec![
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "169.254.0.0/16",
    ];
    for domain in &r.domains {
        if !validate::domain(domain) {
            return Err(CoreError::validation("内网域名格式不正确"));
        }
        let key = format!("+.{domain}");
        policy[&key] = json!(["system"]);
        filters.push(key);
        rules.push(format!("DOMAIN-SUFFIX,{domain},DIRECT"));
    }
    for net in &r.networks {
        if !net.split_once('/').is_some_and(|(addr, mask)| {
            addr.parse::<Ipv4Addr>().is_ok() && mask.parse::<u8>().is_ok_and(|m| m > 0 && m <= 32)
        }) {
            return Err(CoreError::validation("请输入有效的 IPv4 CIDR 排除网段"));
        }
        excludes.push(net);
    }
    rules.extend(
        excludes
            .iter()
            .map(|n| format!("IP-CIDR,{n},DIRECT,no-resolve")),
    );
    rules.extend(
        [
            "IP-CIDR,1.1.1.1/32,Proxy,no-resolve",
            "IP-CIDR,8.8.8.8/32,Proxy,no-resolve",
            "RULE-SET,private_domain,DIRECT",
            "RULE-SET,private_ip,DIRECT,no-resolve",
            "RULE-SET,cn_domain,DIRECT",
            "RULE-SET,cn_ip,DIRECT",
            "MATCH,Proxy",
        ]
        .map(String::from),
    );
    let mut providers = json!({});
    for (n, kind, behavior, code) in [
        ("private_domain", "geosite", "domain", "private"),
        ("private_ip", "geoip", "ipcidr", "private"),
        ("cn_domain", "geosite", "domain", "cn"),
        ("cn_ip", "geoip", "ipcidr", "cn"),
    ] {
        providers[n] = json!({"type":"http","format":"mrs","behavior":behavior,"interval":86400,"path":format!("./ruleset/{n}.mrs"),"url":format!("https://testingcf.jsdelivr.net/gh/MetaCubeX/meta-rules-dat@meta/geo/{kind}/{code}.mrs")});
    }
    let names: Vec<_> = nodes.iter().map(|n| &n["name"]).collect();
    emit_json_as_yaml(&json!({
        "mixed-port":7890,"mode":"rule","log-level":"warning","allow-lan":false,"ipv6":false,
        "proxies":nodes,"proxy-groups":[{"name":"Proxy","type":"select","proxies":names}],
        "sniffer":{"enable":true,"force-dns-mapping":true,"parse-pure-ip":true,"override-destination":true,"sniff":{"HTTP":{"ports":[80,"8080-8880"]},"TLS":{"ports":[443,8443]},"QUIC":{"ports":[443,8443]}},"skip-domain":filters},
        "tun":{"enable":true,"stack":"mixed","auto-route":true,"strict-route":true,"auto-detect-interface":true,"dns-hijack":["any:53","tcp://any:53"],"route-exclude-address":excludes},
        "dns":{"enable":true,"listen":"127.0.0.1:1053","ipv6":false,"enhanced-mode":"fake-ip","fake-ip-range":"198.18.0.1/16","respect-rules":true,"use-system-hosts":true,"default-nameserver":["223.5.5.5","119.29.29.29"],"proxy-server-nameserver":["https://223.5.5.5/dns-query"],"direct-nameserver":["system"],"direct-nameserver-follow-policy":true,"fake-ip-filter":filters,"nameserver-policy":policy,"nameserver":["https://1.1.1.1/dns-query","https://8.8.8.8/dns-query"]},
        "rule-providers":providers,"rules":rules
    }))
}
fn render(
    c: &VpsConfig,
    d: &Deployment,
    nodes: &[Value],
    r: &VpsRender,
) -> Result<VpsArtifacts, CoreError> {
    let links = links(c, d);
    let mut qr_codes = Vec::new();
    for link in &links {
        let code = QrCode::new(link).map_err(|_| CoreError::validation("链接超过二维码容量"))?;
        let image = code
            .render::<svg::Color>()
            .quiet_zone(true)
            .min_dimensions(256, 256)
            .build();
        qr_codes.push(format!(
            "data:image/svg+xml;base64,{}",
            STANDARD.encode(image)
        ));
    }
    let js = format!(
        r#"function main(config) {{
  const nodes = {};
  const names = nodes.map(n => n.name);
  config.proxies = [...(config.proxies || []).filter(n => !names.includes(n.name)), ...nodes];
  for (const group of config["proxy-groups"] || []) {{
    if (group.type === "select" && !["DIRECT", "REJECT"].includes(group.proxies?.[0]))
      group.proxies = [...new Set([...(group.proxies || []), ...names])];
  }}
  return config;
}}"#,
        encode(&nodes)?
    );
    let mut snippet = String::new();
    for n in nodes {
        snippet.push_str(&format!("{},\n", encode(n)?));
    }
    let yaml = emit_json_as_yaml(&json!(nodes))?
        .lines()
        .map(|l| format!("  {l}\n"))
        .collect::<String>();
    let summary=format!("{}  {}\n防火墙放行 TCP {} / {}，UDP {}\nSNI {}:443\nsing-box {}\n{}\n\ncurl -I --resolve {}:{}:{} https://{}:{}\n",c.tag,c.host,c.ssh_port,c.vless_port,c.hy2_port,c.sni_domain,d.sing_box_version,links.join("\n"),c.sni_domain,c.vless_port,c.host,c.sni_domain,c.vless_port);
    let files = [
        ("summary.txt", summary),
        ("clash-verge-override.js", js),
        ("clash-verge-node-snippet.js", snippet),
        ("vps-nodes-snippet.yaml", yaml),
        ("clash-verge-provider-override.js", PROVIDER.to_string()),
        ("clash-mihomo-full.yaml", full_yaml(nodes, r)?),
        ("shadowrocket-links.txt", links.join("\n")),
    ]
    .into_iter()
    .map(|(name, content)| VpsFile {
        name: name.into(),
        content,
    })
    .collect();
    Ok(VpsArtifacts {
        files,
        links,
        qr_codes,
    })
}
impl KeeperCore {
    pub(crate) fn vps_clients(
        &self,
        r: &VpsRender,
    ) -> Result<(VpsConfig, Deployment, Vec<Value>), CoreError> {
        let repo = self.lock_repo()?;
        let current = repo.vps_node(&r.id)?;
        let d = repo.vps_credentials(&r.id, &self.sealing)?;
        let mut nodes = clients(&current.config, &d).to_vec();
        if r.merge {
            for n in repo.vps_nodes(None)? {
                if n.id != r.id && n.has_credentials && n.deploy_status == "deployed" {
                    nodes.extend(clients(
                        &n.config,
                        &repo.vps_credentials(&n.id, &self.sealing)?,
                    ));
                }
            }
        }
        Ok((current.config, d, nodes))
    }
    pub fn vps_render(&self, r: VpsRender) -> Result<VpsArtifacts, CoreError> {
        let (c, d, nodes) = self.vps_clients(&r)?;
        render(&c, &d, &nodes, &r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn seven_files_and_roundtrip() {
        let c = VpsConfig {
            tag: "东京".into(),
            host: "203.0.113.10".into(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "example.com".into(),
            ..Default::default()
        };
        let d = Deployment {
            uuid: uuid::Uuid::new_v4().to_string(),
            public_key: "A".repeat(43),
            private_key: "private-never-export".into(),
            hy2_pass: "test@+:word".into(),
            short_id: "abcd".into(),
            cert_fingerprint: "ab".repeat(32),
            key_b64: "key-never-export".into(),
            cert_b64: String::new(),
            sing_box_version: "1.13".into(),
        };
        let r = VpsRender {
            domains: vec!["corp.example.com".into()],
            ..Default::default()
        };
        let a = render(&c, &d, &clients(&c, &d), &r).unwrap();
        assert_eq!(a.files.len(), 7);
        assert!(a.files.iter().all(|f| !f.content.contains("never-export")));
        assert!(a.files[5].content.contains("corp.example.com"));
        assert!(a
            .qr_codes
            .iter()
            .all(|s| s.starts_with("data:image/svg+xml;base64,")));
        let parsed =
            crate::network::custom_proxy::parse_custom_config_input(&a.links.join("\n")).unwrap();
        assert_eq!(parsed.nodes[0].name, "东京-Reality");
        assert_eq!(parsed.nodes[0].raw["uuid"], d.uuid);
        assert_eq!(parsed.nodes[1].raw["password"], d.hy2_pass);
        assert_eq!(parsed.nodes[1].raw["fingerprint"], d.cert_fingerprint);

        // Optional validation with the same binary used in the packaged app.
        if let Some(bin) = std::env::var_os("KEEPER_TEST_MIHOMO") {
            let dir = std::env::temp_dir().join(format!("keeper-yaml-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join("config.yaml");
            std::fs::write(&path, &a.files[5].content).unwrap();
            let output = std::process::Command::new(bin)
                .arg("-t")
                .arg("-d")
                .arg(&dir)
                .arg("-f")
                .arg(&path)
                .output();
            std::fs::remove_dir_all(&dir).unwrap();
            let output = output.unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    }
}
