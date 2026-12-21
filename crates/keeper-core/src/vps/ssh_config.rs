//! Read file-based OpenSSH profiles without running ssh, Match exec or ProxyCommand.
use super::model::{VpsConfig, VpsSshHost};
use crate::error::CoreError;
use std::path::{Path, PathBuf};

#[derive(Default)]
struct Block {
    names: Vec<String>,
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity: Option<String>,
}

struct Profile {
    target: VpsSshHost,
    identity: Option<PathBuf>,
}

fn parse(text: &str, home: &Path) -> Vec<Profile> {
    let mut blocks = vec![Block {
        names: vec!["*".into()],
        ..Default::default()
    }];
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        let Some((key, rest)) = line.split_once([' ', '\t', '=']) else {
            continue;
        };
        let rest = rest.trim_start_matches([' ', '\t', '=']);
        let value = if let Some(quoted) = rest.strip_prefix('"') {
            quoted.split('"').next().unwrap_or_default()
        } else {
            rest.split_whitespace().next().unwrap_or_default()
        };
        let current = blocks.last_mut().unwrap();
        match key.to_ascii_lowercase().as_str() {
            "host" => blocks.push(Block {
                names: rest
                    .split_whitespace()
                    .take_while(|s| !s.starts_with('#'))
                    .map(|s| s.trim_matches('"').to_owned())
                    .collect(),
                ..Default::default()
            }),
            "match" => blocks.push(Block::default()),
            "hostname" => {
                current
                    .hostname
                    .get_or_insert_with(|| value.to_ascii_lowercase());
            }
            "user" => {
                current.user.get_or_insert_with(|| value.to_owned());
            }
            "port" if current.port.is_none() => current.port = value.parse().ok(),
            "identityfile" => {
                current.identity.get_or_insert_with(|| value.to_owned());
            }
            _ => {}
        }
    }

    let mut profiles = Vec::new();
    for block in &blocks {
        let aliases: Vec<_> = block
            .names
            .iter()
            .filter(|s| !s.is_empty() && !s.contains(['*', '?', '!']))
            .cloned()
            .collect();
        let Some(first) = aliases.first() else {
            continue;
        };
        // OpenSSH uses the first matching value for each setting.
        let matching = || {
            blocks.iter().filter(|b| {
                b.names
                    .iter()
                    .any(|s| s == "*" || s.eq_ignore_ascii_case(first))
            })
        };
        let hostname = matching().find_map(|b| b.hostname.clone());
        let user = matching()
            .find_map(|b| b.user.clone())
            .unwrap_or_else(|| "root".into());
        let port = matching().find_map(|b| b.port).unwrap_or(22);
        let identity = matching().find_map(|b| b.identity.as_deref()).map(|path| {
            if let Some(relative) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
                home.join(relative)
            } else {
                PathBuf::from(path)
            }
        });
        // Without HostName the listed hosts share settings, not a destination.
        let targets = match hostname {
            Some(host) => vec![(host, aliases)],
            None => aliases
                .into_iter()
                .map(|name| (name.to_ascii_lowercase(), vec![name]))
                .collect(),
        };
        for (host, aliases) in targets {
            profiles.push(Profile {
                target: VpsSshHost {
                    aliases,
                    host,
                    user: user.clone(),
                    port,
                },
                identity: identity.clone(),
            });
        }
    }
    profiles
}

fn read(home: &Path) -> Vec<Profile> {
    std::fs::read_to_string(home.join(".ssh/config"))
        .map(|text| parse(&text, home))
        .unwrap_or_default()
}

pub(super) fn hosts() -> Vec<VpsSshHost> {
    std::env::home_dir()
        .map(|home| read(&home).into_iter().map(|p| p.target).collect())
        .unwrap_or_default()
}

pub(super) fn identity(c: &VpsConfig) -> Result<PathBuf, CoreError> {
    let home = std::env::home_dir().ok_or_else(|| CoreError::validation("找不到本机用户目录"))?;
    identity_in(c, &home)
}

fn identity_in(c: &VpsConfig, home: &Path) -> Result<PathBuf, CoreError> {
    let profiles = read(home);
    if let Some(profile) = profiles.iter().find(|p| {
        p.target.host == c.host && p.target.port == c.ssh_port && p.target.user == c.ssh_user
    }) {
        if let Some(path) = &profile.identity {
            return Ok(path.clone());
        }
    } else if profiles.iter().any(|p| p.target.host == c.host) {
        return Err(CoreError::validation("本机 SSH 配置已变化，请重新选择主机"));
    }
    ["id_ed25519", "id_ecdsa", "id_rsa"]
        .iter()
        .map(|name| home.join(".ssh").join(name))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            CoreError::validation(
                "未找到本机 SSH 私钥，请检查 ~/.ssh/config 的 IdentityFile 或选择私钥文件",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_settings_do_not_redirect_distinct_hosts_to_the_first_address() {
        let profiles = parse(
            "Host 203.0.113.10 203.0.113.11\n User ubuntu\n IdentityFile ~/.ssh/shared.pem",
            Path::new("home"),
        );
        let hosts: Vec<_> = profiles.iter().map(|p| p.target.host.as_str()).collect();
        assert_eq!(hosts, ["203.0.113.10", "203.0.113.11"]);
    }

    #[test]
    fn resolves_local_alias_ip_and_identity_without_exposing_key_paths() {
        let home = std::env::temp_dir().join(format!("keeper-hosts-{}", uuid::Uuid::new_v4()));
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(
            ssh.join("config"),
            r#"
Host west-1 203.0.113.8
  HostName 203.0.113.8
  User ubuntu
  IdentityFile ~/.ssh/cloud.pem
  IdentitiesOnly yes
Host east
  HostName = vps.example.com
  port 2222
  IdentityFile "~/.ssh/key with spaces.pem"
Host *
  User admin
"#,
        )
        .unwrap();
        let profiles = read(&home);
        assert_eq!(profiles.len(), 2);
        let first = &profiles[0].target;
        assert_eq!(first.aliases, ["west-1", "203.0.113.8"]);
        assert_eq!(first.host, "203.0.113.8");
        assert_eq!(first.user, "ubuntu");
        assert_eq!(first.port, 22);
        assert!(!serde_json::to_string(first).unwrap().contains("cloud.pem"));
        let mut c = VpsConfig {
            host: first.host.clone(),
            ssh_port: first.port,
            ssh_user: first.user.clone(),
            ..Default::default()
        };
        assert_eq!(identity_in(&c, &home).unwrap(), ssh.join("cloud.pem"));
        assert_eq!(profiles[1].target.user, "admin");
        assert_eq!(profiles[1].target.port, 2222);
        assert_eq!(profiles[1].identity, Some(ssh.join("key with spaces.pem")));
        c.host = "203.0.113.12".into();
        std::fs::write(ssh.join("id_ed25519"), "").unwrap();
        assert_eq!(identity_in(&c, &home).unwrap(), ssh.join("id_ed25519"));
        std::fs::remove_dir_all(home).unwrap();
    }
}
