//! Profile 磁盘管理与后台自动缓存维护服务。
//!
//! 覆盖四类浏览器 Profile：ChatGPT 账号（`profiles/`）、临时窗口（`temporary-windows/`）、
//! iCloud 账号（`icloud-profiles/`）与 DO 账号（`do-profiles/`）。

pub mod leases;
pub mod maintenance;
pub mod manager;
pub mod storage;

pub use leases::{LaunchClaim, MaintenanceLease, ProfileLeaseRegistry};
pub use maintenance::{ProfileMaintenanceService, PROFILE_CACHE_LIMIT_BYTES};
pub use manager::{CacheCleanReport, CacheInspectReport, ProfileAccountRef, ProfileManager};
pub use storage::{
    OwnerBusyProbe, OwnerSources, OwnersProvider, ProfileKind, ProfileOwner, ProfileOwners,
};
