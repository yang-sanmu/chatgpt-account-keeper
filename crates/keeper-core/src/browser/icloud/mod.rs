//! iCloud 隐藏邮件地址（Hide My Email）完整模块：状态模型、双源 OOPIF CDP 浏览器控制与持久化管理器。

pub mod browser;
pub mod manager;
pub mod model;

pub use browser::{
    validate_icloud_profile_rel, validate_icloud_resource_id, CdpIcloudBrowser,
    IcloudBrowserDriver, IcloudBrowserHooks, IcloudEndpointConfig, IcloudListSnapshot,
    ICLOUD_HOME_URL, ICLOUD_PROFILE_REL, ICLOUD_PROFILE_ROOT, ICLOUD_RESOURCE_ID,
    ICLOUD_RESOURCE_PREFIX,
};
pub use manager::{IcloudDeleteProgress, IcloudManager, IcloudManagerOptions};
pub use model::{
    classify_icloud_failure, compute_account_key, merge_icloud_emails, next_allowed_create,
    parse_icloud_list, retry_after_time, validate_delete_emails, validate_icloud_config,
    IcloudError, IcloudStoredConfig, IcloudStoredData, PendingCreateIntent, PendingDeleteIntent,
    HOUR_MS,
};
