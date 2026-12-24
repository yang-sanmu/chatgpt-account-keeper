//! `mihomo` 边车生命周期、多订阅与自定义节点编排、端口让路、独立测速与 Geo 探测。
//!
//! 对齐 `src/proxyManager.js`：
//! - 所有 `mihomo` 子进程（主边车 / 测速与查询边车 / 直出旁路 / 订阅桥接）统一通过
//!   `crate::process::launch` 在独立进程树容器（Windows Job Object / Unix PGID）中启动；
//! - 配置序列化统一走 `yaml-rust2`（`crate::network::yaml_codec`）；
//! - 端口冲突自动向后让路（最多 12 段 × 1000），严禁按进程名强杀用户的 Clash Verge；
//! - 测速与账号查询使用独立辅助边车，绝不打断承载浏览器流量的主边车。

mod do_pool;
mod vps;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::dto::GroupDto;
use crate::error::{codes, CoreError};
use crate::network::connection_mode::{
    compile_connection_routes, is_udp_only_proxy_type, normalize_network_config,
    resolve_system_proxy, udp_dialer_conflict, upstream_supports_udp, CompileRoutesInput,
    NetworkConfig, NetworkMode, StoredProxyNode, SystemProxyInfo, UdpConflict,
};
use crate::network::custom_proxy::{
    custom_config_node_id, custom_node_kind, parse_custom_config_input, parse_custom_proxies,
    parse_single_custom_node_yaml, stringify_custom_node_yaml, validate_node_display_name,
};
use crate::network::geo::{
    lookup_through_proxy, preview_group_region, GeoRegionCache, LaunchRegion,
};
use crate::network::host_network::{
    evaluate_network_environment, get_cached_host_network_snapshot, is_loopback_host,
    refresh_host_network_snapshot, NetworkEnvironmentDto,
};
use crate::network::mihomo_config::{
    assert_no_system_proxy_loop, build_direct_bypass_config, build_mihomo_runtime_config,
    build_system_bridge_config, find_occupied_ports, is_port_available, reserve_loopback_ports,
    wait_all_ports_ready, wait_mihomo_config_applied, RuntimeConfigParams,
};
use crate::network::mihomo_locator::{
    default_clash_verge_dir, find_mihomo_executable, find_mihomo_in_directory,
    validate_mihomo_executable, LocateMihomoOptions,
};
use crate::network::subscriptions::{
    allocate_proxy_slots, assign_stable_ports, fetch_subscription, fetch_subscription_text,
    merge_proxy_nodes, merge_subscription_nodes, normalize_proxy_port,
    parse_subscription_yaml_text, select_runtime_proxy_nodes, subscription_host, subscription_url,
    StoredSubscription,
};
use crate::network::yaml_codec::{emit_json_as_yaml, stable_json};
use crate::process::{launch, LaunchRequest, ManagedProcess, StdioMode};
use crate::storage::repository::{now_iso, KeeperRepository};

pub const DEFAULT_BASE_PORT: u16 = 21000;
pub const API_PORT_OFFSET: u16 = 999;
pub const TEST_API_PORT: u16 = 20999;
const MAX_SUBSCRIPTION_CONCURRENCY: usize = 3;
const MAX_STATE_NODES_JSON_BYTES: usize = 6 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySubscription {
    pub url: String,
    pub updated_at: Option<String>,
}

