use super::{model::*, validate};
use crate::{
    error::CoreError,
    storage::{
        repository::{now_iso, KeeperRepository},
        sealing::SealingBox,
    },
};
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

pub(crate) fn encode<T: serde::Serialize>(t: &T) -> Result<String, CoreError> {
    serde_json::to_string(t).map_err(|_| CoreError::internal("VPS 数据编码失败"))
}
fn invalid_secret() -> CoreError {
    CoreError::validation("无法解密凭据，请检查主密钥或重新部署")
}

impl KeeperRepository {
    pub(crate) fn vps_recover(&self) -> Result<(), CoreError> {
        let tx = self.connection().unchecked_transaction()?;
        tx.execute(
            "UPDATE vps_nodes SET deploy_status='interrupted' WHERE deploy_status='deploying'",
            [],
        )?;
        tx.execute("UPDATE vps_deploy_runs SET status='cancelled',finished_at=?1,error_message='应用中断，请检查远端状态' WHERE status='running'",[now_iso()])?;
        tx.commit()?;
        Ok(())
    }
    pub(crate) fn vps_nodes(&self, id: Option<&str>) -> Result<Vec<VpsNode>, CoreError> {
        let mut stmt=self.connection().prepare("SELECT id,tag,host,ssh_port,ssh_user,ssh_auth_type,ssh_key_path,save_ssh_secret,vless_port,hy2_port,sni_domain,optimize_system,clone_source_id,note,deploy_status,probe_status,verify_status,proxy_import_status,detected_ip,sing_box_version,last_probe_json,last_verify_json,last_verify_at,last_error_message,sealed_deploy_secrets IS NOT NULL,imported_vless_node_id,imported_hy2_node_id FROM vps_nodes WHERE ?1 IS NULL OR id=?1 ORDER BY tag COLLATE NOCASE")?;
        let rows = stmt.query_map([id], |r| {
            Ok(VpsNode {
                id: r.get(0)?,
                config: VpsConfig {
                    id: r.get(0)?,
                    tag: r.get(1)?,
                    host: r.get(2)?,
                    ssh_port: r.get(3)?,
                    ssh_user: r.get(4)?,
                    ssh_auth_type: r.get(5)?,
                    ssh_key_path: r.get(6)?,
                    save_ssh_secret: r.get(7)?,
                    vless_port: r.get(8)?,
                    hy2_port: r.get(9)?,
                    sni_domain: r.get(10)?,
                    optimize_system: r.get(11)?,
                    clone_source_id: r.get(12)?,
                    note: r.get(13)?,
                },
                deploy_status: r.get(14)?,
                probe_status: r.get(15)?,
                verify_status: r.get(16)?,
                proxy_import_status: r.get(17)?,
                detected_ip: r.get(18)?,
                sing_box_version: r.get(19)?,
                last_probe: r
                    .get::<_, Option<String>>(20)?
                    .and_then(|s| serde_json::from_str(&s).ok()),
                last_verify: r
                    .get::<_, Option<String>>(21)?
                    .and_then(|s| serde_json::from_str(&s).ok()),
                last_verify_at: r.get(22)?,
                last_error: r.get(23)?,
                has_credentials: r.get(24)?,
                vless_id: r.get(25)?,
                hy2_id: r.get(26)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
    pub(crate) fn vps_node(&self, id: &str) -> Result<VpsNode, CoreError> {
        self.vps_nodes(Some(id))?
            .pop()
            .ok_or_else(|| CoreError::not_found("VPS 不存在"))
    }
    pub(crate) fn vps_save(&self, seal: &SealingBox, input: VpsSave) -> Result<VpsNode, CoreError> {
        let mut c = input.config;
        validate::config(&mut c)?;
        if let Some(src) = &c.clone_source_id {
            if !self.vps_node(src)?.has_credentials {
                return Err(CoreError::validation("母机无可用凭据"));
            }
        }
        let previous = c.id.as_ref().map(|id| self.vps_node(id)).transpose()?;
        let id =
            c.id.clone()
                .unwrap_or_else(|| format!("vps_{}", Uuid::new_v4().simple()));
        let mut reset = false;
        let mut retain = false;
        if let Some(old) = previous {
            let o = old.config;
            let changed = o.host != c.host
                || o.vless_port != c.vless_port
                || o.hy2_port != c.hy2_port
                || o.sni_domain != c.sni_domain
                || o.clone_source_id != c.clone_source_id;
            if old.has_credentials && changed {
                return Err(CoreError::validation(
                    "已有部署，请新建或克隆以变更主机、端口、SNI 或密钥来源",
                ));
            }
            reset = changed || o.ssh_port != c.ssh_port;
            retain = o.host == c.host
                && o.ssh_port == c.ssh_port
                && o.ssh_user == c.ssh_user
                && o.ssh_auth_type == c.ssh_auth_type
                && o.ssh_key_path == c.ssh_key_path;
        }
        let db = self.connection();
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM vps_nodes WHERE tag=?1 AND id<>?2)",
            params![c.tag, id],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(CoreError::conflict("标签已存在"));
        }
        let sealed: Option<String> = if !c.save_ssh_secret {
            None
        } else if let Some(mut s) = input.secret {
            validate::secret(&s)?;
            // The editor only submits fields that were filled in this time.
            if retain {
                let saved = self.vps_ssh(&id, seal)?;
                s.password = s.password.or(saved.password);
                s.sudo_password = s.sudo_password.or(saved.sudo_password);
                if s.private_key_pem.is_none() {
                    s.private_key_pem = saved.private_key_pem;
                    s.passphrase = s.passphrase.or(saved.passphrase);
                }
            }
            if c.ssh_auth_type != "key_text" {
                s.private_key_pem = None
            }
            if c.ssh_auth_type != "password" {
                s.password = None
            } else {
                s.passphrase = None
            }
            Some(seal.seal_vps_ssh_secret(&id, &encode(&s)?)?)
        } else if retain {
            db.query_row(
                "SELECT sealed_ssh_secret FROM vps_nodes WHERE id=?1",
                [&id],
                |r| r.get(0),
            )?
        } else {
            None
        };
        db.execute("INSERT INTO vps_nodes(id,tag,host,ssh_port,ssh_user,ssh_auth_type,ssh_key_path,save_ssh_secret,sealed_ssh_secret,vless_port,hy2_port,sni_domain,optimize_system,clone_source_id,note,created_at,updated_at)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?16)
        ON CONFLICT(id) DO UPDATE SET tag=excluded.tag, host=excluded.host, ssh_port=excluded.ssh_port,ssh_user=excluded.ssh_user,ssh_auth_type=excluded.ssh_auth_type,ssh_key_path=excluded.ssh_key_path,save_ssh_secret=excluded.save_ssh_secret,sealed_ssh_secret=excluded.sealed_ssh_secret,vless_port=excluded.vless_port,hy2_port=excluded.hy2_port,sni_domain=excluded.sni_domain,optimize_system=excluded.optimize_system,clone_source_id=excluded.clone_source_id,note=excluded.note,updated_at=excluded.updated_at,
        proxy_import_status=CASE WHEN tag<>excluded.tag AND proxy_import_status='imported' THEN 'outdated' ELSE proxy_import_status END,
        probe_status=CASE WHEN ?17 THEN 'untested' ELSE probe_status END,last_probe_json=CASE WHEN ?17 THEN NULL ELSE last_probe_json END",
        params![id,c.tag,c.host,c.ssh_port,c.ssh_user,c.ssh_auth_type,c.ssh_key_path,c.save_ssh_secret,sealed,c.vless_port,c.hy2_port,c.sni_domain,c.optimize_system,c.clone_source_id,c.note,now_iso(),reset])?;
        self.vps_node(&id)
    }
    pub(crate) fn vps_credentials(
        &self,
        id: &str,
        seal: &SealingBox,
    ) -> Result<Deployment, CoreError> {
        let value: Option<String> = self.connection().query_row(
            "SELECT sealed_deploy_secrets FROM vps_nodes WHERE id=?1",
            [id],
            |r| r.get(0),
        )?;
        let d: Deployment = value
            .and_then(|s| seal.unseal_vps_deploy_secrets(id, &s))
            .and_then(|s| serde_json::from_str(&s).ok())
            .ok_or_else(invalid_secret)?;
        d.validate()?;
        Ok(d)
    }
    pub(crate) fn vps_ssh(&self, id: &str, seal: &SealingBox) -> Result<VpsSecret, CoreError> {
        let value: Option<String> = self.connection().query_row(
            "SELECT sealed_ssh_secret FROM vps_nodes WHERE id=?1",
            [id],
            |r| r.get(0),
        )?;
        let Some(value) = value else {
            return Ok(VpsSecret::default());
        };
        seal.unseal_vps_ssh_secret(id, &value)
            .and_then(|s| serde_json::from_str(&s).ok())
            .ok_or_else(invalid_secret)
    }
    pub(crate) fn vps_deployed(
        &self,
        id: &str,
        seal: &SealingBox,
        d: &Deployment,
        ip: &str,
    ) -> Result<(), CoreError> {
        d.validate()?;
        let sealed = seal.seal_vps_deploy_secrets(id, &encode(d)?)?;
        self.connection().execute("UPDATE vps_nodes SET deploy_status='deployed',sealed_deploy_secrets=?2,detected_ip=?3,sing_box_version=?4,reality_public_key=?5,reality_short_id=?6,cert_fingerprint=?7,last_deployed_at=?8,updated_at=?8,verify_status='untested',last_verify_json=NULL,last_verify_at=NULL,proxy_import_status=CASE WHEN proxy_import_status='imported' THEN 'outdated' ELSE proxy_import_status END WHERE id=?1",params![id,sealed,ip,d.sing_box_version,d.public_key,d.short_id,d.cert_fingerprint,now_iso()])?;
        Ok(())
    }
    pub(crate) fn vps_fingerprint(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Option<String>, CoreError> {
        Ok(self
            .connection()
            .query_row(
                "SELECT fingerprint_sha256 FROM vps_known_hosts WHERE host=?1 AND port=?2",
                params![host, port],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub(crate) fn vps_trust(&self, t: &VpsChallenge, public_key: &str) -> Result<(), CoreError> {
        if self.vps_fingerprint(&t.host, t.port)? != t.previous {
            return Err(CoreError::conflict("指纹记录已变化，请重新连接"));
        }
        self.connection().execute("INSERT INTO vps_known_hosts VALUES(?1,?2,?3,?4,?5,?6,?6) ON CONFLICT(host,port) DO UPDATE SET key_type=excluded.key_type,fingerprint_sha256=excluded.fingerprint_sha256,public_key_base64=excluded.public_key_base64,last_seen_at=excluded.last_seen_at",params![t.host,t.port,t.key_type,t.fingerprint,public_key,now_iso()])?;
        Ok(())
    }
    pub fn vps_runs(&self, id: &str) -> Result<Vec<VpsRun>, CoreError> {
        let mut stmt=self.connection().prepare("SELECT id,action,status,COALESCE(log_excerpt,''),error_message,started_at,finished_at FROM vps_deploy_runs WHERE vps_id=?1 ORDER BY started_at DESC,rowid DESC LIMIT 20")?;
        let rows = stmt.query_map([id], |r| {
            Ok(VpsRun {
                id: r.get(0)?,
                action: r.get(1)?,
                status: r.get(2)?,
                log: r.get(3)?,
                error: r.get(4)?,
                started_at: r.get(5)?,
                finished_at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
