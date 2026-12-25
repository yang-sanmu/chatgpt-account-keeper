//! 统一浏览器启动器：整合代理出口校验、环境快照、WebRTC 偏好、UA-CH 身份屏障、`process::launch` 与 `BrowserRunRegistry`。

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::browser::environment::{
    build_environment_snapshot, inherited_environment, DEFAULT_BROWSER_LOCALE,
};
use crate::browser::executable::{find_browser_executable, BrowserEngine};
use crate::browser::profile_prefs::apply_webrtc_profile_policy;
use crate::browser::runs::{BrowserRunRegistry, RegisterRunInput};
use crate::cdp::{
    read_previous_port_file, reserve_local_debug_port, BrowserIdentity, CdpClient,
    HeadlessIdentityCache, IdentityBarrier, IdentityBarrierConfig, ManualBrowser,
    DEFAULT_CDP_COMMAND_TIMEOUT, DEFAULT_CDP_CONNECT_TIMEOUT, DEVTOOLS_ENDPOINT_TIMEOUT,
    INTERACTIVE_CDP_TIMEOUT,
};
use crate::dto::{AccountView, EnvironmentConfigurationDto, EnvironmentSnapshotDto};
use crate::error::{codes, CoreError};
use crate::network::connection_mode::NetworkMode;
use crate::network::geo::{preview_group_region, LaunchRegion};
use crate::network::ProxyManager;
use crate::process::{launch as launch_process, LaunchRequest, StdioMode};
use crate::profile::leases::ProfileLeaseRegistry;
use crate::runtime::slots::{
    ChromeSlotGuard, SlotManager, DEFAULT_CHROME_SLOTS, DEFAULT_WORK_SLOTS,
};
use crate::storage::repository::KeeperRepository;
use crate::storage::sealing::SealingBox;

const DISK_CACHE_SIZE: u64 = 64 * 1024 * 1024;
const MEDIA_CACHE_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct LaunchProxyOptions {
    pub server: Option<String>,
    pub bypass: Vec<String>,
    pub no_proxy_server: bool,
}

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub account_id: String,
    pub operation_id: Option<String>,
    pub purpose: String,
    pub effective_source: Option<String>,
    pub user_data_dir: PathBuf,
    pub headless: bool,
    pub engine: BrowserEngine,
    pub environment_mode: String,
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    pub proxy: LaunchProxyOptions,
    pub environment_snapshot: Option<EnvironmentSnapshotDto>,
    pub enable_network: bool,
}

/// `BrowserLauncher::prepare_account_spec` 的参数包。
pub struct AccountLaunchRequest<'a> {
    pub account_id: &'a str,
    pub headless: bool,
    pub purpose: &'a str,
    pub effective_source: Option<String>,
    pub operation_id: Option<String>,
    pub override_proxy_url: Option<String>,
    pub proxy_bypass: Vec<String>,
}

type RunningEnvMap = Arc<Mutex<HashMap<String, Vec<(String, EnvironmentSnapshotDto)>>>>;

/// 自动化模式浏览器句柄（支持 Headless 与有头自动化，由 `BrowserRunRegistry` 纳管进程树）。
pub struct AutomationBrowserHandle {
    pub run_id: String,
    pub account_id: String,
    pub ws_url: String,
    pub client: CdpClient,
    pub barrier: IdentityBarrier,
    pub primary_session_id: String,
    pub primary_target_id: String,
    pub environment_mode: String,
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    runs: Arc<BrowserRunRegistry>,
    running_envs: RunningEnvMap,
}

impl AutomationBrowserHandle {
    pub async fn close(self, reason: &str) {
        remove_running_env(&self.running_envs, &self.account_id, &self.run_id);
        drop(self.barrier);
        let _ = self.runs.close(&self.run_id, reason).await;
    }

    /// 将有头自动化句柄平滑降级为轻量 `ManualBrowserHandle`（用于登录成功后保留窗口，零重启 Chrome）。
    pub async fn into_manual_handle(
        self,
        cancel: &CancellationToken,
    ) -> Result<ManualBrowserHandle, CoreError> {
        // 固定环境账号沿用手动窗口的屏障持有方式，确保移交后新建的子帧仍继承账号固定时区/语言
        let keep_barrier = self.environment_mode == "fixed"
            && (self.timezone_id.is_some() || self.locale.is_some());
        let (barrier_guard, tz_for_manual) = if keep_barrier {
            (Some((self.client, self.barrier)), None)
        } else {
            let _ = self
                .client
                .send(
                    "Target.setAutoAttach",
                    json!({ "autoAttach": false, "waitForDebuggerOnStart": false }),
                    None,
                    Duration::from_secs(3),
                )
                .await;
            let _ = self
                .client
                .send(
                    "Target.setAutoAttach",
                    json!({ "autoAttach": false, "waitForDebuggerOnStart": false }),
                    Some(&self.primary_session_id),
                    Duration::from_secs(3),
                )
                .await;
            drop(self.barrier);
            self.client.close();
            (None, self.timezone_id.clone())
        };

        let manual_client =
            match CdpClient::connect(&self.ws_url, DEFAULT_CDP_CONNECT_TIMEOUT).await {
                Ok(c) => c,
                Err(err) => {
                    drop(barrier_guard);
                    remove_running_env(&self.running_envs, &self.account_id, &self.run_id);
                    let _ = self.runs.close(&self.run_id, "retain-handoff-failed").await;
                    return Err(err.into());
                }
            };
        self.runs.mark_running(
            &self.run_id,
            manual_client.clone(),
            Some(self.ws_url.clone()),
        );
        let manual = match ManualBrowser::attach(manual_client, tz_for_manual, cancel).await {
            Ok(m) => Arc::new(m),
            Err(err) => {
                drop(barrier_guard);
                remove_running_env(&self.running_envs, &self.account_id, &self.run_id);
                let _ = self.runs.close(&self.run_id, "retain-handoff-failed").await;
                return Err(err.into());
            }
        };
        Ok(ManualBrowserHandle {
            run_id: self.run_id,
            account_id: self.account_id,
            manual,
            primary_target_id: self.primary_target_id,
            _barrier_guard: barrier_guard,
            runs: self.runs,
            running_envs: self.running_envs,
        })
    }
}