/// 代理配置完整存储快照（含敏感字段，仅限核心内部使用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ProxyStoreSnapshot {
    pub subscription: Option<LegacySubscription>,
    pub subscriptions: Vec<StoredSubscription>,
    pub has_managed_subscriptions: bool,
    pub nodes: Vec<StoredProxyNode>,
    pub mihomo_path: Option<String>,
    pub clash_verge_dir: Option<String>,
    pub network: NetworkConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct NetworkConfigResultDto {
    pub config: NetworkConfig,
    pub system_proxy: SystemProxyInfo,
    pub environment: NetworkEnvironmentDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct MihomoInfoDto {
    pub path: Option<String>,
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct LegacySubscriptionSummaryDto {
    pub configured: bool,
    pub host: String,
    pub updated_at: Option<String>,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProxySubscriptionItemDto {
    pub id: String,
    pub name: String,
    pub configured: bool,
    pub host: Option<String>,
    pub updated_at: Option<String>,
    pub attempted_at: Option<String>,
    pub error: Option<String>,
    pub count: u32,
    pub missing_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProxyNodeDto {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub source_id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub original_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub custom_named: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub custom_kind: Option<String>,
    #[serde(rename = "type")]
    pub node_type: Option<String>,
    pub server: Option<String>,
    pub port: Option<u16>,
    pub enabled: bool,
    pub missing: bool,
    pub direct_outbound: bool,
    pub udp_only: bool,
    pub udp_supported: bool,
    pub latency_ms: Option<u32>,
    pub latency_ok: Option<bool>,
    pub latency_message: Option<String>,
    pub latency_tested_at: Option<String>,
    pub local_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProxyStatusDto {
    pub running: bool,
    pub mihomo: MihomoInfoDto,
    pub node_count: u32,
    pub routed_node_count: u32,
    pub subscription: Option<LegacySubscriptionSummaryDto>,
    pub clash_verge_dir: Option<String>,
    pub base_port: u16,
    pub base_port_shifted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProxyRuntimeOutcomeDto {
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub nodes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub base_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub reused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SetRuntimeDirectoryResultDto {
    pub clash_verge_dir: Option<String>,
    pub mihomo: MihomoInfoDto,
    pub runtime: ProxyRuntimeOutcomeDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CustomProxyDetailsDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub id: Option<String>,
    pub name: String,
    pub protocol: String,
    pub server: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CustomConfigPreviewNodeDto {
    pub name: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub server: String,
    pub port: u16,
    pub yaml: String,
    pub udp_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CustomConfigPreviewResultDto {
    pub nodes: Vec<CustomConfigPreviewNodeDto>,
    pub skipped: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CustomConfigDetailsDto {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub node_type: String,
    pub server: String,
    pub port: u16,
    pub yaml: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SaveCustomConfigItemInput {
    pub name: String,
    pub yaml: String,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub direct_outbound: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SaveCustomConfigInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub id: Option<String>,
    pub items: Vec<SaveCustomConfigItemInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SaveCustomConfigResultDto {
    pub ok: bool,
    pub count: u32,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ImportProxyCountDto {
    pub count: u32,
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RenameNodeResultDto {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub original_name: Option<String>,
    pub custom_named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BatchDirectOutboundResultDto {
    pub ok: bool,
    pub count: u32,
    pub ids: Vec<String>,
    pub direct_outbound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct MissingNodeBindingDto {
    pub id: String,
    pub name: String,
    pub bindings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SubscriptionOpResultItemDto {
    pub index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub duplicate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub added: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub updated: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub removed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub skipped: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub missing: Option<Vec<MissingNodeBindingDto>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct SubscriptionCommitResultDto {
    pub results: Vec<SubscriptionOpResultItemDto>,
    pub routes_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ProxyNodeTestResultDto {
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub delay: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub message: Option<String>,
    pub tested_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TestAllNodesInput {
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub scope: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub source_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct TestAllNodesResultDto {
    pub results: Vec<ProxyNodeTestResultDto>,
    pub total: u32,
}

#[derive(Debug, Clone)]
pub struct TestNodeProgress {
    pub done: u32,
    pub total: u32,
    pub node_id: String,
    pub node_name: String,
    pub result: ProxyNodeTestResultDto,
}

#[derive(Debug, Clone)]
struct NodeLatencyRecord {
    ok: bool,
    delay: Option<u32>,
    message: Option<String>,
    tested_at: String,
}

struct ManagedSidecar {
    process: ManagedProcess,
    last_stderr: Arc<Mutex<Option<String>>>,
}

impl ManagedSidecar {
    fn is_running(&self) -> bool {
        self.process.is_running()
    }

    fn try_exit_code(&self) -> Option<u32> {
        self.process.try_exit_code()
    }

    fn last_error_line(&self) -> Option<String> {
        self.last_stderr.lock().ok().and_then(|g| g.clone())
    }

    fn terminate_and_wait(&mut self, timeout: Duration) {
        let _ = self.process.terminate_and_wait(timeout);
    }
}

#[derive(Default)]
struct RuntimeState {
    main_child: Option<Arc<Mutex<ManagedSidecar>>>,
    active_base_port: Option<u16>,
    current_fingerprint: Option<String>,
    direct_bypass_child: Option<Arc<Mutex<ManagedSidecar>>>,
    direct_bypass_port: Option<u16>,
    direct_bypass_fingerprint: Option<String>,
    aux_children: Vec<Arc<Mutex<ManagedSidecar>>>,
    node_latency: HashMap<String, NodeLatencyRecord>,
    applied_downloads: HashMap<String, u64>,
    next_download_seq: u64,
}

/// 进程内代理与网络核心管理器。
pub struct ProxyManager {
    repo: Arc<Mutex<KeeperRepository>>,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    resource_root: PathBuf,
    geo_cache: GeoRegionCache,
    lifecycle_lock: AsyncMutex<()>,
    test_lock: AsyncMutex<()>,
    direct_bypass_lock: AsyncMutex<()>,
    download_semaphore: Arc<Semaphore>,
    runtime: Mutex<RuntimeState>,
}

impl Drop for ProxyManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl ProxyManager {
    pub fn new(
        repo: Arc<Mutex<KeeperRepository>>,
        data_dir: PathBuf,
        cache_dir: PathBuf,
        resource_root: PathBuf,
    ) -> Self {
        vps::cleanup_stale(&cache_dir);
        Self {
            repo,
            data_dir,
            cache_dir,
            resource_root,
            geo_cache: GeoRegionCache::new(),
            lifecycle_lock: AsyncMutex::new(()),
            test_lock: AsyncMutex::new(()),
            direct_bypass_lock: AsyncMutex::new(()),
            download_semaphore: Arc::new(Semaphore::new(MAX_SUBSCRIPTION_CONCURRENCY)),
            runtime: Mutex::new(RuntimeState::default()),
        }
    }

    fn lock_repo(&self) -> Result<std::sync::MutexGuard<'_, KeeperRepository>, CoreError> {
        self.repo
            .lock()
            .map_err(|_| CoreError::internal("存储锁已损坏，请重启应用"))
    }

    fn lock_runtime(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        self.runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn read_store(&self) -> Result<ProxyStoreSnapshot, CoreError> {
        let repo = self.lock_repo()?;
        repo.read_proxy_store()
    }

    fn write_store(&self, snapshot: &ProxyStoreSnapshot) -> Result<(), CoreError> {
        let mut store = snapshot.clone();
        if store.has_managed_subscriptions {
            store.nodes = allocate_proxy_slots(store.nodes);
        }
        let mut repo = self.lock_repo()?;
        repo.write_proxy_store(&store)
    }

    /// 在同一仓库互斥锁内校验快照与引用未发生变化后再提交写入，避免覆盖并发导入/修改的节点。
    fn write_store_if_unchanged(
        &self,
        expected: &ProxyStoreSnapshot,
        expected_refs: &HashSet<String>,
        candidate: &ProxyStoreSnapshot,
    ) -> Result<bool, CoreError> {
        let mut store = candidate.clone();
        if store.has_managed_subscriptions {
            store.nodes = allocate_proxy_slots(store.nodes);
        }
        let mut repo = self.lock_repo()?;
        let latest = repo.read_proxy_store()?;
        let latest_refs = repo.list_referenced_proxy_ids(&latest.network)?;
        if latest != *expected || latest_refs != *expected_refs {
            return Ok(false);
        }
        repo.write_proxy_store(&store)?;
        Ok(true)
    }

    fn referenced_proxy_ids(&self, network: &NetworkConfig) -> Result<HashSet<String>, CoreError> {
        let repo = self.lock_repo()?;
        repo.list_referenced_proxy_ids(network)
    }

    fn binding_labels(&self, proxy_id: &str, network: &NetworkConfig) -> Vec<String> {
        self.lock_repo()
            .ok()
            .and_then(|repo| repo.binding_labels_for_proxy(proxy_id, network).ok())
            .unwrap_or_default()
    }

    fn runtime_dir(&self, name: &str) -> PathBuf {
        self.cache_dir.join(name)
    }

    fn current_base_port(&self) -> u16 {
        self.lock_runtime()
            .active_base_port
            .unwrap_or(DEFAULT_BASE_PORT)
    }

    fn resolve_mihomo_from_store(&self, store: &ProxyStoreSnapshot) -> Option<PathBuf> {
        let opts = LocateMihomoOptions::for_current_host(
            store.mihomo_path.as_deref(),
            store.clash_verge_dir.as_deref(),
            Some(&self.data_dir),
            &self.resource_root,
        );
        find_mihomo_executable(&opts)
    }

    pub fn get_mihomo_info(&self) -> Result<MihomoInfoDto, CoreError> {
        let store = self.read_store()?;
        let found_path = self.resolve_mihomo_from_store(&store);
        Ok(MihomoInfoDto {
            found: found_path.is_some(),
            path: found_path.map(|p| p.to_string_lossy().into_owned()),
            version: None,
        })
    }

    pub fn get_network_config(&self) -> Result<NetworkConfigResultDto, CoreError> {
        let store = self.read_store()?;
        let config = store.network;
        let system_proxy = resolve_system_proxy(&config);
        let environment =
            evaluate_network_environment(&config, &get_cached_host_network_snapshot());
        Ok(NetworkConfigResultDto {
            config,
            system_proxy,
            environment,
        })
    }

    pub async fn get_network_config_fresh(
        &self,
        force: bool,
    ) -> Result<NetworkConfigResultDto, CoreError> {
        let snapshot = refresh_host_network_snapshot(force).await;
        let store = self.read_store()?;
        let config = store.network;
        let system_proxy = resolve_system_proxy(&config);
        let environment = evaluate_network_environment(&config, &snapshot);
        Ok(NetworkConfigResultDto {
            config,
            system_proxy,
            environment,
        })
    }

    pub async fn set_network_config(
        &self,
        input: NetworkConfig,
    ) -> Result<NetworkConfigResultDto, CoreError> {
        let next = normalize_network_config(&input)?;
        let _guard = self.lifecycle_lock.lock().await;
        let host_snapshot = refresh_host_network_snapshot(false).await;
        let previous = self.read_store()?;
        let system_proxy = (next.mode == NetworkMode::System).then(|| resolve_system_proxy(&next));
        let environment = evaluate_network_environment(&next, &host_snapshot);
        let refs: Vec<String> = self.referenced_proxy_ids(&next)?.into_iter().collect();

        // 先校验链路，不合法则不写库也不停主边车
        compile_connection_routes(CompileRoutesInput {
            nodes: &previous.nodes,
            proxy_ids: &refs,
            network: &next,
            system_proxy: system_proxy.as_ref(),
            effective_outbound_interface: Some(environment.effective_outbound_interface.as_deref()),
            allow_partial_udp_skip: true,
        })?;

        let mut updated = previous.clone();
        updated.network = next.clone();
        self.write_store(&updated)?;

        if let Err(err) = self.ensure_running_unlocked(None, None, true).await {
            let mut rollback = self.read_store().unwrap_or(previous.clone());
            rollback.network = previous.network.clone();
            let _ = self.write_store(&rollback);
            let _ = self.ensure_running_unlocked(None, None, true).await;
            return Err(err);
        }
        self.stop_direct_bypass_and_wait().await;
        self.lock_runtime().node_latency.clear();
        self.geo_cache.clear();
        self.get_network_config()
    }

    pub async fn set_clash_verge_directory(
        &self,
        value: Option<&str>,
    ) -> Result<SetRuntimeDirectoryResultDto, CoreError> {
        let mut directory = value.unwrap_or("").trim().to_string();
        if directory.len() >= 2
            && ((directory.starts_with('"') && directory.ends_with('"'))
                || (directory.starts_with('\'') && directory.ends_with('\'')))
        {
            directory = directory[1..directory.len() - 1].trim().to_string();
        }
        let target_dir = if directory.is_empty() {
            default_clash_verge_dir()
        } else {
            Some(directory)
        };
        let env: HashMap<String, String> = std::env::vars().collect();
        let Some(executable) =
            find_mihomo_in_directory(target_dir.as_deref(), &self.resource_root, &env)
        else {
            return Err(CoreError::validation(
                "该目录中未找到 mihomo 内核，请选择包含 verge-mihomo.exe 或 mihomo.exe 的 Clash Verge 安装目录",
            ));
        };

        let validation = validate_mihomo_executable(&executable);
        if !validation.ok {
            return Err(CoreError::validation(format!(
                "找到的文件无法作为 mihomo 内核运行：{}",
                validation.message.unwrap_or_else(|| "执行失败".into())
            )));
        }

        let _guard = self.lifecycle_lock.lock().await;
        let mut store = self.read_store()?;
        store.clash_verge_dir = target_dir.clone();
        store.mihomo_path = None;
        self.write_store(&store)?;

        let runtime = match self.ensure_running_unlocked(None, None, true).await {
            Ok(outcome) => outcome,
            Err(error) => ProxyRuntimeOutcomeDto {
                running: false,
                nodes: None,
                base_port: None,
                reused: None,
                reason: Some(error.message),
            },
        };

        let mut mihomo = self.get_mihomo_info()?;
        mihomo.version = validation.version;
        Ok(SetRuntimeDirectoryResultDto {
            clash_verge_dir: target_dir,
            mihomo,
            runtime,
        })
    }

    pub fn get_state(&self) -> Result<crate::dto::CoreProxyStateDto, CoreError> {
        let store = self.read_store()?;
        let refs = self.referenced_proxy_ids(&store.network)?;
        let nodes = self.build_safe_nodes(&store, &refs)?;
        let subscriptions = build_subscription_items(&store);
        let legacy_sub = build_legacy_subscription_summary(&store);
        let mihomo_path = self.resolve_mihomo_from_store(&store);
        let mihomo = MihomoInfoDto {
            found: mihomo_path.is_some(),
            path: mihomo_path.map(|p| p.to_string_lossy().into_owned()),
            version: None,
        };
        let (running, base_port, base_port_shifted) = {
            let rt = self.lock_runtime();
            let alive = rt
                .main_child
                .as_ref()
                .and_then(|c| c.lock().ok().map(|p| p.is_running()))
                .unwrap_or(false);
            let active = rt.active_base_port;
            (
                alive,
                active.unwrap_or(DEFAULT_BASE_PORT),
                active.is_some_and(|p| p != DEFAULT_BASE_PORT),
            )
        };
        let routed_node_count = select_runtime_proxy_nodes(&store.nodes, &refs).len() as u32;
        let node_count = store
            .nodes
            .iter()
            .filter(|n| n.enabled && !n.missing)
            .count() as u32;
        let system_proxy = resolve_system_proxy(&store.network);
        let environment =
            evaluate_network_environment(&store.network, &get_cached_host_network_snapshot());

        Ok(crate::dto::CoreProxyStateDto {
            network: Some(NetworkConfigResultDto {
                config: store.network.clone(),
                system_proxy,
                environment,
            }),
            subscriptions: Some(subscriptions),
            nodes,
            status: ProxyStatusDto {
                running,
                mihomo: mihomo.clone(),
                node_count,
                routed_node_count,
                subscription: legacy_sub.clone(),
                clash_verge_dir: store.clash_verge_dir,
                base_port,
                base_port_shifted,
            },
            subscription: legacy_sub,
            runtime: Some(mihomo),
        })
    }

    fn build_safe_nodes(
        &self,
        store: &ProxyStoreSnapshot,
        routed_ids: &HashSet<String>,
    ) -> Result<Vec<ProxyNodeDto>, CoreError> {
        let base_port = self.current_base_port();
        let ports = port_map_from(&store.nodes, base_port)?;
        let system_proxy = (store.network.mode == NetworkMode::System)
            .then(|| resolve_system_proxy(&store.network));
        let relay_node = if store.network.mode == NetworkMode::Relay {
            store
                .network
                .relay_proxy_id
                .as_deref()
                .and_then(|rid| store.nodes.iter().find(|n| n.id == rid))
        } else {
            None
        };
        let latency_snapshot: HashMap<String, NodeLatencyRecord> =
            self.lock_runtime().node_latency.clone();

        Ok(store
            .nodes
            .iter()
            .map(|n| {
                let is_custom = n.id.starts_with("custom_");
                let has_custom_alias = !is_custom
                    && n.custom_name
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty());
                let original_name = n
                    .raw
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let routed_and_usable = routed_ids.contains(&n.id) && n.enabled && !n.missing;
                let conflict = if routed_and_usable {
                    udp_dialer_conflict(n, &store.network, system_proxy.as_ref(), relay_node)
                } else {
                    None
                };
                let lat = latency_snapshot.get(&n.id);
                let node_type = n
                    .raw
                    .get("type")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                ProxyNodeDto {
                    id: n.id.clone(),
                    source_id: n.source_id.clone(),
                    name: n.name.clone(),
                    original_name: if has_custom_alias {
                        original_name
                    } else {
                        None
                    },
                    custom_named: if has_custom_alias { Some(true) } else { None },
                    custom_kind: if is_custom {
                        Some(custom_node_kind(&n.raw).to_string())
                    } else {
                        None
                    },
                    udp_only: is_udp_only_proxy_type(node_type.as_deref()),
                    udp_supported: upstream_supports_udp(&n.raw),
                    node_type,
                    server: n
                        .raw
                        .get("server")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    port: n.raw.get("port").and_then(normalize_proxy_port),
                    enabled: n.enabled,
                    missing: n.missing,
                    direct_outbound: n.direct_outbound,
                    latency_ms: lat.and_then(|l| l.delay),
                    latency_ok: lat.map(|l| l.ok),
                    latency_message: lat.and_then(|l| l.message.clone()),
                    latency_tested_at: lat.map(|l| l.tested_at.clone()),
                    local_port: if routed_and_usable && conflict.is_none() {
                        ports.get(&n.id).copied()
                    } else {
                        None
                    },
                }
            })
            .collect())
    }

    pub fn get_node_udp_conflict(
        &self,
        id: &str,
        store: &ProxyStoreSnapshot,
    ) -> Option<UdpConflict> {
        let node = store.nodes.iter().find(|n| n.id == id)?;
        if !node.enabled || node.missing {
            return None;
        }
        let system_proxy = (store.network.mode == NetworkMode::System)
            .then(|| resolve_system_proxy(&store.network));
        let relay_node = if store.network.mode == NetworkMode::Relay {
            store
                .network
                .relay_proxy_id
                .as_deref()
                .and_then(|rid| store.nodes.iter().find(|n| n.id == rid))
        } else {
            None
        };
        udp_dialer_conflict(node, &store.network, system_proxy.as_ref(), relay_node)
    }

    /// 解析某个节点（或未指定节点时当前网络默认入口）的本地代理 URL。
    pub fn proxy_for_node(
        &self,
        selected_proxy_id: Option<&str>,
    ) -> Result<Option<String>, CoreError> {
        let store = self.read_store()?;
        let proxy_id = selected_proxy_id.filter(|s| !s.is_empty()).or_else(|| {
            if store.network.mode == NetworkMode::Relay {
                store.network.relay_proxy_id.as_deref()
            } else {
                None
            }
        });
        let Some(pid) = proxy_id else {
            if store.network.mode == NetworkMode::System {
                return Ok(resolve_system_proxy(&store.network).server);
            }
            return Ok(None);
        };
        let Some(node) = store.nodes.iter().find(|n| n.id == pid) else {
            return Ok(None);
        };
        if !node.enabled || node.missing || self.get_node_udp_conflict(pid, &store).is_some() {
            return Ok(None);
        }
        let ports = port_map_from(&store.nodes, self.current_base_port())?;
        Ok(ports
            .get(pid)
            .map(|port| format!("http://127.0.0.1:{port}")))
    }

    // -------------------------------------------------------------------------
    // 订阅管理（多订阅 + 单订阅兼容）
    // -------------------------------------------------------------------------

    async fn download_subscription_entry(&self, url: &str) -> DownloadedSubscription {
        let seq = {
            let mut rt = self.lock_runtime();
            let s = rt.next_download_seq;
            rt.next_download_seq += 1;
            s
        };
        let Some(valid_url) = subscription_url(url) else {
            return DownloadedSubscription {
                nodes: None,
                skipped: 0,
                error: Some("订阅地址必须是有效的 http(s) 链接".into()),
                sequence: seq,
            };
        };
        let _permit = self.download_semaphore.acquire().await;
        let target_url = valid_url.clone();
        match self
            .with_subscription_http_proxy(&target_url, |proxy_url| async move {
                Ok(fetch_subscription(&valid_url, proxy_url.as_deref()).await)
            })
            .await
        {
            Ok(Ok(fetched)) => DownloadedSubscription {
                nodes: Some(fetched.nodes),
                skipped: fetched.skipped,
                error: None,
                sequence: seq,
            },
            Ok(Err(msg)) => DownloadedSubscription {
                nodes: None,
                skipped: 0,
                error: Some(msg),
                sequence: seq,
            },
            Err(err) => DownloadedSubscription {
                nodes: None,
                skipped: 0,
                error: Some(err.message),
                sequence: seq,
            },
        }
    }

    pub async fn add_subscriptions(
        &self,
        urls: Vec<String>,
        names: Option<Vec<Option<String>>>,
    ) -> Result<SubscriptionCommitResultDto, CoreError> {
        if urls.is_empty() || urls.len() > 32 {
            return Err(CoreError::validation("请提供 1–32 条订阅链接"));
        }
        let existing_sources = self.read_store()?.subscriptions;
        let provided_names = names.unwrap_or_default();

        let mut tasks = Vec::with_capacity(urls.len());
        for (index, raw_url) in urls.into_iter().enumerate() {
            let url = subscription_url(&raw_url);
            let raw_name = provided_names.get(index).and_then(|o| o.as_deref());
            let mut validated_name = None;
            let mut name_err = None;
            if let Some(s) = raw_name.map(str::trim).filter(|s| !s.is_empty()) {
                if s.chars().count() > 200 || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
                    name_err = Some("订阅别名须为 1–200 个字符".to_string());
                    validated_name = Some(s.chars().take(200).collect::<String>());
                } else {
                    validated_name = Some(s.to_string());
                }
            }
            let duplicate = url.as_ref().is_some_and(|u| {
                existing_sources.iter().any(|s| {
                    s.url.as_deref().and_then(subscription_url).as_deref() == Some(u.as_str())
                })
            });
            tasks.push((raw_url, url, validated_name, name_err, duplicate));
        }

        let futs = tasks
            .into_iter()
            .map(|(raw_url, url, name, name_err, duplicate)| async move {
                let downloaded = if let Some(err) = name_err {
                    DownloadedSubscription::from_error(err)
                } else if duplicate {
                    DownloadedSubscription::from_error("此链接已存在".into())
                } else {
                    self.download_subscription_entry(&raw_url).await
                };
                CommitSubscriptionRequest {
                    url,
                    initial: None,
                    downloaded: Some(downloaded),
                    name,
                    remove: false,
                }
            });
        let requests = futures_util::future::join_all(futs).await;
        self.commit_subscriptions(requests).await
    }

    pub async fn update_subscription(
        &self,
        id: &str,
        name: Option<String>,
        url: Option<String>,
    ) -> Result<SubscriptionCommitResultDto, CoreError> {
        let store = self.read_store()?;
        let initial = store
            .subscriptions
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| CoreError::validation("订阅源不存在"))?;

        let validated_name = match name {
            Some(raw) => {
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty()
                    || trimmed.chars().count() > 200
                    || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
                {
                    return Err(CoreError::validation("订阅别名须为 1–200 个字符"));
                }
                Some(trimmed)
            }
            None => None,
        };

        let Some(raw_url) = url else {
            return self
                .commit_subscriptions(vec![CommitSubscriptionRequest {
                    url: None,
                    initial: Some(initial),
                    downloaded: None,
                    name: validated_name,
                    remove: false,
                }])
                .await;
        };

        let normalized_url = subscription_url(&raw_url);
        let downloaded = self.download_subscription_entry(&raw_url).await;
        self.commit_subscriptions(vec![CommitSubscriptionRequest {
            url: normalized_url,
            initial: Some(initial),
            downloaded: Some(downloaded),
            name: validated_name,
            remove: false,
        }])
        .await
    }

    pub async fn refresh_subscriptions(
        &self,
        ids: Option<Vec<String>>,
    ) -> Result<SubscriptionCommitResultDto, CoreError> {
        let sources = self.read_store()?.subscriptions;
        let selected: Vec<StoredSubscription> = match ids {
            Some(list) => {
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for id in list {
                    if !seen.insert(id.clone()) {
                        continue;
                    }
                    let found = sources
                        .iter()
                        .find(|s| s.id == id)
                        .cloned()
                        .ok_or_else(|| CoreError::validation("订阅源不存在"))?;
                    out.push(found);
                }
                out
            }
            None => sources
                .into_iter()
                .filter(|s| s.url.as_deref().is_some_and(|u| !u.is_empty()))
                .collect(),
        };
        if selected.is_empty() {
            return Err(CoreError::validation("尚未配置订阅地址"));
        }

        let futs = selected.into_iter().map(|initial| async move {
            let raw_url = initial.url.clone().unwrap_or_default();
            let normalized = subscription_url(&raw_url);
            let downloaded = self.download_subscription_entry(&raw_url).await;
            CommitSubscriptionRequest {
                url: normalized,
                initial: Some(initial),
                downloaded: Some(downloaded),
                name: None,
                remove: false,
            }
        });
        let requests = futures_util::future::join_all(futs).await;
        self.commit_subscriptions(requests).await
    }

    pub async fn remove_subscription(
        &self,
        id: &str,
    ) -> Result<SubscriptionCommitResultDto, CoreError> {
        let sources = self.read_store()?.subscriptions;
        let initial = sources
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| CoreError::validation("订阅源不存在"))?;
        self.commit_subscriptions(vec![CommitSubscriptionRequest {
            url: None,
            initial: Some(initial),
            downloaded: None,
            name: None,
            remove: true,
        }])
        .await
    }

    pub async fn import_subscription(&self, url: &str) -> Result<ImportProxyCountDto, CoreError> {
        let store = self.read_store()?;
        if store.subscriptions.len() > 1 {
            return Err(CoreError::validation(
                "已配置多个订阅，请在订阅源列表中选择要更新的来源",
            ));
        }
        if store.subscriptions.len() == 1 {
            let sub_id = store.subscriptions[0].id.clone();
            let committed = self
                .update_subscription(&sub_id, None, Some(url.to_string()))
                .await?;
            if let Some(err) = committed.results.first().and_then(|r| r.error.clone()) {
                return Err(CoreError::validation(err));
            }
            let next = self.read_store()?;
            let count = next
                .nodes
                .iter()
                .filter(|n| {
                    n.source_id.as_deref() == Some(sub_id.as_str()) && n.enabled && !n.missing
                })
                .count() as u32;
            return Ok(ImportProxyCountDto {
                count,
                total: next.nodes.len() as u32,
            });
        }
        if store.has_managed_subscriptions && store.subscription.is_none() {
            let committed = self.add_subscriptions(vec![url.to_string()], None).await?;
            if let Some(err) = committed.results.first().and_then(|r| r.error.clone()) {
                return Err(CoreError::validation(err));
            }
            let next = self.read_store()?;
            let sub_id = next.subscriptions.first().map(|s| s.id.as_str());
            let count = next
                .nodes
                .iter()
                .filter(|n| n.source_id.as_deref() == sub_id && n.enabled && !n.missing)
                .count() as u32;
            return Ok(ImportProxyCountDto {
                count,
                total: next.nodes.len() as u32,
            });
        }

        // 旧版单订阅兼容路径
        let target = url.trim().to_string();
        if !(target.starts_with("http://") || target.starts_with("https://")) {
            return Err(CoreError::validation("订阅地址必须是 http(s) 链接"));
        }
        let target_clone = target.clone();
        let fetched = self
            .with_subscription_http_proxy(&target, |proxy_url| async move {
                fetch_subscription_text(
                    &target_clone,
                    proxy_url.as_deref(),
                    Duration::from_secs(45),
                )
                .await
            })
            .await?;
        if !fetched.ok {
            return Err(CoreError::proxy_unavailable(format!(
                "订阅拉取失败: HTTP {}",
                fetched.status
            )));
        }
        let parsed = parse_subscription_yaml_text(&fetched.text).map_err(CoreError::validation)?;

        let _guard = self.lifecycle_lock.lock().await;
        let prev = self.read_store()?;
        let refs = self.referenced_proxy_ids(&prev.network)?;
        let merged = merge_proxy_nodes(&parsed.nodes, &prev.nodes, &refs);
        let count = merged
            .iter()
            .filter(|n| !n.missing && !n.id.starts_with("custom_"))
            .count() as u32;
        if count == 0 {
            return Err(CoreError::validation(
                "订阅里没有包含合法端口的可用代理节点",
            ));
        }
        let live_ids: HashSet<String> = merged.iter().map(|n| n.id.clone()).collect();
        let total = merged.len() as u32;
        let mut next = prev;
        next.subscription = Some(LegacySubscription {
            url: target,
            updated_at: Some(now_iso()),
        });
        next.nodes = merged;
        self.write_store(&next)?;
        self.lock_runtime()
            .node_latency
            .retain(|id, _| live_ids.contains(id));
        self.geo_cache.clear();

        self.stop_main_and_wait().await;
        self.ensure_running_unlocked(None, None, false)
            .await
            .map_err(|cause| {
                CoreError::proxy_unavailable(format!(
                    "订阅节点已更新，但代理未能应用：{}",
                    cause.message
                ))
            })?;
        Ok(ImportProxyCountDto { count, total })
    }

    pub async fn refresh_subscription(&self) -> Result<ImportProxyCountDto, CoreError> {
        let store = self.read_store()?;
        if store.subscriptions.len() > 1 {
            return Err(CoreError::validation(
                "已配置多个订阅，请在订阅源列表中选择刷新范围",
            ));
        }
        if let Some(single) = store.subscriptions.first() {
            let sub_id = single.id.clone();
            let committed = self
                .refresh_subscriptions(Some(vec![sub_id.clone()]))
                .await?;
            if let Some(err) = committed.results.first().and_then(|r| r.error.clone()) {
                return Err(CoreError::validation(err));
            }
            let next = self.read_store()?;
            let count = next
                .nodes
                .iter()
                .filter(|n| {
                    n.source_id.as_deref() == Some(sub_id.as_str()) && n.enabled && !n.missing
                })
                .count() as u32;
            return Ok(ImportProxyCountDto {
                count,
                total: next.nodes.len() as u32,
            });
        }
        let Some(sub) = store.subscription else {
            return Err(CoreError::validation("尚未配置订阅地址"));
        };
        self.import_subscription(&sub.url).await
    }

    async fn commit_subscriptions(
        &self,
        requests: Vec<CommitSubscriptionRequest>,
    ) -> Result<SubscriptionCommitResultDto, CoreError> {
        let _guard = self.lifecycle_lock.lock().await;
        let previous = self.read_store()?;
        let references = self.referenced_proxy_ids(&previous.network)?;
        let mut sources = previous.subscriptions.clone();
        let mut nodes = previous.nodes.clone();
        let mut nodes_modified = false;
        let mut results = Vec::with_capacity(requests.len());
        let mut attempts: Vec<(String, Option<u64>)> = Vec::new();
        let now = now_iso();
        let mut dirty = false;

        let applied_snapshot: HashMap<String, u64> = self.lock_runtime().applied_downloads.clone();

        for (index, req) in requests.into_iter().enumerate() {
            let idx = index as u32;
            let current_pos = req
                .initial
                .as_ref()
                .and_then(|init| sources.iter().position(|s| s.id == init.id));

            if let Some(ref init) = req.initial {
                let stale = match current_pos {
                    None => true,
                    Some(pos) => {
                        let cur = &sources[pos];
                        cur.url != init.url || cur.link_revision != init.link_revision
                    }
                };
                if stale {
                    results.push(SubscriptionOpResultItemDto::error(
                        idx,
                        Some(init.id.clone()),
                        init.name.clone(),
                        None,
                        "订阅源已变更，请重新操作".into(),
                    ));
                    continue;
                }
            }

            if let Some(pos) = current_pos {
                let cur = &sources[pos];
                if let Some(ref dl) = req.downloaded {
                    if req.url == cur.url
                        && applied_snapshot
                            .get(&cur.id)
                            .is_some_and(|&applied| dl.sequence < applied)
                    {
                        results.push(SubscriptionOpResultItemDto::error(
                            idx,
                            Some(cur.id.clone()),
                            cur.name.clone(),
                            None,
                            "已忽略较早的刷新结果".into(),
                        ));
                        continue;
                    }
                }
            }

            if req.remove {
                let pos = current_pos.ok_or_else(|| CoreError::validation("订阅源不存在"))?;
                let cur = sources[pos].clone();
                let bound: Vec<&StoredProxyNode> = nodes
                    .iter()
                    .filter(|n| {
                        n.source_id.as_deref() == Some(cur.id.as_str())
                            && references.contains(&n.id)
                    })
                    .collect();
                if !bound.is_empty() {
                    let mut labels = Vec::new();
                    for node in &bound {
                        let mut item_labels = self.binding_labels(&node.id, &previous.network);
                        if item_labels.is_empty() {
                            item_labels.push(node.name.clone());
                        }
                        for l in item_labels {
                            if !labels.contains(&l) {
                                labels.push(l);
                            }
                        }
                    }
                    return Err(CoreError::validation(format!(
                        "此订阅仍被使用，请先更换节点：{}",
                        labels.join("、")
                    )));
                }
                sources.remove(pos);
                nodes.retain(|n| n.source_id.as_deref() != Some(cur.id.as_str()));
                nodes_modified = true;
                attempts.push((cur.id.clone(), None));
                results.push(SubscriptionOpResultItemDto {
                    index: idx,
                    id: Some(cur.id),
                    name: cur.name,
                    host: None,
                    duplicate: None,
                    error: None,
                    added: None,
                    updated: None,
                    removed: None,
                    skipped: None,
                    missing: None,
                });
                dirty = true;
                continue;
            }

            let cur_id = current_pos.map(|p| sources[p].id.clone());
            if let Some(ref url) = req.url {
                if let Some(dup) = sources.iter().find(|s| {
                    cur_id.as_deref() != Some(s.id.as_str())
                        && s.url.as_deref().and_then(subscription_url).as_deref()
                            == Some(url.as_str())
                }) {
                    results.push(SubscriptionOpResultItemDto {
                        index: idx,
                        id: Some(dup.id.clone()),
                        name: dup.name.clone(),
                        host: None,
                        duplicate: Some(true),
                        error: Some("此链接已存在".into()),
                        added: None,
                        updated: None,
                        removed: None,
                        skipped: None,
                        missing: None,
                    });
                    continue;
                }
            }

            let label = req
                .name
                .clone()
                .or_else(|| current_pos.map(|p| sources[p].name.clone()))
                .unwrap_or_else(|| {
                    let base = req
                        .url
                        .as_deref()
                        .and_then(subscription_host)
                        .map(|h| h.chars().take(180).collect::<String>())
                        .unwrap_or_else(|| "订阅".into());
                    unique_source_name(&sources, &base)
                });

            if let Some(ref explicit_name) = req.name {
                let conflict = sources.iter().any(|s| {
                    cur_id.as_deref() != Some(s.id.as_str())
                        && s.name.eq_ignore_ascii_case(explicit_name)
                });
                if conflict {
                    results.push(SubscriptionOpResultItemDto::error(
                        idx,
                        cur_id,
                        label,
                        None,
                        "订阅别名已存在".into(),
                    ));
                    continue;
                }
            }

            let id = cur_id.unwrap_or_else(|| Uuid::new_v4().to_string());
            let old_nodes: Vec<StoredProxyNode> = nodes
                .iter()
                .filter(|n| n.source_id.as_deref() == Some(id.as_str()))
                .cloned()
                .collect();
            let merged = req
                .downloaded
                .as_ref()
                .and_then(|dl| dl.nodes.as_ref())
                .map(|raw_nodes| merge_subscription_nodes(&id, raw_nodes, &old_nodes, &references));

            let dl_error = req.downloaded.as_ref().and_then(|dl| {
                if let Some(ref err) = dl.error {
                    Some(err.clone())
                } else if dl.skipped > 0 && merged.as_ref().is_some_and(|m| !m.missing.is_empty()) {
                    Some("订阅包含无效记录，已保留原有绑定节点".into())
                } else {
                    None
                }
            });

            if let Some(ref dl) = req.downloaded {
                if current_pos.is_some() || merged.is_some() {
                    attempts.push((id.clone(), Some(dl.sequence)));
                }
            }

            if let Some(err) = dl_error {
                if let Some(pos) = current_pos {
                    sources[pos].attempted_at = Some(now.clone());
                    sources[pos].error = Some(err.clone());
                    dirty = true;
                }
                results.push(SubscriptionOpResultItemDto::error(
                    idx,
                    current_pos.map(|p| sources[p].id.clone()),
                    label,
                    req.url.as_deref().and_then(subscription_host),
                    err,
                ));
                continue;
            }

            if let Some(ref m) = merged {
                let first_idx = nodes
                    .iter()
                    .position(|n| n.source_id.as_deref() == Some(id.as_str()))
                    .unwrap_or(nodes.len());
                let mut next_nodes = Vec::with_capacity(nodes.len() + m.nodes.len());
                next_nodes.extend_from_slice(&nodes[..first_idx]);
                next_nodes.extend(m.nodes.iter().cloned());
                next_nodes.extend(
                    nodes[first_idx..]
                        .iter()
                        .filter(|n| n.source_id.as_deref() != Some(id.as_str()))
                        .cloned(),
                );
                nodes = next_nodes;
                nodes_modified = true;
            }

            let mut source =
                current_pos
                    .map(|p| sources[p].clone())
                    .unwrap_or(StoredSubscription {
                        id: id.clone(),
                        name: label.clone(),
                        url: req.url.clone(),
                        link_revision: 0,
                        updated_at: None,
                        attempted_at: None,
                        error: None,
                    });
            source.name = label.clone();
            if merged.is_some() {
                let link_changed = current_pos.is_some() && source.url != req.url;
                source.url = req.url.clone();
                source.attempted_at = Some(now.clone());
                source.updated_at = Some(now.clone());
                source.error = None;
                if link_changed {
                    source.link_revision += 1;
                }
            }
            let host = source.url.as_deref().and_then(subscription_host);
            if let Some(pos) = current_pos {
                sources[pos] = source;
            } else {
                sources.push(source);
            }

            let dl_skipped = req.downloaded.as_ref().map(|d| d.skipped).unwrap_or(0);
            results.push(SubscriptionOpResultItemDto {
                index: idx,
                id: Some(id),
                name: label,
                host,
                duplicate: None,
                error: None,
                added: merged.as_ref().map(|m| m.added as u32),
                updated: merged.as_ref().map(|m| m.updated as u32),
                removed: merged.as_ref().map(|m| m.removed as u32),
                skipped: merged.as_ref().map(|m| (m.duplicates + dl_skipped) as u32),
                missing: merged.as_ref().map(|m| {
                    m.missing
                        .iter()
                        .map(|(node_id, node_name)| MissingNodeBindingDto {
                            id: node_id.clone(),
                            name: node_name.clone(),
                            bindings: self.binding_labels(node_id, &previous.network),
                        })
                        .collect()
                }),
            });
            dirty = true;
        }

        if !dirty {
            return Ok(SubscriptionCommitResultDto {
                results,
                routes_changed: false,
            });
        }

        let mut routes_changed = false;
        if !nodes_modified {
            let mut next = previous.clone();
            next.subscription = None;
            next.subscriptions = sources;
            next.has_managed_subscriptions = true;
            if !self.write_store_if_unchanged(&previous, &references, &next)? {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "代理绑定或配置已变更，请重试订阅操作",
                    true,
                ));
            }
        } else {
            let mut candidate = previous.clone();
            candidate.subscription = None;
            candidate.subscriptions = sources;
            candidate.has_managed_subscriptions = true;
            candidate.nodes = allocate_proxy_slots(nodes);

            let safe_bytes = serde_json::to_vec(&self.build_safe_nodes(&candidate, &references)?)
                .map(|v| v.len())
                .unwrap_or(0);
            if safe_bytes > MAX_STATE_NODES_JSON_BYTES {
                return Err(CoreError::validation("订阅节点过多，请减少节点后重试"));
            }

            routes_changed = self
                .apply_subscription_snapshot(&previous, &candidate, &references)
                .await?;
            let live: HashSet<String> = candidate
                .nodes
                .iter()
                .filter(|n| !n.missing)
                .map(|n| n.id.clone())
                .collect();
            self.lock_runtime()
                .node_latency
                .retain(|id, _| live.contains(id));
            self.geo_cache.clear();
        }

        {
            let mut rt = self.lock_runtime();
            for (id, seq) in attempts {
                match seq {
                    Some(s) => {
                        rt.applied_downloads.insert(id, s);
                    }
                    None => {
                        rt.applied_downloads.remove(&id);
                    }
                }
            }
        }

        Ok(SubscriptionCommitResultDto {
            results,
            routes_changed,
        })
    }

    async fn apply_subscription_snapshot(
        &self,
        previous: &ProxyStoreSnapshot,
        candidate: &ProxyStoreSnapshot,
        references: &HashSet<String>,
    ) -> Result<bool, CoreError> {
        let _ = refresh_host_network_snapshot(false).await;
        let bound_before: Vec<&StoredProxyNode> = previous
            .nodes
            .iter()
            .filter(|n| references.contains(&n.id))
            .collect();
        let bound_after: Vec<&StoredProxyNode> = candidate
            .nodes
            .iter()
            .filter(|n| references.contains(&n.id))
            .collect();
        if bound_before.len() == bound_after.len()
            && bound_before
                .iter()
                .zip(bound_after.iter())
                .all(|(a, b)| a == b)
        {
            if !self.write_store_if_unchanged(previous, references, candidate)? {
                return Err(CoreError::new(
                    codes::RESOURCE_BUSY,
                    "代理绑定或配置已变更，请重试订阅操作",
                    true,
                ));
            }
            return Ok(false);
        }

        let prev_sig = self
            .subscription_runtime_signature(previous, references)
            .ok();
        let next_sig = self.subscription_runtime_signature(candidate, references);
        if let (Some(ref prev_s), Ok(ref next_s)) = (&prev_sig, &next_sig) {
            if prev_s == next_s {
                if !self.write_store_if_unchanged(previous, references, candidate)? {
                    return Err(CoreError::new(
                        codes::RESOURCE_BUSY,
                        "代理绑定或配置已变更，请重试订阅操作",
                        true,
                    ));
                }
                return Ok(false);
            }
        }

        let previous_base_port = self.lock_runtime().active_base_port;
        let apply_result = if matches!(next_sig.as_deref(), Ok("relay-unavailable")) {
            self.stop_main_and_wait().await;
            Ok(())
        } else {
            self.ensure_running_unlocked(Some(candidate), Some(references), next_sig.is_ok())
                .await
                .map(|_| ())
        };

        let commit_error = match apply_result {
            Ok(()) => match self.write_store_if_unchanged(previous, references, candidate) {
                Ok(true) => return Ok(true),
                Ok(false) => CoreError::new(
                    codes::RESOURCE_BUSY,
                    "代理绑定或配置已变更，请重试订阅操作",
                    true,
                ),
                Err(err) => err,
            },
            Err(err) => err,
        };

        self.lock_runtime().active_base_port = previous_base_port;
        let latest = self.read_store().unwrap_or_else(|_| previous.clone());
        let latest_refs = self
            .referenced_proxy_ids(&latest.network)
            .unwrap_or_else(|_| references.clone());
        let restored = if relay_unavailable(&latest) {
            self.stop_main_and_wait().await;
            Ok(())
        } else {
            self.ensure_running_unlocked(Some(&latest), Some(&latest_refs), true)
                .await
                .map(|_| ())
        };
        if restored.is_err() {
            self.stop_main_and_wait().await;
            return Err(CoreError::proxy_unavailable(
                "订阅应用失败，原代理配置暂时无法启动",
            ));
        }
        if commit_error.code == codes::RESOURCE_BUSY {
            return Err(commit_error);
        }
        Err(CoreError::proxy_unavailable(format!(
            "订阅应用失败，已恢复原代理配置：{}",
            commit_error.message
        )))
    }

    fn subscription_runtime_signature(
        &self,
        store: &ProxyStoreSnapshot,
        references: &HashSet<String>,
    ) -> Result<String, CoreError> {
        if relay_unavailable(store) {
            return Ok("relay-unavailable".into());
        }
        let cfg = self.build_config(self.current_base_port(), store, references)?;
        let has_listeners = cfg
            .get("listeners")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        Ok(if has_listeners {
            stable_json(&cfg)
        } else {
            "idle".into()
        })
    }

    // -------------------------------------------------------------------------
    // 自定义代理节点与节点属性操作
    // -------------------------------------------------------------------------

    pub fn preview_custom_config(
        &self,
        input: &str,
    ) -> Result<CustomConfigPreviewResultDto, CoreError> {
        let parsed = parse_custom_config_input(input)?;
        Ok(CustomConfigPreviewResultDto {
            nodes: parsed
                .nodes
                .into_iter()
                .map(|n| CustomConfigPreviewNodeDto {
                    udp_only: is_udp_only_proxy_type(Some(&n.node_type)),
                    name: n.name,
                    node_type: n.node_type,
                    server: n.server,
                    port: n.port,
                    yaml: n.yaml,
                })
                .collect(),
            skipped: parsed.skipped as u32,
        })
    }

    pub fn get_custom(&self, id: &str) -> Result<CustomProxyDetailsDto, CoreError> {
        let store = self.read_store()?;
        let node = require_custom_node(&store.nodes, id)?;
        if custom_node_kind(&node.raw) != "simple" {
            return Err(CoreError::validation(
                "该自定义节点使用 Clash YAML 格式，请在 YAML 编辑器中查看与修改",
            ));
        }
        let protocol = if node.raw.get("tls").and_then(Value::as_bool) == Some(true) {
            "https".to_string()
        } else {
            node.raw
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("http")
                .to_string()
        };
        Ok(CustomProxyDetailsDto {
            id: Some(node.id.clone()),
            name: node.name.clone(),
            protocol,
            server: node
                .raw
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            port: node
                .raw
                .get("port")
                .and_then(normalize_proxy_port)
                .unwrap_or(1),
            username: node
                .raw
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            password: node
                .raw
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }

    pub fn get_custom_config(&self, id: &str) -> Result<CustomConfigDetailsDto, CoreError> {
        let store = self.read_store()?;
        let node = require_custom_node(&store.nodes, id)?;
        Ok(CustomConfigDetailsDto {
            id: node.id.clone(),
            name: node.name.clone(),
            node_type: node
                .raw
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            server: node
                .raw
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            port: node
                .raw
                .get("port")
                .and_then(normalize_proxy_port)
                .unwrap_or(1),
            yaml: stringify_custom_node_yaml(&node.raw),
        })
    }

    pub async fn import_custom(
        &self,
        input: &str,
        protocol: Option<&str>,
    ) -> Result<ImportProxyCountDto, CoreError> {
        let imported = parse_custom_proxies(input, protocol.unwrap_or("http"))?;
        let incoming: Vec<IncomingCustomNode> = imported
            .into_iter()
            .map(|item| IncomingCustomNode {
                name: item.name,
                raw: item.raw,
                direct_outbound: None,
            })
            .collect();
        let mut store = self.read_store()?;
        let (nodes, saved_ids, created_ids) = upsert_custom_nodes(&store.nodes, incoming, true);
        let total = nodes.len() as u32;
        store.nodes = nodes;
        self.write_store(&store)?;
        {
            let mut rt = self.lock_runtime();
            for id in created_ids {
                rt.node_latency.remove(&id);
            }
        }
        Ok(ImportProxyCountDto {
            count: saved_ids.len() as u32,
            total,
        })
    }

    pub async fn save_custom(&self, params: CustomProxyDetailsDto) -> Result<bool, CoreError> {
        let name = validate_node_display_name(Some(&params.name), false)?
            .ok_or_else(|| CoreError::validation("节点名称不能为空"))?;
        let server = params.server.trim();
        let valid_proto = matches!(params.protocol.as_str(), "http" | "https" | "socks5");
        if !valid_proto
            || params.port == 0
            || server.is_empty()
            || server
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#' | '\\'))
        {
            return Err(CoreError::validation(
                "请填写有效的协议、服务器和端口（1–65535）",
            ));
        }
        if !params.password.is_empty() && params.username.is_empty() {
            return Err(CoreError::validation("填写密码时必须填写用户名"));
        }
        let host = if server.contains(':') && !server.starts_with('[') {
            format!("[{server}]")
        } else {
            server.to_string()
        };
        let auth = if !params.username.is_empty() {
            format!(
                "{}:{}@",
                utf8_percent_encode(&params.username, NON_ALPHANUMERIC),
                utf8_percent_encode(&params.password, NON_ALPHANUMERIC)
            )
        } else {
            String::new()
        };
        let parsed = parse_custom_proxies(
            &format!("{}://{auth}{host}:{}", params.protocol, params.port),
            "http",
        )?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::validation("代理配置解析失败"))?;

        let Some(edit_id) = params.id.as_deref().filter(|s| !s.is_empty()) else {
            let mut store = self.read_store()?;
            let (nodes, _, created_ids) = upsert_custom_nodes(
                &store.nodes,
                vec![IncomingCustomNode {
                    name,
                    raw: parsed.raw,
                    direct_outbound: None,
                }],
                false,
            );
            store.nodes = nodes;
            self.write_store(&store)?;
            let mut rt = self.lock_runtime();
            for id in created_ids {
                rt.node_latency.remove(&id);
            }
            return Ok(true);
        };

        let _guard = self.lifecycle_lock.lock().await;
        let mut store = self.read_store()?;
        let old = require_custom_node(&store.nodes, edit_id)?.clone();
        let runtime_name = old
            .raw
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&old.id)
            .to_string();
        let mut raw = parsed.raw;
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("name".into(), Value::String(runtime_name));
        }
        let updated = StoredProxyNode {
            id: old.id.clone(),
            sort_order: old.sort_order,
            name: name.clone(),
            custom_name: Some(name),
            source_id: None,
            port_slot: old.port_slot,
            raw,
            enabled: old.enabled,
            missing: false,
            direct_outbound: old.direct_outbound,
        };
        let connection_changed = stable_json(&old.raw) != stable_json(&updated.raw);
        for item in &mut store.nodes {
            if item.id == old.id {
                *item = updated.clone();
                break;
            }
        }
        self.write_store(&store)?;
        if connection_changed {
            self.lock_runtime().node_latency.remove(&old.id);
            self.geo_cache.clear();
            if self.referenced_proxy_ids(&store.network)?.contains(&old.id) {
                self.stop_main_and_wait().await;
                let _ = self.ensure_running_unlocked(None, None, false).await;
            }
        }
        Ok(true)
    }

    pub async fn save_custom_config(
        &self,
        input: SaveCustomConfigInput,
    ) -> Result<SaveCustomConfigResultDto, CoreError> {
        if input.items.is_empty() || input.items.len() > 100 {
            return Err(CoreError::validation("请提供 1–100 条有效的自定义节点配置"));
        }
        if input.id.as_deref().is_some_and(|s| !s.is_empty()) && input.items.len() != 1 {
            return Err(CoreError::validation(
                "编辑自定义节点时一次只能保存 1 条配置",
            ));
        }
        let mut parsed_items = Vec::with_capacity(input.items.len());
        for item in input.items {
            let (name, raw) = parse_single_custom_node_yaml(&item.yaml, &item.name)?;
            parsed_items.push(IncomingCustomNode {
                name,
                raw,
                direct_outbound: item.direct_outbound,
            });
        }

        if let Some(edit_id) = input.id.as_deref().filter(|s| !s.is_empty()) {
            let _guard = self.lifecycle_lock.lock().await;
            let store = self.read_store()?;
            let old = require_custom_node(&store.nodes, edit_id)?.clone();
            let item = parsed_items.into_iter().next().unwrap();
            let runtime_name = old
                .raw
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&old.id)
                .to_string();
            let mut raw = item.raw;
            if let Some(obj) = raw.as_object_mut() {
                obj.insert("name".into(), Value::String(runtime_name));
            }
            let updated = StoredProxyNode {
                id: old.id.clone(),
                sort_order: old.sort_order,
                name: item.name.clone(),
                custom_name: Some(item.name),
                source_id: None,
                port_slot: old.port_slot,
                raw,
                enabled: old.enabled,
                missing: false,
                direct_outbound: item.direct_outbound.unwrap_or(old.direct_outbound),
            };
            let connection_changed = stable_json(&old.raw) != stable_json(&updated.raw)
                || old.direct_outbound != updated.direct_outbound;
            let mut candidate = store.clone();
            for node in &mut candidate.nodes {
                if node.id == old.id {
                    *node = updated.clone();
                    break;
                }
            }
            let refs = self.referenced_proxy_ids(&store.network)?;
            if connection_changed && refs.contains(&old.id) && updated.enabled {
                let prev_base = self.lock_runtime().active_base_port;
                if let Err(err) = self
                    .ensure_running_unlocked(Some(&candidate), Some(&refs), false)
                    .await
                {
                    self.lock_runtime().active_base_port = prev_base;
                    let _ = self
                        .ensure_running_unlocked(Some(&store), Some(&refs), false)
                        .await;
                    return Err(CoreError::proxy_unavailable(format!(
                        "新节点配置无法应用，已保留原配置：{}",
                        err.message
                    )));
                }
            }
            let mut latest = self.read_store()?;
            for node in &mut latest.nodes {
                if node.id == old.id {
                    *node = updated.clone();
                    break;
                }
            }
            self.write_store(&latest)?;
            if connection_changed {
                self.lock_runtime().node_latency.remove(&old.id);
                self.geo_cache.clear();
            }
            return Ok(SaveCustomConfigResultDto {
                ok: true,
                count: 1,
                ids: vec![old.id],
            });
        }

        let mut store = self.read_store()?;
        let (nodes, saved_ids, created_ids) =
            upsert_custom_nodes(&store.nodes, parsed_items, false);
        store.nodes = nodes;
        self.write_store(&store)?;
        {
            let mut rt = self.lock_runtime();
            for id in created_ids {
                rt.node_latency.remove(&id);
            }
        }
        Ok(SaveCustomConfigResultDto {
            ok: true,
            count: saved_ids.len() as u32,
            ids: saved_ids,
        })
    }

    pub fn rename_custom(&self, id: &str, name: &str) -> Result<bool, CoreError> {
        let valid = validate_node_display_name(Some(name), false)?
            .ok_or_else(|| CoreError::validation("节点名称不能为空"))?;
        let mut store = self.read_store()?;
        let node = store
            .nodes
            .iter_mut()
            .find(|n| n.id == id && n.id.starts_with("custom_"))
            .ok_or_else(|| CoreError::validation("自定义节点不存在"))?;
        node.name = valid.clone();
        node.custom_name = Some(valid);
        self.write_store(&store)?;
        Ok(true)
    }

    pub fn rename_node(
        &self,
        id: &str,
        value: Option<&str>,
    ) -> Result<RenameNodeResultDto, CoreError> {
        let mut store = self.read_store()?;
        let node = store
            .nodes
            .iter_mut()
            .find(|n| n.id == id)
            .ok_or_else(|| CoreError::validation("代理节点不存在"))?;
        let is_custom = node.id.starts_with("custom_");
        let (name, original_name, custom_named) = if is_custom {
            let valid = validate_node_display_name(value, false)?
                .ok_or_else(|| CoreError::validation("节点名称不能为空"))?;
            node.name = valid.clone();
            node.custom_name = Some(valid.clone());
            (valid, None, false)
        } else {
            let alias = validate_node_display_name(value, true)?;
            let orig = node
                .raw
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| node.name.clone());
            match alias {
                Some(custom) => {
                    node.custom_name = Some(custom.clone());
                    node.name = custom.clone();
                    (custom, Some(orig), true)
                }
                None => {
                    node.custom_name = None;
                    node.name = orig.clone();
                    (orig.clone(), Some(orig), false)
                }
            }
        };
        let node_id = node.id.clone();
        self.write_store(&store)?;
        Ok(RenameNodeResultDto {
            ok: true,
            id: node_id,
            name,
            original_name,
            custom_named,
        })
    }

    pub fn remove_custom(&self, id: &str) -> Result<bool, CoreError> {
        let mut store = self.read_store()?;
        require_custom_node(&store.nodes, id)?;
        if self.referenced_proxy_ids(&store.network)?.contains(id) {
            return Err(CoreError::validation(
                "该节点已被分组、临时窗口、iCloud 账号、DO 账号或网络中转引用，请先修改对应配置再删除",
            ));
        }
        store.nodes.retain(|n| n.id != id);
        self.write_store(&store)?;
        self.lock_runtime().node_latency.remove(id);
        Ok(true)
    }

    pub async fn set_node_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<Option<ProxyNodeDto>, CoreError> {
        let _guard = self.lifecycle_lock.lock().await;
        let mut store = self.read_store()?;
        let Some(node) = store.nodes.iter_mut().find(|n| n.id == id) else {
            return Ok(None);
        };
        let affects_runtime = self.referenced_proxy_ids(&store.network)?.contains(id);
        node.enabled = enabled;
        self.write_store(&store)?;
        if affects_runtime {
            self.stop_main_and_wait().await;
            let _ = self.ensure_running_unlocked(None, None, false).await;
        }
        let next = self.read_store()?;
        let refs = self.referenced_proxy_ids(&next.network)?;
        Ok(self
            .build_safe_nodes(&next, &refs)?
            .into_iter()
            .find(|n| n.id == id))
    }

    pub async fn set_node_direct_outbound(
        &self,
        ids: Vec<String>,
        direct_outbound: bool,
    ) -> Result<BatchDirectOutboundResultDto, CoreError> {
        let unique_ids: Vec<String> = {
            let mut seen = HashSet::new();
            ids.into_iter()
                .filter(|s| !s.is_empty() && seen.insert(s.clone()))
                .collect()
        };
        if unique_ids.is_empty() {
            return Err(CoreError::validation("请指定要更新的代理节点"));
        }
        let id_set: HashSet<String> = unique_ids.iter().cloned().collect();

        let _guard = self.lifecycle_lock.lock().await;
        let previous = self.read_store()?;
        let matched: Vec<&StoredProxyNode> = previous
            .nodes
            .iter()
            .filter(|n| id_set.contains(&n.id))
            .collect();
        if matched.is_empty() {
            return Err(CoreError::not_found("未找到指定的代理节点"));
        }
        let changed: Vec<&StoredProxyNode> = matched
            .iter()
            .copied()
            .filter(|n| n.direct_outbound != direct_outbound)
            .collect();
        if changed.is_empty() {
            return Ok(BatchDirectOutboundResultDto {
                ok: true,
                count: matched.len() as u32,
                ids: matched.into_iter().map(|n| n.id.clone()).collect(),
                direct_outbound,
            });
        }

        let mut candidate = previous.clone();
        for node in &mut candidate.nodes {
            if id_set.contains(&node.id) {
                node.direct_outbound = direct_outbound;
            }
        }
        let refs = self.referenced_proxy_ids(&previous.network)?;
        let affects_runtime = changed
            .iter()
            .any(|n| refs.contains(&n.id) && n.enabled && !n.missing);
        if affects_runtime {
            let prev_base = self.lock_runtime().active_base_port;
            if let Err(err) = self
                .ensure_running_unlocked(Some(&candidate), Some(&refs), true)
                .await
            {
                self.lock_runtime().active_base_port = prev_base;
                let _ = self
                    .ensure_running_unlocked(Some(&previous), Some(&refs), true)
                    .await;
                return Err(err);
            }
        }

        let mut latest = self.read_store()?;
        let mut updated_ids = Vec::new();
        for node in &mut latest.nodes {
            if id_set.contains(&node.id) {
                node.direct_outbound = direct_outbound;
                updated_ids.push(node.id.clone());
            }
        }
        self.write_store(&latest)?;
        {
            let mut rt = self.lock_runtime();
            for id in &updated_ids {
                rt.node_latency.remove(id);
            }
        }
        self.geo_cache.clear();

        Ok(BatchDirectOutboundResultDto {
            ok: true,
            count: updated_ids.len() as u32,
            ids: updated_ids,
            direct_outbound,
        })
    }

    // -------------------------------------------------------------------------
    // 主边车配置编译与生命周期
    // -------------------------------------------------------------------------

    pub fn build_config(
        &self,
        base_port: u16,
        store: &ProxyStoreSnapshot,
        references: &HashSet<String>,
    ) -> Result<Value, CoreError> {
        let config = &store.network;
        let environment = evaluate_network_environment(config, &get_cached_host_network_snapshot());
        let system_proxy =
            (config.mode == NetworkMode::System).then(|| resolve_system_proxy(config));
        let ordered: Vec<StoredProxyNode> = if store.nodes.iter().any(|n| n.port_slot.is_some()) {
            let mut slotted = allocate_proxy_slots(store.nodes.clone());
            slotted.sort_by_key(|n| n.port_slot.unwrap_or(u32::MAX));
            slotted
        } else {
            store.nodes.clone()
        };
        let ref_list: Vec<String> = references.iter().cloned().collect();
        let compiled = compile_connection_routes(CompileRoutesInput {
            nodes: &ordered,
            proxy_ids: &ref_list,
            network: config,
            system_proxy: system_proxy.as_ref(),
            effective_outbound_interface: Some(environment.effective_outbound_interface.as_deref()),
            allow_partial_udp_skip: true,
        })?;
        let ports = port_map_from(&store.nodes, base_port)?;
        let api_port = api_port_for(base_port)
            .ok_or_else(|| CoreError::validation("本地代理控制端口超出有效范围"))?;

        let mut occupied = Vec::with_capacity(compiled.targets.len() + 2);
        for target in &compiled.targets {
            if let Some(&port) = ports.get(&target.id) {
                occupied.push(port);
            }
        }
        occupied.push(api_port);
        occupied.push(TEST_API_PORT);
        assert_no_system_proxy_loop(config, system_proxy.as_ref(), &occupied)?;

        let listeners: Vec<Value> = compiled
            .targets
            .iter()
            .filter_map(|n| {
                let port = ports.get(&n.id)?;
                Some(json!({
                    "name": format!("in-{}", n.id),
                    "type": "http",
                    "listen": "127.0.0.1",
                    "port": port,
                    "proxy": format!("out-{}", n.id),
                }))
            })
            .collect();

        Ok(build_mihomo_runtime_config(RuntimeConfigParams {
            control_port: api_port,
            adapters: compiled.adapters,
            listeners: Some(listeners),
            rules: vec!["MATCH,DIRECT".into()],
            mode: config.mode,
            effective_outbound_interface: environment.effective_outbound_interface.as_deref(),
            mixed_direct_adapter: compiled.mixed_direct_adapter,
            tun_conflict_detected: environment.tun_conflict.detected,
        }))
    }

    pub async fn ensure_running(&self) -> Result<ProxyRuntimeOutcomeDto, CoreError> {
        let _guard = self.lifecycle_lock.lock().await;
        self.ensure_running_unlocked(None, None, true).await
    }

    pub async fn reconcile(&self) -> ProxyRuntimeOutcomeDto {
        match self.ensure_running().await {
            Ok(outcome) => outcome,
            Err(error) => ProxyRuntimeOutcomeDto {
                running: false,
                nodes: None,
                base_port: None,
                reused: None,
                reason: Some(error.message),
            },
        }
    }

    pub async fn restart(&self, throw_on_error: bool) -> Result<ProxyRuntimeOutcomeDto, CoreError> {
        let _guard = self.lifecycle_lock.lock().await;
        self.stop_main_and_wait().await;
        match self.ensure_running_unlocked(None, None, false).await {
            Ok(outcome) => Ok(outcome),
            Err(err) if throw_on_error => Err(err),
            Err(err) => Ok(ProxyRuntimeOutcomeDto {
                running: false,
                nodes: None,
                base_port: None,
                reused: None,
                reason: Some(err.message),
            }),
        }
    }

    async fn ensure_running_unlocked(
        &self,
        snapshot: Option<&ProxyStoreSnapshot>,
        snapshot_refs: Option<&HashSet<String>>,
        allow_reuse: bool,
    ) -> Result<ProxyRuntimeOutcomeDto, CoreError> {
        let _ = refresh_host_network_snapshot(false).await;
        let mut store = match snapshot {
            Some(s) => s.clone(),
            None => self.read_store()?,
        };
        let mut references = match snapshot_refs {
            Some(r) => r.clone(),
            None => self.referenced_proxy_ids(&store.network)?,
        };
        let system_proxy = (store.network.mode == NetworkMode::System)
            .then(|| resolve_system_proxy(&store.network));
        let ref_list: Vec<String> = references.iter().cloned().collect();
        let preview = compile_connection_routes(CompileRoutesInput {
            nodes: &store.nodes,
            proxy_ids: &ref_list,
            network: &store.network,
            system_proxy: system_proxy.as_ref(),
            effective_outbound_interface: None,
            allow_partial_udp_skip: true,
        })?;
        let routed_count = preview.targets.len() as u32;
        if routed_count == 0 {
            self.stop_main_and_wait().await;
            return Ok(ProxyRuntimeOutcomeDto {
                running: false,
                nodes: None,
                base_port: None,
                reused: None,
                reason: Some(if !preview.skipped_conflicts.is_empty() {
                    "当前引用的节点与前置代理协议不兼容".into()
                } else {
                    "没有启用的代理节点".into()
                }),
            });
        }

        let bin = self.resolve_mihomo_from_store(&store).ok_or_else(|| {
            CoreError::proxy_unavailable(
                "找不到可独立启动的 mihomo 内核。请到“代理节点”页修改 Clash Verge 安装目录；若使用便携版，也可把 mihomo.exe 放到项目 bin/ 目录",
            )
        })?;
        let executable_key = executable_identity(&bin);

        if allow_reuse {
            let (is_alive, cur_fp, cur_base) = {
                let rt = self.lock_runtime();
                let alive = rt
                    .main_child
                    .as_ref()
                    .and_then(|c| c.lock().ok().map(|p| p.is_running()))
                    .unwrap_or(false);
                (
                    alive,
                    rt.current_fingerprint.clone(),
                    rt.active_base_port.unwrap_or(DEFAULT_BASE_PORT),
                )
            };
            if is_alive {
                let reuse_cfg = self.build_config(cur_base, &store, &references)?;
                let reuse_fp = stable_json(&json!({
                    "config": reuse_cfg,
                    "executable": executable_key,
                }));
                if cur_fp.as_deref() == Some(reuse_fp.as_str()) {
                    return Ok(ProxyRuntimeOutcomeDto {
                        running: true,
                        nodes: Some(routed_count),
                        base_port: Some(cur_base),
                        reused: Some(true),
                        reason: None,
                    });
                }
            }
        }

        self.stop_main_and_wait().await;
        if snapshot.is_none() {
            store = self.read_store()?;
            references = self.referenced_proxy_ids(&store.network)?;
            if select_runtime_proxy_nodes(&store.nodes, &references).is_empty()
                && !relay_unavailable(&store)
            {
                return Ok(ProxyRuntimeOutcomeDto {
                    running: false,
                    nodes: None,
                    base_port: None,
                    reused: None,
                    reason: Some("没有启用的代理节点".into()),
                });
            }
        }

        let preserve_current = snapshot.is_some();
        let active_base = self.lock_runtime().active_base_port;
        let base_port =
            resolve_free_base_port(&store, &references, preserve_current.then_some(active_base).flatten())?
                .ok_or_else(|| {
                    CoreError::proxy_unavailable(format!(
                        "本地端口段 {DEFAULT_BASE_PORT} 起连续多段都已被其它程序占用（常见原因：Clash Verge 的入站端口段与本程序重叠）。请调整 Clash Verge 的端口设置后重试；本程序不会关闭占用端口的进程。"
                    ))
                })?;

        let cfg = self.build_config(base_port, &store, &references)?;
        let listener_ports: Vec<u16> = cfg
            .get("listeners")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| item.get("port").and_then(Value::as_u64))
                    .filter_map(|p| u16::try_from(p).ok())
                    .collect()
            })
            .unwrap_or_default();
        if listener_ports.is_empty() {
            self.stop_main_and_wait().await;
            return Ok(ProxyRuntimeOutcomeDto {
                running: false,
                nodes: None,
                base_port: None,
                reused: None,
                reason: Some("没有可启动的兼容代理节点".into()),
            });
        }
        let fingerprint = stable_json(&json!({
            "config": cfg,
            "executable": executable_key,
        }));
        let cfg_yaml = emit_json_as_yaml(&cfg)?;

        let runtime_dir = self.runtime_dir("mihomo");
        fs::create_dir_all(&runtime_dir)
            .map_err(|e| CoreError::internal(format!("创建 mihomo 运行目录失败：{e}")))?;
        let cfg_path = runtime_dir.join("config.yaml");
        fs::write(&cfg_path, &cfg_yaml)
            .map_err(|e| CoreError::internal(format!("写入 mihomo 配置文件失败：{e}")))?;

        let proc = spawn_mihomo_sidecar(&bin, &runtime_dir, &cfg_path)?;
        {
            let mut rt = self.lock_runtime();
            rt.main_child = Some(Arc::clone(&proc));
        }

        let readiness = wait_all_ports_ready(&listener_ports, Duration::from_secs(20), || {
            !sidecar_is_running(&proc)
        })
        .await;
        if !readiness.ok {
            let exit_code = proc.lock().ok().and_then(|p| p.try_exit_code());
            let detail = proc.lock().ok().and_then(|p| p.last_error_line());
            self.stop_main_and_wait().await;
            return Err(CoreError::proxy_unavailable(match exit_code {
                Some(code) => match detail {
                    Some(line) => format!("mihomo 启动后立即退出（code={code}）：{line}"),
                    None => {
                        format!("mihomo 启动后立即退出（code={code}），请检查节点配置与端口占用")
                    }
                },
                None => format!(
                    "mihomo 入站端口 {} 未就绪，请检查节点配置与端口占用",
                    readiness.port.unwrap_or(base_port)
                ),
            }));
        }

        let api_port = api_port_for(base_port).unwrap();
        let applied =
            wait_mihomo_config_applied(api_port, &cfg_yaml, Duration::from_secs(12), || {
                !sidecar_is_running(&proc)
            })
            .await;
        if !applied.ok {
            self.stop_main_and_wait().await;
            return Err(CoreError::proxy_unavailable(
                "mihomo 配置未完成应用，代理转发尚未就绪，请检查内核和控制端口",
            ));
        }

        {
            let mut rt = self.lock_runtime();
            rt.active_base_port = Some(base_port);
            rt.current_fingerprint = Some(fingerprint);
        }
        Ok(ProxyRuntimeOutcomeDto {
            running: true,
            nodes: Some(listener_ports.len() as u32),
            base_port: Some(base_port),
            reused: Some(false),
            reason: None,
        })
    }

    async fn stop_main_and_wait(&self) {
        let proc = {
            let mut rt = self.lock_runtime();
            rt.current_fingerprint = None;
            rt.main_child.take()
        };
        if let Some(child) = proc {
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut guard) = child.lock() {
                    guard.terminate_and_wait(Duration::from_secs(5));
                }
            })
            .await;
        }
    }

    // -------------------------------------------------------------------------
    // 直出旁路边车 / 辅助测速与查询边车 / 订阅桥接边车
    // -------------------------------------------------------------------------

    pub async fn ensure_direct_bypass_proxy(
        &self,
        cancel: Option<&CancellationToken>,
    ) -> Result<Option<(String, String)>, CoreError> {
        let _guard = self.direct_bypass_lock.lock().await;
        check_cancelled(cancel)?;
        let host_snapshot = refresh_host_network_snapshot(false).await;
        let store = self.read_store()?;
        let environment = evaluate_network_environment(&store.network, &host_snapshot);
        let Some(outbound_interface) = environment.effective_outbound_interface else {
            self.stop_direct_bypass_unlocked().await;
            return Ok(None);
        };

        let Some(bin) = self.resolve_mihomo_from_store(&store) else {
            if environment.outbound_interface_source == "manual" {
                return Err(CoreError::proxy_unavailable(format!(
                    "已指定直出物理网卡「{outbound_interface}」，但找不到可独立启动的 mihomo 内核。请到“代理节点”页配置 Clash Verge 安装目录，或将直出网卡改回自动选择"
                )));
            }
            return Ok(None);
        };
        let fingerprint = stable_json(&json!({
            "outboundInterface": outbound_interface,
            "executable": executable_identity(&bin),
        }));

        {
            let rt = self.lock_runtime();
            let alive = rt
                .direct_bypass_child
                .as_ref()
                .and_then(|c| c.lock().ok().map(|p| p.is_running()))
                .unwrap_or(false);
            if alive && rt.direct_bypass_fingerprint.as_deref() == Some(fingerprint.as_str()) {
                if let Some(port) = rt.direct_bypass_port {
                    return Ok(Some((
                        format!("http://127.0.0.1:{port}"),
                        outbound_interface,
                    )));
                }
            }
        }

        self.stop_direct_bypass_unlocked().await;
        check_cancelled(cancel)?;

        let ports = reserve_loopback_ports(2)?;
        let (control_port, listener_port) = (ports[0], ports[1]);
        let cfg = build_direct_bypass_config(control_port, listener_port, &outbound_interface)?;
        let cfg_yaml = emit_json_as_yaml(&cfg)?;

        let runtime_dir = self.runtime_dir("mihomo-direct");
        fs::create_dir_all(&runtime_dir)
            .map_err(|e| CoreError::internal(format!("创建直出旁路目录失败：{e}")))?;
        let cfg_path = runtime_dir.join("config.yaml");
        fs::write(&cfg_path, &cfg_yaml)
            .map_err(|e| CoreError::internal(format!("写入直出旁路配置失败：{e}")))?;

        let proc = spawn_mihomo_sidecar(&bin, &runtime_dir, &cfg_path)?;
        self.lock_runtime().direct_bypass_child = Some(Arc::clone(&proc));

        let ports_ready = wait_all_ports_ready(
            &[control_port, listener_port],
            Duration::from_secs(12),
            || cancel.is_some_and(CancellationToken::is_cancelled) || !sidecar_is_running(&proc),
        )
        .await;
        if !ports_ready.ok {
            self.stop_direct_bypass_unlocked().await;
            check_cancelled(cancel)?;
            return Err(CoreError::proxy_unavailable(
                "直出旁路边车启动后端口未就绪，请检查物理网卡名称与 mihomo 内核",
            ));
        }

        let applied =
            wait_mihomo_config_applied(control_port, &cfg_yaml, Duration::from_secs(12), || {
                cancel.is_some_and(CancellationToken::is_cancelled) || !sidecar_is_running(&proc)
            })
            .await;
        if !applied.ok {
            self.stop_direct_bypass_unlocked().await;
            check_cancelled(cancel)?;
            return Err(CoreError::proxy_unavailable("直出旁路边车配置未完成应用"));
        }

        {
            let mut rt = self.lock_runtime();
            rt.direct_bypass_port = Some(listener_port);
            rt.direct_bypass_fingerprint = Some(fingerprint);
        }
        Ok(Some((
            format!("http://127.0.0.1:{listener_port}"),
            outbound_interface,
        )))
    }

    async fn stop_direct_bypass_unlocked(&self) {
        let proc = {
            let mut rt = self.lock_runtime();
            rt.direct_bypass_port = None;
            rt.direct_bypass_fingerprint = None;
            rt.direct_bypass_child.take()
        };
        if let Some(child) = proc {
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut guard) = child.lock() {
                    guard.terminate_and_wait(Duration::from_secs(5));
                }
            })
            .await;
        }
    }

    async fn stop_direct_bypass_and_wait(&self) {
        let _guard = self.direct_bypass_lock.lock().await;
        self.stop_direct_bypass_unlocked().await;
    }

    fn build_auxiliary_config(
        &self,
        nodes: &[StoredProxyNode],
        listener_port: Option<u16>,
        control_port: u16,
    ) -> Result<Value, CoreError> {
        let store = self.read_store()?;
        let environment =
            evaluate_network_environment(&store.network, &get_cached_host_network_snapshot());
        let system_proxy = (store.network.mode == NetworkMode::System)
            .then(|| resolve_system_proxy(&store.network));
        let proxy_ids: Vec<String> = nodes.iter().map(|n| n.id.clone()).collect();
        let compiled = compile_connection_routes(CompileRoutesInput {
            nodes: &store.nodes,
            proxy_ids: &proxy_ids,
            network: &store.network,
            system_proxy: system_proxy.as_ref(),
            effective_outbound_interface: Some(environment.effective_outbound_interface.as_deref()),
            allow_partial_udp_skip: false,
        })?;
        if listener_port.is_some()
            && !nodes
                .first()
                .is_some_and(|first| compiled.targets.iter().any(|t| t.id == first.id))
        {
            return Err(CoreError::validation("所选节点不可用"));
        }
        let mut occupied = vec![control_port];
        if let Some(lp) = listener_port {
            occupied.push(lp);
        }
        assert_no_system_proxy_loop(&store.network, system_proxy.as_ref(), &occupied)?;

        let listeners = listener_port.map(|lp| {
            vec![json!({
                "name": "account-plan",
                "type": "http",
                "listen": "127.0.0.1",
                "port": lp,
                "proxy": format!("out-{}", nodes[0].id),
            })]
        });
        Ok(build_mihomo_runtime_config(RuntimeConfigParams {
            control_port,
            adapters: compiled.adapters,
            listeners,
            rules: vec![if listener_port.is_some() {
                "MATCH,REJECT".into()
            } else {
                "MATCH,DIRECT".into()
            }],
            mode: store.network.mode,
            effective_outbound_interface: environment.effective_outbound_interface.as_deref(),
            mixed_direct_adapter: compiled.mixed_direct_adapter,
            tun_conflict_detected: environment.tun_conflict.detected,
        }))
    }

    async fn with_mihomo_process<T, F, Fut>(
        &self,
        spec: AuxiliaryRunSpec<'_>,
        cancel: Option<&CancellationToken>,
        action: F,
    ) -> Result<T, CoreError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, CoreError>>,
    {
        let AuxiliaryRunSpec {
            cfg,
            control_port,
            listener_port,
            runtime_dir,
            purpose,
        } = spec;
        check_cancelled(cancel)?;
        let store = self.read_store()?;
        let bin = self.resolve_mihomo_from_store(&store).ok_or_else(|| {
            CoreError::proxy_unavailable(
                "找不到可独立启动的 mihomo 内核。请到“代理节点”页修改 Clash Verge 安装目录；若使用便携版，也可把 mihomo.exe 放到项目 bin/ 目录",
            )
        })?;
        if !is_port_available(control_port) {
            return Err(CoreError::validation(format!(
                "{purpose}控制端口 {control_port} 已被其它程序占用，请释放该端口后重试"
            )));
        }
        check_cancelled(cancel)?;

        let cfg_yaml = emit_json_as_yaml(&cfg)?;
        fs::create_dir_all(runtime_dir)
            .map_err(|e| CoreError::internal(format!("创建 {purpose} 运行目录失败：{e}")))?;
        let cfg_path = runtime_dir.join("config.yaml");
        if vps::is_probe_dir(runtime_dir) {
            crate::vps::clash_pool::write_private(&cfg_path, cfg_yaml.as_bytes())?;
        } else {
            fs::write(&cfg_path, &cfg_yaml)
                .map_err(|e| CoreError::internal(format!("写入 {purpose} 配置失败：{e}")))?;
        }

        let proc = spawn_mihomo_sidecar(&bin, runtime_dir, &cfg_path)?;
        self.lock_runtime().aux_children.push(Arc::clone(&proc));

        let result = async {
            let ctrl_ready = wait_all_ports_ready(&[control_port], Duration::from_secs(12), || {
                cancel.is_some_and(CancellationToken::is_cancelled) || !sidecar_is_running(&proc)
            })
            .await;
            check_cancelled(cancel)?;
            if !ctrl_ready.ok {
                return Err(CoreError::proxy_unavailable(format!(
                    "mihomo {purpose}进程启动后控制端口未就绪"
                )));
            }
            let applied = wait_mihomo_config_applied(
                control_port,
                &cfg_yaml,
                Duration::from_secs(12),
                || {
                    cancel.is_some_and(CancellationToken::is_cancelled)
                        || !sidecar_is_running(&proc)
                },
            )
            .await;
            check_cancelled(cancel)?;
            if !applied.ok {
                return Err(CoreError::proxy_unavailable(format!(
                    "mihomo {purpose}配置未完成应用"
                )));
            }
            if let Some(lp) = listener_port {
                let listener_ready = wait_all_ports_ready(&[lp], Duration::from_secs(2), || {
                    cancel.is_some_and(CancellationToken::is_cancelled)
                        || !sidecar_is_running(&proc)
                })
                .await;
                if !listener_ready.ok {
                    return Err(CoreError::proxy_unavailable(format!(
                        "{purpose}节点入口未就绪"
                    )));
                }
            }
            check_cancelled(cancel)?;
            action().await
        }
        .await;

        {
            let mut rt = self.lock_runtime();
            rt.aux_children.retain(|item| !Arc::ptr_eq(item, &proc));
        }
        let proc_cleanup = Arc::clone(&proc);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = proc_cleanup.lock() {
                guard.terminate_and_wait(Duration::from_secs(5));
            }
        })
        .await;
        result
    }

    /// 为账号套餐/优惠查询启动独立临时 `mihomo` 代理通道（绝不触动主边车）。
    pub async fn with_plan_proxy<T, F, Fut>(
        &self,
        node_id: &str,
        cancel: Option<&CancellationToken>,
        action: F,
    ) -> Result<T, CoreError>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<T, CoreError>>,
    {
        let _guard = self.test_lock.lock().await;
        check_cancelled(cancel)?;
        let _ = refresh_host_network_snapshot(false).await;
        let store = self.read_store()?;
        let node = testable_node_or_err(&store.nodes, node_id)?.clone();
        let (control_port, listener_opt) = resolve_aux_control_and_listener_ports(true)?;
        let listener_port = listener_opt.unwrap();
        let cfg = self.build_auxiliary_config(&[node], Some(listener_port), control_port)?;
        let runtime_dir = self.runtime_dir("mihomo-test");
        self.with_mihomo_process(
            AuxiliaryRunSpec {
                cfg,
                control_port,
                listener_port: Some(listener_port),
                runtime_dir: &runtime_dir,
                purpose: "账号查询",
            },
            cancel,
            || action(format!("http://127.0.0.1:{listener_port}")),
        )
        .await
    }

    pub(crate) async fn with_subscription_http_proxy<T, F, Fut>(
        &self,
        target_url: &str,
        action: F,
    ) -> Result<T, CoreError>
    where
        F: FnOnce(Option<String>) -> Fut,
        Fut: std::future::Future<Output = Result<T, CoreError>>,
    {
        let Ok(parsed) = Url::parse(target_url) else {
            return action(None).await;
        };
        if parsed.host_str().is_some_and(is_loopback_host) {
            return action(None).await;
        }
        let host_snapshot = refresh_host_network_snapshot(false).await;
        let store = self.read_store()?;
        let config = &store.network;
        let environment = evaluate_network_environment(config, &host_snapshot);

        match config.mode {
            NetworkMode::Direct => {
                if environment.effective_outbound_interface.is_none() {
                    return action(None).await;
                }
                let bypass = self.ensure_direct_bypass_proxy(None).await?;
                action(bypass.map(|(server, _)| server)).await
            }
            NetworkMode::System => {
                let sys = resolve_system_proxy(config);
                if matches!(sys.source.as_str(), "pac" | "unavailable") && sys.server.is_none() {
                    return Err(CoreError::proxy_unavailable(sys.detail));
                }
                let Some(server) = sys.server else {
                    return action(None).await;
                };
                if server.starts_with("http://") || server.starts_with("https://") {
                    return action(Some(server)).await;
                }
                let ports = reserve_loopback_ports(2)?;
                let (control_port, listener_port) = (ports[0], ports[1]);
                let runtime_dir = self
                    .runtime_dir("mihomo-subscription")
                    .join(format!("run-{}", Uuid::new_v4().simple()));
                let cfg = build_system_bridge_config(
                    control_port,
                    listener_port,
                    &server,
                    environment.tun_conflict.detected,
                )?;
                let res = self
                    .with_mihomo_process(
                        AuxiliaryRunSpec {
                            cfg,
                            control_port,
                            listener_port: Some(listener_port),
                            runtime_dir: &runtime_dir,
                            purpose: "订阅拉取",
                        },
                        None,
                        || action(Some(format!("http://127.0.0.1:{listener_port}"))),
                    )
                    .await;
                let _ = fs::remove_dir_all(&runtime_dir);
                res
            }
            NetworkMode::Relay => {
                let relay_node = config
                    .relay_proxy_id
                    .as_deref()
                    .and_then(|rid| store.nodes.iter().find(|n| n.id == rid))
                    .filter(|n| n.enabled && !n.missing)
                    .cloned()
                    .ok_or_else(|| {
                        CoreError::proxy_unavailable(
                            "指定的中转节点不可用，请到“网络配置”重新选择中转节点",
                        )
                    })?;
                let ports = reserve_loopback_ports(2)?;
                let (control_port, listener_port) = (ports[0], ports[1]);
                let runtime_dir = self
                    .runtime_dir("mihomo-subscription")
                    .join(format!("run-{}", Uuid::new_v4().simple()));
                let cfg =
                    self.build_auxiliary_config(&[relay_node], Some(listener_port), control_port)?;
                let res = self
                    .with_mihomo_process(
                        AuxiliaryRunSpec {
                            cfg,
                            control_port,
                            listener_port: Some(listener_port),
                            runtime_dir: &runtime_dir,
                            purpose: "订阅拉取",
                        },
                        None,
                        || action(Some(format!("http://127.0.0.1:{listener_port}"))),
                    )
                    .await;
                let _ = fs::remove_dir_all(&runtime_dir);
                res
            }
        }
    }

    // -------------------------------------------------------------------------
    // 节点独立测速
    // -------------------------------------------------------------------------

    pub async fn test_node(&self, id: &str) -> Result<ProxyNodeTestResultDto, CoreError> {
        let _ = refresh_host_network_snapshot(false).await;
        let store = self.read_store()?;
        let node = testable_node_or_err(&store.nodes, id)?.clone();
        if let Some(conflict) = self.get_node_udp_conflict(&node.id, &store) {
            return Ok(self.remember_latency(&node.id, false, None, Some(conflict.message)));
        }
        let _guard = self.test_lock.lock().await;
        let (control_port, _) = resolve_aux_control_and_listener_ports(false)?;
        let cfg = self.build_auxiliary_config(std::slice::from_ref(&node), None, control_port)?;
        let runtime_dir = self.runtime_dir("mihomo-test");
        self.with_mihomo_process(
            AuxiliaryRunSpec {
                cfg,
                control_port,
                listener_port: None,
                runtime_dir: &runtime_dir,
                purpose: "测速",
            },
            None,
            || async {
                let (ok, delay, message) = measure_test_node(control_port, &node.id).await;
                Ok(self.remember_latency(&node.id, ok, delay, message))
            },
        )
        .await
    }

    pub async fn test_all_nodes<F>(
        &self,
        input: TestAllNodesInput,
        mut on_progress: F,
    ) -> Result<TestAllNodesResultDto, CoreError>
    where
        F: FnMut(TestNodeProgress) + Send,
    {
        let store = self.read_store()?;
        let known_sources: HashSet<&str> =
            store.subscriptions.iter().map(|s| s.id.as_str()).collect();
        let id_set: Option<HashSet<String>> = input
            .ids
            .filter(|v| !v.is_empty())
            .map(|v| v.into_iter().collect());
        let scope = input.scope.as_deref().unwrap_or("all");

        let targets: Vec<StoredProxyNode> = store
            .nodes
            .iter()
            .filter(|n| {
                if !n.enabled || n.missing {
                    return false;
                }
                if let Some(ref set) = id_set {
                    return set.contains(&n.id);
                }
                match scope {
                    "custom" => n.id.starts_with("custom_"),
                    "source" => {
                        input
                            .source_id
                            .as_deref()
                            .is_some_and(|sid| !sid.is_empty())
                            && n.source_id.as_deref() == input.source_id.as_deref()
                    }
                    "unassigned" => {
                        !n.id.starts_with("custom_")
                            && n.source_id
                                .as_deref()
                                .is_none_or(|sid| !known_sources.contains(sid))
                    }
                    _ => true,
                }
            })
            .cloned()
            .collect();
        if targets.is_empty() {
            return Err(CoreError::validation("没有可测试的启用节点"));
        }

        let host_snapshot = refresh_host_network_snapshot(false).await;
        let environment = evaluate_network_environment(&store.network, &host_snapshot);
        let system_proxy = (store.network.mode == NetworkMode::System)
            .then(|| resolve_system_proxy(&store.network));
        let target_ids: Vec<String> = targets.iter().map(|n| n.id.clone()).collect();
        let compiled = compile_connection_routes(CompileRoutesInput {
            nodes: &store.nodes,
            proxy_ids: &target_ids,
            network: &store.network,
            system_proxy: system_proxy.as_ref(),
            effective_outbound_interface: Some(environment.effective_outbound_interface.as_deref()),
            allow_partial_udp_skip: true,
        })?;

        let total = targets.len() as u32;
        let mut results_by_id: BTreeMap<String, ProxyNodeTestResultDto> = BTreeMap::new();
        let mut done: u32 = 0;

        for node in &targets {
            if let Some(conflict) = compiled.skipped_conflicts.get(&node.id) {
                let measured =
                    self.remember_latency(&node.id, false, None, Some(conflict.message.clone()));
                done += 1;
                on_progress(TestNodeProgress {
                    done,
                    total,
                    node_id: node.id.clone(),
                    node_name: node.name.clone(),
                    result: measured.clone(),
                });
                results_by_id.insert(node.id.clone(), measured);
            }
        }

        let compatible_ids: HashSet<&str> =
            compiled.targets.iter().map(|n| n.id.as_str()).collect();
        let runnable: Vec<StoredProxyNode> = targets
            .iter()
            .filter(|n| compatible_ids.contains(n.id.as_str()))
            .cloned()
            .collect();

        if !runnable.is_empty() {
            let _guard = self.test_lock.lock().await;
            let (control_port, _) = resolve_aux_control_and_listener_ports(false)?;
            let cfg = self.build_auxiliary_config(&runnable, None, control_port)?;
            let runtime_dir = self.runtime_dir("mihomo-test");
            self.with_mihomo_process(
                AuxiliaryRunSpec {
                    cfg,
                    control_port,
                    listener_port: None,
                    runtime_dir: &runtime_dir,
                    purpose: "测速",
                },
                None,
                || async {
                    measure_nodes_streaming(
                        &runnable,
                        control_port,
                        |node_id, node_name, ok, delay, message| {
                            let measured = self.remember_latency(&node_id, ok, delay, message);
                            done += 1;
                            on_progress(TestNodeProgress {
                                done,
                                total,
                                node_id: node_id.clone(),
                                node_name,
                                result: measured.clone(),
                            });
                            results_by_id.insert(node_id, measured);
                        },
                    )
                    .await;
                    Ok(())
                },
            )
            .await?;
        }

        let ordered_results: Vec<ProxyNodeTestResultDto> = targets
            .iter()
            .filter_map(|n| results_by_id.remove(&n.id))
            .collect();
        Ok(TestAllNodesResultDto {
            results: ordered_results,
            total,
        })
    }

    fn remember_latency(
        &self,
        node_id: &str,
        ok: bool,
        delay: Option<u32>,
        message: Option<String>,
    ) -> ProxyNodeTestResultDto {
        let tested_at = now_iso();
        let rec = NodeLatencyRecord {
            ok,
            delay: if ok { delay } else { None },
            message: if ok {
                None
            } else {
                Some(message.clone().unwrap_or_else(|| "测速失败".into()))
            },
            tested_at: tested_at.clone(),
        };
        self.lock_runtime()
            .node_latency
            .insert(node_id.to_string(), rec.clone());
        ProxyNodeTestResultDto {
            id: node_id.to_string(),
            ok,
            delay: rec.delay,
            message: rec.message,
            tested_at,
        }
    }

    // -------------------------------------------------------------------------
    // 分组出口地区自动探测
    // -------------------------------------------------------------------------

    pub async fn resolve_region_for_group(&self, group: &GroupDto) -> LaunchRegion {
        let preview = preview_group_region(Some(group));
        if !preview.needs_probe {
            if !group.tz_manual
                && group
                    .locale
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
            {
                if let (Some(proxy_id), Some(locale)) =
                    (group.proxy_id.as_deref(), preview.region.locale.as_deref())
                {
                    if let Ok(repo) = self.lock_repo() {
                        let _ = repo.save_group_detected_region(
                            &group.id,
                            proxy_id,
                            None,
                            Some(locale),
                        );
                    }
                }
            }
            return preview.region;
        }
        let Some(proxy_id) = group.proxy_id.as_deref() else {
            return preview.region;
        };
        let Ok(Some(proxy_url)) = self.proxy_for_node(Some(proxy_id)) else {
            return preview.region;
        };
        let generation = self.geo_cache.generation();
        let (detected, fresh) = self
            .geo_cache
            .lookup_or_join(proxy_id, || async move {
                lookup_through_proxy(&proxy_url, false).await
            })
            .await;
        let Some(region) = detected else {
            return preview.region;
        };
        if fresh && self.geo_cache.generation() == generation && !group.tz_manual {
            if let Ok(repo) = self.lock_repo() {
                let _ = repo.save_group_detected_region(
                    &group.id,
                    proxy_id,
                    region.timezone.as_deref(),
                    region.locale.as_deref(),
                );
            }
        }
        let existing_locale = group
            .locale
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        LaunchRegion {
            timezone_id: preview.region.timezone_id.or(region.timezone),
            locale: existing_locale.or(preview.region.locale).or(region.locale),
        }
    }

    /// 同步终止所有受管 `mihomo` 边车（宿主退出 / `Drop` 时调用）。
    pub fn stop_all(&self) {
        let (main, direct, aux) = {
            let mut rt = self.lock_runtime();
            rt.current_fingerprint = None;
            rt.active_base_port = None;
            rt.direct_bypass_port = None;
            rt.direct_bypass_fingerprint = None;
            (
                rt.main_child.take(),
                rt.direct_bypass_child.take(),
                std::mem::take(&mut rt.aux_children),
            )
        };
        for proc in main.into_iter().chain(direct).chain(aux) {
            if let Ok(mut guard) = proc.lock() {
                guard.terminate_and_wait(Duration::from_secs(3));
            }
        }
    }
}

// -----------------------------------------------------------------------------
// 内部辅助函数
// -----------------------------------------------------------------------------

struct AuxiliaryRunSpec<'a> {
    cfg: Value,
    control_port: u16,
    listener_port: Option<u16>,
    runtime_dir: &'a Path,
    purpose: &'a str,
}

