//! 队列/任务/日志 API DTO 与纯映射函数（接口契约）。
//!
//! 字段命名一律 snake_case；状态与类别是固定字符串：
//! - 任务状态：`pending` / `running` / `paused` / `completed` / `stopped` / `error`；
//! - 步骤状态：`pending` / `running` / `completed` / `stopped` / `error`；
//! - 日志类别：`system` / `output` / `progress` / `error`；
//! - 功能：`core::ffmpeg::FfmpegFeature::id()`（`primary_encode` 等 8 个稳定 id）。
//!
//! 进度单位（前后端共用，契约测试与金样钉住）：
//! - `percent`：0.0..=100.0（core `Progress::percent` 为 0.0..=1.0，映射时 ×100 并夹取）；
//! - `speed`：倍速（`1.0` = 1x）；`fps`：帧率（core 进度无该值时为 `None`）；
//! - `bitrate`：kbit/s；`size_bytes`：字节（core `size_kb` ×1024）；`elapsed_ms`：毫秒。
//!
//! [`TaskProgressDto`] 同时服务两种形状：
//! - 嵌在 [`TaskDto::progress`] 中：`id`/`state` 为 `None`，序列化时省略（得到
//!   `{percent?, speed?, fps?, bitrate?, size_bytes?, elapsed_ms?}`）；
//! - 作为 SSE `progress` 事件 data：`id`/`state` 为 `Some`（得到
//!   `{id, percent?, speed?, fps?, bitrate?, size_bytes?, elapsed_ms?, state}`）。

use std::path::Path;

use serde::{Deserialize, Serialize};

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::queue::log::{LogCategory, LogEntry};
use ffmpegfreeui_rs_core::queue::progress::Progress;
use ffmpegfreeui_rs_core::queue::{StepState, TaskFailureSummary, TaskState, TaskSummary};

/// 队列快照（`GET /queue` → `{snapshot: QueueSnapshotDto}`；SSE `snapshot` data）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueSnapshotDto {
    /// 任务列表（不含预设全文；需要预设时调用任务详情）。
    pub tasks: Vec<TaskDto>,
    /// 队列是否自动开始。
    pub auto_start: bool,
    /// 并发任务数（1..=10）。
    pub concurrency: u32,
    /// 快照生成时间（Unix 毫秒）。
    pub generated_at_unix_ms: u64,
}

/// 任务进度（嵌套于 [`TaskDto`] 或作为 SSE `progress` 事件 data）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskProgressDto {
    /// 任务 id（仅 SSE `progress` 事件携带）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// 百分比（0.0..=100.0）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    /// 倍速（`speed=`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    /// 帧率（非有限或不可用时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    /// 比特率（kbit/s）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<f64>,
    /// 输出大小（字节）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// 已用时间（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// 任务状态（仅 SSE `progress` 事件携带）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

/// 任务失败瞬态摘要（镜像 core [`TaskFailureSummary`]，`kind` 标签区分变体）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskFailureDto {
    /// 启动进程失败（缺失 ffmpeg/ffprobe 引导）。
    SpawnFailed,
    /// FFmpeg/ffprobe 阶段非零退出。
    StageExit {
        /// 退出码（被信号结束时为 `None`，序列化时省略）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// 当前诊断建议。
        advice: String,
        /// 命中的关键日志原文（无命中时省略）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_log: Option<String>,
        /// 阶段显示名。
        stage_display: String,
        /// 是否 ffprobe 阶段。
        is_probe: bool,
    },
}