/// 轻量手动浏览模式句柄（用于“打开网页”与“临时窗口”，仅 `Target.*` 无 `Runtime`/`Network`/`Log`）。
pub struct ManualBrowserHandle {
    pub run_id: String,
    pub account_id: String,
    pub manual: Arc<ManualBrowser>,
    pub primary_target_id: String,
    _barrier_guard: Option<(CdpClient, IdentityBarrier)>,
    runs: Arc<BrowserRunRegistry>,
    running_envs: RunningEnvMap,
}

impl ManualBrowserHandle {
    pub async fn close(self, reason: &str) {
        remove_running_env(&self.running_envs, &self.account_id, &self.run_id);
        drop(self._barrier_guard);
        let _ = self.runs.close(&self.run_id, reason).await;
    }

    pub fn detach_running_env(&self) {
        remove_running_env(&self.running_envs, &self.account_id, &self.run_id);
    }
}

pub struct BrowserLauncher {
    runs: Arc<BrowserRunRegistry>,
    slots: Arc<SlotManager>,
    identity_cache: Arc<HeadlessIdentityCache>,
    repo: Arc<Mutex<KeeperRepository>>,
    sealing: SealingBox,
    proxies: Arc<ProxyManager>,
    data_dir: PathBuf,
    running_envs: RunningEnvMap,
    shutting_down: AtomicBool,
    profile_leases: Arc<ProfileLeaseRegistry>,
}

impl BrowserLauncher {
    pub fn new(
        runs: Arc<BrowserRunRegistry>,
        identity_cache: Arc<HeadlessIdentityCache>,
        repo: Arc<Mutex<KeeperRepository>>,
        sealing: SealingBox,
        proxies: Arc<ProxyManager>,
        data_dir: PathBuf,
    ) -> Self {
        Self::with_slots(
            runs,
            Arc::new(SlotManager::new(
                DEFAULT_WORK_SLOTS,
                DEFAULT_CHROME_SLOTS,
                Duration::ZERO,
            )),
            identity_cache,
            repo,
            sealing,
            proxies,
            data_dir,
        )
    }

