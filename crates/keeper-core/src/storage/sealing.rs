//! 共享配置根 `ipc.key` 安全加载（fail-closed）与 `sealedBox` 字节级兼容加密。
//!
//! 严格对齐 `src/persistence/sealedBox.js`、`accountPlans.js` 与 `mailCredentials.js`：
//! - IKM：`ipc.key` 去空白后的 44 字符标准 Base64 文本本身的 UTF-8 字节（非解码后的 32 字节）；
//! - HKDF-SHA256：`salt = b""`，`len = 32`；
//! - AES-256-GCM 密文字节序：`base64_standard( IV[12] || AuthTag[16] || Ciphertext[...] )`。

use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use aes_gcm::aead::AeadInPlace;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
use base64::Engine;
use hkdf::Hkdf;
use rand::RngCore;
use rusqlite::{Connection, OpenFlags};
use sha2::Sha256;

use crate::error::{codes, CoreError};

pub const IV_BYTES: usize = 12;
pub const TAG_BYTES: usize = 16;

pub const ACCOUNT_ACCESS_TOKEN_INFO: &[u8] = b"keeper/account-access-token/v1";
pub const MAIL_CREDENTIALS_INFO: &[u8] = b"keeper/mail-credentials/v1";
pub const MAIL_SETTINGS_AAD: &str = "mail_settings:1";

/// 经过校验的共享配置根主密钥（44 字符标准 Base64 文本，对应 32 字节随机数）。
#[derive(Clone, PartialEq, Eq)]
pub struct MasterKey(String);

impl MasterKey {
    /// 校验已有文本是否为合法的 32 字节标准 Base64 主密钥。
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let trimmed = raw.trim();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(trimmed)
            .map_err(|_| {
                CoreError::new(
                    codes::KEY_CORRUPTED,
                    "主密钥文件 ipc.key 不是合法的 Base64 格式，已停止写入以保护现有加密凭据。请恢复原 ipc.key，或经明确确认后重置全部加密凭据。",
                    false,
                )
            })?;
        if trimmed.len() != 44 || decoded.len() != 32 {
            return Err(CoreError::new(
                codes::KEY_CORRUPTED,
                "主密钥文件 ipc.key 长度无效（必须为 32 字节标准 Base64），已停止写入以保护现有加密凭据。请恢复原 ipc.key，或经明确确认后重置全部加密凭据。",
                false,
            ));
        }
        Ok(Self(trimmed.to_string()))
    }

    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        Self(base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey([REDACTED])")
    }
}

/// Fail-closed 加载或初始化共享配置根 `ipc.key`。
///
/// 精确策略：
/// 1. 若 `key_file` 已存在：
///    - 合法 -> 复核权限并复用（新建或切换数据目录绝不覆盖）；
///    - 格式损坏或非 UTF-8 -> 返回 `KEY_CORRUPTED`，绝不覆写；
///    - 不可读（权限不足、路径是目录等） -> 返回 `KEY_UNREADABLE`，绝不覆写。
/// 2. 若 `key_file` 不存在：
///    - 若目标 `database_file` 已存在 -> 返回 `KEY_MISSING` 阻断启动，绝不静默重建；
///    - 仅当无 `key_file` 且无 `database_file` 的全新初始化场景 -> 原子创建新 `ipc.key`。
pub fn load_or_init_master_key(
    key_file: &Path,
    database_file: &Path,
) -> Result<MasterKey, CoreError> {
    match std::fs::read_to_string(key_file) {
        Ok(existing) => {
            let key = MasterKey::parse(&existing)?;
            restrict_permissions(key_file)?;
            Ok(key)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match std::fs::symlink_metadata(database_file) {
                Ok(_) => Err(CoreError::new(
                    codes::KEY_MISSING,
                    format!(
                        "目标数据库（{}）已存在，但共享配置根缺少主密钥文件（{}）。已停止启动与写入，请恢复原 ipc.key，或经明确二次确认后重置全部加密凭据。",
                        database_file.display(),
                        key_file.display()
                    ),
                    false,
                )),
                Err(db_err) if db_err.kind() == ErrorKind::NotFound => {
                    write_key_atomically(key_file)
                }
                Err(db_err) => Err(CoreError::new(
                    codes::KEY_UNREADABLE,
                    format!(
                        "无法检查目标数据库状态（{}）：{db_err}。已停止写入以保护现有数据。",
                        database_file.display()
                    ),
                    false,
                )),
            }
        }
        Err(error) if error.kind() == ErrorKind::InvalidData => Err(CoreError::new(
            codes::KEY_CORRUPTED,
            format!(
                "主密钥文件（{}）内容损坏（非有效 UTF-8 文本），已停止写入。请恢复原 ipc.key，或经明确二次确认后重置全部加密凭据。",
                key_file.display()
            ),
            false,
        )),
        Err(error) => Err(CoreError::new(
            codes::KEY_UNREADABLE,
            format!(
                "无法读取主密钥文件（{}）：{error}。已停止写入，请检查文件权限后重试。",
                key_file.display()
            ),
            false,
        )),
    }
}