struct DownloadedSubscription {
    nodes: Option<Vec<Value>>,
    skipped: usize,
    error: Option<String>,
    sequence: u64,
}

impl DownloadedSubscription {
    fn from_error(message: String) -> Self {
        Self {
            nodes: None,
            skipped: 0,
            error: Some(message),
            sequence: 0,
        }
    }
}

struct CommitSubscriptionRequest {
    url: Option<String>,
    initial: Option<StoredSubscription>,
    downloaded: Option<DownloadedSubscription>,
    name: Option<String>,
    remove: bool,
}

impl SubscriptionOpResultItemDto {
    fn error(
        index: u32,
        id: Option<String>,
        name: String,
        host: Option<String>,
        error: String,
    ) -> Self {
        Self {
            index,
            id,
            name,
            host,
            duplicate: None,
            error: Some(error),
            added: None,
            updated: None,
            removed: None,
            skipped: None,
            missing: None,
        }
    }
}

struct IncomingCustomNode {
    name: String,
    raw: Value,
    direct_outbound: Option<bool>,
}

fn check_cancelled(cancel: Option<&CancellationToken>) -> Result<(), CoreError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(CoreError::internal("操作已取消"));
    }
    Ok(())
}

fn executable_identity(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

fn api_port_for(base_port: u16) -> Option<u16> {
    base_port.checked_add(API_PORT_OFFSET)
}

fn port_map_from(
    nodes: &[StoredProxyNode],
    base_port: u16,
) -> Result<HashMap<String, u16>, CoreError> {
    if nodes.iter().any(|n| n.port_slot.is_some()) {
        let mut map = HashMap::with_capacity(nodes.len());
        for node in allocate_proxy_slots(nodes.to_vec()) {
            let slot = node.port_slot.unwrap_or(0);
            let offset = slot + u32::from(slot >= u32::from(API_PORT_OFFSET));
            let port = u32::from(base_port) + offset;
            let port = u16::try_from(port)
                .map_err(|_| CoreError::validation("代理节点过多，本地监听端口已用尽"))?;
            map.insert(node.id, port);
        }
        return Ok(map);
    }
    let reserved = api_port_for(base_port).into_iter().collect::<Vec<_>>();
    let id_refs: Vec<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
    assign_stable_ports(&id_refs, base_port, &reserved)
}

fn resolve_free_base_port(
    store: &ProxyStoreSnapshot,
    references: &HashSet<String>,
    preserve_active_base: Option<u16>,
) -> Result<Option<u16>, CoreError> {
    let mut bases = Vec::with_capacity(13);
    if let Some(active) = preserve_active_base {
        bases.push(active);
    }
    for index in 0..12u16 {
        if let Some(candidate) = DEFAULT_BASE_PORT.checked_add(index * 1000) {
            if !bases.contains(&candidate) {
                bases.push(candidate);
            }
        }
    }

    for base in bases {
        let Some(api_port) = api_port_for(base) else {
            continue;
        };
        let ports = port_map_from(&store.nodes, base)?;
        let mut candidates = vec![api_port];
        for node in select_runtime_proxy_nodes(&store.nodes, references) {
            if let Some(&port) = ports.get(&node.id) {
                candidates.push(port);
            }
        }
        if find_occupied_ports(&candidates).is_empty() {
            return Ok(Some(base));
        }
    }
    Ok(None)
}

fn relay_unavailable(store: &ProxyStoreSnapshot) -> bool {
    if store.network.mode != NetworkMode::Relay {
        return false;
    }
    let Some(relay_id) = store.network.relay_proxy_id.as_deref() else {
        return true;
    };
    let Some(relay) = store.nodes.iter().find(|n| n.id == relay_id) else {
        return true;
    };
    relay.missing
        || !relay.enabled
        || relay.raw.get("type").and_then(Value::as_str).is_none()
        || relay.raw.get("server").and_then(Value::as_str).is_none()
}

fn unique_source_name(sources: &[StoredSubscription], base: &str) -> String {
    if !sources.iter().any(|s| s.name.eq_ignore_ascii_case(base)) {
        return base.to_string();
    }
    for index in 2u32.. {
        let candidate = format!("{base} ({index})");
        if !sources
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    base.to_string()
}

fn require_custom_node<'a>(
    nodes: &'a [StoredProxyNode],
    id: &str,
) -> Result<&'a StoredProxyNode, CoreError> {
    nodes
        .iter()
        .find(|n| n.id == id && n.id.starts_with("custom_"))
        .ok_or_else(|| CoreError::validation("自定义节点不存在"))
}

