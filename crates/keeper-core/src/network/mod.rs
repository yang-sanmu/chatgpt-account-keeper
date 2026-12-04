//! 网络模式、代理节点/订阅管理、`yaml-rust2` 配置编解码、`mihomo` 纳管与出口地区探测。

pub mod connection_mode;
pub mod custom_proxy;
pub mod geo;
pub mod group_path_plan;
pub mod host_network;
pub mod mihomo_config;
pub mod mihomo_locator;
pub mod proxy_manager;
pub mod subscriptions;
pub mod yaml_codec;

pub use connection_mode::{
    compile_connection_routes, is_udp_only_proxy_type, normalize_network_config,
    resolve_system_proxy, udp_dialer_conflict, upstream_supports_udp, NetworkConfig, NetworkMode,
    StoredProxyNode, SystemProxyInfo, UdpConflict,
};
pub use group_path_plan::{
    compile_group_path_plan, get_strict_network_capabilities, StrictNetworkCapabilitiesDto,
};
pub use host_network::{
    evaluate_network_environment, get_cached_host_network_snapshot, refresh_host_network_snapshot,
    NetworkEnvironmentDto, NetworkInterfaceDto, TunConflictDto,
};
pub use proxy_manager::{
    BatchDirectOutboundResultDto, CustomConfigDetailsDto, CustomConfigPreviewNodeDto,
    CustomConfigPreviewResultDto, CustomProxyDetailsDto, ImportProxyCountDto, LegacySubscription,
    LegacySubscriptionSummaryDto, MihomoInfoDto, MissingNodeBindingDto, NetworkConfigResultDto,
    ProxyManager, ProxyNodeDto, ProxyNodeTestResultDto, ProxyRuntimeOutcomeDto, ProxyStatusDto,
    ProxyStoreSnapshot, ProxySubscriptionItemDto, RenameNodeResultDto, SaveCustomConfigInput,
    SaveCustomConfigItemInput, SaveCustomConfigResultDto, SetRuntimeDirectoryResultDto,
    SubscriptionCommitResultDto, SubscriptionOpResultItemDto, TestAllNodesInput,
    TestAllNodesResultDto, TestNodeProgress,
};
pub use subscriptions::StoredSubscription;