/// 任务列表项（镜像 core `TaskSummary`，不含 `preset` 全文）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskDto {
    /// 任务 id。
    pub id: String,
    /// 显示名称。
    pub name: String,
    /// 输入文件路径。
    pub input: String,
    /// 输出文件路径。
    pub output: String,
    /// 输出是否自动命名生成。
    pub output_auto_named: bool,
    /// 任务使用的 FFmpeg 功能（稳定 id，如 `primary_encode`）。
    pub feature: String,
    /// 状态（snake_case 字符串，见模块文档）。
    pub state: String,
    /// 进度。
    pub progress: TaskProgressDto,
    /// 当前步骤索引（-1 = 无）。
    pub current_step: i32,
    /// 步骤总数。
    pub step_count: usize,
    /// 当前步骤显示名。
    pub step_display: String,
    /// 当前步骤状态（snake_case 字符串）。
    pub step_state: String,
    /// 是否允许自动启动。
    pub allow_auto_start: bool,
    /// 是否被手动停止。
    pub manual_stop: bool,
    /// 是否为断开任务（进程仍在运行但无法重连输入输出）。
    pub disconnected: bool,
    /// 输入文件大小（字节）。
    pub input_size: u64,
    /// 已用时间（毫秒；`elapsed` 字段的 DTO 形式）。
    pub elapsed_ms: u64,
    /// 是否正在执行。
    pub executing: bool,
    /// 当前子进程 PID（无活动进程时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// 展示修订号。
    pub revision: u64,
    /// 已生成步骤的实际执行命令行。
    pub step_commands: Vec<String>,
    /// 失败瞬态摘要（无失败时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<TaskFailureDto>,
    /// 现成命令行 argv（预设任务为 `None`，省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_line_args: Option<Vec<String>>,
}

/// 任务详情中的一个步骤。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskStepDto {
    /// 步骤序号（0 起）。
    pub index: usize,
    /// 步骤显示名。
    pub display: String,
    /// 步骤状态（snake_case 字符串）。
    pub state: String,
    /// 步骤命令行。
    pub command: String,
}

/// 任务详情（`GET /tasks/{id}`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskDetailDto {
    /// 任务列表项。
    pub task: TaskDto,
    /// 预设全文（命令行任务为 `None`，省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PresetV6>,
    /// 步骤列表。
    pub steps: Vec<TaskStepDto>,
}

/// 单条日志（`seq` 为会话内单调序号；`time` 为本地 `HH:MM:SS`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogEntryDto {
    /// 会话内单调序号（`GET /tasks/{id}/log?after_seq=` 与 `next_seq` 使用）。
    pub seq: u64,
    /// 记录时间（本地时间 `HH:MM:SS`）。
    pub time: String,
    /// 类别：`system` / `output` / `progress` / `error`。
    pub category: String,
    /// 日志文本（单行）。
    pub text: String,
}

/// 任务日志快照（`GET/POST /tasks/{id}/log` → `{entries, next_seq}`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskLogDto {
    /// 日志条目。
    pub entries: Vec<LogEntryDto>,
    /// 下一条日志将使用的序号（`after_seq` 续传游标）。
    pub next_seq: u64,
}

/// SSE `task_failed` 事件 data（从失败摘要与诊断建议组装）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskFailedDto {
    /// 任务 id。
    pub id: String,
    /// 任务名称。
    pub name: String,
    /// 失败弹窗标题（如「编码失败（退出码 1）」）。
    pub title: String,
    /// 退出码（无则省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 命中的关键日志原文（无则省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_log: Option<String>,
    /// 处理建议列表（简体中文）。
    #[serde(default)]
    pub suggestions: Vec<String>,
    /// 「不再提示」持久化 key（无则省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suppress_key: Option<String>,
}

/// 队列动作（`POST /queue/actions` 的 `action`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueAction {
    /// 开始。
    Start,
    /// 暂停。
    Pause,
    /// 恢复。
    Resume,
    /// 停止。
    Stop,
    /// 重置（完成/停止/错误）。
    Reset,
    /// 移除（可移除状态）。
    Remove,
    /// 取消自动开始。
    CancelAutoStart,
    /// 上移。
    MoveUp,
    /// 下移。
    MoveDown,
    /// 应用预设（`apply_preset` 需 `preset`）。
    ApplyPreset,
}