fn testable_node_or_err<'a>(
    nodes: &'a [StoredProxyNode],
    id: &str,
) -> Result<&'a StoredProxyNode, CoreError> {
    let node = nodes
        .iter()
        .find(|n| n.id == id)
        .ok_or_else(|| CoreError::validation("节点不存在"))?;
    if !node.enabled {
        return Err(CoreError::validation("该节点已停用，请先启用再测试"));
    }
    if node.missing {
        return Err(CoreError::validation("该节点已不在订阅中"));
    }
    Ok(node)
}

fn upsert_custom_nodes(
    existing: &[StoredProxyNode],
    incoming: Vec<IncomingCustomNode>,
    preserve_existing_name: bool,
) -> (Vec<StoredProxyNode>, Vec<String>, Vec<String>) {
    let mut nodes: Vec<StoredProxyNode> = existing.to_vec();
    let mut index_by_id: HashMap<String, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.clone(), i))
        .collect();
    let mut id_by_conn: HashMap<String, String> = HashMap::new();
    for node in &nodes {
        if node.id.starts_with("custom_") {
            let key = custom_config_node_id(&node.raw);
            id_by_conn.entry(key).or_insert_with(|| node.id.clone());
        }
    }

    let mut saved_ids = Vec::new();
    let mut created_ids = Vec::new();
    for item in incoming {
        let key = custom_config_node_id(&item.raw);
        let matched_id = id_by_conn.get(&key).cloned();
        let matched = matched_id
            .as_deref()
            .and_then(|id| index_by_id.get(id).copied())
            .map(|idx| nodes[idx].clone());
        let mut node_id = matched_id.unwrap_or_else(|| key.clone());
        if matched.is_none() && index_by_id.contains_key(&node_id) {
            loop {
                let candidate = format!("custom_{}", &Uuid::new_v4().simple().to_string()[..20]);
                if !index_by_id.contains_key(&candidate) {
                    node_id = candidate;
                    break;
                }
            }
        }
        let runtime_name = matched
            .as_ref()
            .and_then(|m| m.raw.get("name").and_then(Value::as_str))
            .map(ToString::to_string)
            .unwrap_or_else(|| node_id.clone());
        let display_name = if preserve_existing_name {
            matched
                .as_ref()
                .map(|m| m.name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or(item.name)
        } else {
            item.name
        };
        let custom_name = if preserve_existing_name && matched.is_some() {
            matched.as_ref().and_then(|m| m.custom_name.clone())
        } else {
            Some(display_name.clone())
        };
        let mut raw = item.raw;
        if let Some(obj) = raw.as_object_mut() {
            obj.insert("name".into(), Value::String(runtime_name));
        }
        let next = StoredProxyNode {
            id: node_id.clone(),
            sort_order: matched
                .as_ref()
                .map(|m| m.sort_order)
                .unwrap_or(nodes.len() as i32),
            name: display_name,
            custom_name,
            source_id: None,
            port_slot: matched.as_ref().and_then(|m| m.port_slot),
            raw,
            enabled: matched.as_ref().map(|m| m.enabled).unwrap_or(true),
            missing: false,
            direct_outbound: item
                .direct_outbound
                .unwrap_or_else(|| matched.as_ref().is_some_and(|m| m.direct_outbound)),
        };

        if let Some(&idx) = index_by_id.get(&node_id) {
            nodes[idx] = next;
        } else {
            let idx = nodes.len();
            nodes.push(next);
            index_by_id.insert(node_id.clone(), idx);
            created_ids.push(node_id.clone());
        }
        id_by_conn.insert(key, node_id.clone());
        if !saved_ids.contains(&node_id) {
            saved_ids.push(node_id);
        }
    }
    (nodes, saved_ids, created_ids)
}

