use super::{
    manager::Run,
    model::*,
    probe::{timed_out, Route},
    script::Output,
};
use crate::error::{codes, CoreError};
use russh::{
    client::{self, KeyboardInteractiveAuthResponse as Kbd},
    keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyBase64, PublicKeyOrCertificate},
    ChannelMsg,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;

type Pending = Arc<Mutex<Option<(String, String, String)>>>;
struct CheckKey {
    known: Option<String>,
    pending: Pending,
}
impl client::Handler for CheckKey {
    type Error = russh::Error;
    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = key.public_key();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        if self.known.as_ref() == Some(&fingerprint) {
            return Ok(true);
        }
        *self.pending.lock().unwrap() = Some((
            key.algorithm().to_string(),
            fingerprint,
            key.public_key_base64(),
        ));
        Ok(false)
    }
}

fn transport(_: russh::Error) -> CoreError {
    CoreError::proxy_unavailable("SSH 通道异常关闭或握手失败")
}
fn auth() -> CoreError {
    CoreError::new(
        codes::VPS_SSH_AUTH_FAILED,
        "SSH 认证失败，请检查用户、密码、私钥和口令",
        false,
    )
}
fn sudo() -> CoreError {
    CoreError::new(
        codes::VPS_SUDO_REQUIRED,
        "需要有效的 sudo 权限和密码",
        false,
    )
}

async fn connect(
    run: &Run,
    route: &Route,
    s: &VpsSecret,
) -> Result<client::Handle<CheckKey>, CoreError> {
    let c = &run.node.config;
    let known = run.core.lock_repo()?.vps_fingerprint(&c.host, c.ssh_port)?;
    let pending = Pending::default();
    let handler = CheckKey {
        known: known.clone(),
        pending: pending.clone(),
    };
    let config = client::Config {
        inactivity_timeout: Some(Duration::from_secs(135)),
        ..Default::default()
    };
    let stream = route.connect(c.ssh_port).await?;
    let login = client::connect_stream(Arc::new(config), stream, handler).await;
    if let Some((key_type, fingerprint, key)) = pending.lock().unwrap().take() {
        let code = if known.is_some() {
            codes::VPS_HOST_KEY_MISMATCH
        } else {
            codes::VPS_HOST_KEY_UNTRUSTED
        };
        let challenge = VpsChallenge {
            id: run.node.id.clone(),
            host: c.host.clone(),
            port: c.ssh_port,
            key_type,
            fingerprint,
            previous: known,
            nonce: uuid::Uuid::new_v4().to_string(),
        };
        run.core
            .vps
            .pending
            .lock()
            .unwrap()
            .insert(run.node.id.clone(), (challenge, key));
        return Err(CoreError::new(
            code,
            "认证已暂停，请通过云控制台核对 SSH 主机指纹",
            false,
        ));
    }
    let mut client = login.map_err(transport)?;
    run.core.lock_repo()?.connection().execute(
        "UPDATE vps_known_hosts SET last_seen_at=?3 WHERE host=?1 AND port=?2",
        rusqlite::params![c.host, c.ssh_port, crate::storage::repository::now_iso()],
    )?;
    let user = c.ssh_user.as_str();
    let ok = if c.ssh_auth_type == "password" {
        let pass = s
            .password
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(auth)?;
        if client
            .authenticate_password(user, pass)
            .await
            .map_err(transport)?
            .success()
        {
            true
        } else {
            match client
                .authenticate_keyboard_interactive_start(user, None)
                .await
                .map_err(transport)?
            {
                Kbd::Success => true,
                Kbd::InfoRequest { prompts, .. } if prompts.len() == 1 && !prompts[0].echo => {
                    matches!(
                        client
                            .authenticate_keyboard_interactive_respond(vec![pass.into()])
                            .await
                            .map_err(transport)?,
                        Kbd::Success
                    )
                }
                _ => false,
            }
        }
    } else {
        let pem = if c.ssh_auth_type == "key_text" {
            s.private_key_pem.clone().ok_or_else(auth)?
        } else {
            let path = if c.ssh_auth_type == "ssh_config" {
                super::ssh_config::identity(c)?
            } else {
                std::path::PathBuf::from(c.ssh_key_path.as_deref().ok_or_else(|| {
                    CoreError::validation("请选择 SSH 私钥文件（支持 .pem）或使用本机 SSH 配置")
                })?)
            };
            let unreadable = || CoreError::validation("无法读取 SSH 私钥，请检查文件路径和权限");
            let meta = tokio::fs::metadata(&path).await.map_err(|_| unreadable())?;
            if !meta.is_file() || meta.len() > 65536 {
                return Err(unreadable());
            }
            tokio::fs::read_to_string(path)
                .await
                .map_err(|_| unreadable())?
        };
        let pass = s.passphrase.clone();
        let key = tokio::task::spawn_blocking(move || {
            russh::keys::decode_secret_key(
                pem.trim_start_matches('\u{feff}'),
                pass.as_deref().filter(|v| !v.is_empty()),
            )
        })
        .await
        .map_err(|_| auth())?
        .map_err(|_| auth())?;
        let hash = client
            .best_supported_rsa_hash()
            .await
            .map_err(transport)?
            .flatten();
        client
            .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
            .await
            .map_err(transport)?
            .success()
    };
    if !ok {
        return Err(auth());
    }
    Ok(client)
}