/// 若 `key_file` 已存在且为合法 32 字节标准 Base64 密钥，则返回 `Some(MasterKey)`；不创建也不修改任何文件。
pub fn try_read_valid_master_key(key_file: &Path) -> Option<MasterKey> {
    let existing = std::fs::read_to_string(key_file).ok()?;
    MasterKey::parse(&existing).ok()
}

/// 已落盘且收紧权限的临时主密钥，待数据库清空事务提交后再原子发布到 `ipc.key`。
///
/// 若中途出错未发布，`Drop` 会自动清理临时文件，原 `ipc.key` 不受任何影响。
pub struct StagedMasterKey {
    key_file: std::path::PathBuf,
    temp_file: std::path::PathBuf,
    key: MasterKey,
    published: bool,
}

impl StagedMasterKey {
    pub fn stage(key_file: &Path) -> Result<Self, CoreError> {
        let key = MasterKey::generate();
        if let Some(parent) = key_file.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                CoreError::internal(format!("创建配置目录失败（{}）：{error}", parent.display()))
            })?;
        }
        let temp_file = key_file.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let write_result = (|| -> Result<(), CoreError> {
            std::fs::write(&temp_file, key.as_str())
                .map_err(|error| CoreError::internal(format!("写入主密钥临时文件失败：{error}")))?;
            restrict_permissions(&temp_file)?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&temp_file);
            return Err(err);
        }
        Ok(Self {
            key_file: key_file.to_path_buf(),
            temp_file,
            key,
            published: false,
        })
    }

    pub fn publish(mut self) -> Result<MasterKey, CoreError> {
        std::fs::rename(&self.temp_file, &self.key_file)
            .map_err(|error| CoreError::internal(format!("保存主密钥文件失败：{error}")))?;
        self.published = true;
        restrict_permissions(&self.key_file)?;
        Ok(self.key.clone())
    }
}

impl Drop for StagedMasterKey {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_file(&self.temp_file);
        }
    }
}

/// 在已打开的 SQLite 连接上通过 `IMMEDIATE` 事务清空加密凭据列并立即提交。
pub fn clear_database_secrets_in_conn(conn: &mut Connection) -> Result<(), CoreError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if table_exists(&tx, "vps_nodes")? {
        tx.execute("UPDATE vps_nodes SET sealed_deploy_secrets=NULL, sealed_ssh_secret=NULL,save_ssh_secret=0,deploy_status='draft',verify_status='untested',last_verify_json=NULL WHERE sealed_ssh_secret IS NOT NULL OR sealed_deploy_secrets IS NOT NULL",[])?;
    }
    if table_exists(&tx, "do_accounts")? {
        tx.execute(
            "UPDATE do_accounts SET sealed_api_token = NULL, token_hint = NULL WHERE sealed_api_token IS NOT NULL",
            [],
        )?;
    }
    if table_exists(&tx, "do_pool_presets")? {
        tx.execute(
            "UPDATE do_pool_presets SET sealed_secrets = NULL WHERE sealed_secrets IS NOT NULL",
            [],
        )?;
    }
    if table_exists(&tx, "account_plans")? {
        tx.execute(
            "UPDATE account_plans SET sealed_token = NULL WHERE sealed_token IS NOT NULL",
            [],
        )?;
    }
    if table_exists(&tx, "mail_settings")? {
        tx.execute(
            "UPDATE mail_settings SET imap_sealed_password = NULL WHERE imap_sealed_password IS NOT NULL",
            [],
        )?;
    }
    if table_exists(&tx, "account_credentials")? {
        tx.execute("DELETE FROM account_credentials", [])?;
    }
    tx.commit()?;
    Ok(())
}