fn build_subscription_items(store: &ProxyStoreSnapshot) -> Vec<ProxySubscriptionItemDto> {
    let mut counts: HashMap<&str, (u32, u32)> = HashMap::new();
    for node in &store.nodes {
        let Some(sid) = node.source_id.as_deref() else {
            continue;
        };
        let entry = counts.entry(sid).or_insert((0, 0));
        if node.missing {
            entry.1 += 1;
        } else if node.enabled {
            entry.0 += 1;
        }
    }
    store
        .subscriptions
        .iter()
        .map(|s| {
            let (count, missing_count) = counts.get(s.id.as_str()).copied().unwrap_or((0, 0));
            ProxySubscriptionItemDto {
                id: s.id.clone(),
                name: s.name.clone(),
                configured: s.url.as_deref().is_some_and(|u| !u.is_empty()),
                host: s.url.as_deref().and_then(subscription_host),
                updated_at: s.updated_at.clone(),
                attempted_at: s.attempted_at.clone(),
                error: s.error.clone(),
                count,
                missing_count,
            }
        })
        .collect()
}

fn build_legacy_subscription_summary(
    store: &ProxyStoreSnapshot,
) -> Option<LegacySubscriptionSummaryDto> {
    if store.subscriptions.len() > 1 {
        return None;
    }
    if let Some(single) = store.subscriptions.first() {
        let url = single.url.as_deref().filter(|u| !u.is_empty())?;
        return Some(LegacySubscriptionSummaryDto {
            configured: true,
            host: subscription_host(url).unwrap_or_else(|| "（地址无法解析）".into()),
            updated_at: single.updated_at.clone(),
            count: store
                .nodes
                .iter()
                .filter(|n| n.source_id.as_deref() == Some(single.id.as_str()))
                .count() as u32,
        });
    }
    let sub = store.subscription.as_ref()?;
    let host = Url::parse(&sub.url)
        .ok()
        .and_then(|u| {
            u.host_str().map(|h| match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_string(),
            })
        })
        .unwrap_or_else(|| "（地址无法解析）".into());
    Some(LegacySubscriptionSummaryDto {
        configured: true,
        host,
        updated_at: sub.updated_at.clone(),
        count: store
            .nodes
            .iter()
            .filter(|n| !n.id.starts_with("custom_"))
            .count() as u32,
    })
}