pub(crate) async fn run_script(
    run: &Run,
    route: &Route,
    secret: &VpsSecret,
    script: &str,
    old: Option<&Deployment>,
    probe: Option<&mut VpsProbe>,
) -> Result<Option<Deployment>, CoreError> {
    let mut ssh_route = Route {
        ip: route.ip,
        interface: route.interface.clone(),
        proxy: route.proxy.clone(),
    };
    if run.input.system_ssh {
        ssh_route.proxy = Some(
            run.core
                .proxies()
                .get_network_config()?
                .system_proxy
                .server
                .ok_or_else(|| CoreError::validation("没有可用的系统 HTTP 代理"))?,
        );
    }
    let session = timeout(Duration::from_secs(35), connect(run, &ssh_route, secret))
        .await
        .map_err(|_| timed_out())??;
    let c = &run.node.config;
    let need_sudo = c.ssh_user != "root" && (probe.is_none() || c.vless_port < 1024);
    let mut channel = session.channel_open_session().await.map_err(transport)?;
    // Acknowledge privilege escalation before sending any script or clone material.
    // A fixed byte count keeps stdin open so the temporary TLS server can be stopped.
    let runner=format!("bash -c 'set -eu; umask 077; f=$(mktemp); trap \"rm -f -- \\\"$f\\\"\" EXIT; echo @@READY; head -c {} > \"$f\"; test $(wc -c <\"$f\") -eq {}; timeout -k 15 900 bash \"$f\"'",script.len(),script.len());
    let command = if need_sudo {
        format!("sudo -S -p 'KEEPER_SUDO\n' {runner}")
    } else {
        runner
    };
    channel.exec(true, command).await.map_err(transport)?;
    let mut output = Output::new(secret, old);
    let mut status = None;
    let mut env_error = None;
    let mut sent = false;
    let mut answered = false;
    let mut probe = probe;
    let mut tails = [Vec::new(), Vec::new()];
    loop {
        let msg = tokio::select! {
            _=run.cancel.cancelled()=>{
                let _=channel.signal(russh::Sig::TERM).await;
                let _=channel.close().await;
                return Err(run.cancelled())
            }
            msg=timeout(Duration::from_secs(120),channel.wait())=>msg.map_err(|_|timed_out())?
        };
        let (data, index) = match msg {
            Some(ChannelMsg::Data { data }) => (data, 0),
            Some(ChannelMsg::ExtendedData { data, .. }) => (data, 1),
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                status = Some(exit_status);
                continue;
            }
            Some(ChannelMsg::Close) | None => break,
            _ => continue,
        };
        for &b in data.as_ref() {
            if b != b'\n' {
                if tails[index].len() >= 98304 {
                    return Err(CoreError::validation("SSH 响应行过长"));
                }
                tails[index].push(b);
                continue;
            }
            let chunk = std::mem::take(&mut tails[index]);
            let line = String::from_utf8_lossy(&chunk);
            let line = line.trim_end_matches('\r');
            if !sent && index == 1 && need_sudo && line == "KEEPER_SUDO" {
                if answered {
                    return Err(sudo());
                }
                let pw = secret
                    .sudo_password
                    .as_ref()
                    .or(secret.password.as_ref())
                    .ok_or_else(sudo)?;
                channel
                    .data(format!("{pw}\n").as_bytes())
                    .await
                    .map_err(transport)?;
                answered = true;
                continue;
            }
            if !sent && index == 0 && line == "@@READY" {
                channel.data(script.as_bytes()).await.map_err(transport)?;
                if probe.is_none() {
                    channel.eof().await.map_err(transport)?;
                }
                sent = true;
                continue;
            }
            if let (Some(hash), Some(result)) = (line.strip_prefix("@@PIN:"), probe.as_deref_mut())
            {
                if hash.len() != 64 || hex::decode(hash).is_err() {
                    return Err(CoreError::validation("临时证书摘要无效"));
                }
                let response = route.https(c.vless_port, &c.sni_domain, Some(hash)).await;
                let _ = channel.data(&b"stop\n"[..]).await;
                result.http_status = response.as_ref().ok().copied();
                result.tls = match response {
                    Ok(_) => "通过".into(),
                    Err(e) => format!("{} · {}", e.code, e.message),
                };
                continue;
            }
            if let Some(clean) = output.filter(line, index == 1)? {
                if sent && index == 1 && clean.starts_with("环境检查失败，") {
                    env_error = Some(clean.clone());
                }
                if !clean.is_empty() {
                    run.log(&clean, if index == 0 { "stdout" } else { "stderr" })
                }
            }
        }
    }
    match status {
        Some(0) if sent => output.finish(),
        Some(78) => Err(CoreError::new(
            codes::VPS_UNSUPPORTED_OS,
            env_error.unwrap_or_else(|| "远端环境检查失败，请查看部署日志".into()),
            false,
        )),
        Some(124) => Err(timed_out()),
        _ if !sent && need_sudo => Err(sudo()),
        _ => Err(CoreError::new(
            codes::VPS_DEPLOY_FAILED,
            "远端操作失败或中断，请查看脱敏日志并核实服务状态",
            true,
        )),
    }
}