/// 仅在用户明确二次确认后调用：重置主密钥并清空数据库中无法再解密的 4 类加密凭据列。
///
/// 顺序保证一致性（R3）：
/// 1. 先准备好权限受限的新密钥临时文件；
/// 2. 若目标库存在，开启 `IMMEDIATE` 事务清空密文列并先提交事务（失败则回滚且原 `ipc.key` 不变）；
/// 3. 提交成功后再原子发布新 `ipc.key`。
pub fn reset_master_key_and_clear_database_secrets(
    key_file: &Path,
    database_file: &Path,
) -> Result<MasterKey, CoreError> {
    let staged = StagedMasterKey::stage(key_file)?;

    if database_file.exists() {
        let mut conn = Connection::open_with_flags(
            database_file,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        clear_database_secrets_in_conn(&mut conn)?;
    }

    staged.publish()
}

fn table_exists(conn: &Connection, table_name: &str) -> Result<bool, CoreError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table_name],
        |row| row.get(0),
    )?;
    Ok(exists)
}

fn write_key_atomically(key_file: &Path) -> Result<MasterKey, CoreError> {
    StagedMasterKey::stage(key_file)?.publish()
}

#[cfg(unix)]
pub(crate) fn restrict_permissions(path: &Path) -> Result<(), CoreError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(if path.is_dir() { 0o700 } else { 0o600 }),
    )
    .map_err(|error| {
        CoreError::new(
            codes::KEY_PERMISSION_FAILED,
            format!("无法限制主密钥文件权限（{}）：{error}", path.display()),
            false,
        )
    })
}

#[cfg(windows)]
pub(crate) fn restrict_permissions(path: &Path) -> Result<(), CoreError> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, WIN32_ERROR};
    use windows::Win32::Security::Authorization::{
        SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, SET_ACCESS, SE_FILE_OBJECT,
        TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    fn perm_err(path: &Path, detail: impl fmt::Display) -> CoreError {
        CoreError::new(
            codes::KEY_PERMISSION_FAILED,
            format!("无法限制主密钥文件权限（{}）：{detail}", path.display()),
            false,
        )
    }

    // [F6] 使用 Windows 原生受保护 DACL（替代 icacls.exe 子进程）：
    // 清空继承与一切显式旧 ACE（如 BUILTIN\Users:(R)），仅授予当前进程用户 SID 完全控制权。
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| perm_err(path, format!("OpenProcessToken 失败：{e}")))?;

        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _token_guard = HandleGuard(token);

        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            return Err(perm_err(path, "无法查询当前用户 SID 长度"));
        }
        let mut buffer = vec![0u8; needed as usize];
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
        .map_err(|e| perm_err(path, format!("GetTokenInformation 失败：{e}")))?;

        let token_user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let user_sid = token_user.User.Sid;

        let explicit = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS.0,
            grfAccessMode: SET_ACCESS,
            grfInheritance: if path.is_dir() {
                windows::Win32::Security::OBJECT_INHERIT_ACE
                    | windows::Win32::Security::CONTAINER_INHERIT_ACE
            } else {
                NO_INHERITANCE
            },
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: Default::default(),
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: PWSTR(user_sid.0 as *mut u16),
            },
        };

        let mut new_acl: *mut ACL = std::ptr::null_mut();
        let acl_status = SetEntriesInAclW(Some(&[explicit]), None, &mut new_acl);
        if acl_status != WIN32_ERROR(0) || new_acl.is_null() {
            return Err(perm_err(
                path,
                format!("SetEntriesInAclW 失败（错误码 {}）", acl_status.0),
            ));
        }

        struct AclGuard(*mut ACL);
        impl Drop for AclGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        let _ = LocalFree(Some(HLOCAL(self.0 as *mut c_void)));
                    }
                }
            }
        }
        let _acl_guard = AclGuard(new_acl);

        let mut wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let sec_status = SetNamedSecurityInfoW(
            PWSTR(wide_path.as_mut_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(new_acl),
            None,
        );
        if sec_status != WIN32_ERROR(0) {
            return Err(perm_err(
                path,
                format!("SetNamedSecurityInfoW 失败（错误码 {}）", sec_status.0),
            ));
        }
    }
    Ok(())
}