    pub fn with_slots(
        runs: Arc<BrowserRunRegistry>,
        slots: Arc<SlotManager>,
        identity_cache: Arc<HeadlessIdentityCache>,
        repo: Arc<Mutex<KeeperRepository>>,
        sealing: SealingBox,
        proxies: Arc<ProxyManager>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            runs,
            slots,
            identity_cache,
            repo,
            sealing,
            proxies,
            data_dir,
            running_envs: Arc::new(Mutex::new(HashMap::new())),
            shutting_down: AtomicBool::new(false),
            profile_leases: ProfileLeaseRegistry::new(),
        }
    }

    /// 与 `ProfileManager` 共用同一个租约表：浏览器启动与缓存清理互斥。
    pub fn with_profile_leases(mut self, leases: Arc<ProfileLeaseRegistry>) -> Self {
        self.profile_leases = leases;
        self
    }

    /// 浏览器启动与 Profile 清理共用的租约表。删除整个 Profile 目录前应先经它取得独占。
    pub fn profile_leases(&self) -> &Arc<ProfileLeaseRegistry> {
        &self.profile_leases
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.identity_cache.begin_shutdown();
    }

    pub async fn drain_identity_probes(&self) {
        self.identity_cache.drain().await;
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub fn runs(&self) -> &Arc<BrowserRunRegistry> {
        &self.runs
    }

    pub fn running_environments_for(&self, account_id: &str) -> Vec<EnvironmentSnapshotDto> {
        self.running_envs
            .lock()
            .ok()
            .and_then(|map| {
                map.get(account_id)
                    .map(|items| items.iter().map(|(_, s)| s.clone()).collect())
            })
            .unwrap_or_default()
    }

    /// 为指定账号解析本次启动参数（含最新分组/代理出口、出口地区与环境快照）。
    pub async fn prepare_account_spec(
        &self,
        req: AccountLaunchRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<(AccountView, LaunchSpec), CoreError> {
        let AccountLaunchRequest {
            account_id,
            headless,
            purpose,
            effective_source,
            operation_id,
            override_proxy_url,
            proxy_bypass,
        } = req;
        if self.is_shutting_down() {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "应用正在退出，已取消启动 Chrome",
                false,
            ));
        }
        if let Some(reason) = self.runs.is_quarantined(account_id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("该账号上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }

        let (account, group, env_cfg) = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            let account = repo
                .get_account(account_id, &self.sealing)?
                .ok_or_else(|| CoreError::not_found("账号不存在"))?;
            let group = match account.group_id.as_deref() {
                Some(gid) => repo.get_group(gid)?,
                None => None,
            };
            let env_cfg = repo
                .get_account_environment(&account.id)?
                .unwrap_or_else(|| inherited_environment(&account.id));
            (account, group, env_cfg)
        };

        let user_data_dir = resolve_profile_dir(&self.data_dir, &account.profile_dir);
        std::fs::create_dir_all(&user_data_dir)
            .map_err(|e| CoreError::internal(format!("创建账号 Profile 目录失败：{e}")))?;

        let has_override_proxy = override_proxy_url.is_some();
        let proxy = match override_proxy_url {
            Some(url) => LaunchProxyOptions {
                server: Some(url),
                bypass: proxy_bypass,
                no_proxy_server: false,
            },
            None => {
                self.resolve_proxy_for_node(
                    account.proxy_id.as_deref(),
                    proxy_bypass,
                    "账号所属分组绑定的代理节点不可用（可能已停用或不在订阅中），请到分组管理里重新选择节点",
                    cancel,
                )
                .await?
            }
        };

        let region =
            resolve_account_region(&self.proxies, group.as_ref(), &env_cfg, has_override_proxy)
                .await;
        let snapshot = build_environment_snapshot(&account, &env_cfg, group.as_ref(), &region);

        let spec = LaunchSpec {
            account_id: account.id.clone(),
            operation_id,
            purpose: purpose.to_string(),
            effective_source,
            user_data_dir,
            headless,
            engine: BrowserEngine::Chrome,
            environment_mode: env_cfg.mode.clone(),
            locale: Some(snapshot.locale.clone()),
            timezone_id: snapshot.timezone_id.clone(),
            proxy,
            environment_snapshot: Some(snapshot),
            enable_network: false,
        };
        Ok((account, spec))
    }

    /// iCloud 登录与后台任务共用账号绑定的出口节点和独立 Profile。
    pub async fn prepare_icloud_spec(
        &self,
        resource_id: &str,
        profile: (&str, Option<PathBuf>),
        config: &crate::browser::icloud::IcloudStoredConfig,
        headless: bool,
        operation_id: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<LaunchSpec, CoreError> {
        if self.is_shutting_down() {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "应用正在退出，已取消启动 Chrome",
                false,
            ));
        }
        let resource_id = crate::browser::icloud::validate_icloud_resource_id(resource_id)?;
        if let Some(reason) = self.runs.is_quarantined(&resource_id) {
            return Err(CoreError::new(
                codes::PROFILE_IN_USE,
                format!("iCloud 上一次浏览器进程未能确认回收，已暂时隔离：{reason}"),
                true,
            ));
        }

        let (profile_rel, user_data_dir_override) = profile;
        let user_data_dir = match user_data_dir_override {
            Some(dir) => dir,
            None => resolve_icloud_profile_dir(&self.data_dir, profile_rel)?,
        };
        std::fs::create_dir_all(&user_data_dir)
            .map_err(|e| CoreError::internal(format!("创建 iCloud Profile 目录失败：{e}")))?;

        let proxy = match (config.proxy_id.as_deref(), config.network_mode.as_str()) {
            (Some(id), _) => {
                if id.trim().is_empty() {
                    return Err(CoreError::proxy_unavailable(
                        "iCloud 绑定的出口节点无效，请重新选择",
                    ));
                }
                self.resolve_proxy_for_node(
                    Some(id),
                    Vec::new(),
                    "iCloud 绑定的出口节点不可用，请启用节点或重新选择",
                    cancel,
                )
                .await?
            }
            // 不向 Chrome 指定代理或强制绕过代理，让系统网络配置（包括 PAC）生效。
            (None, "direct") => LaunchProxyOptions::default(),
            (None, "system") => {
                let net_cfg = {
                    let repo = self
                        .repo
                        .lock()
                        .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                    repo.read_proxy_store()?.network
                };
                let info = crate::network::resolve_system_proxy(&net_cfg);
                if let Some(server) = info.server {
                    LaunchProxyOptions {
                        server: Some(server),
                        bypass: Vec::new(),
                        no_proxy_server: false,
                    }
                } else if info.source == "pac" {
                    LaunchProxyOptions::default()
                } else {
                    return Err(CoreError::proxy_unavailable(
                        "系统代理未开启或地址无效，请开启系统代理或在网络设置中填写系统代理地址",
                    ));
                }
            }
            _ => {
                // inherit：沿用全局网络设置
                let store = {
                    let repo = self
                        .repo
                        .lock()
                        .map_err(|_| CoreError::internal("存储锁已损坏"))?;
                    repo.read_proxy_store()?
                };
                if store.network.mode == NetworkMode::System {
                    let info = crate::network::resolve_system_proxy(&store.network);
                    if let Some(server) = info.server {
                        LaunchProxyOptions {
                            server: Some(server),
                            bypass: Vec::new(),
                            no_proxy_server: false,
                        }
                    } else {
                        LaunchProxyOptions::default()
                    }
                } else {
                    self.resolve_proxy_for_node(
                        None,
                        Vec::new(),
                        "全局网络配置的代理节点不可用，请检查网络设置",
                        cancel,
                    )
                    .await?
                }
            }
        };

        Ok(LaunchSpec {
            account_id: resource_id,
            operation_id,
            purpose: "icloud".into(),
            effective_source: Some("manual".into()),
            user_data_dir,
            headless,
            engine: BrowserEngine::Chrome,
            environment_mode: "inherit".into(),
            locale: Some("zh-CN".into()),
            timezone_id: None,
            proxy,
            environment_snapshot: None,
            enable_network: true,
        })
    }

    /// 通用代理节点解析（账号、iCloud 与临时窗口共用）：节点不可用时绝不静默直连。
    pub async fn resolve_proxy_for_node(
        &self,
        selected_proxy_id: Option<&str>,
        proxy_bypass: Vec<String>,
        unavailable_message: &str,
        cancel: &CancellationToken,
    ) -> Result<LaunchProxyOptions, CoreError> {
        let store = {
            let repo = self
                .repo
                .lock()
                .map_err(|_| CoreError::internal("存储锁已损坏"))?;
            repo.read_proxy_store()?
        };
        let has_selected = selected_proxy_id.is_some_and(|s| !s.trim().is_empty());

        if has_selected || store.network.mode == NetworkMode::Relay {
            if let Some(pid) = selected_proxy_id.filter(|s| !s.trim().is_empty()) {
                if !store
                    .nodes
                    .iter()
                    .any(|n| n.id == pid && n.enabled && !n.missing)
                {
                    return Err(CoreError::proxy_unavailable(unavailable_message));
                }
                if let Some(conflict) = self.proxies.get_node_udp_conflict(pid, &store) {
                    return Err(CoreError::proxy_unavailable(conflict.message));
                }
            }
            self.proxies.ensure_running().await?;
            let server = self.proxies.proxy_for_node(selected_proxy_id)?;
            let Some(url) = server else {
                return Err(CoreError::proxy_unavailable(unavailable_message));
            };
            return Ok(LaunchProxyOptions {
                server: Some(url),
                bypass: proxy_bypass,
                no_proxy_server: false,
            });
        }

        if let Some(url) = self.proxies.proxy_for_node(None)? {
            return Ok(LaunchProxyOptions {
                server: Some(url),
                bypass: proxy_bypass,
                no_proxy_server: false,
            });
        }

        if store.network.mode == NetworkMode::Direct {
            if let Some((bypass_server, _)) = self
                .proxies
                .ensure_direct_bypass_proxy(Some(cancel))
                .await?
            {
                return Ok(LaunchProxyOptions {
                    server: Some(bypass_server),
                    bypass: Vec::new(),
                    no_proxy_server: false,
                });
            }
            return Ok(LaunchProxyOptions {
                server: None,
                bypass: Vec::new(),
                no_proxy_server: true,
            });
        }

        Ok(LaunchProxyOptions::default())
    }

    /// 启动 Headless 自动化浏览器（带 UA-CH 身份屏障与完整 `BrowserRun` 纳管）。
    pub async fn launch_automation(
        &self,
        spec: LaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<AutomationBrowserHandle, CoreError> {
        self.launch_automation_with_close_reason(spec, cancel)
            .await
            .map_err(|(err, _)| err)
    }

    /// 同 [`Self::launch_automation`]，但在初始化失败时附带该 `BrowserRun` 的 `close_reason`，
    /// 供调用方区分真实启动故障与启动期间的开窗抢占 / 用户主动关窗 / 停机。
    pub async fn launch_automation_with_close_reason(
        &self,
        spec: LaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<AutomationBrowserHandle, (CoreError, Option<String>)> {
        self.launch_automation_with_slot(spec, None, cancel).await
    }

    /// 启动自动化浏览器，支持复用后台队列预先取得的 `ChromeSlotGuard`；未预取时按有头=交互优先、无头=后台队列向 `SlotManager` 申请槽位并走错峰许可。
    pub async fn launch_automation_with_slot(
        &self,
        spec: LaunchSpec,
        pre_acquired_slot: Option<ChromeSlotGuard>,
        cancel: &CancellationToken,
    ) -> Result<AutomationBrowserHandle, (CoreError, Option<String>)> {
        if self.is_shutting_down() {
            return Err((
                CoreError::new(
                    codes::AGENT_DRAINING,
                    "应用正在退出，已取消启动 Chrome",
                    false,
                ),
                None,
            ));
        }
        if spec.engine != BrowserEngine::Chrome {
            return Err((
                CoreError::validation("自动化浏览器任务仅支持 Google Chrome"),
                None,
            ));
        }

        let chrome_slot = match pre_acquired_slot {
            Some(slot) => slot,
            None => self
                .slots
                .acquire_chrome_slot(!spec.headless, cancel, Some(spec.account_id.clone()))
                .await
                .map_err(|e| (e, None))?,
        };
        self.slots
            .await_launch_permit(cancel)
            .await
            .map_err(|e| (e, None))?;

        // 从写 Profile 起到运行登记为止占用租约，缓存清理在此期间不会进入该目录。
        let launch_claim = self
            .profile_leases
            .claim_launch(&spec.user_data_dir, cancel)
            .await
            .map_err(|e| (e, None))?;

        std::fs::create_dir_all(&spec.user_data_dir).map_err(|e| {
            (
                CoreError::internal(format!("创建 Profile 目录失败：{e}")),
                None,
            )
        })?;
        apply_webrtc_profile_policy(&spec.user_data_dir).map_err(|e| (e, None))?;

        let executable = find_browser_executable(BrowserEngine::Chrome).map_err(|e| (e, None))?;
        let identity = if spec.headless {
            Some(
                self.identity_cache
                    .get_or_probe(&executable, cancel)
                    .await
                    .map_err(|e| (e, None))?,
            )
        } else {
            None
        };

        if self.is_shutting_down() || cancel.is_cancelled() {
            return Err((CoreError::new(codes::CANCELLED, "操作已取消", false), None));
        }

        let (args, prev_port_file, debug_port_opt) = if let Some(ref id) = identity {
            let prev = read_previous_port_file(&spec.user_data_dir).ok().flatten();
            (build_headless_args(&spec, id), prev, None)
        } else {
            let port = reserve_local_debug_port().map_err(|e| (e, None))?;
            (build_interactive_args(&spec, port), None, Some(port))
        };
        let not_before = SystemTime::now();

        // 先登记再启动（将 ChromeSlotGuard 所有权移交 BrowserRunRegistry，直到进程树确认归零才释放）
        let registered = self.runs.register(RegisterRunInput {
            account_id: spec.account_id.clone(),
            operation_id: spec.operation_id.clone(),
            purpose: spec.purpose.clone(),
            effective_source: spec.effective_source.clone(),
            profile_path: Some(spec.user_data_dir.to_string_lossy().into_owned()),
            headless: spec.headless,
            engine: BrowserEngine::Chrome,
            chrome_slot: Some(chrome_slot),
        });
        drop(launch_claim);
        let run_id = registered.browser_run_id.clone();

        let mut req = LaunchRequest::new(&executable);
        req.arguments = args.into_iter().map(OsString::from).collect();
        req.hide_window = spec.headless;
        req.stdio = StdioMode::Null;

        let proc = match launch_process(req) {
            Ok(p) => p,
            Err(err) => {
                self.runs.forget_unstarted(&run_id, "launch-failed");
                return Err((err.into(), None));
            }
        };

        let debug_endpoint_hint = debug_port_opt.map(|p| format!("http://127.0.0.1:{p}"));
        let Some(proc_arc) = self.runs.attach_process(&run_id, proc, debug_endpoint_hint) else {
            let close_reason = self
                .runs
                .close(&run_id, "launch-init-failed")
                .await
                .and_then(|r| r.close_reason);
            return Err((CoreError::internal("登记浏览器进程失败"), close_reason));
        };

        let init_result = async {
            let ws_url = if let Some(debug_port) = debug_port_opt {
                wait_for_interactive_endpoint_via_arc(
                    debug_port,
                    &proc_arc,
                    INTERACTIVE_CDP_TIMEOUT,
                    cancel,
                )
                .await?
            } else {
                let proc_guard_check = Arc::clone(&proc_arc);
                wait_for_headless_endpoint_via_arc(
                    &spec.user_data_dir,
                    not_before,
                    prev_port_file.as_deref(),
                    &proc_guard_check,
                    DEVTOOLS_ENDPOINT_TIMEOUT,
                    cancel,
                )
                .await?
            };

            let client = CdpClient::connect(&ws_url, DEFAULT_CDP_CONNECT_TIMEOUT).await?;
            self.runs
                .mark_running(&run_id, client.clone(), Some(ws_url.clone()));

            let barrier = IdentityBarrier::install(
                &client,
                IdentityBarrierConfig {
                    identity,
                    timezone_id: spec.timezone_id.clone(),
                    locale: spec.locale.clone(),
                    strip_webdriver: spec.headless,
                    enable_network: spec.enable_network,
                },
                cancel,
            )
            .await?;

            // 找到初始页面 Target（若未出现则新建一个 about:blank）
            let page_target = if let Some(primary) = barrier.registry().find_primary_page() {
                primary
            } else {
                match barrier
                    .registry()
                    .wait_for_target("page", "", Duration::from_secs(5), cancel)
                    .await
                {
                    Ok(t) => t,
                    Err(_) => {
                        let _ = client
                            .send_cancellable(
                                "Target.createTarget",
                                json!({ "url": "about:blank" }),
                                None,
                                DEFAULT_CDP_COMMAND_TIMEOUT,
                                cancel,
                            )
                            .await?;
                        barrier
                            .registry()
                            .wait_for_target("page", "", Duration::from_secs(5), cancel)
                            .await?
                    }
                }
            };

            // Headless 模式下设置默认视口 1280x900；有头模式保持自然窗口尺寸
            if spec.headless {
                let _ = client
                    .send_cancellable(
                        "Emulation.setDeviceMetricsOverride",
                        json!({
                            "width": 1280,
                            "height": 900,
                            "deviceScaleFactor": 1,
                            "mobile": false,
                        }),
                        Some(&page_target.session_id),
                        Duration::from_secs(5),
                        cancel,
                    )
                    .await;
            }

            Ok::<_, CoreError>((
                ws_url,
                client,
                barrier,
                page_target.session_id,
                page_target.target_id,
            ))
        }
        .await;

        match init_result {
            Ok((ws_url, client, barrier, primary_session_id, primary_target_id)) => {
                if let Some(snap) = spec.environment_snapshot {
                    add_running_env(&self.running_envs, &spec.account_id, &run_id, snap);
                }
                Ok(AutomationBrowserHandle {
                    run_id,
                    account_id: spec.account_id,
                    ws_url,
                    client,
                    barrier,
                    primary_session_id,
                    primary_target_id,
                    environment_mode: spec.environment_mode,
                    locale: spec.locale,
                    timezone_id: spec.timezone_id,
                    runs: Arc::clone(&self.runs),
                    running_envs: Arc::clone(&self.running_envs),
                })
            }
            Err(err) => {
                let close_reason = self
                    .runs
                    .close(&run_id, "launch-init-failed")
                    .await
                    .and_then(|r| r.close_reason);
                Err((err, close_reason))
            }
        }
    }

    /// 启动有头交互式手动浏览器（仅 `Target.*` 轻量模式，用于“打开网页”和“临时窗口”）。
    pub async fn launch_manual(
        &self,
        spec: LaunchSpec,
        cancel: &CancellationToken,
    ) -> Result<ManualBrowserHandle, CoreError> {
        if self.is_shutting_down() {
            return Err(CoreError::new(
                codes::AGENT_DRAINING,
                "应用正在退出，已取消启动浏览器",
                false,
            ));
        }

        let chrome_slot = self
            .slots
            .acquire_chrome_slot(true, cancel, Some(spec.account_id.clone()))
            .await?;
        self.slots.await_launch_permit(cancel).await?;

        let launch_claim = self
            .profile_leases
            .claim_launch(&spec.user_data_dir, cancel)
            .await?;

        std::fs::create_dir_all(&spec.user_data_dir)
            .map_err(|e| CoreError::internal(format!("创建 Profile 目录失败：{e}")))?;
        apply_webrtc_profile_policy(&spec.user_data_dir)?;

        let executable = find_browser_executable(spec.engine)?;
        let debug_port = reserve_local_debug_port()?;
        let args = build_interactive_args(&spec, debug_port);

        if self.is_shutting_down() || cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
        }

        let registered = self.runs.register(RegisterRunInput {
            account_id: spec.account_id.clone(),
            operation_id: spec.operation_id.clone(),
            purpose: spec.purpose.clone(),
            effective_source: spec.effective_source.clone(),
            profile_path: Some(spec.user_data_dir.to_string_lossy().into_owned()),
            headless: false,
            engine: spec.engine,
            chrome_slot: Some(chrome_slot),
        });
        drop(launch_claim);
        let run_id = registered.browser_run_id.clone();

        let mut req = LaunchRequest::new(&executable);
        req.arguments = args.into_iter().map(OsString::from).collect();
        req.hide_window = false;
        req.stdio = StdioMode::Null;

        let proc = match launch_process(req) {
            Ok(p) => p,
            Err(err) => {
                self.runs.forget_unstarted(&run_id, "launch-failed");
                return Err(err.into());
            }
        };

        let proc_arc = self
            .runs
            .attach_process(
                &run_id,
                proc,
                Some(format!("http://127.0.0.1:{debug_port}")),
            )
            .ok_or_else(|| CoreError::internal("登记浏览器进程失败"))?;

        let init_result = async {
            let ws_url = wait_for_interactive_endpoint_via_arc(
                debug_port,
                &proc_arc,
                INTERACTIVE_CDP_TIMEOUT,
                cancel,
            )
            .await?;

            // 若账号/窗口使用 fixed 环境且配置了时区或语言覆盖，先经独立连接安装屏障
            let barrier_guard = if spec.environment_mode == "fixed"
                && (spec.timezone_id.is_some() || spec.locale.is_some())
            {
                let barrier_client =
                    CdpClient::connect(&ws_url, DEFAULT_CDP_CONNECT_TIMEOUT).await?;
                let barrier = IdentityBarrier::install(
                    &barrier_client,
                    IdentityBarrierConfig {
                        identity: None,
                        timezone_id: spec.timezone_id.clone(),
                        locale: spec.locale.clone(),
                        strip_webdriver: false,
                        enable_network: false,
                    },
                    cancel,
                )
                .await?;
                Some((barrier_client, barrier))
            } else {
                None
            };

            let client = CdpClient::connect(&ws_url, DEFAULT_CDP_CONNECT_TIMEOUT).await?;
            self.runs
                .mark_running(&run_id, client.clone(), Some(ws_url.clone()));

            let tz_for_manual = if barrier_guard.is_none() {
                spec.timezone_id.clone()
            } else {
                None
            };
            let manual = Arc::new(ManualBrowser::attach(client, tz_for_manual, cancel).await?);
            let primary_target_id = manual.ensure_primary_page(cancel).await?;

            Ok::<_, CoreError>((manual, primary_target_id, barrier_guard))
        }
        .await;

        match init_result {
            Ok((manual, primary_target_id, barrier_guard)) => {
                if let Some(snap) = spec.environment_snapshot {
                    add_running_env(&self.running_envs, &spec.account_id, &run_id, snap);
                }
                Ok(ManualBrowserHandle {
                    run_id,
                    account_id: spec.account_id,
                    manual,
                    primary_target_id,
                    _barrier_guard: barrier_guard,
                    runs: Arc::clone(&self.runs),
                    running_envs: Arc::clone(&self.running_envs),
                })
            }
            Err(err) => {
                let _ = self.runs.close(&run_id, "launch-init-failed").await;
                Err(err)
            }
        }
    }
}

