//! `keeper-core` 进程内事件广播通道（供壳层单点转发到前端事件总线）。

use serde_json::Value;

/// 核内广播事件：名称与前端 `EventName` 严格一致。
#[derive(Debug, Clone)]
pub struct CoreEvent {
    pub name: &'static str,
    pub payload: Value,
}

impl CoreEvent {
    pub fn new(name: &'static str, payload: Value) -> Self {
        Self { name, payload }
    }
}
