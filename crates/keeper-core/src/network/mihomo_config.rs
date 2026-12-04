//! `mihomo` 运行配置构造、端口占用探测与逐端口/配置就绪等待。
//!
//! 对齐 `src/network/mihomoConfig.js`、`src/network/mihomoReadiness.js` 与 `src/proxyManager.js` 端口探测。

use std::net::{SocketAddr, TcpListener};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::net::TcpStream;
use url::Url;

use crate::error::CoreError;
use crate::network::connection_mode::{system_raw, NetworkConfig, NetworkMode, SystemProxyInfo};
use crate::network::host_network::is_loopback_host;

pub const DOH_IP_SERVERS: &[&str] = &[
    "https://223.5.5.5/dns-query",
    "https://1.12.12.12/dns-query",
    "https://1.1.1.1/dns-query",
];

pub const DOT_IP_SERVERS: &[&str] = &["tls://223.5.5.5:853", "tls://1.12.12.12:853"];

pub const PLAIN_FALLBACK_DNS: &[&str] = &["223.5.5.5", "1.1.1.1"];

/// 拒绝将系统代理入口指向本工具自身监听口或控制口，防止循环转发。
pub fn assert_no_system_proxy_loop(
    config: &NetworkConfig,
    system_proxy: Option<&SystemProxyInfo>,
    occupied_local_ports: &[u16],
) -> Result<(), CoreError> {
    if config.mode != NetworkMode::System {
        return Ok(());
    }
    let Some(server) = system_proxy.and_then(|s| s.server.as_deref()) else {
        return Ok(());
    };
    let Ok(url) = Url::parse(server) else {
        return Ok(());
    };
    let host = url.host_str().unwrap_or("");
    let port = url.port().unwrap_or(match url.scheme() {
        "https" => 443,
        "http" => 80,
        _ => 1080,
    });
    if is_loopback_host(host) && occupied_local_ports.contains(&port) {
        return Err(CoreError::validation(
            "系统代理入口不能指向本工具的代理或控制端口，否则会产生循环转发",
        ));
    }
    Ok(())
}

pub fn build_mihomo_dns_config(direct_tag: Option<&str>, bypass_port53: bool) -> Value {
    let tag = |list: &[&str]| -> Vec<String> {
        list.iter()
            .map(|item| match direct_tag {
                Some(t) => format!("{item}#{t}"),
                None => (*item).to_string(),
            })
            .collect()
    };
    let doh = tag(DOH_IP_SERVERS);
    let dot = tag(DOT_IP_SERVERS);
    let plain = if bypass_port53 {
        Vec::new()
    } else {
        tag(PLAIN_FALLBACK_DNS)
    };

    let mut doh_plain = doh.clone();
    doh_plain.extend(plain.iter().cloned());

    let mut nameserver = doh;
    nameserver.extend(dot);
    nameserver.extend(plain);

    json!({
        "enable": true,
        "ipv6": false,
        "enhanced-mode": "redir-host",
        "default-nameserver": doh_plain,
        "proxy-server-nameserver": doh_plain,
        "direct-nameserver": doh_plain,
        "nameserver": nameserver,
    })
}

pub struct RuntimeConfigParams<'a> {
    pub control_port: u16,
    pub adapters: Vec<Value>,
    pub listeners: Option<Vec<Value>>,
    pub rules: Vec<String>,
    pub mode: NetworkMode,
    pub effective_outbound_interface: Option<&'a str>,
    pub mixed_direct_adapter: bool,
    pub tun_conflict_detected: bool,
}

/// 主边车、辅助测速/查询边车、直出旁路边车与系统桥接边车共用的 `mihomo` 运行配置构造器。
pub fn build_mihomo_runtime_config(params: RuntimeConfigParams<'_>) -> Value {
    let use_top_level_nic =
        params.mode != NetworkMode::System && params.effective_outbound_interface.is_some();
    let use_mixed_direct_tag = params.mode == NetworkMode::System
        && params.effective_outbound_interface.is_some()
        && params.mixed_direct_adapter;
    let bypass_port53 = use_top_level_nic || use_mixed_direct_tag || params.tun_conflict_detected;

    let mut map = Map::new();
    map.insert("mixed-port".into(), json!(0));
    map.insert("allow-lan".into(), json!(false));
    map.insert("mode".into(), json!("rule"));
    map.insert("log-level".into(), json!("warning"));
    map.insert("ipv6".into(), json!(false));
    if use_top_level_nic {
        if let Some(nic) = params.effective_outbound_interface {
            map.insert("interface-name".into(), Value::String(nic.to_string()));
        }
    }
    map.insert(
        "external-controller".into(),
        Value::String(format!("127.0.0.1:{}", params.control_port)),
    );
    map.insert("unified-delay".into(), json!(true));
    map.insert(
        "dns".into(),
        build_mihomo_dns_config(
            use_mixed_direct_tag.then_some("network-direct"),
            bypass_port53,
        ),
    );
    map.insert("proxies".into(), Value::Array(params.adapters));
    if let Some(listeners) = params.listeners {
        map.insert("listeners".into(), Value::Array(listeners));
    }
    map.insert("rules".into(), json!(params.rules));
    Value::Object(map)
}

