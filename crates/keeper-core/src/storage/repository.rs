//! SQLite 存储仓储（v1..v20）：在线备份、WAL checkpoint、`operations`、P1 账号/分组/设置 CRUD 及 4 字段加解密辅助。
//!
//! 单进程架构下已停写 24h `command_receipts`（仅保留旧表 DDL 兼容存量库）。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::dto::{
    AccountCredentialsInput, AccountPatch, AccountPlanSummaryDto, AccountPromoSummaryDto,
    AccountView, AppSettingsDto, AppSettingsPatch, ConversationSetDto, ConversationSetInput,
    CoreSchedulerStateDto, CreateAccountInput, CreateGroupInput, GroupDto, GroupPatch,
    HistoryAccountDto, HistoryEntryDto, HistoryRoundDto, JsonValue, MailSettingsDto,
    MailSettingsPatch, OperationDto, RotationState, SchedulerAccountSummaryDto, SwitchRule,
};
use crate::error::{codes, ApiError, CoreError};
use crate::mail::{
    merge_partial_eligibility, normalize_totp_secret, ImapConfig, PromoCheckOutcome,
};
use crate::network::{
    normalize_network_config, LegacySubscription, NetworkConfig, NetworkMode, ProxyStoreSnapshot,
    StoredProxyNode, StoredSubscription,
};
use crate::storage::migrations::{apply_migrations, get_schema_version, SCHEMA_VERSION};
use crate::storage::sealing::SealingBox;

const MAX_SETTING_MINUTES: f64 = (7 * 24 * 60) as f64;

const LATEST_ACCOUNT_RUN_IDS_SQL: &str = "
  SELECT id FROM (
    SELECT id, ROW_NUMBER() OVER (
      PARTITION BY resource_id ORDER BY finished_at DESC, rowid DESC
    ) AS account_rank
    FROM operations
    WHERE kind = 'account-run' AND resource_id IS NOT NULL AND finished_at IS NOT NULL
      AND state IN ('succeeded', 'failed', 'timed_out')
  ) WHERE account_rank = 1";

const LATEST_ACCOUNT_CHECK_IDS_SQL: &str = "
  SELECT id FROM (
    SELECT id, has_result,
      ROW_NUMBER() OVER (PARTITION BY kind ORDER BY started_at DESC, rowid DESC) AS batch_rank,
      ROW_NUMBER() OVER (PARTITION BY kind, has_result ORDER BY started_at DESC, rowid DESC) AS result_rank
    FROM (
      SELECT id, kind, started_at, rowid, state = 'succeeded' AND result_json IS NOT NULL AS has_result
      FROM operations
      WHERE kind IN ('account-plan-check', 'account-promo-check', 'account-inspection', 'account-relogin')
    )
  ) WHERE batch_rank = 1 OR (has_result AND result_rank = 1)";

#[derive(Debug, Clone)]
pub struct OpenOptions {
    pub database_file: PathBuf,
    pub backup_directory: Option<PathBuf>,
    pub backup_retention: usize,
    pub app_version: Option<String>,
}

impl OpenOptions {
    pub fn new(database_file: PathBuf) -> Self {
        Self {
            database_file,
            backup_directory: None,
            backup_retention: 3,
            app_version: None,
        }
    }
}

struct MailSettingsRow {
    imap_host: Option<String>,
    imap_port: i64,
    imap_tls: i64,
    imap_user: Option<String>,
    imap_sealed_password: Option<String>,
    auto_relogin_default: i64,
    relogin_headless: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointResult {
    pub busy: i64,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityReport {
    pub quick_ok: bool,
    pub foreign_key_violations: usize,
    pub ok: bool,
}

/// 账号级已解密的登录凭据（用于互操作测试与后续 P2/P3b 自动重登）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCredentials {
    pub password: Option<String>,
    pub totp_secret: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcloudAccountRow {
    pub id: String,
    pub display_name: String,
    pub sort_order: i64,
    pub profile_rel: String,
    pub data_json: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcloudGlobalConfigRow {
    pub mode: String,
    pub batch_size: u32,
    pub interval_minutes: u32,
    pub max_email_count: Option<u32>,
    pub updated_at: i64,
}

pub struct KeeperRepository {
    conn: Connection,
}

impl KeeperRepository {
    /// 打开、配置、必要时备份并迁移 SQLite 数据库至 v20，随后执行完整性校验。
    pub fn open(options: &OpenOptions) -> Result<Self, CoreError> {
        let resolved = ensure_absolute_database_path(&options.database_file)?;
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                CoreError::internal(format!(
                    "创建数据库目录失败（{}）：{error}",
                    parent.display()
                ))
            })?;
        }

        let existed_with_data = std::fs::metadata(&resolved)
            .map(|meta| meta.is_file() && meta.len() > 0)
            .unwrap_or(false);

        let conn = Connection::open(&resolved)?;
        let mut repo = Self { conn };
        repo.configure()?;

        let version = repo.schema_version()?;
        if version > SCHEMA_VERSION {
            return Err(CoreError::new(
                codes::DATABASE_TOO_NEW,
                format!("数据库版本 {version} 高于当前程序支持的 {SCHEMA_VERSION}"),
                false,
            ));
        }

        if existed_with_data && version < SCHEMA_VERSION {
            let ckpt = repo.checkpoint_truncate()?;
            if ckpt.busy != 0 {
                return Err(CoreError::new(
                    codes::DATABASE_BUSY,
                    "迁移前无法完成 WAL checkpoint（数据库正忙）",
                    true,
                ));
            }
            let backup_dir = options
                .backup_directory
                .clone()
                .unwrap_or_else(|| resolved.parent().unwrap().join("backups"));
            let backup_path = backup_dir.join(backup_file_name(version, &now_iso()));
            repo.backup_to(&backup_path)?;
            remove_old_backups(&backup_dir, options.backup_retention)?;
        }

        apply_migrations(&mut repo.conn, &now_iso(), options.app_version.as_deref())?;

        let check = repo.integrity_check()?;
        if !check.ok {
            return Err(CoreError::new(
                codes::DATABASE_INTEGRITY_FAILED,
                "SQLite 完整性检查失败",
                false,
            ));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&resolved, std::fs::Permissions::from_mode(0o600));
        }

