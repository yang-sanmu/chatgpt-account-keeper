//! 存量 `0.2.x` 存储与加密兼容验收测试（不依赖 Node 运行时与 `src/`）：
//! 1. 使用真实 `0.2.21` Node `sealedBox.js` 冻结密文向量验证全部 4 类 AAD 字节级互解与重加密；
//! 2. 构造命中 `V14_WITH_LINK_REVISION_CHECKSUM` 的特例 v14 旧库，验证跳过 v15 加列 DDL、保留 `link_revision`、生成备份并升级至 v19；
//! 3. 验证共享配置根 `ipc.key` 复用、坏钥/不可读 fail-closed 停写、缺钥“有库阻断 / 无库新建”与显式二次确认重置。

use std::path::PathBuf;

use keeper_core::dto::{AccountPatch, AppSettingsPatch, CreateAccountInput, CreateGroupInput};
use keeper_core::error::codes;
use keeper_core::paths::AppPaths;
use keeper_core::storage::migrations::{
    MIGRATIONS, MIGRATION_LEDGER_SQL, SCHEMA_VERSION, V14_WITH_LINK_REVISION_CHECKSUM,
};
use keeper_core::storage::repository::{KeeperRepository, OpenOptions};
use keeper_core::storage::sealing::{load_or_init_master_key, MasterKey, SealingBox};
use keeper_core::KeeperCore;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

// 冻结自真实 Node 24 + `src/persistence/sealedBox.js`（0.2.21）生成的密文向量
const GOLDEN_IPC_KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
const GOLDEN_SEALED_TOKEN: &str =
    "XwIEWX8iIWN/vz248BAzIAaFUWcYR0TK3L6VLqQavbkDblTNcwtXaU7plTlsZ7lNb8iRDIdJqrcq8QLpmCI8qn4Rq/5aZmfGfVHJG+m/Bk95aQ==";
const GOLDEN_SEALED_IMAP: &str =
    "Uib8JNOVAhYMcR16uVv4erP8OluykPti5JEep8WdHMZf8Ci74r6fXtRbwaYBRUcpq7o=";