/// 基于主密钥派生独立用途的 256-bit AES-GCM 密钥。
///
/// `ikm` 为 `ipc.key` 去空白后的 Base64 原文 UTF-8 字节，`salt = ""`。
pub fn derive_sealing_key(ipc_key_text: &str, info: &[u8]) -> [u8; 32] {
    let hk = Hkdf::<Sha256>::new(Some(b""), ipc_key_text.as_bytes());
    let mut okm = [0u8; 32];
    hk.expand(info, &mut okm)
        .expect("32-byte HKDF-SHA256 output is always valid");
    okm
}

/// 使用 AES-256-GCM 密封明文，格式为 `base64(IV[12] || Tag[16] || Ciphertext[...])`。
pub fn seal_secret(key: &[u8; 32], aad: &str, plaintext: &str) -> Result<String, CoreError> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| CoreError::internal("初始化 AES-256-GCM 密钥失败"))?;
    let mut iv = [0u8; IV_BYTES];
    rand::rng().fill_bytes(&mut iv);

    let mut ciphertext = plaintext.as_bytes().to_vec();
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&iv), aad.as_bytes(), &mut ciphertext)
        .map_err(|_| CoreError::internal("AES-256-GCM 加密失败"))?;

    let mut combined = Vec::with_capacity(IV_BYTES + TAG_BYTES + ciphertext.len());
    combined.extend_from_slice(&iv);
    combined.extend_from_slice(tag.as_slice());
    combined.extend_from_slice(&ciphertext);
    Ok(base64::engine::general_purpose::STANDARD.encode(&combined))
}

/// 解封 `base64(IV[12] || Tag[16] || Ciphertext[...])`；认证失败或格式损坏时返回 `None`。
pub fn unseal_secret(key: &[u8; 32], aad: &str, sealed: &str) -> Option<String> {
    let trimmed = sealed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .ok()?;
    if data.len() < IV_BYTES + TAG_BYTES {
        return None;
    }

    let iv = &data[..IV_BYTES];
    let tag = Tag::from_slice(&data[IV_BYTES..IV_BYTES + TAG_BYTES]);
    let mut buffer = data[IV_BYTES + TAG_BYTES..].to_vec();

    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    cipher
        .decrypt_in_place_detached(Nonce::from_slice(iv), aad.as_bytes(), &mut buffer, tag)
        .ok()?;
    String::from_utf8(buffer).ok()
}

pub const VPS_SECRETS_INFO: &[u8] = b"keeper/vps-vpn-secrets/v1";
pub const DO_POOL_SECRETS_INFO: &[u8] = b"keeper/do-pool-secrets/v1";
#[derive(Clone)]
pub struct SealingBox {
    vps_secrets_key: [u8; 32],
    do_pool_secrets_key: [u8; 32],
    access_token_key: [u8; 32],
    mail_credentials_key: [u8; 32],
}

impl fmt::Debug for SealingBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SealingBox([REDACTED])")
    }
}

impl SealingBox {
    pub fn from_master_key(master_key: &MasterKey) -> Self {
        Self {
            vps_secrets_key: derive_sealing_key(master_key.as_str(), VPS_SECRETS_INFO),
            do_pool_secrets_key: derive_sealing_key(master_key.as_str(), DO_POOL_SECRETS_INFO),
            access_token_key: derive_sealing_key(master_key.as_str(), ACCOUNT_ACCESS_TOKEN_INFO),
            mail_credentials_key: derive_sealing_key(master_key.as_str(), MAIL_CREDENTIALS_INFO),
        }
    }