fn spawn_mihomo_sidecar(
    bin: &Path,
    runtime_dir: &Path,
    cfg_path: &Path,
) -> Result<Arc<Mutex<ManagedSidecar>>, CoreError> {
    let mut req = LaunchRequest::new(bin);
    req.arguments = vec![
        OsString::from("-d"),
        runtime_dir.as_os_str().to_os_string(),
        OsString::from("-f"),
        cfg_path.as_os_str().to_os_string(),
    ];
    req.hide_window = true;
    req.stdio = StdioMode::Piped;

    let mut process =
        launch(req).map_err(|e| CoreError::proxy_unavailable(format!("mihomo 无法启动：{e}")))?;
    let last_stderr = Arc::new(Mutex::new(None::<String>));

    if let Some(stdout) = process.take_stdout() {
        let _ = std::thread::Builder::new()
            .name("mihomo-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    line.clear();
                }
            });
    }
    if let Some(stderr) = process.take_stderr() {
        let sink = Arc::clone(&last_stderr);
        let _ = std::thread::Builder::new()
            .name("mihomo-stderr".into())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        if let Ok(mut guard) = sink.lock() {
                            *guard = Some(trimmed.chars().take(240).collect());
                        }
                    }
                    line.clear();
                }
            });
    }

    Ok(Arc::new(Mutex::new(ManagedSidecar {
        process,
        last_stderr,
    })))
}

