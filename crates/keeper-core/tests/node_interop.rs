//! P1 跨实现互操作验收测试（Node <-> Rust）：
//! 1. 特例 v14 旧库（命中 V14_WITH_LINK_REVISION_CHECKSUM）经 Rust 升级至 v19；
//! 2. v19 库 4 种加密字段（accessToken、IMAP 密码、账号密码、TOTP）双向加解密互操作；
//! 3. 共享配置根 `ipc.key` 复用、坏钥/不可读 fail-closed 停写、缺钥“有库阻断 / 无库新建”与二次确认重置。

use std::path::{Path, PathBuf};
use std::process::Command;

use keeper_core::dto::{AccountPatch, AppSettingsPatch, CreateGroupInput};
use keeper_core::error::codes;
use keeper_core::paths::AppPaths;
use keeper_core::storage::migrations::{SCHEMA_VERSION, V14_WITH_LINK_REVISION_CHECKSUM};
use keeper_core::storage::repository::{KeeperRepository, OpenOptions};
use keeper_core::storage::sealing::{load_or_init_master_key, SealingBox};
use keeper_core::KeeperCore;
use rusqlite::{Connection, OptionalExtension};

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

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn run_node_script(script: &str, envs: &[(&str, &Path)]) -> String {
    let mut cmd = Command::new("node");
    cmd.arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .current_dir(repo_root());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("执行 node 互操作夹具失败");
    assert!(
        output.status.success(),
        "Node 脚本失败 (code={:?})\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn special_v14_fixture_from_node_upgrades_to_v19_and_reopens_in_node() {
    let ws = TempWorkspace::new("keeper-interop-v14");
    let paths = ws.paths("data");
    std::fs::create_dir_all(&paths.configuration_directory).unwrap();
    std::fs::create_dir_all(&paths.data_directory).unwrap();

    // 1. 由真实 Node + better-sqlite3 + src/persistence/schema.js 构造特例 v14 库与 ipc.key。
    let create_v14_js = r#"
import fs from "node:fs";
import { createHash, randomBytes } from "node:crypto";
import { createRequire } from "node:module";
import { MIGRATIONS, MIGRATION_LEDGER_SQL } from "./src/persistence/schema.js";
import { KeeperRepository } from "./src/persistence/sqliteRepository.js";

const require = createRequire(import.meta.url);
const Database = require("better-sqlite3");
const dbFile = process.env.TEST_DB_FILE;
const keyFile = process.env.TEST_KEY_FILE;

fs.writeFileSync(keyFile, randomBytes(32).toString("base64"), "utf8");

const db = new Database(dbFile);
db.pragma("foreign_keys = ON");
db.exec(MIGRATION_LEDGER_SQL);
const record = db.prepare("INSERT INTO schema_migrations VALUES (?, ?, ?, ?, ?)");
for (const m of MIGRATIONS.filter((x) => x.version <= 14)) {
  const sql = m.version === 14
    ? m.sql.replace("  url TEXT UNIQUE,\n", "  url TEXT UNIQUE,\n  link_revision INTEGER NOT NULL DEFAULT 0,\n")
    : m.sql;
  db.exec(sql);
  record.run(m.version, m.name, createHash("sha256").update(sql).digest("hex"), "2026-11-09T00:00:00.000Z", "0.2.15");
}
db.pragma("user_version = 14");
db.prepare("INSERT INTO proxy_subscriptions(id, name, url, link_revision) VALUES (?, ?, ?, ?)")
  .run("sub_special", "特例订阅", "https://example.test/sub", 7);
new KeeperRepository(db).createAccount({
  id: "acc_v14",
  profileName: "acc_v14",
  note: "keep-from-v14",
});
const v14Checksum = db.prepare("SELECT checksum FROM schema_migrations WHERE version = 14").get().checksum;
db.close();
if (v14Checksum !== "4656227ad00ca9ab85dede6012b8eb2f7cc0840bb5bd59f44d353f2cfd05918c") {
  throw new Error(`unexpected v14 checksum: ${v14Checksum}`);
}
"#;
    run_node_script(
        create_v14_js,
        &[
            ("TEST_DB_FILE", &paths.database_file),
            ("TEST_KEY_FILE", &paths.ipc_key_file),
        ],
    );

    // 2. Rust 打开并自动备份 + 升级至 v19（跳过 v15 加列 DDL，照常登记 v15 账本）。
    let core = KeeperCore::open(&paths, Some("0.2.21".into())).unwrap();
    let accounts = core.list_accounts().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, "acc_v14");
    assert_eq!(accounts[0].note, "keep-from-v14");
    core.shutdown().unwrap();
    drop(core);

    // 验证升级前备份确实存在且版本为 14。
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

    // 验证主库已到 v19，v14 校验和原样保留，v15 已登记且 link_revision = 7 未丢。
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

    // 3. 再次由 Rust 打开（幂等）并交给 Node 复验完整性。
    let reopened = KeeperCore::open(&paths, Some("0.2.21".into())).unwrap();
    reopened.shutdown().unwrap();
    drop(reopened);

    let verify_node_js = r#"
import { openKeeperRepository } from "./src/persistence/sqliteRepository.js";
const repo = await openKeeperRepository({ filePath: process.env.TEST_DB_FILE });
try {
  if (repo.getSchemaVersion() !== 19) throw new Error("expected v19");
  if (!repo.integrityCheck().ok) throw new Error("integrity check failed");
  if (repo.getAccount("acc_v14")?.note !== "keep-from-v14") throw new Error("account lost");
  const sub = repo.getProxyState({ includeSecrets: true }).subscriptions.find((s) => s.id === "sub_special");
  if (sub?.linkRevision !== 7) throw new Error(`expected linkRevision 7, got ${sub?.linkRevision}`);
} finally {
  repo.close();
}
"#;
    run_node_script(verify_node_js, &[("TEST_DB_FILE", &paths.database_file)]);
}

