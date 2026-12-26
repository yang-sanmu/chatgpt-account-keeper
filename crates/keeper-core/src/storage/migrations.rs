//! SQLite Schema v1..v21 迁移与校验和账本（含 v14/v20 特例）。
//!
//! 严格逐字节对齐 `src/persistence/schema.js` 与 `sqliteRepository.js`。

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::error::{codes, CoreError};

pub const SCHEMA_VERSION: u32 = 26;

/// 开发期某版曾将 `link_revision` 列直接写进 v14。仅兼容这一条已知校验和。
pub const V14_WITH_LINK_REVISION_CHECKSUM: &str =
    "4656227ad00ca9ab85dede6012b8eb2f7cc0840bb5bd59f44d353f2cfd05918c";

/// 开发期初版 v20 尚未为 `icloud_accounts.profile_rel` 追加 `COLLATE NOCASE`。
/// 仅兼容这一条已知校验和，并自动补齐大小写不敏感唯一索引。
pub const V20_WITHOUT_PROFILE_REL_NOCASE_CHECKSUM: &str =
    "2d9d5bbda5807a092853ac07807c3fc7f7c96e4535d2f03a2825e79b5cb9a93e";

pub const MIGRATION_LEDGER_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
  version INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  checksum TEXT NOT NULL,
  applied_at TEXT NOT NULL,
  app_version TEXT
);
"#;

#[derive(Debug, Clone, Copy)]
pub struct MigrationDef {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

pub const MIGRATIONS: &[MigrationDef] = &[
    MigrationDef {
        version: 1,
        name: "initial-agent-schema",
        sql: include_str!("../../migrations/v01.sql"),
    },
    MigrationDef {
        version: 2,
        name: "durable-operations",
        sql: include_str!("../../migrations/v02.sql"),
    },
    MigrationDef {
        version: 3,
        name: "normalize-legacy-conversation-ids",
        sql: include_str!("../../migrations/v03.sql"),
    },
    MigrationDef {
        version: 4,
        name: "account-promo-eligibility",
        sql: include_str!("../../migrations/v04.sql"),
    },
    MigrationDef {
        version: 5,
        name: "opt-in-automation",
        sql: include_str!("../../migrations/v05.sql"),
    },
    MigrationDef {
        version: 6,
        name: "scheduled-promo-check",
        sql: include_str!("../../migrations/v06.sql"),
    },
    MigrationDef {
        version: 7,
        name: "account-environments",
        sql: include_str!("../../migrations/v07.sql"),
    },
    MigrationDef {
        version: 8,
        name: "network-connection-modes",
        sql: include_str!("../../migrations/v08.sql"),
    },
    MigrationDef {
        version: 9,
        name: "toolkit",
        sql: include_str!("../../migrations/v09.sql"),
    },
    MigrationDef {
        version: 10,
        name: "register-flow",
        sql: include_str!("../../migrations/v10.sql"),
    },
    MigrationDef {
        version: 11,
        name: "temporary-windows",
        sql: include_str!("../../migrations/v11.sql"),
    },
    MigrationDef {
        version: 12,
        name: "icloud-hide-my-email",
        sql: include_str!("../../migrations/v12.sql"),
    },
    MigrationDef {
        version: 13,
        name: "account-plans",
        sql: include_str!("../../migrations/v13.sql"),
    },
    MigrationDef {
        version: 14,
        name: "proxy-subscriptions",
        sql: include_str!("../../migrations/v14.sql"),
    },
    MigrationDef {
        version: 15,
        name: "proxy-subscription-link-revision",
        sql: include_str!("../../migrations/v15.sql"),
    },
    MigrationDef {
        version: 16,
        name: "mail-settings-and-account-credentials",
        sql: include_str!("../../migrations/v16.sql"),
    },
    MigrationDef {
        version: 17,
        name: "proxy-node-custom-names",
        sql: include_str!("../../migrations/v17.sql"),
    },
    MigrationDef {
        version: 18,
        name: "proxy-node-direct-outbound",
        sql: include_str!("../../migrations/v18.sql"),
    },
    MigrationDef {
        version: 19,
        name: "temporary-windows-trash-and-homepage-presets",
        sql: include_str!("../../migrations/v19.sql"),
    },
    MigrationDef {
        version: 20,
        name: "icloud-multi-accounts",
        sql: include_str!("../../migrations/v20.sql"),
    },
    MigrationDef {
        version: 21,
        name: "temporary-window-groups",
        sql: include_str!("../../migrations/v21.sql"),
    },
    MigrationDef {
        version: 22,
        name: "vps-vpn-deploy",
        sql: include_str!("../../migrations/v22.sql"),
    },
    MigrationDef {
        version: 23,
        name: "do-pool",
        sql: include_str!("../../migrations/v23.sql"),
    },
    MigrationDef {
        version: 24,
        name: "do-account-catalog",
        sql: include_str!("../../migrations/v24.sql"),
    },
    MigrationDef {
        version: 25,
        name: "do-pool-auto-down-schedule",
        sql: include_str!("../../migrations/v25.sql"),
    },
    MigrationDef {
        version: 26,
        name: "icloud-global-config",
        sql: include_str!("../../migrations/v26.sql"),
    },
];

pub fn sha256_hex(sql: &str) -> String {
    hex::encode(Sha256::digest(sql.as_bytes()))
}

pub fn get_schema_version(conn: &Connection) -> Result<u32, CoreError> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(version)
}