const GOLDEN_SEALED_PASSWORD: &str = "zr3jC8SiYOtvgit9iNN0OLqV4RUmIO0hLJdPelBPdP7KEkE8uLtpYMa9V00=";
const GOLDEN_SEALED_TOTP: &str = "/GXMj3ZrwPsuoR5PNBoDtGIjPSqhbS6J4xihWHlW82ZA7mADGnkQlVRVJ7A=";

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn paths(&self, data_subdir: &str) -> AppPaths {
        AppPaths::from_roots(
            self.root.join("config"),
            self.root.join(data_subdir),
            self.root.join("cache"),
            self.root.join("state"),
            true,
            None,
        )
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

#[test]
fn special_v14_fixture_upgrades_to_v19_preserving_link_revision_and_backup() {
    let ws = TempWorkspace::new("keeper-compat-v14");
    let paths = ws.paths("data");
    std::fs::create_dir_all(&paths.configuration_directory).unwrap();
    std::fs::create_dir_all(&paths.data_directory).unwrap();
    std::fs::write(&paths.ipc_key_file, GOLDEN_IPC_KEY).unwrap();

    // 构造命中 V14_WITH_LINK_REVISION_CHECKSUM 的特例 v14 SQLite 库
    {
        let conn = Connection::open(&paths.database_file).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();
        for m in MIGRATIONS.iter().filter(|m| m.version <= 14) {
            let sql = if m.version == 14 {
                m.sql.replace(
                    "  url TEXT UNIQUE,\n",
                    "  url TEXT UNIQUE,\n  link_revision INTEGER NOT NULL DEFAULT 0,\n",
                )
            } else {
                m.sql.to_string()
            };
            conn.execute_batch(&sql).unwrap();
            let checksum = sha256_hex(&sql);
            if m.version == 14 {
                assert_eq!(checksum, V14_WITH_LINK_REVISION_CHECKSUM);
            }
            conn.execute(
                "INSERT INTO schema_migrations(version, name, checksum, applied_at, app_version)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    m.version,
                    m.name,
                    checksum,
                    "2026-11-09T00:00:00.000Z",
                    "0.2.15"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 14u32).unwrap();
        conn.execute(
            "INSERT INTO proxy_subscriptions(id, name, url, link_revision) VALUES (?1, ?2, ?3, ?4)",
            params!["sub_special", "特例订阅", "https://example.test/sub", 7i64],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts(id, sort_order, note, profile_name, enabled, switch_rule, min_windows, max_windows)
             VALUES ('acc_v14', 1, 'keep-from-v14', 'acc_v14', 1, 'random', 1, 3)",
            [],
        )
        .unwrap();
    }

    // Rust 打开并自动备份 + 升级至 v19（跳过 v15 加列 DDL，照常登记 v15 账本）。
    let core = KeeperCore::open(&paths, Some("0.2.21".into())).unwrap();
    let accounts = core.list_accounts().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, "acc_v14");
    assert_eq!(accounts[0].note, "keep-from-v14");
    core.shutdown().unwrap();
    drop(core);

    let backups: Vec<PathBuf> = std::fs::read_dir(&paths.backups_directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(backups.len(), 1, "应生成 1 份 v14 升级前备份");
    let backup_conn = Connection::open(&backups[0]).unwrap();
    let backup_version: u32 = backup_conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(backup_version, 14);
    drop(backup_conn);

    let conn = Connection::open(&paths.database_file).unwrap();
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    let v14_checksum: String = conn
        .query_row(
            "SELECT checksum FROM schema_migrations WHERE version = 14",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v14_checksum, V14_WITH_LINK_REVISION_CHECKSUM);
    let v15_checksum: Option<String> = conn
        .query_row(
            "SELECT checksum FROM schema_migrations WHERE version = 15",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    assert!(v15_checksum.is_some());
    let link_revision: i64 = conn
        .query_row(
            "SELECT link_revision FROM proxy_subscriptions WHERE id = 'sub_special'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(link_revision, 7);
    drop(conn);

    // 幂等重开校验
    let reopened = KeeperCore::open(&paths, Some("0.2.21".into())).unwrap();
    reopened.shutdown().unwrap();
}

#[test]
fn golden_02x_four_sealed_fields_decrypt_and_round_trip_with_fractional_minutes() {
    let ws = TempWorkspace::new("keeper-compat-v19");
    let paths = ws.paths("data");
    std::fs::create_dir_all(&paths.configuration_directory).unwrap();
    std::fs::create_dir_all(&paths.data_directory).unwrap();
    std::fs::write(&paths.ipc_key_file, GOLDEN_IPC_KEY).unwrap();

    // 直接验证冻结 Node 0.2.21 密文向量的 4 种 AAD 精确解封
    let master_key = MasterKey::parse(GOLDEN_IPC_KEY).unwrap();
    let sealing = SealingBox::from_master_key(&master_key);
    assert_eq!(
        sealing
            .unseal_access_token("acc_interop", GOLDEN_SEALED_TOKEN)
            .as_deref(),
        Some("eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE3OTg3NjE2MDB9.node_sig")
    );
    assert_eq!(
        sealing.unseal_imap_password(GOLDEN_SEALED_IMAP).as_deref(),
        Some("imap-secret-中文-!@#")
    );
    assert_eq!(
        sealing
            .unseal_account_password("acc_interop", GOLDEN_SEALED_PASSWORD)
            .as_deref(),
        Some("acct-pass-987654")
    );
    assert_eq!(
        sealing
            .unseal_account_totp("acc_interop", GOLDEN_SEALED_TOTP)
            .as_deref(),
        Some("JBSWY3DPEHPK3PXP")
    );

    // 写入含 0.2.21 冻结密文与小数分钟配置的 v19 库并由 KeeperCore 打开验证
    {
        let repo = KeeperRepository::open(&OpenOptions::new(paths.database_file.clone())).unwrap();
        repo.connection()
            .execute(
                "INSERT INTO accounts(id, sort_order, note, email, profile_name, enabled, switch_rule, min_windows, max_windows)
                 VALUES ('acc_interop', 1, 'node-origin-note', 'interop@example.com', 'acc_interop', 1, 'random', 1, 3)",
                [],
            )
            .unwrap();
        repo.connection()
            .execute(
                "INSERT INTO account_plans(account_id, sealed_token)
                 VALUES ('acc_interop', ?1)",
                [GOLDEN_SEALED_TOKEN],
            )
            .unwrap();
        repo.connection()
            .execute(
                "UPDATE mail_settings
                 SET imap_host = 'imap.example.com', imap_port = 993, imap_tls = 1,
                     imap_user = 'mailbox@example.com', imap_sealed_password = ?1,
                     auto_relogin_default = 0, updated_at = '2026-12-01T00:00:00Z'
                 WHERE singleton_id = 1",
                [GOLDEN_SEALED_IMAP],
            )
            .unwrap();
        repo.connection()
            .execute(
                "INSERT INTO account_credentials(account_id, sealed_password, sealed_totp_secret, updated_at)
                 VALUES ('acc_interop', ?1, ?2, '2026-12-01T00:00:00Z')",
                params![GOLDEN_SEALED_PASSWORD, GOLDEN_SEALED_TOTP],
            )
            .unwrap();
        repo.connection()
            .execute(
                "UPDATE app_settings SET jitter_minutes = 0.5 WHERE singleton_id = 1",
                [],
            )
            .unwrap();
        repo.checkpoint_truncate().unwrap();
    }

    let core = KeeperCore::open(&paths, Some("0.2.21".into())).unwrap();
    let accounts = core.list_accounts().unwrap();
    assert_eq!(accounts.len(), 1);
    let acc = &accounts[0];
    assert_eq!(acc.id, "acc_interop");
    assert_eq!(acc.note, "node-origin-note");
    assert_eq!(acc.email.as_deref(), Some("interop@example.com"));
    assert!(acc.has_access_token);
    assert!(acc.has_password);
    assert!(acc.has_totp_secret);

    let tokens = core
        .read_access_tokens(&["acc_interop".to_string()])
        .unwrap();
    assert_eq!(
        tokens.tokens,
        vec!["eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE3OTg3NjE2MDB9.node_sig"]
    );

    let group = core
        .create_group(&CreateGroupInput {
            name: "兼容分组".into(),
            proxy_id: None,
            timezone: Some("Asia/Shanghai".into()),
            locale: Some("zh-CN".into()),
        })
        .unwrap();
    let updated_acc = core
        .update_account(
            "acc_interop",
            &AccountPatch {
                note: Some("rust-edited-note".into()),
                group_id: Some(Some(group.id.clone())),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated_acc.note, "rust-edited-note");
    assert_eq!(updated_acc.group_name.as_deref(), Some("兼容分组"));

    let bootstrap = core.bootstrap().unwrap();
    assert_eq!(bootstrap.settings.jitter_minutes, 0.5);
    let updated_settings = core
        .update_settings(&AppSettingsPatch {
            interval_minutes: Some(120.5),
            headless: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(updated_settings.interval_minutes, 120.5);
    assert_eq!(updated_settings.jitter_minutes, 0.5);
    assert!(!updated_settings.headless);
    core.shutdown().unwrap();
    drop(core);

    let repo = KeeperRepository::open(&OpenOptions::new(paths.database_file.clone())).unwrap();
    let receipt_count: i64 = repo
        .connection()
        .query_row("SELECT COUNT(*) FROM command_receipts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(receipt_count, 0, "单进程架构不应再写入 command_receipts");
}

#[test]
fn master_key_fail_closed_and_shared_config_reuse_and_explicit_reset() {
    let ws = TempWorkspace::new("keeper-compat-key-policy");
    let paths_a = ws.paths("data-a");
    let paths_b = ws.paths("data-b");

    let core_a = KeeperCore::open(&paths_a, Some("0.2.21".into())).unwrap();
    let created_key = std::fs::read_to_string(&paths_a.ipc_key_file).unwrap();
    assert_eq!(created_key.trim().len(), 44);
    let acc_a = core_a
        .create_account(&CreateAccountInput {
            note: Some("keep-me".into()),
            ..Default::default()
        })
        .unwrap();
    core_a.shutdown().unwrap();
    drop(core_a);

    // 共享配置根新建第二个数据目录必须复用现有 ipc.key
    let core_b = KeeperCore::open(&paths_b, Some("0.2.21".into())).unwrap();
    assert_eq!(
        std::fs::read_to_string(&paths_b.ipc_key_file).unwrap(),
        created_key
    );
    core_b.shutdown().unwrap();
    drop(core_b);

    {
        let key = load_or_init_master_key(&paths_a.ipc_key_file, &paths_a.database_file).unwrap();
        let sealing = SealingBox::from_master_key(&key);
        let repo =
            KeeperRepository::open(&OpenOptions::new(paths_a.database_file.clone())).unwrap();
        repo.save_access_token(&sealing, &acc_a.id, "tok_before_reset")
            .unwrap();
        repo.save_imap_password(&sealing, Some("imap_before_reset"))
            .unwrap();
        repo.save_account_credentials(&sealing, &acc_a.id, Some("pw"), Some("JBSWY3DPEHPK3PXP"))
            .unwrap();
    }

    // 缺钥且有库 -> KEY_MISSING 阻断
    std::fs::remove_file(&paths_a.ipc_key_file).unwrap();
    let missing_err = KeeperCore::open(&paths_a, None).err().expect("缺钥应阻断");
    assert_eq!(missing_err.code, codes::KEY_MISSING);
    assert!(!paths_a.ipc_key_file.exists());

    // 坏钥 -> KEY_CORRUPTED 阻断且不覆写
    std::fs::write(&paths_a.ipc_key_file, "corrupted-key-content").unwrap();
    let corrupt_err = KeeperCore::open(&paths_a, None).err().expect("坏钥应阻断");
    assert_eq!(corrupt_err.code, codes::KEY_CORRUPTED);
    assert_eq!(
        std::fs::read_to_string(&paths_a.ipc_key_file).unwrap(),
        "corrupted-key-content"
    );

    // 不可读路径 -> KEY_UNREADABLE 阻断
    std::fs::remove_file(&paths_a.ipc_key_file).unwrap();
    std::fs::create_dir_all(&paths_a.ipc_key_file).unwrap();
    let unreadable_err = KeeperCore::open(&paths_a, None)
        .err()
        .expect("不可读密钥路径应阻断");
    assert_eq!(unreadable_err.code, codes::KEY_UNREADABLE);
    std::fs::remove_dir(&paths_a.ipc_key_file).unwrap();
    std::fs::write(&paths_a.ipc_key_file, "corrupted-key-content").unwrap();

    // 迁移账本不匹配时 reset_key_and_open 先失败，保留原密钥与密文
    {
        let conn = Connection::open(&paths_a.database_file).unwrap();
        let original_v14: String = conn
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE version = 14",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "UPDATE schema_migrations SET checksum = 'tampered-checksum' WHERE version = 14",
            [],
        )
        .unwrap();
        drop(conn);

        let mismatch_err = KeeperCore::reset_key_and_open(&paths_a, Some("0.2.21".into()))
            .err()
            .expect("账本不匹配时重置必须先失败");
        assert_eq!(mismatch_err.code, codes::MIGRATION_CHECKSUM_MISMATCH);
        assert_eq!(
            std::fs::read_to_string(&paths_a.ipc_key_file).unwrap(),
            "corrupted-key-content"
        );

        let conn = Connection::open(&paths_a.database_file).unwrap();
        let imap_sealed: Option<String> = conn
            .query_row(
                "SELECT imap_sealed_password FROM mail_settings WHERE singleton_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(imap_sealed.is_some());
        conn.execute(
            "UPDATE schema_migrations SET checksum = ?1 WHERE version = 14",
            [original_v14],
        )
        .unwrap();
    }

    // 显式二次确认重置密钥并清空密文
    let reset_core = KeeperCore::reset_key_and_open(&paths_a, Some("0.2.21".into())).unwrap();
    let new_key = std::fs::read_to_string(&paths_a.ipc_key_file).unwrap();
    assert_eq!(new_key.trim().len(), 44);
    assert_ne!(new_key, created_key);
    let restored_accounts = reset_core.list_accounts().unwrap();
    assert_eq!(restored_accounts.len(), 1);
    assert_eq!(restored_accounts[0].note, "keep-me");
    assert!(!restored_accounts[0].has_access_token);
    assert!(!restored_accounts[0].has_password);
    assert!(!restored_accounts[0].has_totp_secret);
    reset_core.shutdown().unwrap();
}
