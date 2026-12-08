//! Profile 磁盘管理与后台自动缓存维护服务。

pub mod maintenance;
pub mod manager;

pub use maintenance::{ProfileMaintenanceService, PROFILE_CACHE_LIMIT_BYTES};
pub use manager::{CacheCleanReport, CacheInspectReport, ProfileAccountRef, ProfileManager};
