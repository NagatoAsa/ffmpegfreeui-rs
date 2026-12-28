//! Pure queue/SSE model for the browser adapter (no wasm dependencies).
//!
//! `QueueBridgeHttp` (wasm-only) owns the transport; every state transition
//! that can be reasoned about without a browser lives here so `cargo test -p
//! ffmpegfreeui-rs-ui-web` covers it natively:
//!
//! - wire DTOs mirroring `service::api::queue`/`events` (kept local: `ui-web`
//!   never depends on the server crate);
//! - [`QueueCache`]: snapshot/tasks/logs/progress/connection state, SSE event
//!   application, log subscription reference counts + `after_seq` resync state
//!   machine, batch `request_id` correlation and task-detail caching;
//! - [`map_task_dto`]: DTO -> existing `QueueTaskUi` mapping (derives size/ETA
//!   from DTO fields where available and never invents missing fields);
//! - [`QueueCache::command_to_request`] and the free request builders: every
//!   `QueueUiCommand` -> `HttpRequest` (method/path/body/CSRF/If-Match).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::overview::{
    OverviewDocument, render_command_template, render_overview_document,
};
use ffmpegfreeui_rs_core::queue::display_argv;
use ffmpegfreeui_rs_core::queue::progress::{
    format_bitrate, format_compact_time, format_efficiency, format_estimate_size, format_size,
};
use ffmpegfreeui_rs_ui::events::{
    AppUiEvent, QueueBatchAddOutcome, QueueBatchOrigin, UiNoticeLevel,
};
use ffmpegfreeui_rs_ui::pages::queue::{
    QueueBatchAddRequest, QueueFailureUi, QueueLogEntryUi, QueueLogLevel, QueueLogUi,
    QueuePerformanceUi, QueueStats, QueueTaskState, QueueTaskUi, QueueUiCommand, QueueUiSnapshot,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::session::{
    LogRefetch, OpenLogState, ResyncPlan, SseRoute, plan_resync_with_cursors, sse_route,
};

// ---------------------------------------------------------------------------
// API paths shared with `api.rs` (kept here so the pure model can build requests)
// ---------------------------------------------------------------------------

/// Queue snapshot (`GET /api/v1/queue`).
pub const QUEUE_PATH: &str = "/api/v1/queue";
/// Queue semantic actions (`POST /api/v1/queue/actions`).
pub const QUEUE_ACTIONS_PATH: &str = "/api/v1/queue/actions";
/// Full queue order (`PUT /api/v1/queue/order`).
pub const QUEUE_ORDER_PATH: &str = "/api/v1/queue/order";
/// Batch enqueue of media-root paths (`POST /api/v1/queue/files`).
pub const QUEUE_FILES_PATH: &str = "/api/v1/queue/files";
/// Queue self-recovery switch (`GET/PUT /api/v1/queue/recovery`).
pub const QUEUE_RECOVERY_PATH: &str = "/api/v1/queue/recovery";
/// Task resource prefix (`/api/v1/tasks/{id}`).
pub const TASKS_PATH: &str = "/api/v1/tasks";

/// Task resource path.
#[must_use]
pub fn task_path(id: &str) -> String {
    format!("{TASKS_PATH}/{id}")
}

/// Task log subscription path (`POST`/`DELETE /tasks/{id}/log`).
#[must_use]
pub fn task_log_path(id: &str) -> String {
    format!("{TASKS_PATH}/{id}/log")
}

/// Incremental task log refetch path (`GET /tasks/{id}/log?after_seq=`).
#[must_use]
pub fn task_log_after_seq_path(id: &str, after_seq: u64) -> String {
    format!("{TASKS_PATH}/{id}/log?after_seq={after_seq}")
}

// ---------------------------------------------------------------------------
// Wire DTOs (mirror of service::api::queue / events; snake_case JSON)
// ---------------------------------------------------------------------------

/// Queue snapshot (`GET /queue` -> `{snapshot: QueueSnapshotDto}`; SSE `snapshot` data).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueSnapshotDto {
    /// Tasks in queue order.
    #[serde(default)]
    pub tasks: Vec<TaskDto>,
    /// Whether the runtime auto-start switch is on.
    #[serde(default)]
    pub auto_start: bool,
    /// Current concurrency (1..=10).
    #[serde(default)]
    pub concurrency: u32,
    /// Snapshot generation time (Unix ms).
    #[serde(default)]
    pub generated_at_unix_ms: u64,
}

/// Task progress (nested in [`TaskDto`] or SSE `progress` data).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskProgressDto {
    /// Task id (SSE `progress` events only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Percent (0.0..=100.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    /// Speed multiplier (`1.0` = 1x).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    /// FPS (omitted when unavailable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    /// Bitrate (kbit/s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<f64>,
    /// Output size (bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Elapsed time (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Task state (SSE `progress` events only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// Task failure transient summary (mirror of core `TaskFailureSummary`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskFailureDto {
    /// Process spawn failed.
    SpawnFailed,
    /// A stage exited non-zero.
    StageExit {
        /// Exit code (omitted when terminated by a signal).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// Diagnostic advice.
        #[serde(default)]
        advice: String,
        /// Matched key log text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_log: Option<String>,
        /// Stage display name.
        #[serde(default)]
        stage_display: String,
        /// Whether this was the ffprobe stage.
        #[serde(default)]
        is_probe: bool,
    },
}

/// Task list item (mirror of `TaskDto`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskDto {
    /// Task id.
    #[serde(default)]
    pub id: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Input path.
    #[serde(default)]
    pub input: String,
    /// Output path.
    #[serde(default)]
    pub output: String,
    /// Whether the output name was auto-generated.
    #[serde(default)]
    pub output_auto_named: bool,
    /// FFmpeg feature id.
    #[serde(default)]
    pub feature: String,
    /// State (`pending`/`running`/`paused`/`completed`/`stopped`/`error`).
    #[serde(default)]
    pub state: String,
    /// Progress.
    #[serde(default)]
    pub progress: TaskProgressDto,
    /// Current step index (-1 = none).
    #[serde(default)]
    pub current_step: i32,
    /// Step count.
    #[serde(default)]
    pub step_count: usize,
    /// Current step display name.
    #[serde(default)]
    pub step_display: String,
    /// Current step state.
    #[serde(default)]
    pub step_state: String,
    /// Whether the task allows auto-start.
    #[serde(default)]
    pub allow_auto_start: bool,
    /// Whether the task was manually stopped.
    #[serde(default)]
    pub manual_stop: bool,
    /// Whether the task is disconnected (process running but unreachable).
    #[serde(default)]
    pub disconnected: bool,
    /// Input size (bytes).
    #[serde(default)]
    pub input_size: u64,
    /// Elapsed time (ms).
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Whether the task is executing.
    #[serde(default)]
    pub executing: bool,
    /// Current child process PID (omitted when none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Display revision.
    #[serde(default)]
    pub revision: u64,
    /// Actual commands for generated steps.
    #[serde(default)]
    pub step_commands: Vec<String>,
    /// Failure summary (omitted when none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<TaskFailureDto>,
    /// Ready-made command-line argv (omitted for preset tasks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_line_args: Option<Vec<String>>,
}

/// One step of `GET /tasks/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskStepDto {
    /// Step index (0-based).
    #[serde(default)]
    pub index: usize,
    /// Step display name.
    #[serde(default)]
    pub display: String,
    /// Step state.
    #[serde(default)]
    pub state: String,
    /// Step command line.
    #[serde(default)]
    pub command: String,
}

/// Task detail (`GET /tasks/{id}`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskDetailDto {
    /// Task list item.
    #[serde(default)]
    pub task: TaskDto,
    /// Full preset (omitted for command-line tasks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PresetV6>,
    /// Steps.
    #[serde(default)]
    pub steps: Vec<TaskStepDto>,
}

/// One log entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogEntryDto {
    /// Monotonic session sequence number.
    #[serde(default)]
    pub seq: u64,
    /// Local time `HH:MM:SS`.
    #[serde(default)]
    pub time: String,
    /// Category: `system`/`output`/`progress`/`error`.
    #[serde(default)]
    pub category: String,
    /// Log text (single line).
    #[serde(default)]
    pub text: String,
}

/// `GET/POST /tasks/{id}/log` response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskLogDto {
    /// Log entries.
    #[serde(default)]
    pub entries: Vec<LogEntryDto>,
    /// Next sequence number to be assigned (`after_seq` cursor).
    #[serde(default)]
    pub next_seq: u64,
}

/// SSE `log` event data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogEventDto {
    /// Task id.
    #[serde(default)]
    pub task_id: String,
    /// New entries.
    #[serde(default)]
    pub entries: Vec<LogEntryDto>,
    /// Next sequence number cursor.
    #[serde(default)]
    pub next_seq: u64,
}

/// SSE `batch` failure entry.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BatchFailureDto {
    /// Input path.
    #[serde(default)]
    pub input: String,
    /// Failure reason.
    #[serde(default)]
    pub message: String,
}

