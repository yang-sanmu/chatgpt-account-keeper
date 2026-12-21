use super::{
    artifacts::clients,
    model::*,
    probe::{timed_out, Route},
    script, ssh,
    store::encode,
    validate,
};
use crate::{
    dto::OperationDto,
    error::{codes, CoreError},
    runtime::{OperationDeclareOptions, OperationHandle, TrackedOutcome},
    storage::repository::now_iso,
    KeeperCore,
};
use rusqlite::params;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
#[path = "ssh_test.rs"]
mod ssh_test;

#[derive(Default)]
pub struct VpsManager {
    active: Mutex<HashMap<String, CancellationToken>>,
    pub(super) pending: Mutex<HashMap<String, (VpsChallenge, String)>>,
}
pub(super) struct Run {
    pub core: Arc<KeeperCore>,
    pub node: VpsNode,
    pub input: VpsStart,
    pub cancel: CancellationToken,
    op: OperationHandle,
    log: Mutex<String>,
}
struct Lease {
    core: Arc<KeeperCore>,
    ids: Vec<String>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        {
            let mut map = self.core.vps.active.lock().unwrap();
            for id in &self.ids {
                map.remove(id);
            }
        }
        self.core.emit_event("vps.changed", json!({}));
    }
}
impl KeeperCore {
    pub async fn vps_list(&self) -> Result<VpsList, CoreError> {
        let environment = self
            .proxies()
            .get_network_config_fresh(false)
            .await?
            .environment;
        let nodes = self.lock_repo()?.vps_nodes(None)?;
        let challenges = self
            .vps
            .pending
            .lock()
            .unwrap()
            .values()
            .map(|(t, _)| t.clone())
            .collect();
        let active = self.vps.active.lock().unwrap().keys().cloned().collect();
        Ok(VpsList {
            nodes,
            ssh_hosts: super::ssh_config::hosts(),
            environment,
            challenges,
            active,
        })
    }
    pub fn vps_save(&self, input: VpsSave) -> Result<VpsNode, CoreError> {
        self.ensure_not_draining()?;
        let busy = self.vps.active.lock().unwrap();
        if input
            .config
            .id
            .as_ref()
            .is_some_and(|id| busy.contains_key(id))
        {
            return Err(CoreError::conflict("请等待任务结束"));
        }
        let n = self.lock_repo()?.vps_save(&self.sealing, input)?;
        self.vps.pending.lock().unwrap().remove(&n.id);
        self.emit_event("vps.changed", json!({"id":n.id}));
        Ok(n)
    }
    pub fn vps_remove(&self, id: String, remove_proxies: bool) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        let busy = self.vps.active.lock().unwrap();
        if busy.contains_key(&id) {
            return Err(CoreError::conflict("请等待任务结束"));
        }
        self.proxies().remove_vps(&id, remove_proxies)?;
        self.vps.pending.lock().unwrap().remove(&id);
        self.emit_event("vps.changed", json!({"id":id}));
        if remove_proxies {
            self.vps_proxy_event();
        }
        Ok(())
    }
    fn vps_proxy_event(&self) {
        if let Ok(state) = self.proxies().get_state() {
            self.emit_event("proxyState.changed", json!(state))
        }
    }
    pub fn vps_trust(&self, id: String, nonce: String, replace: bool) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        let (challenge, key) = self
            .vps
            .pending
            .lock()
            .unwrap()
            .remove(&id)
            .ok_or_else(|| CoreError::conflict("请重新连接以获取指纹"))?;
        if challenge.nonce != nonce || challenge.previous.is_some() != replace {
            return Err(CoreError::conflict("指纹已变化，请重新核对"));
        }
        self.lock_repo()?.vps_trust(&challenge, &key)?;
        self.emit_event("vps.changed", json!({"id":id}));
        Ok(())
    }
    pub fn vps_cancel(&self, id: String) {
        if let Some(t) = self.vps.active.lock().unwrap().get(&id) {
            t.cancel()
        }
    }
    pub fn vps_runs(&self, id: String) -> Result<Vec<VpsRun>, CoreError> {
        self.lock_repo()?.vps_runs(&id)
    }
    pub fn vps_start(
        self: &Arc<Self>,
        action: &'static str,
        input: VpsStart,
        import: Option<VpsImport>,
    ) -> Result<OperationDto, CoreError> {
        self.ensure_not_draining()?;
        if let Some(s) = &input.ephemeral_ssh_secret {
            validate::secret(s)?
        }
        let mut active = self.vps.active.lock().unwrap();
        let mut node = self.lock_repo()?.vps_node(&input.id)?;
        validate::config(&mut node.config)?;
        let mut ids = vec![input.id.clone()];
        if let Some(source) = &node.config.clone_source_id {
            if action == "deploy" || import.as_ref().is_some_and(|i| i.replace_source) {
                ids.push(source.clone())
            }
        }
        if ids.iter().any(|id| active.contains_key(id)) {
            return Err(CoreError::conflict("此 VPS 或母机已有任务"));
        }
        let cancel = self.shutdown_cancel.child_token();
        for id in &ids {
            active.insert(id.clone(), cancel.clone());
        }
        drop(active);
        let lease = Lease {
            core: self.clone(),
            ids,
        };
        let core = self.clone();
        self.operations().try_spawn_tracked(
            &format!("vps-{action}"),
            OperationDeclareOptions {
                resource_id: Some(node.id.clone()),
                blocks_update: true,
                ..Default::default()
            },
            move |op| async move {
                let _lease = lease;
                let run = Run {
                    core,
                    node,
                    input,
                    cancel,
                    op,
                    log: Mutex::new(String::new()),
                };
                run.execute(action, import).await
            },
        )
    }
}