pub fn build_headless_args(spec: &LaunchSpec, identity: &BrowserIdentity) -> Vec<String> {
    let mut args = vec![
        "--headless=new".to_string(),
        "--disable-blink-features=AutomationControlled".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--window-size=1280,900".to_string(),
        format!("--disk-cache-size={DISK_CACHE_SIZE}"),
        format!("--media-cache-size={MEDIA_CACHE_SIZE}"),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--remote-debugging-port=0".to_string(),
        format!("--user-data-dir={}", spec.user_data_dir.display()),
        format!("--user-agent={}", identity.user_agent),
    ];

    let locale = spec
        .locale
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_BROWSER_LOCALE);
    args.push(format!("--lang={locale}"));
    args.push(format!("--accept-lang={locale}"));

    append_proxy_args(&mut args, &spec.proxy);
    args.push("about:blank".to_string());
    args
}

/// 交互式窗口允许列表（与 `src/browser.js:buildInteractiveChromeArgs` 严格对齐）。
pub fn build_interactive_args(spec: &LaunchSpec, debug_port: u16) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", spec.user_data_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--start-maximized".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        format!("--remote-debugging-port={debug_port}"),
        format!("--disk-cache-size={DISK_CACHE_SIZE}"),
        format!("--media-cache-size={MEDIA_CACHE_SIZE}"),
    ];

    if let Some(locale) = spec
        .locale
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        args.push(format!("--lang={locale}"));
        args.push(format!("--accept-lang={locale}"));
    }

    append_proxy_args(&mut args, &spec.proxy);
    args.push("about:blank".to_string());
    args
}