pub fn build_direct_bypass_config(
    control_port: u16,
    listener_port: u16,
    outbound_interface: &str,
) -> Result<Value, CoreError> {
    if outbound_interface.trim().is_empty() {
        return Err(CoreError::validation("直出旁路边车需要指定物理网卡"));
    }
    Ok(build_mihomo_runtime_config(RuntimeConfigParams {
        control_port,
        adapters: vec![json!({
            "name": "network-direct",
            "type": "direct",
            "interface-name": outbound_interface,
        })],
        listeners: Some(vec![json!({
            "name": "in-direct",
            "type": "http",
            "listen": "127.0.0.1",
            "port": listener_port,
            "proxy": "network-direct",
        })]),
        rules: vec!["MATCH,network-direct".into()],
        mode: NetworkMode::Direct,
        effective_outbound_interface: Some(outbound_interface),
        mixed_direct_adapter: false,
        tun_conflict_detected: true,
    }))
}

pub fn build_system_bridge_config(
    control_port: u16,
    listener_port: u16,
    system_proxy_server: &str,
    tun_conflict_detected: bool,
) -> Result<Value, CoreError> {
    let upstream = system_raw(system_proxy_server)?;
    let upstream_name = upstream["name"]
        .as_str()
        .unwrap_or("network-system")
        .to_string();
    Ok(build_mihomo_runtime_config(RuntimeConfigParams {
        control_port,
        adapters: vec![upstream],
        listeners: Some(vec![json!({
            "name": "in-system-bridge",
            "type": "http",
            "listen": "127.0.0.1",
            "port": listener_port,
            "proxy": upstream_name,
        })]),
        rules: vec!["MATCH,REJECT".into()],
        mode: NetworkMode::System,
        effective_outbound_interface: None,
        mixed_direct_adapter: false,
        tun_conflict_detected,
    }))
}

// -----------------------------------------------------------------------------
// 端口占用探测、临时端口预留与逐端口就绪等待
// -----------------------------------------------------------------------------

/// 检查 `127.0.0.1:port` 是否空闲（Windows 上通过 `SO_EXCLUSIVEADDRUSE` 语义避免 `SO_REUSEADDR` 误判）。
pub fn is_port_available(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        if is_windows_tcp_listener_port_in_use(port) {
            return false;
        }
    }
    TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).is_ok()
}