/// 按顺序校验账本并执行尚未应用的迁移至 `SCHEMA_VERSION`（22）。
pub fn apply_migrations(
    conn: &mut Connection,
    now_iso: &str,
    app_version: Option<&str>,
) -> Result<(), CoreError> {
    let current = get_schema_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(CoreError::new(
            codes::DATABASE_TOO_NEW,
            format!("数据库版本 {current} 高于当前程序支持的 {SCHEMA_VERSION}"),
            false,
        ));
    }

    conn.execute_batch(MIGRATION_LEDGER_SQL)?;

    let v14_recorded_checksum: Option<String> = conn
        .query_row(
            "SELECT checksum FROM schema_migrations WHERE version = 14",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let link_revision_in_v14 =
        v14_recorded_checksum.as_deref() == Some(V14_WITH_LINK_REVISION_CHECKSUM);

    let v20_recorded_checksum: Option<String> = conn
        .query_row(
            "SELECT checksum FROM schema_migrations WHERE version = 20",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let v20_without_nocase =
        v20_recorded_checksum.as_deref() == Some(V20_WITHOUT_PROFILE_REL_NOCASE_CHECKSUM);

    for migration in MIGRATIONS {
        let expected_checksum = sha256_hex(migration.sql);
        let recorded_checksum: Option<String> = conn
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE version = ?1",
                [migration.version],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(ref actual) = recorded_checksum {
            let accepted_compat = (migration.version == 14 && link_revision_in_v14)
                || (migration.version == 20 && v20_without_nocase);
            if actual != &expected_checksum && !accepted_compat {
                return Err(CoreError::new(
                    codes::MIGRATION_CHECKSUM_MISMATCH,
                    format!("数据库迁移 {} 的校验和与程序不一致", migration.version),
                    false,
                ));
            }
        }

        if migration.version <= current {
            if recorded_checksum.is_none() {
                return Err(CoreError::new(
                    codes::MIGRATION_LEDGER_MISSING,
                    format!(
                        "数据库声明为版本 {current}，但缺少迁移 {} 的账本记录",
                        migration.version
                    ),
                    false,
                ));
            }
            if migration.version == 20 && v20_without_nocase {
                conn.execute_batch(
                    "CREATE UNIQUE INDEX IF NOT EXISTS idx_icloud_accounts_profile_rel_nocase
                     ON icloud_accounts(profile_rel COLLATE NOCASE);",
                )?;
            }
            continue;
        }

        let tx = conn.transaction()?;
        if !(migration.version == 15 && link_revision_in_v14) {
            tx.execute_batch(migration.sql)?;
        }
        tx.execute(
            "INSERT INTO schema_migrations(version, name, checksum, applied_at, app_version) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                migration.version,
                migration.name,
                expected_checksum,
                now_iso,
                app_version
            ],
        )?;
        tx.pragma_update(None, "user_version", migration.version)?;
        tx.commit()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 与 Node `src/persistence/schema.js` 逐字节对齐的权威 SHA-256 表。
    const EXPECTED_NODE_CHECKSUMS: &[(u32, &str)] = &[
        (
            1,
            "2780a77282f3aa0a86efeee52590dc40c3109cded56e4d1bf55eb9949342d56f",
        ),
        (
            2,
            "0b7e5748c227542490345689e92ef89a00539d2e7f78ed4f2610464db3da161b",
        ),
        (
            3,
            "80d97ee56143773d5141060611b47054734e32c34e04264a978b71a8e21957b1",
        ),
        (
            4,
            "41121f0a5ca2ed18b9ca1357305560fbd94d4d64309510c3b86628160c307a2d",
        ),
        (
            5,
            "36deaf703fb008a934b77dcc2941f4363b967409bd14a86d4b60f82a3270bb24",
        ),
        (
            6,
            "473ac657e29c2ab84651aeeb51de802ced07cc6ed18680d18571a5ffbc522596",
        ),
        (
            7,
            "241f2dec06d946272f2ccc3d9fe124def25d920d3c1269823d34bc87db250ac2",
        ),
        (
            8,
            "d502ee399dd9f13b4a226cb7fcdfc57de54d1207ec807b2b8abaf4d3a0e65fff",
        ),
        (
            9,
            "eb3b6db509cffa2c661acff13d1e6caa0507471ffc13f033cd7f0760ee283758",
        ),
        (
            10,
            "f01f3380bbc6ca6d9090843cd8ee04c3ba7ff5e1d8d9fc45865fad6341c55b16",
        ),
        (
            11,
            "da86b48e4a03557644b32236cf90959f2a7df422a2ccab1391856ecbfccd5cb1",
        ),
        (
            12,
            "f61a87bd8d8a73229bf9305a1b08c5c9a373cc8bfdb389ac9d5a397537f1eb61",
        ),
        (
            13,
            "a8042ed116ee5133b9ce62b1c4ba3714339c273684b7908d6ad245b11094feb1",
        ),
        (
            14,
            "11c0db614348e1490e8614bd5ecfc91473d5096934ae0d49183791d9878b1a0c",
        ),
        (
            15,
            "6f00b43bc3af202949b18b8b06ad549e456a94e4622ea546f38210912029fea9",
        ),
        (
            16,
            "a4d661ddbf0db21b22d71e3f52bc06b3636acb38ae64db0e8fbd52524f683080",
        ),
        (
            17,
            "ba9f7c2e539780002dbe842d6d67fd647e9199255ae75756abc5251848f96a5a",
        ),
        (
            18,
            "1518665ccb783c79514f8e0cef754820568572190e0ebbe83978ae309f6a8fba",
        ),
        (
            19,
            "5557ab711880986ee752b4f0612577b4a052e673a218f6553ff2bed4d87dc822",
        ),
    ];

    #[test]
    fn v21_upgrades_to_v22_without_rewriting_ledger() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();
        for m in &MIGRATIONS[..21] {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1,?2,?3,'then','previous')",
                params![m.version, m.name, sha256_hex(m.sql)],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 21).unwrap();
        apply_migrations(&mut conn, "now", None).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        conn.execute("INSERT INTO vps_nodes(id,host,tag,created_at,updated_at) VALUES ('a','example.com','one','now','now')",[]).unwrap();
        let status: String = conn
            .query_row("SELECT verify_status FROM vps_nodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "untested");
        conn.execute(
            "INSERT INTO do_accounts(id,name,profile_rel,created_at,updated_at) VALUES ('doacc_1','do-1','do-profiles/doacc_1','now','now')",
            [],
        )
        .unwrap();
        let mode: String = conn
            .query_row(
                "SELECT snapshot_mode FROM do_accounts WHERE id='doacc_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mode, "auto");
        conn.execute(
            "INSERT INTO icloud_global_config(singleton_id, mode, batch_size, interval_minutes, max_email_count, updated_at) VALUES (1, 'batch', 5, 60, 750, 123)",
            [],
        )
        .unwrap();
        let cap: Option<i64> = conn
            .query_row(
                "SELECT max_email_count FROM icloud_global_config WHERE singleton_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cap, Some(750));
    }

    #[test]
    fn all_19_migrations_match_node_checksums_byte_for_byte() {
        assert_eq!(MIGRATIONS.len(), SCHEMA_VERSION as usize);
        assert_eq!(EXPECTED_NODE_CHECKSUMS.len(), 19);
        for (migration, &(version, expected)) in
            MIGRATIONS[..19].iter().zip(EXPECTED_NODE_CHECKSUMS)
        {
            assert_eq!(migration.version, version);
            assert_eq!(
                sha256_hex(migration.sql),
                expected,
                "v{version:02}.sql checksum mismatch"
            );
        }
        assert_eq!(MIGRATIONS[19].version, 20);
        assert_eq!(MIGRATIONS[19].name, "icloud-multi-accounts");
        assert_eq!(MIGRATIONS[20].version, 21);
        assert_eq!(MIGRATIONS[20].name, "temporary-window-groups");
    }

    #[test]
    fn special_v14_database_upgrades_to_v19_skipping_v15_ddl_and_recording_v15() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();

        for migration in MIGRATIONS.iter().filter(|m| m.version <= 14) {
            let sql = if migration.version == 14 {
                migration.sql.replace(
                    "  url TEXT UNIQUE,\n",
                    "  url TEXT UNIQUE,\n  link_revision INTEGER NOT NULL DEFAULT 0,\n",
                )
            } else {
                migration.sql.to_string()
            };
            conn.execute_batch(&sql).unwrap();
            let checksum = sha256_hex(&sql);
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    "2026-11-09T00:00:00Z",
                    "previous"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 14u32).unwrap();
        conn.execute(
            "INSERT INTO proxy_subscriptions(id, name, link_revision) VALUES ('sub_1', 'keep', 7)",
            [],
        )
        .unwrap();

        let v14_checksum: String = conn
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE version = 14",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v14_checksum, V14_WITH_LINK_REVISION_CHECKSUM);

        apply_migrations(&mut conn, "2026-12-03T00:00:00.000Z", Some("0.2.21")).unwrap();
        // 二次幂等调用同样通过。
        apply_migrations(&mut conn, "2026-12-03T00:00:00.000Z", Some("0.2.21")).unwrap();

        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);
        let revision: i64 = conn
            .query_row(
                "SELECT link_revision FROM proxy_subscriptions WHERE id = 'sub_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(revision, 7);

        let v15_recorded: Option<String> = conn
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE version = 15",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(
            v15_recorded.as_deref(),
            Some("6f00b43bc3af202949b18b8b06ad549e456a94e4622ea546f38210912029fea9")
        );

        // 篡改非特例校验和必须失败。
        conn.execute(
            "UPDATE schema_migrations SET checksum = 'unknown' WHERE version = 14",
            [],
        )
        .unwrap();
        let err = apply_migrations(&mut conn, "2026-12-03T00:00:00.000Z", None).unwrap_err();
        assert_eq!(err.code, codes::MIGRATION_CHECKSUM_MISMATCH);
    }

    #[test]
    fn v19_legacy_icloud_state_auto_migrates_to_v20_icloud_accounts() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();

        for migration in MIGRATIONS.iter().filter(|m| m.version <= 19) {
            conn.execute_batch(migration.sql).unwrap();
            let checksum = sha256_hex(migration.sql);
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    "2026-12-01T00:00:00Z",
                    "0.3.0"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 19u32).unwrap();
        conn.execute(
            "INSERT INTO icloud_state(id, data_json) VALUES (1, ?1)",
            [r#"{"status":"idle","accountKey":"k1"}"#],
        )
        .unwrap();

        apply_migrations(&mut conn, "2026-12-09T00:00:00Z", Some("0.3.1")).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        let (id, display_name, profile_rel, data_json): (String, String, String, String) = conn
            .query_row(
                "SELECT id, display_name, profile_rel, data_json FROM icloud_accounts WHERE id = 'icloud_primary'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(id, "icloud_primary");
        assert_eq!(display_name, "默认 iCloud");
        assert_eq!(profile_rel, "icloud-profiles/primary");
        assert!(data_json.contains("k1"));
    }

    #[test]
    fn special_dev_v20_without_nocase_is_accepted_and_adds_nocase_index() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();

        for migration in MIGRATIONS.iter().filter(|m| m.version <= 20) {
            let sql = if migration.version == 20 {
                migration.sql.replace(" COLLATE NOCASE", "")
            } else {
                migration.sql.to_string()
            };
            conn.execute_batch(&sql).unwrap();
            let checksum = sha256_hex(&sql);
            if migration.version == 20 {
                assert_eq!(checksum, V20_WITHOUT_PROFILE_REL_NOCASE_CHECKSUM);
            }
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    "2026-12-09T03:28:03Z",
                    "0.3.0"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 20u32).unwrap();
        conn.execute(
            "INSERT INTO icloud_accounts(id, display_name, sort_order, profile_rel, data_json, created_at, updated_at)
             VALUES ('icloud_primary', '默认 iCloud', 0, 'icloud-profiles/primary', '{}', 1, 1)",
            [],
        )
        .unwrap();

        // 兼容通过且二次幂等调用同样通过
        apply_migrations(&mut conn, "2026-12-09T08:00:00Z", Some("0.3.0")).unwrap();
        apply_migrations(&mut conn, "2026-12-09T08:00:00Z", Some("0.3.0")).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        // 自动补齐的大小写不敏感唯一索引必须生效
        let dup_err = conn
            .execute(
                "INSERT INTO icloud_accounts(id, display_name, sort_order, profile_rel, data_json, created_at, updated_at)
                 VALUES ('icloud_dup', '冲突', 1, 'icloud-profiles/PRIMARY', '{}', 2, 2)",
                [],
            )
            .unwrap_err();
        assert!(dup_err.to_string().contains("UNIQUE"));

        // 篡改为其他未知校验和仍必须拒绝
        conn.execute(
            "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 20",
            [],
        )
        .unwrap();
        let err = apply_migrations(&mut conn, "2026-12-09T08:00:00Z", None).unwrap_err();
        assert_eq!(err.code, codes::MIGRATION_CHECKSUM_MISMATCH);
    }

    #[test]
    fn v20_database_upgrades_to_v21_temporary_window_groups_with_set_null_fk() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();

        for migration in MIGRATIONS.iter().filter(|m| m.version <= 20) {
            conn.execute_batch(migration.sql).unwrap();
            let checksum = sha256_hex(migration.sql);
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    "2026-12-09T00:00:00Z",
                    "0.3.0"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 20u32).unwrap();
        conn.execute(
            "INSERT INTO proxy_nodes(id, sort_order, name, enabled, missing, raw_json) VALUES ('node-1', 0, '日本', 1, 0, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO temporary_windows(id, proxy_id, config_json) VALUES ('tmp_legacy', 'node-1', '{\"id\":\"tmp_legacy\",\"name\":\"旧窗口\",\"proxyId\":\"node-1\",\"createdAt\":\"2026-12-01T00:00:00Z\",\"updatedAt\":\"2026-12-01T00:00:00Z\"}')",
            [],
        )
        .unwrap();

        apply_migrations(&mut conn, "2026-12-10T00:00:00Z", Some("0.3.1")).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        let group_id: Option<String> = conn
            .query_row(
                "SELECT group_id FROM temporary_windows WHERE id = 'tmp_legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(group_id, None);

        conn.execute(
            "INSERT INTO temporary_window_groups(id, name, sort_order, created_at, updated_at)
             VALUES ('twg_1', '工作', 0, '2026-12-10T00:00:00Z', '2026-12-10T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE temporary_windows SET group_id = 'twg_1' WHERE id = 'tmp_legacy'",
            [],
        )
        .unwrap();

        // 删除分组时 ON DELETE SET NULL 自动将窗口归回未分组（NULL）
        conn.execute("DELETE FROM temporary_window_groups WHERE id = 'twg_1'", [])
            .unwrap();
        let after_del: Option<String> = conn
            .query_row(
                "SELECT group_id FROM temporary_windows WHERE id = 'tmp_legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after_del, None);
    }

    #[test]
    fn v23_database_upgrades_to_v24_with_do_account_catalog_column() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();

        for migration in MIGRATIONS.iter().filter(|m| m.version <= 23) {
            conn.execute_batch(migration.sql).unwrap();
            let checksum = sha256_hex(migration.sql);
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    "2026-12-21T00:00:00Z",
                    "0.4.2"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 23u32).unwrap();
        conn.execute(
            "INSERT INTO do_accounts(id, name, profile_rel, created_at, updated_at)
             VALUES ('doacc_v23', 'legacy-do', 'do-profiles/doacc_v23', '2026-12-21T00:00:00Z', '2026-12-21T00:00:00Z')",
            [],
        )
        .unwrap();

        apply_migrations(&mut conn, "2026-12-25T00:00:00Z", Some("0.4.3")).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        let catalog_json: Option<String> = conn
            .query_row(
                "SELECT catalog_json FROM do_accounts WHERE id = 'doacc_v23'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(catalog_json, None);
    }

    #[test]
    fn v24_database_upgrades_to_v25_with_do_pool_auto_down_table() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();

        for migration in MIGRATIONS.iter().filter(|m| m.version <= 24) {
            conn.execute_batch(migration.sql).unwrap();
            let checksum = sha256_hex(migration.sql);
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    "2026-12-25T00:00:00Z",
                    "0.4.2"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 24u32).unwrap();

        apply_migrations(&mut conn, "2026-12-25T15:00:00Z", Some("0.4.3")).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        conn.execute(
            "INSERT INTO do_pool_auto_down(singleton_id, fixed_times_enabled, fixed_times_json, updated_at)
             VALUES (1, 1, '[\"02:00\",\"23:30\"]', '2026-12-25T15:00:00Z')",
            [],
        )
        .unwrap();
        let (enabled, times_json, inc_tmp, rm_proxies): (i64, String, i64, i64) = conn
            .query_row(
                "SELECT fixed_times_enabled, fixed_times_json, include_temp_mothers, remove_imported_proxies
                 FROM do_pool_auto_down WHERE singleton_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(enabled, 1);
        assert_eq!(times_json, "[\"02:00\",\"23:30\"]");
        assert_eq!(inc_tmp, 1);
        assert_eq!(rm_proxies, 1);
    }

    #[test]
    fn v25_database_upgrades_to_v26_with_icloud_global_config_table() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        conn.execute_batch(MIGRATION_LEDGER_SQL).unwrap();

        for migration in MIGRATIONS.iter().filter(|m| m.version <= 25) {
            conn.execute_batch(migration.sql).unwrap();
            let checksum = sha256_hex(migration.sql);
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    "2026-12-25T15:00:00Z",
                    "0.4.3"
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 25u32).unwrap();

        apply_migrations(&mut conn, "2026-12-26T13:55:00Z", Some("0.4.3")).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), SCHEMA_VERSION);

        conn.execute(
            "INSERT INTO icloud_global_config(singleton_id, mode, batch_size, interval_minutes, max_email_count, updated_at)
             VALUES (1, 'batch', 5, 60, 750, 1799600000000)",
            [],
        )
        .unwrap();
        let (mode, batch_size, interval_minutes, max_email_count): (String, i64, i64, Option<i64>) =
            conn.query_row(
                "SELECT mode, batch_size, interval_minutes, max_email_count
                 FROM icloud_global_config WHERE singleton_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(mode, "batch");
        assert_eq!(batch_size, 5);
        assert_eq!(interval_minutes, 60);
        assert_eq!(max_email_count, Some(750));
    }
}
