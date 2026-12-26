use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::store::resolve_do_profile_dir;
use crate::browser::environment::DEFAULT_BROWSER_LOCALE;
use crate::browser::executable::BrowserEngine;
use crate::browser::launcher::{
    BrowserLauncher, LaunchProxyOptions, LaunchSpec, ManualBrowserHandle,
};
use crate::browser::runs::BrowserRunRegistry;
use crate::cdp::WaitUntil;
use crate::error::{codes, CoreError};
use crate::events::CoreEvent;
use crate::network::geo::lookup_through_proxy;
use crate::network::ProxyManager;
use crate::profile::leases::MaintenanceLease;
use crate::storage::repository::{now_iso, KeeperRepository};

const INITIAL_PAGE_NAV_TIMEOUT: Duration = Duration::from_secs(12);

struct ActiveDoBrowserSession {
    opened_at: String,
    run_id: String,
    manual: Arc<crate::cdp::ManualBrowser>,
    cancel: CancellationToken,
}

pub struct DoAccountBrowserManager {
    repo: Arc<Mutex<KeeperRepository>>,
    proxies: Arc<ProxyManager>,
    runs: Arc<BrowserRunRegistry>,
    launcher: Arc<BrowserLauncher>,
    events_tx: broadcast::Sender<CoreEvent>,
    data_dir: PathBuf,
    sessions: Arc<Mutex<HashMap<String, Arc<ActiveDoBrowserSession>>>>,
    pending: Arc<Mutex<HashSet<String>>>,
    stopping: Arc<AtomicBool>,
    shutdown_cancel: CancellationToken,
}

/// 删除 DO Profile 期间持有：挡住打开窗口与缓存清理，直到目录删完。
pub(crate) struct ProfileRemovalClaim {
    _pending: PendingGuard,
    lease: MaintenanceLease,
    dir: std::path::PathBuf,
}

struct PendingGuard {
    id: String,
    pending: Arc<Mutex<HashSet<String>>>,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.remove(&self.id);
        }
    }
}

pub(crate) fn target_url_for_do(target: &str) -> &'static str {
    match target.trim() {
        "api" => "https://cloud.digitalocean.com/account/api/tokens",
        "billing" => "https://cloud.digitalocean.com/account/billing",
        "close_account" => "https://cloud.digitalocean.com/account/profile",
        "droplets" => "https://cloud.digitalocean.com/droplets",
        _ => "https://cloud.digitalocean.com/droplets",
    }
}