impl Run {
    pub fn cancelled(&self) -> CoreError {
        CoreError::new(codes::CANCELLED, "任务已取消，请核实远端状态", false)
    }
    pub fn log(&self, line: &str, stream: &str) {
        let progress = line
            .strip_prefix("@@KEEPER_STAGE:")
            .and_then(|s| s.split('/').next()?.parse::<usize>().ok())
            .filter(|n| (1..=6).contains(n));
        let line = if let Some(stage) = progress {
            let name = [
                "系统设置",
                "安装 sing-box",
                "准备凭据",
                "启动服务",
                "本机回环检查",
                "外网与双协议复验",
            ][stage - 1];
            self.op.set_progress(
                Some(name.into()),
                Some(name.into()),
                Some(stage as f64 * 0.15),
            );
            name
        } else {
            line
        };
        let mut log = self.log.lock().unwrap();
        log.push_str(line);
        log.push('\n');
        if log.len() > 65536 {
            let offset = log.ceil_char_boundary(log.len() - 65536);
            log.drain(..offset);
        }
        self.core.emit_event("vps.log",json!({"vpsId":self.node.id,"runId":self.op.id(),"stream":stream,"line":line,"stage":progress,"progress":progress.map(|n|n as f64*0.15),"ts":now_iso()}));
    }
    async fn execute(
        &self,
        action: &str,
        import: Option<VpsImport>,
    ) -> Result<TrackedOutcome, CoreError> {
        let id = &self.node.id;
        let run = self.op.id();
        {
            let repo = self.core.lock_repo()?;
            repo.connection().execute("INSERT INTO vps_deploy_runs(id,vps_id,operation_id,action,status,started_at) VALUES(?1,?2,?1,?3,'running',?4)",params![run,id,action,now_iso()])?;
            repo.connection().execute("DELETE FROM vps_deploy_runs WHERE vps_id=?1 AND id NOT IN (SELECT id FROM vps_deploy_runs WHERE vps_id=?1 ORDER BY started_at DESC,rowid DESC LIMIT 20)",[id])?;
        }
        if action == "verify" {
            self.core.lock_repo()?.connection().execute("UPDATE vps_nodes SET verify_status='untested',last_verify_at=NULL,last_verify_json=NULL WHERE id=?1",[id])?;
        } else if action == "probe" {
            self.core.lock_repo()?.connection().execute("UPDATE vps_nodes SET probe_status='untested',last_probe_at=NULL,last_probe_json=NULL WHERE id=?1",[id])?;
        }
        self.core.emit_event("vps.changed", json!({"id":id}));
        let result = self.perform(action, import).await;
        let error = result.as_ref().err();
        let code = error.map(|e| e.code);
        let msg = error.map(|e| &e.message);
        let status = match code {
            None => "succeeded",
            Some(codes::CANCELLED) => "cancelled",
            _ => "failed",
        };
        let repo = self.core.lock_repo()?;
        let tx = repo.connection().unchecked_transaction()?;
        tx.execute("UPDATE vps_deploy_runs SET status=?2,log_excerpt=?3,finished_at=?4,error_code=?5,error_message=?6 WHERE id=?1",params![run,status,*self.log.lock().unwrap(),now_iso(),code,msg])?;
        if error.is_some() && code != Some(codes::CANCELLED) {
            if action == "verify" || action == "deploy" && self.node.deploy_status != "deployed" {
                tx.execute("UPDATE vps_nodes SET verify_status='failed' WHERE id=?1 AND deploy_status='deployed' AND verify_status='untested'",[id])?;
            } else if action == "probe" {
                tx.execute("UPDATE vps_nodes SET probe_status='failed' WHERE id=?1 AND probe_status='untested'",[id])?;
            }
        }
        let next = if code == Some(codes::CANCELLED) || code == Some(codes::TIMEOUT) {
            "interrupted"
        } else if self.node.has_credentials {
            "deployed"
        } else {
            "failed"
        };
        tx.execute("UPDATE vps_nodes SET last_error_code=?2,last_error_message=?3,updated_at=?4,deploy_status=CASE WHEN deploy_status='deploying' THEN ?5 ELSE deploy_status END WHERE id=?1",params![id,code,msg,now_iso(),next])?;
        tx.commit()?;
        result.map(|_| TrackedOutcome::succeeded(None))
    }
    async fn perform(&self, action: &str, import: Option<VpsImport>) -> Result<(), CoreError> {
        let id = &self.node.id;
        let c = &self.node.config;
        if let Some(i) = import {
            if i.id != *id || (!i.vless && !i.hy2) {
                return Err(CoreError::validation("请选择导入协议"));
            }
            let d = self
                .core
                .lock_repo()?
                .vps_credentials(id, &self.core.sealing)?;
            self.core
                .proxies()
                .import_vps(&self.node, &i, clients(c, &d), &self.cancel)
                .await?;
            self.core.vps_proxy_event();
            self.log("代理导入完成", "system");
            return Ok(());
        }
        let route = tokio::select! {
            _=self.cancel.cancelled()=>return Err(self.cancelled()),
            r=Route::direct(self.core.proxies(),&c.host,&self.cancel)=>r?
        };
        self.log(
            &format!(
                "{} · {}",
                route.ip,
                route.interface.as_deref().unwrap_or("系统直连")
            ),
            "system",
        );
        if action == "verify" {
            let d = self
                .core
                .lock_repo()?
                .vps_credentials(id, &self.core.sealing)?;
            return self.verify(&route, &d).await;
        }
        let mut secret = self.core.lock_repo()?.vps_ssh(id, &self.core.sealing)?;
        if let Some(s) = &self.input.ephemeral_ssh_secret {
            if s.password.is_some() {
                secret.password.clone_from(&s.password)
            }
            if s.private_key_pem.is_some() {
                secret.private_key_pem.clone_from(&s.private_key_pem)
            }
            if s.passphrase.is_some() {
                secret.passphrase.clone_from(&s.passphrase)
            }
            if s.sudo_password.is_some() {
                secret.sudo_password.clone_from(&s.sudo_password)
            }
        }
        validate::secret(&secret)?;
        let old = if self.node.has_credentials {
            Some(
                self.core
                    .lock_repo()?
                    .vps_credentials(id, &self.core.sealing)?,
            )
        } else {
            None
        };
        let remote = async {
            match action {
                "probe" => {
                    self.probe(&route, &secret, old.as_ref()).await?;
                    Ok(None)
                }
                "diagnose" => {
                    ssh::run_script(self, &route, &secret, script::DIAGNOSE, old.as_ref(), None)
                        .await
                }
                "deploy" => {
                    if self.node.probe_status != "clean" && !self.input.allow_warning {
                        return Err(CoreError::validation("请完成验机或确认跳过警告"));
                    }
                    let clone = c
                        .clone_source_id
                        .as_ref()
                        .map(|src| {
                            self.core
                                .lock_repo()?
                                .vps_credentials(src, &self.core.sealing)
                        })
                        .transpose()?;
                    let keys = old.as_ref().or(clone.as_ref());
                    let script = script::setup(c, keys, !self.input.cleanup_remote)?;
                    self.core.lock_repo()?.connection().execute(
                        "UPDATE vps_nodes SET deploy_status='deploying' WHERE id=?1",
                        [id],
                    )?;
                    self.core.emit_event("vps.changed", json!({"id":id}));
                    let d = ssh::run_script(self, &route, &secret, &script, keys, None)
                        .await?
                        .ok_or_else(|| CoreError::validation("未收到部署结果"))?;
                    if let Some(original) = keys {
                        if original.uuid != d.uuid
                            || original.public_key != d.public_key
                            || original.cert_fingerprint != d.cert_fingerprint
                            || original.short_id != d.short_id
                            || original.hy2_pass != d.hy2_pass
                            || original.private_key != d.private_key
                            || original.key_b64 != d.key_b64
                        {
                            return Err(CoreError::conflict(
                                "远端返回的密钥与预期不一致，已停止切换",
                            ));
                        }
                    }
                    Ok(Some(d))
                }
                _ => Err(CoreError::validation("未知 VPS 操作")),
            }
        };
        let result = tokio::select! {
            biased;
            value=timeout(Duration::from_secs(960),remote)=>value.map_err(|_|timed_out())??,
            _=self.cancel.cancelled()=>return Err(self.cancelled())
        };
        if let Some(d) = result {
            self.core.lock_repo()?.vps_deployed(
                id,
                &self.core.sealing,
                &d,
                &route.ip.to_string(),
            )?;
            self.core.emit_event("vps.changed", json!({"id":id}));
            self.verify(&route, &d).await?;
        }
        Ok(())
    }
    async fn probe(
        &self,
        route: &Route,
        secret: &VpsSecret,
        old: Option<&Deployment>,
    ) -> Result<(), CoreError> {
        let mut report = VpsProbe {
            interface: route.interface.clone(),
            tls: "未测试".into(),
            ..Default::default()
        };
        let mut samples = vec![];
        let mut last_error = None;
        for _ in 0..5 {
            match route.banner(self.node.config.ssh_port).await {
                Ok(ms) => {
                    samples.push(ms);
                    self.log(&format!("SSH-2.0 · {ms} ms"), "system")
                }
                Err(e) => {
                    report.ssh_error = Some(e.message.clone());
                    self.log(&e.message, "system");
                    last_error = Some(e)
                }
            }
        }
        report.success = samples.len() as u32;
        report.min_ms = samples.iter().min().copied();
        report.max_ms = samples.iter().max().copied();
        report.avg_ms = samples.iter().sum::<u32>().checked_div(report.success);
        let mut result = Ok(());
        if samples.is_empty() {
            result = Err(last_error.unwrap_or_else(timed_out))
        } else if self.input.test_tls {
            let script = script::tls_server(self.node.config.vless_port);
            if let Err(e) =
                ssh::run_script(self, route, secret, &script, old, Some(&mut report)).await
            {
                report.tls = e.message.clone();
                result = Err(e)
            }
        }
        self.log(&format!("TLS · {}", report.tls), "system");
        let status = if samples.is_empty() {
            "failed"
        } else if samples.len() < 5 || self.input.test_tls && report.http_status != Some(200) {
            "warning"
        } else {
            "clean"
        };
        self.core.lock_repo()?.connection().execute(
            "UPDATE vps_nodes SET probe_status=?2,last_probe_json=?3,last_probe_at=?4 WHERE id=?1",
            params![self.node.id, status, encode(&report)?, now_iso()],
        )?;
        result
    }
    async fn verify(&self, route: &Route, d: &Deployment) -> Result<(), CoreError> {
        self.log("@@KEEPER_STAGE:6/6:verify@@", "system");
        let c = &self.node.config;
        let response = tokio::select! {
            _=self.cancel.cancelled()=>return Err(self.cancelled()),
            res=route.https(c.vless_port,&c.sni_domain,None)=>res
        };
        let [vless, hy2] = self
            .core
            .proxies()
            .probe_ephemeral_nodes(
                clients(c, d),
                route.ip,
                route.interface.as_deref(),
                &self.cancel,
            )
            .await?;
        let ok = |t: &VpsTunnel| t.delay_ms.is_some() && t.exit_ip.is_some();
        let status = match (response.is_ok(), ok(&vless), ok(&hy2)) {
            (true, true, true) => "passed",
            (false, false, false) => "failed",
            _ => "partial",
        };
        let report = VpsVerify {
            http_status: response.as_ref().ok().copied(),
            tls_error: response.err().map(|e| e.message),
            vless,
            hy2,
        };
        self.core.lock_repo()?.connection().execute("UPDATE vps_nodes SET verify_status=?2,last_verify_json=?3,last_verify_at=?4 WHERE id=?1",params![self.node.id,status,encode(&report)?,now_iso()])?;
        if status != "passed" {
            return Err(CoreError::proxy_unavailable(
                "外网复验未全部通过，已保留服务与凭据，请核对安全组后复验",
            ));
        }
        self.log("双协议复验通过", "system");
        Ok(())
    }
}
