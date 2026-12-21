use crate::{
    error::{codes, CoreError},
    network::{host_network::is_fake_ip_address, ProxyManager},
};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::Ipv4Addr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{lookup_host, TcpStream},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

pub fn unavailable() -> CoreError {
    CoreError::new(
        codes::VPS_DIRECT_BYPASS_UNAVAILABLE,
        "无法确认物理网卡或解析到 Fake-IP，请检查网络配置或使用公网 IPv4",
        true,
    )
}
pub fn timed_out() -> CoreError {
    CoreError::new(codes::TIMEOUT, "连接或读取超时，请检查安全组与防火墙", true)
}
fn io_error(e: io::Error) -> CoreError {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => {
            CoreError::new(codes::VPS_CONNECTION_REFUSED, "端口拒绝连接", true)
        }
        io::ErrorKind::TimedOut => timed_out(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof => {
            CoreError::new(codes::VPS_TCP_TLS_RST, "连接重置或提前关闭", true)
        }
        _ => CoreError::proxy_unavailable(format!("网络连接失败：{e}")),
    }
}
pub fn public_ip(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && !matches!(
            ip.octets(),
            [0 | 240..=255, ..] | [100, 64..=127, ..] | [198, 18 | 19, ..]
        )
}
pub async fn resolve(host: &str) -> Result<Ipv4Addr, CoreError> {
    let addresses = timeout(Duration::from_secs(6), lookup_host((host, 0)))
        .await
        .map_err(|_| timed_out())?
        .map_err(io_error)?;
    let mut first = None;
    for addr in addresses {
        if let std::net::IpAddr::V4(ip) = addr.ip() {
            if is_fake_ip_address(&ip.to_string()) || !public_ip(ip) {
                return Err(unavailable());
            }
            first.get_or_insert(ip);
        }
    }
    first.ok_or_else(unavailable)
}

pub struct Route {
    pub ip: Ipv4Addr,
    pub interface: Option<String>,
    pub proxy: Option<String>,
}
impl Route {
    pub async fn direct(
        pm: &ProxyManager,
        host: &str,
        cancel: &CancellationToken,
    ) -> Result<Self, CoreError> {
        let env = pm.get_network_config_fresh(true).await?.environment;
        let ip = resolve(host).await?;
        if env.tun_conflict.detected || env.effective_outbound_interface.is_some() {
            let nic = env.effective_outbound_interface.ok_or_else(unavailable)?;
            if env.outbound_interface_warning.is_some()
                || !env.interfaces.iter().any(|a| {
                    a.name.eq_ignore_ascii_case(&nic) && a.status == "up" && a.ipv4.is_some()
                })
            {
                return Err(unavailable());
            }
            let (url, actual) = pm
                .ensure_direct_bypass_proxy(Some(cancel))
                .await?
                .ok_or_else(unavailable)?;
            if actual != nic {
                return Err(unavailable());
            }
            Ok(Self {
                ip,
                interface: Some(nic),
                proxy: Some(url),
            })
        } else {
            if env.interfaces.is_empty() {
                return Err(unavailable());
            }
            Ok(Self {
                ip,
                interface: None,
                proxy: None,
            })
        }
    }

    pub async fn connect(&self, port: u16) -> Result<TcpStream, CoreError> {
        let Some(proxy) = &self.proxy else {
            return TcpStream::connect((self.ip, port)).await.map_err(io_error);
        };
        let endpoint = url::Url::parse(proxy).map_err(|_| unavailable())?;
        if endpoint.scheme() != "http" {
            return Err(CoreError::validation("SSH 中转需要 HTTP CONNECT 代理"));
        }
        let mut stream = TcpStream::connect((
            endpoint.host_str().ok_or_else(unavailable)?,
            endpoint.port_or_known_default().ok_or_else(unavailable)?,
        ))
        .await
        .map_err(io_error)?;
        let target = format!("{}:{port}", self.ip);
        stream
            .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
            .await
            .map_err(io_error)?;
        // Don't buffer beyond the header. The SSH identification can arrive in the same packet.
        let status = line(&mut stream, 512).await?;
        if !status.starts_with("HTTP/1.") || status.split_whitespace().nth(1) != Some("200") {
            return Err(unavailable());
        }
        for _ in 0..64 {
            if line(&mut stream, 2048).await?.is_empty() {
                return Ok(stream);
            }
        }
        Err(unavailable())
    }

    pub async fn banner(&self, port: u16) -> Result<u32, CoreError> {
        let start = Instant::now();
        timeout(Duration::from_secs(4), async {
            let mut stream = self.connect(port).await?;
            for _ in 0..16 {
                let s = line(&mut stream, 255).await?;
                if s.starts_with("SSH-2.0-") && s.len() > 8 {
                    return Ok(start.elapsed().as_millis() as u32);
                }
                if s.starts_with("SSH-") || s.starts_with("HTTP/") {
                    break;
                }
            }
            Err(CoreError::new(
                codes::VPS_INVALID_BANNER,
                "未收到 SSH-2.0 标识",
                false,
            ))
        })
        .await
        .map_err(|_| timed_out())?
    }