fn sidecar_is_running(proc: &Arc<Mutex<ManagedSidecar>>) -> bool {
    proc.lock().map(|g| g.is_running()).unwrap_or(false)
}

fn resolve_aux_control_and_listener_ports(
    need_listener: bool,
) -> Result<(u16, Option<u16>), CoreError> {
    if is_port_available(TEST_API_PORT) {
        if !need_listener {
            return Ok((TEST_API_PORT, None));
        }
        if let Ok(_hold) = std::net::TcpListener::bind(("127.0.0.1", TEST_API_PORT)) {
            let listener_port = reserve_loopback_ports(1)?[0];
            return Ok((TEST_API_PORT, Some(listener_port)));
        }
    }
    if need_listener {
        let ports = reserve_loopback_ports(2)?;
        Ok((ports[0], Some(ports[1])))
    } else {
        Ok((reserve_loopback_ports(1)?[0], None))
    }
}

async fn measure_nodes_streaming<F>(runnable: &[StoredProxyNode], control_port: u16, mut on_done: F)
where
    F: FnMut(String, String, bool, Option<u32>, Option<String>),
{
    let sem = Arc::new(Semaphore::new(5));
    let mut tasks = FuturesUnordered::new();
    for node in runnable {
        let sem = Arc::clone(&sem);
        let node_id = node.id.clone();
        let node_name = node.name.clone();
        tasks.push(async move {
            let _p = sem.acquire_owned().await;
            let (ok, delay, message) = measure_test_node(control_port, &node_id).await;
            (node_id, node_name, ok, delay, message)
        });
    }
    while let Some((node_id, node_name, ok, delay, message)) = tasks.next().await {
        on_done(node_id, node_name, ok, delay, message);
    }
}

