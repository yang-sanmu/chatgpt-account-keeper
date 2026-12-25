use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::json;
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::api::{DoApiClient, DoApiDroplet, DEFAULT_DO_API_BASE};
use super::artifacts::{default_clash_script_path, droplet_proxy_clients};
use super::auto_down::{build_auto_down_state, PendingAutoDownTrigger};
use super::cloud_init::build_preset_user_data;
use super::model::*;
use super::store::{resolve_do_profile_dir, RawDoAccountRow};
use crate::dto::OperationDto;
use crate::error::{codes, CoreError};
use crate::runtime::{now_epoch_ms, OperationDeclareOptions, OperationHandle, TrackedOutcome};
use crate::storage::repository::now_iso;
use crate::KeeperCore;

const TEMP_MOTHER_TAG: &str = "vpn-mother-tmp";
const DO_API_CONCURRENCY: usize = 6;

type DropletDeletionResult = (Vec<DoApiDroplet>, Vec<DoApiDroplet>, bool, Option<String>);
type DropletProxyOverrides = HashMap<(String, i64), (Option<String>, Option<String>)>;

#[derive(Clone)]
struct ActiveDoTask {
    action: String,
    run_id: Option<String>,
    is_write: bool,
    /// `None` 表示作用范围为全局/全部账号；`Some(set)` 表示限定账号集合。
    account_ids: Option<HashSet<String>>,
    cancel: CancellationToken,
}

fn scopes_overlap(a: &Option<HashSet<String>>, b: &Option<HashSet<String>>) -> bool {
    match (a, b) {
        (None, _) | (_, None) => true,
        (Some(sa), Some(sb)) => sa.iter().any(|id| sb.contains(id)),
    }
}

#[derive(Default)]
pub struct DoPoolManager {
    active: Mutex<HashMap<String, ActiveDoTask>>,
    pub(crate) auto_down_notify: Arc<Notify>,
    pub(crate) auto_down_started: Arc<AtomicBool>,
    pub(crate) auto_down_generation: Arc<AtomicU64>,
    auto_down_draining: Arc<AtomicBool>,
    pub(crate) auto_down_pending: Mutex<Option<PendingAutoDownTrigger>>,
    auto_down_task: Mutex<Option<JoinHandle<()>>>,
}

impl DoPoolManager {
    pub(crate) fn notify_auto_down(&self) {
        self.auto_down_notify.notify_one();
    }

    pub(crate) fn is_auto_down_draining(&self) -> bool {
        self.auto_down_draining.load(Ordering::SeqCst)
    }

    pub fn set_auto_down_draining(&self, draining: bool) {
        self.auto_down_draining.store(draining, Ordering::SeqCst);
        self.auto_down_notify.notify_waiters();
    }

    pub(crate) fn is_auto_down_waiting_retry(&self) -> bool {
        if self.is_auto_down_draining() {
            return false;
        }
        self.auto_down_pending
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    pub(crate) fn set_auto_down_pending(&self, next: Option<PendingAutoDownTrigger>) -> bool {
        if let Ok(mut guard) = self.auto_down_pending.lock() {
            let prev_some = guard.is_some();
            let next_some = next.is_some();
            *guard = next;
            return prev_some != next_some;
        }
        false
    }

    pub(crate) fn peek_auto_down_pending(&self) -> Option<PendingAutoDownTrigger> {
        self.auto_down_pending.lock().ok().and_then(|g| g.clone())
    }

    pub(crate) fn clear_auto_down_pending(&self) -> bool {
        self.set_auto_down_pending(None)
    }

    pub(crate) fn reconcile_auto_down_pending(
        &self,
        fixed_times_enabled: bool,
        fixed_times: &[String],
        countdown_target_at: Option<&str>,
    ) -> bool {
        if let Ok(mut guard) = self.auto_down_pending.lock() {
            let prev_some = guard.is_some();
            if let Some(pending) = guard.as_mut() {
                if !pending.reconcile(fixed_times_enabled, fixed_times, countdown_target_at) {
                    *guard = None;
                }
            }
            return prev_some != guard.is_some();
        }
        false
    }

    pub(crate) fn set_auto_down_task(&self, handle: JoinHandle<()>) {
        if let Ok(mut guard) = self.auto_down_task.lock() {
            if let Some(prev) = guard.replace(handle) {
                prev.abort();
            }
        }
    }

    pub fn stop_auto_down(&self) {
        self.auto_down_draining.store(true, Ordering::SeqCst);
        self.auto_down_generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.auto_down_pending.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = self.auto_down_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
        self.auto_down_started.store(false, Ordering::SeqCst);
        self.auto_down_notify.notify_waiters();
    }

    pub fn cancel_all(&self) {
        if let Ok(map) = self.active.lock() {
            for task in map.values() {
                task.cancel.cancel();
            }
        }
    }

    pub fn cancel(&self, run_id_or_action: &str) {
        if let Ok(map) = self.active.lock() {
            if let Some(task) = map.get(run_id_or_action) {
                task.cancel.cancel();
                return;
            }
            for task in map.values() {
                if task.run_id.as_deref() == Some(run_id_or_action)
                    || task.action == run_id_or_action
                {
                    task.cancel.cancel();
                }
            }
        }
    }

    pub(crate) fn bind_run_id(&self, lease_key: &str, run_id: String) {
        if let Ok(mut map) = self.active.lock() {
            if let Some(task) = map.get_mut(lease_key) {
                task.run_id = Some(run_id);
            }
        }
    }

    pub fn active_actions(&self) -> Vec<String> {
        self.active
            .lock()
            .map(|m| m.values().map(|t| t.action.clone()).collect())
            .unwrap_or_default()
    }

    pub fn is_action_active(&self, action: &str) -> bool {
        self.active
            .lock()
            .map(|m| m.values().any(|t| t.action == action))
            .unwrap_or(false)
    }

    pub fn is_account_busy(&self, account_id: &str) -> bool {
        self.active
            .lock()
            .map(|m| {
                m.values().any(|t| {
                    t.account_ids
                        .as_ref()
                        .is_none_or(|set| set.contains(account_id))
                })
            })
            .unwrap_or(false)
    }

    pub(crate) fn try_reserve(
        &self,
        lease_key: String,
        action: &str,
        is_write: bool,
        account_ids: Option<HashSet<String>>,
        cancel: CancellationToken,
    ) -> Result<(), CoreError> {
        let mut map = self
            .active
            .lock()
            .map_err(|_| CoreError::internal("DO 任务锁已损坏"))?;
        for existing in map.values() {
            if existing.action == action {
                return Err(CoreError::conflict(format!(
                    "已有正在运行的 DO 任务（{action}），请等待完成或先取消"
                )));
            }
            if (existing.is_write || is_write)
                && scopes_overlap(&existing.account_ids, &account_ids)
            {
                return Err(CoreError::conflict(format!(
                    "目标账号正被 DO 任务「{}」占用，请等待其结束或先取消",
                    existing.action
                )));
            }
        }
        map.insert(
            lease_key,
            ActiveDoTask {
                action: action.to_string(),
                run_id: None,
                is_write,
                account_ids,
                cancel,
            },
        );
        Ok(())
    }

    pub(crate) fn release(&self, lease_key: &str) {
        if let Ok(mut map) = self.active.lock() {
            map.remove(lease_key);
        }
    }
}

struct ScopedDoLease<'a> {
    manager: &'a DoPoolManager,
    lease_key: String,
}

impl Drop for ScopedDoLease<'_> {
    fn drop(&mut self) {
        self.manager.release(&self.lease_key);
        self.manager.notify_auto_down();
    }
}

struct ActiveLease {
    core: Arc<KeeperCore>,
    lease_key: String,
}

impl Drop for ActiveLease {
    fn drop(&mut self) {
        self.core.do_pool.release(&self.lease_key);
        self.core.do_pool.notify_auto_down();
        self.core.emit_event("doPool.changed", json!({}));
    }
}

pub(crate) struct ScheduledDownMeta {
    pub trigger_kind: String,
    pub trigger_label: String,
    pub clear_countdown_target: Option<String>,
}

pub(crate) struct DoLogCollector {
    core: Arc<KeeperCore>,
    run_id: String,
    op: OperationHandle,
    secrets: Vec<String>,
    buf: Mutex<String>,
}

impl DoLogCollector {
    pub(crate) fn new(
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
        if clean.contains("dop_v1_") {
            if let Ok(re) = regex::Regex::new(r"dop_v1_[A-Za-z0-9_-]+") {
                clean = re.replace_all(&clean, "dop_v1_[REDACTED]").into_owned();
            }
        }
        clean
    }

