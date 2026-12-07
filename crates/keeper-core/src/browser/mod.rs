//! 浏览器生命周期、进程树回收（`BrowserRunRegistry`）、健康/优惠巡检、打开网页与临时窗口。

pub mod chrome_profile_import;
pub mod environment;
pub mod executable;
pub mod health;
pub mod inspection;
pub mod launcher;
pub mod locks;
pub mod open_page;
pub mod page_scripts;
pub mod profile_prefs;
pub mod promo;
pub mod runs;
pub mod temporary_windows;

pub use environment::{
    build_environment_snapshot, inherited_environment, is_environment_pending, normalize_locale,
    normalize_timezone, validate_fixed_environment, DEFAULT_BROWSER_LOCALE,
};
pub use executable::{
    find_browser_executable, find_chrome_executable, find_edge_executable, BrowserEngine,
};
pub use health::{
    evaluate_health_probe, merge_status_observation, AccountStatusRecord, HealthCheckResult,
    HealthProbeOptions, SESSION_OK, SESSION_OUT, SESSION_REAUTH, SESSION_UNKNOWN,
};
pub use inspection::{
    inspect_accounts_batch, read_account_status_dto, refresh_account_status, should_backfill_plan,
    InspectAccountContext,
};
pub use launcher::{
    AutomationBrowserHandle, BrowserLauncher, LaunchProxyOptions, LaunchSpec, ManualBrowserHandle,
};
pub use locks::{AccountLockGuard, AccountLockRegistry};
pub use open_page::{OpenPageManager, OPEN_PAGE_PROXY_BYPASS};
pub use page_scripts::{
    build_script_invocation, load_page_script, read_chatgpt_url, CHATGPT_HEALTH_SCRIPT_NAME,
    CHATGPT_PROMO_SCRIPT_NAME, DEFAULT_CHATGPT_URL,
};
pub use profile_prefs::apply_webrtc_profile_policy;
pub use promo::{evaluate_promo_probe, probe_promo_and_plan_on_automation, PromoProbeEvaluation};
pub use runs::{BrowserRunRegistry, RegisterRunInput};
pub use temporary_windows::{
    StoredTemporaryWindow, StoredTemporaryWindowTrash, TemporaryWindowManager,
};
