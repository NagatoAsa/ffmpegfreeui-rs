//! SSE 事件契约（已冻结）。
//!
//! 事件类型名固定为 9 个（顺序与 data 形状表一致）：
//! `snapshot` / `task` / `progress` / `log` / `task_failed` / `notice` / `error` /
//! `batch` / `resync`。事件 id 与缓冲/重放/节流由 `web::sse::EventHub` 实现；
//! 本模块只冻结事件名与 data 形状：
//!
//! | 事件 | data |
//! | --- | --- |
//! | `snapshot` | [`QueueSnapshotDto`](crate::api::queue::QueueSnapshotDto) |
//! | `task` | [`TaskDto`](crate::api::queue::TaskDto) |
//! | `progress` | [`TaskProgressDto`](crate::api::queue::TaskProgressDto)（`id`/`state` 必填） |
//! | `log` | [`LogEventDto`] |
//! | `task_failed` | [`TaskFailedDto`](crate::api::queue::TaskFailedDto) |
//! | `notice` | [`NoticeEventDto`] |
//! | `error` | [`ErrorEventDto`] |
//! | `batch` | [`BatchEventDto`] |
//! | `resync` | [`ResyncEventDto`] |

use serde::{Deserialize, Serialize};

use crate::api::queue::LogEntryDto;

/// 全部 SSE 事件类型名（固定顺序；契约测试钉住顺序与唯一性）。
pub const SSE_EVENT_NAMES: [&str; 9] = [
    "snapshot",
    "task",
    "progress",
    "log",
    "task_failed",
    "notice",
    "error",
    "batch",
    "resync",
];

/// SSE `log` 事件 data：`{task_id, entries, next_seq}`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogEventDto {
    /// 任务 id。
    pub task_id: String,
    /// 新增日志条目。
    pub entries: Vec<LogEntryDto>,
    /// 下一条日志序号（续传游标）。
    pub next_seq: u64,
}

/// 通知等级（SSE `notice` 的 `level`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// 信息。
    Info,
    /// 警告。
    Warning,
    /// 错误。
    Error,
}

/// SSE `notice` 事件 data：`{level, text, key?}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoticeEventDto {
    /// 等级。
    pub level: NoticeLevel,
    /// 简体中文文本。
    pub text: String,
    /// 「不再提示」持久化 key（无则省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// SSE `error` 事件 data：`{title, text}`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ErrorEventDto {
    /// 错误标题。
    pub title: String,
    /// 错误正文（简体中文，可多行）。
    pub text: String,
}

/// 批次失败项（SSE `batch` 的 `failures[]`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BatchFailureDto {
    /// 输入路径。
    pub input: String,
    /// 失败原因（简体中文）。
    pub message: String,
}

/// SSE `batch` 事件 data：`{request_id, added, failures:[{input, message}]}`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BatchEventDto {
    /// 与 `POST /queue/files` 响应一致的批次请求编号。
    pub request_id: u64,
    /// 成功加入队列的任务数。
    pub added: usize,
    /// 失败项列表。
    #[serde(default)]
    pub failures: Vec<BatchFailureDto>,
}

/// SSE `resync` 的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResyncReason {
    /// `Last-Event-ID` 早于缓冲最旧或存在缺口。
    Gap,
    /// 事件 id 来自上一进程（大于当前最新）或服务重启。
    ServerRestart,
}

/// SSE `resync` 事件 data：`{reason:"gap"|"server_restart"}`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResyncEventDto {
    /// 重同步原因。
    pub reason: ResyncReason,
}
