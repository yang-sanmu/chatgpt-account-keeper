//! 浏览器生命周期、进程树回收（`BrowserRunRegistry`）、健康/优惠巡检、打开网页、临时窗口及 P3b 重自动化流。

pub mod auto_relogin;
pub mod chat;
pub mod chrome_profile_import;
pub mod environment;
pub mod executable;
pub mod health;
pub mod humanize;
pub mod icloud;
pub mod inspection;
pub mod launcher;
pub mod locks;
pub mod login;
pub mod open_page;
pub mod page_scripts;
pub mod profile_prefs;
pub mod promo;
pub mod runs;
pub mod selector_check;
pub mod session_policy;
pub mod temporary_windows;

pub use auto_relogin::{
    auto_relogin_on_session, auto_relogin_on_session_with_hook, classify_blocked_account,
    classify_human_challenge, classify_network_error, classify_signup_flow, relogin_accounts_batch,
    relogin_single_account_with_queue, should_attempt_auto_relogin, AutoReloginConfig,
    AutoReloginOutcome, ReloginPageSignals,
};
pub use chat::{
    commit_window, extract_next_question, read_conversation_state, run_account_once,
    run_account_once_with_options, run_agent, select_set_for_account, send_prompt,
    validate_selector_config, AgentRunResult, ChatError, RunAccountContext, RunAccountOptions,
    SelectorsConfig, SendPromptOptions, SendPromptOutcome,
};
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
pub use icloud::{
    detect_icloud_site_from_host, icloud_home_url_for_site, resolve_icloud_profile_dir,
    validate_icloud_profile_rel, validate_icloud_resource_id, AccountBrowserFactoryFn,
    BrowserFactoryFn, CdpIcloudBrowser, ClockFn, DeleteProgressFn, IcloudAccountWorker,
    IcloudAccountWorkerOptions, IcloudDeleteProgress, IcloudEndpointConfig, IcloudMultiManager,
    IcloudMultiManagerOptions, DEFAULT_BACKGROUND_CONCURRENCY, DEFAULT_DELETE_CONCURRENCY,
    ICLOUD_HOME_URL, ICLOUD_HOME_URL_CN, ICLOUD_HOME_URL_GLOBAL, ICLOUD_PROFILE_REL,
    ICLOUD_PROFILE_ROOT, ICLOUD_RESOURCE_ID, ICLOUD_RESOURCE_PREFIX, MAX_DELETE_BATCH,
};
pub use inspection::{
    inspect_accounts_batch, read_account_status_dto, refresh_account_status,
    refresh_account_status_with_queue, should_backfill_plan, status_refresh_failure,
    InspectAccountContext,
};
pub use launcher::{
    AutomationBrowserHandle, BrowserLauncher, LaunchProxyOptions, LaunchSpec, ManualBrowserHandle,
};
pub use locks::{AccountLockGuard, AccountLockRegistry};
pub use login::{is_terminal_login_status, LoginManager, LoginOptions, StartedLoginTask};
pub use open_page::{OpenPageManager, OPEN_PAGE_PROXY_BYPASS};
pub use page_scripts::{
    build_script_invocation, load_page_script, load_raw_selectors_json, read_chatgpt_url,
    CHATGPT_CHAT_SCRIPT_NAME, CHATGPT_HEALTH_SCRIPT_NAME, CHATGPT_PROMO_SCRIPT_NAME,
    CHATGPT_RELOGIN_SCRIPT_NAME, DEFAULT_CHATGPT_URL, ICLOUD_HME_SCRIPT_NAME,
};
pub use profile_prefs::apply_webrtc_profile_policy;
pub use promo::{evaluate_promo_probe, probe_promo_and_plan_on_automation, PromoProbeEvaluation};
pub use runs::{BrowserRunRegistry, RegisterRunInput};
pub use selector_check::{
    check_selectors_for_account, check_selectors_for_account_with_queue, probe_selectors,
    summarize_selector_report, SelectorCheckReport, SelectorGroupProbe,
};
pub use session_policy::{
    clear_session_on_automation, prepare_session_for_login, should_clear_session_before_login,
    CODE_SESSION_CLEAR_FAILED, CODE_SESSION_CLEAR_STILL_AUTHENTICATED,
};
pub use temporary_windows::{
    StoredTemporaryWindow, StoredTemporaryWindowTrash, TemporaryWindowManager,
};