/// SSE `batch` event data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BatchEventDto {
    /// Batch request id (matches the `POST /queue/files` response).
    #[serde(default)]
    pub request_id: u64,
    /// Number of tasks added.
    #[serde(default)]
    pub added: usize,
    /// Failure items.
    #[serde(default)]
    pub failures: Vec<BatchFailureDto>,
}

/// SSE `notice` event data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NoticeEventDto {
    /// `info`/`warning`/`error`.
    #[serde(default)]
    pub level: String,
    /// Text.
    #[serde(default)]
    pub text: String,
    /// Optional suppress key (not rendered by the Web shell).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// SSE `error` event data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ErrorEventDto {
    /// Title.
    #[serde(default)]
    pub title: String,
    /// Text.
    #[serde(default)]
    pub text: String,
}

/// SSE `task_failed` event data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskFailedDto {
    /// Task id.
    #[serde(default)]
    pub id: String,
    /// Task name.
    #[serde(default)]
    pub name: String,
    /// Failure dialog title.
    #[serde(default)]
    pub title: String,
    /// Exit code (omitted when none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Matched key log text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_log: Option<String>,
    /// Diagnostic suggestions.
    #[serde(default)]
    pub suggestions: Vec<String>,
    /// "Don't show again" persistent key (omitted when none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppress_key: Option<String>,
}

/// `POST /queue/files` response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueFilesResponse {
    /// Server-generated batch request id.
    #[serde(default)]
    pub request_id: u64,
}

/// `GET /queue/recovery` response (also echoed by `PUT`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueRecoveryDto {
    /// Whether self-recovery is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Current settings revision.
    #[serde(default)]
    pub revision: String,
}

/// Parse a `GET /queue` response body (`{snapshot: {...}}` or a bare snapshot).
pub fn parse_queue_response(text: &str) -> Result<QueueSnapshotDto, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("队列快照解析失败：{error}"))?;
    let snapshot_value = value.get("snapshot").cloned().unwrap_or(value);
    serde_json::from_value::<QueueSnapshotDto>(snapshot_value)
        .map_err(|error| format!("队列快照解析失败：{error}"))
}

/// Parse a `GET/POST /tasks/{id}/log` response body.
pub fn parse_task_log(text: &str) -> Result<TaskLogDto, String> {
    serde_json::from_str::<TaskLogDto>(text).map_err(|error| format!("任务日志解析失败：{error}"))
}

/// Parse a `GET /tasks/{id}` response body.
pub fn parse_task_detail(text: &str) -> Result<TaskDetailDto, String> {
    serde_json::from_str::<TaskDetailDto>(text)
        .map_err(|error| format!("任务详情解析失败：{error}"))
}

// ---------------------------------------------------------------------------
// HTTP request model
// ---------------------------------------------------------------------------

/// A single REST request produced by the pure command mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// HTTP method (`GET`/`POST`/`PUT`/`PATCH`/`DELETE`).
    pub method: &'static str,
    /// Same-origin API path (query included when needed).
    pub path: String,
    /// JSON body (raw text) when the endpoint takes one.
    pub body: Option<String>,
    /// Whether the request is a mutation and must carry `X-CSRF-Token`.
    pub csrf: bool,
    /// `If-Match` header value for revisioned endpoints (settings).
    pub if_match: Option<String>,
}

impl HttpRequest {
    fn new(method: &'static str, path: impl Into<String>, body: Option<String>) -> Self {
        Self {
            method,
            path: path.into(),
            body,
            csrf: matches!(method, "POST" | "PUT" | "PATCH" | "DELETE"),
            if_match: None,
        }
    }

    fn json(method: &'static str, path: impl Into<String>, body: &Value) -> Self {
        Self::new(method, path, Some(body.to_string()))
    }
}

/// `GET /api/v1/queue` (used for initial loads, reconnect recovery, reload).
#[must_use]
pub fn snapshot_request() -> HttpRequest {
    HttpRequest::new("GET", QUEUE_PATH, None)
}

/// Settings reload after save: refresh the server queue snapshot.
#[must_use]
pub fn reload_settings_request() -> HttpRequest {
    snapshot_request()
}

/// `GET /api/v1/queue/recovery` (read the current settings revision).
#[must_use]
pub fn recovery_get_request() -> HttpRequest {
    HttpRequest::new("GET", QUEUE_RECOVERY_PATH, None)
}

/// `PUT /api/v1/queue/recovery {enabled}` with optional `If-Match` revision.
#[must_use]
pub fn self_recovery_request(enabled: bool, revision: Option<&str>) -> HttpRequest {
    let mut request = HttpRequest::json("PUT", QUEUE_RECOVERY_PATH, &json!({"enabled": enabled}));
    request.if_match = revision.map(str::to_owned);
    request
}

fn action_request(action: &str, ids: Vec<String>, preset_json: Option<String>) -> HttpRequest {
    let mut body = json!({"action": action, "ids": ids});
    if let Some(preset_json) = preset_json {
        body["preset"] = json!({"preset_json": preset_json});
    }
    HttpRequest::json("POST", QUEUE_ACTIONS_PATH, &body)
}

fn order_request(ids: Vec<String>) -> HttpRequest {
    HttpRequest::json("PUT", QUEUE_ORDER_PATH, &json!({"ids": ids}))
}

fn task_patch_request(id: &str, body: &Value) -> HttpRequest {
    HttpRequest::json("PATCH", task_path(id), body)
}

fn log_subscribe_request(id: &str) -> HttpRequest {
    HttpRequest::new("POST", task_log_path(id), None)
}

fn log_unsubscribe_request(id: &str) -> HttpRequest {
    HttpRequest::new("DELETE", task_log_path(id), None)
}

/// `POST /api/v1/queue/files` request for a UI batch add.
///
/// The server requires exactly one of `preset` (saved preset name) or
/// `preset_json` (unsaved preset, kept in memory only). `QueueBatchAddRequest`
/// carries `preset_name` for saved presets (sent as `preset`), otherwise the
/// body sends `preset_json`. `inputs` are server media-root paths and
/// `allow_auto_start` comes from the prepare page toggle (default true); no
/// `output_dir` override is sent.
#[must_use]
pub fn add_preset_files_request(request: &QueueBatchAddRequest) -> HttpRequest {
    let mut body = json!({
        "inputs": &request.paths,
        "allow_auto_start": request.allow_auto_start,
    });
    if let Some(name) = request
        .preset_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        body["preset"] = json!(name);
    } else {
        body["preset_json"] = json!(&request.preset_json);
    }
    HttpRequest::json("POST", QUEUE_FILES_PATH, &body)
}

// ---------------------------------------------------------------------------
// Batch correlation
// ---------------------------------------------------------------------------

/// Where a batch result should be delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchSink {
    /// Existing UI pending-request contract (`QueueBatchAddFinished`).
    Ui {
        /// UI-side request id.
        request_id: u64,
        /// Origin page.
        origin: QueueBatchOrigin,
    },
    /// Legacy/direct command with no UI pending entry; show a notice instead.
    Direct,
}

impl BatchSink {
    /// Pick the sink for a UI batch request (`request_id == 0` = direct).
    #[must_use]
    pub fn for_request(request: &QueueBatchAddRequest) -> Self {
        if request.request_id != 0 {
            Self::Ui {
                request_id: request.request_id,
                origin: request.origin,
            }
        } else {
            Self::Direct
        }
    }
}

/// A submitted `/queue/files` batch awaiting its SSE `batch` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingBatch {
    /// Result destination.
    pub sink: BatchSink,
    /// Whether the origin checks for the first missing file.
    pub check_missing: bool,
    /// First input path (used for direct failure notices).
    pub first_input: String,
}

impl PendingBatch {
    /// Build the pending record for a UI request and sink.
    #[must_use]
    pub fn from_request(request: &QueueBatchAddRequest, sink: BatchSink) -> Self {
        Self {
            sink,
            check_missing: request.check_missing,
            first_input: request.paths.first().cloned().unwrap_or_default(),
        }
    }
}

fn batch_outcome(event: &BatchEventDto, pending: &PendingBatch) -> QueueBatchAddOutcome {
    if event.added > 0 {
        return QueueBatchAddOutcome::Added { count: event.added };
    }
    let Some(failure) = event.failures.first() else {
        return QueueBatchAddOutcome::Added { count: 0 };
    };
    if pending.check_missing && failure.message.contains("找不到文件") {
        let path = if failure.input.is_empty() {
            pending.first_input.clone()
        } else {
            failure.input.clone()
        };
        return QueueBatchAddOutcome::MissingFile { path };
    }
    let message = if event.failures.len() == 1 {
        failure.message.clone()
    } else {
        event
            .failures
            .iter()
            .map(|item| {
                if item.input.is_empty() {
                    item.message.clone()
                } else {
                    format!("{}：{}", item.input, item.message)
                }
            })
            .collect::<Vec<_>>()
            .join("；")
    };
    QueueBatchAddOutcome::Failed { message }
}

