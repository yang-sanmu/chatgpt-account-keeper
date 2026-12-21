use super::*;
use crate::do_pool::{DoDropletView, DoPoolImportProxiesResult};

impl ProxyManager {
    /// 批量将 DO 节点池实例原子导入到本程序「分组与代理」（自定义节点，direct_outbound = true）。
    ///
    /// - 仅更新当前实例已持有的节点（或换 IP 显式交接的原引用节点）；
    /// - 遇到外部或 VPS 模块已存在的相同配置节点时直接跳过，绝不接管其所有权；
    /// - `apply_vps_routes` 后的任意失败（含取消、状态变化或目标实例消失）统一回滚运行态配置。
    pub(crate) async fn import_do_droplets(
        &self,
        items: Vec<(
            String,
            i64,
            Option<Value>,
            Option<Value>,
            Option<String>,
            Option<String>,
        )>,
        cancel: &CancellationToken,
    ) -> Result<DoPoolImportProxiesResult, CoreError> {
        if items.is_empty() {
            return Ok(DoPoolImportProxiesResult::default());
        }
        let _guard = self.lifecycle_lock.lock().await;
        let store = self.read_store()?;
        let refs = self.referenced_proxy_ids(&store.network)?;
        let mut candidate = store.clone();
        let mut routes_changed = false;
        let mut added = 0u32;
        let mut updated = 0u32;
        let mut skipped = 0u32;
        let mut bindings: Vec<(String, i64, Option<String>, Option<String>)> =
            Vec::with_capacity(items.len());
        let mut touched_ids: Vec<String> = Vec::new();

        for (account_id, droplet_id, vless_raw, hy2_raw, prev_vless, prev_hy2) in items {
            let mut next_vless = prev_vless.clone();
            let mut next_hy2 = prev_hy2.clone();

            for (raw_opt, slot_id) in [(vless_raw, &mut next_vless), (hy2_raw, &mut next_hy2)] {
                let Some(mut raw) = raw_opt else {
                    continue;
                };
                let name = raw["name"].as_str().unwrap_or_default().to_owned();
                if let Some(existing_id) = slot_id
                    .as_ref()
                    .filter(|id| candidate.nodes.iter().any(|n| n.id == **id))
                    .cloned()
                {
                    if let Some(entry) = candidate.nodes.iter_mut().find(|n| n.id == existing_id) {
                        raw["name"] = entry.raw["name"].clone();
                        routes_changed |= entry.enabled
                            && refs.contains(&existing_id)
                            && (entry.raw != raw || !entry.direct_outbound || entry.missing);
                        entry.raw = raw;
                        entry.direct_outbound = true;
                        entry.name = name.clone();
                        entry.custom_name = Some(name);
                        entry.missing = false;
                        updated += 1;
                        touched_ids.push(existing_id);
                    }
                } else {
                    // [B02] 遇到已有相同连接配置的外部/VPS 自定义节点时跳过且绝不写入所有权绑定
                    let target_cid = custom_config_node_id(&raw);
                    if candidate.nodes.iter().any(|n| {
                        n.id.starts_with("custom_") && custom_config_node_id(&n.raw) == target_cid
                    }) {
                        skipped += 1;
                        continue;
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
                    if let Some(new_id) = saved.first().cloned() {
                        *slot_id = Some(new_id.clone());
                        touched_ids.push(new_id);
                        added += 1;
                    }
                    candidate.nodes = nodes;
                }
            }
            bindings.push((account_id, droplet_id, next_vless, next_hy2));
        }

        if added == 0 && updated == 0 {
            return Ok(DoPoolImportProxiesResult {
                added,
                updated,
                skipped,
            });
        }

        if candidate.has_managed_subscriptions {
            candidate.nodes = allocate_proxy_slots(candidate.nodes);
        }
        check_cancelled(Some(cancel))?;

        // [B13] 对齐 vps.rs：将热应用、取消检查、乐观锁与数据库事务统一纳入回滚保护
        let attempt: Result<(), CoreError> = async {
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
                for (aid, did, vid, hid) in &bindings {
                    let affected = tx.execute(
                        "UPDATE do_droplets
                         SET imported_vless_node_id = COALESCE(?3, imported_vless_node_id),
                             imported_hy2_node_id = COALESCE(?4, imported_hy2_node_id)
                         WHERE account_id = ?1 AND droplet_id = ?2",
                        rusqlite::params![aid, did, vid, hid],
                    )?;
                    if affected != 1 {
                        return Err(CoreError::conflict(
                            "目标 DO 实例状态已变化或已移除，已中止代理导入",
                        ));
                    }
                }
                Ok(())
            })
        }
        .await;

        if attempt.is_err() && routes_changed {
            let _ = self.apply_vps_routes(&store, &refs).await;
        }
        attempt?;

        for id in touched_ids {
            self.lock_runtime().node_latency.remove(&id);
        }
        self.geo_cache.clear();
        Ok(DoPoolImportProxiesResult {
            added,
            updated,
            skipped,
        })
    }

    /// 销毁 DO 实例时在 `lifecycle_lock` 下移除其关联且未被分组/窗口/中转引用的自定义代理节点。
    ///
    /// 返回 `(removed_count, skipped_referenced_ids)`；仍被引用的节点原样保留并返回其 ID 列表（便于换 IP 原位接管）。
    pub(crate) async fn remove_do_droplet_proxies(
        &self,
        droplets: &[DoDropletView],
    ) -> Result<(u32, HashSet<String>), CoreError> {
        let mut target_ids: HashSet<String> = HashSet::new();
        for d in droplets {
            if let Some(ref id) = d.imported_vless_node_id {
                if id.starts_with("custom_") {
                    target_ids.insert(id.clone());
                }
            }
            if let Some(ref id) = d.imported_hy2_node_id {
                if id.starts_with("custom_") {
                    target_ids.insert(id.clone());
                }
            }
        }
        if target_ids.is_empty() {
            return Ok((0, HashSet::new()));
        }

        let _guard = self.lifecycle_lock.lock().await;
        let mut db = self.lock_repo()?;
        let mut store = db.read_proxy_store()?;
        let refs = db.list_referenced_proxy_ids(&store.network)?;
        let mut removable = HashSet::new();
        let mut skipped_referenced = HashSet::new();
        for id in target_ids {
            if refs.contains(&id) {
                skipped_referenced.insert(id);
            } else {
                removable.insert(id);
            }
        }
        if removable.is_empty() {
            return Ok((0, skipped_referenced));
        }

        let before = store.nodes.len();
        store.nodes.retain(|n| !removable.contains(&n.id));
        let removed = before.saturating_sub(store.nodes.len()) as u32;
        if removed > 0 {
            db.write_proxy_store_with(&store, |_| Ok(()))?;
            let mut rt = self.lock_runtime();
            for id in removable {
                rt.node_latency.remove(&id);
            }
        }
        Ok((removed, skipped_referenced))
    }
}
