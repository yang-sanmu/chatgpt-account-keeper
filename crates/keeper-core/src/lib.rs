//! `keeper-core`：单进程架构的纯 Rust 业务与存储核心（无 Tauri 依赖）。

pub mod browser;
pub mod cdp;
pub mod dto;
pub mod error;
pub mod events;
pub mod mail;
pub mod network;
pub mod paths;
pub mod process;
pub mod storage;

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browser::{
    build_environment_snapshot, check_selectors_for_account, inherited_environment,
    inspect_accounts_batch, is_environment_pending, read_account_status_dto,
    refresh_account_status, relogin_accounts_batch, run_account_once, validate_fixed_environment,
    AccountLockRegistry, BrowserLauncher, BrowserRunRegistry, IcloudEndpointConfig, IcloudManager,
    IcloudManagerOptions, InspectAccountContext, LoginManager, LoginOptions, OpenPageManager,
    RunAccountContext, SelectorCheckReport, StartedLoginTask, TemporaryWindowManager,
};
use cdp::HeadlessIdentityCache;
use dto::{
    AccountCheckFailureDto, AccountCheckResultDto, AccountCredentialsInput, AccountPatch,
    AccountStatusPatchEventDto, AccountStatusResultDto, AccountTokensResultDto, AccountView,
    AppSettingsDto, AppSettingsPatch, BrowserRunCloseResultDto, BrowserRunListResultDto,
    ConversationSetDto, ConversationSetInput, CoreBootstrapDto, CreateAccountInput,
    CreateGroupInput, EnvironmentResetInput, EnvironmentStateResultDto, EnvironmentUpdateInput,
    GroupDto, GroupPatch, HistoryAccountDto, HistoryEntryDto, JsonValue, LoginTaskDto,
    MailSettingsDto, MailSettingsPatch, MailTestInput, OpenPageEntryDto, OpenPageResultDto,
    OperationDto, RemoveAccountResult, RemoveGroupResult,
};
use error::CoreError;
use events::CoreEvent;
use mail::{
    test_imap_connection, ImapConfig, MailTestResultDto, PlanClient, PromoCheckOutcome,
    SharedInboxRegistry,
};
use network::geo::preview_group_region;
use network::ProxyManager;
use paths::AppPaths;
use storage::repository::{KeeperRepository, OpenOptions};
use storage::sealing::{
    clear_database_secrets_in_conn, load_or_init_master_key, MasterKey, SealingBox, StagedMasterKey,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// 组更新/删除的返回结果（含需同步刷新的成员账号视图）。
#[derive(Debug, Clone)]
pub struct GroupUpdateOutcome {
    pub group: GroupDto,
    pub affected_accounts: Vec<AccountView>,
}

#[derive(Debug, Clone)]
pub struct GroupRemoveOutcome {
    pub result: RemoveGroupResult,
    pub affected_accounts: Vec<AccountView>,
}

/// 单进程宿主核心入口。
pub struct KeeperCore {
    instance_id: String,
    revision: AtomicU32,
    paths: AppPaths,
    resource_root: PathBuf,
    sealing: SealingBox,
    repo: Arc<Mutex<KeeperRepository>>,
    events_tx: broadcast::Sender<CoreEvent>,
    proxies: Arc<ProxyManager>,
    inbox_registry: SharedInboxRegistry,
    browser_runs: Arc<BrowserRunRegistry>,
    account_locks: Arc<AccountLockRegistry>,
    browser_launcher: Arc<BrowserLauncher>,
    open_pages: Arc<OpenPageManager>,
    login: Arc<LoginManager>,
    icloud: Arc<IcloudManager>,
    temporary_windows: Arc<TemporaryWindowManager>,
    shutdown_cancel: CancellationToken,
    account_query_cancel: Mutex<Option<CancellationToken>>,
}

impl KeeperCore {
    /// 按四目录根打开核心：先 fail-closed 校验/加载共享配置根 `ipc.key`，再打开并迁移 `keeper.db`，
    /// 最后将上次残留的非终态 `operations` 收口为 `cancelled`。
    pub fn open(paths: &AppPaths, app_version: Option<String>) -> Result<Self, CoreError> {
        Self::open_with_resource_root(paths, None, app_version)
    }

    pub fn open_with_resource_root(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        let master_key = load_or_init_master_key(&paths.ipc_key_file, &paths.database_file)?;
        Self::open_with_master_key(paths, resource_root, master_key, app_version)
    }

    /// 经用户明确二次确认后：先验证数据库版本、迁移账本与完整性（不兼容库原样保留密钥与密文），
    /// 再提交清空 4 类密文列的事务，最后原子发布新 `ipc.key` 并打开核心。
    pub fn reset_key_and_open(
        paths: &AppPaths,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        Self::reset_key_and_open_with_resource_root(paths, None, app_version)
    }

    pub fn reset_key_and_open_with_resource_root(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        let options = OpenOptions {
            database_file: paths.database_file.clone(),
            backup_directory: Some(paths.backups_directory.clone()),
            backup_retention: 3,
            app_version: app_version.clone(),
        };
        let staged = StagedMasterKey::stage(&paths.ipc_key_file)?;
        if paths.database_file.exists() {
            let mut repo = KeeperRepository::open(&options)?;
            clear_database_secrets_in_conn(repo.connection_mut())?;
            let master_key = staged.publish()?;
            repo.cancel_unfinished_operations("应用重启，任务已中断")?;
            Ok(Self::from_parts(paths, resource_root, master_key, repo))
        } else {
            let master_key = staged.publish()?;
            Self::open_with_master_key(paths, resource_root, master_key, app_version)
        }
    }

    fn open_with_master_key(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        master_key: MasterKey,
        app_version: Option<String>,
    ) -> Result<Self, CoreError> {
        let options = OpenOptions {
            database_file: paths.database_file.clone(),
            backup_directory: Some(paths.backups_directory.clone()),
            backup_retention: 3,
            app_version,
        };
        let repo = KeeperRepository::open(&options)?;
        repo.cancel_unfinished_operations("应用重启，任务已中断")?;
        Ok(Self::from_parts(paths, resource_root, master_key, repo))
    }

    fn from_parts(
        paths: &AppPaths,
        resource_root: Option<PathBuf>,
        master_key: MasterKey,
        repo: KeeperRepository,
    ) -> Self {
        let repo = Arc::new(Mutex::new(repo));
        let sealing = SealingBox::from_master_key(&master_key);
        let (events_tx, _) = broadcast::channel(512);
        let resolved_resource_root = resource_root.unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(PathBuf::from))
                .unwrap_or_else(|| paths.data_directory.clone())
        });
        let proxies = Arc::new(ProxyManager::new(
            Arc::clone(&repo),
            paths.data_directory.clone(),
            paths.cache_directory.clone(),
            resolved_resource_root.clone(),
        ));
        let browser_runs = Arc::new(BrowserRunRegistry::new(events_tx.clone()));
        let identity_cache = Arc::new(HeadlessIdentityCache::default());
        let account_locks = Arc::new(AccountLockRegistry::new());
        let browser_launcher = Arc::new(BrowserLauncher::new(
            Arc::clone(&browser_runs),
            Arc::clone(&identity_cache),
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&proxies),
            paths.data_directory.clone(),
        ));
        let open_pages = Arc::new(OpenPageManager::new(
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&account_locks),
            Arc::clone(&browser_runs),
            Arc::clone(&browser_launcher),
            events_tx.clone(),
            paths.data_directory.clone(),
            resolved_resource_root.clone(),
        ));
        let login = Arc::new(LoginManager::new(
            Arc::clone(&repo),
            sealing.clone(),
            Arc::clone(&account_locks),
            Arc::clone(&browser_launcher),
            Arc::clone(&open_pages),
            events_tx.clone(),
            paths.data_directory.clone(),
            resolved_resource_root.clone(),
        ));
        let icloud = IcloudManager::new(IcloudManagerOptions {
            repo: Arc::clone(&repo),
            browser_runs: Arc::clone(&browser_runs),
            launcher: Arc::clone(&browser_launcher),
            events_tx: events_tx.clone(),
            data_dir: paths.data_directory.clone(),
            endpoints: IcloudEndpointConfig::default(),
            clock: None,
            browser_factory: None,
        });
        let temporary_windows = Arc::new(TemporaryWindowManager::new(
            Arc::clone(&repo),
            Arc::clone(&proxies),
            Arc::clone(&browser_runs),
            Arc::clone(&browser_launcher),
            events_tx.clone(),
            paths.data_directory.clone(),
        ));
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            revision: AtomicU32::new(1),
            paths: paths.clone(),
            resource_root: resolved_resource_root,
            sealing,
            repo,
            events_tx,
            proxies,
            inbox_registry: SharedInboxRegistry::new(),
            browser_runs,
            account_locks,
            browser_launcher,
            open_pages,
            login,
            icloud,
            temporary_windows,
            shutdown_cancel: CancellationToken::new(),
            account_query_cancel: Mutex::new(None),
        }
    }

    pub fn proxies(&self) -> &ProxyManager {
        &self.proxies
    }

    pub fn inbox_registry(&self) -> &SharedInboxRegistry {
        &self.inbox_registry
    }

    pub fn browser_runs(&self) -> &Arc<BrowserRunRegistry> {
        &self.browser_runs
    }

    pub fn account_locks(&self) -> &Arc<AccountLockRegistry> {
        &self.account_locks
    }

    pub fn open_pages(&self) -> &Arc<OpenPageManager> {
        &self.open_pages
    }

    pub fn login(&self) -> &Arc<LoginManager> {
        &self.login
    }

    pub fn icloud(&self) -> &Arc<IcloudManager> {
        &self.icloud
    }

    pub fn browser_launcher(&self) -> &Arc<BrowserLauncher> {
        &self.browser_launcher
    }

    pub fn start_background_services(&self) {
        self.icloud.start_scheduler();
    }

    pub fn temporary_windows(&self) -> &Arc<TemporaryWindowManager> {
        &self.temporary_windows
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CoreEvent> {
        self.events_tx.subscribe()
    }

    pub fn emit_event(&self, name: &'static str, payload: serde_json::Value) {
        let _ = self.events_tx.send(CoreEvent::new(name, payload));
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn next_revision(&self) -> u32 {
        self.revision.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn lock_repo(&self) -> Result<std::sync::MutexGuard<'_, KeeperRepository>, CoreError> {
        self.repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏，请重启应用"))
    }

    /// 生成全量启动快照。
    pub fn bootstrap(&self) -> Result<CoreBootstrapDto, CoreError> {
        let proxies = self.proxies.get_state()?;
        let open_pages = self.open_pages.list_open_pages();
        let temporary_windows = self.temporary_windows.list()?;
        let temporary_windows_trash = self.temporary_windows.list_trash()?;
        let temporary_window_homepage_presets = self.temporary_windows.list_homepage_presets()?;
        let icloud = Some(self.icloud.state());

        let repo = self.lock_repo()?;
        let mut accounts = repo.list_accounts(&self.sealing)?;
        for account in &mut accounts {
            account.page_open = open_pages.contains_key(&account.id);
        }
        let raw_statuses = repo.list_all_account_statuses()?;
        let mut statuses = BTreeMap::new();
        for (id, rec) in raw_statuses {
            if let Ok(val) = serde_json::to_value(&rec) {
                if let Ok(jv) = serde_json::from_value::<JsonValue>(val) {
                    statuses.insert(id, jv);
                }
            }
        }
        let groups = repo.list_groups()?;
        let conversations = repo.list_conversations()?;
        let history_accounts = repo.list_history_accounts()?;
        let settings = repo.get_settings()?;
        let scheduler = repo.read_scheduler_summary()?;
        let (operations, active_operations) = repo.list_bootstrap_operations()?;

        Ok(CoreBootstrapDto {
            instance_id: self.instance_id.clone(),
            revision: self.revision.load(Ordering::Relaxed),
            accounts,
            statuses,
            open_pages,
            temporary_windows,
            temporary_windows_trash,
            temporary_window_homepage_presets,
            icloud,
            groups,
            proxies,
            conversations,
            scheduler,
            settings,
            operations,
            active_operations,
            history_accounts,
            draining: self.browser_launcher.is_shutting_down(),
        })
    }

    // -------------------------------------------------------------------------
    // 账号 CRUD
    // -------------------------------------------------------------------------

    fn with_page_open(&self, mut view: AccountView) -> AccountView {
        view.page_open = self.open_pages.is_page_open(&view.id);
        view
    }

    pub fn list_accounts(&self) -> Result<Vec<AccountView>, CoreError> {
        let repo = self.lock_repo()?;
        let accounts = repo
            .list_accounts(&self.sealing)?
            .into_iter()
            .map(|a| self.with_page_open(a))
            .collect();
        Ok(accounts)
    }

    pub fn create_account(&self, input: &CreateAccountInput) -> Result<AccountView, CoreError> {
        let mut repo = self.lock_repo()?;
        let account = self.with_page_open(repo.create_account(input, &self.sealing)?);
        self.next_revision();
        Ok(account)
    }

    pub fn update_account(&self, id: &str, patch: &AccountPatch) -> Result<AccountView, CoreError> {
        let repo = self.lock_repo()?;
        let account = self.with_page_open(repo.update_account(id, patch, &self.sealing)?);
        self.next_revision();
        Ok(account)
    }

    pub fn remove_account(&self, id: &str) -> Result<RemoveAccountResult, CoreError> {
        let repo = self.lock_repo()?;
        repo.remove_account(id)?;
        self.next_revision();
        Ok(RemoveAccountResult { ok: true })
    }

    // -------------------------------------------------------------------------
    // 分组 CRUD
    // -------------------------------------------------------------------------

    pub fn list_groups(&self) -> Result<Vec<GroupDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_groups()
    }

    pub fn create_group(&self, input: &CreateGroupInput) -> Result<GroupDto, CoreError> {
        let repo = self.lock_repo()?;
        let group = repo.create_group(input)?;
        self.next_revision();
        Ok(group)
    }

    pub fn get_group(&self, id: &str) -> Result<Option<GroupDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.get_group(id)
    }

    pub fn update_group(
        &self,
        id: &str,
        patch: &GroupPatch,
    ) -> Result<GroupUpdateOutcome, CoreError> {
        let repo = self.lock_repo()?;
        let group = repo.update_group(id, patch)?;
        let member_ids = repo.list_account_ids_in_group(&group.id)?;
        let mut affected_accounts = Vec::with_capacity(member_ids.len());
        for account_id in member_ids {
            if let Some(view) = repo.get_account(&account_id, &self.sealing)? {
                affected_accounts.push(self.with_page_open(view));
            }
        }
        self.next_revision();
        Ok(GroupUpdateOutcome {
            group,
            affected_accounts,
        })
    }

    pub fn remove_group(&self, id: &str) -> Result<GroupRemoveOutcome, CoreError> {
        let repo = self.lock_repo()?;
        let affected_ids = repo.remove_group(id)?;
        let mut affected_accounts = Vec::with_capacity(affected_ids.len());
        for account_id in affected_ids {
            if let Some(view) = repo.get_account(&account_id, &self.sealing)? {
                affected_accounts.push(self.with_page_open(view));
            }
        }
        self.next_revision();
        Ok(GroupRemoveOutcome {
            result: RemoveGroupResult { ok: true },
            affected_accounts,
        })
    }

    // -------------------------------------------------------------------------
    // 设置读写
    // -------------------------------------------------------------------------

    pub fn get_settings(&self) -> Result<AppSettingsDto, CoreError> {
        let repo = self.lock_repo()?;
        repo.get_settings()
    }

    pub fn update_settings(&self, patch: &AppSettingsPatch) -> Result<AppSettingsDto, CoreError> {
        let repo = self.lock_repo()?;
        let settings = repo.update_settings(patch)?;
        self.next_revision();
        Ok(settings)
    }

    // -------------------------------------------------------------------------
    // P2 接码邮箱、账号登录凭据、accessToken 与套餐/优惠批量查询
    // -------------------------------------------------------------------------

    pub fn get_mail_settings(&self) -> Result<MailSettingsDto, CoreError> {
        let repo = self.lock_repo()?;
        repo.get_mail_settings(&self.sealing)
    }

    pub fn update_mail_settings(
        &self,
        patch: &MailSettingsPatch,
    ) -> Result<MailSettingsDto, CoreError> {
        let repo = self.lock_repo()?;
        let updated = repo.update_mail_settings(&self.sealing, patch)?;
        self.next_revision();
        Ok(updated)
    }

    pub async fn test_mail_connection(
        &self,
        input: &MailTestInput,
    ) -> Result<MailTestResultDto, CoreError> {
        let saved = {
            let repo = self.lock_repo()?;
            repo.get_imap_secret_config(&self.sealing)?
        };
        let host = input
            .imap_host
            .as_deref()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| saved.as_ref().map(|s| s.host.clone()).unwrap_or_default());
        let port = input
            .imap_port
            .unwrap_or_else(|| saved.as_ref().map(|s| s.port).unwrap_or(993));
        let tls = input
            .imap_tls
            .unwrap_or_else(|| saved.as_ref().map(|s| s.tls).unwrap_or(true));
        let user = input
            .imap_user
            .as_deref()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| saved.as_ref().map(|s| s.user.clone()).unwrap_or_default());
        let password = match input.imap_password.as_deref().filter(|s| !s.is_empty()) {
            Some(explicit) => explicit.to_string(),
            None => match saved.as_ref() {
                Some(s) if user.is_empty() || user.eq_ignore_ascii_case(s.user.as_str()) => {
                    s.password.clone()
                }
                _ => String::new(),
            },
        };
        Ok(test_imap_connection(&ImapConfig {
            host,
            port,
            tls,
            user,
            password,
        })
        .await)
    }

    pub fn set_account_credentials(
        &self,
        input: &AccountCredentialsInput,
    ) -> Result<AccountView, CoreError> {
        let repo = self.lock_repo()?;
        let updated = self.with_page_open(repo.set_account_credentials_full(&self.sealing, input)?);
        self.next_revision();
        Ok(updated)
    }

    pub fn read_access_tokens(&self, ids: &[String]) -> Result<AccountTokensResultDto, CoreError> {
        let unique = normalize_account_ids(ids)?;
        if unique.len() > 100 {
            return Err(CoreError::validation("单次读取最多支持 100 个账号"));
        }
        let repo = self.lock_repo()?;
        let mut tokens = Vec::new();
        for id in &unique {
            if let Some((_, token)) = repo.get_access_token_with_sealed(&self.sealing, id)? {
                tokens.push(token);
            }
        }
        Ok(AccountTokensResultDto { tokens })
    }

    pub fn save_operation(&self, op: &OperationDto) -> Result<(), CoreError> {
        let repo = self.lock_repo()?;
        repo.save_operation(op)
    }

    /// 校验并预订账号套餐/优惠批量查询槽位（同一时刻只允许一个查询任务运行）。
    pub fn begin_account_query(
        &self,
        ids: &[String],
        proxy_id: &str,
        promo_only: bool,
        single: bool,
    ) -> Result<(Vec<String>, CancellationToken), CoreError> {
        let unique_ids = normalize_account_ids(ids)?;
        let proxy_id = proxy_id.trim();
        if proxy_id.is_empty() {
            return Err(CoreError::validation("请选择有效的查询节点"));
        }
        if !promo_only && single && unique_ids.len() != 1 {
            return Err(CoreError::validation("单账号查询只能选择一个账号"));
        }
        // 前置校验节点存在且启用
        {
            let repo = self.lock_repo()?;
            let store = repo.read_proxy_store()?;
            let node = store
                .nodes
                .iter()
                .find(|n| n.id == proxy_id)
                .ok_or_else(|| CoreError::validation("所选查询节点不存在"))?;
            if !node.enabled || node.missing {
                return Err(CoreError::proxy_unavailable(
                    "所选查询节点不可用，请重新选择",
                ));
            }
        }
        let mut guard = self
            .account_query_cancel
            .lock()
            .map_err(|_| CoreError::internal("查询锁已损坏"))?;
        if guard.is_some() {
            return Err(CoreError::new(
                error::codes::RESOURCE_BUSY,
                "已有账号查询在执行，请等待完成",
                true,
            ));
        }
        let token = CancellationToken::new();
        *guard = Some(token.clone());
        Ok((unique_ids, token))
    }

    /// 释放当前账号查询槽位。
    pub fn finish_account_query(&self) {
        if let Ok(mut guard) = self.account_query_cancel.lock() {
            *guard = None;
        }
    }

    /// 执行批量/单账号套餐或优惠资格查询（通过临时 `mihomo` 节点隧道 + `reqwest` 客户端）。
    pub async fn execute_account_query<FProgress, FStatus>(
        &self,
        ids: &[String],
        proxy_id: &str,
        promo_only: bool,
        cancel: CancellationToken,
        on_progress: FProgress,
        on_status: FStatus,
    ) -> Result<AccountCheckResultDto, CoreError>
    where
        FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
        FStatus: Fn(AccountStatusPatchEventDto) + Send + Sync,
    {
        let subject = if promo_only { "优惠" } else { "套餐" };
        let total = ids.len() as u32;
        let state = Arc::new(Mutex::new(QueryBatchState::new(ids)));
        let on_progress = Arc::new(on_progress);
        let on_status = Arc::new(on_status);

        // 先筛除已删除或缺 accessToken 的账号
        let mut candidates = Vec::new();
        for id in ids {
            let check = {
                let repo = self.lock_repo()?;
                let exists = repo.get_account(id, &self.sealing)?.is_some();
                if !exists {
                    Err("账号已删除".to_string())
                } else if repo
                    .get_access_token_with_sealed(&self.sealing, id)?
                    .is_none()
                {
                    Err("缺少 accessToken，请先巡检".to_string())
                } else {
                    Ok(())
                }
            };
            match check {
                Ok(()) => candidates.push(id.clone()),
                Err(detail) => {
                    let (done, succ, fail) = state.lock().unwrap().report(id, Some(detail), None);
                    on_progress(done, total, succ, fail);
                }
            }
        }

        if !candidates.is_empty() {
            let query_res = self
                .proxies
                .with_plan_proxy(proxy_id, Some(&cancel), |proxy_url| {
                    let candidates = candidates.clone();
                    let cancel_inner = cancel.clone();
                    let state_inner = Arc::clone(&state);
                    let on_progress_inner = Arc::clone(&on_progress);
                    let on_status_inner = Arc::clone(&on_status);
                    async move {
                        let client = Arc::new(PlanClient::new(&proxy_url)?);
                        let cursor = Arc::new(AtomicUsize::new(0));
                        let worker_count = candidates.len().min(2);
                        let mut workers = Vec::with_capacity(worker_count);
                        for _ in 0..worker_count {
                            let client = Arc::clone(&client);
                            let candidates = candidates.clone();
                            let cursor = Arc::clone(&cursor);
                            let cancel_w = cancel_inner.clone();
                            let state_w = Arc::clone(&state_inner);
                            let on_progress_w = Arc::clone(&on_progress_inner);
                            let on_status_w = Arc::clone(&on_status_inner);
                            workers.push(async move {
                                loop {
                                    if cancel_w.is_cancelled() {
                                        return Err(CoreError::internal("操作已取消"));
                                    }
                                    let idx = cursor.fetch_add(1, Ordering::SeqCst);
                                    if idx >= candidates.len() {
                                        break;
                                    }
                                    let id = &candidates[idx];
                                    let cred = {
                                        let repo = self.lock_repo()?;
                                        repo.get_access_token_with_sealed(&self.sealing, id)?
                                    };
                                    let (detail, eligibility) = match cred {
                                        None => (
                                            Some(
                                                "账号或 accessToken 已变更，请重新巡检".to_string(),
                                            ),
                                            None,
                                        ),
                                        Some((sealed, token)) => {
                                            match client
                                                .check(&token, promo_only, Some(&cancel_w))
                                                .await
                                            {
                                                Err(e) if cancel_w.is_cancelled() => return Err(e),
                                                Err(_) => (
                                                    Some(format!("{subject}查询或保存结果失败")),
                                                    None,
                                                ),
                                                Ok(outcome) => {
                                                    if cancel_w.is_cancelled() {
                                                        return Err(CoreError::internal(
                                                            "操作已取消",
                                                        ));
                                                    }
                                                    self.persist_query_outcome(
                                                        id,
                                                        &sealed,
                                                        promo_only,
                                                        outcome,
                                                        &*on_status_w,
                                                    )?
                                                }
                                            }
                                        }
                                    };
                                    let (done, succ, fail) =
                                        state_w.lock().unwrap().report(id, detail, eligibility);
                                    on_progress_w(done, total, succ, fail);

                                    if cursor.load(Ordering::SeqCst) < candidates.len() {
                                        tokio::select! {
                                            _ = tokio::time::sleep(Duration::from_millis(400)) => {}
                                            _ = cancel_w.cancelled() => {
                                                return Err(CoreError::internal("操作已取消"));
                                            }
                                        }
                                    }
                                }
                                Ok::<(), CoreError>(())
                            });
                        }
                        futures_util::future::try_join_all(workers).await?;
                        Ok(())
                    }
                })
                .await;

            if let Err(err) = query_res {
                if cancel.is_cancelled() {
                    return Err(CoreError::internal("应用正在退出，查询已中断"));
                }
                let pending = state.lock().unwrap().pending_ids();
                if pending.is_empty() {
                    return Err(err);
                }
                for id in pending {
                    let (done, succ, fail) =
                        state
                            .lock()
                            .unwrap()
                            .report(&id, Some(err.message.clone()), None);
                    on_progress(done, total, succ, fail);
                }
            }
        }

        let result = state.lock().unwrap().to_result();
        Ok(result)
    }

    fn persist_query_outcome<FStatus>(
        &self,
        account_id: &str,
        expected_sealed: &str,
        promo_only: bool,
        outcome: mail::PlanCheckOutcome,
        on_status: &FStatus,
    ) -> Result<(Option<String>, Option<String>), CoreError>
    where
        FStatus: Fn(AccountStatusPatchEventDto),
    {
        let repo = self.lock_repo()?;
        if promo_only {
            let current_sealed = repo
                .get_access_token_with_sealed(&self.sealing, account_id)?
                .map(|(s, _)| s);
            if current_sealed.as_deref() != Some(expected_sealed) {
                return Ok((Some("账号或 accessToken 已变更，请重新查询".into()), None));
            }
            let promo = outcome.promo.unwrap_or(PromoCheckOutcome {
                ok: false,
                eligibility: None,
                detail: outcome.detail.clone(),
            });
            let saved_promo = repo.set_cached_promo(account_id, &promo)?;
            on_status(AccountStatusPatchEventDto {
                id: account_id.to_string(),
                plan_type: None,
                plan_checked_at: None,
                plan_check_detail: None,
                promo_eligibility: Some(saved_promo.promo_eligibility),
                promo_checked_at: Some(saved_promo.promo_checked_at),
                promo_stale: Some(saved_promo.promo_stale),
                promo_check_detail: Some(saved_promo.promo_check_detail),
            });
            if promo.ok {
                Ok((None, promo.eligibility))
            } else {
                Ok((
                    Some(promo.detail.unwrap_or_else(|| "未能确认优惠资格".into())),
                    None,
                ))
            }
        } else {
            let saved = repo.save_plan(
                account_id,
                expected_sealed,
                outcome.plan_type.as_deref(),
                outcome.detail.as_deref(),
            )?;
            if !saved {
                return Ok((Some("账号或 accessToken 已变更，请重新查询".into()), None));
            }
            let plan_summary = repo.get_account_plan_summary(account_id)?;
            let promo_summary = match outcome.promo {
                Some(ref p) => Some(repo.set_cached_promo(account_id, p)?),
                None => None,
            };
            on_status(AccountStatusPatchEventDto {
                id: account_id.to_string(),
                plan_type: Some(plan_summary.plan_type),
                plan_checked_at: Some(plan_summary.plan_checked_at),
                plan_check_detail: Some(plan_summary.plan_check_detail),
                promo_eligibility: promo_summary.as_ref().map(|p| p.promo_eligibility.clone()),
                promo_checked_at: promo_summary.as_ref().map(|p| p.promo_checked_at.clone()),
                promo_stale: promo_summary.as_ref().map(|p| p.promo_stale),
                promo_check_detail: promo_summary.as_ref().map(|p| p.promo_check_detail.clone()),
            });
            Ok((outcome.detail, None))
        }
    }

    // -------------------------------------------------------------------------
    // P3a BrowserRun / 打开网页 / 状态与优惠巡检 / 浏览器环境
    // -------------------------------------------------------------------------

    pub fn list_browser_runs(&self) -> BrowserRunListResultDto {
        self.browser_runs.list()
    }

    pub async fn close_browser_run(&self, browser_run_id: &str) -> BrowserRunCloseResultDto {
        self.browser_runs.close_command(browser_run_id).await
    }

    pub fn list_open_pages(&self) -> BTreeMap<String, OpenPageEntryDto> {
        self.open_pages.list_open_pages()
    }

    pub async fn open_page(
        &self,
        account_id: &str,
        url: Option<&str>,
        operation_id: Option<String>,
    ) -> Result<OpenPageResultDto, CoreError> {
        self.open_pages
            .open_page(account_id, url, operation_id)
            .await
    }

    pub async fn close_page(&self, account_id: &str) -> Result<bool, CoreError> {
        self.open_pages.close_page(account_id).await
    }

    pub fn get_account_status(
        &self,
        account_id: &str,
    ) -> Result<AccountStatusResultDto, CoreError> {
        let repo = self.lock_repo()?;
        read_account_status_dto(&repo, &self.sealing, account_id)
    }

    pub async fn refresh_account_status(
        &self,
        account_id: &str,
        proxy_id: Option<&str>,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
    ) -> Result<AccountStatusResultDto, CoreError> {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let ctx = InspectAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            proxies: &self.proxies,
            inbox_registry: &self.inbox_registry,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        let res =
            refresh_account_status(&ctx, account_id, proxy_id, operation_id, effective_cancel)
                .await?;
        self.next_revision();
        Ok(res)
    }

    pub async fn inspect_accounts<FProgress>(
        &self,
        ids: &[String],
        proxy_id: Option<&str>,
        auto_relogin: bool,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
        on_progress: FProgress,
    ) -> Result<AccountCheckResultDto, CoreError>
    where
        FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
    {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let unique = normalize_account_ids(ids)?;
        let ctx = InspectAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            proxies: &self.proxies,
            inbox_registry: &self.inbox_registry,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        let res = inspect_accounts_batch(
            &ctx,
            &unique,
            proxy_id,
            auto_relogin,
            operation_id,
            effective_cancel,
            on_progress,
        )
        .await?;
        self.next_revision();
        Ok(res)
    }

    // -------------------------------------------------------------------------
    // P3b 交互式登录、自动对话、选择器自检、批量自动重登、会话集与历史
    // -------------------------------------------------------------------------

    pub async fn start_login(
        &self,
        account_id: &str,
        options: LoginOptions,
        operation_id: Option<String>,
    ) -> Result<StartedLoginTask, CoreError> {
        self.login
            .start_login(account_id, options, operation_id)
            .await
    }

    pub fn get_login_task(&self, task_id: &str) -> Result<LoginTaskDto, CoreError> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Err(CoreError::validation("taskId 不能为空"));
        }
        self.login
            .get_task(task_id)
            .ok_or_else(|| CoreError::not_found("登录任务不存在"))
    }

    pub async fn run_account_now(
        &self,
        account_id: &str,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
    ) -> Result<serde_json::Value, CoreError> {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let ctx = RunAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        let res = run_account_once(&ctx, account_id, operation_id, effective_cancel).await?;
        self.next_revision();
        Ok(res)
    }

    pub async fn check_account_selectors(
        &self,
        account_id: &str,
        deep: bool,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
    ) -> Result<SelectorCheckReport, CoreError> {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let ctx = RunAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        check_selectors_for_account(&ctx, account_id, deep, operation_id, effective_cancel).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn relogin_accounts<FProgress>(
        &self,
        ids: &[String],
        proxy_id: Option<&str>,
        force: bool,
        headless_override: Option<bool>,
        operation_id: Option<String>,
        cancel: Option<&CancellationToken>,
        on_progress: FProgress,
    ) -> Result<AccountCheckResultDto, CoreError>
    where
        FProgress: Fn(u32, u32, u32, u32) + Send + Sync,
    {
        let fallback_cancel = self.shutdown_cancel.child_token();
        let effective_cancel = cancel.unwrap_or(&fallback_cancel);
        let unique = normalize_account_ids(ids)?;
        let ctx = InspectAccountContext {
            repo: &self.repo,
            sealing: &self.sealing,
            proxies: &self.proxies,
            inbox_registry: &self.inbox_registry,
            locks: &self.account_locks,
            launcher: &self.browser_launcher,
            open_pages: &self.open_pages,
            events_tx: &self.events_tx,
            data_dir: &self.paths.data_directory,
            resource_root: &self.resource_root,
        };
        let res = relogin_accounts_batch(
            &ctx,
            &unique,
            proxy_id,
            force,
            headless_override,
            operation_id,
            effective_cancel,
            on_progress,
        )
        .await?;
        self.next_revision();
        Ok(res)
    }

    pub fn list_conversations(&self) -> Result<BTreeMap<String, ConversationSetDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_conversations()
    }

    pub fn upsert_conversation(
        &self,
        name: &str,
        input: &ConversationSetInput,
    ) -> Result<ConversationSetDto, CoreError> {
        let repo = self.lock_repo()?;
        let saved = repo.upsert_conversation(name, input)?;
        self.next_revision();
        Ok(saved)
    }

    pub fn remove_conversation(&self, name: &str) -> Result<bool, CoreError> {
        let repo = self.lock_repo()?;
        let removed = repo.remove_conversation(name)?;
        if !removed {
            return Err(CoreError::not_found("会话集不存在"));
        }
        self.next_revision();
        Ok(true)
    }

    pub fn query_history(
        &self,
        account_id: &str,
        limit: Option<u32>,
    ) -> Result<Vec<HistoryEntryDto>, CoreError> {
        let account_id = account_id.trim();
        if account_id.is_empty() {
            return Err(CoreError::validation("accountId 不能为空"));
        }
        let repo = self.lock_repo()?;
        repo.query_history(account_id, limit.unwrap_or(50))
    }

    pub fn list_history_accounts(&self) -> Result<Vec<HistoryAccountDto>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_history_accounts()
    }

    pub fn get_account_environment(
        &self,
        account_id: &str,
    ) -> Result<EnvironmentStateResultDto, CoreError> {
        let (account, group, configuration) = {
            let repo = self.lock_repo()?;
            let account = repo
                .get_account(account_id, &self.sealing)?
                .ok_or_else(|| CoreError::not_found("账号不存在"))?;
            let group = match account.group_id.as_deref() {
                Some(gid) => repo.get_group(gid)?,
                None => None,
            };
            let configuration = repo
                .get_account_environment(&account.id)?
                .unwrap_or_else(|| inherited_environment(&account.id));
            (account, group, configuration)
        };
        let preview = preview_group_region(group.as_ref());
        let next =
            build_environment_snapshot(&account, &configuration, group.as_ref(), &preview.region);
        let running = self.browser_launcher.running_environments_for(&account.id);
        let pending = running.iter().any(|cur| is_environment_pending(cur, &next));
        let probe_pending = configuration.mode == "inherit" && preview.needs_probe;
        Ok(EnvironmentStateResultDto {
            configuration,
            next,
            running,
            pending,
            probe_pending,
        })
    }

    pub fn update_account_environment(
        &self,
        input: &EnvironmentUpdateInput,
    ) -> Result<EnvironmentStateResultDto, CoreError> {
        let (locale, timezone) = validate_fixed_environment(&input.locale, &input.timezone)?;
        {
            let repo = self.lock_repo()?;
            if repo
                .get_account(&input.account_id, &self.sealing)?
                .is_none()
            {
                return Err(CoreError::not_found("账号不存在"));
            }
            repo.update_account_environment(
                &input.account_id,
                &locale,
                &timezone,
                input.expected_version,
            )?;
        }
        self.next_revision();
        self.get_account_environment(&input.account_id)
    }

    pub fn reset_account_environment(
        &self,
        input: &EnvironmentResetInput,
    ) -> Result<EnvironmentStateResultDto, CoreError> {
        {
            let repo = self.lock_repo()?;
            if repo
                .get_account(&input.account_id, &self.sealing)?
                .is_none()
            {
                return Err(CoreError::not_found("账号不存在"));
            }
            repo.reset_account_environment(&input.account_id, input.expected_version)?;
        }
        self.next_revision();
        self.get_account_environment(&input.account_id)
    }

    /// 异步优雅退出：先经 CDP 关闭所有登录任务、iCloud 浏览器、打开网页、临时窗口与受管 `BrowserRun`（确保 Profile 落盘与进程树归零），
    /// 再取消在途查询、关闭 IMAP、停止所有 `mihomo` 边车并执行 WAL checkpoint(TRUNCATE)。
    pub async fn shutdown_async(&self) -> Result<(), CoreError> {
        self.browser_launcher.begin_shutdown();
        self.shutdown_cancel.cancel();
        self.login.cancel_all();
        self.browser_launcher.drain_identity_probes().await;
        self.icloud.shutdown().await;
        self.open_pages.close_all().await;
        self.temporary_windows.shutdown().await;
        self.browser_runs.close_all("app-shutdown").await;
        self.shutdown()
    }

    /// 退出前收尾：取消在途查询、关闭 IMAP 协调器、强收残留浏览器进程树、停止所有受管 `mihomo` 边车，再执行 WAL checkpoint(TRUNCATE)。
    pub fn shutdown(&self) -> Result<(), CoreError> {
        self.browser_launcher.begin_shutdown();
        self.shutdown_cancel.cancel();
        self.login.cancel_all();
        if let Ok(mut guard) = self.account_query_cancel.lock() {
            if let Some(cancel) = guard.take() {
                cancel.cancel();
            }
        }
        self.inbox_registry.dispose_all_sync();
        self.browser_runs.terminate_all_sync();
        self.proxies.stop_all();
        let repo = self.lock_repo()?;
        let _ = repo.checkpoint_truncate()?;
        Ok(())
    }
}

