//! SQLite 存储仓储（v1..v19）：在线备份、WAL checkpoint、`operations`、P1 账号/分组/设置 CRUD 及 4 字段加解密辅助。
//!
//! 单进程架构下已停写 24h `command_receipts`（仅保留旧表 DDL 兼容存量库）。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::dto::{
    AccountPatch, AccountView, AppSettingsDto, AppSettingsPatch, CoreProxyStateDto,
    CoreSchedulerStateDto, CreateAccountInput, CreateGroupInput, GroupDto, GroupPatch, JsonValue,
    MihomoStatusSummaryDto, OperationDto, ProxyNodeSummaryDto, ProxyStatusSummaryDto,
    RotationState, SchedulerAccountSummaryDto, SwitchRule,
};
use crate::error::{codes, ApiError, CoreError};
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

pub struct KeeperRepository {
    conn: Connection,
}

impl KeeperRepository {
    /// 打开、配置、必要时备份并迁移 SQLite 数据库至 v19，随后执行完整性校验。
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
    // 只读投影（供 P1 启动快照展示已有代理节点名与调度持久化状态）
    // -------------------------------------------------------------------------

    pub fn read_proxy_state_summary(&self) -> Result<CoreProxyStateDto, CoreError> {
        let clash_verge_dir: Option<String> = self
            .conn
            .query_row(
                "SELECT clash_verge_dir FROM proxy_settings WHERE singleton_id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        let mut stmt = self.conn.prepare(
            "SELECT id, sort_order, name, custom_name, source_id, port_slot,
                    enabled, missing, direct_outbound, raw_json
             FROM proxy_nodes ORDER BY sort_order, id",
        )?;
        let nodes = stmt
            .query_map([], |row| {
                let raw_json: String = row.get(9)?;
                let raw: serde_json::Value =
                    serde_json::from_str(&raw_json).unwrap_or(serde_json::Value::Null);
                let node_type = raw
                    .get("type")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let server = raw
                    .get("server")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                let port = raw
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u16::try_from(v).ok());
                let custom_name: Option<String> = row.get(3)?;
                let custom_name = custom_name.filter(|s| !s.trim().is_empty());
                let port_slot: Option<i64> = row.get(5)?;
                Ok(ProxyNodeSummaryDto {
                    id: row.get(0)?,
                    sort_order: row.get(1)?,
                    name: row.get(2)?,
                    custom_name,
                    source_id: row.get(4)?,
                    port_slot: port_slot.and_then(|v| u32::try_from(v).ok()),
                    enabled: row.get::<_, i64>(6)? != 0,
                    missing: row.get::<_, i64>(7)? != 0,
                    direct_outbound: row.get::<_, i64>(8)? != 0,
                    node_type,
                    server,
                    port,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let node_count = nodes.len() as u32;
        Ok(CoreProxyStateDto {
            nodes,
            status: ProxyStatusSummaryDto {
                running: false,
                base_port: 7890,
                base_port_shifted: false,
                node_count,
                routed_node_count: 0,
                subscription: None,
                clash_verge_dir,
                mihomo: MihomoStatusSummaryDto {
                    path: None,
                    found: false,
                },
            },
            subscription: None,
            runtime: None,
        })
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

    fn validate_proxy_node_available(&self, proxy_id: &str) -> Result<(), CoreError> {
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
}
