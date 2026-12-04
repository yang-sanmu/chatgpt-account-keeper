//! `keeper-core`：单进程架构的纯 Rust 业务与存储核心（无 Tauri 依赖）。

pub mod dto;
pub mod error;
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

use dto::{
    AccountCheckFailureDto, AccountCheckResultDto, AccountCredentialsInput, AccountPatch,
    AccountStatusPatchEventDto, AccountTokensResultDto, AccountView, AppSettingsDto,
    AppSettingsPatch, CoreBootstrapDto, CreateAccountInput, CreateGroupInput, GroupDto, GroupPatch,
    MailSettingsDto, MailSettingsPatch, MailTestInput, OperationDto, RemoveAccountResult,
    RemoveGroupResult,
};
use error::CoreError;
use mail::{
    test_imap_connection, ImapConfig, MailTestResultDto, PlanClient, PromoCheckOutcome,
    SharedInboxRegistry,
};
use network::ProxyManager;
use paths::AppPaths;
use storage::repository::{KeeperRepository, OpenOptions};
use storage::sealing::{
    clear_database_secrets_in_conn, load_or_init_master_key, MasterKey, SealingBox, StagedMasterKey,
};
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
    sealing: SealingBox,
    repo: Arc<Mutex<KeeperRepository>>,
    proxies: ProxyManager,
    inbox_registry: SharedInboxRegistry,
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
        let resolved_resource_root = resource_root.unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(PathBuf::from))
                .unwrap_or_else(|| paths.data_directory.clone())
        });
        let proxies = ProxyManager::new(
            Arc::clone(&repo),
            paths.data_directory.clone(),
            paths.cache_directory.clone(),
            resolved_resource_root,
        );
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            revision: AtomicU32::new(1),
            paths: paths.clone(),
            sealing: SealingBox::from_master_key(&master_key),
            repo,
            proxies,
            inbox_registry: SharedInboxRegistry::new(),
            account_query_cancel: Mutex::new(None),
        }
    }

    pub fn proxies(&self) -> &ProxyManager {
        &self.proxies
    }

    pub fn inbox_registry(&self) -> &SharedInboxRegistry {
        &self.inbox_registry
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
        let repo = self.lock_repo()?;
        let accounts = repo.list_accounts(&self.sealing)?;
        let groups = repo.list_groups()?;
        let settings = repo.get_settings()?;
        let scheduler = repo.read_scheduler_summary()?;
        let (operations, active_operations) = repo.list_bootstrap_operations()?;

        Ok(CoreBootstrapDto {
            instance_id: self.instance_id.clone(),
            revision: self.revision.load(Ordering::Relaxed),
            accounts,
            statuses: BTreeMap::new(),
            open_pages: BTreeMap::new(),
            groups,
            proxies,
            conversations: BTreeMap::new(),
            scheduler,
            settings,
            operations,
            active_operations,
            history_accounts: Vec::new(),
            draining: false,
        })
    }

    // -------------------------------------------------------------------------
    // 账号 CRUD
    // -------------------------------------------------------------------------

    pub fn list_accounts(&self) -> Result<Vec<AccountView>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_accounts(&self.sealing)
    }

    pub fn create_account(&self, input: &CreateAccountInput) -> Result<AccountView, CoreError> {
        let mut repo = self.lock_repo()?;
        let account = repo.create_account(input, &self.sealing)?;
        self.next_revision();
        Ok(account)
    }

    pub fn update_account(&self, id: &str, patch: &AccountPatch) -> Result<AccountView, CoreError> {
        let repo = self.lock_repo()?;
        let account = repo.update_account(id, patch, &self.sealing)?;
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
                affected_accounts.push(view);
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
                affected_accounts.push(view);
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
        let updated = repo.set_account_credentials_full(&self.sealing, input)?;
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

    /// 退出前收尾：取消在途查询、关闭 IMAP 协调器、停止所有受管 `mihomo` 边车，再执行 WAL checkpoint(TRUNCATE)。
    pub fn shutdown(&self) -> Result<(), CoreError> {
        if let Ok(mut guard) = self.account_query_cancel.lock() {
            if let Some(cancel) = guard.take() {
                cancel.cancel();
            }
        }
        self.inbox_registry.dispose_all_sync();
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