fn append_proxy_args(args: &mut Vec<String>, proxy: &LaunchProxyOptions) {
    if let Some(ref server) = proxy.server {
        args.push(format!("--proxy-server={server}"));
        let bypass: Vec<&str> = proxy
            .bypass
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !bypass.is_empty() {
            args.push(format!("--proxy-bypass-list={}", bypass.join(";")));
        }
    } else if proxy.no_proxy_server {
        args.push("--no-proxy-server".to_string());
    }
}

pub fn resolve_profile_dir(data_dir: &Path, profile_dir: &str) -> PathBuf {
    let candidate = PathBuf::from(profile_dir);
    if candidate.is_absolute() {
        candidate
    } else {
        data_dir.join(candidate)
    }
}

async fn resolve_account_region(
    proxies: &ProxyManager,
    group: Option<&crate::dto::GroupDto>,
    env_cfg: &EnvironmentConfigurationDto,
    is_override_proxy: bool,
) -> LaunchRegion {
    if env_cfg.mode == "fixed" {
        return LaunchRegion::default();
    }
    if is_override_proxy {
        return preview_group_region(group).region;
    }
    match group {
        Some(g) => proxies.resolve_region_for_group(g).await,
        None => LaunchRegion::default(),
    }
}

async fn wait_for_headless_endpoint_via_arc(
    user_data_dir: &Path,
    not_before: SystemTime,
    previous_content: Option<&str>,
    proc_arc: &Arc<Mutex<Option<crate::process::ManagedProcess>>>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    // 直接复用 endpoint.rs 的轮询逻辑，同时在每次轮询检查 ManagedProcess 状态。
    let deadline = std::time::Instant::now() + timeout;
    let fallback_at = std::time::Instant::now() + Duration::from_secs(3);
    let port_file = user_data_dir.join("DevToolsActivePort");
    let mut last_process_check = std::time::Instant::now();

    while std::time::Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
        }

        if let Ok(meta) = std::fs::metadata(&port_file) {
            let mtime_ok = meta
                .modified()
                .ok()
                .is_none_or(|m| m + Duration::from_secs(1) >= not_before);
            if mtime_ok {
                if let Ok(content) = std::fs::read_to_string(&port_file) {
                    if previous_content != Some(content.as_str()) {
                        if let Some(ws_url) = crate::cdp::parse_devtools_active_port(&content) {
                            return Ok(ws_url);
                        }
                    }
                }
            }
        }

        if last_process_check.elapsed() >= Duration::from_secs(1) {
            last_process_check = std::time::Instant::now();
            let (exited, candidate_ports) = {
                let guard = proc_arc.lock().ok();
                match guard.as_deref().and_then(Option::as_ref) {
                    Some(p) => {
                        let exit = p.try_exit_code();
                        let ports = if exit.is_none() && std::time::Instant::now() >= fallback_at {
                            p.loopback_listener_ports()
                        } else {
                            Vec::new()
                        };
                        (exit, ports)
                    }
                    None => (Some(1), Vec::new()),
                }
            };
            if let Some(code) = exited {
                return Err(CoreError::internal(format!(
                    "Chrome 在写出 DevToolsActivePort 前已退出（exit={code}）"
                )));
            }
            for port in candidate_ports {
                if let Ok(ws_url) = crate::cdp::resolve_ws_endpoint(
                    &format!("http://127.0.0.1:{port}"),
                    Duration::from_millis(750),
                )
                .await
                {
                    let still_owned = proc_arc
                        .lock()
                        .ok()
                        .and_then(|g| {
                            g.as_ref()
                                .map(|p| p.loopback_listener_ports().contains(&port))
                        })
                        .unwrap_or(false);
                    if still_owned {
                        return Ok(ws_url);
                    }
                }
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = cancel.cancelled() => return Err(CoreError::new(codes::CANCELLED, "操作已取消", false)),
        }
    }

    Err(CoreError::new(
        codes::TIMEOUT,
        format!(
            "等待 Headless Chrome DevToolsActivePort 超时（{}）",
            port_file.display()
        ),
        true,
    ))
}