        Ok(repo)
    }

    /// 内存库构造（供单元测试使用）。
    pub fn open_in_memory(app_version: Option<&str>) -> Result<Self, CoreError> {
        let conn = Connection::open_in_memory()?;
        let mut repo = Self { conn };
        repo.configure()?;
        apply_migrations(&mut repo.conn, &now_iso(), app_version)?;
        Ok(repo)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    fn configure(&self) -> Result<(), CoreError> {
        self.conn.pragma_update(None, "foreign_keys", "ON")?;
        self.conn.pragma_update(None, "journal_mode", "WAL")?;
        self.conn.pragma_update(None, "synchronous", "NORMAL")?;
        self.conn.pragma_update(None, "busy_timeout", 5000)?;
        Ok(())
    }

    pub fn schema_version(&self) -> Result<u32, CoreError> {
        get_schema_version(&self.conn)
    }

    /// 在线热备数据库到目标路径。
    pub fn backup_to(&self, destination: &Path) -> Result<PathBuf, CoreError> {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                CoreError::internal(format!("创建备份目录失败（{}）：{error}", parent.display()))
            })?;
        }
        let mut dst = Connection::open(destination)?;
        let backup = rusqlite::backup::Backup::new(&self.conn, &mut dst)?;
        backup.run_to_completion(100, Duration::from_millis(10), None)?;
        drop(backup);
        drop(dst);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| CoreError::internal(format!("设置备份文件权限失败：{error}")))?;
        }

        Ok(destination.to_path_buf())
    }

    /// 执行 `PRAGMA wal_checkpoint(TRUNCATE)`。
    pub fn checkpoint_truncate(&self) -> Result<CheckpointResult, CoreError> {
        let result = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok(CheckpointResult {
                    busy: row.get(0)?,
                    log_frames: row.get(1)?,
                    checkpointed_frames: row.get(2)?,
                })
            })?;
        Ok(result)
    }

    /// 执行 `quick_check` 与 `foreign_key_check`。
    pub fn integrity_check(&self) -> Result<IntegrityReport, CoreError> {
        let mut stmt = self.conn.prepare("PRAGMA quick_check")?;
        let rows: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let quick_ok = rows.len() == 1 && rows[0] == "ok";

        let mut fk_stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let fk_violations = fk_stmt.query_map([], |_| Ok(()))?.count();

        Ok(IntegrityReport {
            quick_ok,
            foreign_key_violations: fk_violations,
            ok: quick_ok && fk_violations == 0,
        })
    }

    // -------------------------------------------------------------------------
    // operations（保留持久化与重启中断收口）
    // -------------------------------------------------------------------------

    pub fn save_operation(&self, operation: &OperationDto) -> Result<(), CoreError> {
        if operation.id.trim().is_empty() {
            return Err(CoreError::validation("operation.id 不能为空"));
        }
        let result_json = operation
            .result
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| {
                CoreError::internal(format!("序列化 operation.result 失败：{error}"))
            })?;
        let error_json = operation
            .error
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| {
                CoreError::internal(format!("序列化 operation.error 失败：{error}"))
            })?;

        self.conn.execute(
            "INSERT INTO operations(
               id, kind, resource_id, state, stage, message, progress, blocks_update,
               started_at, updated_at, finished_at, result_json, error_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
               state=excluded.state, stage=excluded.stage, message=excluded.message,
               progress=excluded.progress, blocks_update=excluded.blocks_update,
               updated_at=excluded.updated_at, finished_at=excluded.finished_at,
               result_json=excluded.result_json, error_json=excluded.error_json",
            params![
                operation.id,
                operation.kind,
                operation.resource_id,
                operation.state,
                operation.stage,
                operation.message,
                operation.progress,
                i32::from(operation.blocks_update),
                operation.started_at,
                operation.updated_at,
                operation.finished_at,
                result_json,
                error_json,
            ],
        )?;
        Ok(())
    }

    pub fn get_operation(&self, id: &str) -> Result<Option<OperationDto>, CoreError> {
        self.conn
            .query_row(
                "SELECT id, kind, resource_id, state, stage, message, progress, blocks_update,
                        started_at, updated_at, finished_at, result_json, error_json
                 FROM operations WHERE id = ?1",
                [id],
                operation_from_row,
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn list_operations(
        &self,
        limit: usize,
        include_terminal: bool,
    ) -> Result<Vec<OperationDto>, CoreError> {
        let safe_limit = limit.clamp(1, 500) as i64;
        let sql = if include_terminal {
            "SELECT id, kind, resource_id, state, stage, message, progress, blocks_update,
                    started_at, updated_at, finished_at, result_json, error_json
             FROM operations ORDER BY started_at DESC, rowid DESC LIMIT ?1"
        } else {
            "SELECT id, kind, resource_id, state, stage, message, progress, blocks_update,
                    started_at, updated_at, finished_at, result_json, error_json
             FROM operations
             WHERE state NOT IN ('succeeded', 'failed', 'timed_out', 'cancelled')
             ORDER BY started_at DESC, rowid DESC LIMIT ?1"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let items = stmt
            .query_map([safe_limit], operation_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    pub fn list_latest_account_runs(&self) -> Result<Vec<OperationDto>, CoreError> {
        let sql = format!(
            "SELECT id, kind, resource_id, state, stage, message, progress, blocks_update,
                    started_at, updated_at, finished_at, result_json, error_json
             FROM operations WHERE id IN ({LATEST_ACCOUNT_RUN_IDS_SQL})
             ORDER BY finished_at DESC, rowid DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let items = stmt
            .query_map([], operation_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    pub fn list_latest_account_checks(&self) -> Result<Vec<OperationDto>, CoreError> {
        let sql = format!(
            "SELECT id, kind, resource_id, state, stage, message, progress, blocks_update,
                    started_at, updated_at, finished_at, result_json, error_json
             FROM operations WHERE id IN ({LATEST_ACCOUNT_CHECK_IDS_SQL})
             ORDER BY started_at, rowid"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let items = stmt
            .query_map([], operation_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    /// 重启中断收口：将上次进程残留的非终态任务全部标记为 `cancelled`。
    pub fn cancel_unfinished_operations(&self, message: &str) -> Result<usize, CoreError> {
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE operations
                SET state = 'cancelled', message = ?1, updated_at = ?2, finished_at = ?3
              WHERE state NOT IN ('succeeded', 'failed', 'timed_out', 'cancelled')",
            params![message, now, now],
        )?;
        Ok(changed)
    }

    pub fn prune_operations(&self, keep: usize) -> Result<usize, CoreError> {
        let safe_keep = keep.clamp(50, 5000) as i64;
        let sql = format!(
            "DELETE FROM operations WHERE id NOT IN (
               SELECT id FROM operations ORDER BY started_at DESC, rowid DESC LIMIT ?1
             ) AND id NOT IN ({LATEST_ACCOUNT_RUN_IDS_SQL})
               AND id NOT IN ({LATEST_ACCOUNT_CHECK_IDS_SQL})"
        );
        let changed = self.conn.execute(&sql, [safe_keep])?;
        Ok(changed)
    }

    // -------------------------------------------------------------------------
    // P1 业务读写：设置（app_settings）
    // -------------------------------------------------------------------------

    pub fn get_settings(&self) -> Result<AppSettingsDto, CoreError> {
        self.conn
            .query_row(
                "SELECT interval_minutes, jitter_minutes, headless, status_check_minutes,
                        status_check_on_startup, status_check_enabled, promo_check_enabled,
                        scheduled_promo_check_enabled, open_page_timeout_minutes,
                        profile_auto_clean_enabled, scheduler_enabled
                 FROM app_settings WHERE singleton_id = 1",
                [],
                |row| {
                    Ok(AppSettingsDto {
                        interval_minutes: row.get(0)?,
                        jitter_minutes: row.get(1)?,
                        headless: row.get::<_, i64>(2)? != 0,
                        status_check_minutes: row.get(3)?,
                        status_check_on_startup: row.get::<_, i64>(4)? != 0,
                        status_check_enabled: row.get::<_, i64>(5)? != 0,
                        promo_check_enabled: row.get::<_, i64>(6)? != 0,
                        scheduled_promo_check_enabled: row.get::<_, i64>(7)? != 0,
                        open_page_timeout_minutes: row.get(8)?,
                        profile_auto_clean_enabled: row.get::<_, i64>(9)? != 0,
                        scheduler_enabled: row.get::<_, i64>(10)? != 0,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| {
                CoreError::new(
                    codes::DATABASE_INTEGRITY_FAILED,
                    "缺少 app_settings 单例行",
                    false,
                )
            })
    }

    pub fn update_settings(&self, patch: &AppSettingsPatch) -> Result<AppSettingsDto, CoreError> {
        let mut next = self.get_settings()?;

        if let Some(value) = patch.interval_minutes {
            validate_minutes("intervalMinutes", value, 1.0)?;
            next.interval_minutes = value;
        }
        if let Some(value) = patch.jitter_minutes {
            validate_minutes("jitterMinutes", value, 0.0)?;
            next.jitter_minutes = value;
        }
        if let Some(value) = patch.headless {
            next.headless = value;
        }
        if let Some(value) = patch.status_check_minutes {
            validate_minutes("statusCheckMinutes", value, 1.0)?;
            next.status_check_minutes = value;
        }
        if let Some(value) = patch.status_check_on_startup {
            next.status_check_on_startup = value;
        }
        if let Some(value) = patch.status_check_enabled {
            next.status_check_enabled = value;
        }
        if let Some(value) = patch.promo_check_enabled {
            next.promo_check_enabled = value;
        }
        if let Some(value) = patch.scheduled_promo_check_enabled {
            next.scheduled_promo_check_enabled = value;
        }
        if let Some(value) = patch.open_page_timeout_minutes {
            validate_minutes("openPageTimeoutMinutes", value, 0.0)?;
            next.open_page_timeout_minutes = value;
        }
        if let Some(value) = patch.profile_auto_clean_enabled {
            next.profile_auto_clean_enabled = value;
        }

        self.conn.execute(
            "UPDATE app_settings SET
               interval_minutes = ?1,
               jitter_minutes = ?2,
               headless = ?3,
               status_check_minutes = ?4,
               status_check_on_startup = ?5,
               open_page_timeout_minutes = ?6,
               profile_auto_clean_enabled = ?7,
               status_check_enabled = ?8,
               promo_check_enabled = ?9,
               scheduled_promo_check_enabled = ?10
             WHERE singleton_id = 1",
            params![
                next.interval_minutes,
                next.jitter_minutes,
                i32::from(next.headless),
                next.status_check_minutes,
                i32::from(next.status_check_on_startup),
                next.open_page_timeout_minutes,
                i32::from(next.profile_auto_clean_enabled),
                i32::from(next.status_check_enabled),
                i32::from(next.promo_check_enabled),
                i32::from(next.scheduled_promo_check_enabled),
            ],
        )?;

        self.get_settings()
    }

    // -------------------------------------------------------------------------
    // P1 业务读写：分组（groups）
    // -------------------------------------------------------------------------

    pub fn list_groups(&self) -> Result<Vec<GroupDto>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, sort_order, name, proxy_id, timezone, locale, timezone_manual
             FROM groups ORDER BY sort_order, id",
        )?;
        let items = stmt
            .query_map([], group_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    pub fn get_group(&self, id: &str) -> Result<Option<GroupDto>, CoreError> {
        self.conn
            .query_row(
                "SELECT id, sort_order, name, proxy_id, timezone, locale, timezone_manual
                 FROM groups WHERE id = ?1",
                [id],
                group_from_row,
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn create_group(&self, input: &CreateGroupInput) -> Result<GroupDto, CoreError> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(CoreError::validation("分组名称不能为空"));
        }
        if self.group_name_exists(name, None)? {
            return Err(CoreError::validation("分组名称已存在"));
        }

        let proxy_id = normalize_optional_str(input.proxy_id.as_deref());
        if let Some(ref pid) = proxy_id {
            self.validate_proxy_node_available(pid)?;
        }

        let timezone = normalize_optional_str(input.timezone.as_deref());
        let locale = normalize_optional_str(input.locale.as_deref());
        let tz_manual = timezone.is_some();

        let id = next_id("grp");
        let sort_order: i32 = self.conn.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM groups",
            [],
            |row| row.get(0),
        )?;

        self.conn.execute(
            "INSERT INTO groups(id, sort_order, name, proxy_id, timezone, locale, timezone_manual)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                sort_order,
                name,
                proxy_id,
                timezone,
                locale,
                i32::from(tz_manual),
            ],
        )?;

        self.get_group(&id)?
            .ok_or_else(|| CoreError::internal("创建分组后未能读取记录"))
    }

    pub fn update_group(&self, id: &str, patch: &GroupPatch) -> Result<GroupDto, CoreError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("id 不能为空"));
        }
        let current = self
            .get_group(id)?
            .ok_or_else(|| CoreError::not_found("分组不存在"))?;

        let mut next = current.clone();

        if let Some(ref raw_name) = patch.name {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                return Err(CoreError::validation("分组名称不能为空"));
            }
            if self.group_name_exists(trimmed, Some(id))? {
                return Err(CoreError::validation("分组名称已存在"));
            }
            next.name = trimmed.to_string();
        }

        if let Some(ref maybe_proxy) = patch.proxy_id {
            let new_proxy = normalize_optional_str(maybe_proxy.as_deref());
            if let Some(ref pid) = new_proxy {
                self.validate_proxy_node_available(pid)?;
            }
            if new_proxy != current.proxy_id && !current.tz_manual && patch.timezone.is_none() {
                next.timezone = None;
                next.locale = None;
            }
            next.proxy_id = new_proxy;
        }

        if let Some(ref maybe_tz) = patch.timezone {
            let new_tz = normalize_optional_str(maybe_tz.as_deref());
            next.tz_manual = new_tz.is_some();
            next.timezone = new_tz;
        }

        if let Some(ref maybe_locale) = patch.locale {
            next.locale = normalize_optional_str(maybe_locale.as_deref());
        }

        self.conn.execute(
            "UPDATE groups SET
               name = ?1, proxy_id = ?2, timezone = ?3, locale = ?4, timezone_manual = ?5
             WHERE id = ?6",
            params![
                next.name,
                next.proxy_id,
                next.timezone,
                next.locale,
                i32::from(next.tz_manual),
                id,
            ],
        )?;

        self.get_group(id)?
            .ok_or_else(|| CoreError::internal("更新分组后未能读取记录"))
    }

    /// 删除分组，返回删除前属于该分组的账号 ID 列表（外键 `ON DELETE SET NULL` 自动解绑）。
    pub fn remove_group(&self, id: &str) -> Result<Vec<String>, CoreError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("id 不能为空"));
        }
        if self.get_group(id)?.is_none() {
            return Err(CoreError::not_found("分组不存在"));
        }

        let affected_account_ids = self.list_account_ids_in_group(id)?;
        self.conn
            .execute("DELETE FROM groups WHERE id = ?1", [id])?;
        Ok(affected_account_ids)
    }

    pub fn list_account_ids_in_group(&self, group_id: &str) -> Result<Vec<String>, CoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM accounts WHERE group_id = ?1 ORDER BY sort_order, id")?;
        let ids = stmt
            .query_map([group_id], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    // -------------------------------------------------------------------------
    // P1 业务读写：账号（accounts）及视图投影
    // -------------------------------------------------------------------------

    pub fn list_accounts(&self, sealing: &SealingBox) -> Result<Vec<AccountView>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT
               a.id, a.sort_order, a.note, a.profile_name, a.group_id, a.enabled,
               a.email, a.gpt_name, a.switch_rule, a.min_windows, a.max_windows,
               a.rotation_current_set, a.rotation_windows_done, a.rotation_windows_target,
               s.state, s.email, s.detail, s.checked_at, s.last_check_state, s.last_check_detail,
               s.confirmed_state, s.confirmed_at, s.consecutive_unknowns, s.unknown_since,
               s.stale, s.promo_eligibility, s.promo_checked_at, s.promo_stale, s.promo_check_detail,
               p.sealed_token, p.plan_type, p.checked_at, p.check_detail,
               c.sealed_password, c.sealed_totp_secret,
               g.name, g.proxy_id,
               pn.name, pn.custom_name, pn.enabled, pn.missing,
               sch.next_at, sch.last_at, sch.last_result_json
             FROM accounts a
             LEFT JOIN account_status s ON s.account_id = a.id
             LEFT JOIN account_plans p ON p.account_id = a.id
             LEFT JOIN account_credentials c ON c.account_id = a.id
             LEFT JOIN groups g ON g.id = a.group_id
             LEFT JOIN proxy_nodes pn ON pn.id = g.proxy_id
             LEFT JOIN scheduler_state sch ON sch.account_id = a.id
             ORDER BY a.sort_order, a.id",
        )?;

        let items = stmt
            .query_map([], |row| account_view_from_row(row, sealing))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    pub fn get_account(
        &self,
        id: &str,
        sealing: &SealingBox,
    ) -> Result<Option<AccountView>, CoreError> {
        self.conn
            .query_row(
                "SELECT
                   a.id, a.sort_order, a.note, a.profile_name, a.group_id, a.enabled,
                   a.email, a.gpt_name, a.switch_rule, a.min_windows, a.max_windows,
                   a.rotation_current_set, a.rotation_windows_done, a.rotation_windows_target,
                   s.state, s.email, s.detail, s.checked_at, s.last_check_state, s.last_check_detail,
                   s.confirmed_state, s.confirmed_at, s.consecutive_unknowns, s.unknown_since,
                   s.stale, s.promo_eligibility, s.promo_checked_at, s.promo_stale, s.promo_check_detail,
                   p.sealed_token, p.plan_type, p.checked_at, p.check_detail,
                   c.sealed_password, c.sealed_totp_secret,
                   g.name, g.proxy_id,
                   pn.name, pn.custom_name, pn.enabled, pn.missing,
                   sch.next_at, sch.last_at, sch.last_result_json
                 FROM accounts a
                 LEFT JOIN account_status s ON s.account_id = a.id
                 LEFT JOIN account_plans p ON p.account_id = a.id
                 LEFT JOIN account_credentials c ON c.account_id = a.id
                 LEFT JOIN groups g ON g.id = a.group_id
                 LEFT JOIN proxy_nodes pn ON pn.id = g.proxy_id
                 LEFT JOIN scheduler_state sch ON sch.account_id = a.id
                 WHERE a.id = ?1",
                [id],
                |row| account_view_from_row(row, sealing),
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn create_account(
        &mut self,
        input: &CreateAccountInput,
        sealing: &SealingBox,
    ) -> Result<AccountView, CoreError> {
        let min_windows = input.min_windows.unwrap_or(1);
        let max_windows = input.max_windows.unwrap_or_else(|| 3.max(min_windows));
        validate_window_bounds(min_windows, max_windows)?;

        let group_id = normalize_optional_str(input.group_id.as_deref());
        if let Some(ref gid) = group_id {
            self.validate_group_for_account(gid)?;
        }

        let id = next_id("acc");
        let note = input.note.clone().unwrap_or_default();
        let enabled = input.enabled.unwrap_or(true);
        let switch_rule = input.switch_rule.unwrap_or(SwitchRule::Random);

        let sort_order: i32 = self.conn.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM accounts",
            [],
            |row| row.get(0),
        )?;

        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO accounts(
               id, sort_order, note, profile_name, group_id, enabled, email, gpt_name,
               switch_rule, min_windows, max_windows, rotation_current_set,
               rotation_windows_done, rotation_windows_target
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7, ?8, ?9, NULL, 0, 0)",
            params![
                id,
                sort_order,
                note,
                id, // profile_name = id
                group_id,
                i32::from(enabled),
                switch_rule.as_str(),
                min_windows,
                max_windows,
            ],
        )?;
        tx.execute("INSERT INTO scheduler_state(account_id) VALUES (?1)", [&id])?;
        tx.commit()?;

        self.get_account(&id, sealing)?
            .ok_or_else(|| CoreError::internal("创建账号后未能读取记录"))
    }

    pub fn update_account(
        &self,
        id: &str,
        patch: &AccountPatch,
        sealing: &SealingBox,
    ) -> Result<AccountView, CoreError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("id 不能为空"));
        }
        let current = self
            .get_account(id, sealing)?
            .ok_or_else(|| CoreError::not_found("账号不存在"))?;

        let note = patch.note.clone().unwrap_or(current.note);
        let group_id = match &patch.group_id {
            None => current.group_id,
            Some(maybe_gid) => {
                let normalized = normalize_optional_str(maybe_gid.as_deref());
                if let Some(ref gid) = normalized {
                    self.validate_group_for_account(gid)?;
                }
                normalized
            }
        };
        let enabled = patch.enabled.unwrap_or(current.enabled);
        let switch_rule = patch.switch_rule.unwrap_or(current.switch_rule);
        let min_windows = patch.min_windows.unwrap_or(current.min_windows);
        let max_windows = patch.max_windows.unwrap_or(current.max_windows);
        validate_window_bounds(min_windows, max_windows)?;

        self.conn.execute(
            "UPDATE accounts SET
               note = ?1, group_id = ?2, enabled = ?3, switch_rule = ?4,
               min_windows = ?5, max_windows = ?6
             WHERE id = ?7",
            params![
                note,
                group_id,
                i32::from(enabled),
                switch_rule.as_str(),
                min_windows,
                max_windows,
                id,
            ],
        )?;

        self.get_account(id, sealing)?
            .ok_or_else(|| CoreError::internal("更新账号后未能读取记录"))
    }

    pub fn remove_account(&self, id: &str) -> Result<(), CoreError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("id 不能为空"));
        }
        let changed = self
            .conn
            .execute("DELETE FROM accounts WHERE id = ?1", [id])?;
        if changed == 0 {
            return Err(CoreError::not_found("账号不存在"));
        }
        Ok(())
    }

    pub fn list_all_account_ids(&self) -> Result<Vec<String>, CoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM accounts ORDER BY sort_order ASC, id ASC")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    pub fn list_enabled_account_ids(&self) -> Result<Vec<String>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM accounts WHERE enabled != 0 ORDER BY sort_order ASC, id ASC",
        )?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    pub fn is_account_enabled(&self, id: &str) -> Result<bool, CoreError> {
        let enabled: Option<i64> = self
            .conn
            .query_row("SELECT enabled FROM accounts WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(enabled.is_some_and(|v| v != 0))
    }

    // -------------------------------------------------------------------------
    // 4 类加密字段的数据库读写（用于互操作验收与凭证底座）
    // -------------------------------------------------------------------------

    pub fn save_access_token(
        &self,
        sealing: &SealingBox,
        account_id: &str,
        token: &str,
    ) -> Result<(), CoreError> {
        let sealed = sealing.seal_access_token(account_id, token)?;
        self.conn.execute(
            "INSERT INTO account_plans(account_id, sealed_token)
             VALUES (?1, ?2)
             ON CONFLICT(account_id) DO UPDATE SET sealed_token = excluded.sealed_token",
            params![account_id, sealed],
        )?;
        Ok(())
    }

    pub fn read_access_token(
        &self,
        sealing: &SealingBox,
        account_id: &str,
    ) -> Result<Option<String>, CoreError> {
        let sealed: Option<String> = self
            .conn
            .query_row(
                "SELECT sealed_token FROM account_plans WHERE account_id = ?1",
                [account_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(sealed.and_then(|s| sealing.unseal_access_token(account_id, &s)))
    }

    pub fn save_imap_password(
        &self,
        sealing: &SealingBox,
        password: Option<&str>,
    ) -> Result<(), CoreError> {
        let sealed = password
            .map(|pw| sealing.seal_imap_password(pw))
            .transpose()?;
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO mail_settings(
               singleton_id, imap_port, imap_tls, imap_sealed_password,
               auto_relogin_default, updated_at
             ) VALUES (1, 993, 1, ?1, 0, ?2)
             ON CONFLICT(singleton_id) DO UPDATE SET
               imap_sealed_password = excluded.imap_sealed_password,
               updated_at = excluded.updated_at",
            params![sealed, now],
        )?;
        Ok(())
    }

    pub fn read_imap_password(&self, sealing: &SealingBox) -> Result<Option<String>, CoreError> {
        let sealed: Option<String> = self
            .conn
            .query_row(
                "SELECT imap_sealed_password FROM mail_settings WHERE singleton_id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(sealed.and_then(|s| sealing.unseal_imap_password(&s)))
    }

    pub fn save_account_credentials(
        &self,
        sealing: &SealingBox,
        account_id: &str,
        password: Option<&str>,
        totp_secret: Option<&str>,
    ) -> Result<(), CoreError> {
        let sealed_password = password
            .map(|pw| sealing.seal_account_password(account_id, pw))
            .transpose()?;
        let sealed_totp = totp_secret
            .map(|secret| sealing.seal_account_totp(account_id, secret))
            .transpose()?;

        if sealed_password.is_none() && sealed_totp.is_none() {
            self.conn.execute(
                "DELETE FROM account_credentials WHERE account_id = ?1",
                [account_id],
            )?;
            return Ok(());
        }

        let now = now_iso();
        self.conn.execute(
            "INSERT INTO account_credentials(account_id, sealed_password, sealed_totp_secret, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id) DO UPDATE SET
               sealed_password = excluded.sealed_password,
               sealed_totp_secret = excluded.sealed_totp_secret,
               updated_at = excluded.updated_at",
            params![account_id, sealed_password, sealed_totp, now],
        )?;
        Ok(())
    }

    pub fn read_account_credentials(
        &self,
        sealing: &SealingBox,
        account_id: &str,
    ) -> Result<AccountCredentials, CoreError> {
        let row: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT sealed_password, sealed_totp_secret FROM account_credentials WHERE account_id = ?1",
                [account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((sealed_pw, sealed_totp)) = row else {
            return Ok(AccountCredentials {
                password: None,
                totp_secret: None,
            });
        };
        Ok(AccountCredentials {
            password: sealed_pw.and_then(|s| sealing.unseal_account_password(account_id, &s)),
            totp_secret: sealed_totp.and_then(|s| sealing.unseal_account_totp(account_id, &s)),
        })
    }

    // -------------------------------------------------------------------------
    // P2 代理与网络配置读写（proxy_settings / proxy_subscriptions / proxy_nodes）
    // -------------------------------------------------------------------------

    pub fn read_proxy_store(&self) -> Result<ProxyStoreSnapshot, CoreError> {
        struct ProxySettingsRow {
            sub_url: Option<String>,
            sub_updated_at: Option<String>,
            mihomo_path: Option<String>,
            clash_verge_dir: Option<String>,
            network_json: Option<String>,
        }
        let ProxySettingsRow {
            sub_url,
            sub_updated_at,
            mihomo_path,
            clash_verge_dir,
            network_json,
        } = self
            .conn
            .query_row(
                "SELECT subscription_url, subscription_updated_at, mihomo_path, clash_verge_dir, network_config_json
                 FROM proxy_settings WHERE singleton_id = 1",
                [],
                |row| {
                    Ok(ProxySettingsRow {
                        sub_url: row.get(0)?,
                        sub_updated_at: row.get(1)?,
                        mihomo_path: row.get(2)?,
                        clash_verge_dir: row.get(3)?,
                        network_json: row.get(4)?,
                    })
                },
            )
            .optional()?
            .unwrap_or(ProxySettingsRow {
                sub_url: None,
                sub_updated_at: None,
                mihomo_path: None,
                clash_verge_dir: None,
                network_json: None,
            });

        let parsed_network: NetworkConfig = network_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<NetworkConfig>(s).ok())
            .unwrap_or_default();
        let network = normalize_network_config(&parsed_network).unwrap_or_default();

        let mut sub_stmt = self.conn.prepare(
            "SELECT id, name, url, link_revision, updated_at, attempted_at, error
             FROM proxy_subscriptions ORDER BY rowid",
        )?;
        let subscriptions = sub_stmt
            .query_map([], |row| {
                Ok(StoredSubscription {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    url: row.get(2)?,
                    link_revision: row.get::<_, Option<i32>>(3)?.unwrap_or(0),
                    updated_at: row.get(4)?,
                    attempted_at: row.get(5)?,
                    error: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut node_stmt = self.conn.prepare(
            "SELECT id, sort_order, name, custom_name, source_id, port_slot,
                    enabled, missing, direct_outbound, raw_json
             FROM proxy_nodes ORDER BY sort_order, id",
        )?;
        let nodes = node_stmt
            .query_map([], |row| {
                let raw_json: String = row.get(9)?;
                let raw: serde_json::Value = serde_json::from_str(&raw_json)
                    .unwrap_or(serde_json::Value::Object(Default::default()));
                let custom_name: Option<String> = row.get(3)?;
                let custom_name = custom_name.filter(|s| !s.trim().is_empty());
                let port_slot: Option<i64> = row.get(5)?;
                Ok(StoredProxyNode {
                    id: row.get(0)?,
                    sort_order: row.get(1)?,
                    name: row.get(2)?,
                    custom_name,
                    source_id: row.get(4)?,
                    port_slot: port_slot.and_then(|v| u32::try_from(v).ok()),
                    enabled: row.get::<_, i64>(6)? != 0,
                    missing: row.get::<_, i64>(7)? != 0,
                    direct_outbound: row.get::<_, i64>(8)? != 0,
                    raw,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let subscription = if subscriptions.is_empty() {
            sub_url
                .filter(|u| !u.trim().is_empty())
                .map(|url| LegacySubscription {
                    url,
                    updated_at: sub_updated_at,
                })
        } else {
            None
        };

        Ok(ProxyStoreSnapshot {
            has_managed_subscriptions: !subscriptions.is_empty() || subscription.is_none(),
            subscription,
            subscriptions,
            nodes,
            mihomo_path,
            clash_verge_dir,
            network,
        })
    }

    pub fn write_proxy_store(&mut self, data: &ProxyStoreSnapshot) -> Result<(), CoreError> {
        self.write_proxy_store_with(data, |_| Ok(()))
    }
    pub(crate) fn write_proxy_store_with(
        &mut self,
        data: &ProxyStoreSnapshot,
        apply: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), CoreError>,
    ) -> Result<(), CoreError> {
        let mut seen_ids = HashSet::with_capacity(data.nodes.len());
        for node in &data.nodes {
            if node.id.is_empty() || !seen_ids.insert(node.id.as_str()) {
                return Err(CoreError::validation("代理节点 id 不能为空或重复"));
            }
        }
        let network_json = serde_json::to_string(&data.network)
            .map_err(|e| CoreError::internal(format!("序列化网络配置失败：{e}")))?;

        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE proxy_settings SET
               subscription_url = ?1,
               subscription_updated_at = ?2,
               mihomo_path = ?3,
               clash_verge_dir = ?4,
               network_config_json = ?5
             WHERE singleton_id = 1",
            params![
                data.subscription.as_ref().map(|s| s.url.as_str()),
                data.subscription
                    .as_ref()
                    .and_then(|s| s.updated_at.as_deref()),
                data.mihomo_path.as_deref(),
                data.clash_verge_dir.as_deref(),
                network_json,
            ],
        )?;

        if data.has_managed_subscriptions {
            let sub_ids: HashSet<&str> = data.subscriptions.iter().map(|s| s.id.as_str()).collect();
            let existing_subs: Vec<String> = {
                let mut stmt = tx.prepare("SELECT id FROM proxy_subscriptions")?;
                let rows = stmt
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            for id in existing_subs {
                if !sub_ids.contains(id.as_str()) {
                    tx.execute("DELETE FROM proxy_subscriptions WHERE id = ?1", [&id])?;
                }
            }
            let mut upsert_sub = tx.prepare(
                "INSERT INTO proxy_subscriptions(id, name, url, link_revision, updated_at, attempted_at, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   url = excluded.url,
                   link_revision = excluded.link_revision,
                   updated_at = excluded.updated_at,
                   attempted_at = excluded.attempted_at,
                   error = excluded.error",
            )?;
            for source in &data.subscriptions {
                upsert_sub.execute(params![
                    source.id,
                    source.name,
                    source.url,
                    source.link_revision,
                    source.updated_at,
                    source.attempted_at,
                    source.error,
                ])?;
            }
        }

        {
            let mut upsert_node = tx.prepare(
                "INSERT INTO proxy_nodes(
                   id, sort_order, name, custom_name, raw_json, enabled, missing,
                   direct_outbound, source_id, port_slot
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                   sort_order = excluded.sort_order,
                   name = excluded.name,
                   custom_name = excluded.custom_name,
                   raw_json = excluded.raw_json,
                   enabled = excluded.enabled,
                   missing = excluded.missing,
                   direct_outbound = excluded.direct_outbound,
                   source_id = excluded.source_id,
                   port_slot = excluded.port_slot",
            )?;
            for (index, node) in data.nodes.iter().enumerate() {
                let raw_json =
                    serde_json::to_string(&node.raw).unwrap_or_else(|_| "{}".to_string());
                let custom_name = node
                    .custom_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                upsert_node.execute(params![
                    node.id,
                    index as i32,
                    node.name,
                    custom_name,
                    raw_json,
                    i32::from(node.enabled),
                    i32::from(node.missing),
                    i32::from(node.direct_outbound),
                    node.source_id,
                    node.port_slot.map(i64::from),
                ])?;
            }
        }

        let existing_nodes: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM proxy_nodes")?;
            let rows = stmt
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        let referenced = Self::referenced_proxy_ids(&tx, &data.network)?;
        for id in existing_nodes {
            if seen_ids.contains(id.as_str()) {
                continue;
            }
            if referenced.contains(&id) {
                tx.execute(
                    "UPDATE proxy_nodes SET enabled = 0, missing = 1, raw_json = '{}' WHERE id = ?1",
                    [&id],
                )?;
            } else {
                tx.execute("DELETE FROM proxy_nodes WHERE id = ?1", [&id])?;
            }
        }

        apply(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_referenced_proxy_ids(
        &self,
        network: &NetworkConfig,
    ) -> Result<HashSet<String>, CoreError> {
        Self::referenced_proxy_ids(&self.conn, network)
    }

    fn referenced_proxy_ids(
        conn: &Connection,
        network: &NetworkConfig,
    ) -> Result<HashSet<String>, CoreError> {
        let mut ids = HashSet::new();
        let mut stmt = conn.prepare(
            "SELECT proxy_id FROM groups
             UNION ALL SELECT proxy_id FROM temporary_windows
             UNION ALL SELECT proxy_id FROM do_accounts WHERE lifecycle_status <> 'closed'
             UNION ALL SELECT json_extract(data_json, '$.config.proxyId')
                       FROM icloud_accounts WHERE json_valid(data_json)",
        )?;
        for row in stmt.query_map([], |r| r.get::<_, Option<String>>(0))? {
            if let Some(id) = row?.filter(|s| !s.is_empty()) {
                ids.insert(id);
            }
        }
        if network.mode == NetworkMode::Relay {
            if let Some(ref relay_id) = network.relay_proxy_id {
                if !relay_id.is_empty() {
                    ids.insert(relay_id.clone());
                }
            }
        }
        Ok(ids)
    }

    pub fn binding_labels_for_proxy(
        &self,
        proxy_id: &str,
        network: &NetworkConfig,
    ) -> Result<Vec<String>, CoreError> {
        let mut labels = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT name FROM groups WHERE proxy_id = ?1 ORDER BY sort_order, id")?;
            for row in stmt.query_map([proxy_id], |r| r.get::<_, String>(0))? {
                labels.push(format!("分组「{}」", row?));
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, config_json FROM temporary_windows WHERE proxy_id = ?1 ORDER BY rowid",
            )?;
            for row in stmt.query_map([proxy_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })? {
                let (id, cfg_json) = row?;
                let name = serde_json::from_str::<serde_json::Value>(&cfg_json)
                    .ok()
                    .and_then(|v| {
                        v.get("name")
                            .and_then(|n| n.as_str())
                            .map(ToString::to_string)
                    })
                    .unwrap_or(id);
                labels.push(format!("临时窗口「{name}」"));
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT display_name FROM icloud_accounts
                 WHERE json_valid(data_json) AND json_extract(data_json, '$.config.proxyId') = ?1
                 ORDER BY sort_order, id",
            )?;
            for row in stmt.query_map([proxy_id], |r| r.get::<_, String>(0))? {
                labels.push(format!("iCloud 账号「{}」", row?));
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT name FROM do_accounts WHERE proxy_id = ?1 AND lifecycle_status <> 'closed' ORDER BY sort_order, id",
            )?;
            for row in stmt.query_map([proxy_id], |r| r.get::<_, String>(0))? {
                labels.push(format!("DO 账号「{}」", row?));
            }
        }
        if network.mode == NetworkMode::Relay && network.relay_proxy_id.as_deref() == Some(proxy_id)
        {
            labels.push("网络中转".into());
        }
        Ok(labels)
    }

    pub fn save_group_detected_region(
        &self,
        group_id: &str,
        proxy_id: &str,
        timezone: Option<&str>,
        locale: Option<&str>,
    ) -> Result<bool, CoreError> {
        let changed = self.conn.execute(
            "UPDATE groups
             SET timezone = COALESCE(timezone, ?1),
                 locale = COALESCE(locale, ?2)
             WHERE id = ?3 AND proxy_id = ?4 AND timezone_manual = 0",
            params![timezone, locale, group_id, proxy_id],
        )?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // P2 接码邮箱设置、账号登录凭据与套餐/优惠持久化
    // -------------------------------------------------------------------------

    fn read_mail_settings_row(&self) -> Result<Option<MailSettingsRow>, CoreError> {
        self.conn
            .query_row(
                "SELECT imap_host, imap_port, imap_tls, imap_user, imap_sealed_password,
                        auto_relogin_default, relogin_headless
                 FROM mail_settings WHERE singleton_id = 1",
                [],
                |r| {
                    Ok(MailSettingsRow {
                        imap_host: r.get(0)?,
                        imap_port: r.get(1)?,
                        imap_tls: r.get(2)?,
                        imap_user: r.get(3)?,
                        imap_sealed_password: r.get(4)?,
                        auto_relogin_default: r.get(5)?,
                        relogin_headless: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn get_mail_settings(&self, sealing: &SealingBox) -> Result<MailSettingsDto, CoreError> {
        let Some(row) = self.read_mail_settings_row()? else {
            return Ok(MailSettingsDto {
                imap_host: None,
                imap_port: 993,
                imap_tls: true,
                imap_user: None,
                imap_password_configured: false,
                auto_relogin_default: false,
                relogin_headless: None,
            });
        };
        let has_pw = row
            .imap_sealed_password
            .as_deref()
            .and_then(|s| sealing.unseal_imap_password(s))
            .is_some_and(|p| !p.is_empty());
        Ok(MailSettingsDto {
            imap_host: row.imap_host,
            imap_port: u16::try_from(row.imap_port).unwrap_or(993),
            imap_tls: row.imap_tls != 0,
            imap_user: row.imap_user,
            imap_password_configured: has_pw,
            auto_relogin_default: row.auto_relogin_default != 0,
            relogin_headless: row.relogin_headless.map(|v| v != 0),
        })
    }

    pub fn get_imap_secret_config(
        &self,
        sealing: &SealingBox,
    ) -> Result<Option<ImapConfig>, CoreError> {
        let Some(row) = self.read_mail_settings_row()? else {
            return Ok(None);
        };
        let (Some(host), Some(user), Some(sealed_pw)) =
            (row.imap_host, row.imap_user, row.imap_sealed_password)
        else {
            return Ok(None);
        };
        let Some(password) = sealing.unseal_imap_password(&sealed_pw) else {
            return Ok(None);
        };
        if host.trim().is_empty() || user.trim().is_empty() || password.is_empty() {
            return Ok(None);
        }
        Ok(Some(ImapConfig {
            host,
            port: u16::try_from(row.imap_port).unwrap_or(993),
            tls: row.imap_tls != 0,
            user,
            password,
        }))
    }

    pub fn update_mail_settings(
        &self,
        sealing: &SealingBox,
        patch: &MailSettingsPatch,
    ) -> Result<MailSettingsDto, CoreError> {
        let current = self.read_mail_settings_row()?.unwrap_or(MailSettingsRow {
            imap_host: None,
            imap_port: 993,
            imap_tls: 1,
            imap_user: None,
            imap_sealed_password: None,
            auto_relogin_default: 0,
            relogin_headless: None,
        });

        let next_host = match &patch.imap_host {
            None => current.imap_host.clone(),
            Some(None) => None,
            Some(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else if trimmed.len() > 255
                    || trimmed
                        .chars()
                        .any(|c| c.is_whitespace() || c == '\r' || c == '\n' || c == '\0')
                {
                    return Err(CoreError::validation("IMAP 服务器地址格式无效"));
                } else {
                    Some(trimmed.to_string())
                }
            }
        };

        let next_port = match patch.imap_port {
            None => u16::try_from(current.imap_port).unwrap_or(993),
            Some(0) => {
                return Err(CoreError::validation(
                    "imapPort 必须是 1 到 65535 之间的整数",
                ))
            }
            Some(p) => p,
        };

        let next_tls = patch.imap_tls.unwrap_or(current.imap_tls != 0);

        let next_user = match &patch.imap_user {
            None => current.imap_user.clone(),
            Some(None) => None,
            Some(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else if trimmed.len() > 320
                    || trimmed.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
                {
                    return Err(CoreError::validation("IMAP 邮箱账号格式无效"));
                } else {
                    Some(trimmed.to_string())
                }
            }
        };

        let eq_opt_ci = |a: Option<&str>, b: Option<&str>| match (a, b) {
            (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
            (None, None) => true,
            _ => false,
        };
        let endpoint_changed = !eq_opt_ci(current.imap_host.as_deref(), next_host.as_deref())
            || u16::try_from(current.imap_port).unwrap_or(993) != next_port
            || (current.imap_tls != 0) != next_tls
            || !eq_opt_ci(current.imap_user.as_deref(), next_user.as_deref());

        let next_sealed_pw = match &patch.imap_password {
            None => {
                // [F8] 仅当主机、端口、TLS 与用户名均未变化时才复用已保存授权码，目标端变化要求重新输入。
                if endpoint_changed {
                    None
                } else {
                    current.imap_sealed_password
                }
            }
            Some(None) => None,
            Some(Some(pw)) if pw.is_empty() => None,
            Some(Some(pw)) => {
                if pw.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                    return Err(CoreError::validation("IMAP 授权码不能包含换行符"));
                }
                Some(sealing.seal_imap_password(pw)?)
            }
        };

        let next_auto_relogin = patch
            .auto_relogin_default
            .unwrap_or(current.auto_relogin_default != 0);
        let next_headless = match patch.relogin_headless {
            None => current.relogin_headless,
            Some(None) => None,
            Some(Some(v)) => Some(i64::from(v)),
        };

        let now = now_iso();
        self.conn.execute(
            "INSERT INTO mail_settings(
               singleton_id, imap_host, imap_port, imap_tls, imap_user, imap_sealed_password,
               auto_relogin_default, relogin_headless, updated_at
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(singleton_id) DO UPDATE SET
               imap_host = excluded.imap_host,
               imap_port = excluded.imap_port,
               imap_tls = excluded.imap_tls,
               imap_user = excluded.imap_user,
               imap_sealed_password = excluded.imap_sealed_password,
               auto_relogin_default = excluded.auto_relogin_default,
               relogin_headless = excluded.relogin_headless,
               updated_at = excluded.updated_at",
            params![
                next_host,
                i64::from(next_port),
                i64::from(next_tls),
                next_user,
                next_sealed_pw,
                i64::from(next_auto_relogin),
                next_headless,
                now,
            ],
        )?;
        self.get_mail_settings(sealing)
    }

    pub fn set_account_credentials_full(
        &self,
        sealing: &SealingBox,
        input: &AccountCredentialsInput,
    ) -> Result<AccountView, CoreError> {
        let id = input.id.trim();
        if id.is_empty() {
            return Err(CoreError::validation("id 不能为空"));
        }
        if self.get_account(id, sealing)?.is_none() {
            return Err(CoreError::not_found("账号不存在"));
        }

        let next_email: Option<Option<String>> = match &input.email {
            None => None,
            Some(None) => Some(None),
            Some(Some(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    Some(None)
                } else {
                    let valid = trimmed
                        .split_once('@')
                        .is_some_and(|(l, d)| !l.is_empty() && !d.is_empty() && d.contains('.'))
                        && !trimmed.chars().any(char::is_whitespace);
                    if !valid {
                        return Err(CoreError::validation("邮箱格式无效"));
                    }
                    Some(Some(trimmed.to_string()))
                }
            }
        };

        if input.password.is_some() || input.totp_secret.is_some() {
            let existing: Option<(Option<String>, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT sealed_password, sealed_totp_secret
                     FROM account_credentials WHERE account_id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let mut next_pw = existing.as_ref().and_then(|e| e.0.clone());
            let mut next_totp = existing.as_ref().and_then(|e| e.1.clone());

            if let Some(ref pw_opt) = input.password {
                next_pw = match pw_opt {
                    None => None,
                    Some(pw) if pw.is_empty() => None,
                    Some(pw) => {
                        if pw.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                            return Err(CoreError::validation("账号密码不能包含换行符"));
                        }
                        Some(sealing.seal_account_password(id, pw)?)
                    }
                };
            }
            if let Some(ref totp_opt) = input.totp_secret {
                next_totp = match totp_opt {
                    None => None,
                    Some(secret) if secret.trim().is_empty() => None,
                    Some(secret) => {
                        let normalized = normalize_totp_secret(secret)?;
                        Some(sealing.seal_account_totp(id, &normalized)?)
                    }
                };
            }

            if next_pw.is_none() && next_totp.is_none() {
                self.conn.execute(
                    "DELETE FROM account_credentials WHERE account_id = ?1",
                    [id],
                )?;
            } else {
                let now = now_iso();
                self.conn.execute(
                    "INSERT INTO account_credentials(account_id, sealed_password, sealed_totp_secret, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(account_id) DO UPDATE SET
                       sealed_password = excluded.sealed_password,
                       sealed_totp_secret = excluded.sealed_totp_secret,
                       updated_at = excluded.updated_at",
                    params![id, next_pw, next_totp, now],
                )?;
            }
        }

        if let Some(email_val) = next_email {
            self.conn.execute(
                "UPDATE accounts SET email = ?1 WHERE id = ?2",
                params![email_val, id],
            )?;
        }

        self.get_account(id, sealing)?
            .ok_or_else(|| CoreError::internal("更新账号凭据后未能读取记录"))
    }

    pub fn get_access_token_with_sealed(
        &self,
        sealing: &SealingBox,
        account_id: &str,
    ) -> Result<Option<(String, String)>, CoreError> {
        let row: Option<(Option<String>, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT p.sealed_token,
                        s.state = 'ok' AND lower(trim(s.email)) <> lower(trim(a.email)) AS identity_changed
                 FROM account_plans p
                 JOIN accounts a ON a.id = p.account_id
                 LEFT JOIN account_status s ON s.account_id = p.account_id
                 WHERE p.account_id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((Some(sealed), identity_changed)) = row else {
            return Ok(None);
        };
        if identity_changed == Some(1) {
            return Ok(None);
        }
        let Some(token) = sealing.unseal_access_token(account_id, &sealed) else {
            return Ok(None);
        };
        Ok(Some((sealed, token)))
    }

    pub fn get_account_plan_summary(
        &self,
        account_id: &str,
    ) -> Result<AccountPlanSummaryDto, CoreError> {
        struct PlanRow {
            plan_type: Option<String>,
            checked_at: Option<String>,
            check_detail: Option<String>,
            identity_changed: Option<i64>,
        }
        let row = self
            .conn
            .query_row(
                "SELECT p.plan_type, p.checked_at, p.check_detail,
                        s.state = 'ok' AND lower(trim(s.email)) <> lower(trim(a.email)) AS identity_changed
                 FROM account_plans p
                 JOIN accounts a ON a.id = p.account_id
                 LEFT JOIN account_status s ON s.account_id = p.account_id
                 WHERE p.account_id = ?1",
                [account_id],
                |r| {
                    Ok(PlanRow {
                        plan_type: r.get(0)?,
                        checked_at: r.get(1)?,
                        check_detail: r.get(2)?,
                        identity_changed: r.get(3)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(AccountPlanSummaryDto {
                plan_type: None,
                plan_checked_at: None,
                plan_check_detail: None,
            });
        };
        if row.identity_changed == Some(1) {
            return Ok(AccountPlanSummaryDto {
                plan_type: None,
                plan_checked_at: None,
                plan_check_detail: Some("登录账号已变更，请先巡检".into()),
            });
        }
        Ok(AccountPlanSummaryDto {
            plan_type: row.plan_type,
            plan_checked_at: row.checked_at,
            plan_check_detail: row.check_detail,
        })
    }

    /// 持久化套餐查询结果：当 `plan_type` 为 `None`（例如 HTTP 403 / 限流 / 网络失败）时，
    /// 保留上次可信 `plan_type` 与 `checked_at`，仅更新 `check_detail`。
    pub fn save_plan(
        &self,
        account_id: &str,
        expected_sealed: &str,
        plan_type: Option<&str>,
        detail: Option<&str>,
    ) -> Result<bool, CoreError> {
        let identity_changed: Option<i64> = self
            .conn
            .query_row(
                "SELECT s.state = 'ok' AND lower(trim(s.email)) <> lower(trim(a.email))
                 FROM account_plans p
                 JOIN accounts a ON a.id = p.account_id
                 LEFT JOIN account_status s ON s.account_id = p.account_id
                 WHERE p.account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if identity_changed == Some(1) {
            return Ok(false);
        }
        let now = now_iso();
        let changed = self.conn.execute(
            "UPDATE account_plans
             SET plan_type = COALESCE(?1, plan_type),
                 checked_at = CASE WHEN ?1 IS NULL THEN checked_at ELSE ?2 END,
                 check_detail = ?3
             WHERE account_id = ?4 AND sealed_token = ?5",
            params![plan_type, now, detail, account_id, expected_sealed],
        )?;
        Ok(changed > 0)
    }

    pub fn set_cached_promo(
        &self,
        account_id: &str,
        promo: &PromoCheckOutcome,
    ) -> Result<AccountPromoSummaryDto, CoreError> {
        let existing: Option<(Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT promo_eligibility, promo_checked_at FROM account_status WHERE account_id = ?1",
                [account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let prev_elig = existing.as_ref().and_then(|e| e.0.as_deref());
        let prev_checked = existing.as_ref().and_then(|e| e.1.clone());
        let now = now_iso();

        let (next_elig, next_checked, next_stale, next_detail) = if promo.ok {
            (promo.eligibility.clone(), Some(now), false, None)
        } else {
            let merged = merge_partial_eligibility(prev_elig, promo.eligibility.as_deref());
            let checked = if promo.eligibility.is_some() {
                Some(now)
            } else {
                prev_checked
            };
            (merged, checked, true, promo.detail.clone())
        };

        self.conn.execute(
            "INSERT INTO account_status(
               account_id, promo_eligibility, promo_checked_at, promo_stale, promo_check_detail
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id) DO UPDATE SET
               promo_eligibility = excluded.promo_eligibility,
               promo_checked_at = excluded.promo_checked_at,
               promo_stale = excluded.promo_stale,
               promo_check_detail = excluded.promo_check_detail",
            params![
                account_id,
                next_elig,
                next_checked,
                i64::from(next_stale),
                next_detail,
            ],
        )?;

        Ok(AccountPromoSummaryDto {
            promo_eligibility: next_elig,
            promo_checked_at: next_checked,
            promo_stale: next_stale,
            promo_check_detail: next_detail,
        })
    }

    // -------------------------------------------------------------------------
    // P3a 账号状态、Token 绑定、浏览器环境与临时窗口持久化
    // -------------------------------------------------------------------------

    pub fn update_account_profile_identity(
        &self,
        account_id: &str,
        email: Option<&str>,
        gpt_name: Option<&str>,
    ) -> Result<bool, CoreError> {
        let email_val = normalize_optional_str(email);
        let name_val = normalize_optional_str(gpt_name);
        if email_val.is_none() && name_val.is_none() {
            return Ok(false);
        }
        let changed = self.conn.execute(
            "UPDATE accounts
             SET email = COALESCE(?1, email),
                 gpt_name = COALESCE(?2, gpt_name)
             WHERE id = ?3",
            params![email_val, name_val, account_id],
        )?;
        Ok(changed > 0)
    }

    pub fn get_account_status(
        &self,
        account_id: &str,
    ) -> Result<Option<crate::browser::AccountStatusRecord>, CoreError> {
        self.conn
            .query_row(
                "SELECT state, email, detail, checked_at,
                        last_check_state, last_check_detail,
                        confirmed_state, confirmed_at,
                        consecutive_unknowns, unknown_since, stale,
                        promo_eligibility, promo_checked_at, promo_stale, promo_check_detail
                 FROM account_status WHERE account_id = ?1",
                [account_id],
                status_record_from_row,
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn list_all_account_statuses(
        &self,
    ) -> Result<BTreeMap<String, crate::browser::AccountStatusRecord>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT s.account_id, s.state, s.email, s.detail, s.checked_at,
                    s.last_check_state, s.last_check_detail,
                    s.confirmed_state, s.confirmed_at,
                    s.consecutive_unknowns, s.unknown_since, s.stale,
                    s.promo_eligibility, s.promo_checked_at, s.promo_stale, s.promo_check_detail
             FROM account_status s
             JOIN accounts a ON a.id = s.account_id
             ORDER BY a.sort_order, a.id",
        )?;
        let mut out = BTreeMap::new();
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let state: Option<String> = row.get(1)?;
            let rec = crate::browser::AccountStatusRecord {
                logged_in: state.as_deref() == Some("ok"),
                state,
                email: row.get(2)?,
                detail: row.get(3)?,
                checked_at: row.get(4)?,
                last_check_state: row.get(5)?,
                last_check_detail: row.get(6)?,
                confirmed_state: row.get(7)?,
                confirmed_at: row.get(8)?,
                consecutive_unknowns: row.get::<_, Option<u32>>(9)?.unwrap_or(0),
                unknown_since: row.get(10)?,
                stale: row
                    .get::<_, Option<i64>>(11)?
                    .map(|v| v != 0)
                    .unwrap_or(true),
                promo_eligibility: row.get(12)?,
                promo_checked_at: row.get(13)?,
                promo_stale: row
                    .get::<_, Option<i64>>(14)?
                    .map(|v| v != 0)
                    .unwrap_or(false),
                promo_check_detail: row.get(15)?,
            };
            Ok((id, rec))
        })?;
        for row in rows {
            let (id, rec) = row?;
            out.insert(id, rec);
        }
        Ok(out)
    }

    pub fn save_account_status(
        &self,
        account_id: &str,
        record: &crate::browser::AccountStatusRecord,
    ) -> Result<(), CoreError> {
        self.conn.execute(
            "INSERT INTO account_status(
               account_id, state, email, detail, checked_at,
               last_check_state, last_check_detail, confirmed_state, confirmed_at,
               consecutive_unknowns, unknown_since, stale,
               promo_eligibility, promo_checked_at, promo_stale, promo_check_detail
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(account_id) DO UPDATE SET
               state = excluded.state,
               email = excluded.email,
               detail = excluded.detail,
               checked_at = excluded.checked_at,
               last_check_state = excluded.last_check_state,
               last_check_detail = excluded.last_check_detail,
               confirmed_state = excluded.confirmed_state,
               confirmed_at = excluded.confirmed_at,
               consecutive_unknowns = excluded.consecutive_unknowns,
               unknown_since = excluded.unknown_since,
               stale = excluded.stale,
               promo_eligibility = excluded.promo_eligibility,
               promo_checked_at = excluded.promo_checked_at,
               promo_stale = excluded.promo_stale,
               promo_check_detail = excluded.promo_check_detail",
            params![
                account_id,
                record.state,
                record.email,
                record.detail,
                record.checked_at,
                record.last_check_state,
                record.last_check_detail,
                record.confirmed_state,
                record.confirmed_at,
                record.consecutive_unknowns,
                record.unknown_since,
                i64::from(record.stale),
                record.promo_eligibility,
                record.promo_checked_at,
                i64::from(record.promo_stale),
                record.promo_check_detail,
            ],
        )?;
        Ok(())
    }

    /// 仅当 `accounts.email` 与本次核验邮箱一致时保存加密 `accessToken`，返回密文供后续 `save_plan` 校验。
    /// 若库中已存密文解密后与本次明文完全相同，直接复用原密文，避免打断并发在途套餐/优惠查询的 CAS 回写。
    pub fn save_access_token_for_email(
        &self,
        sealing: &SealingBox,
        account_id: &str,
        expected_email: &str,
        token: &str,
    ) -> Result<Option<String>, CoreError> {
        let email = expected_email.trim();
        if email.is_empty() || token.trim().is_empty() {
            return Ok(None);
        }
        let matched: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT p.sealed_token
                 FROM accounts a
                 LEFT JOIN account_plans p ON p.account_id = a.id
                 WHERE a.id = ?1 AND lower(trim(coalesce(a.email, ''))) = lower(trim(?2))",
                params![account_id, email],
                |row| row.get(0),
            )
            .optional()?;
        let Some(existing_sealed) = matched else {
            return Ok(None);
        };
        if let Some(existing) = existing_sealed.filter(|s| !s.is_empty()) {
            if sealing
                .unseal_access_token(account_id, &existing)
                .as_deref()
                == Some(token)
            {
                return Ok(Some(existing));
            }
        }
        let sealed = sealing.seal_access_token(account_id, token)?;
        self.conn.execute(
            "INSERT INTO account_plans(account_id, sealed_token)
             VALUES (?1, ?2)
             ON CONFLICT(account_id) DO UPDATE SET sealed_token = excluded.sealed_token",
            params![account_id, sealed],
        )?;
        Ok(Some(sealed))
    }

    /// 清除已失效会话的 `sealed_token`，若此前有缓存套餐则保留套餐并提示“会话已失效，请巡检后重新查询”。
    pub fn clear_access_token(&self, account_id: &str) -> Result<(), CoreError> {
        self.conn.execute(
            "UPDATE account_plans
             SET sealed_token = NULL,
                 check_detail = CASE
                   WHEN plan_type IS NOT NULL THEN '会话已失效，请巡检后重新查询'
                   ELSE check_detail
                 END
             WHERE account_id = ?1",
            [account_id],
        )?;
        Ok(())
    }

    // --- 账号浏览器环境配置（乐观版本控制） ---

    pub fn get_account_environment(
        &self,
        account_id: &str,
    ) -> Result<Option<crate::dto::EnvironmentConfigurationDto>, CoreError> {
        self.conn
            .query_row(
                "SELECT account_id, mode, locale, timezone, version, updated_at
                 FROM account_environments WHERE account_id = ?1",
                [account_id],
                |row| {
                    Ok(crate::dto::EnvironmentConfigurationDto {
                        account_id: row.get(0)?,
                        mode: row.get(1)?,
                        locale: row.get(2)?,
                        timezone: row.get(3)?,
                        version: row.get::<_, u32>(4)?,
                        updated_at: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn update_account_environment(
        &self,
        account_id: &str,
        locale: &str,
        timezone: &str,
        expected_version: u32,
    ) -> Result<crate::dto::EnvironmentConfigurationDto, CoreError> {
        let now = now_iso();
        let current = self.get_account_environment(account_id)?;
        let current_version = current.as_ref().map(|c| c.version).unwrap_or(0);
        if current_version != expected_version {
            return Err(CoreError::conflict(
                "环境配置已被其它操作更新，请刷新后重试",
            ));
        }
        let next_version = current_version + 1;
        if current.is_some() {
            let changed = self.conn.execute(
                "UPDATE account_environments
                 SET mode = 'fixed', locale = ?1, timezone = ?2, version = ?3, updated_at = ?4
                 WHERE account_id = ?5 AND version = ?6",
                params![
                    locale,
                    timezone,
                    next_version,
                    now,
                    account_id,
                    expected_version
                ],
            )?;
            if changed == 0 {
                return Err(CoreError::conflict(
                    "环境配置已被其它操作更新，请刷新后重试",
                ));
            }
        } else {
            self.conn.execute(
                "INSERT INTO account_environments(account_id, mode, locale, timezone, version, updated_at)
                 VALUES (?1, 'fixed', ?2, ?3, ?4, ?5)",
                params![account_id, locale, timezone, next_version, now],
            )?;
        }
        self.get_account_environment(account_id)?
            .ok_or_else(|| CoreError::internal("更新环境配置后未能读取记录"))
    }

    pub fn reset_account_environment(
        &self,
        account_id: &str,
        expected_version: u32,
    ) -> Result<crate::dto::EnvironmentConfigurationDto, CoreError> {
        let now = now_iso();
        let current = self.get_account_environment(account_id)?;
        let current_version = current.as_ref().map(|c| c.version).unwrap_or(0);
        if current_version != expected_version {
            return Err(CoreError::conflict(
                "环境配置已被其它操作更新，请刷新后重试",
            ));
        }
        let next_version = current_version + 1;
        if current.is_some() {
            let changed = self.conn.execute(
                "UPDATE account_environments
                 SET mode = 'inherit', locale = NULL, timezone = NULL, version = ?1, updated_at = ?2
                 WHERE account_id = ?3 AND version = ?4",
                params![next_version, now, account_id, expected_version],
            )?;
            if changed == 0 {
                return Err(CoreError::conflict(
                    "环境配置已被其它操作更新，请刷新后重试",
                ));
            }
        } else {
            self.conn.execute(
                "INSERT INTO account_environments(account_id, mode, locale, timezone, version, updated_at)
                 VALUES (?1, 'inherit', NULL, NULL, ?2, ?3)",
                params![account_id, next_version, now],
            )?;
        }
        self.get_account_environment(account_id)?
            .ok_or_else(|| CoreError::internal("重置环境配置后未能读取记录"))
    }

    // --- 临时窗口、分组、回收站与主页预设 ---

    pub fn list_temporary_window_groups(
        &self,
    ) -> Result<Vec<crate::dto::TemporaryWindowGroupDto>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, sort_order, created_at, updated_at
             FROM temporary_window_groups
             ORDER BY sort_order ASC, created_at ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(crate::dto::TemporaryWindowGroupDto {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    sort_order: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_temporary_window_group(
        &self,
        id: &str,
    ) -> Result<Option<crate::dto::TemporaryWindowGroupDto>, CoreError> {
        self.conn
            .query_row(
                "SELECT id, name, sort_order, created_at, updated_at
                 FROM temporary_window_groups WHERE id = ?1",
                [id],
                |row| {
                    Ok(crate::dto::TemporaryWindowGroupDto {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        sort_order: row.get(2)?,
                        created_at: row.get(3)?,
                        updated_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn temporary_window_group_exists(&self, id: &str) -> Result<bool, CoreError> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM temporary_window_groups WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn has_temporary_windows_in_group(&self, id: &str) -> Result<bool, CoreError> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM temporary_windows WHERE group_id = ?1 LIMIT 1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn create_temporary_window_group(
        &mut self,
        id: &str,
        name: &str,
        now: &str,
    ) -> Result<crate::dto::TemporaryWindowGroupDto, CoreError> {
        let tx = self.conn.transaction()?;
        let max_order: i32 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) FROM temporary_window_groups",
            [],
            |r| r.get(0),
        )?;
        let sort_order = max_order.saturating_add(1);
        tx.execute(
            "INSERT INTO temporary_window_groups(id, name, sort_order, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, sort_order, now, now],
        )
        .map_err(|err| {
            if err.to_string().contains("UNIQUE") {
                CoreError::validation("分组名称已存在")
            } else {
                CoreError::from(err)
            }
        })?;
        tx.commit()?;
        Ok(crate::dto::TemporaryWindowGroupDto {
            id: id.to_string(),
            name: name.to_string(),
            sort_order,
            created_at: now.to_string(),
            updated_at: now.to_string(),
        })
    }

    pub fn rename_temporary_window_group(
        &self,
        id: &str,
        name: &str,
        now: &str,
    ) -> Result<Option<crate::dto::TemporaryWindowGroupDto>, CoreError> {
        let changed = self
            .conn
            .execute(
                "UPDATE temporary_window_groups SET name = ?1, updated_at = ?2 WHERE id = ?3",
                params![name, now, id],
            )
            .map_err(|err| {
                if err.to_string().contains("UNIQUE") {
                    CoreError::validation("分组名称已存在")
                } else {
                    CoreError::from(err)
                }
            })?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_temporary_window_group(id)
    }

    pub fn remove_temporary_window_group(&self, id: &str) -> Result<bool, CoreError> {
        // ON DELETE SET NULL 自动将所属窗口的 group_id 置为 NULL（未分组）
        let changed = self
            .conn
            .execute("DELETE FROM temporary_window_groups WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    pub fn move_temporary_windows_to_group(
        &mut self,
        ids: &[String],
        group_id: Option<&str>,
    ) -> Result<usize, CoreError> {
        let tx = self.conn.transaction()?;
        let mut updated = 0usize;
        {
            let mut stmt =
                tx.prepare("UPDATE temporary_windows SET group_id = ?1 WHERE id = ?2")?;
            for id in ids {
                updated += stmt.execute(params![group_id, id])?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn list_temporary_windows(
        &self,
    ) -> Result<Vec<crate::browser::StoredTemporaryWindow>, CoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT group_id, config_json FROM temporary_windows ORDER BY rowid")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (group_id, raw) in rows {
            let mut parsed: crate::browser::StoredTemporaryWindow = serde_json::from_str(&raw)
                .map_err(|e| CoreError::internal(format!("解析临时窗口配置失败：{e}")))?;
            // group_id 列是权威来源（删除分组时 ON DELETE SET NULL 直接维护该列）
            parsed.group_id = group_id.filter(|g| !g.is_empty());
            out.push(parsed);
        }
        Ok(out)
    }

    pub fn get_temporary_window(
        &self,
        id: &str,
    ) -> Result<Option<crate::browser::StoredTemporaryWindow>, CoreError> {
        let row: Option<(Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT group_id, config_json FROM temporary_windows WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match row {
            Some((group_id, s)) => {
                let mut parsed: crate::browser::StoredTemporaryWindow = serde_json::from_str(&s)
                    .map_err(|e| CoreError::internal(format!("解析临时窗口配置失败：{e}")))?;
                parsed.group_id = group_id.filter(|g| !g.is_empty());
                Ok(Some(parsed))
            }
            None => Ok(None),
        }
    }

    pub fn save_temporary_window(
        &self,
        value: &crate::browser::StoredTemporaryWindow,
    ) -> Result<(), CoreError> {
        let json_str = serde_json::to_string(value)
            .map_err(|e| CoreError::internal(format!("序列化临时窗口配置失败：{e}")))?;
        self.conn.execute(
            "INSERT INTO temporary_windows(id, proxy_id, group_id, config_json) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               proxy_id = excluded.proxy_id,
               group_id = excluded.group_id,
               config_json = excluded.config_json",
            params![value.id, value.proxy_id, value.group_id, json_str],
        )?;
        Ok(())
    }

    /// 仅更新运行期探测/清理产生的 `config_json`，保留数据库当前 `group_id` 列，
    /// 避免并发 `move_to_group` / `remove_group` 被回写覆盖或触发外键冲突。
    pub fn save_temporary_window_preserving_group(
        &self,
        value: &crate::browser::StoredTemporaryWindow,
    ) -> Result<Option<String>, CoreError> {
        let current_group: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT group_id FROM temporary_windows WHERE id = ?1",
                [&value.id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(group_id) = current_group else {
            return Ok(None);
        };
        let mut synced = value.clone();
        synced.group_id = group_id.clone().filter(|g| !g.is_empty());
        let json_str = serde_json::to_string(&synced)
            .map_err(|e| CoreError::internal(format!("序列化临时窗口配置失败：{e}")))?;
        self.conn.execute(
            "UPDATE temporary_windows SET config_json = ?1 WHERE id = ?2",
            params![json_str, value.id],
        )?;
        Ok(synced.group_id)
    }

    pub fn list_temporary_window_trash(
        &self,
    ) -> Result<Vec<crate::browser::StoredTemporaryWindowTrash>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, deleted_at, proxy_name_snapshot, config_json
             FROM temporary_windows_trash
             ORDER BY deleted_at DESC, rowid DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, deleted_at, proxy_name_snapshot, raw) in rows {
            let config = serde_json::from_str(&raw)
                .map_err(|e| CoreError::internal(format!("解析回收站临时窗口失败：{e}")))?;
            out.push(crate::browser::StoredTemporaryWindowTrash {
                id,
                deleted_at,
                proxy_name_snapshot,
                config,
            });
        }
        Ok(out)
    }

    pub fn get_temporary_window_trash(
        &self,
        id: &str,
    ) -> Result<Option<crate::browser::StoredTemporaryWindowTrash>, CoreError> {
        let row: Option<(String, String, Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT id, deleted_at, proxy_name_snapshot, config_json
                 FROM temporary_windows_trash WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, deleted_at, proxy_name_snapshot, raw)) = row else {
            return Ok(None);
        };
        let config = serde_json::from_str(&raw)
            .map_err(|e| CoreError::internal(format!("解析回收站临时窗口失败：{e}")))?;
        Ok(Some(crate::browser::StoredTemporaryWindowTrash {
            id,
            deleted_at,
            proxy_name_snapshot,
            config,
        }))
    }

    pub fn move_temporary_window_to_trash(
        &mut self,
        id: &str,
        deleted_at: &str,
        proxy_name_snapshot: Option<&str>,
        config: &crate::browser::StoredTemporaryWindow,
    ) -> Result<(), CoreError> {
        let json_str = serde_json::to_string(config)
            .map_err(|e| CoreError::internal(format!("序列化临时窗口配置失败：{e}")))?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO temporary_windows_trash(id, deleted_at, proxy_name_snapshot, config_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
               deleted_at = excluded.deleted_at,
               proxy_name_snapshot = excluded.proxy_name_snapshot,
               config_json = excluded.config_json",
            params![id, deleted_at, proxy_name_snapshot, json_str],
        )?;
        tx.execute("DELETE FROM temporary_windows WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn restore_temporary_window_from_trash(
        &mut self,
        id: &str,
        value: &crate::browser::StoredTemporaryWindow,
    ) -> Result<(), CoreError> {
        let json_str = serde_json::to_string(value)
            .map_err(|e| CoreError::internal(format!("序列化临时窗口配置失败：{e}")))?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO temporary_windows(id, proxy_id, group_id, config_json) VALUES (?1, ?2, ?3, ?4)",
            params![value.id, value.proxy_id, value.group_id, json_str],
        )?;
        tx.execute("DELETE FROM temporary_windows_trash WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn mark_temporary_window_trash_purging(&self, id: &str) -> Result<bool, CoreError> {
        let Some(mut entry) = self.get_temporary_window_trash(id)? else {
            return Ok(false);
        };
        if entry.config.purging == Some(true) {
            return Ok(true);
        }
        entry.config.purging = Some(true);
        let json_str = serde_json::to_string(&entry.config)
            .map_err(|e| CoreError::internal(format!("序列化回收站配置失败：{e}")))?;
        self.conn.execute(
            "UPDATE temporary_windows_trash SET config_json = ?1 WHERE id = ?2",
            params![json_str, id],
        )?;
        Ok(true)
    }

    pub fn remove_temporary_window_trash(&self, id: &str) -> Result<bool, CoreError> {
        let changed = self
            .conn
            .execute("DELETE FROM temporary_windows_trash WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    pub fn list_homepage_presets(
        &self,
    ) -> Result<Vec<crate::dto::TemporaryWindowHomepagePresetDto>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, label, url, created_at
             FROM temporary_window_homepage_presets
             ORDER BY sort_order ASC, created_at ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(crate::dto::TemporaryWindowHomepagePresetDto {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    url: row.get(2)?,
                    created_at: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn add_homepage_preset(
        &mut self,
        id: &str,
        label: &str,
        url: &str,
        created_at: &str,
    ) -> Result<Vec<crate::dto::TemporaryWindowHomepagePresetDto>, CoreError> {
        let tx = self.conn.transaction()?;
        let max_order: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) FROM temporary_window_homepage_presets",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO temporary_window_homepage_presets(id, label, url, sort_order, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, label, url, max_order + 1, created_at],
        )?;
        tx.commit()?;
        self.list_homepage_presets()
    }

    pub fn remove_homepage_preset(
        &self,
        id: &str,
    ) -> Result<(bool, Vec<crate::dto::TemporaryWindowHomepagePresetDto>), CoreError> {
        let changed = self.conn.execute(
            "DELETE FROM temporary_window_homepage_presets WHERE id = ?1",
            [id],
        )?;
        Ok((changed > 0, self.list_homepage_presets()?))
    }

    pub fn read_scheduler_summary(&self) -> Result<CoreSchedulerStateDto, CoreError> {
        let settings = self.get_settings()?;
        let mut stmt = self.conn.prepare(
            "SELECT account_id, next_at, last_at, last_result_json
             FROM scheduler_state ORDER BY account_id",
        )?;
        let mut accounts = BTreeMap::new();
        let mut last_results = BTreeMap::new();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        for row in rows {
            let (account_id, next_at, last_at, last_result_json) = row?;
            accounts.insert(
                account_id.clone(),
                SchedulerAccountSummaryDto {
                    next_at,
                    last_at,
                    busy: false,
                },
            );
            if let Some(raw) = last_result_json {
                if let Ok(parsed) = serde_json::from_str::<JsonValue>(&raw) {
                    last_results.insert(account_id, parsed);
                }
            }
        }
        Ok(CoreSchedulerStateDto {
            running: false,
            enabled: settings.scheduler_enabled,
            accounts,
            last_results,
        })
    }

    pub fn list_bootstrap_operations(
        &self,
    ) -> Result<(Vec<OperationDto>, Vec<OperationDto>), CoreError> {
        let active = self.list_operations(200, false)?;
        let mut merged: HashMap<String, OperationDto> = HashMap::new();
        for op in self.list_operations(100, true)? {
            merged.insert(op.id.clone(), op);
        }
        for op in self.list_latest_account_runs()? {
            merged.insert(op.id.clone(), op);
        }
        for op in self.list_latest_account_checks()? {
            merged.insert(op.id.clone(), op);
        }
        for op in &active {
            merged.insert(op.id.clone(), op.clone());
        }
        let mut all: Vec<OperationDto> = merged.into_values().collect();
        all.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        Ok((all, active))
    }

    // -------------------------------------------------------------------------
    // P3b 账号轮换状态、会话集（conversation_sets）、运行历史（run_history）与 iCloud 状态
    // -------------------------------------------------------------------------

    pub fn update_account_rotation(
        &self,
        account_id: &str,
        rotation: &RotationState,
    ) -> Result<(), CoreError> {
        self.conn.execute(
            "UPDATE accounts
                SET rotation_current_set = ?1,
                    rotation_windows_done = ?2,
                    rotation_windows_target = ?3
              WHERE id = ?4",
            params![
                rotation.current_set,
                rotation.windows_done,
                rotation.windows_target,
                account_id,
            ],
        )?;
        Ok(())
    }

    pub fn set_scheduler_enabled(&self, enabled: bool) -> Result<(), CoreError> {
        self.conn.execute(
            "UPDATE app_settings SET scheduler_enabled = ?1 WHERE singleton_id = 1",
            [i64::from(enabled)],
        )?;
        Ok(())
    }

    pub fn save_scheduler_account(
        &self,
        account_id: &str,
        next_at: Option<&str>,
        last_at: Option<&str>,
        last_result_state: Option<&str>,
        last_result_json: Option<&str>,
    ) -> Result<(), CoreError> {
        self.conn.execute(
            "INSERT INTO scheduler_state(account_id, next_at, last_at, last_result_state, last_result_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_id) DO UPDATE SET
               next_at = excluded.next_at,
               last_at = excluded.last_at,
               last_result_state = excluded.last_result_state,
               last_result_json = excluded.last_result_json",
            params![
                account_id,
                next_at,
                last_at,
                last_result_state,
                last_result_json,
            ],
        )?;
        Ok(())
    }

    pub fn delete_scheduler_account(&self, account_id: &str) -> Result<(), CoreError> {
        self.conn.execute(
            "DELETE FROM scheduler_state WHERE account_id = ?1",
            [account_id],
        )?;
        Ok(())
    }

    pub fn update_scheduler_last_result(
        &self,
        account_id: &str,
        ok: bool,
        reason: Option<&str>,
        finished_at: &str,
    ) -> Result<(), CoreError> {
        let payload = serde_json::json!({
            "ok": ok,
            "reason": reason,
            "time": finished_at,
        })
        .to_string();
        let state = if ok { "ok" } else { "failed" };
        self.conn.execute(
            "INSERT INTO scheduler_state(account_id, last_at, last_result_state, last_result_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(account_id) DO UPDATE SET
               last_at = excluded.last_at,
               last_result_state = excluded.last_result_state,
               last_result_json = excluded.last_result_json",
            params![account_id, finished_at, state, payload],
        )?;
        Ok(())
    }

    pub fn list_conversations(&self) -> Result<BTreeMap<String, ConversationSetDto>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, sort_order, topic, min_rounds, max_rounds
             FROM conversation_sets ORDER BY sort_order, id",
        )?;
        let mut out = BTreeMap::new();
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            Ok((
                id.clone(),
                ConversationSetDto {
                    id: Some(id),
                    sort_order: Some(row.get(1)?),
                    topic: row.get(2)?,
                    min_rounds: row.get(3)?,
                    max_rounds: row.get(4)?,
                },
            ))
        })?;
        for row in rows {
            let (id, dto) = row?;
            out.insert(id, dto);
        }
        Ok(out)
    }

    pub fn upsert_conversation(
        &self,
        name: &str,
        input: &ConversationSetInput,
    ) -> Result<ConversationSetDto, CoreError> {
        let id = name.trim();
        if id.is_empty() {
            return Err(CoreError::validation("会话集名称不能为空"));
        }
        let topic = input.topic.trim();
        if topic.is_empty() {
            return Err(CoreError::validation("会话主题不能为空"));
        }
        if input.min_rounds > input.max_rounds || input.max_rounds > 100 {
            return Err(CoreError::validation(
                "轮次范围无效：需满足 0 <= minRounds <= maxRounds <= 100",
            ));
        }

        let existing_order: Option<i32> = self
            .conn
            .query_row(
                "SELECT sort_order FROM conversation_sets WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let sort_order = match existing_order {
            Some(v) => v,
            None => self.conn.query_row(
                "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM conversation_sets",
                [],
                |r| r.get(0),
            )?,
        };

        self.conn.execute(
            "INSERT INTO conversation_sets(id, sort_order, topic, min_rounds, max_rounds)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               topic = excluded.topic,
               min_rounds = excluded.min_rounds,
               max_rounds = excluded.max_rounds",
            params![id, sort_order, topic, input.min_rounds, input.max_rounds],
        )?;

        Ok(ConversationSetDto {
            id: Some(id.to_string()),
            sort_order: Some(sort_order),
            topic: topic.to_string(),
            min_rounds: input.min_rounds,
            max_rounds: input.max_rounds,
        })
    }

    pub fn remove_conversation(&self, name: &str) -> Result<bool, CoreError> {
        let id = name.trim();
        if id.is_empty() {
            return Err(CoreError::validation("会话集名称不能为空"));
        }
        let changed = self
            .conn
            .execute("DELETE FROM conversation_sets WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    /// 在单个 SQLite 事务中执行多步写入，任一步骤返回错误时整体回滚。
    pub fn in_transaction<T, F>(&self, f: F) -> Result<T, CoreError>
    where
        F: FnOnce(&Self) -> Result<T, CoreError>,
    {
        let tx = self.conn.unchecked_transaction()?;
        let out = f(self)?;
        tx.commit()?;
        Ok(out)
    }

    /// 在同一 SQLite 事务中原子写入账号状态并在需要时清除旧缓存 Token（任一失败整体回滚）。
    pub fn save_status_and_maybe_clear_token(
        &self,
        account_id: &str,
        status: &crate::browser::AccountStatusRecord,
        clear_token: bool,
    ) -> Result<(), CoreError> {
        let tx = self.conn.unchecked_transaction()?;
        self.save_account_status(account_id, status)?;
        if clear_token {
            self.clear_access_token(account_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 在同一 SQLite 事务中原子写入对话轮换进度与历史记录（任一失败整体回滚）。
    pub fn record_chat_run_atomic(
        &self,
        account_id: &str,
        rotation: Option<&RotationState>,
        entry: &HistoryEntryDto,
        source: &str,
    ) -> Result<(), CoreError> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(rot) = rotation {
            self.update_account_rotation(account_id, rot)?;
        }
        self.append_history(account_id, entry, source)?;
        tx.commit()?;
        Ok(())
    }

    #[cfg(test)]
    pub fn set_query_only_for_tests(&self, enabled: bool) -> Result<(), CoreError> {
        let flag = if enabled { "ON" } else { "OFF" };
        self.conn
            .execute_batch(&format!("PRAGMA query_only = {flag};"))?;
        Ok(())
    }

    pub fn append_history(
        &self,
        account_id: &str,
        entry: &HistoryEntryDto,
        source: &str,
    ) -> Result<(), CoreError> {
        let finished_at = entry.time.clone().unwrap_or_else(now_iso);
        let first_q = entry.rounds.first().and_then(|r| r.question.as_deref());
        let last_a = entry.rounds.last().and_then(|r| r.answer.as_deref());
        let payload_json = serde_json::to_string(entry)
            .map_err(|e| CoreError::internal(format!("序列化对话历史失败：{e}")))?;
        self.conn.execute(
            "INSERT INTO run_history(
               account_id, source, finished_at, ok, prompt, reply, error, payload_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                account_id,
                source,
                finished_at,
                entry.ok.map(i32::from),
                first_q,
                last_a,
                entry.error,
                payload_json,
            ],
        )?;
        Ok(())
    }

    pub fn query_history(
        &self,
        account_id: &str,
        limit: u32,
    ) -> Result<Vec<HistoryEntryDto>, CoreError> {
        let safe_limit = limit.clamp(1, 500) as i64;
        let conversations = self.list_conversations()?;
        let mut stmt = self.conn.prepare(
            "SELECT finished_at, ok, prompt, reply, error, payload_json
             FROM run_history
             WHERE account_id = ?1
             ORDER BY finished_at DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![account_id, safe_limit], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (finished_at, ok_int, prompt, reply, error, payload_json) = row?;
            let parsed = serde_json::from_str::<serde_json::Value>(&payload_json).ok();
            let entry = parse_history_entry_row(
                parsed.as_ref(),
                finished_at,
                ok_int.map(|v| v != 0),
                prompt,
                reply,
                error,
                &conversations,
            );
            out.push(entry);
        }
        Ok(out)
    }

    pub fn list_history_accounts(&self) -> Result<Vec<HistoryAccountDto>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT
               h.account_id,
               COUNT(*) AS entry_count,
               MAX(h.finished_at) AS last_at,
               (SELECT ok FROM run_history h2
                 WHERE h2.account_id = h.account_id
                 ORDER BY h2.finished_at DESC, h2.id DESC LIMIT 1) AS last_ok,
               a.id IS NULL AS deleted,
               a.note,
               a.email,
               a.gpt_name
             FROM run_history h
             LEFT JOIN accounts a ON a.id = h.account_id
             WHERE h.account_id IS NOT NULL AND TRIM(h.account_id) <> ''
             GROUP BY h.account_id
             ORDER BY last_at DESC, h.account_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let last_ok: Option<i64> = row.get(3)?;
            Ok(HistoryAccountDto {
                account_id: row.get(0)?,
                entry_count: row.get::<_, u32>(1)?,
                last_at: row.get(2)?,
                last_ok: last_ok.map(|v| v != 0),
                deleted: row.get::<_, i64>(4)? != 0,
                note: row.get(5)?,
                email: row.get(6)?,
                gpt_name: row.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(CoreError::from)
    }

    pub fn load_icloud_state_json(&self) -> Result<Option<String>, CoreError> {
        self.conn
            .query_row(
                "SELECT data_json FROM icloud_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn save_icloud_state_json(&self, data_json: &str) -> Result<(), CoreError> {
        self.conn.execute(
            "INSERT INTO icloud_state(id, data_json) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET data_json = excluded.data_json",
            [data_json],
        )?;
        Ok(())
    }

    pub fn list_icloud_accounts(&self) -> Result<Vec<IcloudAccountRow>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, display_name, sort_order, profile_rel, data_json, created_at, updated_at
             FROM icloud_accounts
             ORDER BY sort_order ASC, created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(IcloudAccountRow {
                id: row.get(0)?,
                display_name: row.get(1)?,
                sort_order: row.get(2)?,
                profile_rel: row.get(3)?,
                data_json: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(CoreError::from)
    }

    pub fn get_icloud_account(&self, id: &str) -> Result<Option<IcloudAccountRow>, CoreError> {
        self.conn
            .query_row(
                "SELECT id, display_name, sort_order, profile_rel, data_json, created_at, updated_at
                 FROM icloud_accounts
                 WHERE id = ?1",
                [id],
                |row| {
                    Ok(IcloudAccountRow {
                        id: row.get(0)?,
                        display_name: row.get(1)?,
                        sort_order: row.get(2)?,
                        profile_rel: row.get(3)?,
                        data_json: row.get(4)?,
                        created_at: row.get(5)?,
                        updated_at: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn upsert_icloud_account(&self, row: &IcloudAccountRow) -> Result<(), CoreError> {
        let id = crate::browser::icloud::validate_icloud_resource_id(&row.id)?;
        let display_name = validate_icloud_display_name(&row.display_name)?;
        let profile_rel = crate::browser::icloud::validate_icloud_profile_rel(&row.profile_rel)?;
        validate_icloud_data_json(&row.data_json)?;

        let profile_conflict: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM icloud_accounts WHERE LOWER(profile_rel) = LOWER(?1) AND id <> ?2)",
            params![&profile_rel, &id],
            |r| r.get(0),
        )?;
        if profile_conflict {
            return Err(CoreError::validation("iCloud Profile 路径已被其他账号占用"));
        }

        self.conn.execute(
            "INSERT INTO icloud_accounts(id, display_name, sort_order, profile_rel, data_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               display_name = excluded.display_name,
               sort_order = excluded.sort_order,
               profile_rel = excluded.profile_rel,
               data_json = excluded.data_json,
               updated_at = excluded.updated_at",
            params![
                id,
                display_name,
                row.sort_order,
                profile_rel,
                row.data_json,
                row.created_at,
                row.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_icloud_account_data_json(
        &self,
        id: &str,
        data_json: &str,
        updated_at: i64,
    ) -> Result<bool, CoreError> {
        let id = crate::browser::icloud::validate_icloud_resource_id(id)?;
        validate_icloud_data_json(data_json)?;
        let changed = self.conn.execute(
            "UPDATE icloud_accounts SET data_json = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, data_json, updated_at],
        )?;
        Ok(changed > 0)
    }

    pub fn update_icloud_account_meta(
        &self,
        id: &str,
        display_name: &str,
        sort_order: Option<i64>,
        updated_at: i64,
    ) -> Result<bool, CoreError> {
        let id = crate::browser::icloud::validate_icloud_resource_id(id)?;
        let display_name = validate_icloud_display_name(display_name)?;
        let changed = match sort_order {
            Some(order) => self.conn.execute(
                "UPDATE icloud_accounts SET display_name = ?2, sort_order = ?3, updated_at = ?4 WHERE id = ?1",
                params![id, display_name, order, updated_at],
            )?,
            None => self.conn.execute(
                "UPDATE icloud_accounts SET display_name = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, display_name, updated_at],
            )?,
        };
        Ok(changed > 0)
    }

    pub fn delete_icloud_account(&self, id: &str) -> Result<bool, CoreError> {
        let changed = self
            .conn
            .execute("DELETE FROM icloud_accounts WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    pub fn get_icloud_global_config(&self) -> Result<Option<IcloudGlobalConfigRow>, CoreError> {
        self.conn
            .query_row(
                "SELECT mode, batch_size, interval_minutes, max_email_count, updated_at
                 FROM icloud_global_config
                 WHERE singleton_id = 1",
                [],
                |row| {
                    let batch_size: i64 = row.get(1)?;
                    let interval_minutes: i64 = row.get(2)?;
                    let max_email_count: Option<i64> = row.get(3)?;
                    Ok(IcloudGlobalConfigRow {
                        mode: row.get(0)?,
                        batch_size: u32::try_from(batch_size).unwrap_or(5),
                        interval_minutes: u32::try_from(interval_minutes).unwrap_or(61),
                        max_email_count: max_email_count
                            .and_then(|v| u32::try_from(v).ok())
                            .filter(|&v| v >= 1),
                        updated_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(CoreError::from)
    }

    pub fn save_icloud_global_config(&self, row: &IcloudGlobalConfigRow) -> Result<(), CoreError> {
        self.conn.execute(
            "INSERT INTO icloud_global_config(singleton_id, mode, batch_size, interval_minutes, max_email_count, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(singleton_id) DO UPDATE SET
               mode = excluded.mode,
               batch_size = excluded.batch_size,
               interval_minutes = excluded.interval_minutes,
               max_email_count = excluded.max_email_count,
               updated_at = excluded.updated_at",
            params![
                row.mode,
                i64::from(row.batch_size),
                i64::from(row.interval_minutes),
                row.max_email_count.map(i64::from),
                row.updated_at,
            ],
        )?;
        Ok(())
    }

    /// 原子消费旧单账号表 `icloud_state(id=1)`：
    /// - 若 `icloud_accounts` 为空且旧表存在数据，则迁移为 `icloud_primary` 并清理旧表记录，返回 `true`；
    /// - 若 `icloud_accounts` 已有记录，则仅清理旧表残留记录以防止后续删除全部账号时旧数据“复活”，返回 `false`。
    pub fn migrate_legacy_icloud_state_if_needed(&self, now_ms: i64) -> Result<bool, CoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM icloud_accounts", [], |r| r.get(0))?;
        let legacy_json: Option<String> = tx
            .query_row("SELECT data_json FROM icloud_state WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(legacy_json) = legacy_json else {
            tx.commit()?;
            return Ok(false);
        };
        let migrated = if count == 0 {
            tx.execute(
                "INSERT INTO icloud_accounts(id, display_name, sort_order, profile_rel, data_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    crate::browser::icloud::ICLOUD_RESOURCE_ID,
                    "默认 iCloud",
                    0i64,
                    crate::browser::icloud::ICLOUD_PROFILE_REL,
                    legacy_json,
                    now_ms,
                    now_ms,
                ],
            )?;
            true
        } else {
            false
        };
        tx.execute("DELETE FROM icloud_state WHERE id = 1", [])?;
        tx.commit()?;
        Ok(migrated)
    }

    // -------------------------------------------------------------------------
    // 内部校验辅助
    // -------------------------------------------------------------------------

    fn group_name_exists(&self, name: &str, exclude_id: Option<&str>) -> Result<bool, CoreError> {
        let exists: bool = match exclude_id {
            Some(id) => self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM groups WHERE name = ?1 AND id <> ?2)",
                params![name, id],
                |row| row.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM groups WHERE name = ?1)",
                [name],
                |row| row.get(0),
            )?,
        };
        Ok(exists)
    }

    pub(crate) fn validate_proxy_node_available(&self, proxy_id: &str) -> Result<(), CoreError> {
        let row: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT enabled, missing FROM proxy_nodes WHERE id = ?1",
                [proxy_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match row {
            Some((enabled, missing)) if enabled != 0 && missing == 0 => Ok(()),
            _ => Err(CoreError::proxy_unavailable("代理节点不存在、失效或已停用")),
        }
    }

    fn validate_group_for_account(&self, group_id: &str) -> Result<(), CoreError> {
        let group = self
            .get_group(group_id)?
            .ok_or_else(|| CoreError::validation("分组不存在，请重新选择"))?;
        if let Some(ref pid) = group.proxy_id {
            self.validate_proxy_node_available(pid).map_err(|_| {
                CoreError::proxy_unavailable("分组绑定的代理节点不存在、失效或已停用")
            })?;
        }
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// 行映射与工具函数
// -----------------------------------------------------------------------------

fn status_record_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<crate::browser::AccountStatusRecord> {
    let state: Option<String> = row.get(0)?;
    Ok(crate::browser::AccountStatusRecord {
        logged_in: state.as_deref() == Some("ok"),
        state,
        email: row.get(1)?,
        detail: row.get(2)?,
        checked_at: row.get(3)?,
        last_check_state: row.get(4)?,
        last_check_detail: row.get(5)?,
        confirmed_state: row.get(6)?,
        confirmed_at: row.get(7)?,
        consecutive_unknowns: row.get::<_, Option<u32>>(8)?.unwrap_or(0),
        unknown_since: row.get(9)?,
        stale: row
            .get::<_, Option<i64>>(10)?
            .map(|v| v != 0)
            .unwrap_or(true),
        promo_eligibility: row.get(11)?,
        promo_checked_at: row.get(12)?,
        promo_stale: row
            .get::<_, Option<i64>>(13)?
            .map(|v| v != 0)
            .unwrap_or(false),
        promo_check_detail: row.get(14)?,
    })
}

fn group_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GroupDto> {
    Ok(GroupDto {
        id: row.get(0)?,
        sort_order: row.get(1)?,
        name: row.get(2)?,
        proxy_id: row.get(3)?,
        timezone: row.get(4)?,
        locale: row.get(5)?,
        tz_manual: row.get::<_, i64>(6)? != 0,
    })
}

fn operation_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OperationDto> {
    let result_json: Option<String> = row.get(11)?;
    let error_json: Option<String> = row.get(12)?;
    Ok(OperationDto {
        id: row.get(0)?,
        kind: row.get(1)?,
        resource_id: row.get(2)?,
        state: row.get(3)?,
        stage: row.get(4)?,
        message: row.get(5)?,
        progress: row.get(6)?,
        blocks_update: row.get::<_, i64>(7)? != 0,
        started_at: row.get(8)?,
        updated_at: row.get(9)?,
        finished_at: row.get(10)?,
        result: result_json.and_then(|raw| serde_json::from_str(&raw).ok()),
        error: error_json.and_then(|raw| serde_json::from_str::<ApiError>(&raw).ok()),
        effective_source: None,
    })
}

fn account_view_from_row(
    row: &rusqlite::Row<'_>,
    sealing: &SealingBox,
) -> rusqlite::Result<AccountView> {
    let id: String = row.get(0)?;
    let sort_order: i32 = row.get(1)?;
    let note: String = row.get(2)?;
    let profile_name: String = row.get(3)?;
    let group_id: Option<String> = row.get(4)?;
    let enabled = row.get::<_, i64>(5)? != 0;
    let account_email: Option<String> = row.get(6)?;
    let gpt_name: Option<String> = row.get(7)?;
    let switch_rule_raw: String = row.get(8)?;
    let min_windows: u32 = row.get(9)?;
    let max_windows: u32 = row.get(10)?;
    let rotation_current_set: Option<String> = row.get(11)?;
    let rotation_windows_done: u32 = row.get(12)?;
    let rotation_windows_target: u32 = row.get(13)?;

    let status_state: Option<String> = row.get(14)?;
    let status_email: Option<String> = row.get(15)?;
    let status_detail: Option<String> = row.get(16)?;
    let checked_at: Option<String> = row.get(17)?;
    let last_check_state: Option<String> = row.get(18)?;
    let last_check_detail: Option<String> = row.get(19)?;
    let confirmed_state: Option<String> = row.get(20)?;
    let confirmed_at: Option<String> = row.get(21)?;
    let consecutive_unknowns: u32 = row.get::<_, Option<u32>>(22)?.unwrap_or(0);
    let unknown_since: Option<String> = row.get(23)?;
    let stale = row
        .get::<_, Option<i64>>(24)?
        .map(|v| v != 0)
        .unwrap_or(true);
    let promo_eligibility: Option<String> = row.get(25)?;
    let promo_checked_at: Option<String> = row.get(26)?;
    let promo_stale = row
        .get::<_, Option<i64>>(27)?
        .map(|v| v != 0)
        .unwrap_or(false);
    let promo_check_detail: Option<String> = row.get(28)?;

    let sealed_token: Option<String> = row.get(29)?;
    let raw_plan_type: Option<String> = row.get(30)?;
    let raw_plan_checked_at: Option<String> = row.get(31)?;
    let raw_plan_check_detail: Option<String> = row.get(32)?;

    let sealed_password: Option<String> = row.get(33)?;
    let sealed_totp: Option<String> = row.get(34)?;

    let group_name: Option<String> = row.get(35)?;
    let proxy_id: Option<String> = row.get(36)?;
    let proxy_raw_name: Option<String> = row.get(37)?;
    let proxy_custom_name: Option<String> = row.get(38)?;
    let proxy_enabled: Option<i64> = row.get(39)?;
    let proxy_missing_flag: Option<i64> = row.get(40)?;

    let next_run_at: Option<String> = row.get(41)?;
    let last_run_at: Option<String> = row.get(42)?;
    let last_result_json: Option<String> = row.get(43)?;

    let identity_changed = status_state.as_deref() == Some("ok")
        && match (status_email.as_deref(), account_email.as_deref()) {
            (Some(se), Some(ae)) => se.trim().to_lowercase() != ae.trim().to_lowercase(),
            _ => false,
        };

    let (plan_type, plan_checked_at, plan_check_detail) = if identity_changed {
        (None, None, Some("登录账号已变更，请先巡检".to_string()))
    } else {
        (raw_plan_type, raw_plan_checked_at, raw_plan_check_detail)
    };

    let unsealed_token = if identity_changed {
        None
    } else {
        sealed_token
            .as_deref()
            .and_then(|s| sealing.unseal_access_token(&id, s))
    };
    let has_access_token = unsealed_token.is_some();
    let access_token_expires_at = unsealed_token.as_deref().and_then(access_token_expiry);

    let has_password = sealed_password
        .as_deref()
        .and_then(|s| sealing.unseal_account_password(&id, s))
        .is_some();
    let has_totp_secret = sealed_totp
        .as_deref()
        .and_then(|s| sealing.unseal_account_totp(&id, s))
        .is_some();

    let effective_email = account_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            if status_state.as_deref() == Some("ok") {
                status_email
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            } else {
                None
            }
        });

    let proxy_name = proxy_custom_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or(proxy_raw_name);
    let proxy_missing = match proxy_id.as_deref() {
        Some(_) => {
            proxy_name.is_none() || proxy_missing_flag == Some(1) || proxy_enabled == Some(0)
        }
        None => false,
    };

    let parsed_last_result = last_result_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    let last_run_ok = parsed_last_result
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(|v| v.as_bool());
    let last_run_reason = parsed_last_result
        .as_ref()
        .and_then(|v| v.get("reason"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let logged_in = status_state.as_deref() == Some("ok");

    Ok(AccountView {
        id,
        sort_order,
        note,
        email: effective_email,
        gpt_name,
        profile_dir: format!("profiles/{profile_name}"),
        profile_name,
        group_id,
        enabled,
        switch_rule: SwitchRule::from_db(&switch_rule_raw),
        min_windows,
        max_windows,
        rotation: RotationState {
            current_set: rotation_current_set.clone(),
            windows_done: rotation_windows_done,
            windows_target: rotation_windows_target,
        },
        state: status_state,
        logged_in,
        status_detail,
        checked_at,
        stale,
        last_check_state,
        last_check_detail,
        confirmed_state,
        confirmed_at,
        consecutive_unknowns,
        unknown_since,
        promo_eligibility,
        promo_checked_at,
        promo_stale,
        promo_check_detail,
        plan_type,
        plan_checked_at,
        plan_check_detail,
        has_access_token,
        access_token_expires_at,
        has_password,
        has_totp_secret,
        page_open: false,
        rotation_current_set,
        rotation_windows_done,
        rotation_windows_target,
        group_name,
        proxy_id,
        proxy_name,
        proxy_missing,
        next_run_at,
        last_run_at,
        running: false,
        last_run_ok,
        last_run_reason,
    })
}

fn parse_history_entry_row(
    parsed: Option<&serde_json::Value>,
    finished_at: Option<String>,
    ok_col: Option<bool>,
    prompt_col: Option<String>,
    reply_col: Option<String>,
    error_col: Option<String>,
    conversations: &BTreeMap<String, ConversationSetDto>,
) -> HistoryEntryDto {
    let time = parsed
        .and_then(|v| {
            v.get("time")
                .and_then(|x| x.as_str())
                .map(ToString::to_string)
        })
        .or(finished_at);
    let ok = parsed
        .and_then(|v| v.get("ok").and_then(|x| x.as_bool()))
        .or(ok_col);
    let set_name = parsed.and_then(|v| {
        v.get("setName")
            .or_else(|| v.get("set"))
            .and_then(|x| x.as_str())
            .map(ToString::to_string)
    });
    let topic = parsed
        .and_then(|v| {
            v.get("topic")
                .and_then(|x| x.as_str())
                .map(ToString::to_string)
        })
        .or_else(|| {
            set_name
                .as_deref()
                .and_then(|name| conversations.get(name))
                .map(|c| c.topic.clone())
        });
    let mut rounds: Vec<HistoryRoundDto> = parsed
        .and_then(|v| v.get("rounds").and_then(|x| x.as_array()))
        .map(|arr| {
            arr.iter()
                .map(|r| HistoryRoundDto {
                    question: r
                        .get("question")
                        .or_else(|| r.get("prompt"))
                        .or_else(|| r.get("q"))
                        .and_then(|x| x.as_str())
                        .map(ToString::to_string),
                    answer: r
                        .get("answer")
                        .or_else(|| r.get("reply"))
                        .or_else(|| r.get("a"))
                        .and_then(|x| x.as_str())
                        .map(ToString::to_string),
                    at: r
                        .get("at")
                        .and_then(|x| x.as_str())
                        .map(ToString::to_string),
                })
                .collect()
        })
        .unwrap_or_default();
    if rounds.is_empty() && (prompt_col.is_some() || reply_col.is_some()) {
        rounds.push(HistoryRoundDto {
            question: prompt_col,
            answer: reply_col,
            at: time.clone(),
        });
    }
    let total_rounds = parsed
        .and_then(|v| v.get("totalRounds").and_then(|x| x.as_u64()))
        .map(|v| v as u32)
        .unwrap_or(rounds.len() as u32);
    let target_rounds = parsed
        .and_then(|v| v.get("targetRounds").and_then(|x| x.as_u64()))
        .map(|v| v as u32);
    let stop_reason = parsed.and_then(|v| {
        v.get("stopReason")
            .and_then(|x| x.as_str())
            .map(ToString::to_string)
    });
    let error = parsed
        .and_then(|v| {
            v.get("error")
                .or_else(|| v.get("reason"))
                .and_then(|x| x.as_str())
                .map(ToString::to_string)
        })
        .or(error_col);
    let need_reauth = parsed
        .and_then(|v| v.get("needReauth").and_then(|x| x.as_bool()))
        .unwrap_or(false);

    HistoryEntryDto {
        time,
        ok,
        set_name,
        topic,
        total_rounds,
        target_rounds,
        stop_reason,
        error,
        need_reauth,
        rounds,
    }
}

fn validate_minutes(name: &str, value: f64, min: f64) -> Result<(), CoreError> {
    if !value.is_finite() || value < min || value > MAX_SETTING_MINUTES {
        return Err(CoreError::validation(format!(
            "{name} 必须是 {min} 到 {MAX_SETTING_MINUTES} 之间的有限数字"
        )));
    }
    Ok(())
}

fn validate_window_bounds(min_windows: u32, max_windows: u32) -> Result<(), CoreError> {
    if !(1..=100).contains(&min_windows) {
        return Err(CoreError::validation("minWindows 必须是 1 到 100 的整数"));
    }
    if !(1..=100).contains(&max_windows) {
        return Err(CoreError::validation("maxWindows 必须是 1 到 100 的整数"));
    }
    if min_windows > max_windows {
        return Err(CoreError::validation("minWindows 不能大于 maxWindows"));
    }
    Ok(())
}

fn normalize_optional_str(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn validate_icloud_display_name(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::validation("iCloud 账号名称不能为空"));
    }
    if trimmed.chars().count() > 100 {
        return Err(CoreError::validation("iCloud 账号名称不能超过 100 个字符"));
    }
    Ok(trimmed.to_string())
}

fn validate_icloud_data_json(raw: &str) -> Result<(), CoreError> {
    let parsed: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| CoreError::validation(format!("iCloud 账号数据 JSON 无效：{e}")))?;
    if !parsed.is_object() {
        return Err(CoreError::validation("iCloud 账号数据必须是 JSON 对象"));
    }
    Ok(())
}

fn next_id(prefix: &str) -> String {
    let mut bytes = [0u8; 8];
    rand::rng().fill_bytes(&mut bytes);
    format!("{prefix}_{}", hex::encode(bytes))
}

pub fn now_iso() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn backup_file_name(version: u32, iso: &str) -> String {
    format!("keeper-v{version}-{}.db", iso.replace(':', "-"))
}

fn ensure_absolute_database_path(file_path: &Path) -> Result<PathBuf, CoreError> {
    if !file_path.is_absolute() {
        return Err(CoreError::validation("SQLite 数据库路径必须是绝对路径"));
    }
    if file_path.parent().is_none() {
        return Err(CoreError::validation(
            "SQLite 数据库路径不能是文件系统根目录",
        ));
    }
    Ok(file_path.to_path_buf())
}

fn remove_old_backups(backup_directory: &Path, keep: usize) -> Result<(), CoreError> {
    if !backup_directory.exists() {
        return Ok(());
    }
    let mut candidates: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in std::fs::read_dir(backup_directory)
        .map_err(|error| CoreError::internal(format!("扫描备份目录失败：{error}")))?
    {
        let entry = entry.map_err(|error| CoreError::internal(error.to_string()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_keeper_backup_name(&name) {
            let mtime = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            candidates.push((path, mtime));
        }
    }
    candidates.sort_by_key(|a| std::cmp::Reverse(a.1));
    for (path, _) in candidates.into_iter().skip(keep) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

fn is_keeper_backup_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("keeper-v") else {
        return false;
    };
    let Some((digits, tail)) = rest.split_once('-') else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && tail.ends_with(".db")
}

/// 解析 JWT `exp` 声明并转为 UTC ISO 字符串，对齐 `src/accessToken.js`。
pub fn access_token_expiry(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    let exp = claims.get("exp")?.as_f64()?;
    if !exp.is_finite() {
        return None;
    }
    let nanos = (exp * 1_000_000_000.0) as i128;
    let dt = OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
    if !(0..=9999).contains(&dt.year()) {
        return None;
    }
    dt.format(&Rfc3339).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sealing::MasterKey;

    fn test_sealing() -> SealingBox {
        SealingBox::from_master_key(&MasterKey::generate())
    }

    #[test]
    fn accounts_groups_settings_crud_and_cascades_work() {
        let mut repo = KeeperRepository::open_in_memory(Some("test")).unwrap();
        let sealing = test_sealing();

        // 默认设置
        let settings = repo.get_settings().unwrap();
        assert_eq!(settings.interval_minutes, 180.0);
        assert!(!settings.status_check_enabled);
        assert!(settings.scheduled_promo_check_enabled);

        let updated_settings = repo
            .update_settings(&AppSettingsPatch {
                interval_minutes: Some(90.5),
                jitter_minutes: Some(0.5),
                headless: Some(false),
                status_check_enabled: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(updated_settings.interval_minutes, 90.5);
        assert_eq!(updated_settings.jitter_minutes, 0.5);
        assert!(!updated_settings.headless);
        assert!(updated_settings.status_check_enabled);

        // 非法设置（含非有限浮点数）被拒
        for invalid in [0.0, f64::NAN, f64::INFINITY] {
            let err = repo
                .update_settings(&AppSettingsPatch {
                    interval_minutes: Some(invalid),
                    ..Default::default()
                })
                .unwrap_err();
            assert_eq!(err.code, codes::VALIDATION_FAILED);
        }

        // 分组创建、改名、重名冲突
        let grp = repo
            .create_group(&CreateGroupInput {
                name: "美国组".into(),
                proxy_id: None,
                timezone: Some("America/Los_Angeles".into()),
                locale: Some("en-US".into()),
            })
            .unwrap();
        assert!(grp.tz_manual);
        let dup = repo
            .create_group(&CreateGroupInput {
                name: "美国组".into(),
                proxy_id: None,
                timezone: None,
                locale: None,
            })
            .unwrap_err();
        assert_eq!(dup.code, codes::VALIDATION_FAILED);

        // 创建账号并绑定分组
        let acc = repo
            .create_account(
                &CreateAccountInput {
                    note: Some("测试号".into()),
                    group_id: Some(grp.id.clone()),
                    enabled: Some(true),
                    switch_rule: Some(SwitchRule::Sequential),
                    min_windows: Some(2),
                    max_windows: Some(4),
                },
                &sealing,
            )
            .unwrap();
        assert_eq!(acc.note, "测试号");
        assert_eq!(acc.group_id.as_deref(), Some(grp.id.as_str()));
        assert_eq!(acc.group_name.as_deref(), Some("美国组"));
        assert_eq!(acc.switch_rule, SwitchRule::Sequential);

        // 更新备注并解绑分组（三态 Clear）
        let acc = repo
            .update_account(
                &acc.id,
                &AccountPatch {
                    note: Some("已修改备注".into()),
                    group_id: Some(None),
                    ..Default::default()
                },
                &sealing,
            )
            .unwrap();
        assert_eq!(acc.note, "已修改备注");
        assert_eq!(acc.group_id, None);
        assert_eq!(acc.group_name, None);

        // 重新绑回分组后删除分组 -> 账号自动解绑
        repo.update_account(
            &acc.id,
            &AccountPatch {
                group_id: Some(Some(grp.id.clone())),
                ..Default::default()
            },
            &sealing,
        )
        .unwrap();
        let affected = repo.remove_group(&grp.id).unwrap();
        assert_eq!(affected, vec![acc.id.clone()]);
        let after_group_del = repo.get_account(&acc.id, &sealing).unwrap().unwrap();
        assert_eq!(after_group_del.group_id, None);

        // 删除账号
        repo.remove_account(&acc.id).unwrap();
        assert!(repo.get_account(&acc.id, &sealing).unwrap().is_none());
    }

    #[test]
    fn operations_persist_and_cancel_unfinished_on_restart() {
        let repo = KeeperRepository::open_in_memory(Some("test")).unwrap();
        let running_op = OperationDto {
            id: "op-running".into(),
            kind: "account-run".into(),
            resource_id: Some("acc-1".into()),
            state: "running".into(),
            stage: Some("browser".into()),
            message: Some("执行中".into()),
            progress: Some(0.5),
            blocks_update: true,
            started_at: "2026-12-03T01:00:00Z".into(),
            updated_at: "2026-12-03T01:00:10Z".into(),
            finished_at: None,
            result: None,
            error: None,
            effective_source: None,
        };
        let done_op = OperationDto {
            id: "op-done".into(),
            state: "succeeded".into(),
            finished_at: Some("2026-12-03T01:05:00Z".into()),
            ..running_op.clone()
        };
        repo.save_operation(&running_op).unwrap();
        repo.save_operation(&done_op).unwrap();

        let cancelled = repo
            .cancel_unfinished_operations("应用重启，任务已中断")
            .unwrap();
        assert_eq!(cancelled, 1);

        let after_running = repo.get_operation("op-running").unwrap().unwrap();
        assert_eq!(after_running.state, "cancelled");
        assert!(after_running.finished_at.is_some());

        let after_done = repo.get_operation("op-done").unwrap().unwrap();
        assert_eq!(after_done.state, "succeeded");
    }

    #[test]
    fn backup_and_checkpoint_truncate_produce_valid_copy() {
        let root = std::env::temp_dir().join(format!("keeper-backup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db_file = root.join("keeper.db");
        let backup_file = root.join("backups").join("snapshot.db");
        let sealing = test_sealing();

        let mut repo = KeeperRepository::open(&OpenOptions::new(db_file.clone())).unwrap();
        repo.create_account(
            &CreateAccountInput {
                note: Some("before-backup".into()),
                ..Default::default()
            },
            &sealing,
        )
        .unwrap();

        let ckpt = repo.checkpoint_truncate().unwrap();
        assert_eq!(ckpt.busy, 0);
        repo.backup_to(&backup_file).unwrap();
        assert!(backup_file.is_file());

        let reopened = KeeperRepository::open(&OpenOptions::new(backup_file)).unwrap();
        let accounts = reopened.list_accounts(&sealing).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].note, "before-backup");

        drop(reopened);
        drop(repo);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn save_plan_preserves_last_trusted_plan_on_403_and_respects_identity_change() {
        let mut repo = KeeperRepository::open_in_memory(Some("test")).unwrap();
        let sealing = test_sealing();
        let acc = repo
            .create_account(&CreateAccountInput::default(), &sealing)
            .unwrap();
        repo.set_account_credentials_full(
            &sealing,
            &AccountCredentialsInput {
                id: acc.id.clone(),
                email: Some(Some("alice@example.com".into())),
                password: Some(Some("pw-123".into())),
                totp_secret: Some(Some("jbsw-y3dp ehpk 3pxp".into())),
            },
        )
        .unwrap();
        repo.save_access_token(&sealing, &acc.id, "token-v1")
            .unwrap();
        let (sealed, token) = repo
            .get_access_token_with_sealed(&sealing, &acc.id)
            .unwrap()
            .unwrap();
        assert_eq!(token, "token-v1");

        // 1) 首次查套餐成功写入 plus
        assert!(repo
            .save_plan(&acc.id, &sealed, Some("plus"), None)
            .unwrap());
        let first = repo.get_account_plan_summary(&acc.id).unwrap();
        assert_eq!(first.plan_type.as_deref(), Some("plus"));
        assert!(first.plan_checked_at.is_some());
        assert!(first.plan_check_detail.is_none());

        // 2) 后续 403（plan_type = None）必须保留上次可信 plan_type 与 checked_at，同时记录 detail
        assert!(repo
            .save_plan(
                &acc.id,
                &sealed,
                None,
                Some("套餐接口拒绝请求（HTTP 403），请检查所选节点")
            )
            .unwrap());
        let after_403 = repo.get_account_plan_summary(&acc.id).unwrap();
        assert_eq!(after_403.plan_type.as_deref(), Some("plus"));
        assert_eq!(after_403.plan_checked_at, first.plan_checked_at);
        assert_eq!(
            after_403.plan_check_detail.as_deref(),
            Some("套餐接口拒绝请求（HTTP 403），请检查所选节点")
        );

        // 3) 若 account_status 登录邮箱与 accounts.email 不一致（identity_changed），拒绝读写
        repo.conn
            .execute(
                "INSERT INTO account_status(account_id, state, email) VALUES (?1, 'ok', 'other@example.com')",
                [&acc.id],
            )
            .unwrap();
        assert!(repo
            .get_access_token_with_sealed(&sealing, &acc.id)
            .unwrap()
            .is_none());
        assert!(!repo
            .save_plan(&acc.id, &sealed, Some("free"), None)
            .unwrap());
        let changed_summary = repo.get_account_plan_summary(&acc.id).unwrap();
        assert!(changed_summary.plan_type.is_none());
        assert_eq!(
            changed_summary.plan_check_detail.as_deref(),
            Some("登录账号已变更，请先巡检")
        );
    }

    #[test]
    fn query_history_reads_legacy_q_and_a_rounds_and_atomic_chat_run_rolls_back_on_read_only() {
        let mut repo = KeeperRepository::open_in_memory(Some("test")).unwrap();
        let sealing = test_sealing();
        let acc = repo
            .create_account(&CreateAccountInput::default(), &sealing)
            .unwrap();

        // 1) 写入自动调度失败记录，供后续验证手动运行不覆写 scheduler_last_result
        repo.update_scheduler_last_result(
            &acc.id,
            false,
            Some("自动调度失败原记录"),
            "2026-08-31T10:00:00Z",
        )
        .unwrap();

        // 2) 插入旧版 {q, a} 格式多轮历史记录，验证读取器兼容
        let legacy_payload = serde_json::json!({
            "time": "2026-08-30T10:00:00Z",
            "ok": true,
            "set": "默认主题",
            "topic": "系统架构",
            "totalRounds": 2,
            "targetRounds": 2,
            "stopReason": "completed",
            "rounds": [
                { "q": "旧问题1", "a": "旧答案1" },
                { "q": "旧问题2", "a": "旧答案2" }
            ]
        })
        .to_string();
        repo.conn
            .execute(
                "INSERT INTO run_history(account_id, source, finished_at, ok, payload_json)
                 VALUES (?1, 'scheduled', '2026-08-30T10:00:00Z', 1, ?2)",
                params![&acc.id, &legacy_payload],
            )
            .unwrap();
        let rows = repo.query_history(&acc.id, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].rounds.len(), 2);
        assert_eq!(rows[0].rounds[0].question.as_deref(), Some("旧问题1"));
        assert_eq!(rows[0].rounds[0].answer.as_deref(), Some("旧答案1"));
        assert_eq!(rows[0].rounds[1].question.as_deref(), Some("旧问题2"));
        assert_eq!(rows[0].rounds[1].answer.as_deref(), Some("旧答案2"));

        // 3) 正常原子写入轮换进度与手动历史：不得覆写 scheduler_last_result
        let rot = RotationState {
            current_set: Some("默认主题".into()),
            windows_done: 1,
            windows_target: 3,
        };
        let entry = HistoryEntryDto {
            time: Some("2026-08-31T10:10:00Z".into()),
            ok: Some(true),
            set_name: Some("默认主题".into()),
            topic: Some("系统架构".into()),
            total_rounds: 1,
            target_rounds: Some(1),
            stop_reason: Some("completed".into()),
            error: None,
            need_reauth: false,
            rounds: vec![HistoryRoundDto {
                question: Some("手动问".into()),
                answer: Some("手动答".into()),
                at: Some("2026-08-31T10:10:00Z".into()),
            }],
        };
        repo.record_chat_run_atomic(&acc.id, Some(&rot), &entry, "manual")
            .unwrap();
        let after_manual = repo.get_account(&acc.id, &sealing).unwrap().unwrap();
        assert_eq!(after_manual.rotation.windows_done, 1);
        assert_eq!(after_manual.last_run_ok, Some(false));
        assert_eq!(
            after_manual.last_run_reason.as_deref(),
            Some("自动调度失败原记录")
        );
        assert_eq!(repo.query_history(&acc.id, 10).unwrap().len(), 2);

        // 4) 只读库时原子提交失败并完整回滚，不写半边数据
        repo.conn.execute_batch("PRAGMA query_only = ON;").unwrap();
        let rot2 = RotationState {
            current_set: Some("默认主题".into()),
            windows_done: 2,
            windows_target: 3,
        };
        assert!(repo
            .record_chat_run_atomic(&acc.id, Some(&rot2), &entry, "manual")
            .is_err());
        repo.conn.execute_batch("PRAGMA query_only = OFF;").unwrap();
        let after_ro = repo.get_account(&acc.id, &sealing).unwrap().unwrap();
        assert_eq!(after_ro.rotation.windows_done, 1);
        assert_eq!(repo.query_history(&acc.id, 10).unwrap().len(), 2);
    }

    #[test]
    fn icloud_accounts_crud_and_legacy_migration() {
        let repo = KeeperRepository::open_in_memory(Some("test")).unwrap();

        assert!(repo.list_icloud_accounts().unwrap().is_empty());

        // 模拟旧表残留写入后调用显式迁移辅助
        repo.save_icloud_state_json(r#"{"status":"idle","emails":[{"email":"a@icloud.com"}]}"#)
            .unwrap();
        assert!(repo
            .migrate_legacy_icloud_state_if_needed(1_700_000_000_000)
            .unwrap());
        // 幂等二次调用返回 false
        assert!(!repo
            .migrate_legacy_icloud_state_if_needed(1_700_000_000_100)
            .unwrap());

        let primary = repo.get_icloud_account("icloud_primary").unwrap().unwrap();
        assert_eq!(primary.display_name, "默认 iCloud");
        assert_eq!(primary.profile_rel, "icloud-profiles/primary");
        assert!(primary.data_json.contains("a@icloud.com"));

        // 新增第二个账号
        repo.upsert_icloud_account(&IcloudAccountRow {
            id: "icloud_us".into(),
            display_name: "美区主力".into(),
            sort_order: 1,
            profile_rel: "icloud-profiles/icloud_us".into(),
            data_json: r#"{"status":"not_logged_in"}"#.into(),
            created_at: 1_700_000_001_000,
            updated_at: 1_700_000_001_000,
        })
        .unwrap();

        assert!(repo
            .update_icloud_account_meta("icloud_us", "美区主力-改", Some(0), 1_700_000_002_000)
            .unwrap());
        assert!(repo
            .update_icloud_account_data_json("icloud_us", r#"{"status":"idle"}"#, 1_700_000_003_000)
            .unwrap());

        let list = repo.list_icloud_accounts().unwrap();
        assert_eq!(list.len(), 2);
        // sort_order 均是 0 时按 created_at ASC 排序
        assert_eq!(list[0].id, "icloud_primary");
        assert_eq!(list[1].id, "icloud_us");
        assert_eq!(list[1].display_name, "美区主力-改");
        assert_eq!(list[1].data_json, r#"{"status":"idle"}"#);

        assert!(repo.delete_icloud_account("icloud_us").unwrap());
        assert!(!repo.delete_icloud_account("icloud_us").unwrap());
        assert_eq!(repo.list_icloud_accounts().unwrap().len(), 1);

        // 删除全部账号后再调迁移，不会因为旧表残留而“复活”已删主账号
        assert!(repo.delete_icloud_account("icloud_primary").unwrap());
        assert!(repo.list_icloud_accounts().unwrap().is_empty());
        assert!(!repo
            .migrate_legacy_icloud_state_if_needed(1_700_000_004_000)
            .unwrap());
        assert!(repo.list_icloud_accounts().unwrap().is_empty());

        // 模拟 v20.sql 已复制但旧表仍有残留的场景：消费残留后删除全部账号同样不复活
        repo.save_icloud_state_json(r#"{"status":"idle","accountKey":"legacy"}"#)
            .unwrap();
        let base_row = IcloudAccountRow {
            id: "icloud_one".into(),
            display_name: "账号一".into(),
            sort_order: 0,
            profile_rel: "icloud-profiles/icloud_one".into(),
            data_json: r#"{"status":"not_logged_in"}"#.into(),
            created_at: 1,
            updated_at: 1,
        };
        repo.upsert_icloud_account(&base_row).unwrap();
        assert!(!repo
            .migrate_legacy_icloud_state_if_needed(1_700_000_005_000)
            .unwrap());
        assert!(repo.load_icloud_state_json().unwrap().is_none());
        assert!(repo.delete_icloud_account("icloud_one").unwrap());
        assert!(!repo
            .migrate_legacy_icloud_state_if_needed(1_700_000_006_000)
            .unwrap());
        assert!(repo.list_icloud_accounts().unwrap().is_empty());

        // 重新插入以校验非法参数与 profile_rel 冲突均返回 VALIDATION_FAILED
        repo.upsert_icloud_account(&base_row).unwrap();

        let dup_profile = repo
            .upsert_icloud_account(&IcloudAccountRow {
                id: "icloud_two".into(),
                display_name: "账号二".into(),
                profile_rel: "icloud-profiles/ICLOUD_ONE".into(),
                ..base_row.clone()
            })
            .unwrap_err();
        assert_eq!(dup_profile.code, codes::VALIDATION_FAILED);

        let blank_name = repo
            .update_icloud_account_meta("icloud_one", "   ", None, 2)
            .unwrap_err();
        assert_eq!(blank_name.code, codes::VALIDATION_FAILED);

        let bad_profile = repo
            .upsert_icloud_account(&IcloudAccountRow {
                id: "icloud_bad_path".into(),
                profile_rel: "profiles/escape".into(),
                ..base_row.clone()
            })
            .unwrap_err();
        assert_eq!(bad_profile.code, codes::VALIDATION_FAILED);

        let bad_json = repo
            .update_icloud_account_data_json("icloud_one", "not-json", 3)
            .unwrap_err();
        assert_eq!(bad_json.code, codes::VALIDATION_FAILED);

        let bad_id = repo
            .upsert_icloud_account(&IcloudAccountRow {
                id: "acc_collision".into(),
                ..base_row
            })
            .unwrap_err();
        assert_eq!(bad_id.code, codes::VALIDATION_FAILED);
    }
}
