//! CDP Target / OOPIF 会话注册表。
//!
//! 承接 P0 验证 A 关键修复：
//! 1. 收到 `Target.attachedToTarget` 时先以 `ready = false` 入表，再异步执行初始化命令；
//! 2. Chrome 发射 `Target.targetInfoChanged` 时外层 `sessionId` 是父页面会话，因此严格按
//!    `params.targetInfo.targetId` 匹配更新子帧（OOPIF）URL，消除初始化竞态丢失。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::cdp::client::CdpError;

#[derive(Debug, Clone)]
pub struct AttachedTarget {
    pub target_id: String,
    pub session_id: String,
    pub target_type: String,
    pub url: String,
    pub ready: bool,
    pub error: Option<String>,
}

#[derive(Clone, Default)]
pub struct TargetRegistry {
    targets: Arc<Mutex<HashMap<String, AttachedTarget>>>,
    notify: Arc<Notify>,
}

impl TargetRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_pending(&self, target: AttachedTarget) {
        if let Ok(mut guard) = self.targets.lock() {
            guard.insert(target.session_id.clone(), target);
        }
        self.notify.notify_waiters();
    }

    pub fn mark_ready(&self, session_id: &str) {
        if let Ok(mut guard) = self.targets.lock() {
            if let Some(entry) = guard.get_mut(session_id) {
                entry.ready = true;
                entry.error = None;
            }
        }
        self.notify.notify_waiters();
    }

    pub fn mark_failed(&self, session_id: &str, error: String) {
        if let Ok(mut guard) = self.targets.lock() {
            if let Some(entry) = guard.get_mut(session_id) {
                entry.ready = false;
                entry.error = Some(error);
            }
        }
        self.notify.notify_waiters();
    }

    /// 按 `targetInfo.targetId` 更新 URL（兼容 `Target.targetInfoChanged` 外层为父会话的场景）。
    pub fn update_url_by_target_id(&self, target_id: &str, url: &str) {
        let mut updated = false;
        if let Ok(mut guard) = self.targets.lock() {
            for entry in guard.values_mut() {
                if entry.target_id == target_id {
                    entry.url = url.to_string();
                    updated = true;
                }
            }
        }
        if updated {
            self.notify.notify_waiters();
        }
    }

    pub fn remove(&self, session_id: &str) {
        if let Ok(mut guard) = self.targets.lock() {
            guard.remove(session_id);
        }
        self.notify.notify_waiters();
    }

    pub fn list_all(&self) -> Vec<AttachedTarget> {
        self.targets
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn list_ready_pages(&self) -> Vec<AttachedTarget> {
        self.targets
            .lock()
            .map(|g| {
                g.values()
                    .filter(|t| t.ready && t.target_type == "page")
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn find_primary_page(&self) -> Option<AttachedTarget> {
        let pages = self.list_ready_pages();
        pages
            .iter()
            .find(|t| t.url == "about:blank")
            .or_else(|| pages.first())
            .cloned()
    }

    pub async fn wait_for_target(
        &self,
        target_type: &str,
        url_contains: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<AttachedTarget, CdpError> {
        self.wait_for_target_excluding(target_type, url_contains, None, timeout, cancel)
            .await
    }

    pub async fn wait_for_target_excluding(
        &self,
        target_type: &str,
        url_contains: &str,
        exclude_session_id: Option<&str>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<AttachedTarget, CdpError> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(CdpError::Cancelled);
            }
            if let Ok(guard) = self.targets.lock() {
                if let Some(found) = guard.values().find(|t| {
                    t.ready
                        && t.target_type == target_type
                        && (url_contains.is_empty() || t.url.contains(url_contains))
                        && exclude_session_id != Some(t.session_id.as_str())
                }) {
                    return Ok(found.clone());
                }
                if let Some(failed) = guard.values().find(|t| {
                    t.error.is_some()
                        && t.target_type == target_type
                        && (url_contains.is_empty() || t.url.contains(url_contains))
                        && exclude_session_id != Some(t.session_id.as_str())
                }) {
                    return Err(CdpError::Protocol {
                        code: -1,
                        message: failed.error.clone().unwrap_or_default(),
                    });
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CdpError::Timeout(format!(
                    "等待 target(type={target_type}, url~={url_contains}) 超时"
                )));
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(CdpError::Cancelled),
                _ = tokio::time::timeout(remaining.min(Duration::from_millis(100)), self.notify.notified()) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_info_changed_matches_by_target_id_even_before_ready() {
        let reg = TargetRegistry::new();
        reg.insert_pending(AttachedTarget {
            target_id: "frame-1".into(),
            session_id: "sess-oopif".into(),
            target_type: "iframe".into(),
            url: "about:blank".into(),
            ready: false,
            error: None,
        });
        reg.update_url_by_target_id("frame-1", "http://localhost:9999/v2/hme");
        reg.mark_ready("sess-oopif");

        let all = reg.list_all();
        assert_eq!(all.len(), 1);
        assert!(all[0].ready);
        assert_eq!(all[0].url, "http://localhost:9999/v2/hme");
    }
}