    pub async fn https(&self, port: u16, sni: &str, pin: Option<&str>) -> Result<u16, CoreError> {
        timeout(Duration::from_secs(10), async {
            let tcp = self.connect(port).await?;
            let builder = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| CoreError::internal("TLS 1.3 不可用"))?;
            let cfg = if let Some(hash) = pin {
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(TestPin(hash.to_owned())))
                    .with_no_client_auth()
            } else {
                builder
                    .with_root_certificates(RootCertStore::from_iter(
                        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                    ))
                    .with_no_client_auth()
            };
            let name = ServerName::try_from(sni.to_owned())
                .map_err(|_| CoreError::validation("SNI 无效"))?;
            let mut tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
                .connect(name, tcp)
                .await
                .map_err(|e| {
                    if pin.is_some() && e.to_string().contains("keeper-pin-mismatch") {
                        CoreError::new(codes::VPS_CERT_MISMATCH, "临时证书指纹不匹配", false)
                    } else {
                        io_error(e)
                    }
                })?;
            let (version, host) = if pin.is_some() {
                ("1.0", "test")
            } else {
                ("1.1", sni)
            };
            tls.write_all(
                format!("GET / HTTP/{version}\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .map_err(io_error)?;
            let response = line(&mut tls, 2048).await?;
            let status = response
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            if !response.starts_with("HTTP/1.")
                || !(200..500).contains(&status)
                || (pin.is_some() && status != 200)
            {
                return Err(CoreError::proxy_unavailable(format!(
                    "TLS 握手成功，HTTP 响应异常 ({status})"
                )));
            }
            Ok(status)
        })
        .await
        .map_err(|_| timed_out())?
    }
}
async fn line(s: &mut (impl AsyncRead + Unpin), max: usize) -> Result<String, CoreError> {
    let mut data = Vec::new();
    for _ in 0..max {
        let b = s.read_u8().await.map_err(io_error)?;
        if b == b'\n' {
            return Ok(String::from_utf8_lossy(&data)
                .trim_end_matches('\r')
                .to_string());
        }
        data.push(b);
    }
    Err(CoreError::validation("响应行过长"))
}

// Used only for a short-lived certificate whose digest was fetched over trusted SSH.
#[derive(Debug)]
struct TestPin(String);
impl ServerCertVerifier for TestPin {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if hex::encode(Sha256::digest(cert.as_ref())) != self.0 {
            return Err(rustls::Error::General("keeper-pin-mismatch".into()));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        s: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            s,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    fn local() -> Route {
        Route {
            ip: Ipv4Addr::LOCALHOST,
            interface: None,
            proxy: None,
        }
    }
    #[tokio::test]
    async fn optimistic_connect_is_not_success() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = Route {
            proxy: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..local()
        };
        tokio::spawn(async move {
            for suffix in ["", "SSH-2.0-OpenSSH_9.9\r\n"] {
                let (mut tcp, _) = listener.accept().await.unwrap();
                while !line(&mut tcp, 512).await.unwrap().is_empty() {}
                tcp.write_all(format!("HTTP/1.1 200 OK\r\n\r\n{suffix}").as_bytes())
                    .await
                    .unwrap();
            }
        });
        assert!(route.banner(22).await.is_err());
        route.banner(22).await.unwrap();
    }
    #[tokio::test]
    async fn pinned_get_and_wrong_pin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let key = rcgen::generate_simple_self_signed(vec!["test.example".into()]).unwrap();
        let cert = key.cert.der().clone();
        let hash = hex::encode(Sha256::digest(&cert));
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()).into(),
        )
        .unwrap();
        let task = tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
            let mut stream = acceptor
                .accept(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            assert_eq!(line(&mut stream, 64).await.unwrap(), "GET / HTTP/1.0");
            stream.write_all(b"HTTP/1.0 200 ok\r\n\r\n").await.unwrap();
            assert!(acceptor
                .accept(listener.accept().await.unwrap().0)
                .await
                .is_err());
        });
        assert_eq!(
            local()
                .https(port, "test.example", Some(&hash))
                .await
                .unwrap(),
            200
        );
        assert_eq!(
            local()
                .https(port, "test.example", Some("bad"))
                .await
                .unwrap_err()
                .code,
            codes::VPS_CERT_MISMATCH
        );
        task.await.unwrap();
    }
    #[test]
    fn reject_local_and_classify_transport() {
        for s in ["198.19.0.1", "127.0.0.1", "169.254.169.254", "10.0.0.1"] {
            assert!(!public_ip(s.parse().unwrap()))
        }
        for (kind, code) in [
            (io::ErrorKind::ConnectionReset, codes::VPS_TCP_TLS_RST),
            (
                io::ErrorKind::ConnectionRefused,
                codes::VPS_CONNECTION_REFUSED,
            ),
            (io::ErrorKind::TimedOut, codes::TIMEOUT),
        ] {
            assert_eq!(io_error(kind.into()).code, code)
        }
    }
}
