use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::model::*;
use crate::error::CoreError;
use crate::vps::clash_pool::{private_dir, write_private};
use crate::KeeperCore;

fn io_err(e: std::io::Error) -> CoreError {
    CoreError::internal(format!("读写交付文件失败：{e}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn atomic_write(p: &Path, data: &[u8]) -> Result<(), CoreError> {
    let tmp = p.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = write_private(&tmp, data).and_then(|_| fs::rename(&tmp, p).map_err(io_err));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub(crate) fn default_clash_script_path() -> Option<PathBuf> {
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home().map(|h| h.join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".config")))
    }?;
    Some(base.join("io.github.clash-verge-rev.clash-verge-rev/profiles/Script.js"))
}

pub(crate) fn droplet_proxy_clients(
    droplet: &DoDropletView,
    resolved: &DoPresetResolved,
    index: usize,
    prefix: &str,
) -> Option<[Value; 2]> {
    let ip = droplet.public_ipv4.as_deref()?.trim();
    if ip.is_empty() {
        return None;
    }
    let p = &resolved.preset;
    let s = &resolved.secrets;
    let suffix = ip.split('.').skip(2).collect::<Vec<_>>().join(".");
    let region_upper = droplet.region.to_ascii_uppercase();
    let tag = format!("{prefix}-{region_upper}-{:02}({suffix})", index + 1);
    Some([
        json!({
            "name": format!("{tag}-VLESS"),
            "type": "vless",
            "server": ip,
            "port": p.vless_port,
            "uuid": s.uuid,
            "network": "tcp",
            "udp": true,
            "packet-encoding": "xudp",
            "flow": "xtls-rprx-vision",
            "tls": true,
            "servername": p.sni_domain,
            "client-fingerprint": "chrome",
            "reality-opts": {
                "public-key": p.reality_public_key,
                "short-id": p.reality_short_id,
            }
        }),
        json!({
            "name": format!("{tag}-Hy2"),
            "type": "hysteria2",
            "server": ip,
            "port": p.hy2_port,
            "password": s.hy2_pass,
            "sni": p.sni_domain,
            "alpn": ["h3"],
            "skip-cert-verify": false,
            "fingerprint": p.cert_fingerprint,
        }),
    ])
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// 生成完整的 Clash Verge Rev 扩展覆写脚本（完整自包含，绝不包含服务端私钥 privateKey / keyB64）。
pub(crate) fn render_clash_override_script(
    droplets: &[&DoDropletView],
    resolved: &DoPresetResolved,
    settings: &DoPoolSettings,
    render: &DoPoolRenderInput,
) -> Result<String, CoreError> {
    let p = &resolved.preset;
    let s = &resolved.secrets;
    let prefix = render
        .name_prefix
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(&settings.script_name_prefix);
    let group_name = render
        .dedicated_group_name
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(&settings.dedicated_group_name);

    let mut seen_ips = HashSet::new();
    let mut unique_nodes: Vec<(&str, &str, &str)> = Vec::new();
    for d in droplets {
        if let Some(ip) = d
            .public_ipv4
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            if seen_ips.insert(ip.to_string()) {
                unique_nodes.push((ip, d.region.as_str(), d.account_name.as_str()));
            }
        }
    }

    let ip_lines = if unique_nodes.is_empty() {
        "    // 暂无运行中实例，部署后自动填入".to_string()
    } else {
        unique_nodes
            .iter()
            .map(|(ip, region, acc)| format!("    \"{ip}\", // {region} · {acc}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let region_map_entries: Vec<String> = unique_nodes
        .iter()
        .map(|(ip, region, _)| {
            format!(
                "    {}: {},",
                serde_json::to_string(ip).unwrap_or_default(),
                serde_json::to_string(&region.to_ascii_uppercase()).unwrap_or_default()
            )
        })
        .collect();
    let region_map_body = region_map_entries.join("\n");

    let hy2_block = if render.include_hy2 {
        format!(
            r#",
      {{
        name: `${{tag}}-Hy2`,
        type: "hysteria2",
        server: ip,
        port: {hy2_port},
        password: {hy2_pass},
        sni: {sni},
        alpn: ["h3"],
        "skip-cert-verify": false,
        fingerprint: {cert_fp}
      }}"#,
            hy2_port = p.hy2_port,
            hy2_pass = serde_json::to_string(&s.hy2_pass).unwrap_or_default(),
            sni = serde_json::to_string(&p.sni_domain).unwrap_or_default(),
            cert_fp = serde_json::to_string(&p.cert_fingerprint).unwrap_or_default(),
        )
    } else {
        String::new()
    };

    let dedicated_group_block = if render.create_dedicated_group {
        let gname_json =
            serde_json::to_string(group_name).unwrap_or_else(|_| "\"DO 节点池\"".into());
        format!(
            r#"
  // 2.5 可选：创建或更新独立的 DO 节点池策略组
  const dedicatedGroupName = {gname_json};
  if (myNames.length > 0 && Array.isArray(config["proxy-groups"])) {{
    const existingIdx = config["proxy-groups"].findIndex((g) => g.name === dedicatedGroupName);
    const dedicatedGroup = {{
      name: dedicatedGroupName,
      type: "select",
      proxies: [...myNames],
    }};
    if (existingIdx >= 0) {{
      config["proxy-groups"][existingIdx] = dedicatedGroup;
    }} else {{
      config["proxy-groups"].unshift(dedicatedGroup);
    }}
  }}
"#
        )
    } else {
        String::new()
    };

    let script = format!(
        r#"// 由 ChatGPT Account Keeper · DO 节点池自动生成（仅含客户端凭据，不含服务端私钥）
function main(config) {{
  // ====== DO 节点池公网 IP 列表（可直接手动增删或通过客户端一键同步） ======
  const poolIPs = [
{ip_lines}
  ];
  const ipRegionMap = {{
{region_map_body}
  }};
  // ============================================================================

  const namePrefix = {prefix_json};
  const uniqueIPs = [...new Set(poolIPs.map((ip) => ip.trim()).filter(Boolean))];
  const myProxies = uniqueIPs.flatMap((ip, idx) => {{
    const suffix = ip.split(".").slice(-2).join(".");
    const region = ipRegionMap[ip] || "DO";
    const seq = String(idx + 1).padStart(2, "0");
    const tag = `${{namePrefix}}-${{region}}-${{seq}}(${{suffix}})`;
    return [
      {{
        name: `${{tag}}-VLESS`,
        type: "vless",
        server: ip,
        port: {vless_port},
        uuid: {uuid_json},
        network: "tcp",
        udp: true,
        "packet-encoding": "xudp",
        flow: "xtls-rprx-vision",
        tls: true,
        servername: {sni_json},
        "client-fingerprint": "chrome",
        "reality-opts": {{
          "public-key": {pubkey_json},
          "short-id": {shortid_json}
        }}
      }}{hy2_block}
    ];
  }});

  // 如以后还有其他不同密钥的独立 VPS，直接追加到这个数组里
  const extraProxies = [];

  const allCustomProxies = [...myProxies, ...extraProxies];
  const myNames = allCustomProxies.map((p) => p.name);

  // 1. 将所有自建节点加入总节点列表（去重后置顶）
  config.proxies = [
    ...allCustomProxies,
    ...(config.proxies || []).filter((p) => !myNames.includes(p.name))
  ];
{dedicated_group_block}
  // 2. 自动注入到现有订阅的代理选择组中
  // 若策略组开启了 include-all / include-all-proxies，内核会自动收录 config.proxies，
  // 绝不能再重复写入 group.proxies（否则会出现每个 IP 双份节点，且会污染带 filter 的机场组）
  if (Array.isArray(config["proxy-groups"])) {{
    const hasIncludeAllGroup = config["proxy-groups"].some(
      (g) => g["include-all"] || g["include-all-proxies"]
    );
    config["proxy-groups"] = config["proxy-groups"].map((group) => {{
      if (group.type !== "select") {{
        return group;
      }}
      if (group["include-all"] || group["include-all-proxies"] || hasIncludeAllGroup) {{
        return group;
      }}
      const existing = Array.isArray(group.proxies) ? group.proxies : [];
      if (existing[0] === "DIRECT" || existing[0] === "REJECT") {{
        return group;
      }}
      const rest = existing.filter((name) => !myNames.includes(name));
      group.proxies = [...rest, ...myNames];
      return group;
    }});
  }}

  return config;
}}
"#,
        ip_lines = ip_lines,
        region_map_body = region_map_body,
        prefix_json = serde_json::to_string(prefix).unwrap_or_else(|_| "\"[自建] DO\"".into()),
        vless_port = p.vless_port,
        uuid_json = serde_json::to_string(&s.uuid).unwrap_or_default(),
        sni_json = serde_json::to_string(&p.sni_domain).unwrap_or_default(),
        pubkey_json = serde_json::to_string(&p.reality_public_key).unwrap_or_default(),
        shortid_json = serde_json::to_string(&p.reality_short_id).unwrap_or_default(),
        hy2_block = hy2_block,
        dedicated_group_block = dedicated_group_block,
    );

    Ok(script)
}

/// 替换已有 `Script.js` 中的 IP 数组（兼容原版 `mumbaiIPs` 以及本程序生成的 `poolIPs` / `doPoolIPs`）。
pub(crate) fn replace_ips_in_existing_script(
    content: &str,
    ips: &[String],
) -> Result<(String, String), CoreError> {
    let re = Regex::new(r"(?s)(const\s+(mumbaiIPs|poolIPs|doPoolIPs)\s*=\s*\[).*?(\];)")
        .map_err(|e| CoreError::internal(format!("初始化脚本替换正则失败：{e}")))?;
    let Some(caps) = re.captures(content) else {
        return Err(CoreError::validation(
            "未在目标 Script.js 中找到 const mumbaiIPs / poolIPs / doPoolIPs = [...] 数组，请切换为「覆盖完整脚本」模式",
        ));
    };
    let var_name = caps
        .get(2)
        .map(|m| m.as_str())
        .unwrap_or("poolIPs")
        .to_string();
    let new_items = if ips.is_empty() {
        "\n  ".to_string()
    } else {
        format!(
            "\n{}\n  ",
            ips.iter()
                .map(|ip| format!("    \"{ip}\","))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    let updated = re
        .replace(content, format!("${{1}}{new_items}${{3}}"))
        .into_owned();
    Ok((updated, var_name))
}

fn verify_js_syntax_if_node_available(path: &Path) -> Result<(), CoreError> {
    let mut cmd = Command::new("node");
    cmd.arg("--check").arg(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            Err(CoreError::validation(format!(
                "Script.js 语法校验失败，已自动回滚：{stderr}"
            )))
        }
        Err(_) => Ok(()), // 本机未安装 node 时不阻断写入
    }
}

impl KeeperCore {
    pub fn do_pool_render_artifacts(
        &self,
        input: DoPoolRenderInput,
    ) -> Result<DoPoolArtifacts, CoreError> {
        let repo = self.lock_repo()?;
        let settings = repo.do_pool_settings()?;
        let droplets = {
            let all = repo.do_droplets_all()?;
            let filter_ids: HashSet<&str> = input.account_ids.iter().map(String::as_str).collect();
            let bt = input
                .batch_tag
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            all.into_iter()
                .filter(|d| !d.is_temp_mother)
                .filter(|d| filter_ids.is_empty() || filter_ids.contains(d.account_id.as_str()))
                .filter(|d| bt.is_none_or(|b| d.batch_tag.as_deref() == Some(b)))
                .collect::<Vec<_>>()
        };

        let mut seen_ips = HashSet::new();
        let mut unique_ips = Vec::new();
        for d in &droplets {
            if let Some(ip) = d
                .public_ipv4
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if seen_ips.insert(ip.to_string()) {
                    unique_ips.push(ip.to_string());
                }
            }
        }

        let ips_plain = if unique_ips.is_empty() {
            String::new()
        } else {
            format!("{}\n", unique_ips.join("\n"))
        };
        let ips_clash_array = if unique_ips.is_empty() {
            String::new()
        } else {
            format!(
                "{}\n",
                unique_ips
                    .iter()
                    .map(|ip| format!("    \"{ip}\","))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };

        let mut csv =
            String::from("ip,account,dropletName,region,size,batchTag,status,createdAt\n");
        for d in &droplets {
            csv.push_str(&format!(
                "{},{},{},{},{},{},{},{}\n",
                csv_escape(d.public_ipv4.as_deref().unwrap_or("")),
                csv_escape(&d.account_name),
                csv_escape(&d.name),
                csv_escape(&d.region),
                csv_escape(&d.size_slug),
                csv_escape(d.batch_tag.as_deref().unwrap_or("")),
                csv_escape(&d.status),
                csv_escape(d.created_at.as_deref().unwrap_or("")),
            ));
        }

        let distinct_presets: Vec<String> = {
            let mut seen = HashSet::new();
            let mut list = Vec::new();
            for d in &droplets {
                if let Some(ref pid) = d.preset_id {
                    if seen.insert(pid.clone()) {
                        list.push(pid.clone());
                    }
                }
            }
            list
        };
        if distinct_presets.len() > 1 {
            return Err(CoreError::validation(
                "当前筛选范围包含多套不同预设密钥的实例，请先按批次或账号筛选单一预设实例后再交付",
            ));
        }
        let resolved = if let Some(pid) = distinct_presets.first() {
            Some(repo.do_pool_resolve_preset(pid, &self.sealing)?)
        } else {
            repo.do_pool_active_preset_resolved(&self.sealing).ok()
        };
        let droplet_refs: Vec<&DoDropletView> = droplets.iter().collect();
        let clash_script = match &resolved {
            Some(r) => render_clash_override_script(&droplet_refs, r, &settings, &input)?,
            None => "// 请先在「预设密钥」中生成或导入并激活一套预设密钥，才能生成完整 Clash 覆写脚本。\n".into(),
        };

        let mut sr_links = Vec::new();
        if let Some(ref r) = resolved {
            let enc = |v: &str| utf8_percent_encode(v, NON_ALPHANUMERIC).to_string();
            let prefix = input
                .name_prefix
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or(&settings.script_name_prefix);
            let mut idx = 0usize;
            let mut seen = HashSet::new();
            for d in &droplets {
                let Some(ip) = d
                    .public_ipv4
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                else {
                    continue;
                };
                if !seen.insert(ip.to_string()) {
                    continue;
                }
                idx += 1;
                let suffix = ip.split('.').skip(2).collect::<Vec<_>>().join(".");
                let tag = format!(
                    "{prefix}-{}-{idx:02}({suffix})",
                    d.region.to_ascii_uppercase()
                );
                sr_links.push(format!(
                    "vless://{}@{}:{}?encryption=none&flow=xtls-rprx-vision&security=reality&sni={}&fp=chrome&pbk={}&sid={}&type=tcp#{}-VLESS",
                    r.secrets.uuid,
                    ip,
                    r.preset.vless_port,
                    r.preset.sni_domain,
                    r.preset.reality_public_key,
                    r.preset.reality_short_id,
                    enc(&tag)
                ));
                if input.include_hy2 {
                    sr_links.push(format!(
                        "hysteria2://{}@{}:{}/?sni={}&alpn=h3&insecure=0&pinSHA256={}#{}-Hy2",
                        enc(&r.secrets.hy2_pass),
                        ip,
                        r.preset.hy2_port,
                        r.preset.sni_domain,
                        r.preset.cert_fingerprint,
                        enc(&tag)
                    ));
                }
            }
        }
        let shadowrocket_links = sr_links.join("\n");

        let masked_accounts_json = repo.do_pool_export_json(
            &self.sealing,
            &DoPoolJsonExportInput {
                mode: "masked".into(),
                confirmed: false,
                account_ids: input.account_ids.clone(),
                batch_tag: input.batch_tag.clone(),
            },
        )?;
        let delivery_json = repo.do_pool_export_json(
            &self.sealing,
            &DoPoolJsonExportInput {
                mode: "delivery".into(),
                confirmed: false,
                account_ids: input.account_ids.clone(),
                batch_tag: input.batch_tag.clone(),
            },
        )?;

        let files = vec![
            DoPoolFile {
                name: "pool-ips.txt".into(),
                content: ips_plain.clone(),
            },
            DoPoolFile {
                name: "pool-ips-clash.txt".into(),
                content: ips_clash_array.clone(),
            },
            DoPoolFile {
                name: "pool-nodes.csv".into(),
                content: csv.clone(),
            },
            DoPoolFile {
                name: "Script.js".into(),
                content: clash_script.clone(),
            },
            DoPoolFile {
                name: "do-accounts-masked.json".into(),
                content: masked_accounts_json.clone(),
            },
            DoPoolFile {
                name: "do-delivery.json".into(),
                content: delivery_json.clone(),
            },
            DoPoolFile {
                name: "shadowrocket-links.txt".into(),
                content: shadowrocket_links.clone(),
            },
        ];

        Ok(DoPoolArtifacts {
            ip_count: unique_ips.len() as u32,
            ips_plain,
            ips_clash_array,
            nodes_csv: csv,
            clash_script,
            shadowrocket_links,
            masked_accounts_json,
            delivery_json,
            files,
        })
    }

    pub fn do_pool_export_json(&self, input: DoPoolJsonExportInput) -> Result<String, CoreError> {
        self.lock_repo()?.do_pool_export_json(&self.sealing, &input)
    }

    pub fn do_pool_export_bundle(
        &self,
        input: DoPoolExportBundleInput,
    ) -> Result<String, CoreError> {
        self.ensure_not_draining()?;
        if input.include_full_accounts_json && !input.confirmed {
            return Err(CoreError::validation(
                "导出完整含密钥账号 JSON 必须确认风险",
            ));
        }
        let base = PathBuf::from(input.folder.trim());
        if !base.is_absolute() || !base.is_dir() {
            return Err(CoreError::validation("请选择有效的导出目录"));
        }
        let artifacts = self.do_pool_render_artifacts(input.render.clone())?;
        let full_json = if input.include_full_accounts_json {
            Some(self.do_pool_export_json(DoPoolJsonExportInput {
                mode: "full_migration".into(),
                confirmed: true,
                account_ids: input.render.account_ids.clone(),
                batch_tag: input.render.batch_tag.clone(),
            })?)
        } else {
            None
        };

        let dir = base.join(format!("do-pool-delivery-{}", Uuid::new_v4().simple()));
        private_dir(&dir)?;
        for f in &artifacts.files {
            write_private(&dir.join(&f.name), f.content.as_bytes())?;
        }
        if let Some(full) = full_json {
            write_private(&dir.join("do-accounts.json"), full.as_bytes())?;
        }
        Ok(dir.to_string_lossy().into_owned())
    }

    pub fn do_pool_clash_sync(
        &self,
        input: DoPoolClashSyncInput,
        expected: Option<DoPoolClashSyncPreview>,
    ) -> Result<DoPoolClashSyncPreview, CoreError> {
        static LOCK: Mutex<()> = Mutex::new(());
        self.ensure_not_draining()?;
        let _guard = LOCK
            .lock()
            .map_err(|_| CoreError::internal("Clash 脚本同步锁不可用"))?;

        let mode = input.mode.trim();
        if !matches!(mode, "full" | "ips_only") {
            return Err(CoreError::validation("同步模式必须为 full 或 ips_only"));
        }

        let settings = self.lock_repo()?.do_pool_settings()?;
        let target_path = input
            .script_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let s = settings.clash_script_path.trim();
                if s.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(s))
                }
            })
            .or_else(default_clash_script_path)
            .ok_or_else(|| {
                CoreError::validation("无法定位 Clash Verge Rev Script.js 路径，请手动指定")
            })?;
        if !target_path.is_absolute() {
            return Err(CoreError::validation("Clash Script.js 路径必须是绝对路径"));
        }

        let artifacts = self.do_pool_render_artifacts(input.render)?;
        let ips: Vec<String> = artifacts
            .ips_plain
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if ips.is_empty() {
            return Err(CoreError::validation("当前没有可同步的运行中公网 IP"));
        }

        let existing_bytes = match fs::symlink_metadata(&target_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_err(e)),
            Ok(m) if m.is_file() && m.len() <= 4_194_304 => {
                Some(fs::read(&target_path).map_err(io_err)?)
            }
            _ => {
                return Err(CoreError::validation(
                    "目标 Script.js 必须是小于 4 MiB 的普通文件",
                ))
            }
        };

        let (output_content, matched_array_name) = if mode == "ips_only" {
            let raw = existing_bytes.as_ref().ok_or_else(|| {
                CoreError::validation(
                    "目标 Script.js 不存在，无法执行「仅替换 IP 数组」，请改用「覆盖完整脚本」",
                )
            })?;
            let text = std::str::from_utf8(raw)
                .map_err(|_| CoreError::validation("现有 Script.js 不是合法 UTF-8 文件"))?;
            let (updated, var_name) = replace_ips_in_existing_script(text, &ips)?;
            (updated, Some(var_name))
        } else {
            // 完整脚本模式必须能解析出单一有效预设（优先匹配筛选实例的实际预设，其次激活预设）
            if artifacts
                .clash_script
                .starts_with("// 请先在「预设密钥」中")
            {
                return Err(CoreError::validation(
                    "尚未激活预设密钥模板，请先在「预设密钥」中生成或导入",
                ));
            }
            (artifacts.clash_script, Some("poolIPs".into()))
        };

        let preview = DoPoolClashSyncPreview {
            path: target_path.to_string_lossy().into_owned(),
            mode: mode.to_string(),
            exists: existing_bytes.is_some(),
            source_sha256: existing_bytes
                .as_deref()
                .map(sha256_hex)
                .unwrap_or_else(|| "missing".into()),
            content_sha256: sha256_hex(output_content.as_bytes()),
            ip_count: ips.len() as u32,
            matched_array_name,
        };

        if let Some(old) = expected {
            let conflict = || CoreError::conflict("目标 Script.js 或节点列表已变化，请重新预览");
            if old.path != preview.path
                || old.mode != preview.mode
                || old.source_sha256 != preview.source_sha256
                || old.content_sha256 != preview.content_sha256
            {
                return Err(conflict());
            }
            if let Some(parent) = target_path.parent() {
                fs::create_dir_all(parent).map_err(io_err)?;
            }
            let backup_path = target_path.with_extension("js.bak");
            if let Some(ref raw) = existing_bytes {
                atomic_write(&backup_path, raw)?;
            }
            atomic_write(&target_path, output_content.as_bytes())?;
            if let Err(err) = verify_js_syntax_if_node_available(&target_path) {
                if let Some(ref raw) = existing_bytes {
                    let _ = atomic_write(&target_path, raw);
                } else {
                    let _ = fs::remove_file(&target_path);
                }
                return Err(err);
            }
        }

        Ok(preview)
    }
}
