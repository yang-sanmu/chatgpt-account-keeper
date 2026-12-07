//! 原生薄 CDP 生产层（连接多路复用、OOPIF 会话注册表、UA-CH 身份屏障、轻量手动模式、自动化网络采集与 `Fetch` 逃生阀）。

pub mod client;
pub mod endpoint;
pub mod identity;
pub mod manual;
pub mod network;
pub mod target;

pub use client::{
    resolve_ws_endpoint, validate_loopback_ws_url, CdpClient, CdpError, CdpEvent, WaitUntil,
    DEFAULT_CDP_COMMAND_TIMEOUT, DEFAULT_CDP_CONNECT_TIMEOUT,
};
pub use endpoint::{
    parse_devtools_active_port, read_previous_port_file, reserve_local_debug_port,
    wait_for_headless_devtools_endpoint, wait_for_interactive_cdp_endpoint,
    DEVTOOLS_ENDPOINT_TIMEOUT, INTERACTIVE_CDP_TIMEOUT,
};
pub use identity::{
    normalize_headless_brand_list, normalize_headless_identity, normalize_headless_user_agent,
    probe_headless_identity, BrowserIdentity, HeadlessIdentityCache, IdentityBarrier,
    IdentityBarrierConfig, HEADLESS_IDENTITY_CACHE_TTL,
};
pub use manual::{ManualBrowser, ManualPageInfo};
pub use network::{CapturedExchange, FetchResponseInterceptor, NetworkCollector};
pub use target::{AttachedTarget, TargetRegistry};
