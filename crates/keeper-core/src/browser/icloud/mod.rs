//! iCloud 隐藏邮件地址（Hide My Email）完整模块：状态模型、双源 OOPIF CDP 浏览器控制与持久化管理器。

pub mod browser;
pub mod manager;
pub mod model;

pub use browser::{
    detect_icloud_site_from_host, icloud_home_url_for_site, resolve_icloud_profile_dir,
    validate_icloud_profile_rel, validate_icloud_resource_id, CdpIcloudBrowser,
    IcloudBrowserDriver, IcloudBrowserHooks, IcloudEndpointConfig, IcloudListSnapshot,
    ICLOUD_HOME_URL, ICLOUD_HOME_URL_CN, ICLOUD_HOME_URL_GLOBAL, ICLOUD_PROFILE_REL,
    ICLOUD_PROFILE_ROOT, ICLOUD_RESOURCE_ID, ICLOUD_RESOURCE_PREFIX,
};
pub use manager::{
    AccountBrowserFactoryFn, BrowserFactoryFn, ClockFn, DeleteProgressFn, IcloudAccountWorker,
    IcloudAccountWorkerOptions, IcloudDeleteProgress, IcloudMultiManager,
    IcloudMultiManagerOptions, DEFAULT_BACKGROUND_CONCURRENCY, DEFAULT_DELETE_CONCURRENCY,
};
pub use model::{
    classify_icloud_failure, classify_icloud_failure_for_action, compute_account_key,
    compute_account_key_for_region, compute_equivalent_account_keys, count_cloud_emails,
    is_email_cap_reached, merge_icloud_emails, next_allowed_create, next_allowed_create_with_mode,
    parse_icloud_list, remaining_email_capacity, retry_after_time, validate_delete_emails,
    validate_icloud_config, validate_icloud_display_name, validate_icloud_global_config,
    validate_icloud_site, IcloudEffectiveConfig, IcloudError, IcloudGlobalConfig,
    IcloudStoredConfig, IcloudStoredData, PendingCreateIntent, PendingDeleteIntent,
    RecentDeletedEmail, HOUR_MS, MAX_DELETE_BATCH, MAX_ICLOUD_EMAIL_CAP,
};