#[test]
fn v19_four_sealed_fields_interoperate_bidirectionally_between_node_and_rust() {
    let ws = TempWorkspace::new("keeper-interop-v19");
    let paths = ws.paths("data");
    std::fs::create_dir_all(&paths.configuration_directory).unwrap();
    std::fs::create_dir_all(&paths.data_directory).unwrap();

    // 构造合法 JWT（exp = 2027-01-01T00:00:00Z = 1798761600）
    let node_jwt = "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE3OTg3NjE2MDB9.node_sig";
    let rust_jwt = "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE4MzAyOTc2MDB9.rust_sig";

    // 1. Node 写出 v19 库 + 全部 4 种加密字段 + 隔离配置根 ipc.key。
    let write_node_js = r#"
import fs from "node:fs";
import { randomBytes } from "node:crypto";
import { openKeeperRepository } from "./src/persistence/sqliteRepository.js";
import { AccountPlanStore } from "./src/persistence/accountPlans.js";
import { MailCredentialStore } from "./src/persistence/mailCredentials.js";

const dbFile = process.env.TEST_DB_FILE;
const keyFile = process.env.TEST_KEY_FILE;
const ipcKey = randomBytes(32).toString("base64");
fs.writeFileSync(keyFile, ipcKey, "utf8");

const repo = await openKeeperRepository({ filePath: dbFile, appVersion: "0.2.21" });
try {
  repo.createAccount({
    id: "acc_interop",
    profileName: "acc_interop",
    email: "interop@example.com",
    note: "node-origin-note",
  });
  const planStore = new AccountPlanStore(repo.db, ipcKey);
  planStore.saveToken("acc_interop", "interop@example.com", "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE3OTg3NjE2MDB9.node_sig");

  const mailStore = new MailCredentialStore(repo.db, ipcKey);
  mailStore.updateSettings({
    imapHost: "imap.example.com",
    imapPort: 993,
    imapTls: true,
    imapUser: "mailbox@example.com",
    imapPassword: "imap-secret-中文-!@#",
  });
  mailStore.setAccountCredentials("acc_interop", {
    password: "acct-pass-987654",
    totpSecret: "JBSW Y3DP EHPK 3PXP",
  });
  // R1: 旧库允许小数分钟（SQLite REAL），必须兼容读取与写回。
  repo.updateSettings({ jitterMinutes: 0.5 });
  repo.checkpoint();
} finally {
  repo.close();
}
"#;
    run_node_script(
        write_node_js,
        &[
            ("TEST_DB_FILE", &paths.database_file),
            ("TEST_KEY_FILE", &paths.ipc_key_file),
        ],
    );

    // 2. Rust 用隔离配置根 ipc.key 打开并验证 4 种密文均可准确解密。
    let core = KeeperCore::open(&paths, Some("0.2.21".into())).unwrap();
    let accounts = core.list_accounts().unwrap();
    assert_eq!(accounts.len(), 1);
    let acc = &accounts[0];
    assert_eq!(acc.id, "acc_interop");
    assert_eq!(acc.note, "node-origin-note");
    assert_eq!(acc.email.as_deref(), Some("interop@example.com"));
    assert!(acc.has_access_token);
    assert_eq!(
        acc.access_token_expires_at.as_deref(),
        Some("2027-01-01T00:00:00Z")
    );
    assert!(acc.has_password);
    assert!(acc.has_totp_secret);

    // 通过 KeeperCore 做一轮账号/分组/设置写入。
    let group = core
        .create_group(&CreateGroupInput {
            name: "互操作分组".into(),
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
    assert_eq!(updated_acc.group_name.as_deref(), Some("互操作分组"));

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

    // 使用 SealingBox + KeeperRepository 逐项核对 Node 密文明文，并用 Rust 重新加密全部 4 字段。
    let master_key = load_or_init_master_key(&paths.ipc_key_file, &paths.database_file).unwrap();
    let sealing = SealingBox::from_master_key(&master_key);
    let repo = KeeperRepository::open(&OpenOptions::new(paths.database_file.clone())).unwrap();

    assert_eq!(
        repo.read_access_token(&sealing, "acc_interop")
            .unwrap()
            .as_deref(),
        Some(node_jwt)
    );
    assert_eq!(
        repo.read_imap_password(&sealing).unwrap().as_deref(),
        Some("imap-secret-中文-!@#")
    );
    let creds = repo
        .read_account_credentials(&sealing, "acc_interop")
        .unwrap();
    assert_eq!(creds.password.as_deref(), Some("acct-pass-987654"));
    assert_eq!(creds.totp_secret.as_deref(), Some("JBSWY3DPEHPK3PXP"));

    // 记录旧密文，确认重加密后密文确实被 Rust 重新写出。
    let old_sealed_token: String = repo
        .connection()
        .query_row(
            "SELECT sealed_token FROM account_plans WHERE account_id = 'acc_interop'",
            [],
            |r| r.get(0),
        )
        .unwrap();

    repo.save_access_token(&sealing, "acc_interop", rust_jwt)
        .unwrap();
    repo.save_imap_password(&sealing, Some("rust-imap-secret-✓"))
        .unwrap();
    repo.save_account_credentials(
        &sealing,
        "acc_interop",
        Some("rust-acct-pass-!@#"),
        Some("GEZDGNBVGY3TQOJQ"),
    )
    .unwrap();

    let new_sealed_token: String = repo
        .connection()
        .query_row(
            "SELECT sealed_token FROM account_plans WHERE account_id = 'acc_interop'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_ne!(old_sealed_token, new_sealed_token);

    // 确认单进程下未写入 command_receipts。
    let receipt_count: i64 = repo
        .connection()
        .query_row("SELECT COUNT(*) FROM command_receipts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(receipt_count, 0);

    repo.checkpoint_truncate().unwrap();
    drop(repo);

    // 3. Node 用同一份隔离配置根 ipc.key 与隔离数据根 keeper.db 解密 Rust 重加密的全部 4 字段。
    let verify_rust_sealed_js = r#"
import fs from "node:fs";
import { openKeeperRepository } from "./src/persistence/sqliteRepository.js";
import { AccountPlanStore } from "./src/persistence/accountPlans.js";
import { MailCredentialStore } from "./src/persistence/mailCredentials.js";

const dbFile = process.env.TEST_DB_FILE;
const ipcKey = fs.readFileSync(process.env.TEST_KEY_FILE, "utf8").trim();

const repo = await openKeeperRepository({ filePath: dbFile });
try {
  if (!repo.integrityCheck().ok) throw new Error("integrity check failed");
  const planStore = new AccountPlanStore(repo.db, ipcKey);
  const token = planStore.getToken("acc_interop")?.token;
  if (token !== "eyJhbGciOiJSUzI1NiJ9.eyJleHAiOjE4MzAyOTc2MDB9.rust_sig") {
    throw new Error(`accessToken mismatch: ${token}`);
  }
  const mailStore = new MailCredentialStore(repo.db, ipcKey);
  const imap = mailStore.getImapSecretConfig();
  if (imap?.password !== "rust-imap-secret-✓") {
    throw new Error(`imap password mismatch: ${imap?.password}`);
  }
  const creds = mailStore.getAccountCredentials("acc_interop");
  if (creds.password !== "rust-acct-pass-!@#") {
    throw new Error(`account password mismatch: ${creds.password}`);
  }
  if (creds.totpSecret !== "GEZDGNBVGY3TQOJQ") {
    throw new Error(`totp mismatch: ${creds.totpSecret}`);
  }
  if (repo.getAccount("acc_interop")?.note !== "rust-edited-note") {
    throw new Error("note update did not persist");
  }
  if (repo.getSettings().intervalMinutes !== 120.5) {
    throw new Error(`settings intervalMinutes did not persist: ${repo.getSettings().intervalMinutes}`);
  }
  if (repo.getSettings().jitterMinutes !== 0.5) {
    throw new Error(`settings jitterMinutes did not persist: ${repo.getSettings().jitterMinutes}`);
  }
} finally {
  repo.close();
}
"#;
    run_node_script(
        verify_rust_sealed_js,
        &[
            ("TEST_DB_FILE", &paths.database_file),
            ("TEST_KEY_FILE", &paths.ipc_key_file),
        ],
    );
}

#[test]
fn master_key_fail_closed_and_shared_config_reuse_and_explicit_reset() {
    let ws = TempWorkspace::new("keeper-interop-key-policy");
    let paths_a = ws.paths("data-a");
    let paths_b = ws.paths("data-b");

    // 1. 全新环境（无 ipc.key 且无 keeper.db）自动创建 ipc.key 与 v19 库。
    let core_a = KeeperCore::open(&paths_a, Some("0.2.21".into())).unwrap();
    let created_key = std::fs::read_to_string(&paths_a.ipc_key_file).unwrap();
    assert_eq!(created_key.trim().len(), 44);
    let acc_a = core_a
        .create_account(&keeper_core::dto::CreateAccountInput {
            note: Some("keep-me".into()),
            ..Default::default()
        })
        .unwrap();
    core_a.shutdown().unwrap();
    drop(core_a);

    // 2. 新建第二个数据目录（共享同一配置根）必须复用现有 ipc.key，绝不覆盖。
    let core_b = KeeperCore::open(&paths_b, Some("0.2.21".into())).unwrap();
    assert_eq!(
        std::fs::read_to_string(&paths_b.ipc_key_file).unwrap(),
        created_key
    );
    core_b.shutdown().unwrap();
    drop(core_b);

    // 写入一条加密密文以便后续验证显式重置能清空密文列但保留账号本身。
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

    // 3. 删除 ipc.key 后，目标 keeper.db 已存在 -> 必须阻断启动（KEY_MISSING），绝不自动重建。
    std::fs::remove_file(&paths_a.ipc_key_file).unwrap();
    let missing_err = KeeperCore::open(&paths_a, None)
        .err()
        .expect("缺钥应阻断启动");
    assert_eq!(missing_err.code, codes::KEY_MISSING);
    assert!(!paths_a.ipc_key_file.exists());

    // 4. 损坏 ipc.key -> 必须阻断启动（KEY_CORRUPTED），绝不覆盖原损坏文件。
    std::fs::write(&paths_a.ipc_key_file, "corrupted-key-content").unwrap();
    let corrupt_err = KeeperCore::open(&paths_a, None)
        .err()
        .expect("坏钥应阻断启动");
    assert_eq!(corrupt_err.code, codes::KEY_CORRUPTED);
    assert_eq!(
        std::fs::read_to_string(&paths_a.ipc_key_file).unwrap(),
        "corrupted-key-content"
    );

    // 4b. 不可读 ipc.key（目录占位模拟） -> 必须阻断启动（KEY_UNREADABLE），不覆盖原路径。
    std::fs::remove_file(&paths_a.ipc_key_file).unwrap();
    std::fs::create_dir_all(&paths_a.ipc_key_file).unwrap();
    let unreadable_err = KeeperCore::open(&paths_a, None)
        .err()
        .expect("不可读密钥路径应阻断启动");
    assert_eq!(unreadable_err.code, codes::KEY_UNREADABLE);
    assert!(paths_a.ipc_key_file.is_dir());
    std::fs::remove_dir(&paths_a.ipc_key_file).unwrap();
    std::fs::write(&paths_a.ipc_key_file, "corrupted-key-content").unwrap();

    // 4c. R4: 坏钥且数据库迁移账本不匹配时，reset_key_and_open 必须先发现不兼容，原样保留密钥与密文。
    {
        let conn = rusqlite::Connection::open(&paths_a.database_file).unwrap();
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
            .expect("账本不匹配时重置必须先失败而不清凭据");
        assert_eq!(mismatch_err.code, codes::MIGRATION_CHECKSUM_MISMATCH);
        assert_eq!(
            std::fs::read_to_string(&paths_a.ipc_key_file).unwrap(),
            "corrupted-key-content",
            "数据库校验失败时绝不能替换原 ipc.key"
        );

        // 确认密文未被清空，并恢复 v14 校验和以便后续验证正常重置。
        let conn = rusqlite::Connection::open(&paths_a.database_file).unwrap();
        let imap_sealed: Option<String> = conn
            .query_row(
                "SELECT imap_sealed_password FROM mail_settings WHERE singleton_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(imap_sealed.is_some(), "数据库校验失败时绝不能清空已有密文");
        conn.execute(
            "UPDATE schema_migrations SET checksum = ?1 WHERE version = 14",
            [original_v14],
        )
        .unwrap();
    }

    // 5. 经显式二次确认重置密钥并清空密文 -> 重建合法密钥，清空 4 类密文列，保留业务账号。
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
