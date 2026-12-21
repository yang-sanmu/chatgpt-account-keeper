use std::sync::Arc;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::artifacts::{render_clash_override_script, replace_ips_in_existing_script};
use super::cloud_init::build_preset_user_data;
use super::crypto::{
    compute_cert_fingerprint_from_b64, derive_x25519_public_key, generate_local_preset_material,
    validate_and_normalize_manual_material,
};
use super::model::*;
use crate::paths::AppPaths;
use crate::KeeperCore;

#[test]
fn x25519_matches_rfc7748_test_vector() {
    // RFC 7748 Section 6.1 Alice's private/public key vector
    let priv_hex = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
    let expected_pub_hex = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
    let priv_b64 = URL_SAFE_NO_PAD.encode(hex::decode(priv_hex).unwrap());
    let expected_pub_b64 = URL_SAFE_NO_PAD.encode(hex::decode(expected_pub_hex).unwrap());
    let derived = derive_x25519_public_key(&priv_b64).unwrap();
    assert_eq!(derived, expected_pub_b64);
}

#[test]
fn local_preset_generation_and_manual_roundtrip() {
    let mat = generate_local_preset_material(56702, 443, "aws.amazon.com").unwrap();
    assert_eq!(mat.reality_public_key.len(), 43);
    assert_eq!(mat.secrets.private_key.len(), 43);
    assert_eq!(mat.reality_short_id.len(), 16);
    assert_eq!(mat.cert_fingerprint.len(), 64);
    assert_eq!(
        derive_x25519_public_key(&mat.secrets.private_key).unwrap(),
        mat.reality_public_key
    );
    assert_eq!(
        compute_cert_fingerprint_from_b64(&mat.secrets.cert_b64).unwrap(),
        mat.cert_fingerprint
    );

    // 省略 publicKey 时应自动从 privateKey 推算一致
    let manual = validate_and_normalize_manual_material(
        56702,
        443,
        "aws.amazon.com",
        &mat.secrets.uuid,
        &mat.secrets.private_key,
        None,
        &mat.reality_short_id,
        &mat.secrets.hy2_pass,
        &mat.secrets.cert_b64,
        &mat.secrets.key_b64,
    )
    .unwrap();
    assert_eq!(manual.reality_public_key, mat.reality_public_key);
    assert_eq!(manual.cert_fingerprint, mat.cert_fingerprint);
    assert_eq!(manual.key_fingerprint, mat.key_fingerprint);

    // 故意传入错误公钥必须拒绝
    let wrong_pub = URL_SAFE_NO_PAD.encode([7u8; 32]);
    assert!(validate_and_normalize_manual_material(
        56702,
        443,
        "aws.amazon.com",
        &mat.secrets.uuid,
        &mat.secrets.private_key,
        Some(&wrong_pub),
        &mat.reality_short_id,
        &mat.secrets.hy2_pass,
        &mat.secrets.cert_b64,
        &mat.secrets.key_b64,
    )
    .is_err());
}

