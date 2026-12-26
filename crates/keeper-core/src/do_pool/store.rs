use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

use super::api::{DoApiAccount, DoApiDroplet, DoApiSnapshot};
use super::auto_down::format_duration_minutes_cn;
use super::crypto::{
    compute_preset_key_fingerprint, generate_local_preset_material,
    validate_and_normalize_manual_material, validate_base_image,
};
use super::model::*;
use crate::error::CoreError;
use crate::runtime::{now_epoch_ms, parse_iso_epoch_ms};
use crate::storage::repository::{now_iso, KeeperRepository};
use crate::storage::sealing::SealingBox;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub(crate) const DO_PROFILE_ROOT: &str = "do-profiles";

pub(crate) fn validate_do_profile_rel(profile_rel: &str) -> Result<String, CoreError> {
    if profile_rel.is_empty()
        || profile_rel != profile_rel.trim()
        || profile_rel.starts_with(['/', '\\'])
        || profile_rel.ends_with(['/', '\\'])
        || profile_rel.contains([':', '\0'])
        || profile_rel.chars().any(char::is_control)
    {
        return Err(CoreError::validation(format!(
            "非法的 DO Profile 路径：{profile_rel}"
        )));
    }
    let parts: Vec<&str> = profile_rel.split(['/', '\\']).collect();
    if parts.len() != 2 || parts[0] != DO_PROFILE_ROOT {
        return Err(CoreError::validation(format!(
            "DO Profile 路径必须位于 {DO_PROFILE_ROOT}/ 下"
        )));
    }
    let child = parts[1];
    if child.is_empty()
        || child.len() > 128
        || child == "."
        || child == ".."
        || child.starts_with('.')
        || child.ends_with('.')
        || !child
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(CoreError::validation("非法的 DO Profile 目录名"));
    }
    if WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| child.eq_ignore_ascii_case(reserved))
    {
        return Err(CoreError::validation("DO Profile 目录名不能使用系统保留名"));
    }
    Ok(format!("{DO_PROFILE_ROOT}/{child}"))
}

pub(crate) fn resolve_do_profile_dir(
    data_dir: &Path,
    profile_rel: &str,
) -> Result<std::path::PathBuf, CoreError> {
    let normalized = validate_do_profile_rel(profile_rel)?;
    let mut dir = data_dir.to_path_buf();
    for seg in normalized.split('/') {
        dir.push(seg);
    }
    Ok(dir)
}

fn validate_tag(raw: &str, label: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
    {
        return Err(CoreError::validation(format!(
            "{label}仅支持 1–64 位字母、数字、-、_ 或 :"
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_slug_optional(raw: &str, label: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err(CoreError::validation(format!("{label}格式不正确")));
    }
    Ok(trimmed)
}

fn validate_account_name(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(CoreError::validation("账号名称需为 1–64 个字符"));
    }
    Ok(trimmed.to_string())
}

// DO 已下架 Debian 12。读取旧预设和导入旧配置时沿用密钥，仅替换失效的默认镜像。
fn effective_base_image(raw: &str) -> &str {
    match raw.trim() {
        "" | "debian-12-x64" => "debian-13-x64",
        image => image,
    }
}

fn validate_preset_name(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return Err(CoreError::validation("预设密钥名称需为 1–64 个字符"));
    }
    Ok(trimmed.to_string())
}

fn encode_json<T: serde::Serialize>(val: &T) -> Result<String, CoreError> {
    serde_json::to_string(val).map_err(|_| CoreError::internal("DO 节点池数据序列化失败"))
}

pub(crate) const MAX_AUTO_DOWN_FIXED_TIMES: usize = 48;

pub(crate) fn validate_and_normalize_fixed_times(raw: &[String]) -> Result<Vec<String>, CoreError> {
    let mut set = BTreeSet::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((h_str, m_str)) = trimmed.split_once(':') else {
            return Err(CoreError::validation(format!(
                "固定时间格式无效（应为 HH:MM）：{trimmed}"
            )));
        };
        if !(1..=2).contains(&h_str.len())
            || m_str.len() != 2
            || !h_str.bytes().all(|b| b.is_ascii_digit())
            || !m_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(CoreError::validation(format!(
                "固定时间格式无效（应为 24 小时制 HH:MM）：{trimmed}"
            )));
        }
        let hour: u8 = h_str
            .parse()
            .map_err(|_| CoreError::validation(format!("固定时间小时无效：{trimmed}")))?;
        let minute: u8 = m_str
            .parse()
            .map_err(|_| CoreError::validation(format!("固定时间分钟无效：{trimmed}")))?;
        if hour > 23 || minute > 59 {
            return Err(CoreError::validation(format!(
                "固定时间超出有效范围（00:00–23:59）：{trimmed}"
            )));
        }
        set.insert(format!("{hour:02}:{minute:02}"));
    }
    if set.len() > MAX_AUTO_DOWN_FIXED_TIMES {
        return Err(CoreError::validation(format!(
            "固定时间最多设置 {MAX_AUTO_DOWN_FIXED_TIMES} 个"
        )));
    }
    Ok(set.into_iter().collect())
}

#[derive(Debug, Clone)]
pub(crate) struct RawDoAutoDownRow {
    pub fixed_times_enabled: bool,
    pub fixed_times: Vec<String>,
    pub countdown_duration_minutes: Option<u32>,
    pub countdown_target_at: Option<String>,
    pub include_temp_mothers: bool,
    pub remove_imported_proxies: bool,
    pub last_triggered_at: Option<String>,
    pub last_trigger_kind: Option<String>,
    pub last_trigger_label: Option<String>,
    pub last_status: Option<String>,
    pub last_summary: Option<String>,
    pub last_run_id: Option<String>,
    pub updated_at: String,
}