    pub fn seal_do_account_token(&self, id: &str, value: &str) -> Result<String, CoreError> {
        seal_secret(
            &self.do_pool_secrets_key,
            &format!("do_account:{id}:token"),
            value,
        )
    }

    pub fn unseal_do_account_token(&self, id: &str, value: &str) -> Option<String> {
        unseal_secret(
            &self.do_pool_secrets_key,
            &format!("do_account:{id}:token"),
            value,
        )
    }

    pub fn seal_do_preset_secrets(&self, id: &str, value: &str) -> Result<String, CoreError> {
        seal_secret(
            &self.do_pool_secrets_key,
            &format!("do_preset:{id}:secrets"),
            value,
        )
    }

    pub fn unseal_do_preset_secrets(&self, id: &str, value: &str) -> Option<String> {
        unseal_secret(
            &self.do_pool_secrets_key,
            &format!("do_preset:{id}:secrets"),
            value,
        )
    }

    pub fn seal_vps_ssh_secret(&self, id: &str, value: &str) -> Result<String, CoreError> {
        seal_secret(&self.vps_secrets_key, &format!("vps:{id}:ssh"), value)
    }
    pub fn unseal_vps_ssh_secret(&self, id: &str, value: &str) -> Option<String> {
        unseal_secret(&self.vps_secrets_key, &format!("vps:{id}:ssh"), value)
    }
    pub fn seal_vps_deploy_secrets(&self, id: &str, value: &str) -> Result<String, CoreError> {
        seal_secret(&self.vps_secrets_key, &format!("vps:{id}:deploy"), value)
    }
    pub fn unseal_vps_deploy_secrets(&self, id: &str, value: &str) -> Option<String> {
        unseal_secret(&self.vps_secrets_key, &format!("vps:{id}:deploy"), value)
    }

    pub fn seal_access_token(&self, account_id: &str, token: &str) -> Result<String, CoreError> {
        seal_secret(&self.access_token_key, account_id, token)
    }

    pub fn unseal_access_token(&self, account_id: &str, sealed: &str) -> Option<String> {
        unseal_secret(&self.access_token_key, account_id, sealed)
    }

    pub fn seal_imap_password(&self, password: &str) -> Result<String, CoreError> {
        seal_secret(&self.mail_credentials_key, MAIL_SETTINGS_AAD, password)
    }

    pub fn unseal_imap_password(&self, sealed: &str) -> Option<String> {
        unseal_secret(&self.mail_credentials_key, MAIL_SETTINGS_AAD, sealed)
    }

    pub fn seal_account_password(
        &self,
        account_id: &str,
        password: &str,
    ) -> Result<String, CoreError> {
        let aad = format!("{account_id}:password");
        seal_secret(&self.mail_credentials_key, &aad, password)
    }

    pub fn unseal_account_password(&self, account_id: &str, sealed: &str) -> Option<String> {
        let aad = format!("{account_id}:password");
        unseal_secret(&self.mail_credentials_key, &aad, sealed)
    }

    pub fn seal_account_totp(
        &self,
        account_id: &str,
        totp_secret: &str,
    ) -> Result<String, CoreError> {
        let aad = format!("{account_id}:totp");
        seal_secret(&self.mail_credentials_key, &aad, totp_secret)
    }

