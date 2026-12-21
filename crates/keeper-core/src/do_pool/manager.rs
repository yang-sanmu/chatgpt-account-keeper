use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::json;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::api::{DoApiClient, DoApiDroplet};
use super::artifacts::{default_clash_script_path, droplet_proxy_clients};
use super::cloud_init::build_preset_user_data;
use super::model::*;
use super::store::{resolve_do_profile_dir, RawDoAccountRow};
use crate::dto::OperationDto;
use crate::error::{codes, CoreError};
use crate::network::connection_mode::{resolve_system_proxy, NetworkMode};
use crate::runtime::{OperationDeclareOptions, OperationHandle, TrackedOutcome};
use crate::storage::repository::now_iso;
use crate::KeeperCore;

const TEMP_MOTHER_TAG: &str = "vpn-mother-tmp";
const DO_API_CONCURRENCY: usize = 6;

#[derive(Default)]
pub struct DoPoolManager {
    active: Mutex<HashMap<String, (String, CancellationToken)>>, // run_id -> (action, cancel)
}

impl DoPoolManager {
    pub fn cancel_all(&self) {
        if let Ok(map) = self.active.lock() {
            for (_, token) in map.values() {
                token.cancel();
            }
        }
    }

    pub fn cancel(&self, run_id_or_action: &str) {
        if let Ok(map) = self.active.lock() {
            if let Some((_, token)) = map.get(run_id_or_action) {
                token.cancel();
                return;
            }
            for (action, token) in map.values() {
                if action == run_id_or_action {
                    token.cancel();
                }
            }
        }
    }

    pub fn active_actions(&self) -> Vec<String> {
        self.active
            .lock()
            .map(|m| m.values().map(|(a, _)| a.clone()).collect())
            .unwrap_or_default()
    }
}

struct ActiveLease {
    core: Arc<KeeperCore>,
    run_id: String,
}

impl Drop for ActiveLease {
    fn drop(&mut self) {
        if let Ok(mut map) = self.core.do_pool.active.lock() {
            map.remove(&self.run_id);
        }
        self.core.emit_event("doPool.changed", json!({}));
    }
}

pub(crate) struct DoLogCollector {
    core: Arc<KeeperCore>,
    run_id: String,
    op: OperationHandle,
    secrets: Vec<String>,
    buf: Mutex<String>,
}

impl DoLogCollector {
    fn new(
        core: Arc<KeeperCore>,
        run_id: String,
        op: OperationHandle,
        secrets: Vec<String>,
    ) -> Self {
        Self {
            core,
            run_id,
            op,
            secrets: secrets.into_iter().filter(|s| s.len() >= 6).collect(),
            buf: Mutex::new(String::new()),
        }
    }

    fn sanitize(&self, line: &str) -> String {
        let mut clean = line.to_string();
        for s in &self.secrets {
            if !s.is_empty() {
                clean = clean.replace(s, "[REDACTED]");
            }
        }
        // 兜底脱敏任何 dop_v1_ token
        if clean.contains("dop_v1_") {
            let re = regex::Regex::new(r"dop_v1_[A-Za-z0-9_-]+").ok();
            if let Some(re) = re {
                clean = re.replace_all(&clean, "dop_v1_[REDACTED]").into_owned();
            }
        }
        clean
    }

    fn log(&self, line: &str, level: &str) {
        let clean = self.sanitize(line);
        if let Ok(mut b) = self.buf.lock() {
            b.push_str(&clean);
            b.push('\n');
            if b.len() > 65536 {
                let offset = b.ceil_char_boundary(b.len() - 65536);
                b.drain(..offset);
            }
        }
        self.core.emit_event(
            "doPool.log",
            json!({
                "runId": self.run_id,
                "level": level,
                "line": clean,
                "ts": now_iso(),
            }),
        );
    }

    fn progress(&self, stage: &str, message: &str, ratio: f64) {
        self.op
            .set_progress(Some(stage.into()), Some(message.into()), Some(ratio));
    }

    fn text(&self) -> String {
        self.buf
            .lock()
            .map(|b| b.clone())
            .unwrap_or_default()
    }
}

struct ResolvedImage {
    image: String,
    region: String,
    desc: String,
    use_cloud_init: bool,
    stale_warning: Option<String>,
}

fn format_timestamp_tag() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:02}{:02}-{:02}{:02}",
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute()
    )
}

fn format_hms_tag() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!("{:02}{:02}{:02}", now.hour(), now.minute(), now.second())
}

fn sanitize_droplet_slug(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = s.trim_matches('-');
    if trimmed.is_empty() {
        "do".into()
    } else {
        trimmed.chars().take(24).collect()
    }
}

async fn sleep_or_cancel(dur: Duration, cancel: &CancellationToken) -> Result<(), CoreError> {
    tokio::select! {
        _ = tokio::time::sleep(dur) => Ok(()),
        _ = cancel.cancelled() => Err(CoreError::new(codes::CANCELLED, "任务已取消", false)),
    }
}

impl KeeperCore {
    fn emit_do_pool_changed(&self) {
        self.emit_event("doPool.changed", json!({}));
    }

    fn emit_do_proxy_changed(&self) {
        if let Ok(state) = self.proxies().get_state() {
            self.emit_event("proxyState.changed", json!(state));
        }
    }

    /// 按全局 `api_network_mode` 与账号 `proxy_id` 解析访问 DigitalOcean API 使用的 HTTP 代理地址。
    async fn resolve_do_api_proxy_url(
        &self,
        settings: &DoPoolSettings,
        account_proxy_id: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        match settings.api_network_mode.as_str() {
            "direct" => Ok(None),
            "inherit" => {
                let net = self.proxies().get_network_config()?.config;
                match net.mode {
                    NetworkMode::Direct => Ok(None),
                    NetworkMode::System => Ok(resolve_system_proxy(&net).server),
                    NetworkMode::Relay => {
                        if let Some(ref pid) = net.relay_proxy_id {
                            self.proxies().ensure_running().await?;
                            Ok(self.proxies().proxy_for_node(Some(pid))?)
                        } else {
                            Ok(None)
                        }
                    }
                }
            }
            _ => {
                // account_proxy: 账号绑定了代理节点则走该节点，否则直连
                let Some(pid) = account_proxy_id.filter(|s| !s.trim().is_empty()) else {
                    return Ok(None);
                };
                self.proxies().ensure_running().await?;
                match self.proxies().proxy_for_node(Some(pid))? {
                    Some(url) => Ok(Some(url)),
                    None => Err(CoreError::proxy_unavailable(
                        "该 DO 账号绑定的出口代理不可用，请启用节点或切换 API 网络模式",
                    )),
                }
            }
        }
    }

    async fn build_do_client_for_account(
        &self,
        settings: &DoPoolSettings,
        acc: &RawDoAccountRow,
        api_base_override: Option<&str>,
    ) -> Result<(DoApiClient, String), CoreError> {
        let token = self
            .lock_repo()?
            .do_account_token(&acc.id, &self.sealing)?;
        let proxy_url = self
            .resolve_do_api_proxy_url(settings, acc.proxy_id.as_deref())
            .await?;
        let client = DoApiClient::new(token.clone(), proxy_url.as_deref(), api_base_override)?;
        Ok((client, token))
    }

