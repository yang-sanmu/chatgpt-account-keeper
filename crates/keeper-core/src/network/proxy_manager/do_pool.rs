use super::*;
use crate::do_pool::{DoDropletView, DoPoolImportProxiesResult};

impl ProxyManager {
    /// 批量将 DO 节点池实例原子导入到本程序「分组与代理」（自定义节点，direct_outbound = true）。
    ///
    /// 每个条目为 `(account_id, droplet_id, vless_raw, hy2_raw, existing_vless_id, existing_hy2_id)`。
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
                    let target_cid = custom_config_node_id(&raw);
                    if let Some(dup) = candidate.nodes.iter().find(|n| {
                        n.id.starts_with("custom_") && custom_config_node_id(&n.raw) == target_cid
                    }) {
                        *slot_id = Some(dup.id.clone());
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

        if candidate.has_managed_subscriptions {
            candidate.nodes = allocate_proxy_slots(candidate.nodes);
        }
        check_cancelled(Some(cancel))?;

        if routes_changed {
            self.apply_vps_routes(&candidate, &refs).await?;
        }
        check_cancelled(Some(cancel))?;

        let commit = {
            let mut db = self.lock_repo()?;
            if db.read_proxy_store()? != store
                || db.list_referenced_proxy_ids(&store.network)? != refs
            {
                Err(CoreError::conflict("代理配置已变化，请重试"))
            } else {
                db.write_proxy_store_with(&candidate, |tx| {
                    for (aid, did, vid, hid) in &bindings {
                        tx.execute(
                            "UPDATE do_droplets
                             SET imported_vless_node_id = COALESCE(?3, imported_vless_node_id),
                                 imported_hy2_node_id = COALESCE(?4, imported_hy2_node_id)
                             WHERE account_id = ?1 AND droplet_id = ?2",
                            rusqlite::params![aid, did, vid, hid],
                        )?;
                    }
                    Ok(())
                })
            }
        };

        if commit.is_err() && routes_changed {
            let _ = self.apply_vps_routes(&store, &refs).await;
        }
        commit?;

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

    /// 销毁 DO 实例时自动移除其关联且未被分组/窗口/中转引用的自定义代理节点。
    ///
    /// 返回 `(removed_count, skipped_referenced_count)`，绝不因某节点被引用而阻断实例销毁。
    pub(crate) fn remove_do_droplet_proxies(
        &self,
        droplets: &[DoDropletView],
    ) -> Result<(u32, u32), CoreError> {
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
            return Ok((0, 0));
        }

        let mut db = self.lock_repo()?;
        let mut store = db.read_proxy_store()?;
        let refs = db.list_referenced_proxy_ids(&store.network)?;
        let mut removable = HashSet::new();
        let mut skipped_referenced = 0u32;
        for id in target_ids {
            if refs.contains(&id) {
                skipped_referenced += 1;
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