    pub fn unseal_account_totp(&self, account_id: &str, sealed: &str) -> Option<String> {
        let aad = format!("{account_id}:totp");
        unseal_secret(&self.mail_credentials_key, &aad, sealed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_key_on_fresh_env_and_reuses_across_new_data_directories() {
        let root = temp_dir("keeper-key-fresh");
        let key_file = root.join("config").join("ipc.key");
        let db1 = root.join("data-1").join("keeper.db");
        let db2 = root.join("data-2").join("keeper.db");

        let first = load_or_init_master_key(&key_file, &db1).unwrap();
        assert_eq!(first.as_str().len(), 44);
        assert!(key_file.is_file());

        // 切换到另一个尚未建库的新数据目录时，必须复用共享配置根里已有合法 ipc.key。
        let second = load_or_init_master_key(&key_file, &db2).unwrap();
        assert_eq!(first, second);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn corrupted_or_wrong_length_key_fails_closed_without_overwriting() {
        let root = temp_dir("keeper-key-corrupt");
        let key_file = root.join("ipc.key");
        let db_file = root.join("keeper.db");

        std::fs::write(&key_file, "not-valid-base64!!").unwrap();
        let err = load_or_init_master_key(&key_file, &db_file).unwrap_err();
        assert_eq!(err.code, codes::KEY_CORRUPTED);
        assert_eq!(
            std::fs::read_to_string(&key_file).unwrap(),
            "not-valid-base64!!"
        );

        // 合法 Base64 但仅 16 字节：同样必须停写阻断，不覆盖原文件。
        let short_key = base64::engine::general_purpose::STANDARD.encode([7u8; 16]);
        std::fs::write(&key_file, &short_key).unwrap();
        let err = load_or_init_master_key(&key_file, &db_file).unwrap_err();
        assert_eq!(err.code, codes::KEY_CORRUPTED);
        assert_eq!(std::fs::read_to_string(&key_file).unwrap(), short_key);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn unreadable_key_path_fails_closed_without_replacing() {
        let root = temp_dir("keeper-key-unreadable");
        let key_file = root.join("ipc.key");
        let db_file = root.join("keeper.db");

        // 目录占位模拟不可读路径（跨平台稳定复现，无需管理员改 ACL）。
        std::fs::create_dir_all(&key_file).unwrap();
        let err = load_or_init_master_key(&key_file, &db_file).unwrap_err();
        assert_eq!(err.code, codes::KEY_UNREADABLE);
        assert!(key_file.is_dir());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_key_blocks_when_database_exists_but_creates_when_absent() {
        let root = temp_dir("keeper-key-missing");
        let key_file = root.join("config").join("ipc.key");
        let db_file = root.join("data").join("keeper.db");
        std::fs::create_dir_all(db_file.parent().unwrap()).unwrap();
        std::fs::write(&db_file, b"existing-db").unwrap();

        let err = load_or_init_master_key(&key_file, &db_file).unwrap_err();
        assert_eq!(err.code, codes::KEY_MISSING);
        assert!(!key_file.exists(), "存在旧库时绝不能自动生成新 ipc.key");

        // 删除旧库后即属于全新环境，可自动创建。
        std::fs::remove_file(&db_file).unwrap();
        let created = load_or_init_master_key(&key_file, &db_file).unwrap();
        assert_eq!(created.as_str().len(), 44);
        assert!(key_file.is_file());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn vps_aad_prevents_swapping_rows_or_columns() {
        let b = SealingBox::from_master_key(&MasterKey::generate());
        let s = b.seal_vps_ssh_secret("one", "test").unwrap();
        assert_eq!(b.unseal_vps_ssh_secret("one", &s).as_deref(), Some("test"));
        assert!(b.unseal_vps_ssh_secret("two", &s).is_none());
        assert!(b.unseal_vps_deploy_secrets("one", &s).is_none());
    }
    #[test]
    fn sealed_box_round_trips_all_four_domains_and_enforces_aad_isolation() {
        let key = MasterKey::generate();
        let box_ = SealingBox::from_master_key(&key);

        let token = box_.seal_access_token("acc_1", "tok_secret").unwrap();
        assert_eq!(
            box_.unseal_access_token("acc_1", &token).as_deref(),
            Some("tok_secret")
        );
        assert_eq!(box_.unseal_access_token("acc_2", &token), None);

        let imap = box_.seal_imap_password("imap_pw").unwrap();
        assert_eq!(box_.unseal_imap_password(&imap).as_deref(), Some("imap_pw"));

        let pw = box_.seal_account_password("acc_1", "acc_pw").unwrap();
        assert_eq!(
            box_.unseal_account_password("acc_1", &pw).as_deref(),
            Some("acc_pw")
        );
        assert_eq!(box_.unseal_account_totp("acc_1", &pw), None);

        let totp = box_.seal_account_totp("acc_1", "JBSWY3DPEHPK3PXP").unwrap();
        assert_eq!(
            box_.unseal_account_totp("acc_1", &totp).as_deref(),
            Some("JBSWY3DPEHPK3PXP")
        );
        assert_eq!(box_.unseal_account_password("acc_1", &totp), None);
    }

    #[test]
    fn reset_failure_on_busy_database_preserves_original_key_and_secrets() {
        let root = temp_dir("keeper-key-r3-busy");
        let key_file = root.join("config").join("ipc.key");
        let db_file = root.join("data").join("keeper.db");
        std::fs::create_dir_all(key_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(db_file.parent().unwrap()).unwrap();

        std::fs::write(&key_file, "broken-key-before-reset").unwrap();
        let mut reader = Connection::open(&db_file).unwrap();
        reader
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        reader
            .execute_batch(
                "CREATE TABLE mail_settings (singleton_id INTEGER PRIMARY KEY, imap_sealed_password TEXT);
                 INSERT INTO mail_settings VALUES (1, 'old-sealed-imap');",
            )
            .unwrap();

        // 在回滚日志模式下保持一个已获取读锁的事务，使重置的 IMMEDIATE 事务提交失败并返回 DATABASE_BUSY。
        let tx = reader.transaction().unwrap();
        let _: i64 = tx
            .query_row("SELECT COUNT(*) FROM mail_settings", [], |r| r.get(0))
            .unwrap();

        let err = reset_master_key_and_clear_database_secrets(&key_file, &db_file).unwrap_err();
        assert_eq!(err.code, codes::DATABASE_BUSY);
        assert_eq!(
            std::fs::read_to_string(&key_file).unwrap(),
            "broken-key-before-reset",
            "数据库提交失败后绝不能留下新密钥"
        );
        let sealed: Option<String> = tx
            .query_row(
                "SELECT imap_sealed_password FROM mail_settings WHERE singleton_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sealed.as_deref(), Some("old-sealed-imap"));
        drop(tx);
        drop(reader);

        // 确认无残留临时密钥文件。
        let leftovers: Vec<_> = std::fs::read_dir(key_file.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(windows)]
    #[test]
    fn windows_protected_dacl_strips_explicit_builtin_users_read_ace() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let root = temp_dir("keeper-key-f6-dacl");
        let key_file = root.join("config").join("ipc.key");
        let db_file = root.join("data").join("keeper.db");
        std::fs::create_dir_all(key_file.parent().unwrap()).unwrap();
        let key = MasterKey::generate();
        std::fs::write(&key_file, key.as_str()).unwrap();

        // 模拟从备份恢复带显式 BUILTIN\Users:(R) ACE 的 ipc.key（*S-1-5-32-545 = BUILTIN\Users）。
        let grant = std::process::Command::new("icacls.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .arg(&key_file)
            .arg("/grant")
            .arg("*S-1-5-32-545:(R)")
            .output()
            .expect("执行 icacls 授予测试 ACE 失败");
        assert!(
            grant.status.success(),
            "授予 BUILTIN\\Users:(R) 失败：{}",
            String::from_utf8_lossy(&grant.stderr)
        );

        // 加载主密钥必须通过受保护 DACL 自动移除 BUILTIN\Users 等外部读权限。
        let loaded = load_or_init_master_key(&key_file, &db_file).unwrap();
        assert_eq!(loaded, key);

        let inspect = std::process::Command::new("icacls.exe")
            .creation_flags(CREATE_NO_WINDOW)
            .arg(&key_file)
            .output()
            .expect("读取 ACL 失败");
        assert!(inspect.status.success());
        let stdout = String::from_utf8_lossy(&inspect.stdout);
        let lower = stdout.to_ascii_lowercase();
        assert!(
            !lower.contains("builtin\\users") && !lower.contains("s-1-5-32-545"),
            "受保护 DACL 必须清除 BUILTIN\\Users 读权限，实际 ACL:\n{stdout}"
        );

        std::fs::remove_dir_all(&root).ok();
    }
}
