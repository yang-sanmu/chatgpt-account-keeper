use super::*;
use crate::{
    network::ProxyManager,
    storage::{
        repository::{KeeperRepository, OpenOptions},
        sealing::{clear_database_secrets_in_conn, MasterKey, SealingBox},
    },
};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
fn new_config(tag: &str, host: &str) -> VpsConfig {
    VpsConfig {
        tag: tag.into(),
        host: host.into(),
        ssh_user: "root".into(),
        ssh_auth_type: "password".into(),
        ssh_port: 22,
        vless_port: 56702,
        hy2_port: 443,
        sni_domain: "example.com".into(),
        ..Default::default()
    }
}
fn keys() -> model::Deployment {
    model::Deployment {
        uuid: Uuid::new_v4().to_string(),
        private_key: "B".repeat(42) + "A",
        public_key: "A".repeat(43),
        short_id: "01234567".into(),
        cert_fingerprint: "ab".repeat(32),
        hy2_pass: "testing-password".into(),
        cert_b64: STANDARD.encode("-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----"),
        key_b64: STANDARD.encode("-----BEGIN PRIVATE KEY-----\nTEST\n-----END PRIVATE KEY-----"),
        sing_box_version: "1.13".into(),
    }
}
#[test]
fn saving_sudo_or_changing_vpn_ports_keeps_the_same_ssh_login() {
    let dir = std::env::temp_dir().join(format!("keeper-vps-ssh-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let repo = KeeperRepository::open(&OpenOptions {
        database_file: dir.join("keeper.db"),
        backup_directory: None,
        backup_retention: 1,
        app_version: None,
    })
    .unwrap();
    let seal = SealingBox::from_master_key(&MasterKey::generate());
    let save = |config, secret| repo.vps_save(&seal, VpsSave { config, secret }).unwrap();
    let mut config = new_config("test", "203.0.113.10");
    config.ssh_user = "ubuntu".into();
    config.save_ssh_secret = true;
    let node = save(
        config,
        Some(VpsSecret {
            password: Some("login".into()),
            ..Default::default()
        }),
    );
    let mut config = node.config;
    save(
        config.clone(),
        Some(VpsSecret {
            sudo_password: Some("admin".into()),
            ..Default::default()
        }),
    );
    let get = || repo.vps_ssh(&node.id, &seal).unwrap();
    assert_eq!(get().password.as_deref(), Some("login"));
    assert_eq!(get().sudo_password.as_deref(), Some("admin"));
    config.vless_port += 1;
    save(config.clone(), None);
    assert_eq!(get().password.as_deref(), Some("login"));
    config.host = "203.0.113.11".into();
    save(config, None);
    assert!(get().password.is_none());
    assert!(get().sudo_password.is_none());
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn encrypted_storage_restart_and_atomic_takeover() {
    let dir = std::env::temp_dir().join(format!("keeper-vps-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut repo = KeeperRepository::open(&OpenOptions {
        database_file: dir.join("keeper.db"),
        backup_directory: None,
        backup_retention: 1,
        app_version: None,
    })
    .unwrap();
    let seal = SealingBox::from_master_key(&MasterKey::generate());
    let secret = VpsSecret {
        password: Some("only-in-memory".into()),
        ..Default::default()
    };
    let old = repo
        .vps_save(
            &seal,
            VpsSave {
                config: new_config("old", "203.0.113.10"),
                secret: Some(secret.clone()),
            },
        )
        .unwrap();
    assert!(repo.vps_ssh(&old.id, &seal).unwrap().password.is_none());
    let mut config = old.config.clone();
    config.save_ssh_secret = true;
    let old = repo
        .vps_save(
            &seal,
            VpsSave {
                config,
                secret: Some(secret),
            },
        )
        .unwrap();
    assert_eq!(
        repo.vps_ssh(&old.id, &seal).unwrap().password.as_deref(),
        Some("only-in-memory")
    );
    assert!(!serde_json::to_string(&old)
        .unwrap()
        .contains("only-in-memory"));
    repo.connection()
        .execute("UPDATE vps_nodes SET deploy_status='deploying'", [])
        .unwrap();
    repo.vps_recover().unwrap();
    assert_eq!(repo.vps_node(&old.id).unwrap().deploy_status, "interrupted");
    let d = keys();
    repo.vps_deployed(&old.id, &seal, &d, &old.config.host)
        .unwrap();
    let encrypted: String = repo
        .connection()
        .query_row("SELECT sealed_deploy_secrets FROM vps_nodes", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(!encrypted.contains(&d.hy2_pass));
    let mut config = new_config("new", "203.0.113.11");
    config.clone_source_id = Some(old.id.clone());
    let mut new = repo
        .vps_save(
            &seal,
            VpsSave {
                config,
                secret: None,
            },
        )
        .unwrap();
    repo.vps_deployed(&new.id, &seal, &d, &new.config.host)
        .unwrap();
    repo.connection()
        .execute("UPDATE vps_nodes SET verify_status='passed'", [])
        .unwrap();
    new = repo.vps_node(&new.id).unwrap();
    let db = Arc::new(Mutex::new(repo));
    let pm = ProxyManager::new(db.clone(), dir.clone(), dir.clone(), dir.clone());
    let cancel = CancellationToken::new();
    let mut req = VpsImport {
        id: old.id.clone(),
        vless: true,
        hy2: true,
        replace_source: false,
    };
    pm.import_vps(&old, &req, artifacts::clients(&old.config, &d), &cancel)
        .await
        .unwrap();
    let first = db.lock().unwrap().vps_node(&old.id).unwrap();
    let before = db.lock().unwrap().read_proxy_store().unwrap().nodes;
    assert_eq!(before.len(), 2);
    assert!(before.iter().all(|n| n.direct_outbound));
    // An unchanged import must not require a running sidecar or drop active connections.
    db.lock()
        .unwrap()
        .connection()
        .execute(
            "INSERT INTO groups(id,sort_order,name,proxy_id) VALUES ('bound',0,'bound',?1)",
            [&first.vless_id],
        )
        .unwrap();
    pm.import_vps(&first, &req, artifacts::clients(&first.config, &d), &cancel)
        .await
        .unwrap();
    assert!(!dir.join("mihomo/config.yaml").exists());
    // When a packaged core is available, exercise the actual listener through the switch.
    let bound_port = if let Ok(path) = std::env::var("KEEPER_TEST_MIHOMO") {
        db.lock()
            .unwrap()
            .connection()
            .execute(
                "UPDATE proxy_settings SET mihomo_path=?1 WHERE singleton_id=1",
                [path],
            )
            .unwrap();
        assert!(pm.ensure_running().await.unwrap().running);
        Some(pm.get_state().unwrap().nodes[0].local_port.unwrap())
    } else {
        db.lock()
            .unwrap()
            .connection()
            .execute("DELETE FROM groups WHERE id='bound'", [])
            .unwrap();
        None
    };
    req.id.clone_from(&new.id);
    req.replace_source = true;
    db.lock().unwrap().connection().execute_batch("CREATE TRIGGER stop_transfer BEFORE UPDATE OF imported_vless_node_id ON vps_nodes WHEN OLD.tag='new' BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    assert!(pm
        .import_vps(&new, &req, artifacts::clients(&new.config, &d), &cancel)
        .await
        .is_err());
    assert_eq!(db.lock().unwrap().read_proxy_store().unwrap().nodes, before);
    if let Some(port) = bound_port {
        assert_eq!(pm.ensure_running().await.unwrap().reused, Some(true));
        assert_eq!(pm.get_state().unwrap().nodes[0].local_port, Some(port));
        assert!(std::fs::read_to_string(dir.join("mihomo/config.yaml"))
            .unwrap()
            .contains(&old.config.host));
    }
    assert_eq!(
        db.lock().unwrap().vps_node(&old.id).unwrap().vless_id,
        first.vless_id
    );
    db.lock()
        .unwrap()
        .connection()
        .execute_batch("DROP TRIGGER stop_transfer")
        .unwrap();
    pm.import_vps(&new, &req, artifacts::clients(&new.config, &d), &cancel)
        .await
        .unwrap();
    if let Some(port) = bound_port {
        assert_eq!(pm.ensure_running().await.unwrap().reused, Some(true));
        let state = pm.get_state().unwrap();
        assert!(state.status.running);
        assert_eq!(state.nodes[0].local_port, Some(port));
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
        assert!(std::fs::read_to_string(dir.join("mihomo/config.yaml"))
            .unwrap()
            .contains(&new.config.host));
        assert_eq!(
            state.nodes[0].server.as_deref(),
            Some(new.config.host.as_str())
        );
        let db = db.lock().unwrap();
        let id: String = db
            .connection()
            .query_row("SELECT proxy_id FROM groups WHERE id='bound'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(Some(id), first.vless_id);
        db.connection()
            .execute("DELETE FROM groups WHERE id='bound'", [])
            .unwrap();
    }
    drop(pm);
    repo = Arc::try_unwrap(db).ok().unwrap().into_inner().unwrap();
    let final_node = repo.vps_node(&new.id).unwrap();
    assert_eq!(first.vless_id, final_node.vless_id);
    assert_eq!(first.hy2_id, final_node.hy2_id);
    assert!(repo.vps_node(&old.id).unwrap().vless_id.is_none());
    for (i, n) in repo.read_proxy_store().unwrap().nodes.iter().enumerate() {
        assert_eq!(n.id, before[i].id);
        assert_eq!(n.sort_order, before[i].sort_order);
        assert_eq!(n.port_slot, before[i].port_slot);
        assert_eq!(n.raw["server"], new.config.host);
        assert!(!n.raw.to_string().contains(&d.private_key));
    }
    let mut store = repo.read_proxy_store().unwrap();
    store.nodes.retain(|n| Some(&n.id) == first.hy2_id.as_ref());
    repo.write_proxy_store(&store).unwrap();
    let partial = repo.vps_node(&new.id).unwrap();
    assert!(partial.vless_id.is_none());
    assert_eq!(partial.hy2_id, first.hy2_id);
    assert_eq!(partial.proxy_import_status, "outdated");
    store.nodes.clear();
    repo.write_proxy_store(&store).unwrap();
    let removed = repo.vps_node(&new.id).unwrap();
    assert!(removed.hy2_id.is_none());
    assert_eq!(removed.proxy_import_status, "not_imported");
    clear_database_secrets_in_conn(repo.connection_mut()).unwrap();
    assert!(repo
        .vps_nodes(None)
        .unwrap()
        .iter()
        .all(|n| !n.has_credentials && !n.config.save_ssh_secret));
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn script_keeps_payload_off_command_line_and_protects_existing_swap() {
    let c = new_config("test", "203.0.113.10");
    let script = script::setup(&c, Some(&keys()), false).unwrap();
    assert!(!script.contains("__KEEPER_INPUT__"));
    assert!(script.contains("debian:13"));
    assert!(!script.contains("source "));
    assert!(script.contains("set -o noclobber"));
    assert!(script.contains("! -e /swapfile"));
    assert!(script.contains("sing-box check"));
    assert!(script.contains("rollback=1"));
    assert!(script.contains("KEEP_CLIENT=0"));
    assert!(!script.contains("--private-key"));
}