fn batch_outcome_notice(outcome: &QueueBatchAddOutcome) -> Option<AppUiEvent> {
    let (level, text) = match outcome {
        QueueBatchAddOutcome::Added { count: 0 } => return None,
        QueueBatchAddOutcome::Added { count } => {
            (UiNoticeLevel::Info, format!("已添加 {count} 个任务"))
        }
        QueueBatchAddOutcome::MissingFile { path } => (
            UiNoticeLevel::Warning,
            ffmpegfreeui_rs_ui::state::batch_add_missing_tip(path),
        ),
        QueueBatchAddOutcome::Failed { message } => (
            UiNoticeLevel::Warning,
            ffmpegfreeui_rs_ui::state::batch_add_failure_tip(message),
        ),
        QueueBatchAddOutcome::Rejected { title, message } => {
            (UiNoticeLevel::Error, format!("{title}：{message}"))
        }
    };
    Some(AppUiEvent::Notice { level, text })
}

/// HTTP-level batch failure -> UI events (same outcome/notice paths as SSE).
#[must_use]
pub fn batch_failure_events(
    sink: &BatchSink,
    message: &str,
    first_input: Option<&str>,
) -> Vec<AppUiEvent> {
    let outcome = QueueBatchAddOutcome::Failed {
        message: message.to_owned(),
    };
    match sink {
        BatchSink::Ui { request_id, origin } => vec![AppUiEvent::QueueBatchAddFinished {
            request_id: *request_id,
            origin: *origin,
            outcome,
        }],
        BatchSink::Direct => {
            let text = if let Some(input) = first_input.filter(|input| !input.is_empty()) {
                format!("加入编码队列失败（{input}）：{message}")
            } else {
                ffmpegfreeui_rs_ui::state::batch_add_failure_tip(message)
            };
            vec![AppUiEvent::Notice {
                level: UiNoticeLevel::Warning,
                text,
            }]
        }
    }
}

// ---------------------------------------------------------------------------
// Log buffer + task detail cache
// ---------------------------------------------------------------------------

/// Logs for one subscribed task (seq-indexed to dedupe initial snapshot + SSE).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogBuffer {
    /// Entries ordered by server seq.
    pub entries: BTreeMap<u64, QueueLogEntryUi>,
    /// Server cursor: next sequence number to be assigned.
    pub next_seq: u64,
    /// Data version (bumped when new entries are added).
    pub version: u64,
    /// Structure version (kept for the UI log cache contract; bumped with version).
    pub structure_version: u64,
    /// Confirmed/trimmed floor: sequences `<= baseline_after_seq` are either
    /// confirmed or no longer retained by the server (trimmed prefix).
    ///
    /// The server may trim old log rows, so the first cached entry can be
    /// `seq > 1`. The gap detector must start after this floor instead of from
    /// sequence 1 (otherwise its cursor would stick at 0 and every SSE `log`
    /// event would trigger a full `after_seq=0` refetch).
    pub baseline_after_seq: u64,
    /// Earliest unconfirmed/missing sequence after a detected log gap.
    ///
    /// While this is `Some(cursor)`, resync must refetch from `cursor` instead of
    /// the optimistic `max(last_entry_seq, next_seq - 1)` cursor: a failed gap
    /// fetch must not advance past the missing entries, otherwise a later
    /// `resync` would skip the old gap. Cleared/advanced only once the cached
    /// entries cover every sequence up to the server cursor.
    pub pending_after_seq: Option<u64>,
}

impl LogBuffer {
    /// Highest cached log sequence (`0` = no entries).
    #[must_use]
    pub fn last_entry_seq(&self) -> u64 {
        self.entries.keys().next_back().copied().unwrap_or(0)
    }

    /// `after_seq` cursor for an incremental log refetch.
    #[must_use]
    pub fn after_seq(&self) -> u64 {
        self.last_entry_seq().max(self.next_seq.saturating_sub(1))
    }

    /// Resync cursor honoring a pending (unfilled) gap: the minimum unconfirmed
    /// cursor, or the normal `after_seq` when no gap is pending.
    #[must_use]
    pub fn resync_after_seq(&self) -> u64 {
        self.pending_after_seq
            .unwrap_or_else(|| self.after_seq())
            .max(self.baseline_after_seq)
    }

    /// Record a detected gap without losing an older pending gap (keep the min).
    fn note_gap(&mut self, after_seq: u64) {
        let after_seq = after_seq.max(self.baseline_after_seq);
        self.pending_after_seq = Some(match self.pending_after_seq {
            Some(existing) => existing.min(after_seq),
            None => after_seq,
        });
    }

    /// Advance/clear the pending cursor from the actual cached entries.
    ///
    /// Finds the smallest sequence in `pending+1 ..= next_seq-1` that is still
    /// missing; if none remains the gap is confirmed filled and the pending
    /// cursor is cleared. Keeps the cursor on the earliest missing sequence
    /// when a response only partially fills the gap.
    fn reconcile_gap(&mut self) {
        let Some(cursor) = self
            .pending_after_seq
            .map(|c| c.max(self.baseline_after_seq))
        else {
            return;
        };
        let target = self.next_seq.saturating_sub(1);
        let missing =
            (cursor.saturating_add(1)..=target).find(|seq| !self.entries.contains_key(seq));
        self.pending_after_seq = missing.map(|seq| seq.saturating_sub(1));
    }

    /// Open-log state for `plan_resync`.
    #[must_use]
    pub fn open_state(&self, task_id: &str) -> OpenLogState {
        OpenLogState {
            task_id: task_id.to_owned(),
            last_entry_seq: self.last_entry_seq(),
            next_seq: self.next_seq,
        }
    }

    /// Merge entries + advance the cursor; returns whether anything new was added.
    fn merge(&mut self, entries: &[LogEntryDto], next_seq: u64, stage: &str) -> bool {
        let mut changed = false;
        for entry in entries {
            // Deduplicate by seq: a retried/duplicated snapshot or SSE replay
            // must never overwrite the entry that arrived first.
            if let std::collections::btree_map::Entry::Vacant(slot) = self.entries.entry(entry.seq)
            {
                slot.insert(map_log_entry(entry, stage));
                changed = true;
            }
        }
        self.next_seq = self.next_seq.max(next_seq);
        if self.pending_after_seq.is_none()
            && let Some(min) = self.entries.keys().next().copied()
            && min > self.baseline_after_seq.saturating_add(1)
        {
            // First retained entry above the confirmed floor: the server has
            // trimmed the old prefix (or this is the first retained log line),
            // so use it as the baseline rather than treating 1..min-1 as a gap.
            self.baseline_after_seq = min.saturating_sub(1);
        }
        self.reconcile_gap();
        if changed {
            self.version = self.version.wrapping_add(1);
            self.structure_version = self.structure_version.wrapping_add(1);
        }
        changed
    }
}

/// Cached task detail (`GET /tasks/{id}`) used by the view-parameters window.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskDetailView {
    /// Local parameter overview document (from the full preset).
    pub parameter_overview: OverviewDocument,
    /// Local command preview / actual command snapshot.
    pub command_line: String,
    /// Serialized preset JSON (backfills `QueueUiSnapshot.presets`).
    pub preset_json: Option<String>,
}

/// Queue connection state tracked by the pure cache.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum QueueConnectionState {
    /// No session / cache was reset.
    #[default]
    Idle,
    /// A snapshot refresh is in flight.
    Loading,
    /// At least one snapshot was applied.
    Ready,
    /// Last snapshot refresh failed (previous snapshot is kept).
    Failed(String),
}

/// Side effects of one SSE event: UI events to push, REST resync plan, diagnostics.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SseOutcome {
    /// Events for the UI event sink (notifications / dialogs / batch results).
    pub events: Vec<AppUiEvent>,
    /// Refetch plan (resync event, or a detected log seq gap).
    pub resync: ResyncPlan,
    /// Non-fatal parse diagnostics for the wasm bridge to log.
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------------------
// Pure task mapping (DTO -> existing QueueTaskUi)
// ---------------------------------------------------------------------------

fn parse_task_state(state: &str) -> QueueTaskState {
    match state {
        "running" => QueueTaskState::Running,
        "paused" => QueueTaskState::Paused,
        "completed" => QueueTaskState::Completed,
        "stopped" => QueueTaskState::Stopped,
        "error" => QueueTaskState::Error,
        _ => QueueTaskState::Pending,
    }
}

/// Pick a rate/speed value from stale progress snapshots without blanking the
/// live value: accept incoming only when it is both nonzero and newer than the
/// previous elapsed time; otherwise keep the existing live value.
fn choose_metric(
    previous: Option<f64>,
    incoming: Option<f64>,
    incoming_newer: bool,
) -> Option<f64> {
    match (previous, incoming) {
        (Some(previous), Some(incoming)) => {
            if incoming_newer {
                // A newer live value may legitimately drop, but never to blank.
                Some(if incoming > 0.0 { incoming } else { previous })
            } else {
                Some(previous)
            }
        }
        (Some(previous), None) => Some(previous),
        (None, incoming) => incoming,
    }
}

