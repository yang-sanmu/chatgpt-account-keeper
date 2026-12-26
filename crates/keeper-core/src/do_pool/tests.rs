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
    assert_eq!(state.presets[0].base_image, "debian-13-x64");
    assert_eq!(state.presets[0].reality_public_key, mat.reality_public_key);
    assert_eq!(
        state.accounts[0].token_hint.as_deref(),
        Some("dop_v1_****1234")
    );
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
            region: super::api::DoApiRegion {
                slug: "sgp1".into(),
            },
            networks: super::api::DoApiNetworks {
                v4: vec![super::api::DoApiNetworkV4 {
                    ip_address: "198.51.100.42".into(),
                    kind: "public".into(),
                }],
            },
            tags: vec!["vpn-pool".into(), "batch-1221-1000".into()],
            created_at: Some("2026-12-21T02:00:00Z".into()),
        };
        repo.do_upsert_droplet(
            &state.accounts[0].id,
            &d,
            false,
            Some(&state.presets[0].id),
            false,
        )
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
    let preset = core
        .do_pool_create_preset_local(DoPoolPresetCreateLocal {
            name: "本地预设".into(),
            base_image: "ubuntu-24-04-x64".into(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "aws.amazon.com".into(),
            activate: true,
        })
        .unwrap();
    assert_eq!(preset.base_image, "ubuntu-24-04-x64");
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

                let payload: serde_json::Value = req
                    .split_once("\r\n\r\n")
                    .and_then(|(_, body)| serde_json::from_str(body).ok())
                    .unwrap_or_default();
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
                    (
                        "200 OK",
                        r#"{"snapshots":[{"id":"123456789","name":"test","regions":["sgp1"]}]}"#
                            .to_string(),
                    )
                } else if method == "POST"
                    && path == "/v2/droplets"
                    && payload["image"] != 123456789
                {
                    (
                        "422 Unprocessable Entity",
                        r#"{"message":"You specified an invalid image for Droplet creation."}"#
                            .to_string(),
                    )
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
                    (
                        "202 Accepted",
                        serde_json::json!({"droplets": [d1, d2]}).to_string(),
                    )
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
                    (
                        "404 Not Found",
                        r#"{"id":"not_found","message":"unknown"}"#.to_string(),
                    )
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
        (
            repo.do_pool_settings().unwrap(),
            repo.do_account_raw(&acc_id).unwrap(),
        )
    };
    let client =
        super::api::DoApiClient::new("dop_v1_mock_token_9999", None, Some(&api_base)).unwrap();
    let info = client.get_account().await.unwrap();
    let bal = client.get_balance_optional().await;
    assert_eq!(info.email.as_deref(), Some("mock@example.com"));
    assert_eq!(
        bal.as_ref().and_then(|b| b.month_to_date_usage.as_deref()),
        Some("2.50")
    );

    let invalid = client
        .create_droplets(
            &["vpn-invalid".into()],
            "sgp1",
            &settings.default_size,
            "retired-image",
            &[],
            None,
        )
        .await
        .unwrap_err();
    assert!(invalid.message.contains("HTTP 422"));
    assert!(invalid.message.contains("retired-image"));
    assert!(invalid.message.contains("sgp1"));

    // 快照列表返回字符串 ID，创建请求必须发送 JSON 整数。
    let snapshots = client.list_snapshots().await.unwrap();
    let created = client
        .create_droplets(
            &["vpn-do-mock-001".into(), "vpn-do-mock-002".into()],
            "sgp1",
            &settings.default_size,
            &snapshots[0].id,
            &["vpn-pool".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(created.len(), 2);
    {
        let repo = core.lock_repo().unwrap();
        repo.do_account_save_sync(&acc.id, &info, bal.as_ref(), None, &[], &created, &[])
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
            None,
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
    let (removed, skipped_ids) = core
        .proxies()
        .remove_do_droplet_proxies(&cached)
        .await
        .unwrap();
    assert_eq!(removed, 4);
    assert!(skipped_ids.is_empty());
    let proxy_nodes_after = core.lock_repo().unwrap().read_proxy_store().unwrap().nodes;
    assert!(proxy_nodes_after.is_empty());

    server_task.abort();
    std::fs::remove_dir_all(&root).ok();
}

async fn make_test_logger(core: &Arc<KeeperCore>) -> super::manager::DoLogCollector {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
    let _ = core
        .operations()
        .try_spawn_tracked("test-do-logger", Default::default(), move |op| {
            let tx = Arc::clone(&tx);
            async move {
                if let Some(sender) = tx.lock().unwrap().take() {
                    let _ = sender.send(op);
                }
                Ok(crate::runtime::TrackedOutcome::succeeded(None))
            }
        })
        .unwrap();
    let op = rx.await.unwrap();
    super::manager::DoLogCollector::new(Arc::clone(core), "run_test".into(), op, vec![])
}

#[tokio::test]
async fn b01_b08_strict_validation_prevents_empty_destroy_and_zero_up() {
    let (root, core) = temp_core("do-pool-b01-b08");
    let logger = make_test_logger(&core).await;
    let cancel = CancellationToken::new();

    // [B01] 精准销毁空目标必须拒绝，严禁退化为全量销毁
    assert!(core
        .execute_do_down(
            DoPoolDownInput {
                mode: "by_droplets".into(),
                droplets: vec![],
                ..Default::default()
            },
            &logger,
            &cancel,
            None,
        )
        .await
        .is_err());

    // [B01] 未指定 mode 必须拒绝
    assert!(core
        .execute_do_down(
            DoPoolDownInput {
                mode: "".into(),
                ..Default::default()
            },
            &logger,
            &cancel,
            None,
        )
        .await
        .is_err());

    // [B08] total / uniform 模式传入 0 或超上限必须拒绝，绝不回落按账号默认数量创建
    assert!(core
        .do_pool_start_up(DoPoolUpInput {
            count_mode: "total".into(),
            total_count: 0,
            count_per_account: 0,
            ..Default::default()
        })
        .is_err());
    assert!(core
        .do_pool_start_up(DoPoolUpInput {
            count_mode: "uniform".into(),
            total_count: 0,
            count_per_account: 0,
            ..Default::default()
        })
        .is_err());
    assert!(core
        .do_pool_start_up(DoPoolUpInput {
            count_mode: "total".into(),
            total_count: 2001,
            ..Default::default()
        })
        .is_err());
    assert!(core
        .do_pool_start_up(DoPoolUpInput {
            count_mode: "uniform".into(),
            count_per_account: 501,
            ..Default::default()
        })
        .is_err());

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn b02_duplicate_external_proxy_not_hijacked_and_survives_down() {
    let (root, core) = temp_core("do-pool-b02");
    let preset = core
        .do_pool_create_preset_local(DoPoolPresetCreateLocal {
            name: "预设A".into(),
            base_image: "debian-12-x64".into(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "aws.amazon.com".into(),
            activate: true,
        })
        .unwrap();
    let pid = preset.id.clone();
    let st = core
        .do_account_save(DoAccountSave {
            name: "do-b02".into(),
            api_token: Some("dop_v1_b02_token_1111".into()),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sgp1".into(),
            snapshot_mode: "cloud_init".into(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            ..Default::default()
        })
        .unwrap();
    let acc_id = st.accounts[0].id.clone();

    let api_d = super::api::DoApiDroplet {
        id: 7001,
        name: "vpn-do-b02-001".into(),
        status: "active".into(),
        size_slug: "s-1vcpu-512mb-10gb".into(),
        region: super::api::DoApiRegion {
            slug: "sgp1".into(),
        },
        networks: super::api::DoApiNetworks {
            v4: vec![super::api::DoApiNetworkV4 {
                ip_address: "198.51.100.77".into(),
                kind: "public".into(),
            }],
        },
        tags: vec!["vpn-pool".into()],
        created_at: Some("2026-12-21T00:00:00Z".into()),
    };
    {
        let repo = core.lock_repo().unwrap();
        repo.do_upsert_droplet(&acc_id, &api_d, false, Some(&pid), true)
            .unwrap();
    }

    // 先手工写入一条与该实例 VLESS 完全一致的外部自定义代理
    let droplet_view = core
        .lock_repo()
        .unwrap()
        .do_droplets_all()
        .unwrap()
        .pop()
        .unwrap();
    let resolved = core
        .lock_repo()
        .unwrap()
        .do_pool_resolve_preset(&pid, &core.sealing)
        .unwrap();
    let [vless_raw, _hy2_raw] =
        super::artifacts::droplet_proxy_clients(&droplet_view, &resolved, 0, "[自建] DO").unwrap();
    let ext_id = {
        let mut repo = core.lock_repo().unwrap();
        let mut store = repo.read_proxy_store().unwrap();
        let id = crate::network::custom_proxy::custom_config_node_id(&vless_raw);
        store
            .nodes
            .push(crate::network::connection_mode::StoredProxyNode {
                id: id.clone(),
                sort_order: 0,
                name: "原有手工 VLESS".into(),
                custom_name: Some("原有手工 VLESS".into()),
                source_id: None,
                port_slot: None,
                raw: vless_raw,
                enabled: true,
                missing: false,
                direct_outbound: true,
            });
        repo.write_proxy_store_with(&store, |_| Ok(())).unwrap();
        id
    };

    // 执行 DO 导入（VLESS + Hy2）：VLESS 必须跳过且不接管所有权，Hy2 新增并绑定
    let cancel = CancellationToken::new();
    let res = core
        .execute_do_import_proxies(
            DoPoolImportProxiesInput {
                droplets: vec![],
                vless: true,
                hy2: true,
            },
            None,
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(res.skipped, 1);
    assert_eq!(res.added, 1);

    let after_import = core
        .lock_repo()
        .unwrap()
        .do_droplets_all()
        .unwrap()
        .pop()
        .unwrap();
    assert!(after_import.imported_vless_node_id.is_none());
    assert!(after_import.imported_hy2_node_id.is_some());

    // Down 自动清理仅允许删除 DO 自己创建的 Hy2，外部原有 VLESS 必须完好保留
    let (removed, _) = core
        .proxies()
        .remove_do_droplet_proxies(&[after_import])
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let remaining = core.lock_repo().unwrap().read_proxy_store().unwrap().nodes;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, ext_id);

    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn b03_b05_b10_tag_lock_mutex_and_preset_consistency() {
    let (root, core) = temp_core("do-pool-b03-b05-b10");

    // [B10] 指纹必须覆盖 uuid 与 hy2_pass
    let m1 = generate_local_preset_material(56702, 443, "aws.amazon.com").unwrap();
    let fp_orig = super::crypto::compute_preset_key_fingerprint(
        56702,
        443,
        "aws.amazon.com",
        &m1.secrets.uuid,
        &m1.reality_public_key,
        &m1.reality_short_id,
        &m1.secrets.hy2_pass,
        &m1.cert_fingerprint,
    );
    let fp_uuid = super::crypto::compute_preset_key_fingerprint(
        56702,
        443,
        "aws.amazon.com",
        "11111111-2222-3333-4444-555555555555",
        &m1.reality_public_key,
        &m1.reality_short_id,
        &m1.secrets.hy2_pass,
        &m1.cert_fingerprint,
    );
    let fp_hy2 = super::crypto::compute_preset_key_fingerprint(
        56702,
        443,
        "aws.amazon.com",
        &m1.secrets.uuid,
        &m1.reality_public_key,
        &m1.reality_short_id,
        "rotated-hy2-pass",
        &m1.cert_fingerprint,
    );
    assert_ne!(fp_orig, fp_uuid);
    assert_ne!(fp_orig, fp_hy2);

    // 创建预设 A 与预设 B（激活 B）
    let preset_a = core
        .do_pool_create_preset_local(DoPoolPresetCreateLocal {
            name: "预设A".into(),
            base_image: "debian-12-x64".into(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "aws.amazon.com".into(),
            activate: true,
        })
        .unwrap();
    let preset_b = core
        .do_pool_create_preset_local(DoPoolPresetCreateLocal {
            name: "预设B".into(),
            base_image: "debian-12-x64".into(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "aws.amazon.com".into(),
            activate: true,
        })
        .unwrap();

    let st_acc = core
        .do_account_save(DoAccountSave {
            name: "do-b10".into(),
            api_token: Some("dop_v1_b10_token_2222".into()),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sgp1".into(),
            snapshot_mode: "auto".into(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            ..Default::default()
        })
        .unwrap();
    let acc_id = st_acc.accounts[0].id.clone();

    let d1 = super::api::DoApiDroplet {
        id: 8001,
        name: "vpn-do-a-001".into(),
        status: "active".into(),
        size_slug: "s-1vcpu-512mb-10gb".into(),
        region: super::api::DoApiRegion {
            slug: "sgp1".into(),
        },
        networks: super::api::DoApiNetworks {
            v4: vec![super::api::DoApiNetworkV4 {
                ip_address: "198.51.100.11".into(),
                kind: "public".into(),
            }],
        },
        tags: vec!["vpn-pool".into(), "batch-a".into()],
        created_at: Some("2026-12-21T00:00:00Z".into()),
    };
    {
        let repo = core.lock_repo().unwrap();
        repo.do_upsert_droplet(&acc_id, &d1, false, Some(&preset_a.id), false)
            .unwrap();
    }

    // [B03] 存在受管实例时禁止切换全局默认标签；刷新快照不得清空实例缓存
    let mut cfg = core.do_pool_state().unwrap().settings;
    cfg.default_tag = "other-tag".into();
    assert!(core.do_pool_save_settings(cfg).is_err());
    {
        let repo = core.lock_repo().unwrap();
        repo.do_account_replace_snapshots(&acc_id, &[]).unwrap();
        assert_eq!(repo.do_droplets_all().unwrap().len(), 1);
    }

    // [B10] 激活 B 后导出 A 的实例，必须使用 A 的公钥而非 B 的公钥
    let arts = core
        .do_pool_render_artifacts(DoPoolRenderInput {
            batch_tag: Some("batch-a".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(arts.clash_script.contains(&preset_a.reality_public_key));
    assert!(!arts.clash_script.contains(&preset_b.reality_public_key));

    // [B10] 仍在被实例引用的预设 A 禁止删除
    assert!(core.do_pool_remove_preset(preset_a.id.clone()).is_err());

    // [B10] 同一次交付混入不同预设的实例时必须明确拒绝
    let d2 = super::api::DoApiDroplet {
        id: 8002,
        name: "vpn-do-b-001".into(),
        status: "active".into(),
        size_slug: "s-1vcpu-512mb-10gb".into(),
        region: super::api::DoApiRegion {
            slug: "sgp1".into(),
        },
        networks: super::api::DoApiNetworks {
            v4: vec![super::api::DoApiNetworkV4 {
                ip_address: "198.51.100.12".into(),
                kind: "public".into(),
            }],
        },
        tags: vec!["vpn-pool".into(), "batch-b".into()],
        created_at: Some("2026-12-21T00:05:00Z".into()),
    };
    {
        let repo = core.lock_repo().unwrap();
        repo.do_upsert_droplet(&acc_id, &d2, false, Some(&preset_b.id), false)
            .unwrap();
    }
    assert!(core
        .do_pool_render_artifacts(DoPoolRenderInput::default())
        .is_err());

    // [B05] 重叠账号的生命周期写任务互斥，且占用期间禁止移除账号
    let scope: std::collections::HashSet<String> = [acc_id.clone()].into_iter().collect();
    core.do_pool
        .try_reserve(
            "lease_1".into(),
            "build-snapshots",
            true,
            Some(scope.clone()),
            CancellationToken::new(),
        )
        .unwrap();
    assert!(core
        .do_pool
        .try_reserve(
            "lease_2".into(),
            "down",
            true,
            Some(scope.clone()),
            CancellationToken::new(),
        )
        .is_err());
    assert!(core
        .do_pool
        .try_reserve(
            "lease_3".into(),
            "sync",
            false,
            Some(scope),
            CancellationToken::new(),
        )
        .is_err());
    assert!(core
        .do_account_remove(DoAccountRemoveInput {
            id: acc_id.clone(),
            purge_profile: false,
        })
        .is_err());
    core.do_pool.release("lease_1");

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn b04_b06_b07_b09_b11_b12_orchestration_regressions() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let (root, core) = temp_core("do-pool-orch");
    let st_p = core
        .do_pool_create_preset_local(DoPoolPresetCreateLocal {
            name: "编排预设".into(),
            base_image: String::new(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "aws.amazon.com".into(),
            activate: true,
        })
        .unwrap();
    assert_eq!(st_p.base_image, "debian-13-x64");
    let pid = st_p.id.clone();
    // 模拟升级前的预设，强制 cloud-init 拉起和换 IP 都必须使用有效镜像且沿用密钥。
    core.lock_repo()
        .unwrap()
        .connection()
        .execute(
            "UPDATE do_pool_presets SET base_image = 'debian-12-x64' WHERE id = ?1",
            [&pid],
        )
        .unwrap();
    let preset = core.do_pool_state().unwrap().presets.remove(0);
    assert_eq!(preset.base_image, "debian-13-x64");
    assert_eq!(preset.key_fingerprint, st_p.key_fingerprint);
    let st_a = core
        .do_account_save(DoAccountSave {
            name: "do-orch".into(),
            api_token: Some("dop_v1_orch_token_3333".into()),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sgp1".into(),
            snapshot_mode: "auto".into(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            default_count: Some(2),
            ..Default::default()
        })
        .unwrap();
    let acc_id = st_a.accounts[0].id.clone();

    // 共享 Mock 状态机
    let delete_count = Arc::new(AtomicUsize::new(0));
    let up_poll_count = Arc::new(AtomicUsize::new(0));
    let fail_post_422 = Arc::new(AtomicBool::new(false));
    let fail_verify_403 = Arc::new(AtomicBool::new(false));
    let next_id = Arc::new(AtomicUsize::new(6000));
    let mock_droplets = Arc::new(std::sync::Mutex::new(vec![serde_json::json!({
        "id": 5999,
        "name": "vpn-old-existing",
        "status": "active",
        "size_slug": "s-1vcpu-512mb-10gb",
        "region": {"slug": "sgp1"},
        "networks": {"v4": [{"ip_address": "198.51.100.9", "type": "public"}]},
        "tags": ["vpn-pool", "batch-old"],
        "created_at": "2026-12-21T00:00:00Z"
    })]));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}/v2");

    let srv_del = Arc::clone(&delete_count);
    let srv_poll = Arc::clone(&up_poll_count);
    let srv_422 = Arc::clone(&fail_post_422);
    let srv_403 = Arc::clone(&fail_verify_403);
    let srv_nid = Arc::clone(&next_id);
    let srv_ds = Arc::clone(&mock_droplets);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let del = Arc::clone(&srv_del);
            let poll = Arc::clone(&srv_poll);
            let f422 = Arc::clone(&srv_422);
            let f403 = Arc::clone(&srv_403);
            let nid = Arc::clone(&srv_nid);
            let ds = Arc::clone(&srv_ds);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let req_body = req.split("\r\n\r\n").nth(1).unwrap_or("");

                let (status, body) = if method == "GET" && path.starts_with("/v2/snapshots") {
                    ("200 OK", r#"{"snapshots":[]}"#.to_string())
                } else if method == "POST" && path == "/v2/droplets" {
                    if f422.load(Ordering::SeqCst) {
                        (
                            "422 Unprocessable Entity",
                            r#"{"id":"unprocessable_entity","message":"limit reached"}"#
                                .to_string(),
                        )
                    } else {
                        let parsed: serde_json::Value =
                            serde_json::from_str(req_body).unwrap_or_default();
                        assert_eq!(parsed["image"], "debian-13-x64");
                        let tags = parsed
                            .get("tags")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!(["vpn-pool"]));
                        let region = parsed
                            .get("region")
                            .and_then(|v| v.as_str())
                            .unwrap_or("sgp1")
                            .to_string();
                        if let Some(names) = parsed.get("names").and_then(|v| v.as_array()) {
                            let mut created = Vec::new();
                            let mut guard = ds.lock().unwrap();
                            for nm in names {
                                let id = nid.fetch_add(1, Ordering::SeqCst) as i64 + 1;
                                let d = serde_json::json!({
                                    "id": id,
                                    "name": nm.as_str().unwrap_or("d"),
                                    "status": "new",
                                    "size_slug": "s-1vcpu-512mb-10gb",
                                    "region": {"slug": region},
                                    "networks": {"v4": []},
                                    "tags": tags,
                                    "created_at": "2026-12-21T01:00:00Z"
                                });
                                guard.push(d.clone());
                                created.push(d);
                            }
                            (
                                "202 Accepted",
                                serde_json::json!({"droplets": created}).to_string(),
                            )
                        } else {
                            let id = nid.fetch_add(1, Ordering::SeqCst) as i64 + 1;
                            let name = parsed
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("mother")
                                .to_string();
                            let d = serde_json::json!({
                                "id": id,
                                "name": name,
                                "status": "new",
                                "size_slug": "s-1vcpu-512mb-10gb",
                                "region": {"slug": region},
                                "networks": {"v4": []},
                                "tags": tags,
                                "created_at": "2026-12-21T01:00:00Z"
                            });
                            ds.lock().unwrap().push(d.clone());
                            (
                                "202 Accepted",
                                serde_json::json!({"droplet": d}).to_string(),
                            )
                        }
                    }
                } else if method == "GET" && path.starts_with("/v2/droplets/") {
                    let id_str = path
                        .trim_start_matches("/v2/droplets/")
                        .split('?')
                        .next()
                        .unwrap_or("");
                    let target_id = id_str.parse::<i64>().unwrap_or(-1);
                    let mut guard = ds.lock().unwrap();
                    if let Some(item) = guard
                        .iter_mut()
                        .find(|d| d["id"].as_i64() == Some(target_id))
                    {
                        item["status"] = serde_json::json!("active");
                        item["networks"] = serde_json::json!({
                            "v4": [{"ip_address": format!("198.51.100.{}", (target_id % 200) + 20), "type": "public"}]
                        });
                        (
                            "200 OK",
                            serde_json::json!({"droplet": item.clone()}).to_string(),
                        )
                    } else {
                        (
                            "404 Not Found",
                            r#"{"id":"not_found","message":"gone"}"#.to_string(),
                        )
                    }
                } else if method == "GET" && path.starts_with("/v2/droplets") {
                    if f403.load(Ordering::SeqCst) && del.load(Ordering::SeqCst) > 0 {
                        (
                            "403 Forbidden",
                            r#"{"id":"forbidden","message":"denied"}"#.to_string(),
                        )
                    } else if path.contains("vpn-mother-tmp") {
                        ("200 OK", r#"{"droplets":[]}"#.to_string())
                    } else {
                        let p = poll.fetch_add(1, Ordering::SeqCst);
                        let mut guard = ds.lock().unwrap();
                        if p >= 1 {
                            for item in guard.iter_mut() {
                                if item["status"] == "new" {
                                    let id = item["id"].as_i64().unwrap_or(1);
                                    item["status"] = serde_json::json!("active");
                                    item["networks"] = serde_json::json!({
                                        "v4": [{"ip_address": format!("198.51.100.{}", (id % 200) + 10), "type": "public"}]
                                    });
                                }
                            }
                        }
                        // 返回包含旧实例 5999 + 新实例在内的全列表以测试 [B09] 是否严格按 created_ids 过滤
                        (
                            "200 OK",
                            serde_json::json!({"droplets": guard.clone()}).to_string(),
                        )
                    }
                } else if method == "DELETE" && path.starts_with("/v2/droplets") {
                    del.fetch_add(1, Ordering::SeqCst);
                    if !f403.load(Ordering::SeqCst) {
                        if let Some(id_str) = path.strip_prefix("/v2/droplets/") {
                            if let Ok(tid) = id_str.split('?').next().unwrap_or("").parse::<i64>() {
                                ds.lock().unwrap().retain(|d| d["id"].as_i64() != Some(tid));
                            }
                        } else {
                            ds.lock().unwrap().clear();
                        }
                    }
                    ("204 No Content", String::new())
                } else {
                    (
                        "404 Not Found",
                        r#"{"id":"not_found","message":"unknown"}"#.to_string(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // 1) [B09] execute_do_up 必须忽略已存在的旧 active 实例 5999，只等待并落库本次创建的 2 台新 ID
    let logger_up = make_test_logger(&core).await;
    let cancel_ok = CancellationToken::new();
    let up_res = core
        .execute_do_up(
            DoPoolUpInput {
                account_ids: vec![acc_id.clone()],
                count_mode: "uniform".into(),
                count_per_account: 2,
                total_count: 0,
                tag: None,
                region_override: None,
                size_override: None,
                use_cloud_init_override: Some(true),
                auto_import_proxies: false,
                import_hy2: false,
                auto_sync_clash: false,
                clash_sync_mode: None,
            },
            &logger_up,
            &cancel_ok,
            Some(&api_base),
        )
        .await
        .unwrap();
    assert!(up_res.unwrap_or_default().contains("2/2"));
    assert!(up_poll_count.load(Ordering::SeqCst) >= 2);
    let stored_after_up = core.lock_repo().unwrap().do_droplets_all().unwrap();
    assert_eq!(stored_after_up.len(), 2);
    assert!(stored_after_up.iter().all(|d| d.droplet_id != "5999"));

    // 2) [B06] 预先取消的令牌进入 execute_do_down (by_tag) 必须发出 0 次 DELETE
    let logger_c = make_test_logger(&core).await;
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let down_c = core
        .execute_do_down(
            DoPoolDownInput {
                mode: "by_tag".into(),
                account_ids: vec![acc_id.clone()],
                ..Default::default()
            },
            &logger_c,
            &pre_cancelled,
            Some(&api_base),
        )
        .await;
    assert!(down_c.is_err());
    assert_eq!(delete_count.load(Ordering::SeqCst), 0);

    // 3) [B07] 构建母机快照全部返回 422 时必须报错，严禁返回“全部已有快照”
    fail_post_422.store(true, Ordering::SeqCst);
    let logger_b = make_test_logger(&core).await;
    let build_err = core
        .execute_do_build_snapshots(
            DoPoolBuildSnapshotsInput {
                account_ids: vec![acc_id.clone()],
                force: false,
                region_override: None,
            },
            &logger_b,
            &cancel_ok,
            Some(&api_base),
        )
        .await;
    assert!(build_err.is_err());
    fail_post_422.store(false, Ordering::SeqCst);

    // 4) [B11] 换 IP 缺少所需快照时必须在发出 DELETE 之前直接报错，绝不先销毁旧机
    let d_snap_only = super::api::DoApiDroplet {
        id: 7777,
        name: "vpn-snap-only".into(),
        status: "active".into(),
        size_slug: "s-1vcpu-512mb-10gb".into(),
        region: super::api::DoApiRegion {
            slug: "fra1".into(),
        },
        networks: super::api::DoApiNetworks {
            v4: vec![super::api::DoApiNetworkV4 {
                ip_address: "198.51.100.70".into(),
                kind: "public".into(),
            }],
        },
        tags: vec!["vpn-pool".into()],
        created_at: Some("2026-12-21T00:00:00Z".into()),
    };
    {
        let repo = core.lock_repo().unwrap();
        repo.do_upsert_droplet(&acc_id, &d_snap_only, false, Some(&pid), false)
            .unwrap();
    }
    let del_before_b11 = delete_count.load(Ordering::SeqCst);
    let logger_r1 = make_test_logger(&core).await;
    let rec_err = core
        .execute_do_recreate_droplet(
            DoPoolRecreateDropletInput {
                account_id: acc_id.clone(),
                droplet_id: "7777".into(),
                sync_imported_proxy: false,
            },
            &logger_r1,
            &cancel_ok,
            Some(&api_base),
        )
        .await;
    assert!(rec_err.is_err());
    assert_eq!(delete_count.load(Ordering::SeqCst), del_before_b11);
    assert!(core
        .lock_repo()
        .unwrap()
        .do_droplets_all()
        .unwrap()
        .iter()
        .any(|d| d.droplet_id == "7777"));

    // 5) [B12] 已绑定分组的代理在换 IP 后保持原代理 ID 原位更新到新 IP，并迁移绑定到新实例
    let target_d = stored_after_up[0].clone();
    core.execute_do_import_proxies(
        DoPoolImportProxiesInput {
            droplets: vec![DoDropletRef {
                account_id: acc_id.clone(),
                droplet_id: target_d.droplet_id.clone(),
            }],
            vless: true,
            hy2: false,
        },
        None,
        &cancel_ok,
    )
    .await
    .unwrap();
    let old_vless_id = core
        .lock_repo()
        .unwrap()
        .do_droplets_all()
        .unwrap()
        .into_iter()
        .find(|d| d.droplet_id == target_d.droplet_id)
        .unwrap()
        .imported_vless_node_id
        .unwrap();
    // 让一个分组引用该代理节点（模拟已绑定分组）
    {
        let repo = core.lock_repo().unwrap();
        repo.connection()
            .execute(
                "INSERT INTO groups(id, sort_order, name, proxy_id, timezone, locale, timezone_manual)
                 VALUES ('grp_b12', 0, 'B12测试组', ?1, NULL, NULL, 0)",
                rusqlite::params![old_vless_id],
            )
            .unwrap();
    }
    let logger_r2 = make_test_logger(&core).await;
    let rec_ok = core
        .execute_do_recreate_droplet(
            DoPoolRecreateDropletInput {
                account_id: acc_id.clone(),
                droplet_id: target_d.droplet_id.clone(),
                sync_imported_proxy: true,
            },
            &logger_r2,
            &cancel_ok,
            Some(&api_base),
        )
        .await
        .unwrap();
    assert!(rec_ok.unwrap_or_default().contains("换 IP 完成"));
    let updated_droplets = core.lock_repo().unwrap().do_droplets_all().unwrap();
    let new_holder = updated_droplets
        .iter()
        .find(|d| d.imported_vless_node_id.as_deref() == Some(old_vless_id.as_str()))
        .expect("新实例应继承原分组引用的 VLESS 代理 ID");
    assert_ne!(new_holder.droplet_id, target_d.droplet_id);
    let updated_proxy = core
        .lock_repo()
        .unwrap()
        .read_proxy_store()
        .unwrap()
        .nodes
        .into_iter()
        .find(|n| n.id == old_vless_id)
        .unwrap();
    assert_eq!(
        updated_proxy.raw["server"].as_str(),
        new_holder.public_ipv4.as_deref()
    );

    // 6) [B04] Down 删除返回 204 但复核返回 403 时，严禁宣告费用 $0/小时 且保留本地追踪缓存
    delete_count.store(0, Ordering::SeqCst);
    fail_verify_403.store(true, Ordering::SeqCst);
    let logger_d403 = make_test_logger(&core).await;
    let _ = core
        .execute_do_down(
            DoPoolDownInput {
                mode: "by_tag".into(),
                account_ids: vec![acc_id.clone()],
                ..Default::default()
            },
            &logger_d403,
            &cancel_ok,
            Some(&api_base),
        )
        .await
        .unwrap();
    let log_text = logger_d403.text();
    assert!(
        !log_text.contains("$0/小时"),
        "复核失败不得误报 $0/小时：{log_text}"
    );
    assert!(log_text.contains("复核失败"));
    assert!(!core
        .lock_repo()
        .unwrap()
        .do_droplets_all()
        .unwrap()
        .is_empty());

    // 7) [B14] 账号绑定不可用代理节点时，account_proxy 模式必须明确报错而不静默直连
    {
        let mut settings = core.do_pool_state().unwrap().settings;
        settings.api_network_mode = "account_proxy".into();
        core.do_pool_save_settings(settings).unwrap();
        let acc_view = core.do_pool_state().unwrap().accounts[0].clone();
        core.do_account_save(DoAccountSave {
            id: Some(acc_view.id),
            name: acc_view.name,
            api_token: None,
            clear_api_token: false,
            enabled: acc_view.enabled,
            lifecycle_status: acc_view.lifecycle_status,
            region: acc_view.region,
            size: acc_view.size,
            snapshot_mode: acc_view.snapshot_mode,
            pinned_snapshot_id: acc_view.pinned_snapshot_id,
            default_count: acc_view.default_count,
            browser_engine: acc_view.browser_engine,
            proxy_id: Some("custom_missing_proxy_id".into()),
            timezone_mode: acc_view.timezone_mode,
            locale_mode: acc_view.locale_mode,
            timezone: acc_view.timezone,
            locale: acc_view.locale,
            note: acc_view.note,
        })
        .unwrap();
    }
    let logger_b14 = make_test_logger(&core).await;
    let b14_err = core
        .execute_do_sync(
            DoPoolSyncInput {
                account_ids: vec![acc_id.clone()],
                tag: None,
            },
            &logger_b14,
            &cancel_ok,
            None,
        )
        .await;
    assert!(b14_err.is_err());

    server.abort();
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn followups_cloud_init_default_region_override_and_f1_f4_f11_f12_status_msg() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let (root, core) = temp_core("do-pool-followups");
    let _preset = core
        .do_pool_create_preset_local(DoPoolPresetCreateLocal {
            name: "默认预设".into(),
            base_image: String::new(),
            vless_port: 56702,
            hy2_port: 443,
            sni_domain: "aws.amazon.com".into(),
            activate: true,
        })
        .unwrap();

    // 1) 免快照 cloud_init 作为默认选项（新增留空 snapshot_mode & JSON 导入空 snapshotId）
    let st_default = core
        .do_account_save(DoAccountSave {
            name: "do-default-ci".into(),
            api_token: Some("dop_v1_def_ci_1111".into()),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sgp1".into(),
            snapshot_mode: String::new(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            default_count: Some(2),
            ..Default::default()
        })
        .unwrap();
    let acc1 = st_default
        .accounts
        .iter()
        .find(|a| a.name == "do-default-ci")
        .unwrap()
        .clone();
    assert_eq!(acc1.snapshot_mode, "cloud_init");

    let json_imp = serde_json::json!({
        "accounts": [
            { "name": "do-f1-b", "token": "dop_v1_f1_b_2222", "region": "sgp1", "count": 2 },
            { "name": "do-f1-c", "token": "dop_v1_f1_c_3333", "region": "sgp1", "count": 2 },
            { "name": "do-f4-close", "token": "dop_v1_f4_close_4444", "region": "sgp1", "count": 1 }
        ]
    })
    .to_string();
    core.do_pool_import_json(DoPoolImportJsonInput {
        json_text: json_imp,
        import_preset: false,
        preset_name: None,
        overwrite_existing: false,
    })
    .unwrap();
    let all_accs = core.do_pool_state().unwrap().accounts;
    let acc2 = all_accs
        .iter()
        .find(|a| a.name == "do-f1-b")
        .unwrap()
        .clone();
    let acc3 = all_accs
        .iter()
        .find(|a| a.name == "do-f1-c")
        .unwrap()
        .clone();
    let acc4 = all_accs
        .iter()
        .find(|a| a.name == "do-f4-close")
        .unwrap()
        .clone();
    assert_eq!(acc2.snapshot_mode, "cloud_init");

    // 2) [F4] 普通编辑设为 closed 禁止传入新 Token 且必须自动清除已有 Token
    assert!(core
        .do_account_save(DoAccountSave {
            id: Some(acc4.id.clone()),
            name: acc4.name.clone(),
            api_token: Some("dop_v1_should_fail".into()),
            clear_api_token: false,
            enabled: false,
            lifecycle_status: "closed".into(),
            region: acc4.region.clone(),
            size: acc4.size.clone(),
            snapshot_mode: acc4.snapshot_mode.clone(),
            pinned_snapshot_id: acc4.pinned_snapshot_id.clone(),
            default_count: acc4.default_count,
            browser_engine: acc4.browser_engine.clone(),
            proxy_id: acc4.proxy_id.clone(),
            timezone_mode: acc4.timezone_mode.clone(),
            locale_mode: acc4.locale_mode.clone(),
            timezone: acc4.timezone.clone(),
            locale: acc4.locale.clone(),
            note: acc4.note.clone(),
        })
        .is_err());
    let st_closed = core
        .do_account_save(DoAccountSave {
            id: Some(acc4.id.clone()),
            name: acc4.name.clone(),
            api_token: None,
            clear_api_token: false,
            enabled: true,
            lifecycle_status: "closed".into(),
            region: acc4.region.clone(),
            size: acc4.size.clone(),
            snapshot_mode: acc4.snapshot_mode.clone(),
            pinned_snapshot_id: acc4.pinned_snapshot_id.clone(),
            default_count: acc4.default_count,
            browser_engine: acc4.browser_engine.clone(),
            proxy_id: acc4.proxy_id.clone(),
            timezone_mode: acc4.timezone_mode.clone(),
            locale_mode: acc4.locale_mode.clone(),
            timezone: acc4.timezone.clone(),
            locale: acc4.locale.clone(),
            note: acc4.note.clone(),
        })
        .unwrap();
    let closed_view = st_closed.accounts.iter().find(|a| a.id == acc4.id).unwrap();
    assert_eq!(closed_view.lifecycle_status, "closed");
    assert!(!closed_view.enabled);
    assert!(!closed_view.has_api_token);

    // 3) [F11] 目标账号全无 Token 时 by_tag Down 必须报错，绝不伪报 $0/小时
    let logger_empty = make_test_logger(&core).await;
    let cancel_ok = CancellationToken::new();
    let empty_down = core
        .execute_do_down(
            DoPoolDownInput {
                mode: "by_tag".into(),
                account_ids: vec![acc4.id.clone()],
                ..Default::default()
            },
            &logger_empty,
            &cancel_ok,
            None,
        )
        .await;
    assert!(empty_down.is_err());
    assert!(!logger_empty.text().contains("$0/小时"));

    // 启动 Mock Server 验证：[F1] 失败补位 + 临时统一区域 region_override + #4 status_message + [F11] 复核中取消 + [F12] 按 run_id 取消
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}/v2");
    let next_id = Arc::new(AtomicUsize::new(8500));
    let seen_regions = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let created_by_token = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
        String,
        Vec<serde_json::Value>,
    >::new()));
    let cancel_on_verify = Arc::new(AtomicBool::new(false));
    let verify_cancel_tok: Arc<std::sync::Mutex<Option<CancellationToken>>> =
        Arc::new(std::sync::Mutex::new(None));
    let hold_down_get = Arc::new(AtomicBool::new(false));
    let down_get_arrived = Arc::new(Notify::new());
    let down_get_release = Arc::new(Notify::new());

    let srv_nid = Arc::clone(&next_id);
    let srv_regs = Arc::clone(&seen_regions);
    let srv_ds = Arc::clone(&created_by_token);
    let srv_cov = Arc::clone(&cancel_on_verify);
    let srv_vct = Arc::clone(&verify_cancel_tok);
    let srv_hold = Arc::clone(&hold_down_get);
    let srv_arr = Arc::clone(&down_get_arrived);
    let srv_rel = Arc::clone(&down_get_release);

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let nid = Arc::clone(&srv_nid);
            let regs = Arc::clone(&srv_regs);
            let ds = Arc::clone(&srv_ds);
            let cov = Arc::clone(&srv_cov);
            let vct = Arc::clone(&srv_vct);
            let hold = Arc::clone(&srv_hold);
            let arr = Arc::clone(&srv_arr);
            let rel = Arc::clone(&srv_rel);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let req_body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let auth = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("authorization") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default();

                let (status, body) = if method == "GET" && path == "/v2/account" {
                    (
                        "200 OK",
                        r#"{"account":{"email":"warn@example.com","droplet_limit":10,"status":"warning","status_message":"Your billing card expires soon."}}"#
                            .to_string(),
                    )
                } else if method == "GET" && path == "/v2/customers/my/balance" {
                    ("200 OK", r#"{"account_balance":"-5.00"}"#.to_string())
                } else if method == "GET" && path.starts_with("/v2/snapshots") {
                    ("200 OK", r#"{"snapshots":[]}"#.to_string())
                } else if method == "POST" && path == "/v2/droplets" {
                    let parsed: serde_json::Value =
                        serde_json::from_str(req_body).unwrap_or_default();
                    let reg = parsed["region"].as_str().unwrap_or("").to_string();
                    regs.lock().unwrap().push(reg.clone());
                    // acc1 故意返回 422 配额不足，触发 [F1] 自动向 acc3 补位
                    if auth.contains("dop_v1_def_ci_1111") {
                        (
                            "422 Unprocessable Entity",
                            r#"{"id":"unprocessable_entity","message":"droplet limit exceeded"}"#
                                .to_string(),
                        )
                    } else {
                        let tags = parsed["tags"].clone();
                        let names = parsed["names"].as_array().cloned().unwrap_or_default();
                        let mut out = Vec::new();
                        let mut map = ds.lock().unwrap();
                        let list = map.entry(auth.clone()).or_default();
                        for nm in names {
                            let id = nid.fetch_add(1, Ordering::SeqCst) as i64 + 1;
                            let d = serde_json::json!({
                                "id": id,
                                "name": nm.as_str().unwrap_or("n"),
                                "status": "active",
                                "size_slug": "s-1vcpu-512mb-10gb",
                                "region": {"slug": reg},
                                "networks": {"v4": [{"ip_address": format!("203.0.113.{}", (id % 200) + 1), "type": "public"}]},
                                "tags": tags,
                                "created_at": "2026-12-21T00:00:00Z"
                            });
                            list.push(d.clone());
                            out.push(d);
                        }
                        (
                            "202 Accepted",
                            serde_json::json!({"droplets": out}).to_string(),
                        )
                    }
                } else if method == "GET" && path.starts_with("/v2/droplets/") {
                    // 复核 GET 期间触发取消 [F11]
                    if cov.load(Ordering::SeqCst) {
                        if let Some(tok) = vct.lock().unwrap().as_ref() {
                            tok.cancel();
                        }
                    }
                    (
                        "404 Not Found",
                        r#"{"id":"not_found","message":"gone"}"#.to_string(),
                    )
                } else if method == "GET" && path.starts_with("/v2/droplets") {
                    if hold.load(Ordering::SeqCst) {
                        arr.notify_waiters();
                        while hold.load(Ordering::SeqCst) {
                            rel.notified().await;
                        }
                    }
                    if path.contains("vpn-mother-tmp") {
                        ("200 OK", r#"{"droplets":[]}"#.to_string())
                    } else {
                        let list = ds.lock().unwrap().get(&auth).cloned().unwrap_or_default();
                        ("200 OK", serde_json::json!({"droplets": list}).to_string())
                    }
                } else if method == "DELETE" && path.starts_with("/v2/droplets") {
                    ds.lock().unwrap().remove(&auth);
                    ("204 No Content", String::new())
                } else {
                    (
                        "404 Not Found",
                        r#"{"id":"not_found","message":"unknown"}"#.to_string(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // 4) #4 同步云端状态日志必须透传 DigitalOcean 官方 status_message
    let logger_sync = make_test_logger(&core).await;
    core.execute_do_sync(
        DoPoolSyncInput {
            account_ids: vec![acc2.id.clone()],
            tag: None,
        },
        &logger_sync,
        &cancel_ok,
        Some(&api_base),
    )
    .await
    .unwrap();
    assert!(logger_sync
        .text()
        .contains("Your billing card expires soon."));

    // 5) [F1] + 临时统一区域 region_override：总台数=4，acc1 失败后自动补位到 acc3，且全走 fra1
    let logger_up = make_test_logger(&core).await;
    let up_sum = core
        .execute_do_up(
            DoPoolUpInput {
                account_ids: vec![acc1.id.clone(), acc2.id.clone(), acc3.id.clone()],
                count_mode: "total".into(),
                total_count: 4,
                count_per_account: 0,
                tag: None,
                region_override: Some("fra1".into()),
                size_override: None,
                use_cloud_init_override: None,
                auto_import_proxies: false,
                import_hy2: false,
                auto_sync_clash: false,
                clash_sync_mode: None,
            },
            &logger_up,
            &cancel_ok,
            Some(&api_base),
        )
        .await
        .unwrap();
    assert!(up_sum.unwrap_or_default().contains("4/4"));
    assert!(seen_regions.lock().unwrap().iter().all(|r| r == "fra1"));
    let created_all = core.lock_repo().unwrap().do_droplets_all().unwrap();
    assert_eq!(created_all.len(), 4);
    assert!(created_all.iter().all(|d| d.region == "fra1"));
    assert!(created_all.iter().any(|d| d.account_id == acc2.id));
    assert!(created_all.iter().any(|d| d.account_id == acc3.id));

    // 6) [F11] 精准 Down 在复核 GET 期间收到取消，应仍清理确认消失的缓存且最终返回 CANCELLED（不误报 $0/小时）
    let victim = created_all[0].clone();
    let verify_cancel = CancellationToken::new();
    *verify_cancel_tok.lock().unwrap() = Some(verify_cancel.clone());
    cancel_on_verify.store(true, Ordering::SeqCst);
    let logger_vc = make_test_logger(&core).await;
    let vc_res = core
        .execute_do_down(
            DoPoolDownInput {
                mode: "by_droplets".into(),
                droplets: vec![DoDropletRef {
                    account_id: victim.account_id.clone(),
                    droplet_id: victim.droplet_id.clone(),
                }],
                ..Default::default()
            },
            &logger_vc,
            &verify_cancel,
            Some(&api_base),
        )
        .await;
    assert_eq!(vc_res.unwrap_err().code, crate::error::codes::CANCELLED);
    assert!(!logger_vc.text().contains("$0/小时"));
    assert!(!core
        .lock_repo()
        .unwrap()
        .do_droplets_all()
        .unwrap()
        .iter()
        .any(|d| d.droplet_id == victim.droplet_id));
    cancel_on_verify.store(false, Ordering::SeqCst);

    // 7) [F12] 传真实 OperationDto.id 调用 do_pool_cancel_run 必须能取消活动任务
    hold_down_get.store(true, Ordering::SeqCst);
    let op_dto = core
        .do_pool_start_down_with_base(
            DoPoolDownInput {
                mode: "by_tag".into(),
                account_ids: vec![acc2.id.clone()],
                ..Default::default()
            },
            api_base.clone(),
        )
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        down_get_arrived.notified(),
    )
    .await
    .expect("Down 请求应抵达 Mock");
    core.do_pool_cancel_run(op_dto.id.clone());
    hold_down_get.store(false, Ordering::SeqCst);
    down_get_release.notify_waiters();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !core.do_pool.active_actions().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Down 任务应被取消并结束");
    let run_rec = core
        .do_pool_state()
        .unwrap()
        .runs
        .into_iter()
        .find(|r| r.id == op_dto.id)
        .expect("应找到对应任务历史记录");
    assert_eq!(run_rec.status, "cancelled");

    server.abort();
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn b05_r2_json_import_blocked_during_queued_down_prevents_cross_account_delete() {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    let (root, core) = temp_core("do-pool-b05-r2");
    let mut acc_ids = Vec::new();
    for i in 1..=7 {
        let st = core
            .do_account_save(DoAccountSave {
                name: format!("do-q-{i}"),
                api_token: Some(format!("dop_v1_orig_token_{i:02}_aaaa")),
                enabled: true,
                lifecycle_status: "active".into(),
                region: "sgp1".into(),
                snapshot_mode: "cloud_init".into(),
                browser_engine: "chrome".into(),
                timezone_mode: "auto".into(),
                locale_mode: "auto".into(),
                ..Default::default()
            })
            .unwrap();
        let created_id = st
            .accounts
            .into_iter()
            .find(|a| a.name == format!("do-q-{i}"))
            .unwrap()
            .id;
        acc_ids.push(created_id);
    }

    // 启动本机回环 Mock：扣留前 6 个并发 GET（并发上限=6），使第 7 个账号处于排队等待状态
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}/v2");

    let in_flight_first_six = Arc::new(AtomicUsize::new(0));
    let six_arrived = Arc::new(Notify::new());
    let release_gate = Arc::new(Notify::new());
    let gate_released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deleted_tokens = Arc::new(std::sync::Mutex::new(HashSet::<String>::new()));
    let recorded_reqs = Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));

    let srv_cnt = Arc::clone(&in_flight_first_six);
    let srv_six = Arc::clone(&six_arrived);
    let srv_rel = Arc::clone(&release_gate);
    let srv_flag = Arc::clone(&gate_released);
    let srv_del = Arc::clone(&deleted_tokens);
    let srv_log = Arc::clone(&recorded_reqs);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let cnt = Arc::clone(&srv_cnt);
            let six = Arc::clone(&srv_six);
            let rel = Arc::clone(&srv_rel);
            let flag = Arc::clone(&srv_flag);
            let del = Arc::clone(&srv_del);
            let log = Arc::clone(&srv_log);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 32768];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();
                let auth = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("authorization") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default();

                log.lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), auth.clone()));

                let (status, body) = if method == "GET" && path.starts_with("/v2/droplets") {
                    if !flag.load(Ordering::SeqCst) {
                        let seen = cnt.fetch_add(1, Ordering::SeqCst) + 1;
                        if seen == 6 {
                            six.notify_waiters();
                        }
                        if seen <= 6 {
                            while !flag.load(Ordering::SeqCst) {
                                rel.notified().await;
                            }
                        }
                    }
                    let already_deleted = del.lock().unwrap().contains(&auth);
                    if already_deleted {
                        ("200 OK", r#"{"droplets":[]}"#.to_string())
                    } else {
                        let id = 9100 + (auth.bytes().fold(0i64, |a, b| a + b as i64) % 500);
                        (
                            "200 OK",
                            serde_json::json!({
                                "droplets": [{
                                    "id": id,
                                    "name": "vpn-q-node",
                                    "status": "active",
                                    "size_slug": "s-1vcpu-512mb-10gb",
                                    "region": {"slug": "sgp1"},
                                    "networks": {"v4": [{"ip_address": "198.51.100.55", "type": "public"}]},
                                    "tags": ["vpn-pool"],
                                    "created_at": "2026-12-21T00:00:00Z"
                                }]
                            })
                            .to_string(),
                        )
                    }
                } else if method == "DELETE" && path.starts_with("/v2/droplets") {
                    del.lock().unwrap().insert(auth.clone());
                    ("204 No Content", String::new())
                } else {
                    (
                        "404 Not Found",
                        r#"{"id":"not_found","message":"unknown"}"#.to_string(),
                    )
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // 通过真实入口 spawn_do_operation 启动 7 账号按标签全量 Down
    let _op = core
        .do_pool_start_down_with_base(
            DoPoolDownInput {
                mode: "by_tag".into(),
                account_ids: vec![],
                tag: None,
                droplets: vec![],
                include_temp_mothers: false,
                remove_imported_proxies: false,
            },
            api_base,
        )
        .unwrap();

    // 等待首批 6 个请求全部抵达并被闸门扣留（此时第 7 个账号正在等待并发许可）
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while in_flight_first_six.load(Ordering::SeqCst) < 6 {
            six_arrived.notified().await;
        }
    })
    .await
    .expect("应有 6 个并发请求同时在途");

    // 全部 7 个账号均处于 busy 状态
    for aid in &acc_ids {
        assert!(core.do_pool.is_account_busy(aid));
    }

    // 活跃 Down 期间尝试通过同名 JSON 覆盖修改全部账号 Token 及默认标签，必须被后端互斥拒绝！
    let hijacked_token = "dop_v1_OTHER_ACCOUNT_B_9999";
    let hijack_json = serde_json::json!({
        "defaultTag": "hijacked-tag",
        "accounts": (1..=7).map(|i| serde_json::json!({
            "name": format!("do-q-{i}"),
            "token": hijacked_token,
            "region": "sgp1"
        })).collect::<Vec<_>>()
    })
    .to_string();

    let import_during_down = core.do_pool_import_json(DoPoolImportJsonInput {
        json_text: hijack_json,
        import_preset: false,
        preset_name: None,
        overwrite_existing: true,
    });
    assert!(
        import_during_down.is_err(),
        "活跃 Down 任务期间必须拒绝 JSON 导入覆盖"
    );

    // 验证 settings 与所有账号原始 Token 均未被提前修改
    assert_eq!(
        core.do_pool_state().unwrap().settings.default_tag,
        "vpn-pool"
    );
    {
        let repo = core.lock_repo().unwrap();
        for (idx, aid) in acc_ids.iter().enumerate() {
            let tok = repo.do_account_token(aid, &core.sealing).unwrap();
            assert_eq!(tok, format!("dop_v1_orig_token_{:02}_aaaa", idx + 1));
        }
    }

    // 释放闸门并等待 7 账号 Down 任务彻底结束
    gate_released.store(true, Ordering::SeqCst);
    release_gate.notify_waiters();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !core.do_pool.active_actions().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Down 任务应在超时内结束并释放占位");

    // 校验所有发出的 GET / DELETE / 复核请求均未使用替换凭据，且 7 个原账号均正常删除
    let reqs = recorded_reqs.lock().unwrap().clone();
    assert!(
        reqs.iter()
            .all(|(_, _, auth)| !auth.contains(hijacked_token)),
        "任何请求均不得使用被拦截的替换凭据：{reqs:?}"
    );
    let delete_auths: HashSet<String> = reqs
        .iter()
        .filter(|(m, p, _)| m == "DELETE" && p.starts_with("/v2/droplets"))
        .map(|(_, _, a)| a.clone())
        .collect();
    assert_eq!(delete_auths.len(), 7, "7 个原账号应各自发出一次 DELETE");

    // 任务结束后：畸形 JSON 失败路径也必须正确释放短时写占位
    assert!(core
        .do_pool_import_json(DoPoolImportJsonInput {
            json_text: "{not-json".into(),
            import_preset: false,
            preset_name: None,
            overwrite_existing: false,
        })
        .is_err());
    assert!(core.do_pool.active_actions().is_empty());

    // 任务结束后正常 JSON 覆盖导入恢复可用
    let ok_json = serde_json::json!({
        "accounts": [
            { "name": "do-q-7", "token": "dop_v1_after_done_token_7777", "region": "fra1" }
        ]
    })
    .to_string();
    let res = core
        .do_pool_import_json(DoPoolImportJsonInput {
            json_text: ok_json,
            import_preset: false,
            preset_name: None,
            overwrite_existing: true,
        })
        .unwrap();
    assert_eq!(res.updated_accounts, 1);
    assert!(core.do_pool.active_actions().is_empty());
    let updated_tok = core
        .lock_repo()
        .unwrap()
        .do_account_token(&acc_ids[6], &core.sealing)
        .unwrap();
    assert_eq!(updated_tok, "dop_v1_after_done_token_7777");

    server.abort();
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn do_pool_catalog_sync_fetch_and_size_override() {
    let (root, core) = temp_core("do-pool-catalog");
    core.do_pool_create_preset_local(DoPoolPresetCreateLocal {
        name: "catalog-preset".into(),
        base_image: "debian-13-x64".into(),
        vless_port: 56702,
        hy2_port: 443,
        sni_domain: "aws.amazon.com".into(),
        activate: true,
    })
    .unwrap();

    let st = core
        .do_account_save(DoAccountSave {
            name: "do-sfo".into(),
            api_token: Some("dop_v1_catalog_saved_1111".into()),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sfo3".into(),
            size: "".into(),
            snapshot_mode: "cloud_init".into(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            default_count: Some(1),
            ..Default::default()
        })
        .unwrap();
    let acc_id = st.accounts[0].id.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let api_base = format!("http://{addr}/v2");
    let created_payloads = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let srv_payloads = Arc::clone(&created_payloads);
    let base_for_links = api_base.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let payloads = Arc::clone(&srv_payloads);
            let links_base = base_for_links.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 32768];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let auth = req
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("authorization") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default();
                let body_val: serde_json::Value = req
                    .split_once("\r\n\r\n")
                    .and_then(|(_, b)| serde_json::from_str(b).ok())
                    .unwrap_or_default();

                let (status, body) = if method == "GET" && path == "/v2/account" {
                    (
                        "200 OK",
                        r#"{"account":{"email":"sfo@example.com","droplet_limit":10,"status":"active"}}"#
                            .to_string(),
                    )
                } else if method == "GET" && path == "/v2/customers/my/balance" {
                    ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                } else if method == "GET" && path.starts_with("/v2/snapshots") {
                    ("200 OK", r#"{"snapshots":[]}"#.to_string())
                } else if method == "GET" && path.starts_with("/v2/regions") {
                    if path.contains("?page=2") {
                        (
                            "200 OK",
                            r#"{"regions":[
                                {"slug":"sfo3","name":"San Francisco 3","available":true,"sizes":["s-1vcpu-1gb","so1_5-2vcpu-16gb"]},
                                {"slug":"sfo1","name":null,"available":false,"sizes":null}
                            ]}"#
                            .to_string(),
                        )
                    } else {
                        let next_url = format!("{links_base}/regions?page=2");
                        (
                            "200 OK",
                            serde_json::json!({
                                "regions": [
                                    {
                                        "slug": "sfo2",
                                        "name": "San Francisco 2",
                                        "available": true,
                                        "sizes": ["s-1vcpu-1gb"]
                                    },
                                    {
                                        "slug": "sgp1",
                                        "name": "Singapore 1",
                                        "available": true,
                                        "sizes": ["s-1vcpu-512mb-10gb", "s-1vcpu-1gb"]
                                    }
                                ],
                                "links": { "pages": { "next": next_url } }
                            })
                            .to_string(),
                        )
                    }
                } else if method == "GET" && path.starts_with("/v2/sizes") {
                    if auth.contains("dop_v1_preview_only_2222") {
                        (
                            "200 OK",
                            r#"{"sizes":[
                                {"slug":"s-1vcpu-2gb","memory":2048,"vcpus":1,"disk":50,"transfer":2.0,"price_monthly":12.0,"price_hourly":0.01786,"regions":["sfo2","sfo3"],"available":true,"description":"Basic"}
                            ]}"#
                            .to_string(),
                        )
                    } else {
                        (
                            "200 OK",
                            r#"{"sizes":[
                                {"slug":"so1_5-2vcpu-16gb","memory":16384,"vcpus":2,"disk":450,"transfer":null,"price_monthly":131.0,"price_hourly":0.19494,"regions":["sfo3"],"available":true,"description":null},
                                {"slug":"s-1vcpu-1gb","memory":1024,"vcpus":1,"disk":25,"transfer":1.0,"price_monthly":6.0,"price_hourly":0.00893,"regions":["sgp1","sfo2","sfo3"],"available":true,"description":"Basic"},
                                {"slug":"s-1vcpu-512mb-10gb","memory":512,"vcpus":1,"disk":10,"transfer":0.5,"price_monthly":4.0,"price_hourly":0.00595,"regions":["sgp1"],"available":true,"description":"Basic"}
                            ]}"#
                            .to_string(),
                        )
                    }
                } else if method == "POST" && path == "/v2/droplets" {
                    payloads.lock().unwrap().push(body_val.clone());
                    let sz = body_val["size"].as_str().unwrap_or("");
                    let reg = body_val["region"].as_str().unwrap_or("");
                    if reg == "sfo3" && sz == "s-1vcpu-512mb-10gb" {
                        (
                            "422 Unprocessable Entity",
                            r#"{"id":"unprocessable_entity","message":"Size is not available in this region."}"#
                                .to_string(),
                        )
                    } else {
                        (
                            "202 Accepted",
                            serde_json::json!({
                                "droplets": [{
                                    "id": 7701,
                                    "name": "vpn-do-sfo-001",
                                    "status": "active",
                                    "size_slug": sz,
                                    "region": {"slug": reg},
                                    "networks": {"v4": [{"ip_address": "198.51.100.77", "type": "public"}]},
                                    "tags": body_val["tags"],
                                    "created_at": "2026-12-25T10:00:00Z"
                                }]
                            })
                            .to_string(),
                        )
                    }
                } else if method == "GET" && path.starts_with("/v2/droplets") {
                    if path.contains("batch-") {
                        (
                            "200 OK",
                            r#"{"droplets":[{"id":7701,"name":"vpn-do-sfo-001","status":"active","size_slug":"s-1vcpu-1gb","region":{"slug":"sfo3"},"networks":{"v4":[{"ip_address":"198.51.100.77","type":"public"}]},"tags":["vpn-pool","batch-test"]}]}"#
                                .to_string(),
                        )
                    } else {
                        ("200 OK", r#"{"droplets":[]}"#.to_string())
                    }
                } else {
                    ("404 Not Found", r#"{"message":"not found"}"#.to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    // 1) sync 自动分页拉取 /v2/regions 与 /v2/sizes 并落库，可用区在前、机型按月费升序
    let logger_sync = make_test_logger(&core).await;
    let cancel = CancellationToken::new();
    core.execute_do_sync(
        DoPoolSyncInput {
            account_ids: vec![acc_id.clone()],
            tag: None,
        },
        &logger_sync,
        &cancel,
        Some(&api_base),
    )
    .await
    .unwrap();
    let acc_view = core.do_pool_state().unwrap().accounts.remove(0);
    let cat = acc_view.catalog.expect("同步后应持久化账号级目录缓存");
    let reg_slugs: Vec<&str> = cat.regions.iter().map(|r| r.slug.as_str()).collect();
    assert_eq!(reg_slugs, vec!["sfo2", "sfo3", "sgp1", "sfo1"]);
    assert!(!cat.regions[3].available);
    let size_slugs: Vec<&str> = cat.sizes.iter().map(|s| s.slug.as_str()).collect();
    assert_eq!(
        size_slugs,
        vec!["s-1vcpu-512mb-10gb", "s-1vcpu-1gb", "so1_5-2vcpu-16gb"]
    );
    assert!(logger_sync.text().contains("可用区 3"));

    // 2) 未保存临时 Token 调用 fetch_catalog 返回实时目录且不覆盖已持久化账号缓存
    let preview_cat = core
        .execute_do_fetch_catalog(
            DoPoolFetchCatalogInput {
                account_id: Some(acc_id.clone()),
                api_token: Some("dop_v1_preview_only_2222".into()),
                proxy_id: None,
            },
            Some(&api_base),
        )
        .await
        .unwrap();
    assert_eq!(preview_cat.sizes.len(), 1);
    assert_eq!(preview_cat.sizes[0].slug, "s-1vcpu-2gb");
    let still_saved = core.do_pool_state().unwrap().accounts[0]
        .catalog
        .clone()
        .unwrap();
    assert_eq!(still_saved.sizes.len(), 3);

    // 3) 支持含下划线的真实 DO 机型 slug（如 so1_5-2vcpu-16gb）
    core.do_account_save(DoAccountSave {
        id: Some(acc_id.clone()),
        name: "do-sfo".into(),
        enabled: true,
        lifecycle_status: "active".into(),
        region: "sfo3".into(),
        size: "so1_5-2vcpu-16gb".into(),
        snapshot_mode: "cloud_init".into(),
        browser_engine: "chrome".into(),
        timezone_mode: "auto".into(),
        locale_mode: "auto".into(),
        default_count: Some(1),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        core.do_pool_state().unwrap().accounts[0].size,
        "so1_5-2vcpu-16gb"
    );

    // 4) DO 返回 size 在该区不可用时，错误提示包含可操作中文引导
    let client =
        super::api::DoApiClient::new("dop_v1_catalog_saved_1111", None, Some(&api_base)).unwrap();
    let err = client
        .create_droplets(
            &["test-bad-size".into()],
            "sfo3",
            "s-1vcpu-512mb-10gb",
            "debian-13-x64",
            &["vpn-pool".into()],
            None,
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("刷新地区/机型"));
    assert!(err.message.contains("sfo3"));
    assert!(err.message.contains("s-1vcpu-512mb-10gb"));

    // 5) Up 支持 size_override 覆盖账号/全局默认机型
    let logger_up = make_test_logger(&core).await;
    core.execute_do_up(
        DoPoolUpInput {
            account_ids: vec![acc_id.clone()],
            count_mode: "uniform".into(),
            count_per_account: 1,
            total_count: 0,
            tag: None,
            region_override: Some("sfo3".into()),
            size_override: Some("s-1vcpu-1gb".into()),
            use_cloud_init_override: Some(true),
            auto_import_proxies: false,
            import_hy2: false,
            auto_sync_clash: false,
            clash_sync_mode: None,
        },
        &logger_up,
        &cancel,
        Some(&api_base),
    )
    .await
    .unwrap();
    {
        let sent = created_payloads.lock().unwrap();
        assert_eq!(sent.last().unwrap()["size"], "s-1vcpu-1gb");
        assert_eq!(sent.last().unwrap()["region"], "sfo3");
    }

    // 6) 替换 Token 或注销归档应自动失效旧目录缓存，并发旧目录写回必须被 CAS 拦截，且已归档账号拒绝刷新目录
    let old_sealed = core
        .lock_repo()
        .unwrap()
        .do_account_sealed_token(&acc_id)
        .unwrap()
        .expect("原账号应有加密 Token");
    core.do_account_save(DoAccountSave {
        id: Some(acc_id.clone()),
        name: "do-sfo".into(),
        api_token: Some("dop_v1_replaced_token_3333".into()),
        enabled: true,
        lifecycle_status: "active".into(),
        region: "sfo3".into(),
        size: "s-1vcpu-1gb".into(),
        snapshot_mode: "cloud_init".into(),
        browser_engine: "chrome".into(),
        timezone_mode: "auto".into(),
        locale_mode: "auto".into(),
        default_count: Some(1),
        ..Default::default()
    })
    .unwrap();
    assert!(
        core.do_pool_state().unwrap().accounts[0].catalog.is_none(),
        "替换 API Token 后应清除旧账号目录缓存"
    );
    let stale_saved = core
        .lock_repo()
        .unwrap()
        .do_account_save_catalog_if_token_matches(&acc_id, &old_sealed, &cat)
        .unwrap();
    assert!(
        !stale_saved,
        "并发旧 Token 的目录结果不得写回已更换 Token 的账号"
    );
    assert!(core.do_pool_state().unwrap().accounts[0].catalog.is_none());

    // 7) build_snapshots 入口应同步拒绝非法 region_override
    let bad_snap_reg = core.do_pool_start_build_snapshots(DoPoolBuildSnapshotsInput {
        account_ids: vec![acc_id.clone()],
        force: false,
        region_override: Some("bad region!".into()),
    });
    assert!(bad_snap_reg.is_err());

    core.do_account_save(DoAccountSave {
        id: Some(acc_id.clone()),
        name: "do-sfo".into(),
        clear_api_token: true,
        enabled: false,
        lifecycle_status: "closed".into(),
        region: "sfo3".into(),
        size: "s-1vcpu-1gb".into(),
        snapshot_mode: "cloud_init".into(),
        browser_engine: "chrome".into(),
        timezone_mode: "auto".into(),
        locale_mode: "auto".into(),
        default_count: Some(1),
        ..Default::default()
    })
    .unwrap();
    let closed_err = core
        .execute_do_fetch_catalog(
            DoPoolFetchCatalogInput {
                account_id: Some(acc_id.clone()),
                api_token: None,
                proxy_id: None,
            },
            Some(&api_base),
        )
        .await
        .unwrap_err();
    assert!(closed_err.message.contains("已注销归档"));

    server.abort();
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn auto_down_fixed_times_validation_and_next_occurrence() {
    use super::auto_down::{build_auto_down_state, compute_next_fixed_occurrence};
    use super::store::validate_and_normalize_fixed_times;

    // 规范化：补零、去重、按时间升序排列
    let normalized = validate_and_normalize_fixed_times(&[
        "23:30".into(),
        "2:05".into(),
        "02:05".into(),
        "12:00".into(),
        "  ".into(),
    ])
    .unwrap();
    assert_eq!(normalized, vec!["02:05", "12:00", "23:30"]);

    // 拒绝非法时间格式与越界
    for bad in ["24:00", "12:60", "9:5", "-1:00", "abc", "12:00:00"] {
        assert!(
            validate_and_normalize_fixed_times(&[bad.into()]).is_err(),
            "应拒绝非法时间：{bad}"
        );
    }

    // 超过 48 个上限应拒绝
    let too_many: Vec<String> = (0..49)
        .map(|i| format!("{:02}:{:02}", i / 60, i % 60))
        .collect();
    assert!(validate_and_normalize_fixed_times(&too_many).is_err());

    // Asia/Shanghai (+08:00) 跨日与同日严格晚于语义
    let shanghai = jiff::tz::TimeZone::get("Asia/Shanghai").unwrap();
    let slots = vec!["02:00".into(), "14:30".into(), "23:30".into()];

    // 2026-12-25 01:59:59+08:00 -> 2026-12-25 02:00:00+08:00
    let t1: jiff::Timestamp = "2026-12-25T01:59:59+08:00".parse().unwrap();
    let (ms1, slot1) =
        compute_next_fixed_occurrence(&slots, t1.as_millisecond(), &shanghai).unwrap();
    assert_eq!(slot1, "02:00");
    assert_eq!(
        ms1,
        "2026-12-25T02:00:00+08:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond()
    );

    // 恰好在 23:30:00+08:00 -> 必须严格晚于，滚动到次日 02:00（防同分钟双触发）
    let t2: jiff::Timestamp = "2026-12-25T23:30:00+08:00".parse().unwrap();
    let (ms2, slot2) =
        compute_next_fixed_occurrence(&slots, t2.as_millisecond(), &shanghai).unwrap();
    assert_eq!(slot2, "02:00");
    assert_eq!(
        ms2,
        "2026-12-26T02:00:00+08:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond()
    );

    // America/New_York 夏令时跳变（2026-03-08 02:30 不存在 -> 顺延到 03:30 EDT）
    let ny = jiff::tz::TimeZone::get("America/New_York").unwrap();
    let spring_before: jiff::Timestamp = "2026-03-08T01:00:00-05:00".parse().unwrap();
    let (spring_ms, spring_slot) =
        compute_next_fixed_occurrence(&["02:30".into()], spring_before.as_millisecond(), &ny)
            .unwrap();
    assert_eq!(spring_slot, "02:30");
    assert_eq!(
        spring_ms,
        "2026-03-08T03:30:00-04:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond()
    );

    // America/New_York 秋季回拨（2026-11-01 01:30 出现两次 -> 首次触发后滚向次日，不双触发）
    let fall_first: jiff::Timestamp = "2026-11-01T01:30:00-04:00".parse().unwrap();
    let (fall_next_ms, _) =
        compute_next_fixed_occurrence(&["01:30".into()], fall_first.as_millisecond(), &ny).unwrap();
    assert_eq!(
        fall_next_ms,
        "2026-11-02T01:30:00-05:00"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond()
    );

    // 同时存在固定时间与更早的倒计时时，next_run_kind 应选较早者
    let row = super::store::RawDoAutoDownRow {
        fixed_times_enabled: true,
        fixed_times: vec!["23:30".into()],
        countdown_duration_minutes: Some(30),
        countdown_target_at: Some("2026-12-25T14:30:00Z".into()), // 22:30+08:00
        ..Default::default()
    };
    let now_for_state: jiff::Timestamp = "2026-12-25T22:00:00+08:00".parse().unwrap();
    let st = build_auto_down_state(&row, now_for_state.as_millisecond(), &shanghai, false);
    assert!(st.countdown_active);
    assert_eq!(st.next_run_kind.as_deref(), Some("countdown"));
    assert_eq!(st.next_fixed_slot.as_deref(), Some("23:30"));
}

#[test]
fn auto_down_schedule_and_countdown_persist_and_recover_across_restart() {
    let root = std::env::temp_dir().join(format!("do-auto-down-persist-{}", uuid::Uuid::new_v4()));
    let paths = AppPaths::from_roots(
        root.join("data"),
        root.join("config"),
        root.join("cache"),
        root.join("state"),
        true,
        None,
    );

    // 1) 启用固定时间但空列表必须拒绝
    let core1 = Arc::new(KeeperCore::open(&paths, Some("0.4.3".into())).unwrap());
    assert!(core1
        .do_pool_save_auto_down_schedule(DoPoolAutoDownScheduleInput {
            fixed_times_enabled: true,
            fixed_times: vec![],
            include_temp_mothers: true,
            remove_imported_proxies: true,
        })
        .is_err());

    // 保存多个固定时间并开启 60 分钟倒计时
    let saved = core1
        .do_pool_save_auto_down_schedule(DoPoolAutoDownScheduleInput {
            fixed_times_enabled: true,
            fixed_times: vec!["23:00".into(), "02:30".into(), "14:00".into()],
            include_temp_mothers: false,
            remove_imported_proxies: true,
        })
        .unwrap();
    assert_eq!(saved.fixed_times, vec!["02:30", "14:00", "23:00"]);
    assert!(saved.next_fixed_at.is_some());

    let cd = core1
        .do_pool_start_auto_down_countdown(DoPoolAutoDownCountdownInput {
            duration_minutes: 60,
            include_temp_mothers: None,
            remove_imported_proxies: None,
        })
        .unwrap();
    assert!(cd.countdown_active);
    assert!(!cd.include_temp_mothers); // 未显式传参时保留原选项
    let saved_target = cd.countdown_target_at.clone().unwrap();
    drop(core1);

    // 2) 未过期倒计时与固定时间在重启后完整保留
    let core2 = Arc::new(KeeperCore::open(&paths, Some("0.4.3".into())).unwrap());
    let state2 = core2.do_pool_state().unwrap();
    assert!(state2.auto_down.fixed_times_enabled);
    assert_eq!(
        state2.auto_down.fixed_times,
        vec!["02:30", "14:00", "23:00"]
    );
    assert!(state2.auto_down.countdown_active);
    assert_eq!(
        state2.auto_down.countdown_target_at.as_deref(),
        Some(saved_target.as_str())
    );

    // 手动写入一个应用关闭前已过期的倒计时，模拟关机错过
    {
        let repo = core2.lock_repo().unwrap();
        repo.connection()
            .execute(
                "UPDATE do_pool_auto_down SET countdown_target_at = '2020-01-01T00:00:00Z' WHERE singleton_id = 1",
                [],
            )
            .unwrap();
    }
    drop(core2);

    // 3) 重启恢复：过期倒计时必须被自动清除并记为 missed，绝不启动即误删
    let core3 = Arc::new(KeeperCore::open(&paths, Some("0.4.3".into())).unwrap());
    let state3 = core3.do_pool_state().unwrap();
    assert!(!state3.auto_down.countdown_active);
    assert!(state3.auto_down.countdown_target_at.is_none());
    assert_eq!(state3.auto_down.last_status.as_deref(), Some("missed"));
    assert!(state3
        .auto_down
        .last_summary
        .as_deref()
        .is_some_and(|s| s.contains("错过")));
    // 固定时间仍保留
    assert!(state3.auto_down.fixed_times_enabled);
    assert_eq!(state3.auto_down.fixed_times.len(), 3);

    drop(core3);
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn auto_down_scheduler_waits_for_busy_lease_then_deletes_all_and_records_success() {
    let (root, core) = temp_core("do-auto-down-live");

    // 准备一个含 API Token 的 DO 账号及 1 台运行中实例缓存
    core.do_account_save(DoAccountSave {
        name: "do-auto-test".into(),
        api_token: Some("dop_v1_auto_down_test_1234".into()),
        enabled: true,
        lifecycle_status: "active".into(),
        region: "sgp1".into(),
        snapshot_mode: "cloud_init".into(),
        browser_engine: "chrome".into(),
        timezone_mode: "auto".into(),
        locale_mode: "auto".into(),
        ..Default::default()
    })
    .unwrap();
    let acc_id = core.do_pool_state().unwrap().accounts[0].id.clone();

    {
        let repo = core.lock_repo().unwrap();
        let d = super::api::DoApiDroplet {
            id: 5501,
            name: "vpn-do-auto-001".into(),
            status: "active".into(),
            size_slug: "s-1vcpu-512mb-10gb".into(),
            region: super::api::DoApiRegion {
                slug: "sgp1".into(),
            },
            networks: super::api::DoApiNetworks {
                v4: vec![super::api::DoApiNetworkV4 {
                    ip_address: "203.0.113.55".into(),
                    kind: "public".into(),
                }],
            },
            tags: vec!["vpn-pool".into()],
            created_at: Some("2026-12-25T10:00:00Z".into()),
        };
        repo.do_upsert_droplet(&acc_id, &d, false, None, true)
            .unwrap();
    }

    // 轻量 Mock DO API：支持按 tag 查询与按 tag 一键删除
    let deleted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let delete_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let deleted_srv = Arc::clone(&deleted_flag);
    let calls_srv = Arc::clone(&delete_calls);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let deleted = Arc::clone(&deleted_srv);
            let calls = Arc::clone(&calls_srv);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let is_pool_tag =
                    first.contains("tag_name=vpn-pool") || first.contains("tag_name=vpn%2Dpool");
                let (status, body) = if first.starts_with("DELETE /v2/droplets?") && is_pool_tag {
                    deleted.store(true, std::sync::atomic::Ordering::SeqCst);
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ("204 No Content", String::new())
                } else if first.starts_with("GET /v2/droplets?") && is_pool_tag {
                    if deleted.load(std::sync::atomic::Ordering::SeqCst) {
                        ("200 OK", r#"{"droplets":[]}"#.to_string())
                    } else {
                        (
                            "200 OK",
                            serde_json::json!({
                                "droplets": [{
                                    "id": 5501,
                                    "name": "vpn-do-auto-001",
                                    "status": "active",
                                    "size_slug": "s-1vcpu-512mb-10gb",
                                    "region": { "slug": "sgp1" },
                                    "networks": { "v4": [{ "ip_address": "203.0.113.55", "type": "public" }] },
                                    "tags": ["vpn-pool"],
                                    "created_at": "2026-12-25T10:00:00Z"
                                }]
                            })
                            .to_string(),
                        )
                    }
                } else {
                    ("200 OK", r#"{"droplets":[]}"#.to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    let api_base = format!("http://{addr}/v2");

    // 1) 模拟此时正有一个写任务占用 DO 节点池锁
    core.do_pool
        .try_reserve(
            "busy-up-lease".into(),
            "up",
            true,
            None,
            CancellationToken::new(),
        )
        .unwrap();

    // 启动 60ms 后到点的倒计时
    let target_ms = crate::runtime::now_epoch_ms() + 60;
    core.do_pool_start_auto_down_countdown_at_ms_for_test(
        30,
        target_ms,
        Some(false),
        Some(false),
        Some(api_base.clone()),
    )
    .unwrap();

    // 应进入冲突等待态而非直接失败或丢弃
    let mut saw_waiting = false;
    for _ in 0..40 {
        if core.do_pool_state().unwrap().auto_down.waiting_busy_retry {
            saw_waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(saw_waiting, "冲突占用期间应进入 waiting_busy_retry 等待态");
    assert_eq!(
        delete_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "占用期间不应下发删除请求"
    );

    // 2) 释放占位租约并通知调度器 -> 应立即自动补执行全删停费
    core.do_pool.release("busy-up-lease");
    core.do_pool.notify_auto_down();

    let mut succeeded = false;
    for _ in 0..80 {
        let st = core.do_pool_state().unwrap();
        if !st.auto_down.countdown_active
            && !st.auto_down.waiting_busy_retry
            && st.auto_down.last_status.as_deref() == Some("succeeded")
        {
            succeeded = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    assert!(succeeded, "锁释放后定时停费应自动完成并记录 succeeded");
    assert_eq!(delete_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    let final_state = core.do_pool_state().unwrap();
    assert!(final_state.droplets.is_empty(), "实例缓存应已复核归零清除");
    assert_eq!(
        final_state.auto_down.last_trigger_kind.as_deref(),
        Some("countdown")
    );
    assert_eq!(
        final_state.auto_down.last_trigger_label.as_deref(),
        Some("倒计时 30 分钟")
    );
    assert!(final_state.auto_down.last_run_id.is_some());
    assert!(final_state
        .runs
        .iter()
        .any(|r| r.action == "down" && r.log.contains("定时一键全删停费已自动触发")));

    // 3) 冲突等待期间若用户主动取消倒计时，应立即终止补执行且不再发 DELETE
    core.do_pool
        .try_reserve(
            "busy-up-lease-2".into(),
            "up",
            true,
            None,
            CancellationToken::new(),
        )
        .unwrap();
    core.do_pool_start_auto_down_countdown_at_ms_for_test(
        15,
        crate::runtime::now_epoch_ms() + 40,
        Some(false),
        Some(false),
        Some(api_base),
    )
    .unwrap();
    for _ in 0..40 {
        if core.do_pool_state().unwrap().auto_down.waiting_busy_retry {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    core.do_pool_cancel_auto_down_countdown().unwrap();
    core.do_pool.release("busy-up-lease-2");
    core.do_pool.notify_auto_down();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(
        delete_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "已取消的倒计时绝不应在锁释放后再次触发删除"
    );
    assert!(!core.do_pool_state().unwrap().auto_down.waiting_busy_retry);

    core.do_pool.stop_auto_down();
    server.abort();
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn auto_down_pending_reconcile_partial_cancel_slot_removal_and_draining_safety() {
    use super::auto_down::{attempt_dispatch_trigger, DispatchOutcome, PendingAutoDownTrigger};

    let (root, core) = temp_core("do-auto-down-reconcile");
    core.do_account_save(DoAccountSave {
        name: "do-reconcile".into(),
        api_token: Some("dop_v1_reconcile_test_9999".into()),
        enabled: true,
        lifecycle_status: "active".into(),
        region: "sgp1".into(),
        snapshot_mode: "cloud_init".into(),
        browser_engine: "chrome".into(),
        timezone_mode: "auto".into(),
        locale_mode: "auto".into(),
        ..Default::default()
    })
    .unwrap();

    // 1) 配置固定时间 02:00 和 23:00，并模拟 23:00 冲突等待重试中
    core.do_pool_save_auto_down_schedule(DoPoolAutoDownScheduleInput {
        fixed_times_enabled: true,
        fixed_times: vec!["02:00".into(), "23:00".into()],
        include_temp_mothers: true,
        remove_imported_proxies: true,
    })
    .unwrap();
    core.do_pool
        .set_auto_down_pending(Some(PendingAutoDownTrigger {
            fixed_slot: Some("23:00".into()),
            countdown_target_iso: None,
            countdown_duration_minutes: None,
            include_temp_mothers: true,
            remove_imported_proxies: true,
            first_attempt: std::time::Instant::now(),
        }));
    assert!(core.do_pool_state().unwrap().auto_down.waiting_busy_retry);

    // 仅删除 23:00（仍保留 02:00 启用）-> 必须同步清除 23:00 的待重试项，不残留误触发
    let after_remove = core
        .do_pool_save_auto_down_schedule(DoPoolAutoDownScheduleInput {
            fixed_times_enabled: true,
            fixed_times: vec!["02:00".into()],
            include_temp_mothers: true,
            remove_imported_proxies: true,
        })
        .unwrap();
    assert!(!after_remove.waiting_busy_retry);
    assert!(core.do_pool.peek_auto_down_pending().is_none());

    // 2) 合并触发（固定时间 02:00 + 倒计时）：仅取消倒计时时，应降级保留 02:00 而不整条丢弃
    let cd = core
        .do_pool_start_auto_down_countdown(DoPoolAutoDownCountdownInput {
            duration_minutes: 45,
            include_temp_mothers: None,
            remove_imported_proxies: None,
        })
        .unwrap();
    let cd_target = cd.countdown_target_at.clone().unwrap();
    core.do_pool
        .set_auto_down_pending(Some(PendingAutoDownTrigger {
            fixed_slot: Some("02:00".into()),
            countdown_target_iso: Some(cd_target.clone()),
            countdown_duration_minutes: Some(45),
            include_temp_mothers: true,
            remove_imported_proxies: true,
            first_attempt: std::time::Instant::now(),
        }));
    let after_cancel_cd = core.do_pool_cancel_auto_down_countdown().unwrap();
    assert!(
        after_cancel_cd.waiting_busy_retry,
        "仅取消倒计时时仍应保留合并触发中的固定时间待重试项"
    );
    let kept = core.do_pool.peek_auto_down_pending().unwrap();
    assert_eq!(kept.fixed_slot.as_deref(), Some("02:00"));
    assert!(kept.countdown_target_iso.is_none());
    assert_eq!(kept.label(), "固定时间 02:00");
    core.do_pool.clear_auto_down_pending();

    // 3) 排空期（draining）遇到派发必须返回 Draining，不得写库标失败，也不得清掉倒计时
    let cd2 = core
        .do_pool_start_auto_down_countdown(DoPoolAutoDownCountdownInput {
            duration_minutes: 30,
            include_temp_mothers: None,
            remove_imported_proxies: None,
        })
        .unwrap();
    let cd2_target = cd2.countdown_target_at.clone().unwrap();
    core.do_pool.set_auto_down_draining(true);
    let trig = PendingAutoDownTrigger {
        fixed_slot: None,
        countdown_target_iso: Some(cd2_target.clone()),
        countdown_duration_minutes: Some(30),
        include_temp_mothers: true,
        remove_imported_proxies: true,
        first_attempt: std::time::Instant::now(),
    };
    assert!(matches!(
        attempt_dispatch_trigger(&core, &trig, None),
        DispatchOutcome::Draining
    ));
    core.do_pool.set_auto_down_draining(false);
    let st_after = core.do_pool_state().unwrap().auto_down;
    assert!(st_after.countdown_active, "排空拦截绝不能清除待执行倒计时");
    assert_eq!(
        st_after.countdown_target_at.as_deref(),
        Some(cd2_target.as_str())
    );
    assert!(
        st_after.last_status.is_none(),
        "排空拦截绝不能在数据库伪造失败记录"
    );

    std::fs::remove_dir_all(&root).ok();
}

/// 删除 DO 账号并删 Profile 时，若该目录正在清理缓存，必须整体拒绝：
/// 先删记录再删目录失败，会留下一个没有归属、删了一半的目录。
#[test]
fn do_account_remove_with_purge_waits_for_profile_lease() {
    let (root, core) = temp_core("do-pool-lease");
    let st = core
        .do_account_save(DoAccountSave {
            name: "do-lease".into(),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sgp1".into(),
            snapshot_mode: "cloud_init".into(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            ..Default::default()
        })
        .unwrap();
    let acc = st.accounts[0].clone();
    let rel = core
        .lock_repo()
        .unwrap()
        .do_account_raw(&acc.id)
        .unwrap()
        .profile_rel;
    let dir = super::store::resolve_do_profile_dir(&core.paths().data_directory, &rel).unwrap();
    std::fs::create_dir_all(dir.join("Default")).unwrap();
    std::fs::write(dir.join("Default").join("Preferences"), b"{}").unwrap();

    let clean = core
        .browser_launcher()
        .profile_leases()
        .try_begin_maintenance(&dir)
        .unwrap();
    let err = core
        .do_account_remove(DoAccountRemoveInput {
            id: acc.id.clone(),
            purge_profile: true,
        })
        .unwrap_err();
    assert_eq!(err.code, crate::error::codes::RESOURCE_BUSY);
    assert!(dir.exists(), "清理进行中不能删目录");
    assert_eq!(
        core.do_pool_state().unwrap().accounts.len(),
        1,
        "也不能先删掉记录"
    );
    drop(clean);

    core.do_account_remove(DoAccountRemoveInput {
        id: acc.id.clone(),
        purge_profile: true,
    })
    .unwrap();
    assert!(!dir.exists());
    std::fs::remove_dir_all(&root).ok();
}

/// 删除 DO Profile 期间必须挡住并发的打开窗口，否则打开会在删除后重新建目录、为已删账号启动浏览器。
/// 扫描探测开着文件时也不能删。
#[test]
fn do_profile_removal_blocks_open_and_respects_scan_probe() {
    let (root, core) = temp_core("do-pool-claim");
    let st = core
        .do_account_save(DoAccountSave {
            name: "do-claim".into(),
            enabled: true,
            lifecycle_status: "active".into(),
            region: "sgp1".into(),
            snapshot_mode: "cloud_init".into(),
            browser_engine: "chrome".into(),
            timezone_mode: "auto".into(),
            locale_mode: "auto".into(),
            ..Default::default()
        })
        .unwrap();
    let acc = st.accounts[0].clone();
    let rel = core
        .lock_repo()
        .unwrap()
        .do_account_raw(&acc.id)
        .unwrap()
        .profile_rel;
    let dir = super::store::resolve_do_profile_dir(&core.paths().data_directory, &rel).unwrap();
    std::fs::create_dir_all(dir.join("Default")).unwrap();

    let probe = core
        .browser_launcher()
        .profile_leases()
        .try_begin_probe(&dir)
        .unwrap();
    let err = core.do_account_purge_profile(acc.id.clone()).unwrap_err();
    assert_eq!(err.code, crate::error::codes::RESOURCE_BUSY);
    assert!(dir.exists());
    drop(probe);

    let claim = core
        .do_browsers
        .claim_profile_removal(&acc.id, &rel)
        .unwrap();
    // 删除进行中，打开同一账号必须被挡住
    assert!(
        core.do_browsers.is_active(&acc.id),
        "删除期间该账号应显示为忙"
    );
    super::DoAccountBrowserManager::remove_claimed_profile_dir(claim).unwrap();
    assert!(!dir.exists());
    assert!(!core.do_browsers.is_active(&acc.id));
    std::fs::remove_dir_all(&root).ok();
}