async fn wait_for_interactive_endpoint_via_arc(
    port: u16,
    proc_arc: &Arc<Mutex<Option<crate::process::ManagedProcess>>>,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let deadline = std::time::Instant::now() + timeout;
    let http_url = format!("http://127.0.0.1:{port}");
    let mut last_err = String::from("unknown");

    while std::time::Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err(CoreError::new(codes::CANCELLED, "操作已取消", false));
        }
        let exit_code = proc_arc
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|p| p.try_exit_code()));
        if let Some(code) = exit_code {
            return Err(CoreError::internal(format!(
                "浏览器在调试端口就绪前已退出（exit={code}）"
            )));
        }
        match crate::cdp::resolve_ws_endpoint(&http_url, Duration::from_millis(750)).await {
            Ok(ws_url) => return Ok(ws_url),
            Err(err) => last_err = err.to_string(),
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            _ = cancel.cancelled() => return Err(CoreError::new(codes::CANCELLED, "操作已取消", false)),
        }
    }
    Err(CoreError::new(
        codes::TIMEOUT,
        format!("等待交互式浏览器本地调试端口超时：{last_err}"),
        true,
    ))
}

fn add_running_env(
    map: &RunningEnvMap,
    account_id: &str,
    run_id: &str,
    snapshot: EnvironmentSnapshotDto,
) {
    if let Ok(mut guard) = map.lock() {
        guard
            .entry(account_id.to_string())
            .or_default()
            .push((run_id.to_string(), snapshot));
    }
}