impl QueueAction {
    /// 全部动作（契约测试/前端选项）。
    pub const ALL: [QueueAction; 10] = [
        QueueAction::Start,
        QueueAction::Pause,
        QueueAction::Resume,
        QueueAction::Stop,
        QueueAction::Reset,
        QueueAction::Remove,
        QueueAction::CancelAutoStart,
        QueueAction::MoveUp,
        QueueAction::MoveDown,
        QueueAction::ApplyPreset,
    ];

    /// 稳定动作字符串（与 serde snake_case 一致）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            QueueAction::Start => "start",
            QueueAction::Pause => "pause",
            QueueAction::Resume => "resume",
            QueueAction::Stop => "stop",
            QueueAction::Reset => "reset",
            QueueAction::Remove => "remove",
            QueueAction::CancelAutoStart => "cancel_auto_start",
            QueueAction::MoveUp => "move_up",
            QueueAction::MoveDown => "move_down",
            QueueAction::ApplyPreset => "apply_preset",
        }
    }
}

/// `apply_preset` 的预设引用：`name` 与 `preset_json` 二选一。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetRef {
    /// 预设名称（内置 → 用户 → 社区解析）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 未保存预设的 JSON 文本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_json: Option<String>,
}

/// `POST /queue/actions` 请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueActionsRequest {
    /// 动作。
    pub action: QueueAction,
    /// 目标任务 id（`apply_preset` 等需要；缺省为空列表由路由校验 422）。
    #[serde(default)]
    pub ids: Vec<String>,
    /// `apply_preset` 的预设引用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PresetRef>,
}

/// `POST /queue/actions` 响应（`accepted` = 提交的 id 数，不校验存在性）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueActionsResponse {
    /// 接受的任务 id 数量。
    pub accepted: usize,
}

/// `PUT /queue/order` 请求（完整顺序）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueOrderRequest {
    /// 任务 id 完整顺序。
    pub ids: Vec<String>,
}

/// `POST /queue/files` 请求。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueFilesRequest {
    /// 预设名称（内置 → 用户 → 社区解析）；与 `preset_json` 互斥。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// 未保存预设 JSON；与 `preset` 互斥。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_json: Option<String>,
    /// 输入文件/目录（媒体根内；非空）。
    #[serde(default)]
    pub inputs: Vec<String>,
    /// 批级输出目录覆盖（媒体根内已有目录；仅影响本批任务）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    /// 是否允许自动开始（缺省 = true）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_auto_start: Option<bool>,
}

/// `POST /queue/files` 响应（202）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueFilesResponse {
    /// 服务生成的批次请求编号（与 SSE `batch` 事件对应）。
    pub request_id: u64,
}

/// `PATCH /tasks/{id}` 请求（`name` 与 `task_auto_start` 二选一）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskPatchRequest {
    /// 新名称（允许空串；缺省不改）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 单任务自动开始开关（缺省不改）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_auto_start: Option<bool>,
}

// ---------------------------------------------------------------------------
// 纯映射函数
// ---------------------------------------------------------------------------

/// 任务状态 → 稳定 snake_case 字符串。
#[must_use]
pub fn task_state_name(state: TaskState) -> &'static str {
    match state {
        TaskState::Pending => "pending",
        TaskState::Running => "running",
        TaskState::Paused => "paused",
        TaskState::Completed => "completed",
        TaskState::Stopped => "stopped",
        TaskState::Error => "error",
    }
}

/// 步骤状态 → 稳定 snake_case 字符串。
#[must_use]
pub fn step_state_name(state: StepState) -> &'static str {
    match state {
        StepState::Pending => "pending",
        StepState::Running => "running",
        StepState::Completed => "completed",
        StepState::Stopped => "stopped",
        StepState::Error => "error",
    }
}