    pub(crate) fn log(&self, line: &str, level: &str) {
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

    pub(crate) fn text(&self) -> String {
        self.buf.lock().map(|b| b.clone()).unwrap_or_default()
    }
}

struct ResolvedImage {
    image: String,
    region: String,
    desc: String,
    use_cloud_init: bool,
    preset_id: Option<String>,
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

fn make_unique_batch_tag() -> String {
    let suffix = Uuid::new_v4().simple().to_string();
    format!("batch-{}-{}", format_timestamp_tag(), &suffix[..6])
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

fn account_scope_from_ids(ids: &[String]) -> Option<HashSet<String>> {
    let set: HashSet<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if set.is_empty() {
        None
    } else {
        Some(set)
    }
}

impl KeeperCore {
    pub(crate) fn emit_do_pool_changed(&self) {
        self.emit_event("doPool.changed", json!({}));
    }

    fn emit_do_proxy_changed(&self) {
        if let Ok(state) = self.proxies().get_state() {
            self.emit_event("proxyState.changed", json!(state));
        }
    }

    /// 按全局 `api_network_mode` 与账号 `proxy_id` 构建并运行 DigitalOcean API 客户端。
    ///
    /// - `direct`：显式 `no_proxy()`，绝不偷用环境变量代理；
    /// - `inherit`：复用 `ProxyManager::with_subscription_http_proxy`（完整支持 Direct 旁路、System HTTP/SOCKS5 桥接与 PAC/不可用报错、Relay 节点校验）；
    /// - `account_proxy`：账号绑定节点则经该节点（不可用直接报错），否则显式直连。
    async fn with_do_client_with_credentials<T, F, Fut>(
        &self,
        settings: &DoPoolSettings,
        token: String,
        proxy_id: Option<&str>,
        api_base_override: Option<&str>,
        action: F,
    ) -> Result<T, CoreError>
    where
        F: FnOnce(DoApiClient) -> Fut,
        Fut: Future<Output = Result<T, CoreError>>,
    {
        if api_base_override.is_some() {
            let client = DoApiClient::new(token, None, api_base_override)?;
            return action(client).await;
        }
        match settings.api_network_mode.as_str() {
            "direct" => {
                let client = DoApiClient::new(token, None, None)?;
                action(client).await
            }
            "inherit" => {
                self.proxies()
                    .with_subscription_http_proxy(
                        DEFAULT_DO_API_BASE,
                        move |proxy_url| async move {
                            let client = DoApiClient::new(token, proxy_url.as_deref(), None)?;
                            action(client).await
                        },
                    )
                    .await
            }
            _ => {
                let proxy_url = if let Some(pid) = proxy_id.filter(|s| !s.trim().is_empty()) {
                    self.proxies().ensure_running().await?;
                    match self.proxies().proxy_for_node(Some(pid))? {
                        Some(url) => Some(url),
                        None => {
                            return Err(CoreError::proxy_unavailable(
                                "该 DO 账号绑定的出口代理不可用，请启用节点或切换 API 网络模式",
                            ));
                        }
                    }
                } else {
                    None
                };
                let client = DoApiClient::new(token, proxy_url.as_deref(), None)?;
                action(client).await
            }
        }
    }

    async fn with_do_client_for_account<T, F, Fut>(
        &self,
        settings: &DoPoolSettings,
        acc: &RawDoAccountRow,
        api_base_override: Option<&str>,
        action: F,
    ) -> Result<T, CoreError>
    where
        F: FnOnce(DoApiClient) -> Fut,
        Fut: Future<Output = Result<T, CoreError>>,
    {
        let token = self.lock_repo()?.do_account_token(&acc.id, &self.sealing)?;
        self.with_do_client_with_credentials(
            settings,
            token,
            acc.proxy_id.as_deref(),
            api_base_override,
            action,
        )
        .await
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
        let auto_down_raw = repo.do_pool_auto_down_raw()?;
        let proxy_nodes = repo.read_proxy_store()?.nodes;
        drop(repo);

        let proxy_map: HashMap<&str, _> = proxy_nodes.iter().map(|n| (n.id.as_str(), n)).collect();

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
                let profile_exists =
                    resolve_do_profile_dir(&self.paths.data_directory, &a.profile_rel)
                        .map(|p| p.exists())
                        .unwrap_or(false);
                let pnode = a
                    .proxy_id
                    .as_deref()
                    .and_then(|pid| proxy_map.get(pid).copied());
                let proxy_unavailable =
                    a.proxy_id.is_some() && pnode.is_none_or(|n| !n.enabled || n.missing);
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
                    catalog: a.catalog,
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

        let tz = jiff::tz::TimeZone::system();
        let auto_down = build_auto_down_state(
            &auto_down_raw,
            now_epoch_ms(),
            &tz,
            self.do_pool.is_auto_down_waiting_retry(),
        );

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
            auto_down,
        })
    }

    pub fn do_pool_save_settings(
        &self,
        settings: DoPoolSettings,
    ) -> Result<DoPoolSettings, CoreError> {
        self.ensure_not_draining()?;
        if !self.do_pool.active_actions().is_empty() {
            let prev = self.lock_repo()?.do_pool_settings()?;
            if prev.default_tag != settings.default_tag.trim() {
                return Err(CoreError::conflict(
                    "有 DO 任务正在执行，请完成后再修改默认池标签",
                ));
            }
        }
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
        if !self.do_pool.active_actions().is_empty() {
            return Err(CoreError::conflict(
                "有 DO 任务正在执行，请等待结束后再删除预设",
            ));
        }
        self.lock_repo()?.do_pool_remove_preset(&id)?;
        self.emit_do_pool_changed();
        Ok(())
    }