/// Live `progress` events are authoritative while nonzero; a zero/missing
/// field (e.g. a stage reset or an omitted parser field) must not erase the
/// last known speed/bitrate.
fn prefer_nonzero_metric(previous: Option<f64>, incoming: Option<f64>) -> Option<f64> {
    match (previous, incoming) {
        (Some(previous), Some(incoming)) => Some(if incoming > 0.0 { incoming } else { previous }),
        (Some(previous), None) => Some(previous),
        (None, incoming) => incoming,
    }
}

/// Merge stale snapshot/task progress into the live client state.
///
/// Web `TaskDto.progress` is derived from the engine's summary snapshot, which
/// is only refreshed on structure/state events and can lag behind the
/// throttled SSE `progress` events by seconds (or still be zero right after a
/// task starts). The native UI reads the service's cached live progress, so
/// only Web snapshots/task events would regress percent/efficiency/size/
/// bitrate/time. Keep the live values for running/paused (and terminal
/// transitions of the same run); a transition back to `pending` starts fresh.
fn merge_live_progress(existing: &TaskDto, mut incoming: TaskDto) -> TaskDto {
    let previous_state = parse_task_state(&existing.state);
    let incoming_state = parse_task_state(&incoming.state);
    if incoming_state == QueueTaskState::Pending {
        return incoming;
    }
    let merge = matches!(
        previous_state,
        QueueTaskState::Running | QueueTaskState::Paused
    ) || (previous_state == incoming_state
        && matches!(
            previous_state,
            QueueTaskState::Completed | QueueTaskState::Stopped | QueueTaskState::Error
        ));
    if !merge {
        return incoming;
    }
    let previous_elapsed = existing
        .elapsed_ms
        .max(existing.progress.elapsed_ms.unwrap_or(0));
    let incoming_elapsed = incoming
        .elapsed_ms
        .max(incoming.progress.elapsed_ms.unwrap_or(0));
    let elapsed = previous_elapsed.max(incoming_elapsed);
    let incoming_newer = incoming_elapsed > previous_elapsed;
    incoming.elapsed_ms = elapsed;
    incoming.progress.elapsed_ms = Some(elapsed);

    let percent = if incoming_state == QueueTaskState::Completed {
        100.0
    } else {
        existing
            .progress
            .percent
            .unwrap_or(0.0)
            .max(incoming.progress.percent.unwrap_or(0.0))
    };
    incoming.progress.percent = Some(percent);
    incoming.progress.speed = choose_metric(
        existing.progress.speed,
        incoming.progress.speed,
        incoming_newer,
    );
    incoming.progress.fps =
        choose_metric(existing.progress.fps, incoming.progress.fps, incoming_newer);
    incoming.progress.bitrate = choose_metric(
        existing.progress.bitrate,
        incoming.progress.bitrate,
        incoming_newer,
    );
    incoming.progress.size_bytes =
        match (existing.progress.size_bytes, incoming.progress.size_bytes) {
            (Some(previous), Some(incoming_size)) => Some(previous.max(incoming_size)),
            (Some(previous), None) => Some(previous),
            (None, incoming_size) => incoming_size,
        };
    incoming
}

fn map_failure(failure: &TaskFailureDto) -> QueueFailureUi {
    match failure {
        TaskFailureDto::SpawnFailed => QueueFailureUi::SpawnFailed,
        TaskFailureDto::StageExit {
            exit_code,
            advice,
            key_log,
            stage_display,
            is_probe,
        } => QueueFailureUi::StageExit {
            exit_code: *exit_code,
            advice: advice.clone(),
            key_log: key_log.clone(),
            stage_display: stage_display.clone(),
            is_probe: *is_probe,
        },
    }
}

fn map_log_entry(entry: &LogEntryDto, stage: &str) -> QueueLogEntryUi {
    let level = match entry.category.as_str() {
        "system" => QueueLogLevel::System,
        "progress" => QueueLogLevel::Progress,
        "error" => QueueLogLevel::Error,
        _ => QueueLogLevel::Output,
    };
    QueueLogEntryUi {
        time_text: entry.time.clone(),
        // The frozen Web log DTO carries seq/time/category/text only; the stage
        // is derived from the task's current step display at merge time.
        stage: stage.to_owned(),
        text: entry.text.replace(['\r', '\n'], " "),
        level,
        is_error: level == QueueLogLevel::Error,
    }
}

fn command_line_from_dto(dto: &TaskDto) -> String {
    if !dto.step_commands.is_empty() {
        return dto.step_commands.join("\n");
    }
    if let Some(args) = dto.command_line_args.as_ref() {
        let display = display_argv(args);
        return if display.is_empty() {
            "ffmpeg".to_owned()
        } else {
            format!("ffmpeg {display}")
        };
    }
    String::new()
}

fn progress_text_for(dto: &TaskDto) -> String {
    let state = parse_task_state(&dto.state);
    match state {
        QueueTaskState::Completed => "100%".to_owned(),
        QueueTaskState::Pending => String::new(),
        _ => dto
            .progress
            .percent
            .map(|percent| format!("{:.1}%", percent.clamp(0.0, 100.0)))
            .unwrap_or_default(),
    }
}

fn estimate_over_input(dto: &TaskDto) -> bool {
    let state = parse_task_state(&dto.state);
    if matches!(state, QueueTaskState::Completed) {
        return false;
    }
    let size_bytes = dto.progress.size_bytes.unwrap_or(0);
    let percent = dto.progress.percent.unwrap_or(0.0);
    if dto.input_size == 0 || size_bytes == 0 || !(percent > 0.0 && percent < 100.0) {
        return false;
    }
    (size_bytes as f64 / (percent / 100.0)) > dto.input_size as f64
}

fn estimate_size_text(dto: &TaskDto, state: QueueTaskState) -> String {
    // Native progress parses `<size> - <estimate>` from the ffmpeg log; the Web
    // DTO only has `size_bytes` + `percent`, so the estimate is derived from
    // those fields (0 < percent < 100) and left empty otherwise (never faked).
    if matches!(state, QueueTaskState::Completed) {
        return String::new();
    }
    let size_bytes = dto.progress.size_bytes.unwrap_or(0);
    let percent = dto.progress.percent.unwrap_or(0.0);
    if size_bytes == 0 || !(percent > 0.0 && percent < 100.0) {
        return String::new();
    }
    let size_kb = size_bytes / 1024;
    if size_kb == 0 {
        return String::new();
    }
    let estimate_kb = (size_kb as f64 / (percent / 100.0)).min(u64::MAX as f64) as u64;
    format_estimate_size(estimate_kb)
}

fn remaining_text(dto: &TaskDto, state: QueueTaskState) -> String {
    // The Web DTO has no ETA text (parsed from the ffmpeg `time=`/`speed=` log
    // in the native progress parser); derive it from percent + elapsed_ms while
    // running/paused, and leave it empty when there is not enough data.
    if !matches!(state, QueueTaskState::Running | QueueTaskState::Paused) {
        return String::new();
    }
    let percent = dto.progress.percent.unwrap_or(0.0);
    if !(percent > 0.0 && percent < 100.0) || dto.elapsed_ms == 0 {
        return String::new();
    }
    let elapsed_secs = dto.elapsed_ms as f64 / 1000.0;
    format_compact_time(elapsed_secs * (100.0 - percent) / percent)
}

fn elapsed_text_for(state: QueueTaskState, elapsed_ms: u64, disconnected: bool) -> String {
    let seconds = elapsed_ms as f64 / 1000.0;
    if disconnected {
        return format_compact_time(seconds);
    }
    match state {
        QueueTaskState::Pending => String::new(),
        QueueTaskState::Completed => {
            format!("耗时 {}", format_old_elapsed(elapsed_ms))
        }
        QueueTaskState::Running
        | QueueTaskState::Paused
        | QueueTaskState::Stopped
        | QueueTaskState::Error => format_compact_time(seconds),
    }
}

/// 3FUI `格式化旧版耗时`: `1 天 2 时 3 分 4 秒`, used for completed tasks.
fn format_old_elapsed(elapsed_ms: u64) -> String {
    let total = elapsed_ms / 1000;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days} 天"));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{hours} 时"));
    }
    if minutes > 0 || hours > 0 || days > 0 {
        parts.push(format!("{minutes} 分"));
    }
    parts.push(format!("{seconds} 秒"));
    parts.join(" ")
}

/// Bottom raw-log line: progress text for running/paused, latest error for error.
fn latest_log_for(state: QueueTaskState, log: Option<&LogBuffer>) -> (Option<String>, bool) {
    let Some(log) = log else {
        return (None, false);
    };
    let sanitize = |text: &str| {
        let cleaned = text.replace(['\r', '\n'], " ").trim().to_owned();
        (!cleaned.is_empty()).then_some(cleaned)
    };
    match state {
        QueueTaskState::Running | QueueTaskState::Paused => {
            if let Some(entry) = log.entries.values().rev().find(|entry| {
                entry.level == QueueLogLevel::Progress
                    && !entry.is_error
                    && !entry.text.trim().is_empty()
            }) {
                return (sanitize(&entry.text), entry.is_error);
            }
            if let Some(entry) = log.entries.values().next_back() {
                return (sanitize(&entry.text), entry.is_error);
            }
            (None, false)
        }
        QueueTaskState::Error => {
            if let Some(entry) = log
                .entries
                .values()
                .rev()
                .find(|entry| entry.is_error || entry.level == QueueLogLevel::Error)
            {
                return (sanitize(&entry.text), true);
            }
            if let Some(entry) = log.entries.values().next_back() {
                return (sanitize(&entry.text), entry.is_error);
            }
            (None, false)
        }
        _ => (None, false),
    }
}