impl DoAccountBrowserManager {
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        proxies: Arc<ProxyManager>,
        runs: Arc<BrowserRunRegistry>,
        launcher: Arc<BrowserLauncher>,
        events_tx: broadcast::Sender<CoreEvent>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            repo,
            proxies,
            runs,
            launcher,
            events_tx,
            data_dir,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            pending: Arc::new(Mutex::new(HashSet::new())),
            stopping: Arc::new(AtomicBool::new(false)),
            shutdown_cancel: CancellationToken::new(),
        }
    }

    pub fn set_draining(&self, draining: bool) {
        self.stopping.store(draining, Ordering::SeqCst);
    }

    fn emit_changed(&self, account_id: &str) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.events_tx.send(CoreEvent::new(
            "doPool.changed",
            json!({ "accountId": account_id }),
        ));
    }

    fn check_not_stopping(&self) -> Result<(), CoreError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(CoreError::new(codes::AGENT_DRAINING, "应用正在退出", false));
        }
        Ok(())
    }

    pub(crate) fn browser_state(&self, account_id: &str) -> (String, Option<String>) {
        let is_pending = self
            .pending
            .lock()
            .map(|p| p.contains(account_id))
            .unwrap_or(false);
        let opened_at = self
            .sessions
            .lock()
            .ok()
            .and_then(|m| m.get(account_id).map(|s| s.opened_at.clone()));
        let active_run_state = self
            .runs
            .list()
            .active
            .into_iter()
            .find(|r| r.account_id == account_id)
            .map(|r| r.state);

        let state = if is_pending {
            "busy"
        } else if active_run_state.as_deref() == Some("close_failed") {
            "close_failed"
        } else if opened_at.is_some() || active_run_state.is_some() {
            "open"
        } else {
            "closed"
        };
        (state.into(), opened_at)
    }

    pub(crate) fn is_active(&self, account_id: &str) -> bool {
        let (st, _) = self.browser_state(account_id);
        st != "closed"
    }

    fn acquire_pending(&self, id: &str) -> Result<PendingGuard, CoreError> {
        self.check_not_stopping()?;
        let mut guard = self
            .pending
            .lock()
            .map_err(|_| CoreError::internal("DO 浏览器状态锁已损坏"))?;
        if !guard.insert(id.to_string()) {
            return Err(CoreError::new(
                codes::RESOURCE_BUSY,
                "该 DO 账号浏览器正在处理其他操作",
                true,
            ));
        }
        drop(guard);
        self.emit_changed(id);
        Ok(PendingGuard {
            id: id.to_string(),
            pending: Arc::clone(&self.pending),
        })
    }

    pub async fn open(
        self: &Arc<Self>,
        account_id: &str,
        target: &str,
        operation_id: Option<String>,
    ) -> Result<bool, CoreError> {
        self.check_not_stopping()?;
        let existing_session = self
            .sessions
            .lock()
            .ok()
            .and_then(|m| m.get(account_id).cloned());
        if let Some(sess) = existing_session {
            let url = target_url_for_do(target);
            if let Some(page) = sess.manual.pages().into_iter().next() {
                let _ = sess
                    .manual
                    .navigate(
                        &page.target_id,
                        url,
                        WaitUntil::DomContentLoaded,
                        INITIAL_PAGE_NAV_TIMEOUT,
                        &sess.cancel,
                    )
                    .await;
                let _ = sess.manual.activate(&page.target_id).await;
            }
            return Ok(true);
        }

        let _guard = self.acquire_pending(account_id)?;
        let result: Result<(), CoreError> = async {
            let acc = {
                let repo = self
                    .repo
                    .lock()
                    .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                repo.do_account_raw(account_id)?
            };
            let profile_dir = resolve_do_profile_dir(&self.data_dir, &acc.profile_rel)?;
            fs::create_dir_all(&profile_dir)
                .map_err(|e| CoreError::internal(format!("创建 DO Profile 目录失败：{e}")))?;

            let engine = BrowserEngine::parse_optional(Some(&acc.browser_engine))?;
            let cancel = self.shutdown_cancel.child_token();

            let mut timezone = acc.timezone.clone();
            let mut locale = acc.locale.clone();
            let proxy = if let Some(pid) = acc.proxy_id.as_deref().filter(|s| !s.is_empty()) {
                let resolved = self
                    .launcher
                    .resolve_proxy_for_node(
                        Some(pid),
                        Vec::new(),
                        "该 DO 账号绑定的出口代理不可用，请启用节点或改选直连",
                        &cancel,
                    )
                    .await?;
                if acc.timezone_mode != "fixed" || acc.locale_mode != "fixed" {
                    if let Ok(Some(proxy_url)) = self.proxies.proxy_for_node(Some(pid)) {
                        if let Some(region) =
                            lookup_through_proxy(&proxy_url, acc.timezone_mode == "fixed").await
                        {
                            if acc.timezone_mode != "fixed" && region.timezone.is_some() {
                                timezone = region.timezone.clone();
                            }
                            if acc.locale_mode != "fixed" && region.locale.is_some() {
                                locale = region.locale.clone();
                            }
                            if let Ok(repo) = self.repo.lock() {
                                let _ = repo.do_account_update_detected_env(
                                    account_id,
                                    timezone.as_deref(),
                                    locale.as_deref(),
                                    region.ip.as_deref(),
                                );
                            }
                        }
                    }
                }
                LaunchProxyOptions {
                    server: resolved.server,
                    bypass: Vec::new(),
                    no_proxy_server: resolved.no_proxy_server,
                }
            } else {
                LaunchProxyOptions {
                    server: None,
                    bypass: Vec::new(),
                    no_proxy_server: true,
                }
            };

            let effective_locale = locale.unwrap_or_else(|| DEFAULT_BROWSER_LOCALE.into());
            let spec = LaunchSpec {
                account_id: account_id.to_string(),
                operation_id,
                purpose: "do-console".into(),
                effective_source: Some("manual".into()),
                user_data_dir: profile_dir,
                headless: false,
                engine,
                environment_mode: if acc.proxy_id.is_some() || timezone.is_some() {
                    "fixed".into()
                } else {
                    "inherit".into()
                },
                locale: Some(effective_locale),
                timezone_id: timezone,
                proxy,
                environment_snapshot: None,
                enable_network: false,
            };

            let handle = self.launcher.launch_manual(spec, &cancel).await?;
            if self.stopping.load(Ordering::SeqCst) {
                handle.close("app-shutdown").await;
                return Err(CoreError::new(codes::AGENT_DRAINING, "应用正在退出", false));
            }
            let run_id = handle.run_id.clone();

            let url = target_url_for_do(target);
            let _ = handle
                .manual
                .navigate(
                    &handle.primary_target_id,
                    url,
                    WaitUntil::DomContentLoaded,
                    INITIAL_PAGE_NAV_TIMEOUT,
                    &cancel,
                )
                .await;
            let _ = handle.manual.activate(&handle.primary_target_id).await;

            let session = Arc::new(ActiveDoBrowserSession {
                opened_at: now_iso(),
                run_id,
                manual: Arc::clone(&handle.manual),
                cancel: cancel.clone(),
            });
            if let Ok(mut map) = self.sessions.lock() {
                map.insert(account_id.to_string(), Arc::clone(&session));
            }

            let mgr = Arc::clone(self);
            let aid = account_id.to_string();
            let sess_ref = Arc::clone(&session);
            tokio::spawn(async move {
                mgr.watch_window(aid, handle, sess_ref).await;
            });
            Ok(())
        }
        .await;

        drop(_guard);
        self.emit_changed(account_id);
        result.map(|()| true)
    }

    async fn watch_window(
        self: Arc<Self>,
        account_id: String,
        handle: ManualBrowserHandle,
        session: Arc<ActiveDoBrowserSession>,
    ) {
        tokio::select! {
            _ = handle.manual.wait_closed() => {}
            _ = session.cancel.cancelled() => {}
        }
        handle.close("do-console-close").await;
        if let Ok(mut map) = self.sessions.lock() {
            if map
                .get(&account_id)
                .is_some_and(|cur| Arc::ptr_eq(cur, &session))
            {
                map.remove(&account_id);
            }
        }
        self.emit_changed(&account_id);
    }

    pub async fn close(&self, account_id: &str) -> Result<bool, CoreError> {
        let session = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut m| m.remove(account_id));
        if let Some(sess) = session {
            sess.cancel.cancel();
            let _ = self.runs.close(&sess.run_id, "do-console-close").await;
            self.emit_changed(account_id);
            return Ok(true);
        }
        let active_runs: Vec<String> = self
            .runs
            .list()
            .active
            .into_iter()
            .filter(|r| r.account_id == account_id)
            .map(|r| r.browser_run_id)
            .collect();
        for run_id in active_runs {
            let _ = self.runs.close(&run_id, "do-console-close").await;
        }
        self.emit_changed(account_id);
        Ok(true)
    }

    pub fn purge_profile_dir(&self, account_id: &str, profile_rel: &str) -> Result<(), CoreError> {
        let claim = self.claim_profile_removal(account_id, profile_rel)?;
        Self::remove_claimed_profile_dir(claim)
    }

    /// 删除 Profile 目录前的占用：浏览器未打开，没有打开操作在进行，且没有缓存清理、扫描或启动在用这个目录。
    /// 删账号时要在删记录之前调用，拿不到就整个删除都不做，避免记录删了、目录没删。
    pub(crate) fn claim_profile_removal(
        &self,
        account_id: &str,
        profile_rel: &str,
    ) -> Result<ProfileRemovalClaim, CoreError> {
        if self.is_active(account_id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                "请先关闭该 DO 账号的浏览器窗口再清理 Profile",
                true,
            ));
        }
        // 占住打开窗口的入口：否则检查通过后，并发的打开会在删除结束后重新建目录并启动浏览器。
        let pending = self.acquire_pending(account_id)?;
        let dir = resolve_do_profile_dir(&self.data_dir, profile_rel)?;
        let lease = self
            .launcher
            .profile_leases()
            .try_acquire_for_removal(&dir)
            .ok_or_else(|| {
                CoreError::new(
                    codes::RESOURCE_BUSY,
                    "该 DO 账号的 Profile 正在清理缓存、扫描或启动浏览器，请稍后重试",
                    true,
                )
            })?;
        Ok(ProfileRemovalClaim {
            _pending: pending,
            lease,
            dir,
        })
    }

    pub(crate) fn remove_claimed_profile_dir(claim: ProfileRemovalClaim) -> Result<(), CoreError> {
        let result = match fs::remove_dir_all(&claim.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(CoreError::internal(format!(
                "清理 DO Profile 目录失败：{e}"
            ))),
        };
        drop(claim.lease);
        result
    }

    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.shutdown_cancel.cancel();
        let active: Vec<(String, Arc<ActiveDoBrowserSession>)> = self
            .sessions
            .lock()
            .map(|mut m| m.drain().collect())
            .unwrap_or_default();
        for (_, sess) in active {
            sess.cancel.cancel();
            let _ = self.runs.close(&sess.run_id, "app-shutdown").await;
        }
    }
}
