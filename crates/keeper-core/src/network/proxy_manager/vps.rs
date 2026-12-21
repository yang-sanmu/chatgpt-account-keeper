use super::*;
use crate::vps::{clash_pool::private_dir, VpsImport, VpsNode, VpsTunnel};

const PREFIX: &str = "mihomo-vps-probe-";
pub(super) fn is_probe_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix(PREFIX))
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}
pub(super) fn cleanup_stale(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if is_probe_dir(&entry.path())
            && entry
                .file_type()
                .is_ok_and(|t| t.is_dir() && !t.is_symlink())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
async fn exit_ip(port: u16) -> Option<String> {
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}")).ok()?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(9))
        .build()
        .ok()?;
    let mut resp = client
        .get("https://api.ipify.org")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if body.len() + chunk.len() > 64 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(
        std::str::from_utf8(&body)
            .ok()?
            .trim()
            .parse::<std::net::IpAddr>()
            .ok()?
            .to_string(),
    )
}

impl ProxyManager {
    pub(crate) async fn probe_ephemeral_nodes(
        &self,
        nodes: [Value; 2],
        ip: std::net::Ipv4Addr,
        nic: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<[VpsTunnel; 2], CoreError> {
        let mut results = [VpsTunnel::default(), VpsTunnel::default()];
        for (index, mut raw) in nodes.into_iter().enumerate() {
            check_cancelled(Some(cancel))?;
            let ports = reserve_loopback_ports(2)?;
            let (control_port, listener) = (ports[0], ports[1]);
            raw["server"] = json!(ip.to_string());
            raw["name"] = json!("out-probe");
            let cfg = build_mihomo_runtime_config(RuntimeConfigParams {
                control_port,
                adapters: vec![raw],
                listeners: Some(vec![
                    json!({"name":"in-probe","type":"http","listen":"127.0.0.1","port":listener,"proxy":"out-probe"}),
                ]),
                rules: vec!["MATCH,out-probe".into()],
                mode: NetworkMode::Direct,
                effective_outbound_interface: nic,
                mixed_direct_adapter: false,
                tun_conflict_detected: nic.is_some(),
            });
            fs::create_dir_all(&self.cache_dir)
                .map_err(|_| CoreError::internal("无法创建缓存目录"))?;
            let dir = Temp(self.runtime_dir(&format!("{PREFIX}{}", Uuid::new_v4())));
            private_dir(&dir.0)?;
            let spec = AuxiliaryRunSpec {
                cfg,
                control_port,
                listener_port: Some(listener),
                runtime_dir: &dir.0,
                purpose: "VPS 复验",
            };
            let res = self
                .with_mihomo_process(spec, Some(cancel), || async {
                    let ((_, delay, _), exit) = tokio::select! {
                        _ = cancel.cancelled() => {
                            return Err(CoreError::new(codes::CANCELLED, "复验已取消", false))
                        }
                        result = async {
                            tokio::join!(measure_test_node(control_port, "probe"), exit_ip(listener))
                        } => result,
                    };
                    let warning = if delay.is_none() {
                        Some("延迟测试失败")
                    } else if exit.is_none() {
                        Some("HTTPS 出口查询失败")
                    } else if exit.as_ref() != Some(&ip.to_string()) {
                        Some("出口与入站 IP 不一致，可能使用 NAT 或多出口")
                    } else {
                        None
                    };
                    Ok(VpsTunnel {
                        delay_ms: delay,
                        exit_ip: exit,
                        warning: warning.map(str::to_owned),
                    })
                })
                .await;
            check_cancelled(Some(cancel))?;
            results[index] = res.unwrap_or_else(|_| VpsTunnel {
                warning: Some("无法启动临时 mihomo，请检查内核与网卡".into()),
                ..Default::default()
            });
        }
        Ok(results)
    }

    // Preserve the listeners used by running browsers. Restarting immediately after
    // shutdown can make the OS report the previous port range as still occupied.
    pub(super) async fn apply_vps_routes(
        &self,
        store: &ProxyStoreSnapshot,
        refs: &HashSet<String>,
    ) -> Result<(), CoreError> {
        let child = self.lock_runtime().main_child.clone();
        let Some(child) = child.filter(sidecar_is_running) else {
            self.ensure_running_unlocked(Some(store), Some(refs), false)
                .await?;
            return Ok(());
        };
        let base = self.current_base_port();
        let config = self.build_config(base, store, refs)?;
        let yaml = emit_json_as_yaml(&config)?;
        let port = api_port_for(base).ok_or_else(|| CoreError::validation("控制端口无效"))?;
        let applied = wait_mihomo_config_applied(port, &yaml, Duration::from_secs(12), || {
            !sidecar_is_running(&child)
        })
        .await;
        if !applied.ok {
            return Err(CoreError::proxy_unavailable("mihomo 未能应用换机配置"));
        }
        fs::write(self.runtime_dir("mihomo/config.yaml"), yaml)
            .map_err(|e| CoreError::internal(format!("写入 mihomo 配置失败：{e}")))?;
        self.lock_runtime().current_fingerprint =
            self.resolve_mihomo_from_store(store).map(|bin| {
                stable_json(&json!({"config": config, "executable": executable_identity(&bin)}))
            });
        Ok(())
    }

    // Commit both protocols and their ownership together. Two calls to save_custom_config
    // could leave half of the groups on the old machine when the second update fails.
    pub(crate) async fn import_vps(
        &self,
        target: &VpsNode,
        request: &VpsImport,
        clients: [Value; 2],
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let _guard = self.lifecycle_lock.lock().await;
        let store = self.read_store()?;
        let refs = self.referenced_proxy_ids(&store.network)?;
        let source = if request.replace_source {
            let id = target
                .config
                .clone_source_id
                .as_deref()
                .ok_or_else(|| CoreError::validation("缺少母机"))?;
            if target.verify_status != "passed"
                || target.vless_id.is_some()
                || target.hy2_id.is_some()
            {
                return Err(CoreError::validation(
                    "请先通过双协议复验，并在首次导入时选择替换",
                ));
            }
            Some(self.lock_repo()?.vps_node(id)?)
        } else {
            None
        };
        let owner = source.as_ref().unwrap_or(target);
        let mut ids = [owner.vless_id.clone(), owner.hy2_id.clone()];
        if source.is_some() && ids.iter().all(Option::is_none) {
            return Err(CoreError::validation("母机没有可替换的代理"));
        }
        let mut candidate = store.clone();
        let mut routes_changed = false;
        for (index, mut raw) in clients.into_iter().enumerate() {
            if ![request.vless, request.hy2][index] {
                if source.is_some() && ids[index].is_some() {
                    return Err(CoreError::validation("换机需同时接管母机已导入的协议"));
                }
                continue;
            }
            let name = raw["name"].as_str().unwrap_or_default().to_owned();
            if let Some(id) = ids[index]
                .as_ref()
                .filter(|id| source.is_some() || store.nodes.iter().any(|n| n.id == **id))
            {
                let old = require_custom_node(&store.nodes, id)?;
                raw["name"] = old.raw["name"].clone();
                routes_changed |= old.enabled
                    && refs.contains(id)
                    && (old.raw != raw || !old.direct_outbound || old.missing);
                let entry = candidate
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == *id)
                    .ok_or_else(|| CoreError::conflict("关联代理已被移除"))?;
                entry.raw = raw;
                entry.direct_outbound = true;
                entry.name = name.clone();
                entry.custom_name = Some(name);
                entry.missing = false;
            } else {
                if candidate.nodes.iter().any(|n| {
                    n.id.starts_with("custom_")
                        && custom_config_node_id(&n.raw) == custom_config_node_id(&raw)
                }) {
                    return Err(CoreError::conflict("已有相同的自定义代理，未接管其所有权"));
                }
                let (nodes, saved, _) = upsert_custom_nodes(
                    &candidate.nodes,
                    vec![IncomingCustomNode {
                        name,
                        raw,
                        direct_outbound: Some(true),
                    }],
                    false,
                );
                ids[index] = saved.first().cloned();
                candidate.nodes = nodes;
            }
        }
        if candidate.has_managed_subscriptions {
            candidate.nodes = allocate_proxy_slots(candidate.nodes)
        }
        check_cancelled(Some(cancel))?;
        let attempt = async {
            if routes_changed {
                self.apply_vps_routes(&candidate, &refs).await?;
            }
            check_cancelled(Some(cancel))?;
            let mut db = self.lock_repo()?;
            if db.read_proxy_store()? != store
                || db.list_referenced_proxy_ids(&store.network)? != refs
            {
                return Err(CoreError::conflict("代理配置已变化，请重试"));
            }
            db.write_proxy_store_with(&candidate, |tx| {
                if let Some(src) = &source {
                    let released = tx.execute(
                        "UPDATE vps_nodes SET imported_vless_node_id=NULL,
                            imported_hy2_node_id=NULL, proxy_import_status='not_imported'
                         WHERE id=?1 AND imported_vless_node_id IS ?2 AND imported_hy2_node_id IS ?3",
                        rusqlite::params![src.id, src.vless_id, src.hy2_id],
                    )?;
                    if released != 1 {
                        return Err(CoreError::conflict("母机关联已变化"));
                    }
                }
                let updated = tx.execute(
                    "UPDATE vps_nodes SET imported_vless_node_id=?2,
                        imported_hy2_node_id=?3, proxy_import_status='imported'
                     WHERE id=?1 AND imported_vless_node_id IS ?4 AND imported_hy2_node_id IS ?5",
                    rusqlite::params![target.id, ids[0], ids[1], target.vless_id, target.hy2_id],
                )?;
                if updated != 1 {
                    return Err(CoreError::conflict("目标关联已变化"));
                }
                Ok(())
            })
        }
        .await;
        if attempt.is_err() && routes_changed {
            let _ = self.apply_vps_routes(&store, &refs).await;
        }
        attempt?;
        for id in ids.iter().flatten() {
            self.lock_runtime().node_latency.remove(id);
        }
        self.geo_cache.clear();
        Ok(())
    }
    pub(crate) fn remove_vps(&self, id: &str, remove: bool) -> Result<(), CoreError> {
        let mut db = self.lock_repo()?;
        let node = db.vps_node(id)?;
        if !remove {
            db.connection()
                .execute("DELETE FROM vps_nodes WHERE id=?1", [id])?;
            return Ok(());
        }
        let mut store = db.read_proxy_store()?;
        let refs = db.list_referenced_proxy_ids(&store.network)?;
        for key in [node.hy2_id, node.vless_id].into_iter().flatten() {
            if refs.contains(&key) {
                return Err(CoreError::conflict(
                    "仍有分组、窗口或中转配置在使用关联节点",
                ));
            }
            store
                .nodes
                .retain(|n| n.id != key || !key.starts_with("custom_"));
        }
        db.write_proxy_store_with(&store, |tx| {
            tx.execute("DELETE FROM vps_nodes WHERE id=?1", [id])?;
            Ok(())
        })
    }
}