/// Map a task DTO to the existing `QueueTaskUi` (optionally enriched with a
/// cached `GET /tasks/{id}` detail and the subscribed log buffer).
#[must_use]
pub fn map_task_dto(
    dto: &TaskDto,
    log: Option<&LogBuffer>,
    detail: Option<&TaskDetailView>,
) -> QueueTaskUi {
    let state = parse_task_state(&dto.state);
    let percent = dto.progress.percent.unwrap_or(0.0).clamp(0.0, 100.0);
    let progress = (percent as f32) / 100.0;
    let speed = dto.progress.speed.unwrap_or(0.0);
    let speed_text = if speed > 0.0 {
        format_efficiency(speed)
    } else {
        String::new()
    };
    let size_bytes = dto.progress.size_bytes.unwrap_or(0);
    let output_size_text = if size_bytes == 0 {
        String::new()
    } else {
        format_size(size_bytes / 1024)
    };
    let bitrate = dto.progress.bitrate.unwrap_or(0.0);
    let bitrate_text = if bitrate > 0.0 {
        format_bitrate(bitrate)
    } else {
        String::new()
    };
    let elapsed_text = elapsed_text_for(state, dto.elapsed_ms, dto.disconnected);
    let (latest_log, log_is_error) = latest_log_for(state, log);
    let executing =
        dto.executing || matches!(state, QueueTaskState::Running | QueueTaskState::Paused);
    let command_line = detail
        .map(|detail| detail.command_line.clone())
        .unwrap_or_else(|| command_line_from_dto(dto));
    let parameter_overview = detail
        .map(|detail| detail.parameter_overview.clone())
        .unwrap_or_default();
    QueueTaskUi {
        id: dto.id.clone(),
        name: dto.name.clone(),
        state,
        disconnected: dto.disconnected,
        progress,
        speed_text,
        output_size_text,
        estimate_size_text: estimate_size_text(dto, state),
        size_over_input: dto.input_size > 0 && size_bytes > dto.input_size,
        // The Web DTO has no quality field (`q=` from the ffmpeg log); leave it
        // empty rather than faking a value.
        quality_text: String::new(),
        bitrate_text,
        remaining_text: remaining_text(dto, state),
        elapsed_text,
        latest_log,
        log_is_error,
        auto_start: dto.allow_auto_start,
        can_start: !executing && state == QueueTaskState::Pending,
        can_pause: executing && state == QueueTaskState::Running,
        can_resume: executing && state == QueueTaskState::Paused,
        can_stop: matches!(
            state,
            QueueTaskState::Running | QueueTaskState::Paused | QueueTaskState::Error
        ),
        can_remove: !executing
            && matches!(
                state,
                QueueTaskState::Pending
                    | QueueTaskState::Completed
                    | QueueTaskState::Stopped
                    | QueueTaskState::Error
            ),
        can_reset: !executing
            && matches!(
                state,
                QueueTaskState::Completed | QueueTaskState::Stopped | QueueTaskState::Error
            ),
        can_sort: !executing && !matches!(state, QueueTaskState::Running | QueueTaskState::Paused),
        output_path: (!dto.output.is_empty()).then(|| dto.output.clone()),
        command_line,
        parameter_overview,
        failure: dto.failure.as_ref().map(map_failure),
    }
}