/// 日志类别 → 稳定 snake_case 字符串。
#[must_use]
pub fn log_category_name(category: LogCategory) -> &'static str {
    match category {
        LogCategory::System => "system",
        LogCategory::Output => "output",
        LogCategory::Progress => "progress",
        LogCategory::Error => "error",
    }
}

/// 路径 → DTO 文本（非 UTF-8 采用有损替换，不丢任务信息）。
fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

/// core 进度 → [`TaskProgressDto`]（不含事件专用的 `id`/`state`）。
fn progress_dto(progress: &Progress, elapsed_ms: u64) -> TaskProgressDto {
    let percent = finite_or_zero(progress.percent * 100.0).clamp(0.0, 100.0);
    TaskProgressDto {
        id: None,
        percent: Some(percent),
        speed: Some(finite_or_zero(progress.speed)),
        fps: None,
        bitrate: Some(finite_or_zero(progress.bitrate)),
        size_bytes: Some(progress.size_kb.saturating_mul(1024)),
        elapsed_ms: Some(elapsed_ms),
        state: None,
    }
}

/// 失败瞬态摘要 → DTO（机械映射字段）。
fn task_failure_dto(failure: &TaskFailureSummary) -> TaskFailureDto {
    match failure {
        TaskFailureSummary::SpawnFailed => TaskFailureDto::SpawnFailed,
        TaskFailureSummary::StageExit {
            exit_code,
            advice,
            key_log,
            stage_display,
            is_probe,
        } => TaskFailureDto::StageExit {
            exit_code: *exit_code,
            advice: advice.clone(),
            key_log: key_log.clone(),
            stage_display: stage_display.clone(),
            is_probe: *is_probe,
        },
    }
}

/// `core::queue::TaskSummary` → [`TaskDto`]（`preset` 不进入列表；纯映射）。
#[must_use]
pub fn task_dto(summary: &TaskSummary) -> TaskDto {
    let elapsed_ms = u64::try_from(summary.elapsed.as_millis()).unwrap_or(u64::MAX);
    TaskDto {
        id: summary.id.as_str().to_owned(),
        name: summary.name.clone(),
        input: path_text(&summary.input),
        output: path_text(&summary.output),
        output_auto_named: summary.output_auto_named,
        feature: summary.feature.id().to_owned(),
        state: task_state_name(summary.state).to_owned(),
        progress: progress_dto(&summary.progress, elapsed_ms),
        current_step: summary.current_step,
        step_count: summary.step_count,
        step_display: summary.step_display.clone(),
        step_state: step_state_name(summary.step_state).to_owned(),
        allow_auto_start: summary.allow_auto_start,
        manual_stop: summary.manual_stop,
        disconnected: summary.disconnected,
        input_size: summary.input_size,
        elapsed_ms,
        executing: summary.executing,
        pid: summary.pid,
        revision: summary.revision,
        step_commands: summary.step_commands.clone(),
        failure: summary.failure.as_ref().map(task_failure_dto),
        command_line_args: summary.command_line_args.clone(),
    }
}

/// 运行视图用列表 DTO：进度/已用时间取服务侧实时缓存，而非可能滞后的引擎摘要。
///
/// `summary` 提供状态、步骤、预设修订、失败摘要等结构字段；`progress` 与
/// `elapsed_ms` 由 `QueueState` 的实时进度/计时器提供（与 `TaskView` 展示字段同源）。
#[must_use]
pub fn task_dto_with_progress(
    summary: &TaskSummary,
    progress: &Progress,
    elapsed_ms: u64,
) -> TaskDto {
    let mut dto = task_dto(summary);
    dto.progress = progress_dto(progress, elapsed_ms);
    dto.elapsed_ms = elapsed_ms;
    dto
}

