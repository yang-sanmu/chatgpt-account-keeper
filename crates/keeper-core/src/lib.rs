//! `keeper-core`：单进程架构的纯 Rust 业务与存储核心（无 Tauri 依赖）。

pub mod dto;
pub mod error;
pub mod paths;
pub mod storage;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use dto::{
    AccountPatch, AccountView, AppSettingsDto, AppSettingsPatch, CoreBootstrapDto,
    CreateAccountInput, CreateGroupInput, GroupDto, GroupPatch, RemoveAccountResult,
    RemoveGroupResult,
};
use error::CoreError;
use paths::AppPaths;
use storage::repository::{KeeperRepository, OpenOptions};
use storage::sealing::{
    clear_database_secrets_in_conn, load_or_init_master_key, MasterKey, SealingBox, StagedMasterKey,
};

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
    repo: Mutex<KeeperRepository>,
}

impl KeeperCore {
    /// 按四目录根打开核心：先 fail-closed 校验/加载共享配置根 `ipc.key`，再打开并迁移 `keeper.db`，
    /// 最后将上次残留的非终态 `operations` 收口为 `cancelled`。
    pub fn open(paths: &AppPaths, app_version: Option<String>) -> Result<Self, CoreError> {
        let master_key = load_or_init_master_key(&paths.ipc_key_file, &paths.database_file)?;
        Self::open_with_master_key(paths, master_key, app_version)
    }

    /// 经用户明确二次确认后：先验证数据库版本、迁移账本与完整性（不兼容库原样保留密钥与密文），
    /// 再提交清空 4 类密文列的事务，最后原子发布新 `ipc.key` 并打开核心。
    pub fn reset_key_and_open(
        paths: &AppPaths,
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
            Ok(Self::from_parts(paths, master_key, repo))
        } else {
            let master_key = staged.publish()?;
            Self::open_with_master_key(paths, master_key, app_version)
        }
    }

    fn open_with_master_key(
        paths: &AppPaths,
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
        Ok(Self::from_parts(paths, master_key, repo))
    }

    fn from_parts(paths: &AppPaths, master_key: MasterKey, repo: KeeperRepository) -> Self {
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            revision: AtomicU32::new(1),
            paths: paths.clone(),
            sealing: SealingBox::from_master_key(&master_key),
            repo: Mutex::new(repo),
        }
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
        let repo = self.lock_repo()?;
        let accounts = repo.list_accounts(&self.sealing)?;
        let groups = repo.list_groups()?;
        let settings = repo.get_settings()?;
        let proxies = repo.read_proxy_state_summary()?;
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

    /// 退出前收尾：执行 WAL checkpoint(TRUNCATE)。
    pub fn shutdown(&self) -> Result<(), CoreError> {
        let repo = self.lock_repo()?;
        let _ = repo.checkpoint_truncate()?;
        Ok(())
    }
}
