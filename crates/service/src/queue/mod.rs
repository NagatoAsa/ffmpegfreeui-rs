//! 队列服务模块。
//!
//! - `command`：命令行/参数展示快照（`CommandSettings`、`task_command_text`）；
//! - `wiring`：引擎接线（`QueueWiring`、`QueueStats`、`ShutdownSummary` 与设置重载）；
//! - `bridge`：队列桥/状态/日志/批处理（`QueueService`、`BatchRequest`）；
//! - `view`：队列视图类型（`QueueView`/`TaskView`/`TaskLogView`/`BatchOutcome` 等）。

pub mod bridge;
pub mod command;
pub mod view;
pub mod wiring;

pub use bridge::{BatchRequest, QueueService};
pub use command::{CommandSettings, task_command_text};
pub use view::{
    BatchFailure, BatchOrigin, BatchOutcome, BatchOutcomeKind, LogEntryView, LogLevelView,
    QueueStatsView, QueueView, TaskLogView, TaskPerformanceView, TaskProgressView, TaskView,
};
pub use wiring::{QueueStats, QueueWiring, SAVE_QUEUE_TIMEOUT, ShutdownSummary};