fn detail_command_line(detail: &TaskDetailDto) -> String {
    if !detail.steps.is_empty() {
        return detail
            .steps
            .iter()
            .map(|step| step.command.as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    if !detail.task.step_commands.is_empty() {
        return detail.task.step_commands.join("\n");
    }
    if let Some(preset) = detail.preset.as_ref() {
        let input = if detail.task.input.is_empty() {
            "<输入文件>"
        } else {
            detail.task.input.as_str()
        };
        let output = if detail.task.output.is_empty() {
            "<输出文件>"
        } else {
            detail.task.output.as_str()
        };
        let text = render_command_template(preset, input, output, "");
        if !text.trim().is_empty() {
            return text;
        }
    }
    command_line_from_dto(&detail.task)
}

fn detail_view(detail: &TaskDetailDto) -> TaskDetailView {
    let parameter_overview = if let Some(preset) = detail.preset.as_ref() {
        render_overview_document(preset, true)
    } else if detail.task.command_line_args.is_some() {
        OverviewDocument::from_plain(format!("命令行任务：{}", detail.task.name))
    } else {
        OverviewDocument::from_plain("没有可显示的任务参数")
    };
    let preset_json = detail
        .preset
        .as_ref()
        .and_then(|preset| serde_json::to_string(preset).ok());
    TaskDetailView {
        parameter_overview,
        command_line: detail_command_line(detail),
        preset_json,
    }
}

// ---------------------------------------------------------------------------
// SSE payload mapping
// ---------------------------------------------------------------------------

fn task_failed_event(dto: &TaskFailedDto) -> AppUiEvent {
    let mut title = if dto.title.trim().is_empty() {
        "任务失败".to_owned()
    } else {
        dto.title.clone()
    };
    if !dto.name.trim().is_empty() {
        title = format!("{title} · {}", dto.name);
    }
    let mut lines: Vec<String> = Vec::new();
    if let Some(exit_code) = dto.exit_code {
        lines.push(format!("退出码：{exit_code}"));
    }
    if let Some(key_log) = dto
        .key_log
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        lines.push(format!("关键日志：{key_log}"));
    }
    if !dto.suggestions.is_empty() {
        lines.push("建议：".to_owned());
        for suggestion in &dto.suggestions {
            let suggestion = suggestion.trim();
            if !suggestion.is_empty() {
                lines.push(format!("- {suggestion}"));
            }
        }
    }
    let mut message = lines.join("\n");
    if message.trim().is_empty() {
        message = "任务执行失败，请查看任务日志了解详情".to_owned();
    }
    AppUiEvent::ShowErrorDialog {
        title,
        message,
        task_id: Some(dto.id.clone()),
    }
}

fn notice_event(dto: &NoticeEventDto) -> AppUiEvent {
    let level = match dto.level.as_str() {
        "warning" => UiNoticeLevel::Warning,
        "error" => UiNoticeLevel::Error,
        _ => UiNoticeLevel::Info,
    };
    AppUiEvent::Notice {
        level,
        text: dto.text.clone(),
    }
}

/// Detect a log sequence gap in an SSE `log` event.
///
/// Returns the `after_seq` to refetch from (the last contiguous seq already
/// cached before the gap) when the incoming event skips sequence numbers.
fn log_gap_after_seq(buffer: &LogBuffer, incoming: &[LogEntryDto]) -> Option<u64> {
    if buffer.next_seq == 0 || incoming.is_empty() {
        return None;
    }
    let mut seqs: Vec<u64> = incoming
        .iter()
        .map(|entry| entry.seq)
        .filter(|seq| *seq >= buffer.next_seq)
        .collect();
    seqs.sort_unstable();
    seqs.dedup();
    let mut expected = buffer.next_seq;
    let mut gap = false;
    for seq in seqs {
        if seq > expected {
            gap = true;
            break;
        }
        expected = seq.saturating_add(1);
    }
    if !gap {
        return None;
    }
    // Highest contiguous seq cached above the confirmed/trimmed baseline. The
    // server may have trimmed the log prefix (first cached seq > 1); starting
    // from 1 would stick the cursor at 0 and make every later SSE event trigger
    // a full `after_seq=0` refetch.
    let mut cursor = buffer.baseline_after_seq.saturating_add(1);
    let mut last = buffer.baseline_after_seq;
    while cursor < buffer.next_seq {
        if buffer.entries.contains_key(&cursor) {
            last = cursor;
            cursor += 1;
        } else {
            break;
        }
    }
    Some(last)
}

// ---------------------------------------------------------------------------
// QueueCache
// ---------------------------------------------------------------------------

/// Mutable client-side queue state (all fields are plain data; safe on the UI
/// thread, native-testable).
#[derive(Debug, Default)]
pub struct QueueCache {
    tasks: HashMap<String, TaskDto>,
    order: Vec<String>,
    auto_start: bool,
    concurrency: u32,
    snapshot: Arc<QueueUiSnapshot>,
    logs: HashMap<String, LogBuffer>,
    log_order: Vec<String>,
    log_refs: HashMap<String, u32>,
    subscribing_logs: HashSet<String>,
    task_details: HashMap<String, TaskDetailView>,
    details_in_flight: HashSet<String>,
    pending_batches: HashMap<u64, PendingBatch>,
    unmatched_batches: HashMap<u64, BatchEventDto>,
    snapshot_at_unix_ms: u64,
    /// Monotonic counter bumped for every task/progress SSE event applied.
    event_seq: u64,
    /// Last `event_seq` that touched each task (used to merge late REST snapshots).
    task_event_seq: HashMap<String, u64>,
    loaded: bool,
    last_error: Option<String>,
    connection: QueueConnectionState,
}

impl QueueCache {
    /// Create an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current event sequence; capture it before a REST snapshot fetch and pass
    /// it to [`Self::apply_snapshot_after_events`] so events received while the
    /// fetch was in flight are not reverted by the older snapshot.
    #[must_use]
    pub fn event_seq(&self) -> u64 {
        self.event_seq
    }

    fn touch_task(&mut self, task_id: &str) {
        self.event_seq = self.event_seq.wrapping_add(1);
        self.task_event_seq
            .insert(task_id.to_owned(), self.event_seq);
    }

    /// Shared UI snapshot (cheap clone of the `Arc`).
    #[must_use]
    pub fn snapshot_shared(&self) -> Arc<QueueUiSnapshot> {
        Arc::clone(&self.snapshot)
    }

    /// Cloned UI snapshot.
    #[must_use]
    pub fn snapshot(&self) -> QueueUiSnapshot {
        (*self.snapshot).clone()
    }

    /// Current queue order (task ids).
    #[must_use]
    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// Number of tasks known to the browser.
    #[must_use]
    pub fn task_count(&self) -> usize {
        self.tasks.len()
    }

    /// Last snapshot error, if any.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.last_error.clone()
    }

    /// Whether at least one queue snapshot was applied.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Connection state.
    #[must_use]
    pub fn connection(&self) -> QueueConnectionState {
        self.connection.clone()
    }

    /// Active (subscribed) log count.
    #[must_use]
    pub fn active_log_count(&self) -> usize {
        self.logs.len()
    }

    /// Server auto-start switch from the last snapshot.
    #[must_use]
    pub fn auto_start(&self) -> bool {
        self.auto_start
    }

    /// Server concurrency setting from the last snapshot.
    #[must_use]
    pub fn concurrency(&self) -> u32 {
        self.concurrency
    }

    /// Clear all client queue state (logout/session expiry). The server queue
    /// itself keeps running.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Record a snapshot refresh failure without dropping the previous snapshot.
    pub fn record_snapshot_error(&mut self, message: String) {
        self.last_error = Some(message.clone());
        self.connection = QueueConnectionState::Failed(message);
    }

    /// Mark a refresh as in flight.
    pub fn begin_refresh(&mut self) {
        self.connection = QueueConnectionState::Loading;
    }

    /// Apply a `GET /queue` / SSE `snapshot` payload (replaces tasks + order).
    pub fn apply_snapshot_dto(&mut self, snapshot: QueueSnapshotDto) {
        if self.snapshot_is_stale(&snapshot) {
            return;
        }
        let mut tasks = HashMap::new();
        let mut order = Vec::with_capacity(snapshot.tasks.len());
        for task in snapshot.tasks {
            let id = task.id.clone();
            let task = match self.tasks.get(&id) {
                Some(existing) => merge_live_progress(existing, task),
                None => task,
            };
            order.push(id.clone());
            tasks.insert(id, task);
        }
        self.install_snapshot(
            snapshot.auto_start,
            snapshot.concurrency,
            tasks,
            order,
            snapshot.generated_at_unix_ms,
            HashMap::new(),
        );
    }

    /// Apply a REST `GET /queue` snapshot that may have overlapped SSE events.
    ///
    /// `start_seq` is [`Self::event_seq`] captured before the fetch started.
    /// Tasks touched by events after that sequence keep the newer event state
    /// (a slower REST snapshot must not revert a start/pause/rename/remove);
    /// all other tasks take the snapshot state.
    pub fn apply_snapshot_after_events(&mut self, snapshot: QueueSnapshotDto, start_seq: u64) {
        if self.snapshot_is_stale(&snapshot) {
            return;
        }
        let previous_tasks = std::mem::take(&mut self.tasks);
        let previous_order = std::mem::take(&mut self.order);
        let previous_event_seq = std::mem::take(&mut self.task_event_seq);
        let mut tasks = HashMap::new();
        let mut order = Vec::with_capacity(snapshot.tasks.len() + previous_order.len());
        let mut present = HashSet::new();
        let mut kept_event_ids = HashSet::new();
        for task in snapshot.tasks {
            let id = task.id.clone();
            let touched = previous_event_seq
                .get(&id)
                .is_some_and(|seq| *seq > start_seq);
            let chosen = match previous_tasks.get(&id) {
                Some(existing) if touched => {
                    kept_event_ids.insert(id.clone());
                    existing.clone()
                }
                Some(existing) if existing.revision > task.revision => existing.clone(),
                Some(existing) => merge_live_progress(existing, task),
                None => task,
            };
            present.insert(id.clone());
            tasks.insert(id.clone(), chosen);
            order.push(id);
        }
        // Tasks created/updated by an event after the fetch started are not
        // dropped by the older REST snapshot that does not know about them.
        for id in previous_order {
            if present.contains(&id) {
                continue;
            }
            if previous_event_seq
                .get(&id)
                .is_some_and(|seq| *seq > start_seq)
                && let Some(existing) = previous_tasks.get(&id)
            {
                kept_event_ids.insert(id.clone());
                present.insert(id.clone());
                tasks.insert(id.clone(), existing.clone());
                order.push(id);
            }
        }
        let kept_events = previous_event_seq
            .into_iter()
            .filter(|(id, seq)| kept_event_ids.contains(id) && *seq > start_seq)
            .collect();
        self.install_snapshot(
            snapshot.auto_start,
            snapshot.concurrency,
            tasks,
            order,
            snapshot.generated_at_unix_ms,
            kept_events,
        );
    }

    fn snapshot_is_stale(&self, snapshot: &QueueSnapshotDto) -> bool {
        self.snapshot_at_unix_ms != 0
            && snapshot.generated_at_unix_ms != 0
            && snapshot.generated_at_unix_ms < self.snapshot_at_unix_ms
    }

    fn install_snapshot(
        &mut self,
        auto_start: bool,
        concurrency: u32,
        tasks: HashMap<String, TaskDto>,
        order: Vec<String>,
        generated_at_unix_ms: u64,
        task_event_seq: HashMap<String, u64>,
    ) {
        self.snapshot_at_unix_ms = self.snapshot_at_unix_ms.max(generated_at_unix_ms);
        let present: HashSet<String> = order.iter().cloned().collect();
        self.tasks = tasks;
        self.order = order;
        self.auto_start = auto_start;
        self.concurrency = concurrency;
        self.task_event_seq = task_event_seq;
        self.loaded = true;
        self.last_error = None;
        self.connection = QueueConnectionState::Ready;
        // Tasks removed from the queue drop their client logs/detail caches.
        self.logs.retain(|id, _| present.contains(id));
        self.log_refs.retain(|id, _| present.contains(id));
        self.subscribing_logs.retain(|id| present.contains(id));
        self.log_order.retain(|id| present.contains(id));
        self.task_details.retain(|id, _| present.contains(id));
        self.details_in_flight.retain(|id| present.contains(id));
        self.rebuild();
    }

    fn apply_task_dto(&mut self, task: TaskDto) {
        if task.id.is_empty() {
            return;
        }
        if let Some(existing) = self.tasks.get(&task.id)
            && existing.revision > task.revision
        {
            // A stale event/response must not regress a newer task revision.
            return;
        }
        let task = match self.tasks.get(&task.id) {
            Some(existing) => merge_live_progress(existing, task),
            None => task,
        };
        if !self.tasks.contains_key(&task.id) {
            self.order.push(task.id.clone());
        }
        self.tasks.insert(task.id.clone(), task);
    }

    fn apply_progress_dto(&mut self, progress: &TaskProgressDto) {
        let Some(id) = progress.id.as_deref() else {
            return;
        };
        {
            let Some(task) = self.tasks.get_mut(id) else {
                return;
            };
            let next_state = progress
                .state
                .as_deref()
                .map(parse_task_state)
                .unwrap_or_else(|| parse_task_state(&task.state));
            if next_state == QueueTaskState::Pending {
                if let Some(state) = progress.state.as_deref() {
                    task.state = state.to_owned();
                }
                task.progress.percent = progress.percent.or(Some(0.0));
                task.progress.speed = progress.speed.or(Some(0.0));
                task.progress.fps = progress.fps.or(Some(0.0));
                task.progress.bitrate = progress.bitrate.or(Some(0.0));
                task.progress.size_bytes = progress.size_bytes.or(Some(0));
                let elapsed = progress.elapsed_ms.unwrap_or(0);
                task.elapsed_ms = elapsed;
                task.progress.elapsed_ms = Some(elapsed);
            } else {
                if let Some(state) = progress.state.as_deref() {
                    task.state = state.to_owned();
                }
                if let Some(percent) = progress.percent {
                    task.progress.percent = Some(if next_state == QueueTaskState::Completed {
                        100.0
                    } else {
                        task.progress.percent.unwrap_or(0.0).max(percent)
                    });
                } else if next_state == QueueTaskState::Completed {
                    task.progress.percent = Some(100.0);
                }
                task.progress.speed = prefer_nonzero_metric(task.progress.speed, progress.speed);
                task.progress.fps = prefer_nonzero_metric(task.progress.fps, progress.fps);
                task.progress.bitrate =
                    prefer_nonzero_metric(task.progress.bitrate, progress.bitrate);
                task.progress.size_bytes = match (task.progress.size_bytes, progress.size_bytes) {
                    (Some(previous), Some(incoming)) => Some(previous.max(incoming)),
                    (Some(previous), None) => Some(previous),
                    (None, incoming) => incoming,
                };
                let elapsed = task
                    .elapsed_ms
                    .max(task.progress.elapsed_ms.unwrap_or(0))
                    .max(progress.elapsed_ms.unwrap_or(0));
                task.elapsed_ms = elapsed;
                task.progress.elapsed_ms = Some(elapsed);
            }
        }
        self.touch_task(id);
    }

    // -- log subscription state machine ------------------------------------

    /// Acquire a log reference for `task_id`; returns `true` when this is the
    /// first reference and a `POST /tasks/{id}/log` subscribe is required.
    pub fn subscribe_log(&mut self, task_id: &str) -> bool {
        if let Some(count) = self.log_refs.get_mut(task_id) {
            *count = count.saturating_add(1);
            return false;
        }
        self.log_refs.insert(task_id.to_owned(), 1);
        self.logs.entry(task_id.to_owned()).or_default();
        if !self.log_order.iter().any(|id| id == task_id) {
            self.log_order.push(task_id.to_owned());
        }
        self.rebuild();
        true
    }

    /// Whether a log subscription/cache entry currently exists for `task_id`.
    #[must_use]
    pub fn is_log_open(&self, task_id: &str) -> bool {
        self.log_refs.contains_key(task_id)
    }

    /// Release one log reference; returns `true` when the last reference was
    /// released and a `DELETE /tasks/{id}/log` unsubscribe is required.
    pub fn unsubscribe_log(&mut self, task_id: &str) -> bool {
        let Some(count) = self.log_refs.get_mut(task_id) else {
            return false;
        };
        if *count > 1 {
            *count -= 1;
            return false;
        }
        self.log_refs.remove(task_id);
        self.logs.remove(task_id);
        self.subscribing_logs.remove(task_id);
        self.log_order.retain(|id| id != task_id);
        self.rebuild();
        true
    }

    /// Drop one log without a DELETE (subscribe failed / task removed).
    pub fn remove_log(&mut self, task_id: &str) {
        self.logs.remove(task_id);
        self.log_refs.remove(task_id);
        self.subscribing_logs.remove(task_id);
        self.log_order.retain(|id| id != task_id);
        self.rebuild();
    }

    /// Mark a task log subscribe request as in flight (diagnostics/dedup).
    pub fn mark_log_subscribing(&mut self, task_id: &str) {
        self.subscribing_logs.insert(task_id.to_owned());
    }

    /// Clear the in-flight subscribe marker.
    pub fn finish_log_subscribing(&mut self, task_id: &str) {
        self.subscribing_logs.remove(task_id);
    }

    /// Whether a log subscribe request is in flight.
    #[must_use]
    pub fn is_log_subscribing(&self, task_id: &str) -> bool {
        self.subscribing_logs.contains(task_id)
    }

    /// Clear cached logs/subscriptions while keeping the queue snapshot (logout:
    /// server-side subscriptions end with the session).
    pub fn clear_log_subscriptions(&mut self) {
        self.logs.clear();
        self.log_refs.clear();
        self.subscribing_logs.clear();
        self.log_order.clear();
        self.rebuild();
    }

    /// Close every open log; returns the task ids that need a DELETE request.
    pub fn close_all_logs(&mut self) -> Vec<String> {
        let ids = std::mem::take(&mut self.log_order);
        self.logs.clear();
        self.log_refs.clear();
        self.subscribing_logs.clear();
        self.rebuild();
        ids
    }

    /// Open log states for `plan_resync`.
    #[must_use]
    pub fn open_log_states(&self) -> Vec<OpenLogState> {
        self.log_order
            .iter()
            .filter_map(|id| self.logs.get(id).map(|log| log.open_state(id)))
            .collect()
    }

    /// Gap-aware resync plan for one SSE event.
    fn resync_plan(&self, event_name: &str) -> ResyncPlan {
        let cursors: Vec<(String, u64)> = self
            .log_order
            .iter()
            .filter_map(|id| {
                self.logs
                    .get(id)
                    .map(|log| (id.clone(), log.resync_after_seq()))
            })
            .collect();
        plan_resync_with_cursors(event_name, &cursors)
    }

    /// Apply a `GET/POST /tasks/{id}/log` response (initial snapshot or resync).
    pub fn apply_log_payload(&mut self, task_id: &str, entries: &[LogEntryDto], next_seq: u64) {
        let stage = self
            .tasks
            .get(task_id)
            .map(|task| task.step_display.clone())
            .unwrap_or_default();
        let Some(buffer) = self.logs.get_mut(task_id) else {
            return;
        };
        let pending_before = buffer.pending_after_seq;
        let min_entry = entries.iter().map(|entry| entry.seq).min();
        buffer.merge(entries, next_seq, &stage);
        if let Some(cursor) = pending_before {
            if buffer.pending_after_seq.is_some() {
                // A gap-fill attempt succeeded but the server no longer retains
                // the skipped prefix: accept the server's retained range as the
                // new baseline and clear the pending cursor after this one
                // attempt instead of looping on every later SSE event.
                match min_entry {
                    Some(min) if min > cursor.saturating_add(1) => {
                        buffer.baseline_after_seq =
                            buffer.baseline_after_seq.max(min.saturating_sub(1));
                        buffer.pending_after_seq = None;
                    }
                    None => {
                        buffer.baseline_after_seq = buffer
                            .baseline_after_seq
                            .max(buffer.next_seq.saturating_sub(1));
                        buffer.pending_after_seq = None;
                    }
                    _ => {}
                }
            }
        } else {
            // Authoritative snapshot/refetch response: the server may have
            // trimmed old rows, so the first retained seq (> baseline+1) is the
            // new baseline. An empty snapshot with a high next_seq means the
            // prefix up to next_seq-1 is no longer retained.
            match min_entry {
                Some(min) if min > buffer.baseline_after_seq.saturating_add(1) => {
                    buffer.baseline_after_seq = min.saturating_sub(1);
                }
                None if buffer.entries.is_empty()
                    && buffer.next_seq > buffer.baseline_after_seq.saturating_add(1) =>
                {
                    buffer.baseline_after_seq = buffer.next_seq.saturating_sub(1);
                }
                _ => {}
            }
        }
        self.rebuild();
    }

    // -- task detail fetch state -------------------------------------------

    /// Begin a detail fetch for `task_id`; `false` when already fetched or in flight.
    pub fn begin_task_detail(&mut self, task_id: &str) -> bool {
        if self.task_details.contains_key(task_id) || self.details_in_flight.contains(task_id) {
            return false;
        }
        self.details_in_flight.insert(task_id.to_owned());
        true
    }

    /// Cancel an in-flight detail fetch (HTTP error) so a later frame can retry.
    pub fn cancel_task_detail(&mut self, task_id: &str) {
        self.details_in_flight.remove(task_id);
    }

    /// Apply a `GET /tasks/{id}` response: update the task, cache its overview,
    /// command preview and preset JSON, and rebuild the snapshot.
    pub fn apply_task_detail(&mut self, detail: TaskDetailDto) {
        let id = detail.task.id.clone();
        if id.is_empty() {
            return;
        }
        let view = detail_view(&detail);
        self.details_in_flight.remove(&id);
        self.apply_task_dto(detail.task);
        self.task_details.insert(id, view);
        self.rebuild();
    }

    /// Cached detail view (diagnostics/tests).
    #[must_use]
    pub fn task_detail(&self, task_id: &str) -> Option<&TaskDetailView> {
        self.task_details.get(task_id)
    }

    // -- batch correlation --------------------------------------------------

    /// Register the `POST /queue/files` response id. If the SSE `batch` event
    /// already arrived it is delivered now; otherwise the pending record waits.
    pub fn register_batch_response(
        &mut self,
        server_id: u64,
        pending: PendingBatch,
    ) -> Vec<AppUiEvent> {
        if let Some(event) = self.unmatched_batches.remove(&server_id) {
            return self.deliver_batch_event(&event, &pending);
        }
        self.pending_batches.insert(server_id, pending);
        Vec::new()
    }

    fn deliver_batch_event(
        &self,
        event: &BatchEventDto,
        pending: &PendingBatch,
    ) -> Vec<AppUiEvent> {
        let outcome = batch_outcome(event, pending);
        match &pending.sink {
            BatchSink::Ui { request_id, origin } => {
                vec![AppUiEvent::QueueBatchAddFinished {
                    request_id: *request_id,
                    origin: *origin,
                    outcome,
                }]
            }
            BatchSink::Direct => batch_outcome_notice(&outcome).into_iter().collect(),
        }
    }

    fn register_batch_event(&mut self, event: BatchEventDto) -> Vec<AppUiEvent> {
        if let Some(pending) = self.pending_batches.remove(&event.request_id) {
            return self.deliver_batch_event(&event, &pending);
        }
        // The SSE event can beat the HTTP 202 response; buffer it until the
        // response supplies the pending request mapping (bounded).
        if self.unmatched_batches.len() < 64 {
            self.unmatched_batches.insert(event.request_id, event);
        }
        Vec::new()
    }

    // -- SSE event application ---------------------------------------------

    /// Apply one SSE event and return the UI events / refetch plan it implies.
    pub fn apply_sse_event(&mut self, event_name: &str, data: &str) -> SseOutcome {
        let mut outcome = SseOutcome::default();
        match sse_route(event_name) {
            SseRoute::Snapshot => match serde_json::from_str::<QueueSnapshotDto>(data) {
                Ok(snapshot) => self.apply_snapshot_dto(snapshot),
                Err(error) => outcome.errors.push(format!("snapshot: {error}")),
            },
            SseRoute::Task => match serde_json::from_str::<TaskDto>(data) {
                Ok(task) => {
                    let task_id = task.id.clone();
                    self.apply_task_dto(task);
                    self.touch_task(&task_id);
                    self.rebuild();
                }
                Err(error) => outcome.errors.push(format!("task: {error}")),
            },
            SseRoute::Progress => match serde_json::from_str::<TaskProgressDto>(data) {
                Ok(progress) => {
                    self.apply_progress_dto(&progress);
                    self.rebuild();
                }
                Err(error) => outcome.errors.push(format!("progress: {error}")),
            },
            SseRoute::Log => match serde_json::from_str::<LogEventDto>(data) {
                Ok(event) => {
                    let task_id = event.task_id.clone();
                    let stage = self
                        .tasks
                        .get(&task_id)
                        .map(|task| task.step_display.clone())
                        .unwrap_or_default();
                    let mut pending_after_seq = None;
                    let mut changed = false;
                    if let Some(buffer) = self.logs.get_mut(&task_id) {
                        if let Some(after_seq) = log_gap_after_seq(buffer, &event.entries) {
                            buffer.note_gap(after_seq);
                        }
                        changed = buffer.merge(&event.entries, event.next_seq, &stage);
                        // Even without a new gap, an older pending gap keeps
                        // requesting its minimum cursor until it is filled.
                        pending_after_seq = buffer.pending_after_seq;
                    }
                    if changed {
                        self.rebuild();
                    }
                    if let Some(after_seq) = pending_after_seq {
                        outcome.resync = ResyncPlan {
                            fetch_snapshot: false,
                            log_requests: vec![LogRefetch { task_id, after_seq }],
                        };
                    }
                }
                Err(error) => outcome.errors.push(format!("log: {error}")),
            },
            SseRoute::Notice => match serde_json::from_str::<NoticeEventDto>(data) {
                Ok(notice) => outcome.events.push(notice_event(&notice)),
                Err(error) => outcome.errors.push(format!("notice: {error}")),
            },
            SseRoute::Error => match serde_json::from_str::<ErrorEventDto>(data) {
                Ok(event) => outcome.events.push(AppUiEvent::ShowErrorDialog {
                    title: event.title,
                    message: event.text,
                    task_id: None,
                }),
                Err(error) => outcome.errors.push(format!("error: {error}")),
            },
            SseRoute::TaskFailed => match serde_json::from_str::<TaskFailedDto>(data) {
                Ok(failed) => outcome.events.push(task_failed_event(&failed)),
                Err(error) => outcome.errors.push(format!("task_failed: {error}")),
            },
            SseRoute::Batch => match serde_json::from_str::<BatchEventDto>(data) {
                Ok(batch) => outcome.events = self.register_batch_event(batch),
                Err(error) => outcome.errors.push(format!("batch: {error}")),
            },
            SseRoute::Resync => {
                // Gap-aware planning: each open log uses its minimum unconfirmed
                // cursor (pending gap) so a failed/partial gap refetch keeps
                // retrying the earliest missing sequence instead of advancing.
                outcome.resync = self.resync_plan(event_name);
            }
            SseRoute::Unknown => {
                outcome
                    .errors
                    .push(format!("unhandled event: {event_name}"));
            }
        }
        outcome
    }

    // -- command -> request mapping ----------------------------------------

    /// Map one UI queue command to the REST request(s) it produces.
    ///
    /// `CloseLog` expands to one DELETE per open log; `AddFiles` produces no
    /// request (the Web bridge shows an explicit notice instead).
    #[must_use]
    pub fn command_to_request(&self, command: QueueUiCommand) -> Vec<HttpRequest> {
        match command {
            QueueUiCommand::Start(ids) => vec![action_request("start", ids, None)],
            QueueUiCommand::Pause(ids) => vec![action_request("pause", ids, None)],
            QueueUiCommand::Resume(ids) => vec![action_request("resume", ids, None)],
            QueueUiCommand::Stop(ids) => vec![action_request("stop", ids, None)],
            QueueUiCommand::Remove(ids) => vec![action_request("remove", ids, None)],
            QueueUiCommand::Reset(ids) => vec![action_request("reset", ids, None)],
            QueueUiCommand::Reorder { id, to_index } => {
                let Some(position) = self.order.iter().position(|task| task == &id) else {
                    return Vec::new();
                };
                let mut next = self.order.clone();
                next.remove(position);
                let target = to_index.min(next.len());
                next.insert(target, id);
                vec![order_request(next)]
            }
            QueueUiCommand::ReorderAll(ids) => vec![order_request(ids)],
            QueueUiCommand::SetAutoStart { id, enabled } => vec![task_patch_request(
                &id,
                &json!({"task_auto_start": enabled}),
            )],
            QueueUiCommand::Rename { id, name } => {
                vec![task_patch_request(&id, &json!({"name": name}))]
            }
            QueueUiCommand::ApplyPreset { ids, preset_json } => {
                vec![action_request("apply_preset", ids, Some(preset_json))]
            }
            QueueUiCommand::AddFiles { .. } => Vec::new(),
            QueueUiCommand::AddPresetFiles { paths, preset_json } => {
                let request =
                    QueueBatchAddRequest::new(paths, preset_json, QueueBatchOrigin::Queue, false)
                        .with_request_id(0);
                vec![add_preset_files_request(&request)]
            }
            QueueUiCommand::RequestLog(id) => vec![log_subscribe_request(&id)],
            QueueUiCommand::CloseLogTask(id) => vec![log_unsubscribe_request(&id)],
            QueueUiCommand::CloseLog => self
                .log_order
                .iter()
                .map(|id| log_unsubscribe_request(id))
                .collect(),
        }
    }

    // -- snapshot rebuild ---------------------------------------------------

    fn rebuild(&mut self) {
        let mut tasks: Vec<QueueTaskUi> = Vec::with_capacity(self.order.len());
        let mut input_paths = HashMap::new();
        let mut progress_texts = HashMap::new();
        let mut current_stages = HashMap::new();
        let mut estimate_size_over_input = HashSet::new();
        for id in &self.order {
            let Some(dto) = self.tasks.get(id) else {
                continue;
            };
            let task = map_task_dto(dto, self.logs.get(id), self.task_details.get(id));
            if estimate_over_input(dto) {
                estimate_size_over_input.insert(id.clone());
            }
            if !dto.input.is_empty() {
                input_paths.insert(id.clone(), dto.input.clone());
            }
            let progress_text = progress_text_for(dto);
            if !progress_text.is_empty() {
                progress_texts.insert(id.clone(), progress_text);
            }
            if !dto.step_display.trim().is_empty() {
                current_stages.insert(id.clone(), dto.step_display.clone());
            }
            tasks.push(task);
        }
        let stats = QueueStats::from_tasks(&tasks);
        let logs: HashMap<String, QueueLogUi> = self
            .logs
            .iter()
            .map(|(task_id, buffer)| {
                let task_name = self
                    .tasks
                    .get(task_id)
                    .map(|task| task.name.clone())
                    .unwrap_or_else(|| task_id.clone());
                let log = QueueLogUi {
                    task_id: task_id.clone(),
                    task_name,
                    version: buffer.version,
                    structure_version: buffer.structure_version,
                    entries: buffer.entries.values().cloned().collect(),
                    performance: QueuePerformanceUi::default(),
                };
                (task_id.clone(), log)
            })
            .collect();
        let log = self
            .log_order
            .iter()
            .find_map(|task_id| logs.get(task_id).cloned());
        let presets = self
            .task_details
            .iter()
            .filter_map(|(task_id, detail)| {
                detail
                    .preset_json
                    .as_ref()
                    .map(|json| (task_id.clone(), json.clone()))
            })
            .collect();
        self.snapshot = Arc::new(QueueUiSnapshot {
            tasks,
            stats,
            log,
            logs,
            input_paths,
            presets,
            progress_texts,
            current_stages,
            estimate_size_over_input,
        });
    }
}
