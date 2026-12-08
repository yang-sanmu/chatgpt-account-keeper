//! P4 单进程编排运行时：`SlotManager`、`OperationRegistry`、`BackgroundQueue`、`SchedulerService` 与 `StatusMonitorService`。

pub mod operations;
pub mod queue;
pub mod scheduler;
pub mod slots;
pub mod status_monitor;

pub use operations::{
    describe_join_error, is_terminal_state, OperationDeclareOptions, OperationHandle,
    OperationRegistry, OperationUpdate, TrackedOutcome,
};
pub use queue::{
    BackgroundQueue, DedupeParams, QueueExecutionContext, QueueHandlerOutcome, QueueSettledEvent,
    QueueStage, QueueSubmitRequest, RevalidateVerdict, WorkKind, WorkSource,
};
pub use scheduler::{
    format_epoch_ms_iso, now_epoch_ms, parse_iso_epoch_ms, plan_overdue_recovery, ScheduleClock,
    SchedulerService,
};
pub use slots::{ChromeSlotGuard, SlotManager, SlotSnapshot, WorkSlotGuard};
pub use status_monitor::StatusMonitorService;