    pub fn do_account_save(&self, input: DoAccountSave) -> Result<DoPoolState, CoreError> {
        self.ensure_not_draining()?;
        if let Some(id) = input.id.as_deref().filter(|s| !s.is_empty()) {
            let prev = self.lock_repo()?.do_account_raw(id)?;
            if self.do_browsers.is_active(id)
                && (prev.browser_engine != input.browser_engine || prev.proxy_id != input.proxy_id)
            {
                return Err(CoreError::new(
                    codes::PROFILE_IN_USE,
                    "请先关闭该账号浏览器窗口再修改内核或出口代理",
                    true,
                ));
            }
            let touches_credentials_or_lifecycle = input.clear_api_token
                || input
                    .api_token
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                || input.lifecycle_status != prev.lifecycle_status;
            if touches_credentials_or_lifecycle && self.do_pool.is_account_busy(id) {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "该 DO 账号有云端任务正在执行，请等待任务结束后再变更凭据或生命周期状态",
                    true,
                ));
            }
        }
        self.lock_repo()?.do_account_save(&self.sealing, input)?;
        self.emit_do_pool_changed();
        self.do_pool_state()
    }

    pub fn do_account_remove(&self, input: DoAccountRemoveInput) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        if self.do_pool.is_account_busy(&input.id) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "该 DO 账号有云端任务正在执行，请等待任务结束后再删除",
                true,
            ));
        }
        if self.do_browsers.is_active(&input.id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                "请先关闭该 DO 账号的浏览器窗口再删除",
                true,
            ));
        }
        // 要删 Profile 时，先占住目录再删记录：拿不到就什么都不删。
        let claimed = if input.purge_profile {
            let acc = self.lock_repo()?.do_account_raw(&input.id)?;
            Some(
                self.do_browsers
                    .claim_profile_removal(&acc.id, &acc.profile_rel)?,
            )
        } else {
            None
        };
        self.lock_repo()?.do_account_remove(&input.id)?;
        if let Some((lease, dir)) = claimed {
            super::DoAccountBrowserManager::remove_claimed_profile_dir(lease, &dir)?;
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
        // [B05-R2] 复用 try_reserve 取得全局短时写占位，覆盖整个导入过程（无论成功或异常均由 Drop 释放）
        // 防止活跃 DO 任务排队或执行期间被同名覆盖篡改 Token / 默认标签而引发跨账号误删
        let lease_key = format!("import-json-{}", Uuid::new_v4().simple());
        self.do_pool.try_reserve(
            lease_key.clone(),
            "import-json",
            true,
            None,
            CancellationToken::new(),
        )?;
        let _lease = ScopedDoLease {
            manager: &self.do_pool,
            lease_key,
        };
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

    pub async fn do_pool_fetch_catalog(
        &self,
        input: DoPoolFetchCatalogInput,
    ) -> Result<DoAccountCatalog, CoreError> {
        self.execute_do_fetch_catalog(input, None).await
    }

    pub(crate) async fn execute_do_fetch_catalog(
        &self,
        input: DoPoolFetchCatalogInput,
        api_base_override: Option<&str>,
    ) -> Result<DoAccountCatalog, CoreError> {
        self.ensure_not_draining()?;
        let (settings, token, proxy_id, persist_target) = {
            let repo = self.lock_repo()?;
            let settings = repo.do_pool_settings()?;
            let raw_token = input
                .api_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let raw_account_id = input
                .account_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            // proxy_id 语义：
            // - None: 未显式覆写（已有账号沿用其已保存代理，防误直连关联）
            // - Some(""): 显式直连
            // - Some(pid): 显式指定代理节点
            let resolve_proxy = |fallback: Option<String>| -> Option<String> {
                match input.proxy_id.as_deref() {
                    Some(raw) => {
                        let t = raw.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    }
                    None => fallback,
                }
            };

            if let Some(tok) = raw_token {
                if tok.len() > 512 || tok.contains(['\r', '\n', '\0']) {
                    return Err(CoreError::validation("API Token 格式无效"));
                }
                let fallback_proxy = raw_account_id
                    .and_then(|aid| repo.do_account_raw(aid).ok())
                    .and_then(|acc| acc.proxy_id);
                (
                    settings,
                    tok.to_string(),
                    resolve_proxy(fallback_proxy),
                    None,
                )
            } else if let Some(aid) = raw_account_id {
                let acc = repo.do_account_raw(aid)?;
                if acc.lifecycle_status == "closed" {
                    return Err(CoreError::validation(
                        "已注销归档账号无法刷新云端目录，请先恢复启用并配置 API Token",
                    ));
                }
                let tok = repo.do_account_token(&acc.id, &self.sealing)?;
                let sealed_snapshot = repo.do_account_sealed_token(&acc.id)?;
                let pid = resolve_proxy(acc.proxy_id);
                (settings, tok, pid, sealed_snapshot.map(|s| (acc.id, s)))
            } else {
                let accounts = repo.do_accounts_raw()?;
                let picked = accounts
                    .iter()
                    .find(|a| a.has_api_token && a.lifecycle_status == "active" && a.enabled)
                    .or_else(|| {
                        accounts
                            .iter()
                            .find(|a| a.has_api_token && a.lifecycle_status == "active")
                    })
                    .or_else(|| {
                        accounts
                            .iter()
                            .find(|a| a.has_api_token && a.lifecycle_status != "closed")
                    })
                    .ok_or_else(|| {
                        CoreError::validation(
                            "请先填写 API Token 或先配置一个含 API Token 的 DO 账号",
                        )
                    })?;
                let tok = repo.do_account_token(&picked.id, &self.sealing)?;
                let sealed_snapshot = repo.do_account_sealed_token(&picked.id)?;
                (
                    settings,
                    tok,
                    picked.proxy_id.clone(),
                    sealed_snapshot.map(|s| (picked.id.clone(), s)),
                )
            }
        };

        let catalog = self
            .with_do_client_with_credentials(
                &settings,
                token,
                proxy_id.as_deref(),
                api_base_override,
                |client| async move { client.fetch_catalog().await },
            )
            .await?;

        if let Some((aid, expected_sealed)) = persist_target {
            let saved = self.lock_repo()?.do_account_save_catalog_if_token_matches(
                &aid,
                &expected_sealed,
                &catalog,
            )?;
            if saved {
                self.emit_do_pool_changed();
            }
        }
        Ok(catalog)
    }

    pub async fn do_snapshot_delete(&self, input: DoSnapshotDeleteInput) -> Result<(), CoreError> {
        self.ensure_not_draining()?;
        if self.do_pool.is_account_busy(&input.account_id) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "该 DO 账号有云端任务正在执行，请稍后再删除快照",
                true,
            ));
        }
        let (settings, acc) = {
            let repo = self.lock_repo()?;
            (
                repo.do_pool_settings()?,
                repo.do_account_raw(&input.account_id)?,
            )
        };
        let sid = input.snapshot_id.clone();
        self.with_do_client_for_account(&settings, &acc, None, move |client| async move {
            client.delete_snapshot(&sid).await
        })
        .await?;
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
        is_write: bool,
        scope_account_ids: Option<HashSet<String>>,
        resource_id: Option<String>,
        work: F,
    ) -> Result<OperationDto, CoreError>
    where
        F: FnOnce(Arc<KeeperCore>, Arc<DoLogCollector>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Option<String>, CoreError>> + Send + 'static,
    {
        self.spawn_do_operation_with_meta(
            action,
            is_write,
            scope_account_ids,
            resource_id,
            None,
            work,
        )
    }

    fn spawn_do_operation_with_meta<F, Fut>(
        self: &Arc<Self>,
        action: &'static str,
        is_write: bool,
        scope_account_ids: Option<HashSet<String>>,
        resource_id: Option<String>,
        scheduled_meta: Option<ScheduledDownMeta>,
        work: F,
    ) -> Result<OperationDto, CoreError>
    where
        F: FnOnce(Arc<KeeperCore>, Arc<DoLogCollector>, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Option<String>, CoreError>> + Send + 'static,
    {
        self.ensure_not_draining()?;
        let cancel = self.shutdown_cancel.child_token();
        let lease_key = format!("lease_{}", Uuid::new_v4().simple());
        // [B05] 入队前原子占位，彻底消除并发互斥竞态窗口
        self.do_pool.try_reserve(
            lease_key.clone(),
            action,
            is_write,
            scope_account_ids,
            cancel.clone(),
        )?;
        let lease_key_for_bind = lease_key.clone();
        let lease_key_for_bg = lease_key.clone();
        let lease = ActiveLease {
            core: Arc::clone(self),
            lease_key,
        };
        let core = Arc::clone(self);
        let cancel_bg = cancel.clone();
        let is_scheduled = scheduled_meta.is_some();
        let scheduled_label = scheduled_meta.as_ref().map(|m| m.trigger_label.clone());
        let (ready_tx, ready_rx) = if is_scheduled {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let dto = self.operations().try_spawn_tracked(
            &format!("do-pool-{action}"),
            OperationDeclareOptions {
                resource_id,
                blocks_update: true,
                effective_source: if is_scheduled {
                    Some("scheduled".into())
                } else {
                    None
                },
                ..Default::default()
            },
            move |op| async move {
                let _lease = lease;
                if let Some(rx) = ready_rx {
                    let _ = rx.await;
                }
                let run_id = op.id().to_string();
                core.do_pool.bind_run_id(&lease_key_for_bg, run_id.clone());
                if let Ok(repo) = core.lock_repo() {
                    let _ = repo.do_pool_run_start(&run_id, action);
                }
                core.emit_do_pool_changed();

                let mut secrets = Vec::new();
                if let Ok(repo) = core.lock_repo() {
                    if let Ok(accs) = repo.do_accounts_raw() {
                        for a in accs {
                            if let Ok(tok) = repo.do_account_token(&a.id, &core.sealing) {
                                secrets.push(tok);
                            }
                        }
                    }
                    if let Ok(presets) = repo.do_pool_presets() {
                        for p in presets {
                            if let Ok(resolved) = repo.do_pool_resolve_preset(&p.id, &core.sealing)
                            {
                                secrets.push(resolved.secrets.private_key);
                                secrets.push(resolved.secrets.hy2_pass);
                                secrets.push(resolved.secrets.key_b64);
                                secrets.push(resolved.secrets.cert_b64);
                                secrets.push(resolved.secrets.uuid);
                            }
                        }
                    }
                }
                let logger = Arc::new(DoLogCollector::new(
                    Arc::clone(&core),
                    run_id.clone(),
                    op,
                    secrets,
                ));
                if let Some(ref label) = scheduled_label {
                    logger.log(
                        &format!("⏰ 定时一键全删停费已自动触发（{label}）"),
                        "info",
                    );
                }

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
                    if is_scheduled {
                        let _ = repo.do_pool_update_auto_down_run_result(
                            &run_id,
                            status,
                            summary.as_deref().or(err_msg.as_deref()),
                        );
                    }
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
        )?;
        self.do_pool
            .bind_run_id(&lease_key_for_bind, dto.id.clone());
        if let Some(meta) = scheduled_meta {
            if let Ok(repo) = self.lock_repo() {
                let _ = repo.do_pool_record_auto_down_trigger(
                    &meta.trigger_kind,
                    &meta.trigger_label,
                    "running",
                    Some("已触发定时一键全删停费，正在执行并将在完成后复核归零"),
                    Some(&dto.id),
                    meta.clear_countdown_target.as_deref(),
                );
            }
            if let Some(tx) = ready_tx {
                let _ = tx.send(());
            }
            self.emit_do_pool_changed();
        }
        Ok(dto)
    }

    pub fn do_pool_start_sync(
        self: &Arc<Self>,
        input: DoPoolSyncInput,
    ) -> Result<OperationDto, CoreError> {
        let scope = account_scope_from_ids(&input.account_ids);
        self.spawn_do_operation(
            "sync",
            false,
            scope,
            None,
            move |core, logger, cancel| async move {
                core.execute_do_sync(input, &logger, &cancel, None).await
            },
        )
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
            &format!(
                "开始并发同步 {} 个 DO 账号（标签：{active_tag}）...",
                targets.len()
            ),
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
                    return (
                        acc,
                        Err(CoreError::new(codes::CANCELLED, "任务已取消", false)),
                    );
                }
                let res = self
                    .with_do_client_for_account(
                        &settings,
                        &acc,
                        api_base.as_deref(),
                        |client| async move {
                            let (info, balance, snaps, pool_ds, tmp_ds, catalog) = tokio::join!(
                                client.get_account(),
                                client.get_balance_optional(),
                                client.list_snapshots(),
                                client.list_droplets_by_tag(&active_tag),
                                client.list_droplets_by_tag(TEMP_MOTHER_TAG),
                                client.fetch_catalog_optional(),
                            );
                            Ok((info?, balance, snaps?, pool_ds?, tmp_ds?, catalog))
                        },
                    )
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
                Ok((info, balance, snaps, pool_ds, tmp_ds, catalog)) => {
                    ok_count += 1;
                    total_droplets += pool_ds.len();
                    total_snaps += snaps.len();
                    if let Ok(repo) = self.lock_repo() {
                        let _ = repo.do_account_save_sync(
                            &acc.id,
                            &info,
                            balance.as_ref(),
                            catalog.as_ref(),
                            &snaps,
                            &pool_ds,
                            &tmp_ds,
                        );
                    }
                    let catalog_note = catalog
                        .as_ref()
                        .filter(|c| !c.regions.is_empty())
                        .map(|c| {
                            let avail = c
                                .regions
                                .iter()
                                .filter(|r| r.available && !r.sizes.is_empty())
                                .count();
                            format!(" | 可用区 {avail}")
                        })
                        .unwrap_or_default();
                    let extra = if tmp_ds.is_empty() {
                        String::new()
                    } else {
                        format!("，⚠ 残留临时母机 {} 台", tmp_ds.len())
                    };
                    let status_note = match info.status.as_deref() {
                        Some(st) if st != "active" => {
                            let msg = info
                                .status_message
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            match msg {
                                Some(m) => format!(" | DO 状态 {st}（{m}）"),
                                None => format!(" | DO 状态 {st}"),
                            }
                        }
                        _ => String::new(),
                    };
                    let log_level = if status_note.is_empty() {
                        "info"
                    } else {
                        "warn"
                    };
                    logger.log(
                        &format!(
                            "✓ [{}] 上限 {} | 快照 {} | 实例 {}{}{}{}",
                            acc.name,
                            info.droplet_limit
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "?".into()),
                            snaps.len(),
                            pool_ds.len(),
                            catalog_note,
                            extra,
                            status_note,
                        ),
                        log_level,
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
                    logger.log(
                        &format!("✗ [{}] 同步失败：{}", acc.name, e.message),
                        "error",
                    );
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

    fn validate_region_override_opt(raw: Option<&str>, label: &str) -> Result<(), CoreError> {
        if let Some(custom_region) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            if custom_region.len() > 32
                || !custom_region
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(CoreError::validation(format!(
                    "{label}格式无效，请使用类似 sgp1 / fra1 / blr1 的区域代码"
                )));
            }
        }
        Ok(())
    }

    pub fn do_pool_start_build_snapshots(
        self: &Arc<Self>,
        input: DoPoolBuildSnapshotsInput,
    ) -> Result<OperationDto, CoreError> {
        Self::validate_region_override_opt(input.region_override.as_deref(), "覆盖构建区域")?;
        let scope = account_scope_from_ids(&input.account_ids);
        self.spawn_do_operation(
            "build-snapshots",
            true,
            scope,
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
        Self::validate_region_override_opt(input.region_override.as_deref(), "覆盖构建区域")?;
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
            droplet_id: i64,
            region: String,
            powered_off: bool,
            action_id: Option<i64>,
            done: bool,
            ok: bool,
            mother_deleted: bool,
        }

        let mut jobs: Vec<BuildJob> = Vec::new();
        let mut skipped_existing = 0usize;
        let mut create_failed = 0usize;

        for acc in targets {
            if cancel.is_cancelled() {
                if !jobs.is_empty() {
                    let ids: Vec<String> = jobs
                        .iter()
                        .map(|j| format!("{}:{}", j.acc.name, j.droplet_id))
                        .collect();
                    logger.log(
                        &format!(
                            "⚠ 任务取消，已创建的临时母机仍在云端计费，请稍后清理：{}",
                            ids.join(", ")
                        ),
                        "warn",
                    );
                }
                return Err(CoreError::new(codes::CANCELLED, "任务已取消", false));
            }
            let region = input
                .region_override
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase)
                .or_else(|| {
                    let r = acc.region.trim();
                    if r.is_empty() {
                        None
                    } else {
                        Some(r.to_ascii_lowercase())
                    }
                })
                .unwrap_or_else(|| "sgp1".into());

            let m_name = format!(
                "vpn-mother-tmp-{}-{}",
                sanitize_droplet_slug(&acc.name),
                format_hms_tag()
            );
            let size = if acc.size.trim().is_empty() {
                settings.default_size.clone()
            } else {
                acc.size.clone()
            };
            let cached_snaps = self
                .lock_repo()
                .ok()
                .and_then(|r| {
                    r.do_snapshots_all(Some(&resolved_preset.preset.key_fingerprint))
                        .ok()
                })
                .unwrap_or_default();

            let acc_id_for_check = acc.id.clone();
            let region_for_check = region.clone();
            let base_img_c = base_img.clone();
            let user_data_c = user_data.clone();
            let force = input.force;

            enum PrepOutcome {
                Skipped(String, String),
                Created(DoApiDroplet),
            }

            let prep = self
                .with_do_client_for_account(
                    &settings,
                    &acc,
                    api_base_override,
                    move |client| async move {
                        if !force {
                            if let Ok(snaps) = client.list_snapshots().await {
                                let usable = snaps.iter().find(|s| {
                                    s.regions.iter().any(|r| r == &region_for_check)
                                        && !cached_snaps.iter().any(|x| {
                                            x.account_id == acc_id_for_check
                                                && x.snapshot_id == s.id
                                                && !x.matches_active_preset
                                        })
                                });
                                if let Some(existing) = usable {
                                    return Ok(PrepOutcome::Skipped(
                                        existing.name.clone(),
                                        existing.id.clone(),
                                    ));
                                }
                            }
                        }
                        let created = client
                            .create_droplets(
                                &[m_name],
                                &region_for_check,
                                &size,
                                &base_img_c,
                                &[TEMP_MOTHER_TAG.into()],
                                Some(&user_data_c),
                            )
                            .await?;
                        let d = created
                            .into_iter()
                            .next()
                            .ok_or_else(|| CoreError::internal("创建临时母机未返回实例 ID"))?;
                        Ok(PrepOutcome::Created(d))
                    },
                )
                .await;

            match prep {
                Ok(PrepOutcome::Skipped(sname, sid)) => {
                    skipped_existing += 1;
                    logger.log(
                        &format!(
                            "  -> [{}] 在 [{region}] 已有可用快照 [{sname}] (ID: {sid})，跳过（强制重做请勾选覆盖）",
                            acc.name
                        ),
                        "info",
                    );
                }
                Ok(PrepOutcome::Created(d)) => {
                    if let Ok(repo) = self.lock_repo() {
                        let _ = repo.do_upsert_droplet(
                            &acc.id,
                            &d,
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
                        droplet_id: d.id,
                        region,
                        powered_off: false,
                        action_id: None,
                        done: false,
                        ok: false,
                        mother_deleted: false,
                    });
                }
                Err(e) => {
                    create_failed += 1;
                    logger.log(
                        &format!("✗ [{}] 创建临时母机失败：{}", acc.name, e.message),
                        "error",
                    );
                }
            }
        }

        // [B07] 区分「全部已有快照跳过」与「全部创建失败」，绝不把全失败报告为成功
        if jobs.is_empty() {
            if create_failed > 0 {
                let msg = format!(
                    "母机快照构建失败：{create_failed} 个账号创建临时母机失败（跳过 {skipped_existing} 个）"
                );
                logger.log(&msg, "error");
                return Err(CoreError::validation(msg));
            }
            let msg = format!("所选 {skipped_existing} 个账号均已有可用快照，无需新建");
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
            if let Err(e) = sleep_or_cancel(poll_interval, cancel).await {
                let live: Vec<String> = jobs
                    .iter()
                    .filter(|j| !j.mother_deleted)
                    .map(|j| format!("{}:{}", j.acc.name, j.droplet_id))
                    .collect();
                logger.log(
                    &format!(
                        "⚠ 构建快照已取消，以下临时母机仍在云端计费，请稍后清理：{}",
                        live.join(", ")
                    ),
                    "warn",
                );
                return Err(e);
            }
            let mut off_count = 0usize;
            for j in &mut jobs {
                if j.powered_off {
                    off_count += 1;
                    continue;
                }
                let did = j.droplet_id;
                let sname = snap_name.clone();
                let res = self
                    .with_do_client_for_account(
                        &settings,
                        &j.acc,
                        api_base_override,
                        move |client| async move {
                            let d = client.get_droplet(did).await?;
                            if d.status == "off" {
                                let act = client.trigger_snapshot(did, &sname).await?;
                                Ok(Some(act.id))
                            } else {
                                Ok(None)
                            }
                        },
                    )
                    .await;
                match res {
                    Ok(Some(act_id)) => {
                        j.powered_off = true;
                        j.action_id = Some(act_id);
                        off_count += 1;
                        logger.log(
                            &format!(
                                "  -> [{}] 母机安装完成并安全关机，已触发打快照 [{snap_name}]...",
                                j.acc.name
                            ),
                            "info",
                        );
                    }
                    Ok(None) => {}
                    Err(e) => {
                        logger.log(
                            &format!("⚠ [{}] 查询或触发快照失败：{}", j.acc.name, e.message),
                            "warn",
                        );
                    }
                }
            }
            logger.progress(
                "等待关机打快照",
                &format!(
                    "已关机打快照 {off_count}/{}（第 {attempt} 次轮询）",
                    jobs.len()
                ),
                0.2 + 0.35 * (off_count as f64 / jobs.len() as f64),
            );
            if off_count >= jobs.len() {
                break;
            }
        }

        logger.log("[3/3] 等待快照完成并自动销毁临时母机...", "info");
        let mut mother_cleanup_failed = 0usize;
        for attempt in 1..=60 {
            if let Err(e) = sleep_or_cancel(poll_interval, cancel).await {
                let live: Vec<String> = jobs
                    .iter()
                    .filter(|j| !j.mother_deleted)
                    .map(|j| format!("{}:{}", j.acc.name, j.droplet_id))
                    .collect();
                if !live.is_empty() {
                    logger.log(
                        &format!(
                            "⚠ 构建快照已取消，以下临时母机可能仍在云端计费，请稍后清理：{}",
                            live.join(", ")
                        ),
                        "warn",
                    );
                }
                return Err(e);
            }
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
                let did = j.droplet_id;
                let check = self
                    .with_do_client_for_account(
                        &settings,
                        &j.acc,
                        api_base_override,
                        move |client| async move {
                            let act = client.get_droplet_action(did, act_id).await?;
                            if act.status == "completed" {
                                let del_res = client.delete_droplet(did).await;
                                let snaps_res = client.list_snapshots().await;
                                Ok((act.status, Some(del_res), Some(snaps_res)))
                            } else {
                                Ok((act.status, None, None))
                            }
                        },
                    )
                    .await;

                if let Ok((st, del_opt, snaps_opt)) = check {
                    if st == "completed" {
                        // [B07] 严格校验临时母机删除结果与快照指纹写入结果，不再伪报已销毁
                        let del_ok = match del_opt {
                            Some(Ok(())) => {
                                j.mother_deleted = true;
                                if let Ok(repo) = self.lock_repo() {
                                    let _ = repo.do_remove_droplets_cache(&[(
                                        j.acc.id.clone(),
                                        j.droplet_id,
                                    )]);
                                }
                                true
                            }
                            Some(Err(e)) => {
                                mother_cleanup_failed += 1;
                                logger.log(
                                    &format!(
                                        "⚠ [{}] 快照完成但销毁临时母机失败 (ID: {}，仍计费，请手动清理)：{}",
                                        j.acc.name, j.droplet_id, e.message
                                    ),
                                    "warn",
                                );
                                false
                            }
                            None => false,
                        };

                        // [B03] 仅刷新该账号快照缓存，绝不触碰运行中实例表
                        let mut fp_tagged = false;
                        match snaps_opt {
                            Some(Ok(snaps)) => {
                                if let Ok(repo) = self.lock_repo() {
                                    if repo.do_account_replace_snapshots(&j.acc.id, &snaps).is_ok()
                                    {
                                        fp_tagged = repo
                                            .do_tag_snapshot_preset(
                                                &j.acc.id,
                                                &snap_name,
                                                &resolved_preset.preset.id,
                                                &resolved_preset.preset.key_fingerprint,
                                            )
                                            .is_ok_and(|n| n > 0);
                                    }
                                }
                            }
                            Some(Err(e)) => {
                                logger.log(
                                    &format!(
                                        "⚠ [{}] 快照已完成但刷新快照列表失败（请稍后点击同步）：{}",
                                        j.acc.name, e.message
                                    ),
                                    "warn",
                                );
                            }
                            None => {}
                        }
                        if !fp_tagged {
                            logger.log(
                                &format!(
                                    "⚠ [{}] 快照 [{snap_name}] 未能写入预设指纹标记，请稍后手动同步确认",
                                    j.acc.name
                                ),
                                "warn",
                            );
                        }

                        j.done = true;
                        j.ok = true;
                        done_count += 1;
                        if del_ok {
                            logger.log(
                                &format!(
                                    "✓ [{}] 快照 [{snap_name}]（{}）构建完成并已销毁临时母机",
                                    j.acc.name, j.region
                                ),
                                "info",
                            );
                        } else {
                            logger.log(
                                &format!(
                                    "⚠ [{}] 快照 [{snap_name}]（{}）已生成，但临时母机未销毁，请立即清理",
                                    j.acc.name, j.region
                                ),
                                "warn",
                            );
                        }
                    } else if st == "errored" {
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
                &format!(
                    "快照完成进度 {done_count}/{}（第 {attempt} 次轮询）",
                    jobs.len()
                ),
                0.55 + 0.4 * (done_count as f64 / jobs.len() as f64),
            );
            if done_count >= jobs.len() {
                break;
            }
        }

        let succeeded = jobs.iter().filter(|j| j.ok).count();
        let summary = format!(
            "母机快照构建结束：成功 {succeeded}/{}，跳过 {skipped_existing}，创建失败 {create_failed}{}",
            jobs.len(),
            if mother_cleanup_failed > 0 {
                format!("，⚠ {mother_cleanup_failed} 台临时母机销毁失败需手动清理")
            } else {
                String::new()
            }
        );
        logger.log(
            &summary,
            if mother_cleanup_failed > 0 {
                "warn"
            } else {
                "info"
            },
        );
        if succeeded == 0 {
            return Err(CoreError::validation(summary));
        }
        Ok(Some(summary))
    }

    async fn resolve_account_image_and_region(
        &self,
        acc: &RawDoAccountRow,
        client: &DoApiClient,
        target_preset: Option<&DoPresetResolved>,
        force_cloud_init: Option<bool>,
        region_force: Option<&str>,
    ) -> Result<ResolvedImage, CoreError> {
        let region_pref = region_force
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| acc.region.trim().to_string());
        let use_ci = match force_cloud_init {
            Some(true) => true,
            Some(false) => false,
            None => acc.snapshot_mode == "cloud_init",
        };
        if use_ci {
            let Some(p) = target_preset else {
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
                preset_id: Some(p.preset.id.clone()),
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

        let active_fp = target_preset.map(|p| p.preset.key_fingerprint.as_str());
        let cached_snaps = self
            .lock_repo()
            .ok()
            .and_then(|r| r.do_snapshots_all(active_fp).ok())
            .unwrap_or_default();
        let find_cached = |sid: &str| {
            cached_snaps
                .iter()
                .find(|s| s.account_id == acc.id && s.snapshot_id == sid)
        };

        // [B10] 选快照时优先选择与目标预设匹配的快照，并拒绝明确标记过期的快照
        let picked = if !pinned.is_empty() {
            let s = snaps
                .iter()
                .find(|s| s.id == pinned)
                .ok_or_else(|| CoreError::validation(format!("未找到指定快照 ID：{pinned}")))?;
            if !region_pref.is_empty() && !s.regions.iter().any(|r| r == &region_pref) {
                return Err(CoreError::validation(format!(
                    "指定快照 [{}] 不支持目标区域 [{region_pref}]（可用区：{}）",
                    s.name,
                    s.regions.join(",")
                )));
            }
            if let Some(c) = find_cached(&s.id) {
                if !c.matches_active_preset {
                    return Err(CoreError::validation(format!(
                        "账号 [{}] 指定快照 [{}] 的密钥指纹与目标预设不一致，请先重跑「构建母机快照」或切回原预设",
                        acc.name, s.name
                    )));
                }
            }
            s
        } else {
            let candidates: Vec<&super::api::DoApiSnapshot> = if !region_pref.is_empty() {
                snaps
                    .iter()
                    .filter(|s| s.regions.iter().any(|r| r == &region_pref))
                    .collect()
            } else {
                snaps.iter().collect()
            };
            if candidates.is_empty() {
                let avail = snaps[0].regions.join(",");
                return Err(CoreError::validation(format!(
                    "该账号下没有支持区域 [{region_pref}] 的快照（首个快照 [{}] 可用区：{avail}）",
                    snaps[0].name
                )));
            }
            // 优先级：1. 明确匹配当前预设指纹 -> 2. 未记录指纹的外部快照 -> 全部过期则拒绝
            if let Some(exact) = candidates.iter().copied().find(|s| {
                find_cached(&s.id)
                    .is_some_and(|c| c.preset_key_fingerprint.is_some() && c.matches_active_preset)
            }) {
                exact
            } else if let Some(untagged) = candidates
                .iter()
                .copied()
                .find(|s| find_cached(&s.id).is_none_or(|c| c.preset_key_fingerprint.is_none()))
            {
                untagged
            } else {
                return Err(CoreError::validation(format!(
                    "账号 [{}] 目标区域快照的密钥指纹均与当前预设不一致，请先重跑「构建母机快照」或切回原预设",
                    acc.name
                )));
            }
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
        let resolved_preset_id = find_cached(&picked.id)
            .and_then(|c| c.preset_id.clone())
            .or_else(|| target_preset.map(|p| p.preset.id.clone()));

        Ok(ResolvedImage {
            image: picked.id.clone(),
            region,
            desc: picked.name.clone(),
            use_cloud_init: false,
            preset_id: resolved_preset_id,
        })
    }

    pub fn do_pool_start_up(
        self: &Arc<Self>,
        input: DoPoolUpInput,
    ) -> Result<OperationDto, CoreError> {
        // 入口快速校验 [B08] / [B03]
        self.validate_do_up_input(&input)?;
        let scope = account_scope_from_ids(&input.account_ids);
        self.spawn_do_operation(
            "up",
            true,
            scope,
            None,
            move |core, logger, cancel| async move {
                core.execute_do_up(input, &logger, &cancel, None).await
            },
        )
    }

    fn validate_do_up_input(&self, input: &DoPoolUpInput) -> Result<(), CoreError> {
        let mode = if input.count_mode.trim().is_empty() {
            if input.total_count > 0 {
                "total"
            } else if input.count_per_account > 0 {
                "uniform"
            } else {
                "per_account"
            }
        } else {
            input.count_mode.trim()
        };
        match mode {
            "per_account" => {}
            "total" => {
                if !(1..=2000).contains(&input.total_count) {
                    return Err(CoreError::validation(
                        "总台数模式下计划总台数需为 1–2000 的正整数",
                    ));
                }
            }
            "uniform" => {
                if !(1..=500).contains(&input.count_per_account) {
                    return Err(CoreError::validation("统一每号台数需为 1–500 的正整数"));
                }
            }
            _ => return Err(CoreError::validation("不支持的拉起数量模式")),
        }
        let settings = self.lock_repo()?.do_pool_settings()?;
        if let Some(custom_tag) = input
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if custom_tag != settings.default_tag {
                return Err(CoreError::validation(format!(
                    "批量拉起统一使用全局默认池标签「{}」，避免自定义标签实例在同步和停费时失联",
                    settings.default_tag
                )));
            }
        }
        Self::validate_region_override_opt(input.region_override.as_deref(), "临时统一区域")?;
        if let Some(custom_size) = input
            .size_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if custom_size.len() > 64
                || !custom_size
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(CoreError::validation(
                    "临时统一机型格式无效，请使用类似 s-1vcpu-1gb 的规格代码",
                ));
            }
        }
        Ok(())
    }

    pub(crate) async fn execute_do_up(
        &self,
        input: DoPoolUpInput,
        logger: &DoLogCollector,
        cancel: &CancellationToken,
        api_base_override: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        self.validate_do_up_input(&input)?;
        let (settings, accounts, resolved_preset) = {
            let repo = self.lock_repo()?;
            (
                repo.do_pool_settings()?,
                repo.do_accounts_raw()?,
                repo.do_pool_active_preset_resolved(&self.sealing).ok(),
            )
        };
        let active_tag = settings.default_tag.clone();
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

        let count_mode = if input.count_mode.trim().is_empty() {
            if input.total_count > 0 {
                "total"
            } else if input.count_per_account > 0 {
                "uniform"
            } else {
                "per_account"
            }
        } else {
            input.count_mode.trim()
        };

        let ts = format_timestamp_tag();
        // [B09] 每次拉起使用唯一批次 Tag，杜绝同分钟串批
        let batch_tag = make_unique_batch_tag();
        let region_override: Option<String> = input
            .region_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let size_override: Option<String> = input
            .size_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut remaining_caps: Vec<(RawDoAccountRow, u32)> = targets
            .into_iter()
            .filter_map(|acc| {
                let cap = match count_mode {
                    "uniform" => input.count_per_account,
                    _ => acc.default_count.unwrap_or(settings.default_count),
                };
                if cap > 0 {
                    Some((acc, cap))
                } else {
                    None
                }
            })
            .collect();
        if remaining_caps.is_empty() {
            return Err(CoreError::validation("计划创建台数为 0"));
        }

        let cloud_init_script = resolved_preset
            .as_ref()
            .map(|p| build_preset_user_data(p, false));

        let region_hint = region_override
            .as_deref()
            .map(|r| format!("，临时统一区域：{r}"))
            .unwrap_or_default();
        let size_hint = size_override
            .as_deref()
            .map(|s| format!("，临时统一机型：{s}"))
            .unwrap_or_default();
        logger.log(
            &format!(
                "[1/2] 开始向最多 {} 个候选账号并发批量创建实例（标签：{active_tag}, {batch_tag}{region_hint}{size_hint}）...",
                remaining_caps.len()
            ),
            "info",
        );
        logger.progress("提交创建", "正在并发向各 DO 账号提交创建请求", 0.1);

        struct SubmittedAcc {
            acc: RawDoAccountRow,
            created_ids: HashSet<i64>,
            use_cloud_init: bool,
            preset_id: Option<String>,
        }

        let sem = Arc::new(Semaphore::new(DO_API_CONCURRENCY));
        let chunk_sleep = if api_base_override.is_some() {
            Duration::from_millis(5)
        } else {
            Duration::from_secs(2)
        };

        // [F1] total 模式支持账号失败/配额不足后自动向后续有余量账号动态补位，同时保持单轮多号并发
        let mut submitted: Vec<SubmittedAcc> = Vec::new();
        let mut failed_account_ids: HashSet<String> = HashSet::new();
        let mut round: u32 = 0;

        loop {
            round += 1;
            let round_plan: Vec<(RawDoAccountRow, u32)> = if count_mode == "total" {
                let submitted_so_far: usize = submitted.iter().map(|s| s.created_ids.len()).sum();
                let mut need = (input.total_count as usize).saturating_sub(submitted_so_far) as u32;
                if need == 0 {
                    break;
                }
                let mut next_plan = Vec::new();
                let mut next_caps = Vec::new();
                for (acc, cap) in remaining_caps {
                    if failed_account_ids.contains(&acc.id) || cap == 0 {
                        continue;
                    }
                    if need > 0 {
                        let take = cap.min(need);
                        need -= take;
                        next_plan.push((acc.clone(), take));
                        if cap > take {
                            next_caps.push((acc, cap - take));
                        }
                    } else {
                        next_caps.push((acc, cap));
                    }
                }
                remaining_caps = next_caps;
                next_plan
            } else {
                std::mem::take(&mut remaining_caps)
            };

            if round_plan.is_empty() {
                break;
            }
            if round > 1 {
                let shortfall = (input.total_count as usize)
                    .saturating_sub(submitted.iter().map(|s| s.created_ids.len()).sum::<usize>());
                logger.log(
                    &format!(
                        "⚠ 第 {} 轮后存在缺额 {shortfall} 台，自动向后续 {} 个有余量账号动态补位...",
                        round - 1,
                        round_plan.len()
                    ),
                    "warn",
                );
            }

            let mut futs = FuturesUnordered::new();
            for (acc, cnt) in round_plan {
                let sem = Arc::clone(&sem);
                let settings = settings.clone();
                let active_tag = active_tag.clone();
                let batch_tag = batch_tag.clone();
                let ts = ts.clone();
                let resolved_preset = resolved_preset.clone();
                let cloud_init_script = cloud_init_script.clone();
                let force_ci = input.use_cloud_init_override;
                let region_ov = region_override.clone();
                let size_ov = size_override.clone();
                let cancel = cancel.clone();
                let api_base = api_base_override.map(ToString::to_string);

                futs.push(async move {
                    let _permit = sem.acquire_owned().await.ok();
                    if cancel.is_cancelled() {
                        return (
                            acc.id.clone(),
                            acc.name.clone(),
                            cnt,
                            Err(CoreError::new(codes::CANCELLED, "任务已取消", false)),
                        );
                    }
                    let acc_id = acc.id.clone();
                    let acc_name = acc.name.clone();
                    let acc_inner = acc.clone();
                    let default_size = settings.default_size.clone();
                    let res: Result<(SubmittedAcc, Option<String>, String), CoreError> = self
                        .with_do_client_for_account(
                            &settings,
                            &acc,
                            api_base.as_deref(),
                            |client| async move {
                                let resolved = self
                                    .resolve_account_image_and_region(
                                        &acc_inner,
                                        &client,
                                        resolved_preset.as_ref(),
                                        force_ci,
                                        region_ov.as_deref(),
                                    )
                                    .await?;
                                let size = size_ov.unwrap_or_else(|| {
                                    if acc_inner.size.trim().is_empty() {
                                        default_size
                                    } else {
                                        acc_inner.size.clone()
                                    }
                                });
                                let safe_acc = sanitize_droplet_slug(&acc_inner.name);
                                let names: Vec<String> = (1..=cnt)
                                    .map(|i| {
                                        if round == 1 {
                                            format!("vpn-{safe_acc}-{ts}-{i:03}")
                                        } else {
                                            format!("vpn-{safe_acc}-{ts}-r{round}-{i:03}")
                                        }
                                    })
                                    .collect();
                                let ud = if resolved.use_cloud_init {
                                    cloud_init_script.as_deref()
                                } else {
                                    None
                                };
                                let tags = vec![active_tag.clone(), batch_tag.clone()];
                                let mut created_ids: HashSet<i64> = HashSet::new();
                                let mut partial_warn: Option<String> = None;
                                for (chunk_idx, chunk) in names.chunks(10).enumerate() {
                                    if cancel.is_cancelled() {
                                        if created_ids.is_empty() {
                                            return Err(CoreError::new(
                                                codes::CANCELLED,
                                                "任务已取消",
                                                false,
                                            ));
                                        }
                                        partial_warn = Some(format!(
                                            "账号 [{}] 已取消后续分批（此前已提交 {} 台将继续追踪）",
                                            acc_inner.name,
                                            created_ids.len()
                                        ));
                                        break;
                                    }
                                    if chunk_idx > 0 {
                                        if let Err(e) = sleep_or_cancel(chunk_sleep, &cancel).await
                                        {
                                            if created_ids.is_empty() {
                                                return Err(e);
                                            }
                                            partial_warn = Some(format!(
                                                "账号 [{}] 已取消后续分批（此前已提交 {} 台将继续追踪）",
                                                acc_inner.name,
                                                created_ids.len()
                                            ));
                                            break;
                                        }
                                    }
                                    match client
                                        .create_droplets(
                                            chunk,
                                            &resolved.region,
                                            &size,
                                            &resolved.image,
                                            &tags,
                                            ud,
                                        )
                                        .await
                                    {
                                        Ok(created) => {
                                            if let Ok(repo) = self.lock_repo() {
                                                for d in &created {
                                                    let _ = repo.do_upsert_droplet(
                                                        &acc_inner.id,
                                                        d,
                                                        false,
                                                        resolved.preset_id.as_deref(),
                                                        resolved.use_cloud_init,
                                                    );
                                                }
                                            }
                                            for d in created {
                                                created_ids.insert(d.id);
                                            }
                                        }
                                        Err(e) if !created_ids.is_empty() => {
                                            partial_warn = Some(format!(
                                                "账号 [{}] 后续分批提交失败（已提交 {}/{cnt} 台，将继续等待已创建实例就绪）：{}",
                                                acc_inner.name,
                                                created_ids.len(),
                                                e.message
                                            ));
                                            break;
                                        }
                                        Err(e) => return Err(e),
                                    }
                                }
                                let created_total = created_ids.len();
                                let info_line = format!(
                                    "  -> [{}] 区域={} | 镜像={} ({}) | 已提交 {created_total} 台",
                                    acc_inner.name, resolved.region, resolved.image, resolved.desc
                                );
                                Ok((
                                    SubmittedAcc {
                                        acc: acc_inner,
                                        created_ids,
                                        use_cloud_init: resolved.use_cloud_init,
                                        preset_id: resolved.preset_id,
                                    },
                                    partial_warn,
                                    info_line,
                                ))
                            },
                        )
                        .await;
                    (acc_id, acc_name, cnt, res)
                });
            }

            while let Some((acc_id, acc_name, planned_cnt, res)) = futs.next().await {
                match res {
                    Ok((sub, warn, line)) => {
                        if let Some(w) = warn {
                            logger.log(&format!("⚠ {w}"), "warn");
                        }
                        logger.log(&line, "info");
                        if sub.created_ids.len() < planned_cnt as usize {
                            failed_account_ids.insert(acc_id.clone());
                        }
                        if let Some(existing) = submitted.iter_mut().find(|s| s.acc.id == acc_id) {
                            existing.created_ids.extend(sub.created_ids);
                        } else {
                            submitted.push(sub);
                        }
                    }
                    Err(e) => {
                        if e.code == codes::CANCELLED && submitted.is_empty() {
                            return Err(e);
                        }
                        failed_account_ids.insert(acc_id);
                        logger.log(
                            &format!(
                                "✗ 账号 [{acc_name}] 创建失败（继续其余账号）：{}",
                                e.message
                            ),
                            "error",
                        );
                    }
                }
            }

            if count_mode != "total" || cancel.is_cancelled() {
                break;
            }
            let total_now: usize = submitted.iter().map(|s| s.created_ids.len()).sum();
            if total_now >= input.total_count as usize {
                break;
            }
            remaining_caps.retain(|(acc, cap)| !failed_account_ids.contains(&acc.id) && *cap > 0);
            if remaining_caps.is_empty() {
                break;
            }
        }

        let total_expected: usize = submitted.iter().map(|s| s.created_ids.len()).sum();
        if total_expected == 0 {
            return Err(CoreError::validation("没有成功提交任何实例创建请求"));
        }
        if count_mode == "total" && total_expected < input.total_count as usize {
            logger.log(
                &format!(
                    "⚠ 已尝试全部可用账号，实际提交 {total_expected}/{} 台（缺额 {} 台）",
                    input.total_count,
                    (input.total_count as usize).saturating_sub(total_expected)
                ),
                "warn",
            );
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
                let acc = item.acc.clone();
                let settings = settings.clone();
                let created_ids = item.created_ids.clone();
                let use_ci = item.use_cloud_init;
                let pid = item.preset_id.clone();
                let api_base = api_base_override.map(ToString::to_string);
                poll_futs.push(async move {
                    let res = self
                        .with_do_client_for_account(
                            &settings,
                            &acc,
                            api_base.as_deref(),
                            |client| async move { client.list_droplets_by_tag(&bt).await },
                        )
                        .await;
                    (acc.id, acc.name, created_ids, use_ci, pid, res)
                });
            }
            while let Some((aid, aname, created_ids, use_ci, pid, res)) = poll_futs.next().await {
                match res {
                    Ok(ds) => {
                        // [B09] 严格只处理本次 POST 创建返回的 Droplet ID，杜绝旧实例串批
                        let matched: Vec<DoApiDroplet> = ds
                            .into_iter()
                            .filter(|d| created_ids.contains(&d.id))
                            .collect();
                        if let Ok(repo) = self.lock_repo() {
                            for d in &matched {
                                let _ =
                                    repo.do_upsert_droplet(&aid, d, false, pid.as_deref(), use_ci);
                            }
                        }
                        for d in matched {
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
                &format!(
                    "全局就绪进度 {}/{total_expected}（第 {attempt} 次）",
                    ready_refs.len()
                ),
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
            logger.progress("导入代理", "正在将就绪实例导入本程序「代理节点」", 0.9);
            match self
                .execute_do_import_proxies(
                    DoPoolImportProxiesInput {
                        droplets: ready_refs.clone(),
                        vless: true,
                        hy2: input.import_hy2,
                    },
                    None,
                    cancel,
                )
                .await
            {
                Ok(r) => logger.log(
                    &format!(
                        "✓ 已导入本程序「代理节点」：新增 {}，更新 {}，跳过 {}",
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
                    &format!(
                        "✓ 已自动同步 {} 个 IP 到 Clash Script.js ({})",
                        p.ip_count, p.path
                    ),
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
        self.do_pool_start_down_inner(input, None, None)
    }

    pub(crate) fn do_pool_start_down_scheduled(
        self: &Arc<Self>,
        input: DoPoolDownInput,
        meta: ScheduledDownMeta,
        api_base_override: Option<String>,
    ) -> Result<OperationDto, CoreError> {
        self.do_pool_start_down_inner(input, api_base_override, Some(meta))
    }

    #[cfg(test)]
    pub(crate) fn do_pool_start_down_with_base(
        self: &Arc<Self>,
        input: DoPoolDownInput,
        api_base: String,
    ) -> Result<OperationDto, CoreError> {
        self.do_pool_start_down_inner(input, Some(api_base), None)
    }

    fn do_pool_start_down_inner(
        self: &Arc<Self>,
        input: DoPoolDownInput,
        api_base_override: Option<String>,
        scheduled_meta: Option<ScheduledDownMeta>,
    ) -> Result<OperationDto, CoreError> {
        // [B01] 入口严格校验 mode 与目标，绝不允许空目标退化为整池销毁
        self.validate_do_down_input(&input)?;
        // [B05] 构建母机快照期间拒绝同时清理临时母机
        let touches_temp_mother = input.include_temp_mothers
            || input.tag.as_deref().map(str::trim) == Some(TEMP_MOTHER_TAG);
        if touches_temp_mother && self.do_pool.is_action_active("build-snapshots") {
            return Err(CoreError::conflict(
                "当前正在构建母机快照，禁止同时清理临时母机，请等待构建完成或先取消构建",
            ));
        }
        let scope = if input.mode.trim() == "by_droplets" {
            let ids: Vec<String> = input
                .droplets
                .iter()
                .map(|r| r.account_id.clone())
                .collect();
            account_scope_from_ids(&ids)
        } else {
            account_scope_from_ids(&input.account_ids)
        };
        self.spawn_do_operation_with_meta(
            "down",
            true,
            scope,
            None,
            scheduled_meta,
            move |core, logger, cancel| async move {
                core.execute_do_down(input, &logger, &cancel, api_base_override.as_deref())
                    .await
            },
        )
    }

    fn validate_do_down_input(&self, input: &DoPoolDownInput) -> Result<(), CoreError> {
        match input.mode.trim() {
            "by_droplets" => {
                if input.droplets.is_empty() {
                    return Err(CoreError::validation(
                        "精准销毁模式未指定任何实例，已拒绝退化为全量销毁",
                    ));
                }
                Ok(())
            }
            "by_tag" => Ok(()),
            _ => Err(CoreError::validation(
                "必须显式指定销毁模式（by_tag 或 by_droplets）",
            )),
        }
    }

    pub(crate) async fn execute_do_down(
        &self,
        input: DoPoolDownInput,
        logger: &DoLogCollector,
        cancel: &CancellationToken,
        api_base_override: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        self.validate_do_down_input(&input)?;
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

        let verify_wait = if api_base_override.is_some() {
            Duration::from_millis(20)
        } else {
            Duration::from_secs(5)
        };

        let mut confirmed_cached: Vec<DoDropletView> = Vec::new();
        let mut confirmed_keys: Vec<(String, i64)> = Vec::new();
        let mut total_delete_sent = 0usize;
        let mut failed_accounts = 0usize;
        let mut still_present = 0usize;
        let mut verify_failed = 0usize;
        let mut was_cancelled = false;

        if input.mode.trim() == "by_droplets" {
            logger.log(
                &format!("开始销毁指定的 {} 台实例...", input.droplets.len()),
                "info",
            );
            let mut by_acc: HashMap<String, Vec<i64>> = HashMap::new();
            for r in &input.droplets {
                match r.droplet_id.trim().parse::<i64>() {
                    Ok(did) => {
                        by_acc.entry(r.account_id.clone()).or_default().push(did);
                    }
                    Err(_) => {
                        failed_accounts += 1;
                        logger.log(
                            &format!("✗ 无效的 Droplet ID：{}（已跳过）", r.droplet_id),
                            "error",
                        );
                    }
                }
            }
            let mut sent_targets: Vec<(RawDoAccountRow, i64)> = Vec::new();
            'outer: for (aid, dids) in by_acc {
                let Some(acc) = acc_map.get(&aid) else {
                    failed_accounts += 1;
                    logger.log(
                        &format!("✗ 未找到 DO 账号 {aid}（对应 {} 台实例未销毁）", dids.len()),
                        "error",
                    );
                    continue;
                };
                for did in dids {
                    if cancel.is_cancelled() {
                        was_cancelled = true;
                        break 'outer;
                    }
                    let res = self
                        .with_do_client_for_account(
                            &settings,
                            acc,
                            api_base_override,
                            move |client| async move { client.delete_droplet(did).await },
                        )
                        .await;
                    match res {
                        Ok(()) => {
                            total_delete_sent += 1;
                            sent_targets.push((acc.clone(), did));
                            logger.log(&format!("✓ [{}] 已下发销毁实例 {did}", acc.name), "info");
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

            // [B04] + [B06] 即使中途取消，仍对已下发销毁的实例执行 5 秒复核并清理已确认消失的缓存与代理
            if !sent_targets.is_empty() {
                logger.progress("复核确认", "等待 5 秒后逐台复核已删除实例状态", 0.75);
                tokio::time::sleep(verify_wait).await;
                for (acc, did) in sent_targets {
                    let check = self
                        .with_do_client_for_account(
                            &settings,
                            &acc,
                            api_base_override,
                            move |client| async move { client.get_droplet_optional(did).await },
                        )
                        .await;
                    match check {
                        Ok(None) => {
                            confirmed_keys.push((acc.id.clone(), did));
                            if let Some(cached) = cached_droplets
                                .iter()
                                .find(|x| x.account_id == acc.id && x.droplet_id == did.to_string())
                            {
                                confirmed_cached.push(cached.clone());
                            }
                        }
                        Ok(Some(_)) => {
                            still_present += 1;
                            logger.log(
                                &format!(
                                    "⚠ [{}] 复核实例 {did} 仍存在，已保留本地追踪记录",
                                    acc.name
                                ),
                                "warn",
                            );
                        }
                        Err(e) => {
                            verify_failed += 1;
                            logger.log(
                                &format!(
                                    "⚠ [{}] 复核实例 {did} 失败（已保留本地记录待同步确认）：{}",
                                    acc.name, e.message
                                ),
                                "warn",
                            );
                        }
                    }
                }
            }
        } else {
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
            // [F11] 无已配置 Token 的目标账号时明确报错，不伪报“费用 $0/小时”
            if targets.is_empty() {
                return Err(CoreError::validation(
                    "没有已配置 API Token 的目标 DO 账号可执行销毁",
                ));
            }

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
                let cancel = cancel.clone();
                let api_base = api_base_override.map(ToString::to_string);
                futs.push(async move {
                    let _permit = sem.acquire_owned().await.ok();
                    // [B06] 获锁后与每次 DELETE 前检查取消信号
                    if cancel.is_cancelled() {
                        return (
                            acc,
                            Err(CoreError::new(codes::CANCELLED, "任务已取消", false)),
                        );
                    }
                    let res: Result<DropletDeletionResult, CoreError> = self
                        .with_do_client_for_account(
                            &settings,
                            &acc,
                            api_base.as_deref(),
                            |client| async move {
                                let ds = client.list_droplets_by_tag(&target_tag).await?;
                                if !ds.is_empty() {
                                    if cancel.is_cancelled() {
                                        return Err(CoreError::new(
                                            codes::CANCELLED,
                                            "任务已取消",
                                            false,
                                        ));
                                    }
                                    client.delete_droplets_by_tag(&target_tag).await?;
                                }
                                let mut tmps = Vec::new();
                                let mut partial_cancelled = false;
                                let mut tmp_err: Option<String> = None;
                                if include_tmp && target_tag != TEMP_MOTHER_TAG {
                                    match client.list_droplets_by_tag(TEMP_MOTHER_TAG).await {
                                        Ok(found_tmps) => {
                                            if !found_tmps.is_empty() {
                                                if cancel.is_cancelled() {
                                                    if ds.is_empty() {
                                                        return Err(CoreError::new(
                                                            codes::CANCELLED,
                                                            "任务已取消",
                                                            false,
                                                        ));
                                                    }
                                                    partial_cancelled = true;
                                                } else {
                                                    match client
                                                        .delete_droplets_by_tag(TEMP_MOTHER_TAG)
                                                        .await
                                                    {
                                                        Ok(()) => tmps = found_tmps,
                                                        Err(e) => tmp_err = Some(e.message),
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => tmp_err = Some(e.message),
                                    }
                                }
                                Ok((ds, tmps, partial_cancelled, tmp_err))
                            },
                        )
                        .await;
                    (acc, res)
                });
            }

            let mut need_verify_accounts: Vec<(RawDoAccountRow, Vec<i64>)> = Vec::new();

            while let Some((acc, res)) = futs.next().await {
                match res {
                    Ok((ds, tmps, partial_cancelled, tmp_err)) => {
                        if partial_cancelled {
                            was_cancelled = true;
                        }
                        if let Some(ref err_msg) = tmp_err {
                            failed_accounts += 1;
                            logger.log(
                                &format!("✗ [{}] 清理临时母机失败：{err_msg}", acc.name),
                                "error",
                            );
                        }
                        let cnt = ds.len() + tmps.len();
                        if cnt == 0 {
                            // 远端已确认 0 台，可安全清理本地同标签陈旧幽灵缓存（仅当未取消且无临时母机查询失败）
                            if !partial_cancelled {
                                for cached in cached_droplets.iter().filter(|x| {
                                    x.account_id == acc.id
                                        && ((!x.is_temp_mother
                                            && x.tags.iter().any(|t| t == &target_tag))
                                            || (input.include_temp_mothers
                                                && x.is_temp_mother
                                                && tmp_err.is_none()))
                                }) {
                                    if let Ok(did) = cached.droplet_id.parse::<i64>() {
                                        confirmed_keys.push((acc.id.clone(), did));
                                        confirmed_cached.push(cached.clone());
                                    }
                                }
                            }
                            logger.log(
                                &format!("  -> [{}] 无标签 [{target_tag}] 实例，跳过", acc.name),
                                "info",
                            );
                        } else {
                            total_delete_sent += cnt;
                            let sent_ids: Vec<i64> =
                                ds.into_iter().chain(tmps).map(|d| d.id).collect();
                            need_verify_accounts.push((acc.clone(), sent_ids));
                            logger.log(
                                &format!("✓ [{}] 已一键下发销毁 {cnt} 台实例", acc.name),
                                "info",
                            );
                        }
                    }
                    Err(e) if e.code == codes::CANCELLED => {
                        was_cancelled = true;
                    }
                    Err(e) => {
                        failed_accounts += 1;
                        logger.log(
                            &format!(
                                "✗ [{}] 销毁失败（继续清理其他账号）：{}",
                                acc.name, e.message
                            ),
                            "error",
                        );
                    }
                }
            }

            // [B04] 严格复核每个下发删除的账号（含临时母机），仅对已确认消失的实例清除缓存与代理
            if !need_verify_accounts.is_empty() {
                logger.progress(
                    "复核归零",
                    "等待 5 秒后自动复核全部受影响账号残留实例",
                    0.75,
                );
                tokio::time::sleep(verify_wait).await;
                for (acc, sent_ids) in need_verify_accounts {
                    let tt = target_tag.clone();
                    let inc_tmp = input.include_temp_mothers;
                    let verify = self
                        .with_do_client_for_account(
                            &settings,
                            &acc,
                            api_base_override,
                            |client| async move {
                                let rem_main = client.list_droplets_by_tag(&tt).await?;
                                let rem_tmp = if inc_tmp && tt != TEMP_MOTHER_TAG {
                                    client.list_droplets_by_tag(TEMP_MOTHER_TAG).await?
                                } else {
                                    Vec::new()
                                };
                                Ok((rem_main, rem_tmp))
                            },
                        )
                        .await;
                    match verify {
                        Ok((rem_main, rem_tmp)) => {
                            let rem_ids: HashSet<i64> = rem_main
                                .iter()
                                .chain(rem_tmp.iter())
                                .map(|d| d.id)
                                .collect();
                            let rem_count = rem_ids.len();
                            if rem_count > 0 {
                                still_present += rem_count;
                                logger.log(
                                    &format!(
                                        "⚠ [{}] 复核仍有 {rem_count} 台实例尚未消失，已保留追踪记录",
                                        acc.name
                                    ),
                                    "warn",
                                );
                            }
                            for did in sent_ids {
                                if !rem_ids.contains(&did) {
                                    confirmed_keys.push((acc.id.clone(), did));
                                    if let Some(cached) = cached_droplets.iter().find(|x| {
                                        x.account_id == acc.id && x.droplet_id == did.to_string()
                                    }) {
                                        confirmed_cached.push(cached.clone());
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            verify_failed += 1;
                            logger.log(
                                &format!(
                                    "⚠ [{}] 归零复核失败（未清除本地缓存，请稍后同步核实）：{}",
                                    acc.name, e.message
                                ),
                                "warn",
                            );
                        }
                    }
                }
            }
        }

        if input.remove_imported_proxies && !confirmed_cached.is_empty() {
            match self
                .proxies()
                .remove_do_droplet_proxies(&confirmed_cached)
                .await
            {
                Ok((removed, skipped_ids)) => {
                    if removed > 0 || !skipped_ids.is_empty() {
                        self.emit_do_proxy_changed();
                        logger.log(
                            &format!(
                                "已清理关联的本程序代理节点：移除 {removed} 个{}",
                                if !skipped_ids.is_empty() {
                                    format!("，{} 个仍被分组/窗口引用已保留", skipped_ids.len())
                                } else {
                                    String::new()
                                }
                            ),
                            "info",
                        );
                    }
                }
                Err(e) => logger.log(
                    &format!("⚠ 清理本程序关联代理节点失败：{}", e.message),
                    "warn",
                ),
            }
        }

        if !confirmed_keys.is_empty() {
            if let Ok(repo) = self.lock_repo() {
                let _ = repo.do_remove_droplets_cache(&confirmed_keys);
            }
        }

        // [F11] 合并复核 GET 期间收到的取消信号，确保已下发目标完成复核清理后最终状态准确反映已取消
        if cancel.is_cancelled() {
            was_cancelled = true;
        }

        // [B04] 仅当全部目标复核确认 0 残留且零失败时才宣告费用归零
        if still_present == 0 && verify_failed == 0 && failed_accounts == 0 && !was_cancelled {
            logger.log(
                "✓ 归零复核通过：所选目标已确认无残留节点（费用 $0/小时）",
                "info",
            );
        } else {
            logger.log(
                &format!(
                    "⚠ 尚未确认全部归零：已下发 {total_delete_sent} 台，确认消失 {} 台，仍存在 {still_present} 台，复核失败 {verify_failed} 项，删除失败 {failed_accounts} 项",
                    confirmed_keys.len()
                ),
                "warn",
            );
        }

        if was_cancelled {
            return Err(CoreError::new(
                codes::CANCELLED,
                format!(
                    "销毁任务已取消（已确认清理 {} 台，请核实剩余云端实例）",
                    confirmed_keys.len()
                ),
                false,
            ));
        }

        let summary = format!(
            "销毁完成：下发 {total_delete_sent} 台，确认归零 {} 台{}{}{}",
            confirmed_keys.len(),
            if still_present > 0 {
                format!("，仍残留 {still_present} 台")
            } else {
                String::new()
            },
            if verify_failed > 0 {
                format!("，复核失败 {verify_failed} 项")
            } else {
                String::new()
            },
            if failed_accounts > 0 {
                format!("，删除失败 {failed_accounts} 项")
            } else {
                String::new()
            },
        );
        logger.log(&summary, "info");
        if failed_accounts > 0 && total_delete_sent == 0 {
            return Err(CoreError::validation(summary));
        }
        Ok(Some(summary))
    }

    pub fn do_pool_start_recreate_droplet(
        self: &Arc<Self>,
        input: DoPoolRecreateDropletInput,
    ) -> Result<OperationDto, CoreError> {
        let scope = account_scope_from_ids(std::slice::from_ref(&input.account_id));
        self.spawn_do_operation(
            "recreate",
            true,
            scope,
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
        let (settings, acc, old_droplet, target_preset) = {
            let repo = self.lock_repo()?;
            let settings = repo.do_pool_settings()?;
            let acc = repo.do_account_raw(&input.account_id)?;
            let old = repo
                .do_droplets_all()?
                .into_iter()
                .find(|d| d.account_id == input.account_id && d.droplet_id == input.droplet_id)
                .ok_or_else(|| CoreError::not_found("未找到该 DO 实例记录"))?;
            let preset = if let Some(ref pid) = old.preset_id {
                Some(repo.do_pool_resolve_preset(pid, &self.sealing)?)
            } else {
                repo.do_pool_active_preset_resolved(&self.sealing).ok()
            };
            (settings, acc, old, preset)
        };

        // [B11] 先按旧实例原始区域、镜像模式和预设完成前置校验，通过后再销毁旧机！
        let resolved_img = self
            .with_do_client_for_account(&settings, &acc, api_base_override, |client| {
                let acc_c = acc.clone();
                let preset_c = target_preset.clone();
                let old_region = old_droplet.region.clone();
                let old_ci = old_droplet.use_cloud_init;
                async move {
                    self.resolve_account_image_and_region(
                        &acc_c,
                        &client,
                        preset_c.as_ref(),
                        Some(old_ci),
                        Some(&old_region),
                    )
                    .await
                }
            })
            .await?;

        let had_vless = old_droplet.imported_vless_node_id.is_some();
        let had_hy2 = old_droplet.imported_hy2_node_id.is_some();
        let old_vless_id = old_droplet.imported_vless_node_id.clone();
        let old_hy2_id = old_droplet.imported_hy2_node_id.clone();

        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "任务已取消", false));
        }

        logger.log(
            &format!(
                "[1/2] 前置校验通过（区域={}，镜像={}），开始销毁旧实例 [{}] (ID: {}, IP: {})...",
                resolved_img.region,
                resolved_img.desc,
                old_droplet.name,
                did,
                old_droplet.public_ipv4.as_deref().unwrap_or("—")
            ),
            "info",
        );

        let ud = if resolved_img.use_cloud_init {
            target_preset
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
            .unwrap_or_else(make_unique_batch_tag);
        let tags = vec![settings.default_tag.clone(), batch_tag];
        let old_size = old_droplet.size_slug.clone();

        // 销毁旧机
        self.with_do_client_for_account(
            &settings,
            &acc,
            api_base_override,
            move |client| async move { client.delete_droplet(did).await },
        )
        .await?;

        // [B12] 清理未被引用的旧代理；已被分组/窗口引用的旧代理保留其 ID 供新机原位接管！
        let (_, kept_referenced) = self
            .proxies()
            .remove_do_droplet_proxies(std::slice::from_ref(&old_droplet))
            .await?;
        self.emit_do_proxy_changed();
        let carry_vless = old_vless_id.filter(|id| kept_referenced.contains(id));
        let carry_hy2 = old_hy2_id.filter(|id| kept_referenced.contains(id));

        if let Ok(repo) = self.lock_repo() {
            let _ = repo.do_remove_droplets_cache(&[(acc.id.clone(), did)]);
        }

        logger.log(
            &format!(
                "[2/2] 同区（{}）补开 1 台新实例换 IP...",
                resolved_img.region
            ),
            "info",
        );
        let new_d = self
            .with_do_client_for_account(&settings, &acc, api_base_override, move |client| {
                let region = resolved_img.region.clone();
                let image = resolved_img.image.clone();
                async move {
                    let created = client
                        .create_droplets(
                            &[new_name],
                            &region,
                            &old_size,
                            &image,
                            &tags,
                            ud.as_deref(),
                        )
                        .await?;
                    created
                        .into_iter()
                        .next()
                        .ok_or_else(|| CoreError::internal("创建替换实例未返回 Droplet"))
                }
            })
            .await?;

        // [B06] 创建响应一旦返回 ID 立即落库，确保中途取消不丢失计费实例追踪
        if let Ok(repo) = self.lock_repo() {
            let _ = repo.do_upsert_droplet(
                &acc.id,
                &new_d,
                false,
                resolved_img.preset_id.as_deref(),
                resolved_img.use_cloud_init,
            );
        }
        self.emit_do_pool_changed();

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
            let nid = new_d.id;
            if let Ok(d) = self
                .with_do_client_for_account(
                    &settings,
                    &acc,
                    api_base_override,
                    move |client| async move { client.get_droplet(nid).await },
                )
                .await
            {
                ready_droplet = d;
            }
        }
        if let Ok(repo) = self.lock_repo() {
            let _ = repo.do_upsert_droplet(
                &acc.id,
                &ready_droplet,
                false,
                resolved_img.preset_id.as_deref(),
                resolved_img.use_cloud_init,
            );
        }
        self.emit_do_pool_changed();

        // [B11] 未就绪或未获得公网 IP 不得伪报换 IP 完成
        let Some(new_ip) = ready_droplet
            .public_ipv4()
            .filter(|_| ready_droplet.status == "active")
        else {
            return Err(CoreError::new(
                codes::TIMEOUT,
                format!(
                    "新实例 {} (ID: {}) 已创建并落库，但超时前尚未就绪分配公网 IP，请稍后同步查看",
                    ready_droplet.name, ready_droplet.id
                ),
                true,
            ));
        };

        // [B12] 若旧机已导入代理，将新 IP 原位接管原引用 ID（或重建未引用节点），并严格反馈失败
        if input.sync_imported_proxy && (had_vless || had_hy2) {
            let mut overrides = HashMap::new();
            overrides.insert((acc.id.clone(), ready_droplet.id), (carry_vless, carry_hy2));
            self.execute_do_import_proxies(
                DoPoolImportProxiesInput {
                    droplets: vec![DoDropletRef {
                        account_id: acc.id.clone(),
                        droplet_id: ready_droplet.id.to_string(),
                    }],
                    vless: had_vless || !had_hy2,
                    hy2: had_hy2,
                },
                Some(overrides),
                cancel,
            )
            .await?;
            logger.log(
                "✓ 已同步更新本程序「代理节点」并保留原分组/窗口绑定",
                "info",
            );
        }

        let summary = format!(
            "换 IP 完成：[{}] 新实例 {} ({new_ip} · {})",
            acc.name, ready_droplet.name, ready_droplet.region.slug
        );
        logger.log(&format!("✓ {summary}"), "info");
        Ok(Some(summary))
    }

    pub fn do_pool_start_import_proxies(
        self: &Arc<Self>,
        input: DoPoolImportProxiesInput,
    ) -> Result<OperationDto, CoreError> {
        let ids: Vec<String> = input
            .droplets
            .iter()
            .map(|r| r.account_id.clone())
            .collect();
        let scope = account_scope_from_ids(&ids);
        self.spawn_do_operation(
            "import-proxies",
            true,
            scope,
            None,
            move |core, logger, cancel| async move {
                let res = core.execute_do_import_proxies(input, None, &cancel).await?;
                let summary = format!(
                    "已导入本程序「代理节点」：新增 {}，更新 {}，跳过 {}",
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
        existing_id_overrides: Option<DropletProxyOverrides>,
        cancel: &CancellationToken,
    ) -> Result<DoPoolImportProxiesResult, CoreError> {
        if !input.vless && !input.hy2 {
            return Err(CoreError::validation(
                "请至少选择一种导入协议（VLESS 或 Hy2）",
            ));
        }
        let (settings, all_droplets, active_preset_opt) = {
            let repo = self.lock_repo()?;
            (
                repo.do_pool_settings()?,
                repo.do_droplets_all()?,
                repo.do_pool_active_preset_resolved(&self.sealing).ok(),
            )
        };
        let filter: HashSet<(&str, &str)> = input
            .droplets
            .iter()
            .map(|r| (r.account_id.as_str(), r.droplet_id.as_str()))
            .collect();

        let targets: Vec<DoDropletView> = all_droplets
            .into_iter()
            .filter(|d| {
                !d.is_temp_mother && d.public_ipv4.as_deref().is_some_and(|s| !s.is_empty())
            })
            .filter(|d| {
                filter.is_empty()
                    || filter.contains(&(d.account_id.as_str(), d.droplet_id.as_str()))
            })
            .collect();

        if targets.is_empty() {
            return Err(CoreError::validation("没有带公网 IP 的可导入实例"));
        }

        // [B10] 按每个实例真实关联的 preset_id 解析凭据（无绑定时才回退当前激活预设）
        let mut preset_cache: HashMap<String, DoPresetResolved> = HashMap::new();
        let mut items = Vec::with_capacity(targets.len());
        for (idx, d) in targets.iter().enumerate() {
            let Ok(did) = d.droplet_id.parse::<i64>() else {
                continue;
            };
            let resolved = if let Some(ref pid) = d.preset_id {
                if let Some(cached) = preset_cache.get(pid) {
                    cached.clone()
                } else {
                    let loaded = self
                        .lock_repo()?
                        .do_pool_resolve_preset(pid, &self.sealing)?;
                    preset_cache.insert(pid.clone(), loaded.clone());
                    loaded
                }
            } else {
                active_preset_opt.clone().ok_or_else(|| {
                    CoreError::validation("尚未激活预设密钥模板，请先生成或导入预设")
                })?
            };
            let Some([vless_val, hy2_val]) =
                droplet_proxy_clients(d, &resolved, idx, &settings.script_name_prefix)
            else {
                continue;
            };
            let (ov_vless, ov_hy2) = existing_id_overrides
                .as_ref()
                .and_then(|m| m.get(&(d.account_id.clone(), did)).cloned())
                .unwrap_or((None, None));
            items.push((
                d.account_id.clone(),
                did,
                if input.vless { Some(vless_val) } else { None },
                if input.hy2 { Some(hy2_val) } else { None },
                ov_vless.or_else(|| d.imported_vless_node_id.clone()),
                ov_hy2.or_else(|| d.imported_hy2_node_id.clone()),
            ));
        }

        let res = self.proxies().import_do_droplets(items, cancel).await?;
        self.emit_do_proxy_changed();
        self.emit_do_pool_changed();
        Ok(res)
    }
}
