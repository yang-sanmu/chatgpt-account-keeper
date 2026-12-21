// A real loopback SSH session. The server implements only the test protocol and
// never executes the received command or payload.
use super::*;
use russh::{server, Channel, ChannelId};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Mock(Arc<AtomicUsize>, Option<&'static str>);
impl server::Handler for Mock {
    type Error = russh::Error;
    async fn auth_password(&mut self, user: &str, pw: &str) -> Result<server::Auth, Self::Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!((user, pw), ("root", "once-only"));
        Ok(server::Auth::Accept)
    }
    async fn auth_publickey(
        &mut self,
        user: &str,
        _: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth, Self::Error> {
        assert_eq!(user, "root");
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(server::Auth::Accept)
    }
    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data);
        assert!(!cmd.contains("once-only"));
        assert!(!cmd.contains("test-body"));
        session.channel_success(channel)?;
        session.data(channel, b"@@READY\n".to_vec())?;
        Ok(())
    }
    async fn data(
        &mut self,
        _: ChannelId,
        data: &[u8],
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        assert_eq!(data, b"test-body");
        Ok(())
    }
    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if let Some(reason) = self.1 {
            session.extended_data(channel, 1, reason.as_bytes())?;
            session.exit_status_request(channel, 78)?;
        } else {
            session.data(channel, b"normal once-".to_vec())?;
            session.data(channel, b"only\n".to_vec())?;
            session.exit_status_request(channel, 0)?;
        }
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }
}
async fn execute_test(core: Arc<KeeperCore>, node: VpsNode) -> Result<String, CoreError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    core.clone().operations().try_spawn_tracked(
        "vps-diagnose",
        OperationDeclareOptions::default(),
        move |op| async move {
            let run = Run {
                core,
                node,
                input: VpsStart::default(),
                op,
                cancel: CancellationToken::new(),
                log: Mutex::new(String::new()),
            };
            let route = Route {
                ip: std::net::Ipv4Addr::LOCALHOST,
                proxy: None,
                interface: None,
            };
            let s = VpsSecret {
                password: Some("once-only".into()),
                ..Default::default()
            };
            let result = ssh::run_script(&run, &route, &s, "test-body", None, None)
                .await
                .map(|_| run.log.lock().unwrap().clone());
            let _ = tx.send(result);
            Ok(TrackedOutcome::succeeded(None))
        },
    )?;
    timeout(Duration::from_secs(10), rx).await.unwrap().unwrap()
}
#[tokio::test]
async fn trust_precedes_authentication_and_changed_keys_block_reuse() {
    let root = std::env::temp_dir().join(format!("keeper-ssh-{}", uuid::Uuid::new_v4()));
    let paths = crate::paths::AppPaths::from_roots(
        root.join("config"),
        root.join("data"),
        root.join("cache"),
        root.join("state"),
        true,
        None,
    );
    let core = Arc::new(KeeperCore::open(&paths, None).unwrap());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let node = core
        .vps_save(VpsSave {
            config: VpsConfig {
                tag: "ssh".into(),
                host: "203.0.113.10".into(),
                ssh_port: port,
                ssh_user: "root".into(),
                ssh_auth_type: "password".into(),
                vless_port: 12345,
                hy2_port: 443,
                sni_domain: "example.com".into(),
                ..Default::default()
            },
            secret: None,
        })
        .unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let server = tokio::spawn(async move {
        let error = "环境检查失败，Debian 13 缺少命令 flock\n";
        for (seed, reason) in [(1, None), (1, None), (1, None), (1, Some(error)), (2, None)] {
            let key = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[seed; 32]);
            let cfg = server::Config {
                keys: vec![russh::keys::PrivateKey::from(key)],
                auth_rejection_time_initial: Some(Duration::ZERO),
                ..Default::default()
            };
            let (socket, _) = listener.accept().await.unwrap();
            if let Ok(running) =
                server::run_stream(Arc::new(cfg), socket, Mock(count.clone(), reason)).await
            {
                let _ = running.await;
            }
        }
    });
    assert_eq!(
        execute_test(core.clone(), node.clone())
            .await
            .unwrap_err()
            .code,
        codes::VPS_HOST_KEY_UNTRUSTED
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
    let nonce = core.vps.pending.lock().unwrap()[&node.id].0.nonce.clone();
    core.vps_trust(node.id.clone(), nonce, false).unwrap();
    assert_eq!(
        execute_test(core.clone(), node.clone()).await.unwrap(),
        "normal [REDACTED]\n"
    );
    let mut file_node = node.clone();
    let key = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[3; 32]);
    let mut pem = Vec::new();
    russh::keys::encode_pkcs8_pem(&russh::keys::PrivateKey::from(key), &mut pem).unwrap();
    let path = root.join("test key.pem");
    std::fs::write(&path, pem).unwrap();
    file_node.config.ssh_auth_type = "key_file".into();
    file_node.config.ssh_key_path = Some(path.to_string_lossy().into_owned());
    execute_test(core.clone(), file_node).await.unwrap();
    let error = execute_test(core.clone(), node.clone()).await.unwrap_err();
    assert_eq!(error.code, codes::VPS_UNSUPPORTED_OS);
    assert_eq!(error.message, "环境检查失败，Debian 13 缺少命令 flock");
    assert_eq!(
        execute_test(core.clone(), node).await.unwrap_err().code,
        codes::VPS_HOST_KEY_MISMATCH
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    server.await.unwrap();
    core.shutdown().unwrap();
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}