impl Default for RawDoAutoDownRow {
    fn default() -> Self {
        Self {
            fixed_times_enabled: false,
            fixed_times: Vec::new(),
            countdown_duration_minutes: None,
            countdown_target_at: None,
            include_temp_mothers: true,
            remove_imported_proxies: true,
            last_triggered_at: None,
            last_trigger_kind: None,
            last_trigger_label: None,
            last_status: None,
            last_summary: None,
            last_run_id: None,
            updated_at: String::new(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RawDoAccountRow {
    pub id: String,
    pub name: String,
    pub sort_order: i32,
    pub enabled: bool,
    pub lifecycle_status: String,
    pub has_api_token: bool,
    pub token_hint: Option<String>,
    pub email: Option<String>,
    pub do_account_status: Option<String>,
    pub droplet_limit: Option<u32>,
    pub balance: Option<DoAccountBalance>,
    pub catalog: Option<DoAccountCatalog>,
    pub region: String,
    pub size: String,
    pub snapshot_mode: String,
    pub pinned_snapshot_id: String,
    pub default_count: Option<u32>,
    pub profile_rel: String,
    pub browser_engine: String,
    pub proxy_id: Option<String>,
    pub timezone_mode: String,
    pub locale_mode: String,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub exit_ip: Option<String>,
    pub detected_at: Option<String>,
    pub note: String,
    pub last_synced_at: Option<String>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl KeeperRepository {
    pub(crate) fn do_pool_recover(&self) -> Result<(), CoreError> {
        let now = now_iso();
        self.connection().execute(
            "UPDATE do_pool_runs SET status='cancelled', finished_at=?1, error_message='应用重启，任务已中断' WHERE status='running'",
            [&now],
        )?;
        self.connection().execute(
            "UPDATE do_pool_auto_down
             SET last_status='cancelled',
                 last_summary='应用重启，定时停费任务已中断',
                 updated_at=?1
             WHERE singleton_id = 1 AND last_status = 'running'",
            [&now],
        )?;
        let row = self.do_pool_auto_down_raw()?;
        if let Some(ref target_iso) = row.countdown_target_at {
            let now_ms = now_epoch_ms();
            let expired = parse_iso_epoch_ms(target_iso).is_none_or(|ms| ms <= now_ms);
            if expired {
                let label = row
                    .countdown_duration_minutes
                    .map(|m| format!("倒计时 {}", format_duration_minutes_cn(m)))
                    .unwrap_or_else(|| "倒计时停费".into());
                self.connection().execute(
                    "UPDATE do_pool_auto_down
                     SET countdown_target_at = NULL,
                         last_triggered_at = ?1,
                         last_trigger_kind = 'countdown',
                         last_trigger_label = ?2,
                         last_status = 'missed',
                         last_summary = '应用未运行期间错过原定倒计时停费，已自动取消以避免意外删机',
                         last_run_id = NULL,
                         updated_at = ?1
                     WHERE singleton_id = 1 AND countdown_target_at = ?3",
                    params![now, label, target_iso],
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn do_pool_auto_down_raw(&self) -> Result<RawDoAutoDownRow, CoreError> {
        let row = self
            .connection()
            .query_row(
                "SELECT fixed_times_enabled, fixed_times_json, countdown_duration_minutes,
                        countdown_target_at, include_temp_mothers, remove_imported_proxies,
                        last_triggered_at, last_trigger_kind, last_trigger_label,
                        last_status, last_summary, last_run_id, updated_at
                 FROM do_pool_auto_down WHERE singleton_id = 1",
                [],
                |r| {
                    let times_raw: String = r.get(1)?;
                    let times: Vec<String> = serde_json::from_str(&times_raw).unwrap_or_default();
                    let normalized = validate_and_normalize_fixed_times(&times).unwrap_or_default();
                    Ok(RawDoAutoDownRow {
                        fixed_times_enabled: r.get::<_, i64>(0)? != 0,
                        fixed_times: normalized,
                        countdown_duration_minutes: r.get(2)?,
                        countdown_target_at: r.get(3)?,
                        include_temp_mothers: r.get::<_, i64>(4)? != 0,
                        remove_imported_proxies: r.get::<_, i64>(5)? != 0,
                        last_triggered_at: r.get(6)?,
                        last_trigger_kind: r.get(7)?,
                        last_trigger_label: r.get(8)?,
                        last_status: r.get(9)?,
                        last_summary: r.get(10)?,
                        last_run_id: r.get(11)?,
                        updated_at: r.get(12)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub(crate) fn do_pool_save_auto_down_schedule(
        &self,
        input: DoPoolAutoDownScheduleInput,
    ) -> Result<RawDoAutoDownRow, CoreError> {
        let normalized_times = validate_and_normalize_fixed_times(&input.fixed_times)?;
        if input.fixed_times_enabled && normalized_times.is_empty() {
            return Err(CoreError::validation(
                "启用固定时间自动停费前，请至少添加一个执行时间",
            ));
        }
        let times_json = encode_json(&normalized_times)?;
        let now = now_iso();
        self.connection().execute(
            "INSERT INTO do_pool_auto_down(
                singleton_id, fixed_times_enabled, fixed_times_json,
                include_temp_mothers, remove_imported_proxies, updated_at
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(singleton_id) DO UPDATE SET
                fixed_times_enabled = excluded.fixed_times_enabled,
                fixed_times_json = excluded.fixed_times_json,
                include_temp_mothers = excluded.include_temp_mothers,
                remove_imported_proxies = excluded.remove_imported_proxies,
                updated_at = excluded.updated_at",
            params![
                input.fixed_times_enabled as i64,
                times_json,
                input.include_temp_mothers as i64,
                input.remove_imported_proxies as i64,
                now,
            ],
        )?;
        self.do_pool_auto_down_raw()
    }

    pub(crate) fn do_pool_start_auto_down_countdown(
        &self,
        duration_minutes: u32,
        target_at_iso: &str,
        include_temp_mothers: Option<bool>,
        remove_imported_proxies: Option<bool>,
    ) -> Result<RawDoAutoDownRow, CoreError> {
        if !(1..=10_080).contains(&duration_minutes) {
            return Err(CoreError::validation(
                "倒计时时长需在 1 分钟至 7 天（10080 分钟）之间",
            ));
        }
        let prev = self.do_pool_auto_down_raw()?;
        let inc_tmp = include_temp_mothers.unwrap_or(prev.include_temp_mothers);
        let rm_proxies = remove_imported_proxies.unwrap_or(prev.remove_imported_proxies);
        let now = now_iso();
        self.connection().execute(
            "INSERT INTO do_pool_auto_down(
                singleton_id, fixed_times_enabled, fixed_times_json,
                countdown_duration_minutes, countdown_target_at,
                include_temp_mothers, remove_imported_proxies, updated_at
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(singleton_id) DO UPDATE SET
                countdown_duration_minutes = excluded.countdown_duration_minutes,
                countdown_target_at = excluded.countdown_target_at,
                include_temp_mothers = excluded.include_temp_mothers,
                remove_imported_proxies = excluded.remove_imported_proxies,
                updated_at = excluded.updated_at",
            params![
                prev.fixed_times_enabled as i64,
                encode_json(&prev.fixed_times)?,
                duration_minutes,
                target_at_iso,
                inc_tmp as i64,
                rm_proxies as i64,
                now,
            ],
        )?;
        self.do_pool_auto_down_raw()
    }

    pub(crate) fn do_pool_cancel_auto_down_countdown(&self) -> Result<RawDoAutoDownRow, CoreError> {
        let prev = self.do_pool_auto_down_raw()?;
        if prev.countdown_target_at.is_none() {
            return Ok(prev);
        }
        let now = now_iso();
        self.connection().execute(
            "UPDATE do_pool_auto_down
             SET countdown_target_at = NULL,
                 updated_at = ?1
             WHERE singleton_id = 1",
            [&now],
        )?;
        self.do_pool_auto_down_raw()
    }

    pub(crate) fn do_pool_record_auto_down_trigger(
        &self,
        trigger_kind: &str,
        trigger_label: &str,
        status: &str,
        summary: Option<&str>,
        run_id: Option<&str>,
        clear_countdown_target: Option<&str>,
    ) -> Result<(), CoreError> {
        let now = now_iso();
        let tx = self.connection().unchecked_transaction()?;
        tx.execute(
            "INSERT INTO do_pool_auto_down(
                singleton_id, fixed_times_enabled, fixed_times_json,
                include_temp_mothers, remove_imported_proxies,
                last_triggered_at, last_trigger_kind, last_trigger_label,
                last_status, last_summary, last_run_id, updated_at
             ) VALUES (1, 0, '[]', 1, 1, ?1, ?2, ?3, ?4, ?5, ?6, ?1)
             ON CONFLICT(singleton_id) DO UPDATE SET
                last_triggered_at = excluded.last_triggered_at,
                last_trigger_kind = excluded.last_trigger_kind,
                last_trigger_label = excluded.last_trigger_label,
                last_status = excluded.last_status,
                last_summary = excluded.last_summary,
                last_run_id = excluded.last_run_id,
                updated_at = excluded.updated_at",
            params![now, trigger_kind, trigger_label, status, summary, run_id],
        )?;
        if let Some(expected_target) = clear_countdown_target {
            tx.execute(
                "UPDATE do_pool_auto_down
                 SET countdown_target_at = NULL, updated_at = ?1
                 WHERE singleton_id = 1 AND countdown_target_at = ?2",
                params![now, expected_target],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn do_pool_update_auto_down_run_result(
        &self,
        run_id: &str,
        status: &str,
        summary: Option<&str>,
    ) -> Result<bool, CoreError> {
        let updated = self.connection().execute(
            "UPDATE do_pool_auto_down
             SET last_status = ?2,
                 last_summary = ?3,
                 updated_at = ?4
             WHERE singleton_id = 1 AND last_run_id = ?1",
            params![run_id, status, summary, now_iso()],
        )?;
        Ok(updated > 0)
    }

    pub(crate) fn do_pool_settings(&self) -> Result<DoPoolSettings, CoreError> {
        let row = self
            .connection()
            .query_row(
                "SELECT default_tag, default_size, default_count, clash_script_path, api_network_mode,
                        script_name_prefix, include_hy2_in_script, create_dedicated_group,
                        dedicated_group_name, updated_at
                 FROM do_pool_settings WHERE singleton_id = 1",
                [],
                |r| {
                    Ok(DoPoolSettings {
                        default_tag: r.get(0)?,
                        default_size: r.get(1)?,
                        default_count: r.get::<_, u32>(2)?,
                        clash_script_path: r.get(3)?,
                        api_network_mode: r.get(4)?,
                        script_name_prefix: r.get(5)?,
                        include_hy2_in_script: r.get::<_, i64>(6)? != 0,
                        create_dedicated_group: r.get::<_, i64>(7)? != 0,
                        dedicated_group_name: r.get(8)?,
                        updated_at: r.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub(crate) fn do_pool_save_settings(
        &self,
        mut s: DoPoolSettings,
    ) -> Result<DoPoolSettings, CoreError> {
        s.default_tag = validate_tag(&s.default_tag, "默认标签")?;
        let size = validate_slug_optional(&s.default_size, "默认机型")?;
        if size.is_empty() {
            return Err(CoreError::validation("默认机型不能为空"));
        }
        s.default_size = size;
        if !(1..=500).contains(&s.default_count) {
            return Err(CoreError::validation("每号默认数量需在 1–500 之间"));
        }
        if !matches!(
            s.api_network_mode.as_str(),
            "account_proxy" | "direct" | "inherit"
        ) {
            return Err(CoreError::validation("不支持的 DO API 网络模式"));
        }
        s.clash_script_path = s.clash_script_path.trim().to_string();
        s.script_name_prefix = s.script_name_prefix.trim().to_string();
        if s.script_name_prefix.is_empty() {
            s.script_name_prefix = "[自建] DO".into();
        }
        if s.script_name_prefix.chars().count() > 40 {
            return Err(CoreError::validation("节点命名前缀不能超过 40 个字符"));
        }
        s.dedicated_group_name = s.dedicated_group_name.trim().to_string();
        if s.dedicated_group_name.is_empty() {
            s.dedicated_group_name = "DO 节点池".into();
        }
        if s.dedicated_group_name.chars().count() > 40 {
            return Err(CoreError::validation("独立策略组名称不能超过 40 个字符"));
        }
        let prev_settings = self.do_pool_settings()?;
        if prev_settings.default_tag != s.default_tag {
            let active_pool_count: i64 = self.connection().query_row(
                "SELECT COUNT(*) FROM do_droplets WHERE is_temp_mother = 0",
                [],
                |r| r.get(0),
            )?;
            if active_pool_count > 0 {
                return Err(CoreError::conflict(
                    "当前仍有受管节点池实例，请先停费归零后再修改默认池标签",
                ));
            }
        }
        s.updated_at = now_iso();

        self.connection().execute(
            "INSERT INTO do_pool_settings(
                singleton_id, default_tag, default_size, default_count, clash_script_path,
                api_network_mode, script_name_prefix, include_hy2_in_script,
                create_dedicated_group, dedicated_group_name, updated_at
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(singleton_id) DO UPDATE SET
                default_tag=excluded.default_tag,
                default_size=excluded.default_size,
                default_count=excluded.default_count,
                clash_script_path=excluded.clash_script_path,
                api_network_mode=excluded.api_network_mode,
                script_name_prefix=excluded.script_name_prefix,
                include_hy2_in_script=excluded.include_hy2_in_script,
                create_dedicated_group=excluded.create_dedicated_group,
                dedicated_group_name=excluded.dedicated_group_name,
                updated_at=excluded.updated_at",
            params![
                s.default_tag,
                s.default_size,
                s.default_count,
                s.clash_script_path,
                s.api_network_mode,
                s.script_name_prefix,
                s.include_hy2_in_script as i64,
                s.create_dedicated_group as i64,
                s.dedicated_group_name,
                s.updated_at,
            ],
        )?;
        Ok(s)
    }

    pub(crate) fn do_pool_presets(&self) -> Result<Vec<DoPoolPreset>, CoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT id, name, is_active, base_image, vless_port, hy2_port, sni_domain,
                    source_vps_id, reality_public_key, reality_short_id, cert_fingerprint,
                    key_fingerprint, sealed_secrets IS NOT NULL, created_at, updated_at
             FROM do_pool_presets
             ORDER BY is_active DESC, created_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DoPoolPreset {
                id: r.get(0)?,
                name: r.get(1)?,
                is_active: r.get::<_, i64>(2)? != 0,
                base_image: effective_base_image(&r.get::<_, String>(3)?).to_owned(),
                vless_port: r.get(4)?,
                hy2_port: r.get(5)?,
                sni_domain: r.get(6)?,
                source_vps_id: r.get(7)?,
                reality_public_key: r.get(8)?,
                reality_short_id: r.get(9)?,
                cert_fingerprint: r.get(10)?,
                key_fingerprint: r.get(11)?,
                has_secrets: r.get::<_, i64>(12)? != 0,
                created_at: r.get(13)?,
                updated_at: r.get(14)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn do_pool_preset(&self, id: &str) -> Result<DoPoolPreset, CoreError> {
        self.do_pool_presets()?
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| CoreError::not_found("DO 预设密钥模板不存在"))
    }

    pub(crate) fn do_pool_active_preset_resolved(
        &self,
        seal: &SealingBox,
    ) -> Result<DoPresetResolved, CoreError> {
        let presets = self.do_pool_presets()?;
        let preset = presets.into_iter().find(|p| p.is_active).ok_or_else(|| {
            CoreError::validation("尚未激活预设密钥模板，请先在「预设密钥」中生成或导入")
        })?;
        self.do_pool_resolve_preset(&preset.id, seal)
    }

    pub(crate) fn do_pool_resolve_preset(
        &self,
        id: &str,
        seal: &SealingBox,
    ) -> Result<DoPresetResolved, CoreError> {
        let preset = self.do_pool_preset(id)?;
        let sealed: Option<String> = self
            .connection()
            .query_row(
                "SELECT sealed_secrets FROM do_pool_presets WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let secrets: DoPresetSecrets = sealed
            .and_then(|raw| seal.unseal_do_preset_secrets(id, &raw))
            .and_then(|json_str| serde_json::from_str(&json_str).ok())
            .ok_or_else(|| {
                CoreError::validation("无法解密预设密钥，请检查主密钥或重新生成/导入预设")
            })?;
        Ok(DoPresetResolved { preset, secrets })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Parameters map to individual preset columns"
    )]
    fn insert_preset_inner(
        &self,
        seal: &SealingBox,
        name: String,
        base_image: String,
        vless_port: u16,
        hy2_port: u16,
        sni_domain: String,
        source_vps_id: Option<String>,
        reality_public_key: String,
        reality_short_id: String,
        cert_fingerprint: String,
        key_fingerprint: String,
        secrets: &DoPresetSecrets,
        activate: bool,
    ) -> Result<DoPoolPreset, CoreError> {
        let id = format!("dopreset_{}", Uuid::new_v4().simple());
        let now = now_iso();
        let sealed = seal.seal_do_preset_secrets(&id, &encode_json(secrets)?)?;

        let tx = self.connection().unchecked_transaction()?;
        let dup: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM do_pool_presets WHERE name = ?1)",
            [&name],
            |r| r.get(0),
        )?;
        if dup {
            return Err(CoreError::conflict("预设密钥名称已存在"));
        }
        let existing_count: i64 =
            tx.query_row("SELECT COUNT(*) FROM do_pool_presets", [], |r| r.get(0))?;
        let make_active = activate || existing_count == 0;
        if make_active {
            tx.execute("UPDATE do_pool_presets SET is_active = 0", [])?;
        }
        tx.execute(
            "INSERT INTO do_pool_presets(
                id, name, is_active, base_image, vless_port, hy2_port, sni_domain,
                source_vps_id, reality_public_key, reality_short_id, cert_fingerprint,
                key_fingerprint, sealed_secrets, created_at, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?14)",
            params![
                id,
                name,
                make_active as i64,
                base_image,
                vless_port,
                hy2_port,
                sni_domain,
                source_vps_id,
                reality_public_key,
                reality_short_id,
                cert_fingerprint,
                key_fingerprint,
                sealed,
                now,
            ],
        )?;
        tx.commit()?;
        self.do_pool_preset(&id)
    }

    pub(crate) fn do_pool_create_preset_local(
        &self,
        seal: &SealingBox,
        input: DoPoolPresetCreateLocal,
    ) -> Result<DoPoolPreset, CoreError> {
        let name = validate_preset_name(&input.name)?;
        let base_image = validate_base_image(effective_base_image(&input.base_image))?;
        let sni = input
            .sni_domain
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_ascii_lowercase();
        let mat = generate_local_preset_material(input.vless_port, input.hy2_port, &sni)?;
        self.insert_preset_inner(
            seal,
            name,
            base_image,
            input.vless_port,
            input.hy2_port,
            sni,
            None,
            mat.reality_public_key,
            mat.reality_short_id,
            mat.cert_fingerprint,
            mat.key_fingerprint,
            &mat.secrets,
            input.activate,
        )
    }

    pub(crate) fn do_pool_clone_preset_from_vps(
        &self,
        seal: &SealingBox,
        input: DoPoolPresetCloneVps,
    ) -> Result<DoPoolPreset, CoreError> {
        let node = self.vps_node(input.vps_id.trim())?;
        let d = self.vps_credentials(&node.id, seal)?;
        let default_name = format!("VPS-{}", node.config.tag);
        let name = validate_preset_name(
            input
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&default_name),
        )?;
        let base_image = validate_base_image(effective_base_image(
            input.base_image.as_deref().unwrap_or_default(),
        ))?;
        let sni = node.config.sni_domain.trim().to_ascii_lowercase();
        let key_fp = compute_preset_key_fingerprint(
            node.config.vless_port,
            node.config.hy2_port,
            &sni,
            &d.uuid,
            &d.hy2_pass,
            &d.public_key,
            &d.short_id,
            &d.cert_fingerprint,
        );
        let secrets = DoPresetSecrets {
            uuid: d.uuid,
            private_key: d.private_key,
            hy2_pass: d.hy2_pass,
            cert_b64: d.cert_b64,
            key_b64: d.key_b64,
        };
        self.insert_preset_inner(
            seal,
            name,
            base_image,
            node.config.vless_port,
            node.config.hy2_port,
            sni,
            Some(node.id),
            d.public_key,
            d.short_id,
            d.cert_fingerprint,
            key_fp,
            &secrets,
            input.activate,
        )
    }

    pub(crate) fn do_pool_import_preset_manual(
        &self,
        seal: &SealingBox,
        input: DoPoolPresetImportManual,
    ) -> Result<DoPoolPreset, CoreError> {
        let name = validate_preset_name(&input.name)?;
        let base_image = validate_base_image(effective_base_image(&input.base_image))?;
        let sni = input
            .sni_domain
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_ascii_lowercase();
        let mat = validate_and_normalize_manual_material(
            input.vless_port,
            input.hy2_port,
            &sni,
            &input.uuid,
            &input.private_key,
            input.public_key.as_deref(),
            &input.short_id,
            &input.hy2_pass,
            &input.cert_b64,
            &input.key_b64,
        )?;
        self.insert_preset_inner(
            seal,
            name,
            base_image,
            input.vless_port,
            input.hy2_port,
            sni,
            None,
            mat.reality_public_key,
            mat.reality_short_id,
            mat.cert_fingerprint,
            mat.key_fingerprint,
            &mat.secrets,
            input.activate,
        )
    }

    pub(crate) fn do_pool_activate_preset(&self, id: &str) -> Result<DoPoolPreset, CoreError> {
        let _ = self.do_pool_preset(id)?;
        let tx = self.connection().unchecked_transaction()?;
        tx.execute("UPDATE do_pool_presets SET is_active = 0", [])?;
        tx.execute(
            "UPDATE do_pool_presets SET is_active = 1, updated_at = ?2 WHERE id = ?1",
            params![id, now_iso()],
        )?;
        tx.commit()?;
        self.do_pool_preset(id)
    }

    pub(crate) fn do_pool_remove_preset(&self, id: &str) -> Result<(), CoreError> {
        let target = self.do_pool_preset(id)?;
        let ref_droplets: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM do_droplets WHERE preset_id = ?1 AND is_temp_mother = 0",
            [id],
            |r| r.get(0),
        )?;
        let ref_snaps: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM do_snapshots WHERE preset_id = ?1",
            [id],
            |r| r.get(0),
        )?;
        if ref_droplets > 0 || ref_snaps > 0 {
            return Err(CoreError::conflict(format!(
                "仍有 {ref_droplets} 台运行实例或 {ref_snaps} 个快照关联此预设，请先清理或重建后再删除"
            )));
        }
        let tx = self.connection().unchecked_transaction()?;
        tx.execute("DELETE FROM do_pool_presets WHERE id = ?1", [id])?;
        if target.is_active {
            if let Some(next_id) = tx
                .query_row(
                    "SELECT id FROM do_pool_presets ORDER BY created_at DESC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                tx.execute(
                    "UPDATE do_pool_presets SET is_active = 1 WHERE id = ?1",
                    [next_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn do_accounts_raw(&self) -> Result<Vec<RawDoAccountRow>, CoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT id, name, sort_order, enabled, lifecycle_status,
                    sealed_api_token IS NOT NULL, token_hint, email, do_account_status,
                    droplet_limit, balance_json, region, size, snapshot_mode, pinned_snapshot_id,
                    default_count, profile_rel, browser_engine, proxy_id, timezone_mode,
                    locale_mode, timezone, locale, exit_ip, detected_at, note,
                    last_synced_at, last_error, created_at, updated_at, catalog_json
             FROM do_accounts
             ORDER BY sort_order ASC, created_at ASC, name COLLATE NOCASE ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RawDoAccountRow {
                id: r.get(0)?,
                name: r.get(1)?,
                sort_order: r.get(2)?,
                enabled: r.get::<_, i64>(3)? != 0,
                lifecycle_status: r.get(4)?,
                has_api_token: r.get::<_, i64>(5)? != 0,
                token_hint: r.get(6)?,
                email: r.get(7)?,
                do_account_status: r.get(8)?,
                droplet_limit: r.get(9)?,
                balance: r
                    .get::<_, Option<String>>(10)?
                    .and_then(|s| serde_json::from_str(&s).ok()),
                catalog: r
                    .get::<_, Option<String>>(30)?
                    .and_then(|s| serde_json::from_str(&s).ok()),
                region: r.get(11)?,
                size: r.get(12)?,
                snapshot_mode: r.get(13)?,
                pinned_snapshot_id: r.get(14)?,
                default_count: r.get(15)?,
                profile_rel: r.get(16)?,
                browser_engine: r.get(17)?,
                proxy_id: r.get(18)?,
                timezone_mode: r.get(19)?,
                locale_mode: r.get(20)?,
                timezone: r.get(21)?,
                locale: r.get(22)?,
                exit_ip: r.get(23)?,
                detected_at: r.get(24)?,
                note: r.get(25)?,
                last_synced_at: r.get(26)?,
                last_error: r.get(27)?,
                created_at: r.get(28)?,
                updated_at: r.get(29)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn do_account_raw(&self, id: &str) -> Result<RawDoAccountRow, CoreError> {
        self.do_accounts_raw()?
            .into_iter()
            .find(|a| a.id == id)
            .ok_or_else(|| CoreError::not_found("DO 账号不存在"))
    }

    pub(crate) fn do_account_sealed_token(&self, id: &str) -> Result<Option<String>, CoreError> {
        let sealed: Option<String> = self
            .connection()
            .query_row(
                "SELECT sealed_api_token FROM do_accounts WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(sealed)
    }

    pub(crate) fn do_account_token(
        &self,
        id: &str,
        seal: &SealingBox,
    ) -> Result<String, CoreError> {
        let Some(sealed) = self.do_account_sealed_token(id)? else {
            return Err(CoreError::validation("该 DO 账号尚未配置 API Token"));
        };
        seal.unseal_do_account_token(id, &sealed)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| CoreError::validation("无法解密该账号 API Token，请重新填写保存"))
    }

    pub(crate) fn do_account_save(
        &self,
        seal: &SealingBox,
        input: DoAccountSave,
    ) -> Result<RawDoAccountRow, CoreError> {
        let name = validate_account_name(&input.name)?;
        let lifecycle = if input.lifecycle_status.trim().is_empty() {
            "active".to_string()
        } else {
            input.lifecycle_status.trim().to_string()
        };
        if !matches!(lifecycle.as_str(), "active" | "disabled" | "closed") {
            return Err(CoreError::validation("账号生命周期状态无效"));
        }
        let enabled = if lifecycle == "active" {
            input.enabled
        } else {
            false
        };
        let region = validate_slug_optional(&input.region, "区域")?;
        let size = validate_slug_optional(&input.size, "机型")?;
        let snapshot_mode = if input.snapshot_mode.trim().is_empty() {
            "cloud_init".to_string()
        } else {
            input.snapshot_mode.trim().to_string()
        };
        if !matches!(snapshot_mode.as_str(), "auto" | "pinned" | "cloud_init") {
            return Err(CoreError::validation(
                "快照模式必须为 auto、pinned 或 cloud_init",
            ));
        }
        let pinned_snapshot_id = if snapshot_mode == "pinned" {
            let trimmed = input.pinned_snapshot_id.trim().to_string();
            if trimmed.is_empty()
                || trimmed.len() > 64
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(CoreError::validation(
                    "指定快照模式下必须填写有效的 Snapshot ID",
                ));
            }
            trimmed
        } else {
            input.pinned_snapshot_id.trim().to_string()
        };
        if let Some(cnt) = input.default_count {
            if !(1..=500).contains(&cnt) {
                return Err(CoreError::validation("单号默认创建数量需在 1–500 之间"));
            }
        }
        let browser_engine = if input.browser_engine.trim().is_empty() {
            "chrome".to_string()
        } else {
            input.browser_engine.trim().to_ascii_lowercase()
        };
        if !matches!(browser_engine.as_str(), "chrome" | "edge") {
            return Err(CoreError::validation("浏览器内核仅支持 chrome 或 edge"));
        }
        let timezone_mode = if input.timezone_mode.trim() == "fixed" {
            "fixed".to_string()
        } else {
            "auto".to_string()
        };
        let locale_mode = if input.locale_mode.trim() == "fixed" {
            "fixed".to_string()
        } else {
            "auto".to_string()
        };
        let proxy_id = input
            .proxy_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if input.note.len() > 2048 {
            return Err(CoreError::validation("备注不能超过 2048 字节"));
        }

        let existing = input
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|id| self.do_account_raw(id))
            .transpose()?;

        let id = existing
            .as_ref()
            .map(|e| e.id.clone())
            .unwrap_or_else(|| format!("doacc_{}", Uuid::new_v4().simple()));
        let profile_rel = existing
            .as_ref()
            .map(|e| e.profile_rel.clone())
            .unwrap_or_else(|| format!("{DO_PROFILE_ROOT}/{id}"));
        validate_do_profile_rel(&profile_rel)?;

        let db = self.connection();
        let dup: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM do_accounts WHERE name = ?1 AND id <> ?2)",
            params![name, id],
            |r| r.get(0),
        )?;
        if dup {
            return Err(CoreError::conflict("DO 账号名称已存在"));
        }

        // [F4] 普通编辑设为已注销归档（closed）时统一清除本地 API Token，且禁止同时写入新 Token
        let raw_token_input = input
            .api_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if lifecycle == "closed" && raw_token_input.is_some() {
            return Err(CoreError::validation(
                "已注销归档状态的账号不能保存 API Token，请先切换为启用状态",
            ));
        }

        let (sealed_token, token_hint): (Option<String>, Option<String>) =
            if lifecycle == "closed" || input.clear_api_token {
                (None, None)
            } else if let Some(raw_tok) = raw_token_input {
                if raw_tok.len() > 512 || raw_tok.contains(['\r', '\n', '\0']) {
                    return Err(CoreError::validation("API Token 格式无效"));
                }
                (
                    Some(seal.seal_do_account_token(&id, raw_tok)?),
                    Some(mask_do_token(raw_tok)),
                )
            } else if existing.is_some() {
                db.query_row(
                    "SELECT sealed_api_token, token_hint FROM do_accounts WHERE id = ?1",
                    [&id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
            } else {
                (None, None)
            };

        let now = now_iso();
        if let Some(prev) = existing {
            let timezone = if timezone_mode == "fixed" {
                input
                    .timezone
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or(prev.timezone)
            } else {
                prev.timezone
            };
            let locale = if locale_mode == "fixed" {
                input
                    .locale
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or(prev.locale)
            } else {
                prev.locale
            };
            let invalidate_catalog =
                lifecycle == "closed" || input.clear_api_token || raw_token_input.is_some();
            db.execute(
                "UPDATE do_accounts
                 SET name=?2, enabled=?3, lifecycle_status=?4, sealed_api_token=?5, token_hint=?6,
                     region=?7, size=?8, snapshot_mode=?9, pinned_snapshot_id=?10, default_count=?11,
                     browser_engine=?12, proxy_id=?13, timezone_mode=?14, locale_mode=?15,
                     timezone=?16, locale=?17, note=?18,
                     catalog_json=CASE WHEN ?20 != 0 THEN NULL ELSE catalog_json END,
                     updated_at=?19
                 WHERE id=?1",
                params![
                    id,
                    name,
                    enabled as i64,
                    lifecycle,
                    sealed_token,
                    token_hint,
                    region,
                    size,
                    snapshot_mode,
                    pinned_snapshot_id,
                    input.default_count,
                    browser_engine,
                    proxy_id,
                    timezone_mode,
                    locale_mode,
                    timezone,
                    locale,
                    input.note,
                    now,
                    invalidate_catalog as i64,
                ],
            )?;
        } else {
            let next_order: i32 = db.query_row(
                "SELECT COALESCE(MAX(sort_order) + 1, 0) FROM do_accounts",
                [],
                |r| r.get(0),
            )?;
            db.execute(
                "INSERT INTO do_accounts(
                    id, name, sort_order, enabled, lifecycle_status, sealed_api_token, token_hint,
                    region, size, snapshot_mode, pinned_snapshot_id, default_count, profile_rel,
                    browser_engine, proxy_id, timezone_mode, locale_mode, timezone, locale,
                    note, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?21)",
                params![
                    id,
                    name,
                    next_order,
                    enabled as i64,
                    lifecycle,
                    sealed_token,
                    token_hint,
                    region,
                    size,
                    snapshot_mode,
                    pinned_snapshot_id,
                    input.default_count,
                    profile_rel,
                    browser_engine,
                    proxy_id,
                    timezone_mode,
                    locale_mode,
                    input.timezone.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    input.locale.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                    input.note,
                    now,
                ],
            )?;
        }
        self.do_account_raw(&id)
    }

    pub(crate) fn do_account_update_detected_env(
        &self,
        id: &str,
        timezone: Option<&str>,
        locale: Option<&str>,
        exit_ip: Option<&str>,
    ) -> Result<(), CoreError> {
        self.connection().execute(
            "UPDATE do_accounts SET timezone=?2, locale=?3, exit_ip=?4, detected_at=?5, updated_at=?5 WHERE id=?1",
            params![id, timezone, locale, exit_ip, now_iso()],
        )?;
        Ok(())
    }

    pub(crate) fn do_account_remove(&self, id: &str) -> Result<RawDoAccountRow, CoreError> {
        let acc = self.do_account_raw(id)?;
        self.connection()
            .execute("DELETE FROM do_accounts WHERE id = ?1", [id])?;
        Ok(acc)
    }

    pub(crate) fn do_account_save_sync_error(
        &self,
        account_id: &str,
        error: &str,
    ) -> Result<(), CoreError> {
        self.connection().execute(
            "UPDATE do_accounts SET last_error = ?2, updated_at = ?3 WHERE id = ?1",
            params![account_id, error, now_iso()],
        )?;
        Ok(())
    }

    /// 仅当账号未归档且加密 Token 仍与发起请求时一致时才落盘目录缓存，防止并发换 Token/归档后写回旧目录。
    pub(crate) fn do_account_save_catalog_if_token_matches(
        &self,
        account_id: &str,
        expected_sealed_token: &str,
        catalog: &DoAccountCatalog,
    ) -> Result<bool, CoreError> {
        let catalog_json = encode_json(catalog)?;
        let updated = self.connection().execute(
            "UPDATE do_accounts
             SET catalog_json = ?2, updated_at = ?3
             WHERE id = ?1 AND lifecycle_status <> 'closed' AND sealed_api_token = ?4",
            params![account_id, catalog_json, now_iso(), expected_sealed_token],
        )?;
        Ok(updated > 0)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Sync writes account, balance, catalog, snapshots and droplets atomically"
    )]
    pub(crate) fn do_account_save_sync(
        &self,
        account_id: &str,
        info: &DoApiAccount,
        balance: Option<&DoAccountBalance>,
        catalog: Option<&DoAccountCatalog>,
        snapshots: &[DoApiSnapshot],
        pool_droplets: &[DoApiDroplet],
        temp_mothers: &[DoApiDroplet],
    ) -> Result<(), CoreError> {
        let now = now_iso();
        let balance_json = balance.map(encode_json).transpose()?;
        let tx = self.connection().unchecked_transaction()?;

        let catalog_json: Option<String> = match catalog {
            Some(new_cat) if new_cat.regions.is_empty() || new_cat.sizes.is_empty() => {
                let prev: Option<DoAccountCatalog> = tx
                    .query_row(
                        "SELECT catalog_json FROM do_accounts WHERE id = ?1",
                        [account_id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten()
                    .and_then(|s| serde_json::from_str(&s).ok());
                let merged = DoAccountCatalog {
                    regions: if new_cat.regions.is_empty() {
                        prev.as_ref().map(|p| p.regions.clone()).unwrap_or_default()
                    } else {
                        new_cat.regions.clone()
                    },
                    sizes: if new_cat.sizes.is_empty() {
                        prev.as_ref().map(|p| p.sizes.clone()).unwrap_or_default()
                    } else {
                        new_cat.sizes.clone()
                    },
                    synced_at: new_cat.synced_at.clone(),
                };
                Some(encode_json(&merged)?)
            }
            Some(new_cat) => Some(encode_json(new_cat)?),
            None => None,
        };

        tx.execute(
            "UPDATE do_accounts
             SET email=?2, do_account_status=?3, droplet_limit=?4,
                 balance_json=COALESCE(?5, balance_json),
                 catalog_json=COALESCE(?6, catalog_json),
                 last_synced_at=?7, last_error=NULL, updated_at=?7
             WHERE id=?1",
            params![
                account_id,
                info.email,
                info.status,
                info.droplet_limit,
                balance_json,
                catalog_json,
                now,
            ],
        )?;

        // 保留既有快照记录上的 preset 关联信息，避免同步覆盖
        let mut prev_snap_presets: HashMap<String, (Option<String>, Option<String>)> =
            HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT snapshot_id, preset_id, preset_key_fingerprint FROM do_snapshots WHERE account_id = ?1",
            )?;
            let rows = stmt.query_map([account_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
            })?;
            for row in rows {
                let (sid, pid, fp) = row?;
                prev_snap_presets.insert(sid, (pid, fp));
            }
        }
        tx.execute(
            "DELETE FROM do_snapshots WHERE account_id = ?1",
            [account_id],
        )?;
        for s in snapshots {
            let (pid, fp) = prev_snap_presets
                .get(&s.id)
                .cloned()
                .unwrap_or((None, None));
            tx.execute(
                "INSERT INTO do_snapshots(
                    account_id, snapshot_id, name, regions_json, size_gb, min_disk_size,
                    preset_id, preset_key_fingerprint, created_at, synced_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    account_id,
                    s.id,
                    s.name,
                    encode_json(&s.regions)?,
                    s.size_gigabytes,
                    s.min_disk_size,
                    pid,
                    fp,
                    s.created_at,
                    now,
                ],
            )?;
        }

        // 保留既有实例上的 preset / cloud_init / 关联代理节点 ID
        type DropletMetadata = (Option<String>, bool, Option<String>, Option<String>);
        let mut prev_droplet_meta: HashMap<i64, DropletMetadata> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT droplet_id, preset_id, use_cloud_init, imported_vless_node_id, imported_hy2_node_id
                 FROM do_droplets WHERE account_id = ?1",
            )?;
            let rows = stmt.query_map([account_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get(1)?,
                    r.get::<_, i64>(2)? != 0,
                    r.get(3)?,
                    r.get(4)?,
                ))
            })?;
            for row in rows {
                let (did, pid, ci, v_id, h_id) = row?;
                prev_droplet_meta.insert(did, (pid, ci, v_id, h_id));
            }
        }
        tx.execute(
            "DELETE FROM do_droplets WHERE account_id = ?1",
            [account_id],
        )?;

        let mut seen = HashSet::new();
        for (d, is_temp) in pool_droplets
            .iter()
            .map(|d| (d, false))
            .chain(temp_mothers.iter().map(|d| (d, true)))
        {
            if !seen.insert(d.id) {
                continue;
            }
            let batch_tag = d.tags.iter().find(|t| t.starts_with("batch-")).cloned();
            let (pid, ci, v_id, h_id) = prev_droplet_meta
                .get(&d.id)
                .cloned()
                .unwrap_or((None, false, None, None));
            tx.execute(
                "INSERT INTO do_droplets(
                    account_id, droplet_id, name, region, size_slug, status, public_ipv4,
                    tags_json, batch_tag, is_temp_mother, preset_id, use_cloud_init,
                    imported_vless_node_id, imported_hy2_node_id, created_at, synced_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                params![
                    account_id,
                    d.id,
                    d.name,
                    d.region.slug,
                    d.size_slug,
                    d.status,
                    d.public_ipv4(),
                    encode_json(&d.tags)?,
                    batch_tag,
                    is_temp as i64,
                    pid,
                    ci as i64,
                    v_id,
                    h_id,
                    d.created_at,
                    now,
                ],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    pub(crate) fn do_upsert_droplet(
        &self,
        account_id: &str,
        d: &DoApiDroplet,
        is_temp_mother: bool,
        preset_id: Option<&str>,
        use_cloud_init: bool,
    ) -> Result<(), CoreError> {
        let now = now_iso();
        let batch_tag = d.tags.iter().find(|t| t.starts_with("batch-")).cloned();
        self.connection().execute(
            "INSERT INTO do_droplets(
                account_id, droplet_id, name, region, size_slug, status, public_ipv4,
                tags_json, batch_tag, is_temp_mother, preset_id, use_cloud_init,
                created_at, synced_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
             ON CONFLICT(account_id, droplet_id) DO UPDATE SET
                name=excluded.name,
                region=excluded.region,
                size_slug=excluded.size_slug,
                status=excluded.status,
                public_ipv4=COALESCE(excluded.public_ipv4, do_droplets.public_ipv4),
                tags_json=excluded.tags_json,
                batch_tag=COALESCE(excluded.batch_tag, do_droplets.batch_tag),
                is_temp_mother=excluded.is_temp_mother,
                preset_id=COALESCE(excluded.preset_id, do_droplets.preset_id),
                use_cloud_init=excluded.use_cloud_init,
                synced_at=excluded.synced_at",
            params![
                account_id,
                d.id,
                d.name,
                d.region.slug,
                d.size_slug,
                d.status,
                d.public_ipv4(),
                encode_json(&d.tags)?,
                batch_tag,
                is_temp_mother as i64,
                preset_id,
                use_cloud_init as i64,
                d.created_at,
                now,
            ],
        )?;
        Ok(())
    }

    /// 仅刷新指定账号的快照表（保留 preset 关联指纹），绝不触碰 `do_droplets` 缓存。
    pub(crate) fn do_account_replace_snapshots(
        &self,
        account_id: &str,
        snapshots: &[DoApiSnapshot],
    ) -> Result<(), CoreError> {
        let now = now_iso();
        let tx = self.connection().unchecked_transaction()?;
        let mut prev_snap_presets: HashMap<String, (Option<String>, Option<String>)> =
            HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT snapshot_id, preset_id, preset_key_fingerprint FROM do_snapshots WHERE account_id = ?1",
            )?;
            let rows = stmt.query_map([account_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
            })?;
            for row in rows {
                let (sid, pid, fp) = row?;
                prev_snap_presets.insert(sid, (pid, fp));
            }
        }
        tx.execute(
            "DELETE FROM do_snapshots WHERE account_id = ?1",
            [account_id],
        )?;
        for s in snapshots {
            let (pid, fp) = prev_snap_presets
                .get(&s.id)
                .cloned()
                .unwrap_or((None, None));
            tx.execute(
                "INSERT INTO do_snapshots(
                    account_id, snapshot_id, name, regions_json, size_gb, min_disk_size,
                    preset_id, preset_key_fingerprint, created_at, synced_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    account_id,
                    s.id,
                    s.name,
                    encode_json(&s.regions)?,
                    s.size_gigabytes,
                    s.min_disk_size,
                    pid,
                    fp,
                    s.created_at,
                    now,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn do_tag_snapshot_preset(
        &self,
        account_id: &str,
        snapshot_name: &str,
        preset_id: &str,
        preset_key_fingerprint: &str,
    ) -> Result<usize, CoreError> {
        let updated = self.connection().execute(
            "UPDATE do_snapshots
             SET preset_id = ?3, preset_key_fingerprint = ?4
             WHERE account_id = ?1 AND name = ?2",
            params![account_id, snapshot_name, preset_id, preset_key_fingerprint],
        )?;
        Ok(updated)
    }

    pub(crate) fn do_remove_snapshot_cache(
        &self,
        account_id: &str,
        snapshot_id: &str,
    ) -> Result<(), CoreError> {
        self.connection().execute(
            "DELETE FROM do_snapshots WHERE account_id = ?1 AND snapshot_id = ?2",
            params![account_id, snapshot_id],
        )?;
        Ok(())
    }

    pub(crate) fn do_remove_droplets_cache(&self, refs: &[(String, i64)]) -> Result<(), CoreError> {
        let tx = self.connection().unchecked_transaction()?;
        for (aid, did) in refs {
            tx.execute(
                "DELETE FROM do_droplets WHERE account_id = ?1 AND droplet_id = ?2",
                params![aid, did],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn do_snapshots_all(
        &self,
        active_key_fp: Option<&str>,
    ) -> Result<Vec<DoSnapshotView>, CoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT s.account_id, a.name, s.snapshot_id, s.name, s.regions_json,
                    s.size_gb, s.min_disk_size, s.preset_id, s.preset_key_fingerprint,
                    s.created_at, s.synced_at
             FROM do_snapshots s
             JOIN do_accounts a ON a.id = s.account_id
             ORDER BY a.sort_order ASC, s.created_at DESC, s.name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let fp: Option<String> = r.get(8)?;
            let matches_active_preset = match (active_key_fp, fp.as_deref()) {
                (Some(act), Some(cur)) => act == cur,
                (_, None) => true, // 既有外部快照未绑定指纹时不误报过期
                _ => false,
            };
            Ok(DoSnapshotView {
                account_id: r.get(0)?,
                account_name: r.get(1)?,
                snapshot_id: r.get(2)?,
                name: r.get(3)?,
                regions: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
                size_gb: r.get(5)?,
                min_disk_size: r.get(6)?,
                preset_id: r.get(7)?,
                preset_key_fingerprint: fp,
                matches_active_preset,
                created_at: r.get(9)?,
                synced_at: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn do_droplets_all(&self) -> Result<Vec<DoDropletView>, CoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT d.account_id, a.name, d.droplet_id, d.name, d.region, d.size_slug,
                    d.status, d.public_ipv4, d.tags_json, d.batch_tag, d.is_temp_mother,
                    d.preset_id, d.use_cloud_init, d.imported_vless_node_id,
                    d.imported_hy2_node_id, d.created_at, d.synced_at
             FROM do_droplets d
             JOIN do_accounts a ON a.id = d.account_id
             ORDER BY d.is_temp_mother DESC, d.created_at DESC, a.sort_order ASC, d.name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DoDropletView {
                account_id: r.get(0)?,
                account_name: r.get(1)?,
                droplet_id: r.get::<_, i64>(2)?.to_string(),
                name: r.get(3)?,
                region: r.get(4)?,
                size_slug: r.get(5)?,
                status: r.get(6)?,
                public_ipv4: r.get(7)?,
                tags: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
                batch_tag: r.get(9)?,
                is_temp_mother: r.get::<_, i64>(10)? != 0,
                preset_id: r.get(11)?,
                use_cloud_init: r.get::<_, i64>(12)? != 0,
                imported_vless_node_id: r.get(13)?,
                imported_hy2_node_id: r.get(14)?,
                created_at: r.get(15)?,
                synced_at: r.get(16)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn do_pool_runs(&self) -> Result<Vec<DoPoolRun>, CoreError> {
        let mut stmt = self.connection().prepare(
            "SELECT id, action, status, summary_json, COALESCE(log_excerpt, ''),
                    error_message, started_at, finished_at
             FROM do_pool_runs
             ORDER BY started_at DESC, rowid DESC
             LIMIT 30",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DoPoolRun {
                id: r.get(0)?,
                action: r.get(1)?,
                status: r.get(2)?,
                summary: r.get(3)?,
                log: r.get(4)?,
                error: r.get(5)?,
                started_at: r.get(6)?,
                finished_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn do_pool_run_start(&self, id: &str, action: &str) -> Result<(), CoreError> {
        let tx = self.connection().unchecked_transaction()?;
        tx.execute(
            "INSERT INTO do_pool_runs(id, operation_id, action, status, started_at)
             VALUES (?1, ?1, ?2, 'running', ?3)",
            params![id, action, now_iso()],
        )?;
        tx.execute(
            "DELETE FROM do_pool_runs WHERE id NOT IN (
                SELECT id FROM do_pool_runs ORDER BY started_at DESC, rowid DESC LIMIT 30
             )",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn do_pool_run_finish(
        &self,
        id: &str,
        status: &str,
        summary: Option<&str>,
        log: &str,
        error: Option<&str>,
    ) -> Result<(), CoreError> {
        self.connection().execute(
            "UPDATE do_pool_runs
             SET status=?2, summary_json=?3, log_excerpt=?4, error_message=?5, finished_at=?6
             WHERE id=?1",
            params![id, status, summary, log, error, now_iso()],
        )?;
        Ok(())
    }

    /// 导入旧版 `do-accounts.json`（完全兼容 `do-accounts.example.json` 结构）。
    pub(crate) fn do_pool_import_json(
        &self,
        seal: &SealingBox,
        input: DoPoolImportJsonInput,
    ) -> Result<DoPoolImportJsonResult, CoreError> {
        let root: Value = serde_json::from_str(input.json_text.trim())
            .map_err(|e| CoreError::validation(format!("JSON 解析失败：{e}")))?;
        let obj = root
            .as_object()
            .ok_or_else(|| CoreError::validation("JSON 根节点必须是对象"))?;

        let mut warnings = Vec::new();
        let mut settings = self.do_pool_settings()?;
        let mut settings_dirty = false;
        if let Some(tag) = obj
            .get("defaultTag")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if let Ok(v) = validate_tag(tag, "默认标签") {
                settings.default_tag = v;
                settings_dirty = true;
            }
        }
        if let Some(sz) = obj
            .get("defaultSize")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if let Ok(v) = validate_slug_optional(sz, "默认机型") {
                if !v.is_empty() {
                    settings.default_size = v;
                    settings_dirty = true;
                }
            }
        }
        if let Some(cnt) = obj.get("defaultCount").and_then(Value::as_u64) {
            if (1..=500).contains(&cnt) {
                settings.default_count = cnt as u32;
                settings_dirty = true;
            }
        }
        if settings_dirty {
            let _ = self.do_pool_save_settings(settings);
        }

        let mut preset_imported = false;
        if input.import_preset {
            if let Some(p) = obj.get("preset").and_then(Value::as_object) {
                let uuid = p.get("uuid").and_then(Value::as_str).unwrap_or("").trim();
                let priv_k = p
                    .get("privateKey")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let pub_k = p
                    .get("publicKey")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let sid = p
                    .get("shortId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let hy2 = p
                    .get("hy2Pass")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let cert = p
                    .get("certB64")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let key = p.get("keyB64").and_then(Value::as_str).unwrap_or("").trim();

                let looks_placeholder = uuid.is_empty()
                    || uuid.contains("仅在使用")
                    || priv_k.is_empty()
                    || cert.is_empty()
                    || key.is_empty();
                if looks_placeholder {
                    warnings.push("JSON 中的 preset 密钥段未填写完整，已跳过预设导入".into());
                } else {
                    let base_image = p
                        .get("baseImage")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let vless_port = p
                        .get("vlessPort")
                        .and_then(Value::as_u64)
                        .and_then(|v| u16::try_from(v).ok())
                        .unwrap_or(56702);
                    let hy2_port = p
                        .get("hy2Port")
                        .and_then(Value::as_u64)
                        .and_then(|v| u16::try_from(v).ok())
                        .unwrap_or(443);
                    let sni_domain = p
                        .get("sni")
                        .and_then(Value::as_str)
                        .unwrap_or("aws.amazon.com")
                        .to_string();
                    let base_name = input
                        .preset_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("JSON 导入预设")
                        .to_string();
                    let mut final_name = base_name.clone();
                    let existing_names: HashSet<String> = self
                        .do_pool_presets()?
                        .into_iter()
                        .map(|x| x.name.to_ascii_lowercase())
                        .collect();
                    let mut suffix = 2u32;
                    while existing_names.contains(&final_name.to_ascii_lowercase()) {
                        final_name = format!("{base_name}-{suffix}");
                        suffix += 1;
                    }
                    match self.do_pool_import_preset_manual(
                        seal,
                        DoPoolPresetImportManual {
                            name: final_name,
                            base_image,
                            vless_port,
                            hy2_port,
                            sni_domain,
                            uuid: uuid.into(),
                            private_key: priv_k.into(),
                            public_key: pub_k,
                            short_id: sid.into(),
                            hy2_pass: hy2.into(),
                            cert_b64: cert.into(),
                            key_b64: key.into(),
                            activate: true,
                        },
                    ) {
                        Ok(_) => preset_imported = true,
                        Err(e) => warnings.push(format!("预设密钥导入失败：{}", e.message)),
                    }
                }
            }
        }

        let accounts_arr = obj
            .get("accounts")
            .and_then(Value::as_array)
            .ok_or_else(|| CoreError::validation("JSON 缺少 accounts 数组"))?;

        let existing_by_name: HashMap<String, RawDoAccountRow> = self
            .do_accounts_raw()?
            .into_iter()
            .map(|a| (a.name.to_ascii_lowercase(), a))
            .collect();

        let mut added_accounts = 0u32;
        let mut updated_accounts = 0u32;
        let mut skipped_accounts = 0u32;

        for (idx, item) in accounts_arr.iter().enumerate() {
            let Some(acc_obj) = item.as_object() else {
                warnings.push(format!("第 {} 项账号不是对象，已跳过", idx + 1));
                skipped_accounts += 1;
                continue;
            };
            let name = acc_obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                warnings.push(format!("第 {} 项账号缺少 name，已跳过", idx + 1));
                skipped_accounts += 1;
                continue;
            }
            let raw_token = acc_obj
                .get("token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains("****") && !s.contains("账号"))
                .map(ToString::to_string);
            let region = acc_obj
                .get("region")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let size = acc_obj
                .get("size")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let raw_snap = acc_obj
                .get("snapshotId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let (snapshot_mode, pinned_snapshot_id) = if raw_snap.is_empty()
                || raw_snap.eq_ignore_ascii_case("cloud-init")
                || raw_snap.eq_ignore_ascii_case("cloud_init")
            {
                ("cloud_init".into(), String::new())
            } else if raw_snap.eq_ignore_ascii_case("auto") {
                ("auto".into(), String::new())
            } else {
                ("pinned".into(), raw_snap.to_string())
            };
            let default_count = acc_obj
                .get("count")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| (1..=500).contains(v));
            let note = acc_obj
                .get("note")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let lifecycle_status = acc_obj
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "active" | "disabled" | "closed"))
                .unwrap_or("active")
                .to_string();
            let enabled = acc_obj
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(lifecycle_status == "active");

            if let Some(prev) = existing_by_name.get(&name.to_ascii_lowercase()) {
                if !input.overwrite_existing {
                    skipped_accounts += 1;
                    continue;
                }
                match self.do_account_save(
                    seal,
                    DoAccountSave {
                        id: Some(prev.id.clone()),
                        name: name.to_string(),
                        api_token: raw_token,
                        clear_api_token: false,
                        enabled,
                        lifecycle_status,
                        region,
                        size,
                        snapshot_mode,
                        pinned_snapshot_id,
                        default_count,
                        browser_engine: prev.browser_engine.clone(),
                        proxy_id: prev.proxy_id.clone(),
                        timezone_mode: prev.timezone_mode.clone(),
                        locale_mode: prev.locale_mode.clone(),
                        timezone: prev.timezone.clone(),
                        locale: prev.locale.clone(),
                        note: if note.is_empty() {
                            prev.note.clone()
                        } else {
                            note
                        },
                    },
                ) {
                    Ok(_) => updated_accounts += 1,
                    Err(e) => {
                        warnings.push(format!("更新账号 [{name}] 失败：{}", e.message));
                        skipped_accounts += 1;
                    }
                }
            } else {
                match self.do_account_save(
                    seal,
                    DoAccountSave {
                        id: None,
                        name: name.to_string(),
                        api_token: raw_token,
                        clear_api_token: false,
                        enabled,
                        lifecycle_status,
                        region,
                        size,
                        snapshot_mode,
                        pinned_snapshot_id,
                        default_count,
                        browser_engine: "chrome".into(),
                        proxy_id: None,
                        timezone_mode: "auto".into(),
                        locale_mode: "auto".into(),
                        timezone: None,
                        locale: None,
                        note,
                    },
                ) {
                    Ok(_) => added_accounts += 1,
                    Err(e) => {
                        warnings.push(format!("新增账号 [{name}] 失败：{}", e.message));
                        skipped_accounts += 1;
                    }
                }
            }
        }

        Ok(DoPoolImportJsonResult {
            added_accounts,
            updated_accounts,
            skipped_accounts,
            preset_imported,
            warnings,
        })
    }

    pub(crate) fn do_pool_export_json(
        &self,
        seal: &SealingBox,
        input: &DoPoolJsonExportInput,
    ) -> Result<String, CoreError> {
        let mode = input.mode.trim();
        if !matches!(mode, "masked" | "delivery" | "full_migration") {
            return Err(CoreError::validation(
                "JSON 导出模式必须为 masked、delivery 或 full_migration",
            ));
        }
        if mode == "full_migration" && !input.confirmed {
            return Err(CoreError::validation(
                "导出包含明文 API Token 与私钥的完整迁移 JSON 必须明确确认风险",
            ));
        }

        let settings = self.do_pool_settings()?;
        let accounts = self.do_accounts_raw()?;
        let filter_ids: HashSet<&str> = input.account_ids.iter().map(String::as_str).collect();
        let filtered_accounts: Vec<&RawDoAccountRow> = accounts
            .iter()
            .filter(|a| filter_ids.is_empty() || filter_ids.contains(a.id.as_str()))
            .collect();

        let droplets = self.do_droplets_all()?;
        let batch_filter = input
            .batch_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let active_preset = self.do_pool_presets()?.into_iter().find(|p| p.is_active);
        let active_key_fp = active_preset.as_ref().map(|p| p.key_fingerprint.as_str());
        let snapshots = self.do_snapshots_all(active_key_fp)?;

        if mode == "delivery" {
            let mut by_acc: HashMap<&str, Vec<&DoDropletView>> = HashMap::new();
            let mut delivery_preset_ids: Vec<String> = Vec::new();
            let mut seen_pids: HashSet<String> = HashSet::new();
            for d in &droplets {
                if d.is_temp_mother {
                    continue;
                }
                if !filter_ids.is_empty() && !filter_ids.contains(d.account_id.as_str()) {
                    continue;
                }
                if let Some(bt) = batch_filter {
                    if d.batch_tag.as_deref() != Some(bt) {
                        continue;
                    }
                }
                if let Some(ref pid) = d.preset_id {
                    if seen_pids.insert(pid.clone()) {
                        delivery_preset_ids.push(pid.clone());
                    }
                }
                by_acc.entry(d.account_id.as_str()).or_default().push(d);
            }
            if delivery_preset_ids.len() > 1 {
                return Err(CoreError::validation(
                    "当前筛选范围包含多套不同预设密钥的实例，请先按批次或账号筛选单一预设实例后再导出交付 JSON",
                ));
            }
            let effective_preset = if let Some(pid) = delivery_preset_ids.first() {
                self.do_pool_preset(pid).ok()
            } else {
                active_preset.clone()
            };
            let accounts_out: Vec<Value> = filtered_accounts
                .iter()
                .map(|a| {
                    let ds: Vec<Value> = by_acc
                        .get(a.id.as_str())
                        .into_iter()
                        .flat_map(|v| v.iter())
                        .map(|d| {
                            json!({
                                "dropletId": d.droplet_id,
                                "name": d.name,
                                "ip": d.public_ipv4,
                                "region": d.region,
                                "size": d.size_slug,
                                "status": d.status,
                                "batchTag": d.batch_tag,
                                "createdAt": d.created_at,
                            })
                        })
                        .collect();
                    json!({
                        "name": a.name,
                        "email": a.email,
                        "region": a.region,
                        "status": a.lifecycle_status,
                        "dropletLimit": a.droplet_limit,
                        "note": a.note,
                        "droplets": ds,
                    })
                })
                .collect();
            let payload = json!({
                "exportedAt": now_iso(),
                "mode": "delivery",
                "defaultTag": settings.default_tag,
                "preset": effective_preset.as_ref().map(|p| json!({
                    "name": p.name,
                    "vlessPort": p.vless_port,
                    "hy2Port": p.hy2_port,
                    "sni": p.sni_domain,
                    "publicKey": p.reality_public_key,
                    "shortId": p.reality_short_id,
                    "certFingerprint": p.cert_fingerprint,
                })),
                "accounts": accounts_out,
            });
            return serde_json::to_string_pretty(&payload)
                .map_err(|_| CoreError::internal("序列化交付 JSON 失败"));
        }

        let include_secrets = mode == "full_migration";
        let preset_val = if let Some(ref p) = active_preset {
            if include_secrets {
                let resolved = self.do_pool_resolve_preset(&p.id, seal)?;
                json!({
                    "baseImage": p.base_image,
                    "vlessPort": p.vless_port,
                    "hy2Port": p.hy2_port,
                    "sni": p.sni_domain,
                    "uuid": resolved.secrets.uuid,
                    "privateKey": resolved.secrets.private_key,
                    "publicKey": p.reality_public_key,
                    "shortId": p.reality_short_id,
                    "hy2Pass": resolved.secrets.hy2_pass,
                    "certFingerprint": p.cert_fingerprint,
                    "certB64": resolved.secrets.cert_b64,
                    "keyB64": resolved.secrets.key_b64,
                })
            } else {
                json!({
                    "name": p.name,
                    "baseImage": p.base_image,
                    "vlessPort": p.vless_port,
                    "hy2Port": p.hy2_port,
                    "sni": p.sni_domain,
                    "publicKey": p.reality_public_key,
                    "shortId": p.reality_short_id,
                    "certFingerprint": p.cert_fingerprint,
                })
            }
        } else {
            Value::Null
        };

        let mut accounts_json = Vec::with_capacity(filtered_accounts.len());
        for a in filtered_accounts {
            let snapshot_id = match a.snapshot_mode.as_str() {
                "cloud_init" => "cloud-init".to_string(),
                "pinned" => a.pinned_snapshot_id.clone(),
                _ => String::new(),
            };
            let token_val = if include_secrets {
                self.do_account_token(&a.id, seal).unwrap_or_default()
            } else {
                a.token_hint.clone().unwrap_or_default()
            };
            let active_ips: Vec<String> = droplets
                .iter()
                .filter(|d| {
                    d.account_id == a.id
                        && !d.is_temp_mother
                        && batch_filter.is_none_or(|bt| d.batch_tag.as_deref() == Some(bt))
                })
                .filter_map(|d| d.public_ipv4.clone())
                .collect();
            let snap_ids: Vec<&str> = snapshots
                .iter()
                .filter(|s| s.account_id == a.id)
                .map(|s| s.snapshot_id.as_str())
                .collect();

            let mut item = json!({
                "name": a.name,
                "token": token_val,
                "region": a.region,
                "snapshotId": snapshot_id,
                "count": a.default_count.unwrap_or(settings.default_count),
                "enabled": a.enabled,
                "status": a.lifecycle_status,
                "email": a.email,
                "dropletLimit": a.droplet_limit,
                "note": a.note,
            });
            if !a.size.is_empty() {
                item["size"] = json!(a.size);
            }
            if !include_secrets {
                item["balance"] = serde_json::to_value(&a.balance).unwrap_or(Value::Null);
                item["snapshots"] = json!(snap_ids);
                item["activeIps"] = json!(active_ips);
            }
            accounts_json.push(item);
        }

        let payload = json!({
            "defaultTag": settings.default_tag,
            "defaultSize": settings.default_size,
            "defaultCount": settings.default_count,
            "preset": preset_val,
            "accounts": accounts_json,
        });
        serde_json::to_string_pretty(&payload)
            .map_err(|_| CoreError::internal("序列化账号 JSON 失败"))
    }
}