#[test]
fn cloud_init_and_clash_script_never_leak_server_private_keys() {
    let mat = generate_local_preset_material(56702, 443, "aws.amazon.com").unwrap();
    let resolved = DoPresetResolved {
        preset: DoPoolPreset {
            id: "dopreset_1".into(),
            name: "测试预设".into(),
            is_active: true,
            base_image: "debian-12-x64".into(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "aws.amazon.com".into(),
            source_vps_id: None,
            reality_public_key: mat.reality_public_key.clone(),
            reality_short_id: mat.reality_short_id.clone(),
            cert_fingerprint: mat.cert_fingerprint.clone(),
            key_fingerprint: mat.key_fingerprint.clone(),
            has_secrets: true,
            created_at: "now".into(),
            updated_at: "now".into(),
        },
        secrets: mat.secrets.clone(),
    };

    let ud_normal = build_preset_user_data(&resolved, false);
    assert!(ud_normal.contains("sing-box check"));
    assert!(!ud_normal.contains("\npoweroff"));
    let ud_snap = build_preset_user_data(&resolved, true);
    assert!(ud_snap.contains("\npoweroff"));

    let d1 = DoDropletView {
        account_id: "doacc_1".into(),
        account_name: "do-1".into(),
        droplet_id: "101".into(),
        name: "vpn-do-1-001".into(),
        region: "sgp1".into(),
        size_slug: "s-1vcpu-512mb-10gb".into(),
        status: "active".into(),
        public_ipv4: Some("203.0.113.10".into()),
        ..Default::default()
    };
    let settings = DoPoolSettings::default();
    let script = render_clash_override_script(
        &[&d1],
        &resolved,
        &settings,
        &DoPoolRenderInput {
            include_hy2: true,
            create_dedicated_group: true,
            dedicated_group_name: Some("DO 节点池".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(script.contains("203.0.113.10"));
    assert!(script.contains(&mat.reality_public_key));
    assert!(script.contains(&mat.cert_fingerprint));
    assert!(script.contains("DO 节点池"));
    assert!(!script.contains(&mat.secrets.private_key));
    assert!(!script.contains(&mat.secrets.key_b64));

    // 测试 ips_only 替换兼容原有 mumbaiIPs 与新 poolIPs
    let legacy = "function main(config) {\n  const mumbaiIPs = [\n    \"1.1.1.1\",\n  ];\n  return config;\n}\n";
    let (updated, var_name) =
        replace_ips_in_existing_script(legacy, &["203.0.113.10".into(), "203.0.113.11".into()])
            .unwrap();
    assert_eq!(var_name, "mumbaiIPs");
    assert!(updated.contains("\"203.0.113.10\","));
    assert!(updated.contains("\"203.0.113.11\","));
    assert!(!updated.contains("1.1.1.1"));
}

fn temp_core(prefix: &str) -> (std::path::PathBuf, Arc<KeeperCore>) {
    let root = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
    let paths = AppPaths::from_roots(
        root.join("data"),
        root.join("config"),
        root.join("cache"),
        root.join("state"),
        true,
        None,
    );
    let core = Arc::new(KeeperCore::open(&paths, Some("0.3.0".into())).unwrap());
    (root, core)
}

#[test]
fn store_import_export_and_clash_sync_preview_apply() {
    let (root, core) = temp_core("do-pool-store");
    let mat = generate_local_preset_material(56702, 443, "aws.amazon.com").unwrap();

    // 导入兼容 do-accounts.example.json（故意省略 publicKey 测试自动推算）
    let sample = serde_json::json!({
        "defaultTag": "vpn-pool",
        "defaultSize": "s-1vcpu-512mb-10gb",
        "defaultCount": 10,
        "preset": {
            "baseImage": "debian-12-x64",
            "vlessPort": 56702,
            "hy2Port": 443,
            "sni": "aws.amazon.com",
            "uuid": mat.secrets.uuid,
            "privateKey": mat.secrets.private_key,
            "shortId": mat.reality_short_id,
            "hy2Pass": mat.secrets.hy2_pass,
            "certB64": mat.secrets.cert_b64,
            "keyB64": mat.secrets.key_b64
        },
        "accounts": [
            { "name": "do-1", "token": "dop_v1_secret_token_one_1234", "region": "sgp1", "snapshotId": "", "count": 10 },
            { "name": "do-2", "token": "dop_v1_secret_token_two_5678", "region": "fra1", "snapshotId": "cloud-init", "count": 5 }
        ]
    });
    let imported = core
        .do_pool_import_json(DoPoolImportJsonInput {
            json_text: sample.to_string(),
            import_preset: true,
            preset_name: Some("导入模板".into()),
            overwrite_existing: true,
        })
        .unwrap();
    assert_eq!(imported.added_accounts, 2);
    assert!(imported.preset_imported);

    let state = core.do_pool_state().unwrap();
    assert_eq!(state.accounts.len(), 2);
    assert_eq!(state.presets.len(), 1);
    assert_eq!(state.presets[0].reality_public_key, mat.reality_public_key);
    assert_eq!(state.accounts[0].token_hint.as_deref(), Some("dop_v1_****1234"));
    assert_eq!(state.accounts[1].snapshot_mode, "cloud_init");

    // 脱敏 JSON 不得泄露真实 Token 或服务端私钥
    let masked = core
        .do_pool_export_json(DoPoolJsonExportInput {
            mode: "masked".into(),
            confirmed: false,
            account_ids: vec![],
            batch_tag: None,
        })
        .unwrap();
    assert!(!masked.contains("dop_v1_secret_token_one_1234"));
    assert!(!masked.contains(&mat.secrets.private_key));
    assert!(masked.contains("dop_v1_****1234"));

    // full_migration 未确认必须拒绝，确认后可完整导出
    assert!(core
        .do_pool_export_json(DoPoolJsonExportInput {
            mode: "full_migration".into(),
            confirmed: false,
            account_ids: vec![],
            batch_tag: None,
        })
        .is_err());
    let full = core
        .do_pool_export_json(DoPoolJsonExportInput {
            mode: "full_migration".into(),
            confirmed: true,
            account_ids: vec![],
            batch_tag: None,
        })
        .unwrap();
    assert!(full.contains("dop_v1_secret_token_one_1234"));
    assert!(full.contains(&mat.secrets.private_key));

    // 模拟 1 台运行中实例后测试 Clash 同步（full 与 ips_only 双模式）+ 备份与冲突检测
    {
        let repo = core.lock_repo().unwrap();
        let d = super::api::DoApiDroplet {
            id: 9001,
            name: "vpn-do-1-001".into(),
            status: "active".into(),
            size_slug: "s-1vcpu-512mb-10gb".into(),
            region: super::api::DoApiRegion { slug: "sgp1".into() },
            networks: super::api::DoApiNetworks {
                v4: vec![super::api::DoApiNetworkV4 {
                    ip_address: "198.51.100.42".into(),
                    kind: "public".into(),
                }],
            },
            tags: vec!["vpn-pool".into(), "batch-1221-1000".into()],
            created_at: Some("2026-12-21T02:00:00Z".into()),
        };
        repo.do_upsert_droplet(&state.accounts[0].id, &d, false, Some(&state.presets[0].id), false)
            .unwrap();
    }

    let script_path = root.join("Script.js");
    let full_in = DoPoolClashSyncInput {
        render: DoPoolRenderInput::default(),
        mode: "full".into(),
        script_path: Some(script_path.to_string_lossy().into_owned()),
    };
    let preview = core.do_pool_clash_sync(full_in.clone(), None).unwrap();
    assert!(!preview.exists);
    assert_eq!(preview.ip_count, 1);
    core.do_pool_clash_sync(full_in.clone(), Some(preview.clone()))
        .unwrap();
    assert!(script_path.is_file());
    let written = std::fs::read_to_string(&script_path).unwrap();
    assert!(written.contains("198.51.100.42"));
    assert!(!written.contains(&mat.secrets.private_key));

    // 用过期的 preview 二次写入必须报冲突
    assert!(core.do_pool_clash_sync(full_in, Some(preview)).is_err());

    // ips_only 模式写入并在原路径生成 .js.bak
    let ips_in = DoPoolClashSyncInput {
        render: DoPoolRenderInput::default(),
        mode: "ips_only".into(),
        script_path: Some(script_path.to_string_lossy().into_owned()),
    };
    let p2 = core.do_pool_clash_sync(ips_in.clone(), None).unwrap();
    assert_eq!(p2.matched_array_name.as_deref(), Some("poolIPs"));
    core.do_pool_clash_sync(ips_in, Some(p2)).unwrap();
    assert!(script_path.with_extension("js.bak").is_file());

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn mock_do_api_sync_up_import_and_down_cleanup_proxies() {
    let (root, core) = temp_core("do-pool-e2e");
    core.do_pool_create_preset_local(DoPoolPresetCreateLocal {
        name: "本地预设".into(),
        base_image: "debian-12-x64".into(),
        vless_port: 56702,
        hy2_port: 443,
        sni_domain: "aws.amazon.com".into(),
        activate: true,
    })
    .unwrap();
    let st = core
        .do_account_save(DoAccountSave {
            name: "do-mock".into(),
            api_token: Some("dop_v1_mock_token_9999".into()),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sgp1".into(),
            snapshot_mode: "cloud_init".into(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            default_count: Some(2),
            ..Default::default()
        })
        .unwrap();
    let acc_id = st.accounts[0].id.clone();

    // 启动轻量本机 Mock DigitalOcean API 服务器
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}/v2");
    let state_droplets = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let srv_droplets = Arc::clone(&state_droplets);
    let server_task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let droplets = Arc::clone(&srv_droplets);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 32768];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");

                let (status, body) = if method == "GET" && path == "/v2/account" {
                    (
                        "200 OK",
                        r#"{"account":{"email":"mock@example.com","droplet_limit":10,"status":"active"}}"#
                            .to_string(),
                    )
                } else if method == "GET" && path == "/v2/customers/my/balance" {
                    (
                        "200 OK",
                        r#"{"account_balance":"-12.50","month_to_date_balance":"-10.00","month_to_date_usage":"2.50","generated_at":"2026-12-21T00:00:00Z"}"#
                            .to_string(),
                    )
                } else if method == "GET" && path.starts_with("/v2/snapshots") {
                    ("200 OK", r#"{"snapshots":[]}"#.to_string())
                } else if method == "POST" && path == "/v2/droplets" {
                    let mut list = droplets.lock().unwrap();
                    let d1 = serde_json::json!({
                        "id": 5001,
                        "name": "vpn-do-mock-001",
                        "status": "active",
                        "size_slug": "s-1vcpu-512mb-10gb",
                        "region": {"slug": "sgp1"},
                        "networks": {"v4": [{"ip_address": "198.51.100.1", "type": "public"}]},
                        "tags": ["vpn-pool", "batch-test"],
                        "created_at": "2026-12-21T03:00:00Z"
                    });
                    let d2 = serde_json::json!({
                        "id": 5002,
                        "name": "vpn-do-mock-002",
                        "status": "active",
                        "size_slug": "s-1vcpu-512mb-10gb",
                        "region": {"slug": "sgp1"},
                        "networks": {"v4": [{"ip_address": "198.51.100.2", "type": "public"}]},
                        "tags": ["vpn-pool", "batch-test"],
                        "created_at": "2026-12-21T03:00:00Z"
                    });
                    list.clear();
                    list.push(d1.clone());
                    list.push(d2.clone());
                    ("202 Accepted", serde_json::json!({"droplets": [d1, d2]}).to_string())
                } else if method == "GET" && path.starts_with("/v2/droplets") {
                    if path.contains("vpn-mother-tmp") {
                        ("200 OK", r#"{"droplets":[]}"#.to_string())
                    } else {
                        let list = droplets.lock().unwrap().clone();
                        ("200 OK", serde_json::json!({"droplets": list}).to_string())
                    }
                } else if method == "DELETE" && path.starts_with("/v2/droplets") {
                    droplets.lock().unwrap().clear();
                    ("204 No Content", String::new())
                } else {
                    ("404 Not Found", r#"{"id":"not_found","message":"unknown"}"#.to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // 通过底层方法测试同步 -> 批量拉起并自动导入代理 -> 一键停费并自动清理代理
    let cancel = CancellationToken::new();
    let op = core
        .operations()
        .try_spawn_tracked("test-do", Default::default(), |_| async {
            Ok(crate::runtime::TrackedOutcome::succeeded(None))
        })
        .unwrap();
    let _ = op;

    // 直接用 DoApiClient 验证 sync / up / import / down 主链路
    let (settings, acc) = {
        let repo = core.lock_repo().unwrap();
        (repo.do_pool_settings().unwrap(), repo.do_account_raw(&acc_id).unwrap())
    };
    let client = super::api::DoApiClient::new("dop_v1_mock_token_9999", None, Some(&api_base)).unwrap();
    let info = client.get_account().await.unwrap();
    let bal = client.get_balance_optional().await;
    assert_eq!(info.email.as_deref(), Some("mock@example.com"));
    assert_eq!(bal.as_ref().and_then(|b| b.month_to_date_usage.as_deref()), Some("2.50"));

    // 创建 2 台并入库
    let created = client
        .create_droplets(
            &["vpn-do-mock-001".into(), "vpn-do-mock-002".into()],
            "sgp1",
            &settings.default_size,
            "debian-12-x64",
            &["vpn-pool".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(created.len(), 2);
    {
        let repo = core.lock_repo().unwrap();
        repo.do_account_save_sync(&acc.id, &info, bal.as_ref(), &[], &created, &[])
            .unwrap();
    }

    // 导入到本程序分组与代理（VLESS + Hy2 -> 共 4 个自定义节点）
    let imp = core
        .execute_do_import_proxies(
            DoPoolImportProxiesInput {
                droplets: vec![],
                vless: true,
                hy2: true,
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(imp.added, 4);
    let proxy_nodes_before = core.lock_repo().unwrap().read_proxy_store().unwrap().nodes;
    assert_eq!(proxy_nodes_before.len(), 4);

    // 销毁并清理关联代理节点
    let cached = core.lock_repo().unwrap().do_droplets_all().unwrap();
    client.delete_droplets_by_tag("vpn-pool").await.unwrap();
    let (removed, skipped) = core.proxies().remove_do_droplet_proxies(&cached).unwrap();
    assert_eq!((removed, skipped), (4, 0));
    let proxy_nodes_after = core.lock_repo().unwrap().read_proxy_store().unwrap().nodes;
    assert!(proxy_nodes_after.is_empty());

    server_task.abort();
    std::fs::remove_dir_all(&root).ok();
}