    pub fn do_pool_state(&self) -> Result<DoPoolState, CoreError> {
        let repo = self.lock_repo()?;
        let settings = repo.do_pool_settings()?;
        let presets = repo.do_pool_presets()?;
        let active_key_fp = presets
            .iter()
            .find(|p| p.is_active)
            .map(|p| p.key_fingerprint.clone());
        let raw_accounts = repo.do_accounts_raw()?;
        let snapshots = repo.do_snapshots_all(active_key_fp.as_deref())?;
        let droplets = repo.do_droplets_all()?;
        let runs = repo.do_pool_runs()?;
        let proxy_nodes = repo.read_proxy_store()?.nodes;
        drop(repo);

        let proxy_map: HashMap<&str, _> =
            proxy_nodes.iter().map(|n| (n.id.as_str(), n)).collect();

        let mut snap_count: HashMap<&str, u32> = HashMap::new();
        let mut snap_stale: HashMap<&str, bool> = HashMap::new();
        for s in &snapshots {
            *snap_count.entry(s.account_id.as_str()).or_insert(0) += 1;
            if !s.matches_active_preset {
                snap_stale.insert(s.account_id.as_str(), true);
            }
        }
        let mut active_count: HashMap<&str, u32> = HashMap::new();
        let mut temp_count: HashMap<&str, u32> = HashMap::new();
        for d in &droplets {
            if d.is_temp_mother {
                *temp_count.entry(d.account_id.as_str()).or_insert(0) += 1;
            } else {
                *active_count.entry(d.account_id.as_str()).or_insert(0) += 1;
            }
        }

        let accounts = raw_accounts
            .into_iter()
            .map(|a| {
                let (browser_state, browser_opened_at) = self.do_browsers.browser_state(&a.id);
                let profile_exists = resolve_do_profile_dir(&self.paths.data_directory, &a.profile_rel)
                    .map(|p| p.exists())
                    .unwrap_or(false);
                let pnode = a
                    .proxy_id
                    .as_deref()
                    .and_then(|pid| proxy_map.get(pid).copied());
                let proxy_unavailable = a.proxy_id.is_some()
                    && pnode.is_none_or(|n| !n.enabled || n.missing);
                let sc = snap_count.get(a.id.as_str()).copied().unwrap_or(0);
                let ac = active_count.get(a.id.as_str()).copied().unwrap_or(0);
                let tc = temp_count.get(a.id.as_str()).copied().unwrap_or(0);
                let stale = snap_stale.get(a.id.as_str()).copied().unwrap_or(false);
                DoAccountView {
                    id: a.id,
                    name: a.name,
                    sort_order: a.sort_order,
                    enabled: a.enabled,
                    lifecycle_status: a.lifecycle_status,
                    has_api_token: a.has_api_token,
                    token_hint: a.token_hint,
                    email: a.email,
                    do_account_status: a.do_account_status,
                    droplet_limit: a.droplet_limit,
                    balance: a.balance,
                    region: a.region,
                    size: a.size,
                    snapshot_mode: a.snapshot_mode,
                    pinned_snapshot_id: a.pinned_snapshot_id,
                    default_count: a.default_count,
                    profile_rel: a.profile_rel,
                    profile_exists,
                    browser_engine: a.browser_engine,
                    browser_state,
                    browser_opened_at,
                    proxy_id: a.proxy_id,
                    proxy_name: pnode.map(|n| n.name.clone()),
                    proxy_unavailable,
                    timezone_mode: a.timezone_mode,
                    locale_mode: a.locale_mode,
                    timezone: a.timezone,
                    locale: a.locale,
                    exit_ip: a.exit_ip,
                    detected_at: a.detected_at,
                    note: a.note,
                    last_synced_at: a.last_synced_at,
                    last_error: a.last_error,
                    snapshot_count: sc,
                    active_droplet_count: ac,
                    temp_mother_count: tc,
                    snapshot_stale: stale,
                    created_at: a.created_at,
                    updated_at: a.updated_at,
                }
            })
            .collect();

        Ok(DoPoolState {
            settings,
            presets,
            accounts,
            snapshots,
            droplets,
            runs,
            active_actions: self.do_pool.active_actions(),
            default_clash_script_path: default_clash_script_path()
                .map(|p| p.to_string_lossy().into_owned()),
        })
    }

    pub fn do_pool_save_settings(&self, settings: DoPoolSettings) -> Result<DoPoolSettings, CoreError> {
        self.ensure_not_draining()?;
        let saved = self.lock_repo()?.do_pool_save_settings(settings)?;
        self.emit_do_pool_changed();
        Ok(saved)
    }

    pub fn do_pool_create_preset_local(
        &self,
        input: DoPoolPresetCreateLocal,
    ) -> Result<DoPoolPreset, CoreError> {
        self.ensure_not_draining()?;
        let p = self
            .lock_repo()?
            .do_pool_create_preset_local(&self.sealing, input)?;
        self.emit_do_pool_changed();
        Ok(p)
    }

    pub fn do_pool_clone_preset_from_vps(
        &self,
        input: DoPoolPresetCloneVps,
    ) -> Result<DoPoolPreset, CoreError> {
        self.ensure_not_draining()?;
        let p = self
            .lock_repo()?
            .do_pool_clone_preset_from_vps(&self.sealing, input)?;
        self.emit_do_pool_changed();
        Ok(p)
    }

    pub fn do_pool_import_preset_manual(
        &self,
        input: DoPoolPresetImportManual,
    ) -> Result<DoPoolPreset, CoreError> {
        self.ensure_not_draining()?;
        let p = self
            .lock_repo()?
            .do_pool_import_preset_manual(&self.sealing, input)?;
        self.emit_do_pool_changed();
        Ok(p)
    }

    pub fn do_pool_activate_preset(&self, id: String) -> Result<DoPoolPreset, CoreError> {
        self.ensure_not_draining()?;
        let p = self.lock_repo()?.do_pool_activate_preset(&id)?;
        self.emit_do_pool_changed();
        Ok(p)
    }