/// `core::queue::TaskSummary` → [`TaskDetailDto`]（详情包含 `preset` 全文；列表 DTO 不含）。
///
/// 步骤列表由已生成步骤的命令行（`step_commands`）与当前步骤展示组装：
/// 当前步骤取摘要中的 `step_display`/`step_state`，其余步骤显示名留空、状态 `pending`。
/// 更完整的历史步骤展示由 Web 任务详情/引擎步骤快照在需要时补充，不改变列表 DTO。
#[must_use]
pub fn task_detail_dto(summary: &TaskSummary) -> TaskDetailDto {
    let steps = summary
        .step_commands
        .iter()
        .enumerate()
        .map(|(index, command)| {
            let is_current = i32::try_from(index).ok() == Some(summary.current_step);
            TaskStepDto {
                index,
                display: if is_current {
                    summary.step_display.clone()
                } else {
                    String::new()
                },
                state: if is_current {
                    step_state_name(summary.step_state).to_owned()
                } else {
                    "pending".to_owned()
                },
                command: command.clone(),
            }
        })
        .collect();
    TaskDetailDto {
        task: task_dto(summary),
        preset: summary.preset.as_deref().cloned(),
        steps,
    }
}

/// `core::queue::TaskSummary` → SSE `task_failed` 事件 data（无失败摘要时 `None`）。
///
/// 标题/建议与桌面失败引导保持同一语义（编码失败=退出码 + 诊断建议；ffprobe 阶段退出
/// 使用媒体探测标题；启动进程失败给出 FFmpeg 版本管理指引）；关键日志只进入 `key_log`，
/// 不拼接进建议文本。`suppress_key` 不在桌面/Web 首版写入（`None`）。
#[must_use]
pub fn task_failed_dto(summary: &TaskSummary) -> Option<TaskFailedDto> {
    let failure = summary.failure.as_ref()?;
    let (title, exit_code, key_log, suggestions) = match failure {
        TaskFailureSummary::SpawnFailed => (
            "未找到 ffmpeg / ffprobe".to_owned(),
            None,
            None,
            vec![
                "未找到可用的 ffmpeg / ffprobe，请检查「设置 → FFmpeg 版本管理」中的功能分配。"
                    .to_owned(),
            ],
        ),
        TaskFailureSummary::StageExit {
            exit_code,
            advice,
            key_log,
            stage_display: _,
            is_probe,
        } => {
            let code = exit_code.map_or_else(|| "未知".to_owned(), |code| code.to_string());
            let title = if *is_probe {
                format!("媒体探测失败（退出码 {code}）")
            } else {
                format!("编码失败（退出码 {code}）")
            };
            let advice = advice.trim();
            let suggestions = if advice.is_empty() {
                Vec::new()
            } else {
                vec![advice.to_owned()]
            };
            (title, *exit_code, key_log.clone(), suggestions)
        }
    };
    Some(TaskFailedDto {
        id: summary.id.as_str().to_owned(),
        name: summary.name.clone(),
        title,
        exit_code,
        key_log,
        suggestions,
        suppress_key: None,
    })
}

/// core 进度 → SSE `progress` 事件 data（带 `id` 与 `state`）。
///
/// `elapsed_ms` 为任务已用时间；EventHub 进度节流时可传入最新值。
#[must_use]
pub fn task_progress_event_dto(
    id: &str,
    state: TaskState,
    progress: &Progress,
    elapsed_ms: u64,
) -> TaskProgressDto {
    let mut dto = progress_dto(progress, elapsed_ms);
    dto.id = Some(id.to_owned());
    dto.state = Some(task_state_name(state).to_owned());
    dto
}

/// `core::queue::log::LogEntry` → [`LogEntryDto`]：`seq` 使用调用方分配的会话内序号，
/// `time` 格式化为本地 `HH:MM:SS`，`category` 映射为固定 snake_case 字符串。
#[must_use]
pub fn log_entry_dto(entry: &LogEntry, seq: u64) -> LogEntryDto {
    LogEntryDto {
        seq,
        time: entry.time_text(),
        category: log_category_name(entry.category).to_owned(),
        text: entry.text.clone(),
    }
}