fn normalize_account_ids(ids: &[String]) -> Result<Vec<String>, CoreError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    if out.is_empty() {
        return Err(CoreError::validation("请至少选择一个账号"));
    }
    Ok(out)
}

struct QueryBatchState {
    ordered_ids: Vec<String>,
    settled: HashSet<String>,
    success_ids: Vec<String>,
    promo_results: BTreeMap<String, String>,
    failures: Vec<AccountCheckFailureDto>,
}

impl QueryBatchState {
    fn new(ids: &[String]) -> Self {
        Self {
            ordered_ids: ids.to_vec(),
            settled: HashSet::new(),
            success_ids: Vec::new(),
            promo_results: BTreeMap::new(),
            failures: Vec::new(),
        }
    }

    fn report(
        &mut self,
        id: &str,
        detail: Option<String>,
        eligibility: Option<String>,
    ) -> (u32, u32, u32) {
        if !self.settled.insert(id.to_string()) {
            return (
                self.settled.len() as u32,
                self.success_ids.len() as u32,
                self.failures.len() as u32,
            );
        }
        match detail {
            Some(d) => self.failures.push(AccountCheckFailureDto {
                id: id.to_string(),
                detail: d,
            }),
            None => {
                self.success_ids.push(id.to_string());
                if let Some(elig) = eligibility {
                    self.promo_results.insert(id.to_string(), elig);
                }
            }
        }
        (
            self.settled.len() as u32,
            self.success_ids.len() as u32,
            self.failures.len() as u32,
        )
    }

    fn pending_ids(&self) -> Vec<String> {
        self.ordered_ids
            .iter()
            .filter(|id| !self.settled.contains(*id))
            .cloned()
            .collect()
    }

    fn to_result(&self) -> AccountCheckResultDto {
        AccountCheckResultDto {
            total: self.ordered_ids.len() as u32,
            succeeded: self.success_ids.len() as u32,
            success_ids: self.success_ids.clone(),
            promo_results: self.promo_results.clone(),
            failures: self.failures.clone(),
        }
    }
}