    pub fn do_pool_remove_preset(&self, id: String) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        self.lock_repo()?.do_pool_remove_preset(&id)?;
        self.emit_do_pool_changed();
        Ok(())
    }

    pub fn do_account_save(&self, input: DoAccountSave) -> Result<DoPoolState, CoreError> {
        self.ensure_not_draining()?;
        if let Some(ref id) = input.id.as_deref().filter(|s| !s.is_empty()) {
            if self.do_browsers.is_active(id) {
                let prev = self.lock_repo()?.do_account_raw(id)?;
                if prev.browser_engine != input.browser_engine
                    || prev.proxy_id != input.proxy_id
                {
                    return Err(CoreError::new(
                        codes::PROFILE_IN_USE,
                        "请先关闭该账号浏览器窗口再修改内核或出口代理",
                        true,
                    ));
                }
            }
        }
        self.lock_repo()?.do_account_save(&self.sealing, input)?;
        self.emit_do_pool_changed();
        self.do_pool_state()
    }

    pub fn do_account_remove(&self, input: DoAccountRemoveInput) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        if self.do_browsers.is_active(&input.id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                "请先关闭该 DO 账号的浏览器窗口再删除",
                true,
            ));
        }
        let acc = self.lock_repo()?.do_account_remove(&input.id)?;
        if input.purge_profile {
            self.do_browsers
                .purge_profile_dir(&acc.id, &acc.profile_rel)?;
        }
        self.emit_do_pool_changed();
        Ok(())
    }

    pub fn do_account_purge_profile(&self, id: String) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        let acc = self.lock_repo()?.do_account_raw(&id)?;
        self.do_browsers
            .purge_profile_dir(&acc.id, &acc.profile_rel)?;
        self.emit_do_pool_changed();
        Ok(())
    }

    pub fn do_pool_import_json(
        &self,
        input: DoPoolImportJsonInput,
    ) -> Result<DoPoolImportJsonResult, CoreError> {
        self.ensure_not_draining()?;
        let res = self
            .lock_repo()?
            .do_pool_import_json(&self.sealing, input)?;
        self.emit_do_pool_changed();
        Ok(res)
    }

    pub async fn do_account_open_browser(
        &self,
        input: DoAccountBrowserOpenInput,
        operation_id: Option<String>,
    ) -> Result<bool, CoreError> {
        self.ensure_not_draining()?;
        self.do_browsers
            .open(&input.account_id, &input.target, operation_id)
            .await
    }

    pub async fn do_account_close_browser(&self, account_id: String) -> Result<bool, CoreError> {
        self.do_browsers.close(&account_id).await
    }

    pub async fn do_snapshot_delete(&self, input: DoSnapshotDeleteInput) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        let (settings, acc) = {
            let repo = self.lock_repo()?;
            (repo.do_pool_settings()?, repo.do_account_raw(&input.account_id)?)
        };
        let (client, _) = self
            .build_do_client_for_account(&settings, &acc, None)
            .await?;
        client.delete_snapshot(&input.snapshot_id).await?;
        self.lock_repo()?
            .do_remove_snapshot_cache(&input.account_id, &input.snapshot_id)?;
        self.emit_do_pool_changed();
        Ok(())
    }

    pub fn do_pool_cancel_run(&self, run_id_or_action: String) {
        self.do_pool.cancel(&run_id_or_action);
    }

    fn spawn_do_operation<F, Fut>(
        self: &Arc<Self>,
        action: &'static str,
        resource_id: Option<String>,
        work: F,
    ) -> Result<OperationDto, CoreError>
    where
        F: FnOnce(Arc<KeeperCore>, Arc<DoLogCollector>, CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Option<String>, CoreError>> + Send + 'static,
    {
        self.ensure_not_draining()?;
        {
            let active = self.do_pool.active.lock().unwrap();
            if active.values().any(|(a, _)| a == action) {
                return Err(CoreError::conflict(format!("已有正在运行的 DO 任务（{action}），请等待完成或先取消")));
            }
        }
        let cancel = self.shutdown_cancel.child_token();
        let core = Arc::clone(self);
        let cancel_bg = cancel.clone();

        self.operations().try_spawn_tracked(
            &format!("do-pool-{action}"),
            OperationDeclareOptions {
                resource_id,
                blocks_update: true,
                ..Default::default()
            },
            move |op| async move {
                let run_id = op.id().to_string();
                {
                    let mut active = core.do_pool.active.lock().unwrap();
                    active.insert(run_id.clone(), (action.to_string(), cancel_bg.clone()));
                }
                let _lease = ActiveLease {
                    core: Arc::clone(&core),
                    run_id: run_id.clone(),
                };
                if let Ok(repo) = core.lock_repo() {
                    let _ = repo.do_pool_run_start(&run_id, action);
                }
                core.emit_do_pool_changed();

                // 收集当前全部敏感凭据用于强制日志脱敏
                let mut secrets = Vec::new();
                if let Ok(repo) = core.lock_repo() {
                    if let Ok(accs) = repo.do_accounts_raw() {
                        for a in accs {
                            if let Ok(tok) = repo.do_account_token(&a.id, &core.sealing) {
                                secrets.push(tok);
                            }
                        }
                    }
                    if let Ok(resolved) = repo.do_pool_active_preset_resolved(&core.sealing) {
                        secrets.push(resolved.secrets.private_key);
                        secrets.push(resolved.secrets.hy2_pass);
                        secrets.push(resolved.secrets.key_b64);
                        secrets.push(resolved.secrets.cert_b64);
                        secrets.push(resolved.secrets.uuid);
                    }
                }
                let logger = Arc::new(DoLogCollector::new(
                    Arc::clone(&core),
                    run_id.clone(),
                    op,
                    secrets,
                ));

                let outcome = work(Arc::clone(&core), Arc::clone(&logger), cancel_bg).await;
                let (status, summary, err_msg) = match &outcome {
                    Ok(sum) => ("succeeded", sum.clone(), None),
                    Err(e) if e.code == codes::CANCELLED => {
                        ("cancelled", None, Some(e.message.clone()))
                    }
                    Err(e) => ("failed", None, Some(e.message.clone())),
                };
                if let Ok(repo) = core.lock_repo() {
                    let _ = repo.do_pool_run_finish(
                        &run_id,
                        status,
                        summary.as_deref(),
                        &logger.text(),
                        err_msg.as_deref(),
                    );
                }
                core.emit_do_pool_changed();
                outcome.map(|sum| {
                    TrackedOutcome::succeeded(sum.map(|s| {
                        let mut m = std::collections::BTreeMap::new();
                        m.insert("summary".into(), crate::dto::JsonValue::String(s));
                        crate::dto::JsonValue::Object(m)
                    }))
                })
            },
        )
    }

    pub fn do_pool_start_sync(
        self: &Arc<Self>,
        input: DoPoolSyncInput,
    ) -> Result<OperationDto, CoreError> {
        self.spawn_do_operation("sync", None, move |core, logger, cancel| async move {
            core.execute_do_sync(input, &logger, &cancel, None).await
        })
    }

    pub(crate) async fn execute_do_sync(
        &self,
        input: DoPoolSyncInput,
        logger: &DoLogCollector,
        cancel: &CancellationToken,
        api_base_override: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        let (settings, accounts) = {
            let repo = self.lock_repo()?;
            (repo.do_pool_settings()?, repo.do_accounts_raw()?)
        };
        let active_tag = input
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&settings.default_tag)
            .to_string();
        let filter: HashSet<&str> = input.account_ids.iter().map(String::as_str).collect();
        let targets: Vec<RawDoAccountRow> = accounts
            .into_iter()
            .filter(|a| a.has_api_token)
            .filter(|a| {
                if filter.is_empty() {
                    a.lifecycle_status != "closed"
                } else {
                    filter.contains(a.id.as_str())
                }
            })
            .collect();
        if targets.is_empty() {
            return Err(CoreError::validation("没有已配置 API Token 的可用 DO 账号"));
        }

        logger.log(
            &format!("开始并发同步 {} 个 DO 账号（标签：{active_tag}）...", targets.len()),
            "info",
        );
        logger.progress("同步中", "正在并发查询 DO 账号配额、余额、快照与实例", 0.1);

        let sem = Arc::new(Semaphore::new(DO_API_CONCURRENCY));
        let mut futs = FuturesUnordered::new();
        let total = targets.len();

        for acc in targets {
            let sem = Arc::clone(&sem);
            let settings = settings.clone();
            let active_tag = active_tag.clone();
            let cancel = cancel.clone();
            let api_base = api_base_override.map(ToString::to_string);
            futs.push(async move {
                let _permit = sem.acquire_owned().await.ok();
                if cancel.is_cancelled() {
                    return (acc, Err(CoreError::new(codes::CANCELLED, "任务已取消", false)));
                }
                let res: Result<(super::api::DoApiAccount, Option<DoAccountBalance>, Vec<super::api::DoApiSnapshot>, Vec<DoApiDroplet>, Vec<DoApiDroplet>), CoreError> = async {
                    let (client, _) = self
                        .build_do_client_for_account(&settings, &acc, api_base.as_deref())
                        .await?;
                    let (info, balance, snaps, pool_ds, tmp_ds) = tokio::join!(
                        client.get_account(),
                        client.get_balance_optional(),
                        client.list_snapshots(),
                        client.list_droplets_by_tag(&active_tag),
                        client.list_droplets_by_tag(TEMP_MOTHER_TAG),
                    );
                    Ok((info?, balance, snaps?, pool_ds?, tmp_ds?))
                }
                .await;
                (acc, res)
            });
        }

        let mut ok_count = 0usize;
        let mut fail_count = 0usize;
        let mut total_droplets = 0usize;
        let mut total_snaps = 0usize;
        let mut done = 0usize;

        while let Some((acc, res)) = futs.next().await {
            done += 1;
            match res {
                Ok((info, balance, snaps, pool_ds, tmp_ds)) => {
                    ok_count += 1;
                    total_droplets += pool_ds.len();
                    total_snaps += snaps.len();
                    if let Ok(repo) = self.lock_repo() {
                        let _ = repo.do_account_save_sync(
                            &acc.id,
                            &info,
                            balance.as_ref(),
                            &snaps,
                            &pool_ds,
                            &tmp_ds,
                        );
                    }
                    let extra = if tmp_ds.is_empty() {
                        String::new()
                    } else {
                        format!("，⚠ 残留临时母机 {} 台", tmp_ds.len())
                    };
                    logger.log(
                        &format!(
                            "✓ [{}] 上限 {} | 快照 {} | 实例 {}{}",
                            acc.name,
                            info.droplet_limit
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "?".into()),
                            snaps.len(),
                            pool_ds.len(),
                            extra,
                        ),
                        "info",
                    );
                }
                Err(e) => {
                    if e.code == codes::CANCELLED {
                        return Err(e);
                    }
                    fail_count += 1;
                    if let Ok(repo) = self.lock_repo() {
                        let _ = repo.do_account_save_sync_error(&acc.id, &e.message);
                    }
                    logger.log(&format!("✗ [{}] 同步失败：{}", acc.name, e.message), "error");
                }
            }
            logger.progress(
                "同步中",
                &format!("已完成 {done}/{total}"),
                0.1 + 0.85 * (done as f64 / total as f64),
            );
            self.emit_do_pool_changed();
        }

        let summary = format!(
            "同步完成：成功 {ok_count}/{total}，失败 {fail_count}，快照 {total_snaps}，运行实例 {total_droplets}"
        );
        logger.log(&summary, "info");
        if ok_count == 0 && fail_count > 0 {
            return Err(CoreError::validation(summary));
        }
        Ok(Some(summary))
    }

    pub fn do_pool_start_build_snapshots(
        self: &Arc<Self>,
        input: DoPoolBuildSnapshotsInput,
    ) -> Result<OperationDto, CoreError> {
        self.spawn_do_operation(
            "build-snapshots",
            None,
            move |core, logger, cancel| async move {
                core.execute_do_build_snapshots(input, &logger, &cancel, None)
                    .await
            },
        )
    }

    pub(crate) async fn execute_do_build_snapshots(
        &self,
        input: DoPoolBuildSnapshotsInput,
        logger: &DoLogCollector,
        cancel: &CancellationToken,
        api_base_override: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        let (settings, resolved_preset, accounts) = {
            let repo = self.lock_repo()?;
            (
                repo.do_pool_settings()?,
                repo.do_pool_active_preset_resolved(&self.sealing)?,
                repo.do_accounts_raw()?,
            )
        };
        let filter: HashSet<&str> = input.account_ids.iter().map(String::as_str).collect();
        let targets: Vec<RawDoAccountRow> = accounts
            .into_iter()
            .filter(|a| a.has_api_token && a.lifecycle_status == "active")
            .filter(|a| {
                if filter.is_empty() {
                    a.enabled
                } else {
                    filter.contains(a.id.as_str())
                }
            })
            .collect();
        if targets.is_empty() {
            return Err(CoreError::validation("没有可构建母机快照的启用 DO 账号"));
        }

        let user_data = build_preset_user_data(&resolved_preset, true);
        let base_img = resolved_preset.preset.base_image.clone();
        let snap_name = format!("vpn-mother-{}", format_timestamp_tag());

        logger.log(
            &format!(
                "[1/3] 检查 {} 个账号是否需要构建母机快照 [{}]（预设：{}，镜像：{}）...",
                targets.len(),
                snap_name,
                resolved_preset.preset.name,
                base_img
            ),
            "info",
        );
        logger.progress("创建临时母机", "正在检查并提交临时母机", 0.1);

        struct BuildJob {
            acc: RawDoAccountRow,
            client: DoApiClient,
            droplet_id: i64,
            region: String,
            powered_off: bool,
            action_id: Option<i64>,
            done: bool,
            ok: bool,
        }

        let mut jobs: Vec<BuildJob> = Vec::new();
        for acc in targets {
            if cancel.is_cancelled() {
                return Err(CoreError::new(codes::CANCELLED, "任务已取消", false));
            }
            let region = input
                .region_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    let r = acc.region.trim();
                    if r.is_empty() {
                        None
                    } else {
                        Some(r.to_string())
                    }
                })
                .unwrap_or_else(|| "sgp1".into());

            let (client, _) = match self
                .build_do_client_for_account(&settings, &acc, api_base_override)
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    logger.log(&format!("✗ [{}] 初始化客户端失败：{}", acc.name, e.message), "error");
                    continue;
                }
            };

            if !input.force {
                if let Ok(snaps) = client.list_snapshots().await {
                    let cached_snaps = self
                        .lock_repo()
                        .ok()
                        .and_then(|r| {
                            r.do_snapshots_all(Some(&resolved_preset.preset.key_fingerprint))
                                .ok()
                        })
                        .unwrap_or_default();
                    let usable = snaps.iter().find(|s| {
                        s.regions.iter().any(|r| r == &region)
                            && !cached_snaps.iter().any(|x| {
                                x.account_id == acc.id
                                    && x.snapshot_id == s.id
                                    && !x.matches_active_preset
                            })
                    });
                    if let Some(existing) = usable {
                        logger.log(
                            &format!(
                                "  -> [{}] 在 [{region}] 已有可用快照 [{}] (ID: {})，跳过（强制重做请勾选覆盖）",
                                acc.name, existing.name, existing.id
                            ),
                            "info",
                        );
                        continue;
                    }
                }
            }

            let m_name = format!(
                "vpn-mother-tmp-{}-{}",
                sanitize_droplet_slug(&acc.name),
                format_hms_tag()
            );
            let size = if acc.size.trim().is_empty() {
                settings.default_size.as_str()
            } else {
                acc.size.as_str()
            };
            match client
                .create_droplets(
                    &[m_name],
                    &region,
                    size,
                    &base_img,
                    &[TEMP_MOTHER_TAG.into()],
                    Some(&user_data),
                )
                .await
            {
                Ok(created) if !created.is_empty() => {
                    let d = &created[0];
                    if let Ok(repo) = self.lock_repo() {
                        let _ = repo.do_upsert_droplet(
                            &acc.id,
                            d,
                            true,
                            Some(&resolved_preset.preset.id),
                            true,
                        );
                    }
                    logger.log(
                        &format!(
                            "  -> [{}] 已创建临时母机 (ID: {}, 区域: {region})，自动安装 sing-box 并关机...",
                            acc.name, d.id
                        ),
                        "info",
                    );
                    jobs.push(BuildJob {
                        acc,
                        client,
                        droplet_id: d.id,
                        region,
                        powered_off: false,
                        action_id: None,
                        done: false,
                        ok: false,
                    });
                }
                Ok(_) => {
                    logger.log(&format!("✗ [{}] 创建临时母机未返回实例 ID", acc.name), "error");
                }
                Err(e) => {
                    logger.log(
                        &format!("✗ [{}] 创建临时母机失败：{}", acc.name, e.message),
                        "error",
                    );
                }
            }
        }

        if jobs.is_empty() {
            let msg = "所选账号均已有可用快照，无需新建".to_string();
            logger.log(&msg, "info");
            return Ok(Some(msg));
        }

        logger.log(
            "[2/3] 等待临时母机完成 sing-box 安装并自动关机（约 1.5~3 分钟）...",
            "info",
        );
        let poll_interval = if api_base_override.is_some() {
            Duration::from_millis(20)
        } else {
            Duration::from_secs(10)
        };
        for attempt in 1..=48 {
            sleep_or_cancel(poll_interval, cancel).await?;
            let mut off_count = 0usize;
            for j in &mut jobs {
                if j.powered_off {
                    off_count += 1;
                    continue;
                }
                if let Ok(d) = j.client.get_droplet(j.droplet_id).await {
                    if d.status == "off" {
                        j.powered_off = true;
                        off_count += 1;
                        logger.log(
                            &format!(
                                "  -> [{}] 母机安装完成并安全关机，触发打快照 [{snap_name}]...",
                                j.acc.name
                            ),
                            "info",
                        );
                        match j.client.trigger_snapshot(j.droplet_id, &snap_name).await {
                            Ok(act) => j.action_id = Some(act.id),
                            Err(e) => {
                                logger.log(
                                    &format!("✗ [{}] 触发快照失败：{}", j.acc.name, e.message),
                                    "error",
                                );
                            }
                        }
                    }
                }
            }
            logger.progress(
                "等待关机打快照",
                &format!("已关机打快照 {off_count}/{}（第 {attempt} 次轮询）", jobs.len()),
                0.2 + 0.35 * (off_count as f64 / jobs.len() as f64),
            );
            if off_count >= jobs.len() {
                break;
            }
        }

        logger.log("[3/3] 等待快照完成并自动销毁临时母机...", "info");
        for attempt in 1..=60 {
            sleep_or_cancel(poll_interval, cancel).await?;
            let mut done_count = 0usize;
            for j in &mut jobs {
                if j.done {
                    done_count += 1;
                    continue;
                }
                let Some(act_id) = j.action_id else {
                    logger.log(
                        &format!(
                            "⚠ [{}] 母机超时未关机，已保留以便排查 (DropletId: {})",
                            j.acc.name, j.droplet_id
                        ),
                        "warn",
                    );
                    j.done = true;
                    done_count += 1;
                    continue;
                };
                if let Ok(act) = j.client.get_droplet_action(j.droplet_id, act_id).await {
                    if act.status == "completed" {
                        if let Err(e) = j.client.delete_droplet(j.droplet_id).await {
                            logger.log(
                                &format!(
                                    "⚠ [{}] 快照完成但销毁临时母机失败 (ID: {})：{}",
                                    j.acc.name, j.droplet_id, e.message
                                ),
                                "warn",
                            );
                        } else if let Ok(repo) = self.lock_repo() {
                            let _ = repo.do_remove_droplets_cache(&[(j.acc.id.clone(), j.droplet_id)]);
                        }
                        if let Ok(snaps) = j.client.list_snapshots().await {
                            if let Ok(info) = j.client.get_account().await {
                                let bal = j.client.get_balance_optional().await;
                                let pool_ds = j
                                    .client
                                    .list_droplets_by_tag(&settings.default_tag)
                                    .await
                                    .unwrap_or_default();
                                let tmp_ds = j
                                    .client
                                    .list_droplets_by_tag(TEMP_MOTHER_TAG)
                                    .await
                                    .unwrap_or_default();
                                if let Ok(repo) = self.lock_repo() {
                                    let _ = repo.do_account_save_sync(
                                        &j.acc.id,
                                        &info,
                                        bal.as_ref(),
                                        &snaps,
                                        &pool_ds,
                                        &tmp_ds,
                                    );
                                    let _ = repo.do_tag_snapshot_preset(
                                        &j.acc.id,
                                        &snap_name,
                                        &resolved_preset.preset.id,
                                        &resolved_preset.preset.key_fingerprint,
                                    );
                                }
                            }
                        }
                        j.done = true;
                        j.ok = true;
                        done_count += 1;
                        logger.log(
                            &format!(
                                "✓ [{}] 快照 [{snap_name}]（{}）构建完成并已销毁临时母机",
                                j.acc.name, j.region
                            ),
                            "info",
                        );
                    } else if act.status == "errored" {
                        j.done = true;
                        done_count += 1;
                        logger.log(
                            &format!(
                                "✗ [{}] 快照任务报错 (DropletId: {})",
                                j.acc.name, j.droplet_id
                            ),
                            "error",
                        );
                    }
                }
            }
            logger.progress(
                "等待快照完成",
                &format!("快照完成进度 {done_count}/{}（第 {attempt} 次轮询）", jobs.len()),
                0.55 + 0.4 * (done_count as f64 / jobs.len() as f64),
            );
            if done_count >= jobs.len() {
                break;
            }
        }

        let succeeded = jobs.iter().filter(|j| j.ok).count();
        let summary = format!("母机快照构建完成：{succeeded}/{} 个账号成功", jobs.len());
        logger.log(&summary, "info");
        if succeeded == 0 {
            return Err(CoreError::validation(summary));
        }
        Ok(Some(summary))
    }

    async fn resolve_account_image_and_region(
        &self,
        acc: &RawDoAccountRow,
        client: &DoApiClient,
        preset: Option<&DoPresetResolved>,
        force_cloud_init: Option<bool>,
    ) -> Result<ResolvedImage, CoreError> {
        let region_pref = acc.region.trim().to_string();
        let use_ci = match force_cloud_init {
            Some(true) => true,
            Some(false) => false,
            None => acc.snapshot_mode == "cloud_init",
        };
        if use_ci {
            let Some(p) = preset else {
                return Err(CoreError::validation(
                    "使用 cloud-init 模式必须先激活一套预设密钥模板",
                ));
            };
            let region = if region_pref.is_empty() {
                "sgp1".into()
            } else {
                region_pref
            };
            let img = p.preset.base_image.clone();
            return Ok(ResolvedImage {
                desc: format!("cloud-init({img})"),
                image: img,
                region,
                use_cloud_init: true,
                stale_warning: None,
            });
        }

        let pinned = if acc.snapshot_mode == "pinned" {
            acc.pinned_snapshot_id.trim().to_string()
        } else {
            String::new()
        };

        let snaps = client.list_snapshots().await?;
        if snaps.is_empty() {
            return Err(CoreError::validation(
                "该账号下没有 Droplet 快照，请先执行「构建母机快照」或改用 cloud-init 模式",
            ));
        }

        let picked = if !pinned.is_empty() {
            snaps
                .iter()
                .find(|s| s.id == pinned)
                .ok_or_else(|| CoreError::validation(format!("未找到指定快照 ID：{pinned}")))?
        } else if !region_pref.is_empty() {
            snaps
                .iter()
                .find(|s| s.regions.iter().any(|r| r == &region_pref))
                .ok_or_else(|| {
                    let avail = snaps[0].regions.join(",");
                    CoreError::validation(format!(
                        "该账号下没有支持区域 [{region_pref}] 的快照（首个快照 [{}] 可用区：{avail}）",
                        snaps[0].name
                    ))
                })?
        } else {
            &snaps[0]
        };

        let region = if !region_pref.is_empty() {
            region_pref
        } else {
            picked
                .regions
                .first()
                .cloned()
                .unwrap_or_else(|| "sgp1".into())
        };

        let stale_warning = preset.and_then(|p| {
            self.lock_repo()
                .ok()
                .and_then(|r| r.do_snapshots_all(Some(&p.preset.key_fingerprint)).ok())
                .and_then(|all| {
                    all.into_iter()
                        .find(|s| s.account_id == acc.id && s.snapshot_id == picked.id)
                })
                .filter(|s| !s.matches_active_preset)
                .map(|_| {
                    format!(
                        "账号 [{}] 快照 [{}] 的密钥指纹与当前激活预设不一致，建议重跑「构建母机快照」",
                        acc.name, picked.name
                    )
                })
        });

        Ok(ResolvedImage {
            image: picked.id.clone(),
            region,
            desc: picked.name.clone(),
            use_cloud_init: false,
            stale_warning,
        })
    }

    pub fn do_pool_start_up(
        self: &Arc<Self>,
        input: DoPoolUpInput,
    ) -> Result<OperationDto, CoreError> {
        self.spawn_do_operation("up", None, move |core, logger, cancel| async move {
            core.execute_do_up(input, &logger, &cancel, None).await
        })
    }

    pub(crate) async fn execute_do_up(
        &self,
        input: DoPoolUpInput,
        logger: &DoLogCollector,
        cancel: &CancellationToken,
        api_base_override: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        let (settings, accounts, resolved_preset) = {
            let repo = self.lock_repo()?;
            (
                repo.do_pool_settings()?,
                repo.do_accounts_raw()?,
                repo.do_pool_active_preset_resolved(&self.sealing).ok(),
            )
        };
        let active_tag = input
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&settings.default_tag)
            .to_string();
        let filter: HashSet<&str> = input.account_ids.iter().map(String::as_str).collect();
        let targets: Vec<RawDoAccountRow> = accounts
            .into_iter()
            .filter(|a| a.has_api_token && a.lifecycle_status == "active")
            .filter(|a| {
                if filter.is_empty() {
                    a.enabled
                } else {
                    filter.contains(a.id.as_str())
                }
            })
            .collect();
        if targets.is_empty() {
            return Err(CoreError::validation("没有可参与批量拉起的启用 DO 账号"));
        }

        let ts = format_timestamp_tag();
        let batch_tag = format!("batch-{ts}");
        let mut plan: Vec<(RawDoAccountRow, u32)> = Vec::new();
        let mut remaining_total = input.total_count;
        for acc in targets {
            let mut cnt = if input.count_per_account > 0 {
                input.count_per_account
            } else {
                acc.default_count.unwrap_or(settings.default_count)
            };
            if input.total_count > 0 {
                if remaining_total == 0 {
                    break;
                }
                cnt = cnt.min(remaining_total);
                remaining_total -= cnt;
            }
            if cnt > 0 {
                plan.push((acc, cnt));
            }
        }
        if plan.is_empty() {
            return Err(CoreError::validation("计划创建台数为 0"));
        }

        let cloud_init_script = resolved_preset
            .as_ref()
            .map(|p| build_preset_user_data(p, false));
        let preset_id = resolved_preset.as_ref().map(|p| p.preset.id.clone());

        logger.log(
            &format!(
                "[1/2] 开始向 {} 个账号并发批量创建实例（标签：{active_tag}, {batch_tag}）...",
                plan.len()
            ),
            "info",
        );
        logger.progress("提交创建", "正在并发向各 DO 账号提交创建请求", 0.1);

        struct SubmittedAcc {
            acc: RawDoAccountRow,
            client: DoApiClient,
            expected: usize,
            use_cloud_init: bool,
        }

        let sem = Arc::new(Semaphore::new(DO_API_CONCURRENCY));
        let mut futs = FuturesUnordered::new();
        let chunk_sleep = if api_base_override.is_some() {
            Duration::from_millis(5)
        } else {
            Duration::from_secs(2)
        };

        for (acc, cnt) in plan {
            let sem = Arc::clone(&sem);
            let settings = settings.clone();
            let active_tag = active_tag.clone();
            let batch_tag = batch_tag.clone();
            let ts = ts.clone();
            let resolved_preset = resolved_preset.clone();
            let cloud_init_script = cloud_init_script.clone();
            let force_ci = input.use_cloud_init_override;
            let cancel = cancel.clone();
            let api_base = api_base_override.map(ToString::to_string);
            let preset_id = preset_id.clone();

            futs.push(async move {
                let _permit = sem.acquire_owned().await.ok();
                if cancel.is_cancelled() {
                    return (
                        acc.name.clone(),
                        Err(CoreError::new(codes::CANCELLED, "任务已取消", false)),
                    );
                }
                let acc_name = acc.name.clone();
                let res: Result<(SubmittedAcc, Option<String>, String), CoreError> = async {
                    let (client, _) = self
                        .build_do_client_for_account(&settings, &acc, api_base.as_deref())
                        .await?;
                    let resolved = self
                        .resolve_account_image_and_region(
                            &acc,
                            &client,
                            resolved_preset.as_ref(),
                            force_ci,
                        )
                        .await?;
                    let size = if acc.size.trim().is_empty() {
                        settings.default_size.clone()
                    } else {
                        acc.size.clone()
                    };
                    let safe_acc = sanitize_droplet_slug(&acc.name);
                    let names: Vec<String> = (1..=cnt)
                        .map(|i| format!("vpn-{safe_acc}-{ts}-{i:03}"))
                        .collect();
                    let ud = if resolved.use_cloud_init {
                        cloud_init_script.as_deref()
                    } else {
                        None
                    };
                    let tags = vec![active_tag.clone(), batch_tag.clone()];
                    let mut created_total = 0usize;
                    let mut partial_warn: Option<String> = None;
                    for (chunk_idx, chunk) in names.chunks(10).enumerate() {
                        if chunk_idx > 0 {
                            sleep_or_cancel(chunk_sleep, &cancel).await?;
                        }
                        match client
                            .create_droplets(chunk, &resolved.region, &size, &resolved.image, &tags, ud)
                            .await
                        {
                            Ok(created) => {
                                if let Ok(repo) = self.lock_repo() {
                                    for d in &created {
                                        let _ = repo.do_upsert_droplet(
                                            &acc.id,
                                            d,
                                            false,
                                            preset_id.as_deref(),
                                            resolved.use_cloud_init,
                                        );
                                    }
                                }
                                created_total += created.len();
                            }
                            Err(e) if created_total > 0 => {
                                partial_warn = Some(format!(
                                    "账号 [{}] 后续分批提交失败（已提交 {created_total}/{cnt} 台，将继续等待已创建实例就绪）：{}",
                                    acc.name, e.message
                                ));
                                break;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    let combined_warn = match (resolved.stale_warning, partial_warn) {
                        (Some(a), Some(b)) => Some(format!("{a}；{b}")),
                        (a, b) => a.or(b),
                    };
                    let info_line = format!(
                        "  -> [{}] 区域={} | 镜像={} ({}) | 已提交 {created_total} 台",
                        acc.name, resolved.region, resolved.image, resolved.desc
                    );
                    Ok((
                        SubmittedAcc {
                            acc,
                            client,
                            expected: created_total,
                            use_cloud_init: resolved.use_cloud_init,
                        },
                        combined_warn,
                        info_line,
                    ))
                }
                .await;
                (acc_name, res)
            });
        }

        let mut submitted: Vec<SubmittedAcc> = Vec::new();
        while let Some((acc_name, res)) = futs.next().await {
            match res {
                Ok((sub, warn, line)) => {
                    if let Some(w) = warn {
                        logger.log(&format!("⚠ {w}"), "warn");
                    }
                    logger.log(&line, "info");
                    submitted.push(sub);
                }
                Err(e) => {
                    if e.code == codes::CANCELLED {
                        return Err(e);
                    }
                    logger.log(
                        &format!("✗ 账号 [{acc_name}] 创建失败（继续其余账号）：{}", e.message),
                        "error",
                    );
                }
            }
        }

        let total_expected: usize = submitted.iter().map(|s| s.expected).sum();
        if total_expected == 0 {
            return Err(CoreError::validation("没有成功提交任何实例创建请求"));
        }

        logger.log(
            &format!("[2/2] 共提交 {total_expected} 台，并发等待全部开机并分配公网 IP..."),
            "info",
        );

        let poll_interval = if api_base_override.is_some() {
            Duration::from_millis(20)
        } else {
            Duration::from_secs(5)
        };
        let mut ready_refs: Vec<DoDropletRef> = Vec::new();
        for attempt in 1..=72 {
            sleep_or_cancel(poll_interval, cancel).await?;
            let mut cur_ready: Vec<DoDropletRef> = Vec::new();
            let mut poll_futs = FuturesUnordered::new();
            for item in &submitted {
                let bt = batch_tag.clone();
                let client = item.client.clone();
                let aid = item.acc.id.clone();
                let aname = item.acc.name.clone();
                let use_ci = item.use_cloud_init;
                let pid = preset_id.clone();
                poll_futs.push(async move {
                    let res = client.list_droplets_by_tag(&bt).await;
                    (aid, aname, use_ci, pid, res)
                });
            }
            while let Some((aid, aname, use_ci, pid, res)) = poll_futs.next().await {
                match res {
                    Ok(ds) => {
                        if let Ok(repo) = self.lock_repo() {
                            for d in &ds {
                                let _ = repo.do_upsert_droplet(
                                    &aid,
                                    d,
                                    false,
                                    pid.as_deref(),
                                    use_ci,
                                );
                            }
                        }
                        for d in ds {
                            if d.status == "active" && d.public_ipv4().is_some() {
                                cur_ready.push(DoDropletRef {
                                    account_id: aid.clone(),
                                    droplet_id: d.id.to_string(),
                                });
                            }
                        }
                    }
                    Err(e) => {
                        logger.log(&format!("⚠ 轮询 [{aname}] 失败：{}", e.message), "warn");
                    }
                }
            }
            ready_refs = cur_ready;
            logger.progress(
                "等待开机就绪",
                &format!("全局就绪进度 {}/{total_expected}（第 {attempt} 次）", ready_refs.len()),
                0.35 + 0.5 * (ready_refs.len() as f64 / total_expected as f64),
            );
            logger.log(
                &format!("  -> 全局就绪进度：{}/{total_expected}", ready_refs.len()),
                "info",
            );
            self.emit_do_pool_changed();
            if ready_refs.len() >= total_expected {
                break;
            }
        }

        if submitted.iter().any(|s| s.use_cloud_init) {
            logger.log(
                "提示：含 cloud-init 实例，开机后需额外等待约 60~90 秒待 sing-box 自动安装完成。",
                "warn",
            );
        }

        if input.auto_import_proxies && !ready_refs.is_empty() {
            logger.progress("导入代理", "正在将就绪实例导入本程序「分组与代理」", 0.9);
            match self
                .execute_do_import_proxies(
                    DoPoolImportProxiesInput {
                        droplets: ready_refs.clone(),
                        vless: true,
                        hy2: input.import_hy2,
                    },
                    cancel,
                )
                .await
            {
                Ok(r) => logger.log(
                    &format!(
                        "✓ 已导入本程序「分组与代理」：新增 {}，更新 {}，跳过 {}",
                        r.added, r.updated, r.skipped
                    ),
                    "info",
                ),
                Err(e) => logger.log(&format!("⚠ 自动导入本程序代理失败：{}", e.message), "warn"),
            }
        }

        if input.auto_sync_clash && !ready_refs.is_empty() {
            let sync_mode = input
                .clash_sync_mode
                .as_deref()
                .filter(|m| matches!(*m, "full" | "ips_only"))
                .unwrap_or("full")
                .to_string();
            let sync_in = DoPoolClashSyncInput {
                render: DoPoolRenderInput {
                    account_ids: Vec::new(),
                    batch_tag: None,
                    include_hy2: settings.include_hy2_in_script,
                    name_prefix: Some(settings.script_name_prefix.clone()),
                    create_dedicated_group: settings.create_dedicated_group,
                    dedicated_group_name: Some(settings.dedicated_group_name.clone()),
                },
                mode: sync_mode,
                script_path: None,
            };
            match self
                .do_pool_clash_sync(sync_in.clone(), None)
                .and_then(|preview| self.do_pool_clash_sync(sync_in, Some(preview)))
            {
                Ok(p) => logger.log(
                    &format!("✓ 已自动同步 {} 个 IP 到 Clash Script.js ({})", p.ip_count, p.path),
                    "info",
                ),
                Err(e) => logger.log(&format!("⚠ 自动同步 Clash 失败：{}", e.message), "warn"),
            }
        }

        let summary = format!(
            "批次 [{batch_tag}] 已就绪 {}/{total_expected} 台",
            ready_refs.len()
        );
        logger.log(&format!("✓ {summary}"), "info");
        Ok(Some(summary))
    }

    pub fn do_pool_start_down(
        self: &Arc<Self>,
        input: DoPoolDownInput,
    ) -> Result<OperationDto, CoreError> {
        self.spawn_do_operation("down", None, move |core, logger, cancel| async move {
            core.execute_do_down(input, &logger, &cancel, None).await
        })
    }

    pub(crate) async fn execute_do_down(
        &self,
        input: DoPoolDownInput,
        logger: &DoLogCollector,
        cancel: &CancellationToken,
        api_base_override: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        let (settings, accounts, cached_droplets) = {
            let repo = self.lock_repo()?;
            (
                repo.do_pool_settings()?,
                repo.do_accounts_raw()?,
                repo.do_droplets_all()?,
            )
        };
        let acc_map: HashMap<String, RawDoAccountRow> =
            accounts.into_iter().map(|a| (a.id.clone(), a)).collect();

        let mut destroyed_cached: Vec<DoDropletView> = Vec::new();
        let mut destroyed_keys: Vec<(String, i64)> = Vec::new();
        let mut total_deleted = 0usize;
        let mut failed_accounts = 0usize;

        if !input.droplets.is_empty() {
            // 按指定实例精准销毁
            logger.log(
                &format!("开始销毁指定的 {} 台实例...", input.droplets.len()),
                "info",
            );
            let mut by_acc: HashMap<String, Vec<i64>> = HashMap::new();
            for r in &input.droplets {
                if let Ok(did) = r.droplet_id.trim().parse::<i64>() {
                    by_acc.entry(r.account_id.clone()).or_default().push(did);
                }
            }
            for (aid, dids) in by_acc {
                let Some(acc) = acc_map.get(&aid) else {
                    continue;
                };
                match self
                    .build_do_client_for_account(&settings, acc, api_base_override)
                    .await
                {
                    Ok((client, _)) => {
                        for did in dids {
                            if cancel.is_cancelled() {
                                return Err(CoreError::new(codes::CANCELLED, "任务已取消", false));
                            }
                            match client.delete_droplet(did).await {
                                Ok(()) => {
                                    total_deleted += 1;
                                    destroyed_keys.push((aid.clone(), did));
                                    if let Some(d) = cached_droplets
                                        .iter()
                                        .find(|x| x.account_id == aid && x.droplet_id == did.to_string())
                                    {
                                        destroyed_cached.push(d.clone());
                                    }
                                    logger.log(
                                        &format!("✓ [{}] 已销毁实例 {did}", acc.name),
                                        "info",
                                    );
                                }
                                Err(e) => {
                                    failed_accounts += 1;
                                    logger.log(
                                        &format!("✗ [{}] 销毁实例 {did} 失败：{}", acc.name, e.message),
                                        "error",
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => {
                        failed_accounts += 1;
                        logger.log(&format!("✗ [{}] 无法连接 API：{}", acc.name, e.message), "error");
                    }
                }
            }
        } else {
            // 按 Tag 批量销毁（默认 activeTag，支持按批次 Tag）
            let target_tag = input
                .tag
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&settings.default_tag)
                .to_string();
            let filter: HashSet<&str> = input.account_ids.iter().map(String::as_str).collect();
            let targets: Vec<RawDoAccountRow> = acc_map
                .values()
                .filter(|a| a.has_api_token)
                .filter(|a| filter.is_empty() || filter.contains(a.id.as_str()))
                .cloned()
                .collect();

            logger.log(
                &format!(
                    "开始遍历 {} 个 DO 账号按标签 [{target_tag}] 一键销毁停费...",
                    targets.len()
                ),
                "info",
            );
            logger.progress("销毁停费", "正在并发向各 DO 账号下发销毁指令", 0.2);

            let sem = Arc::new(Semaphore::new(DO_API_CONCURRENCY));
            let mut futs = FuturesUnordered::new();

            for acc in &targets {
                let acc = acc.clone();
                let settings = settings.clone();
                let target_tag = target_tag.clone();
                let include_tmp = input.include_temp_mothers;
                let sem = Arc::clone(&sem);
                let api_base = api_base_override.map(ToString::to_string);
                futs.push(async move {
                    let _permit = sem.acquire_owned().await.ok();
                    let res: Result<(Vec<DoApiDroplet>, Vec<DoApiDroplet>), CoreError> = async {
                        let (client, _) = self
                            .build_do_client_for_account(&settings, &acc, api_base.as_deref())
                            .await?;
                        let ds = client.list_droplets_by_tag(&target_tag).await?;
                        if !ds.is_empty() {
                            client.delete_droplets_by_tag(&target_tag).await?;
                        }
                        let mut tmps = Vec::new();
                        if include_tmp {
                            tmps = client.list_droplets_by_tag(TEMP_MOTHER_TAG).await?;
                            if !tmps.is_empty() {
                                client.delete_droplets_by_tag(TEMP_MOTHER_TAG).await?;
                            }
                        }
                        Ok((ds, tmps))
                    }
                    .await;
                    (acc, res)
                });
            }

            while let Some((acc, res)) = futs.next().await {
                match res {
                    Ok((ds, tmps)) => {
                        let cnt = ds.len() + tmps.len();
                        if cnt == 0 {
                            // 清理本地该账号同标签的陈旧缓存记录，避免云端已手动删光后界面残留幽灵行
                            for cached in cached_droplets.iter().filter(|x| {
                                x.account_id == acc.id
                                    && ((!x.is_temp_mother && x.tags.iter().any(|t| t == &target_tag))
                                        || (input.include_temp_mothers && x.is_temp_mother))
                            }) {
                                if let Ok(did) = cached.droplet_id.parse::<i64>() {
                                    destroyed_keys.push((acc.id.clone(), did));
                                    destroyed_cached.push(cached.clone());
                                }
                            }
                            logger.log(
                                &format!("  -> [{}] 无标签 [{target_tag}] 实例，跳过", acc.name),
                                "info",
                            );
                        } else {
                            total_deleted += cnt;
                            for d in ds.into_iter().chain(tmps.into_iter()) {
                                destroyed_keys.push((acc.id.clone(), d.id));
                                if let Some(cached) = cached_droplets.iter().find(|x| {
                                    x.account_id == acc.id && x.droplet_id == d.id.to_string()
                                }) {
                                    destroyed_cached.push(cached.clone());
                                }
                            }
                            logger.log(
                                &format!("✓ [{}] 已一键下发销毁 {cnt} 台实例", acc.name),
                                "info",
                            );
                        }
                    }
                    Err(e) => {
                        failed_accounts += 1;
                        logger.log(
                            &format!("✗ [{}] 销毁失败（继续清理其他账号）：{}", acc.name, e.message),
                            "error",
                        );
                    }
                }
            }

            // 销毁后等待 5 秒自动复核归零（防止遗漏扣费）
            if total_deleted > 0 {
                let verify_wait = if api_base_override.is_some() {
                    Duration::from_millis(20)
                } else {
                    Duration::from_secs(5)
                };
                logger.progress("复核归零", "等待 5 秒后自动复核全部账号残留实例", 0.75);
                let _ = sleep_or_cancel(verify_wait, cancel).await;
                let mut leftover = 0usize;
                for acc in &targets {
                    if let Ok((client, _)) = self
                        .build_do_client_for_account(&settings, acc, api_base_override)
                        .await
                    {
                        if let Ok(rem) = client.list_droplets_by_tag(&target_tag).await {
                            leftover += rem.len();
                            if !rem.is_empty() {
                                logger.log(
                                    &format!("⚠ [{}] 复核仍有 {} 台实例正在销毁中", acc.name, rem.len()),
                                    "warn",
                                );
                            }
                        }
                    }
                }
                if leftover == 0 {
                    logger.log("✓ 归零复核通过：所选账号已无残留节点（费用 $0/小时）", "info");
                }
            }
        }

        if input.remove_imported_proxies && !destroyed_cached.is_empty() {
            match self.proxies().remove_do_droplet_proxies(&destroyed_cached) {
                Ok((removed, skipped)) => {
                    if removed > 0 || skipped > 0 {
                        self.emit_do_proxy_changed();
                        logger.log(
                            &format!(
                                "已清理关联的本程序代理节点：移除 {removed} 个{}",
                                if skipped > 0 {
                                    format!("，{skipped} 个仍被分组/窗口引用已保留")
                                } else {
                                    String::new()
                                }
                            ),
                            "info",
                        );
                    }
                }
                Err(e) => logger.log(&format!("⚠ 清理本程序关联代理节点失败：{}", e.message), "warn"),
            }
        }

        if !destroyed_keys.is_empty() {
            if let Ok(repo) = self.lock_repo() {
                let _ = repo.do_remove_droplets_cache(&destroyed_keys);
            }
        }

        let summary = format!(
            "已下发销毁 {total_deleted} 台实例{}",
            if failed_accounts > 0 {
                format!("（{failed_accounts} 项出错，请检查日志）")
            } else {
                String::new()
            }
        );
        logger.log(&summary, "info");
        if total_deleted == 0 && failed_accounts > 0 {
            return Err(CoreError::validation(summary));
        }
        Ok(Some(summary))
    }

    pub fn do_pool_start_recreate_droplet(
        self: &Arc<Self>,
        input: DoPoolRecreateDropletInput,
    ) -> Result<OperationDto, CoreError> {
        self.spawn_do_operation(
            "recreate",
            Some(input.account_id.clone()),
            move |core, logger, cancel| async move {
                core.execute_do_recreate_droplet(input, &logger, &cancel, None)
                    .await
            },
        )
    }

    pub(crate) async fn execute_do_recreate_droplet(
        &self,
        input: DoPoolRecreateDropletInput,
        logger: &DoLogCollector,
        cancel: &CancellationToken,
        api_base_override: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        let did: i64 = input
            .droplet_id
            .trim()
            .parse()
            .map_err(|_| CoreError::validation("无效的 Droplet ID"))?;
        let (settings, acc, old_droplet, resolved_preset) = {
            let repo = self.lock_repo()?;
            let settings = repo.do_pool_settings()?;
            let acc = repo.do_account_raw(&input.account_id)?;
            let old = repo
                .do_droplets_all()?
                .into_iter()
                .find(|d| d.account_id == input.account_id && d.droplet_id == input.droplet_id)
                .ok_or_else(|| CoreError::not_found("未找到该 DO 实例记录"))?;
            let preset = repo.do_pool_active_preset_resolved(&self.sealing).ok();
            (settings, acc, old, preset)
        };

        let (client, _) = self
            .build_do_client_for_account(&settings, &acc, api_base_override)
            .await?;

        logger.log(
            &format!(
                "[1/2] 销毁旧实例 [{}] (ID: {}, IP: {})...",
                old_droplet.name,
                did,
                old_droplet.public_ipv4.as_deref().unwrap_or("—")
            ),
            "info",
        );
        client.delete_droplet(did).await?;
        let had_vless = old_droplet.imported_vless_node_id.is_some();
        let had_hy2 = old_droplet.imported_hy2_node_id.is_some();
        let _ = self
            .proxies()
            .remove_do_droplet_proxies(std::slice::from_ref(&old_droplet));
        self.emit_do_proxy_changed();
        if let Ok(repo) = self.lock_repo() {
            let _ = repo.do_remove_droplets_cache(&[(acc.id.clone(), did)]);
        }

        logger.log("[2/2] 同账号同区补开 1 台新实例换 IP...", "info");
        let mut acc_for_region = acc.clone();
        if acc_for_region.region.trim().is_empty() {
            acc_for_region.region = old_droplet.region.clone();
        }
        let resolved_img = self
            .resolve_account_image_and_region(
                &acc_for_region,
                &client,
                resolved_preset.as_ref(),
                if old_droplet.use_cloud_init {
                    Some(true)
                } else {
                    None
                },
            )
            .await?;
        let ud = if resolved_img.use_cloud_init {
            resolved_preset
                .as_ref()
                .map(|p| build_preset_user_data(p, false))
        } else {
            None
        };
        let ts = format_timestamp_tag();
        let new_name = format!("vpn-{}-{ts}-r1", sanitize_droplet_slug(&acc.name));
        let batch_tag = old_droplet
            .batch_tag
            .clone()
            .unwrap_or_else(|| format!("batch-{ts}"));
        let tags = vec![settings.default_tag.clone(), batch_tag];
        let created = client
            .create_droplets(
                &[new_name],
                &resolved_img.region,
                &old_droplet.size_slug,
                &resolved_img.image,
                &tags,
                ud.as_deref(),
            )
            .await?;
        let new_d = created
            .into_iter()
            .next()
            .ok_or_else(|| CoreError::internal("创建替换实例未返回 Droplet"))?;
        let preset_id = resolved_preset.as_ref().map(|p| p.preset.id.clone());

        let poll_interval = if api_base_override.is_some() {
            Duration::from_millis(20)
        } else {
            Duration::from_secs(5)
        };
        let mut ready_droplet = new_d.clone();
        for _ in 1..=60 {
            if ready_droplet.status == "active" && ready_droplet.public_ipv4().is_some() {
                break;
            }
            sleep_or_cancel(poll_interval, cancel).await?;
            if let Ok(d) = client.get_droplet(new_d.id).await {
                ready_droplet = d;
            }
        }
        if let Ok(repo) = self.lock_repo() {
            let _ = repo.do_upsert_droplet(
                &acc.id,
                &ready_droplet,
                false,
                preset_id.as_deref(),
                resolved_img.use_cloud_init,
            );
        }

        let new_ip = ready_droplet.public_ipv4().unwrap_or_else(|| "待分配".into());
        if input.sync_imported_proxy && (had_vless || had_hy2) && ready_droplet.public_ipv4().is_some() {
            let _ = self
                .execute_do_import_proxies(
                    DoPoolImportProxiesInput {
                        droplets: vec![DoDropletRef {
                            account_id: acc.id.clone(),
                            droplet_id: ready_droplet.id.to_string(),
                        }],
                        vless: had_vless || !had_hy2,
                        hy2: had_hy2,
                    },
                    cancel,
                )
                .await;
        }
        let summary = format!("换 IP 完成：[{}] 新实例 {} ({new_ip})", acc.name, ready_droplet.name);
        logger.log(&format!("✓ {summary}"), "info");
        Ok(Some(summary))
    }

    pub fn do_pool_start_import_proxies(
        self: &Arc<Self>,
        input: DoPoolImportProxiesInput,
    ) -> Result<OperationDto, CoreError> {
        self.spawn_do_operation(
            "import-proxies",
            None,
            move |core, logger, cancel| async move {
                let res = core.execute_do_import_proxies(input, &cancel).await?;
                let summary = format!(
                    "已导入本程序「分组与代理」：新增 {}，更新 {}，跳过 {}",
                    res.added, res.updated, res.skipped
                );
                logger.log(&format!("✓ {summary}"), "info");
                Ok(Some(summary))
            },
        )
    }

    pub(crate) async fn execute_do_import_proxies(
        &self,
        input: DoPoolImportProxiesInput,
        cancel: &CancellationToken,
    ) -> Result<DoPoolImportProxiesResult, CoreError> {
        if !input.vless && !input.hy2 {
            return Err(CoreError::validation("请至少选择一种导入协议（VLESS 或 Hy2）"));
        }
        let (settings, resolved, all_droplets) = {
            let repo = self.lock_repo()?;
            (
                repo.do_pool_settings()?,
                repo.do_pool_active_preset_resolved(&self.sealing)?,
                repo.do_droplets_all()?,
            )
        };
        let filter: HashSet<(&str, &str)> = input
            .droplets
            .iter()
            .map(|r| (r.account_id.as_str(), r.droplet_id.as_str()))
            .collect();

        let targets: Vec<DoDropletView> = all_droplets
            .into_iter()
            .filter(|d| !d.is_temp_mother && d.public_ipv4.as_deref().is_some_and(|s| !s.is_empty()))
            .filter(|d| {
                filter.is_empty()
                    || filter.contains(&(d.account_id.as_str(), d.droplet_id.as_str()))
            })
            .collect();

        if targets.is_empty() {
            return Err(CoreError::validation("没有带公网 IP 的可导入实例"));
        }

        let mut items = Vec::with_capacity(targets.len());
        for (idx, d) in targets.iter().enumerate() {
            let Ok(did) = d.droplet_id.parse::<i64>() else {
                continue;
            };
            let Some([vless_val, hy2_val]) =
                droplet_proxy_clients(d, &resolved, idx, &settings.script_name_prefix)
            else {
                continue;
            };
            items.push((
                d.account_id.clone(),
                did,
                if input.vless { Some(vless_val) } else { None },
                if input.hy2 { Some(hy2_val) } else { None },
                d.imported_vless_node_id.clone(),
                d.imported_hy2_node_id.clone(),
            ));
        }

        let res = self.proxies().import_do_droplets(items, cancel).await?;
        self.emit_do_proxy_changed();
        self.emit_do_pool_changed();
        Ok(res)
    }
}