async fn measure_test_node(
    control_port: u16,
    node_id: &str,
) -> (bool, Option<u32>, Option<String>) {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
    {
        Ok(c) => c,
        Err(e) => return (false, None, Some(format!("创建测速客户端失败：{e}"))),
    };
    let out_name = format!("out-{node_id}");
    let encoded_name = utf8_percent_encode(&out_name, NON_ALPHANUMERIC);
    let url = format!(
        "http://127.0.0.1:{control_port}/proxies/{encoded_name}/delay?timeout=8000&url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204"
    );
    match client.get(&url).send().await {
        Ok(resp) => {
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if !status.is_success() {
                let msg = body
                    .get("message")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
                return (false, None, Some(msg));
            }
            let delay = body
                .get("delay")
                .and_then(Value::as_u64)
                .and_then(|d| u32::try_from(d).ok());
            (true, delay, None)
        }
        Err(err) => (false, None, Some(err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpListener};

    fn make_node(id: &str, port_slot: Option<u32>) -> StoredProxyNode {
        StoredProxyNode {
            id: id.into(),
            sort_order: 0,
            name: id.into(),
            custom_name: None,
            source_id: None,
            port_slot,
            raw: json!({
                "name": id,
                "type": "ss",
                "server": "1.2.3.4",
                "port": 443,
                "cipher": "aes-128-gcm",
                "password": "secret"
            }),
            enabled: true,
            missing: false,
            direct_outbound: false,
        }
    }

    #[test]
    fn resolve_free_base_port_yields_when_default_range_occupied() {
        // 占用 21000（默认第一个节点端口）或 21999（控制口），验证自动让路到下一千段
        let listener =
            match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], DEFAULT_BASE_PORT))) {
                Ok(l) => l,
                Err(_) => return, // 本机 21000 已被外部程序占用，同样验证让路
            };
        let node = make_node("px_a", Some(0));
        let store = ProxyStoreSnapshot {
            subscription: None,
            subscriptions: Vec::new(),
            has_managed_subscriptions: true,
            nodes: vec![node],
            mihomo_path: None,
            clash_verge_dir: None,
            network: NetworkConfig {
                mode: NetworkMode::Direct,
                ..NetworkConfig::default()
            },
        };
        let refs: HashSet<String> = ["px_a".to_string()].into_iter().collect();
        let chosen = resolve_free_base_port(&store, &refs, None).unwrap();
        drop(listener);
        assert!(chosen.is_some());
        assert_ne!(chosen.unwrap(), DEFAULT_BASE_PORT);
    }

    #[test]
    fn port_map_skips_api_port_offset_slot() {
        let node = make_node("px_api", Some(u32::from(API_PORT_OFFSET)));
        let map = port_map_from(&[node], DEFAULT_BASE_PORT).unwrap();
        assert_eq!(
            map.get("px_api"),
            Some(&(DEFAULT_BASE_PORT + API_PORT_OFFSET + 1))
        );
    }

    #[test]
    fn aux_control_port_yields_when_default_test_port_occupied() {
        let holder = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], TEST_API_PORT))).ok();
        let (control_port, listener_port) = resolve_aux_control_and_listener_ports(true).unwrap();
        drop(holder);
        assert_ne!(control_port, TEST_API_PORT);
        let listener = listener_port.unwrap();
        assert_ne!(listener, control_port);
    }

    #[tokio::test]
    async fn resolve_region_for_group_preserves_manual_timezone_while_filling_locale() {
        use crate::storage::repository::OpenOptions;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener as AsyncTcpListener;

        let root = std::env::temp_dir().join(format!("keeper-geo-manual-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let repo = KeeperRepository::open(&OpenOptions {
            database_file: root.join("keeper.db"),
            backup_directory: None,
            backup_retention: 1,
            app_version: None,
        })
        .unwrap();
        let repo = Arc::new(Mutex::new(repo));

        let proxy_listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = proxy_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"status":"success","countryCode":"JP","timezone":"Asia/Tokyo","query":"203.0.113.9"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let pm = ProxyManager::new(
            Arc::clone(&repo),
            root.join("data"),
            root.join("cache"),
            root.join("res"),
        );
        let node = make_node("px_jp", Some(0));
        {
            let mut store = pm.read_store().unwrap();
            store.nodes = vec![node];
            pm.write_store(&store).unwrap();
        }
        pm.lock_runtime().active_base_port = Some(proxy_port);

        let group = GroupDto {
            id: "g-berlin".into(),
            sort_order: 0,
            name: "柏林手工时区".into(),
            proxy_id: Some("px_jp".into()),
            timezone: Some("Europe/Berlin".into()),
            locale: None,
            tz_manual: true,
        };
        let resolved = pm.resolve_region_for_group(&group).await;
        assert_eq!(resolved.timezone_id.as_deref(), Some("Europe/Berlin"));
        assert_eq!(resolved.locale.as_deref(), Some("ja-JP"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn write_store_if_unchanged_rejects_stale_snapshot_preserving_concurrent_import() {
        use crate::storage::repository::OpenOptions;

        let root = std::env::temp_dir().join(format!("keeper-cas-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let repo = KeeperRepository::open(&OpenOptions {
            database_file: root.join("keeper.db"),
            backup_directory: None,
            backup_retention: 1,
            app_version: None,
        })
        .unwrap();
        let repo = Arc::new(Mutex::new(repo));
        let pm = ProxyManager::new(
            Arc::clone(&repo),
            root.join("data"),
            root.join("cache"),
            root.join("res"),
        );

        let previous = pm.read_store().unwrap();
        let refs = pm.referenced_proxy_ids(&previous.network).unwrap();

        let mut concurrent = previous.clone();
        concurrent.nodes.push(make_node("custom_keep_me", Some(0)));
        pm.write_store(&concurrent).unwrap();

        let mut stale_candidate = previous.clone();
        stale_candidate.nodes.push(make_node("px_sub", Some(0)));
        let committed = pm
            .write_store_if_unchanged(&previous, &refs, &stale_candidate)
            .unwrap();
        assert!(!committed);
        let latest = pm.read_store().unwrap();
        assert!(latest.nodes.iter().any(|n| n.id == "custom_keep_me"));
        assert!(!latest.nodes.iter().any(|n| n.id == "px_sub"));

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn measure_nodes_streaming_emits_fast_node_before_slow_node_on_dynamic_port() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener as AsyncTcpListener;

        let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_port = listener.local_addr().unwrap().port();
        assert_ne!(control_port, TEST_API_PORT);

        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let is_slow = req.contains("out-slow") || req.contains("out%2Dslow");
                    if is_slow {
                        tokio::time::sleep(Duration::from_millis(220)).await;
                    }
                    let body = if is_slow {
                        r#"{"delay":220}"#
                    } else {
                        r#"{"delay":15}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 故意把慢节点排在前面，校验快节点必须先触发逐条进度回调
        let nodes = vec![make_node("slow", Some(0)), make_node("fast", Some(1))];
        let mut order = Vec::new();
        measure_nodes_streaming(&nodes, control_port, |id, _, ok, delay, _| {
            assert!(ok);
            order.push((id, delay));
        })
        .await;

        assert_eq!(
            order,
            vec![
                ("fast".to_string(), Some(15)),
                ("slow".to_string(), Some(220))
            ]
        );
    }

    #[tokio::test]
    async fn resolve_region_handles_rebind_guard_local_locale_backfill_and_preset_locale() {
        use crate::dto::{CreateGroupInput, GroupPatch};
        use crate::storage::repository::OpenOptions;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener as AsyncTcpListener;
        use tokio::sync::Notify;

        let root = std::env::temp_dir().join(format!("keeper-geo-r2-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let repo = KeeperRepository::open(&OpenOptions {
            database_file: root.join("keeper.db"),
            backup_directory: None,
            backup_retention: 1,
            app_version: None,
        })
        .unwrap();
        let repo = Arc::new(Mutex::new(repo));

        // 找一对连续空闲端口供节点 A（槽位 0）和节点 B（槽位 1）分别挂载本地代理 Mock
        let (base_port, listener_a, listener_b) = {
            let mut found = None;
            for candidate in 34100u16..34900 {
                if let (Ok(la), Ok(lb)) = (
                    AsyncTcpListener::bind(("127.0.0.1", candidate)).await,
                    AsyncTcpListener::bind(("127.0.0.1", candidate + 1)).await,
                ) {
                    found = Some((candidate, la, lb));
                    break;
                }
            }
            found.expect("consecutive loopback ports")
        };

        let release_a = Arc::new(Notify::new());
        let entered_a = Arc::new(Notify::new());
        let release_a_srv = Arc::clone(&release_a);
        let entered_a_srv = Arc::clone(&entered_a);
        tokio::spawn(async move {
            for idx in 0..2 {
                let Ok((mut sock, _)) = listener_a.accept().await else {
                    break;
                };
                let release = Arc::clone(&release_a_srv);
                let entered = Arc::clone(&entered_a_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    entered.notify_one();
                    release.notified().await;
                    let body = if idx == 0 {
                        r#"{"status":"success","countryCode":"JP","timezone":"Asia/Tokyo","query":"203.0.113.1"}"#
                    } else {
                        r#"{"status":"success","countryCode":"PH","timezone":"Asia/Manila","query":"203.0.113.3"}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener_b.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"status":"success","countryCode":"DE","timezone":"Europe/Berlin","query":"203.0.113.2"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let pm = Arc::new(ProxyManager::new(
            Arc::clone(&repo),
            root.join("data"),
            root.join("cache"),
            root.join("res"),
        ));
        {
            let mut store = pm.read_store().unwrap();
            store.nodes = vec![make_node("px_a", Some(0)), make_node("px_b", Some(1))];
            pm.write_store(&store).unwrap();
        }
        pm.lock_runtime().active_base_port = Some(base_port);

        // 1) R2-2：绑定节点 A 发起在途探测 -> 换绑节点 B -> A 晚于换绑返回不能污染 B 的数据库记录
        let g_rebind = repo
            .lock()
            .unwrap()
            .create_group(&CreateGroupInput {
                name: "换绑组".into(),
                proxy_id: Some("px_a".into()),
                timezone: None,
                locale: None,
            })
            .unwrap();
        let pm_a = Arc::clone(&pm);
        let g_snapshot_a = g_rebind.clone();
        let inflight_a =
            tokio::spawn(async move { pm_a.resolve_region_for_group(&g_snapshot_a).await });
        entered_a.notified().await;

        let g_bound_b = repo
            .lock()
            .unwrap()
            .update_group(
                &g_rebind.id,
                &GroupPatch {
                    name: None,
                    proxy_id: Some(Some("px_b".into())),
                    timezone: None,
                    locale: None,
                },
            )
            .unwrap();
        // 先释放旧请求 A，再执行新节点 B 探测：旧结果须被 WHERE proxy_id = ?4 拦截
        release_a.notify_one();
        let _ = inflight_a.await.unwrap();
        let after_stale = repo
            .lock()
            .unwrap()
            .get_group(&g_rebind.id)
            .unwrap()
            .unwrap();
        assert_eq!(after_stale.timezone, None);
        assert_eq!(after_stale.locale, None);

        let res_b = pm.resolve_region_for_group(&g_bound_b).await;
        assert_eq!(res_b.timezone_id.as_deref(), Some("Europe/Berlin"));
        assert_eq!(res_b.locale.as_deref(), Some("de-DE"));
        let persisted_b = repo
            .lock()
            .unwrap()
            .get_group(&g_rebind.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted_b.timezone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(persisted_b.locale.as_deref(), Some("de-DE"));

        // 2) R2-3：自动分组已有 Asia/Manila 但 locale=NULL -> 无需联网即回填 en-PH 到数据库
        let g_manila = repo
            .lock()
            .unwrap()
            .create_group(&CreateGroupInput {
                name: "马尼拉自动组".into(),
                proxy_id: Some("px_a".into()),
                timezone: None,
                locale: None,
            })
            .unwrap();
        repo.lock()
            .unwrap()
            .save_group_detected_region(&g_manila.id, "px_a", Some("Asia/Manila"), None)
            .unwrap();
        let g_manila_loaded = repo
            .lock()
            .unwrap()
            .get_group(&g_manila.id)
            .unwrap()
            .unwrap();
        assert_eq!(g_manila_loaded.locale, None);
        let res_manila = pm.resolve_region_for_group(&g_manila_loaded).await;
        assert_eq!(res_manila.timezone_id.as_deref(), Some("Asia/Manila"));
        assert_eq!(res_manila.locale.as_deref(), Some("en-PH"));
        let persisted_manila = repo
            .lock()
            .unwrap()
            .get_group(&g_manila.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted_manila.locale.as_deref(), Some("en-PH"));

        // 3) R2-4 & R3-1：用户仅填 locale=en-GB、timezone 留空 + 菲律宾节点（Asia/Manila 有本地映射 en-PH）
        // 首次探测、落库值、重新从 SQLite 读取后二次解析三者必须一致为 Asia/Manila + en-GB
        let g_locale_only = repo
            .lock()
            .unwrap()
            .create_group(&CreateGroupInput {
                name: "仅指定语言组".into(),
                proxy_id: Some("px_a".into()),
                timezone: None,
                locale: Some("en-GB".into()),
            })
            .unwrap();
        pm.geo_cache.clear();
        release_a.notify_one();
        let res_locale = pm.resolve_region_for_group(&g_locale_only).await;
        assert_eq!(res_locale.timezone_id.as_deref(), Some("Asia/Manila"));
        assert_eq!(res_locale.locale.as_deref(), Some("en-GB"));
        let persisted_locale = repo
            .lock()
            .unwrap()
            .get_group(&g_locale_only.id)
            .unwrap()
            .unwrap();
        assert_eq!(persisted_locale.timezone.as_deref(), Some("Asia/Manila"));
        assert_eq!(persisted_locale.locale.as_deref(), Some("en-GB"));

        // 从 SQLite 重新读取后再次解析，绝不能用本地时区映射 en-PH 覆盖用户保存的 en-GB
        let res_locale_second = pm.resolve_region_for_group(&persisted_locale).await;
        assert_eq!(
            res_locale_second.timezone_id.as_deref(),
            Some("Asia/Manila")
        );
        assert_eq!(res_locale_second.locale.as_deref(), Some("en-GB"));

        let _ = fs::remove_dir_all(&root);
    }
}