#[cfg(windows)]
fn is_windows_tcp_listener_port_in_use(target_port: u16) -> bool {
    use std::ffi::c_void;
    use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows::Win32::Networking::WinSock::AF_INET;

    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    let any_addr = 0u32;
    let mut size = 0u32;
    let first = unsafe {
        GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER.0 || size < 4 {
        return false;
    }
    let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
    let second = unsafe {
        GetExtendedTcpTable(
            Some(buffer.as_mut_ptr() as *mut c_void),
            &mut size,
            false,
            AF_INET.0 as u32,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if second != 0 {
        return false;
    }
    let count = buffer[0] as usize;
    for i in 0..count {
        let base = 1 + i * 6;
        if base + 5 >= buffer.len() {
            break;
        }
        let local_addr = buffer[base + 1];
        let local_port = u16::from_be((buffer[base + 2] & 0xFFFF) as u16);
        if local_port == target_port && (local_addr == loopback || local_addr == any_addr) {
            return true;
        }
    }
    false
}

pub fn find_occupied_ports(ports: &[u16]) -> Vec<u16> {
    ports
        .iter()
        .copied()
        .filter(|&port| !is_port_available(port))
        .collect()
}

/// 申请 `count` 个互不冲突的本机空闲回环端口。
pub fn reserve_loopback_ports(count: usize) -> Result<Vec<u16>, CoreError> {
    let mut listeners = Vec::with_capacity(count);
    let mut ports = Vec::with_capacity(count);
    for _ in 0..count {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map_err(|e| CoreError::internal(format!("分配本机临时端口失败：{e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| CoreError::internal(format!("读取本机临时端口失败：{e}")))?
            .port();
        ports.push(port);
        listeners.push(listener);
    }
    drop(listeners);
    Ok(ports)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortsReadyOutcome {
    pub ok: bool,
    pub port: Option<u16>,
    pub stopped: bool,
    pub timed_out: bool,
}

/// 逐一等待列表中的**每一个**入站端口可连接；若 `should_stop()` 返回 `true`（例如子进程已早退），
/// 立刻失败返回，绝不将第三方程序占用的同号端口误判为就绪。
pub async fn wait_all_ports_ready<F>(
    ports: &[u16],
    timeout: Duration,
    mut should_stop: F,
) -> PortsReadyOutcome
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    for &port in ports {
        if should_stop() {
            return PortsReadyOutcome {
                ok: false,
                port: Some(port),
                stopped: true,
                timed_out: false,
            };
        }
        let now = Instant::now();
        if now >= deadline {
            return PortsReadyOutcome {
                ok: false,
                port: Some(port),
                stopped: false,
                timed_out: true,
            };
        }
        let remaining = deadline - now;
        if !wait_single_port(port, remaining, &mut should_stop).await {
            let stopped = should_stop();
            return PortsReadyOutcome {
                ok: false,
                port: Some(port),
                stopped,
                timed_out: !stopped,
            };
        }
    }
    PortsReadyOutcome {
        ok: true,
        port: None,
        stopped: false,
        timed_out: false,
    }
}

async fn wait_single_port<F>(port: u16, timeout: Duration, should_stop: &mut F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    loop {
        if should_stop() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(Duration::from_millis(500));
        match tokio::time::timeout(step, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                drop(stream);
                if should_stop() {
                    return false;
                }
                return true;
            }
            _ => {
                if should_stop() || Instant::now() >= deadline {
                    return false;
                }
                let sleep_for = (deadline - Instant::now()).min(Duration::from_millis(120));
                tokio::time::sleep(sleep_for).await;
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigAppliedOutcome {
    pub ok: bool,
    pub status: Option<u16>,
    pub stopped: bool,
    pub timed_out: bool,
}

/// 向 `mihomo` 控制口发送 `PUT /configs` 并等待返回 `204`，确保隧道进入 `Running` 状态。
pub async fn wait_mihomo_config_applied<F>(
    control_port: u16,
    config_yaml: &str,
    timeout: Duration,
    mut should_stop: F,
) -> ConfigAppliedOutcome
where
    F: FnMut() -> bool,
{
    let client = match reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            return ConfigAppliedOutcome {
                ok: false,
                status: None,
                stopped: false,
                timed_out: false,
            };
        }
    };

    let url = format!("http://127.0.0.1:{control_port}/configs");
    let body = json!({ "payload": config_yaml });
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if should_stop() {
            return ConfigAppliedOutcome {
                ok: false,
                status: None,
                stopped: true,
                timed_out: false,
            };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let step_timeout = remaining.min(Duration::from_secs(2));
        let resp = tokio::time::timeout(step_timeout, client.put(&url).json(&body).send()).await;
        if should_stop() {
            return ConfigAppliedOutcome {
                ok: false,
                status: None,
                stopped: true,
                timed_out: false,
            };
        }
        if let Ok(Ok(res)) = resp {
            let status = res.status().as_u16();
            if status == 204 {
                return ConfigAppliedOutcome {
                    ok: true,
                    status: Some(204),
                    stopped: false,
                    timed_out: false,
                };
            }
            if status != 503 {
                return ConfigAppliedOutcome {
                    ok: false,
                    status: Some(status),
                    stopped: false,
                    timed_out: false,
                };
            }
        }
        let sleep_for = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        if sleep_for.is_zero() {
            break;
        }
        tokio::time::sleep(sleep_for).await;
    }

    ConfigAppliedOutcome {
        ok: false,
        status: None,
        stopped: false,
        timed_out: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener as AsyncTcpListener;

    #[tokio::test]
    async fn wait_all_ports_ready_waits_for_last_port_and_aborts_when_stopped() {
        let ports = reserve_loopback_ports(3).unwrap();
        let l0 = AsyncTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], ports[0])))
            .await
            .unwrap();
        let p1 = ports[1];
        let p2 = ports[2];
        let h1 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _l = AsyncTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], p1)))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let h2 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(260)).await;
            let _l = AsyncTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], p2)))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let started = Instant::now();
        let ready = wait_all_ports_ready(&ports, Duration::from_secs(4), || false).await;
        assert!(ready.ok, "{ready:?}");
        assert!(started.elapsed() >= Duration::from_millis(220));
        h1.abort();
        h2.abort();

        // 进程已退出时必须立即放弃，不把别人占的端口判成自己就绪
        let stopped = wait_all_ports_ready(&[ports[0]], Duration::from_secs(2), || true).await;
        assert!(!stopped.ok);
        assert!(stopped.stopped);
        drop(l0);

        // 未监听端口应准确报告具体端口号
        let unused = reserve_loopback_ports(1).unwrap();
        let missing = wait_all_ports_ready(&unused, Duration::from_millis(300), || false).await;
        assert!(!missing.ok);
        assert_eq!(missing.port, Some(unused[0]));
    }

    #[tokio::test]
    async fn wait_mihomo_config_applied_retries_503_until_204() {
        let listener = AsyncTcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = if attempt == 0 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let outcome =
            wait_mihomo_config_applied(port, "mode: rule\n", Duration::from_secs(3), || false)
                .await;
        assert!(outcome.ok);
        assert_eq!(outcome.status, Some(204));
        server.abort();
    }
}
