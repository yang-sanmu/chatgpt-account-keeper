//! 稳定错误码与核心错误类型。

use serde::{Deserialize, Serialize};

/// 稳定错误码常量（跨后端与 UI 透出，用于诊断与分支处理）。
pub mod codes {
    pub const VPS_HOST_KEY_UNTRUSTED: &str = "VPS_HOST_KEY_UNTRUSTED";
    pub const VPS_HOST_KEY_MISMATCH: &str = "VPS_HOST_KEY_MISMATCH";
    pub const VPS_SSH_AUTH_FAILED: &str = "VPS_SSH_AUTH_FAILED";
    pub const VPS_SUDO_REQUIRED: &str = "VPS_SUDO_REQUIRED";
    pub const VPS_UNSUPPORTED_OS: &str = "VPS_UNSUPPORTED_OS";
    pub const VPS_TCP_TLS_RST: &str = "VPS_TCP_TLS_RST";
    pub const VPS_DIRECT_BYPASS_UNAVAILABLE: &str = "VPS_DIRECT_BYPASS_UNAVAILABLE";
    pub const VPS_CERT_MISMATCH: &str = "VPS_CERT_MISMATCH";
    pub const VPS_CONNECTION_REFUSED: &str = "VPS_CONNECTION_REFUSED";
    pub const VPS_INVALID_BANNER: &str = "VPS_INVALID_BANNER";
    pub const VPS_DEPLOY_FAILED: &str = "VPS_DEPLOY_FAILED";
    pub const VALIDATION_FAILED: &str = "VALIDATION_FAILED";
    pub const NOT_FOUND: &str = "NOT_FOUND";
    pub const CONFLICT: &str = "CONFLICT";
    pub const BUSY: &str = "BUSY";
    pub const RESOURCE_BUSY: &str = "RESOURCE_BUSY";
    pub const PROFILE_IN_USE: &str = "PROFILE_IN_USE";
    pub const PROXY_UNAVAILABLE: &str = "PROXY_UNAVAILABLE";
    pub const ALREADY_OPEN: &str = "ALREADY_OPEN";
    pub const LOGIN_FORCE_CONFLICT: &str = "LOGIN_FORCE_CONFLICT";
    pub const CHROME_NOT_FOUND: &str = "CHROME_NOT_FOUND";
    pub const EDGE_NOT_FOUND: &str = "EDGE_NOT_FOUND";
    pub const AGENT_DRAINING: &str = "AGENT_DRAINING";
    pub const TIMEOUT: &str = "TIMEOUT";
    pub const CANCELLED: &str = "CANCELLED";
    pub const NOT_IMPLEMENTED: &str = "NOT_IMPLEMENTED";
    pub const INTERNAL: &str = "INTERNAL";

    // 主密钥与存储启动阻断（fail-closed）
    pub const KEY_MISSING: &str = "KEY_MISSING";
    pub const KEY_CORRUPTED: &str = "KEY_CORRUPTED";
    pub const KEY_UNREADABLE: &str = "KEY_UNREADABLE";
    pub const KEY_PERMISSION_FAILED: &str = "KEY_PERMISSION_FAILED";
    pub const DATABASE_TOO_NEW: &str = "DATABASE_TOO_NEW";
    pub const DATABASE_BUSY: &str = "DATABASE_BUSY";
    pub const MIGRATION_CHECKSUM_MISMATCH: &str = "MIGRATION_CHECKSUM_MISMATCH";
    pub const MIGRATION_LEDGER_MISSING: &str = "MIGRATION_LEDGER_MISSING";
    pub const DATABASE_INTEGRITY_FAILED: &str = "DATABASE_INTEGRITY_FAILED";
}

/// 前端与壳层可见的稳定错误载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(codes::INTERNAL, message, false)
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(codes::VALIDATION_FAILED, message, false)
    }
}

/// `keeper-core` 统一错误类型。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("[{code}] {message}")]
pub struct CoreError {
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl CoreError {
    pub fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(codes::VALIDATION_FAILED, message, false)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(codes::NOT_FOUND, message, false)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(codes::CONFLICT, message, false)
    }

    pub fn proxy_unavailable(message: impl Into<String>) -> Self {
        Self::new(codes::PROXY_UNAVAILABLE, message, false)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(codes::INTERNAL, message, false)
    }

    /// 是否属于本地加密主密钥 `ipc.key` 缺失/损坏/不可读导致的 fail-closed 阻断。
    pub fn is_key_blocked(&self) -> bool {
        matches!(
            self.code,
            codes::KEY_MISSING | codes::KEY_CORRUPTED | codes::KEY_UNREADABLE
        )
    }
}

impl From<CoreError> for ApiError {
    fn from(error: CoreError) -> Self {
        Self {
            code: error.code.to_string(),
            message: error.message,
            retryable: error.retryable,
        }
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(error: rusqlite::Error) -> Self {
        match &error {
            rusqlite::Error::SqliteFailure(ffi, _)
                if ffi.code == rusqlite::ErrorCode::DatabaseBusy
                    || ffi.code == rusqlite::ErrorCode::DatabaseLocked =>
            {
                CoreError::new(
                    codes::DATABASE_BUSY,
                    format!("数据库正忙，请稍后重试：{error}"),
                    true,
                )
            }
            _ => CoreError::internal(format!("数据库操作失败：{error}")),
        }
    }
}
