//! 账号浏览器环境配置（语言 / 时区规范化与快照对比，对齐 `src/environmentConfig.js`）。

use crate::dto::{AccountView, EnvironmentConfigurationDto, EnvironmentSnapshotDto, GroupDto};
use crate::error::CoreError;
use crate::network::geo::LaunchRegion;

pub const DEFAULT_BROWSER_LOCALE: &str = "zh-CN";

pub fn inherited_environment(account_id: &str) -> EnvironmentConfigurationDto {
    EnvironmentConfigurationDto {
        account_id: account_id.to_string(),
        mode: "inherit".into(),
        locale: None,
        timezone: None,
        version: 0,
        updated_at: None,
    }
}

/// 校验并规范化 BCP-47 语言标签（如 `zh-CN`、`en-US`、`zh-Hans-CN`）。
pub fn normalize_locale(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return None;
    }
    let normalized = trimmed.replace('_', "-");
    let parts: Vec<&str> = normalized.split('-').collect();
    let lang = *parts.first()?;
    if !(2..=3).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut out = Vec::with_capacity(parts.len());
    out.push(lang.to_ascii_lowercase());
    for (idx, part) in parts.iter().enumerate().skip(1) {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        if idx == 1 && part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
            let mut chars = part.chars();
            let first = chars.next()?.to_ascii_uppercase();
            let rest: String = chars.map(|c| c.to_ascii_lowercase()).collect();
            out.push(format!("{first}{rest}"));
        } else if part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
            out.push(part.to_ascii_uppercase());
        } else if part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()) {
            out.push((*part).to_string());
        } else if (4..=8).contains(&part.len()) {
            out.push(part.to_ascii_lowercase());
        } else {
            return None;
        }
    }
    Some(out.join("-"))
}

/// 校验 IANA 时区名称（拒绝 `+08:00` / `-05:00` 偏移量与拼写错误，使用 IANA 时区数据库核验）。
pub fn normalize_timezone(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 80
        || trimmed.starts_with('+')
        || trimmed.starts_with('-')
    {
        return None;
    }
    if !matches!(trimmed, "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT") && !trimmed.contains('/') {
        return None;
    }
    jiff::tz::TimeZone::get(trimmed).ok()?;
    Some(trimmed.to_string())
}

pub fn validate_fixed_environment(
    locale: &str,
    timezone: &str,
) -> Result<(String, String), CoreError> {
    let loc = normalize_locale(locale);
    let tz = normalize_timezone(timezone);
    match (loc, tz) {
        (Some(l), Some(t)) => Ok((l, t)),
        _ => Err(CoreError::validation(
            "请提供有效的语言标签与 IANA 时区，例如 zh-CN 和 Asia/Shanghai",
        )),
    }
}

pub fn build_environment_snapshot(
    account: &AccountView,
    environment: &EnvironmentConfigurationDto,
    group: Option<&GroupDto>,
    region: &LaunchRegion,
) -> EnvironmentSnapshotDto {
    let fixed = environment.mode == "fixed";
    let source = if fixed {
        "account"
    } else if group.is_some_and(|g| g.tz_manual) {
        "group_manual"
    } else {
        "group_auto"
    };
    let locale = if fixed {
        environment
            .locale
            .clone()
            .unwrap_or_else(|| DEFAULT_BROWSER_LOCALE.into())
    } else {
        region
            .locale
            .clone()
            .unwrap_or_else(|| DEFAULT_BROWSER_LOCALE.into())
    };
    let timezone_id = if fixed {
        environment.timezone.clone()
    } else {
        region.timezone_id.clone()
    };
    let locale_source = if fixed || region.locale.is_some() {
        source
    } else {
        "application_default"
    };
    let timezone_source = if fixed || region.timezone_id.is_some() {
        source
    } else {
        "browser_default"
    };

    EnvironmentSnapshotDto {
        mode: environment.mode.clone(),
        version: environment.version,
        group_id: if fixed {
            None
        } else {
            account.group_id.clone()
        },
        locale,
        timezone_id,
        locale_source: locale_source.into(),
        timezone_source: timezone_source.into(),
    }
}

pub fn is_environment_pending(
    current: &EnvironmentSnapshotDto,
    next: &EnvironmentSnapshotDto,
) -> bool {
    current.mode != next.mode
        || current.version != next.version
        || current.group_id != next.group_id
        || current.locale != next.locale
        || current.timezone_id != next.timezone_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_locale_and_timezone() {
        assert_eq!(normalize_locale("zh_cn").as_deref(), Some("zh-CN"));
        assert_eq!(
            normalize_locale("zh-hans-cn").as_deref(),
            Some("zh-Hans-CN")
        );
        assert_eq!(normalize_locale("en-us").as_deref(), Some("en-US"));
        assert_eq!(normalize_locale(""), None);
        assert_eq!(normalize_locale("invalid_locale_tag_12345"), None);

        assert_eq!(
            normalize_timezone("Asia/Shanghai").as_deref(),
            Some("Asia/Shanghai")
        );
        assert_eq!(
            normalize_timezone("America/Argentina/Buenos_Aires").as_deref(),
            Some("America/Argentina/Buenos_Aires")
        );
        assert_eq!(normalize_timezone("UTC").as_deref(), Some("UTC"));
        assert_eq!(normalize_timezone("+08:00"), None);
        assert_eq!(normalize_timezone("InvalidZone"), None);
    }
}