fn remove_running_env(map: &RunningEnvMap, account_id: &str, run_id: &str) {
    if let Ok(mut guard) = map.lock() {
        if let Some(list) = guard.get_mut(account_id) {
            list.retain(|(id, _)| id != run_id);
            if list.is_empty() {
                guard.remove(account_id);
            }
        }
    }
}

fn resolve_icloud_profile_dir(data_dir: &Path, profile_rel: &str) -> Result<PathBuf, CoreError> {
    let normalized = crate::browser::icloud::validate_icloud_profile_rel(profile_rel)?;
    let mut dir = data_dir.to_path_buf();
    for seg in normalized.split('/') {
        dir.push(seg);
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::icloud::validate_icloud_resource_id;

    #[test]
    fn resolve_icloud_profile_dir_rejects_traversal_and_joins_segments() {
        let base = PathBuf::from("data_root");
        assert_eq!(
            resolve_icloud_profile_dir(&base, "icloud-profiles/primary").unwrap(),
            base.join("icloud-profiles").join("primary")
        );
        assert_eq!(
            resolve_icloud_profile_dir(&base, "icloud-profiles\\icloud_us").unwrap(),
            base.join("icloud-profiles").join("icloud_us")
        );
        for bad in [
            "",
            "   ",
            "/abs",
            "\\abs",
            "C:\\abs",
            "../escape",
            "profiles/acc_1",
            "icloud-profiles",
            "icloud-profiles/",
            "icloud-profiles/.",
            "icloud-profiles/..",
            "icloud-profiles/.. ",
            "icloud-profiles/foo.",
            "icloud-profiles/a/b",
            "icloud-profiles/CON",
            "icloud-profiles/nul.txt",
            " icloud-profiles/primary ",
        ] {
            assert!(
                resolve_icloud_profile_dir(&base, bad).is_err(),
                "expected error for {bad:?}"
            );
        }

        assert_eq!(
            validate_icloud_resource_id("icloud_primary").unwrap(),
            "icloud_primary"
        );
        assert_eq!(
            validate_icloud_resource_id("icloud_us-1").unwrap(),
            "icloud_us-1"
        );
        for bad_id in [
            "",
            " ",
            "icloud_",
            " icloud_a",
            "acc_1",
            "tmp_1",
            "icloud_a/b",
        ] {
            assert!(
                validate_icloud_resource_id(bad_id).is_err(),
                "expected error for {bad_id:?}"
            );
        }
    }
}
