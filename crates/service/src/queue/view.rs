//! 队列视图类型（自 app `queue_bridge` 迁入 service）。
//!
//! 这些类型镜像 UI crate 的 `QueueUiSnapshot`/`QueueTaskUi`/`QueueLogUi`/
//! `QueueLogEntryUi`/`QueuePerformanceUi`/`QueueStats` 与 `QueueBatchAddOutcome`，
//! 但**不依赖 `ui` crate**：桌面 app 适配层只做机械映射，Web 直接用这些视图/事件
//! 构建 SSE 与 REST 响应。
//!
//! - [`QueueView`]：队列整体快照（任务、统计、日志、输入路径/预设/进度文本/当前阶段/
//!   预估超输入集合）；
//! - [`TaskView`]：单任务视图（镜像 `QueueTaskUi`，另携带 `dto` 供 Web `task` SSE 与
//!   任务详情复用）；
//! - [`TaskLogView`]/[`LogEntryView`]：按任务日志视图，条目带**会话内单调** `seq`
//!   （`GET /tasks/{id}/log?after_seq=` 使用）；
//! - [`TaskProgressView`]：`ServiceEvent::TaskProgress` 载荷；
//! - [`BatchOutcome`]：批量添加结果（`request_id`/`added`/`failures` + 桌面呈现语义）。

use std::collections::{HashMap, HashSet};

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::overview::OverviewDocument;
use ffmpegfreeui_rs_core::queue::log::LogCategory;
use ffmpegfreeui_rs_core::queue::progress::Progress;
use ffmpegfreeui_rs_core::queue::{TaskFailureSummary, TaskState};

use crate::api::queue::{TaskDetailDto, TaskDto, TaskStepDto};
use crate::queue::bridge::QueueService;

/// 性能计数器状态标记：无活动进程（镜像 UI `PERFORMANCE_NO_PROCESS`，3FUI「当前任务没有活动进程」）。
pub const PERFORMANCE_NO_PROCESS: &str = "no-process";
/// 性能计数器状态标记：不可用（镜像 UI `PERFORMANCE_UNAVAILABLE`，3FUI「任务性能计数器不可用」）。
pub const PERFORMANCE_UNAVAILABLE: &str = "unavailable";

/// 批量添加来源（镜像 UI `QueueBatchOrigin`；app 适配层映射为 UI 枚举）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BatchOrigin {
    /// 准备文件页「加入编码队列」（需要先做缺失检查；成功后清表并切到队列页）。
    Prepare,
    /// 队列页添加/拖放/Web 入队（不做缺失检查）。
    Queue,
}

/// 批量添加结果的呈现语义（镜像 UI `QueueBatchAddOutcome`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOutcomeKind {
    /// 已加入队列的任务数量（`0` = 空批/目录内无文件，不发布任务）。
    Added {
        /// 任务数量。
        count: usize,
    },
    /// 准备来源检查到的第一个缺失文件（目录也视为缺失）。
    MissingFile {
        /// 缺失路径。
        path: String,
    },
    /// 失败原因（预设无效/输出后缀缺失/worker/队列已关闭等）。
    Failed {
        /// 原因文本。
        message: String,
    },
    /// 前置校验拒绝（如分段冲突）：桌面只展示一次阻塞式错误模态，不额外通知。
    Rejected {
        /// 模态标题（如「无法分段编码」）。
        title: String,
        /// 模态正文（冲突语义）。
        message: String,
    },
}

/// 批量添加失败项（与 `api::events::BatchFailureDto` 对应）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchFailure {
    /// 输入路径（批级失败为空串）。
    pub input: String,
    /// 失败原因（简体中文）。
    pub message: String,
}

/// 批量添加结果（供 `ServiceEvent::Batch` 与桌面/Web 共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    /// 批次请求编号（`POST /queue/files` 响应与 SSE `batch` 共用）。
    pub request_id: u64,
    /// 成功加入队列的任务数。
    pub added: usize,
    /// 失败项列表（SSE `batch` 的 `failures[]`）。
    pub failures: Vec<BatchFailure>,
    /// 请求来源（桌面适配层映射为 `QueueBatchOrigin`）。
    pub origin: BatchOrigin,
    /// 结果呈现语义（桌面映射为 `QueueBatchAddFinished` 的 `outcome`）。
    pub kind: BatchOutcomeKind,
}

/// 队列统计（顶部计数；镜像 UI `QueueStats`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueStatsView {
    /// 总任务数。
    pub total: usize,
    /// 未处理。
    pub pending: usize,
    /// 运行中。
    pub running: usize,
    /// 已暂停。
    pub paused: usize,
    /// 已完成。
    pub completed: usize,
    /// 已停止。
    pub stopped: usize,
    /// 错误。
    pub error: usize,
}

impl QueueStatsView {
    /// 从任务视图统计。
    #[must_use]
    pub fn from_tasks(tasks: &[TaskView]) -> Self {
        let mut stats = Self {
            total: tasks.len(),
            ..Self::default()
        };
        for task in tasks {
            match task.state {
                TaskState::Pending => stats.pending += 1,
                TaskState::Running => stats.running += 1,
                TaskState::Paused => stats.paused += 1,
                TaskState::Completed => stats.completed += 1,
                TaskState::Stopped => stats.stopped += 1,
                TaskState::Error => stats.error += 1,
            }
        }
        stats
    }
}

/// 单任务视图（镜像 UI `QueueTaskUi`；`dto` 为 Web 列表/事件 DTO，不含预设全文）。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskView {
    /// 任务 id。
    pub id: String,
    /// 任务名称。
    pub name: String,
    /// 状态。
    pub state: TaskState,
    /// 是否「断开」：恢复的进程仍在运行但无法重连输入输出。
    pub disconnected: bool,
    /// 进度 0.0..=1.0。
    pub progress: f32,
    /// 效率文本（如 `1.25x` / `83%`）。
    pub speed_text: String,
    /// 输出大小文本。
    pub output_size_text: String,
    /// 预估最终大小文本（不可用时为空）。
    pub estimate_size_text: String,
    /// 输出大小或预估是否超过输入大小（标红/标黄）。
    pub size_over_input: bool,
    /// 质量文本(`q=`)。
    pub quality_text: String,
    /// 比特率文本。
    pub bitrate_text: String,
    /// 预计剩余时间文本。
    pub remaining_text: String,
    /// 已用时间文本。
    pub elapsed_text: String,
    /// 底行原始日志（运行/暂停优先最近一条完整进度行）。
    pub latest_log: Option<String>,
    /// 底行原始日志是否错误（红色显示）。
    pub log_is_error: bool,
    /// 是否允许自动开始。
    pub auto_start: bool,
    /// 可开始。
    pub can_start: bool,
    /// 可暂停。
    pub can_pause: bool,
    /// 可恢复。
    pub can_resume: bool,
    /// 可停止。
    pub can_stop: bool,
    /// 可移除。
    pub can_remove: bool,
    /// 可重置。
    pub can_reset: bool,
    /// 可排序（非运行中/暂停）。
    pub can_sort: bool,
    /// 输出文件路径（定位输出用）。
    pub output_path: Option<String>,
    /// 实际命令行快照。
    pub command_line: String,
    /// 参数总览文档。
    pub parameter_overview: OverviewDocument,
    /// 失败阶段瞬态摘要（不持久化；由任务快照透传）。
    pub failure: Option<TaskFailureSummary>,
    /// 列表项 DTO（`preset` 不进入列表；Web SSE `task` 事件数据）。
    pub dto: TaskDto,
}

/// 日志级别（镜像 UI `QueueLogLevel`；由 core `LogCategory` 映射）。
pub type LogLevelView = LogCategory;

/// 单条日志视图（桌面映射为 `QueueLogEntryUi`；Web 映射为 `LogEntryDto`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogEntryView {
    /// 会话内单调序号（按任务递增；跨重置/裁剪保持单调）。
    pub seq: u64,
    /// 本地时间 `HH:MM:SS`。
    pub time: String,
    /// 阶段显示名。
    pub stage: String,
    /// 单行文本（换行折成空格）。
    pub text: String,
    /// 类别（`System`/`Output`/`Progress`/`Error`）。
    pub category: LogCategory,
    /// 是否错误（诊断分类/强制错误/错误类别）。
    pub is_error: bool,
}

/// 任务进程性能计数器视图（镜像 UI `QueuePerformanceUi`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskPerformanceView {
    /// CPU 占用百分比。
    pub cpu_percent: Option<f32>,
    /// 内存文本（如 `120M / 200M`）。
    pub memory_text: String,
    /// GPU 文本（不可用为空）。
    pub gpu_text: String,
    /// 进程文本（如 `pid 1234`）。
    pub process_text: String,
}

/// 任务日志视图（镜像 UI `QueueLogUi`；`entries` 带会话单调 `seq`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskLogView {
    /// 任务 id。
    pub task_id: String,
    /// 任务名称。
    pub task_name: String,
    /// 数据版本号（追加时递增）。
    pub version: u64,
    /// 结构版本号（清空/裁剪时递增）。
    pub structure_version: u64,
    /// 下一条日志将使用的序号（`after_seq` 续传游标）。
    pub next_seq: u64,
    /// 条目（按时间顺序）。
    pub entries: Vec<LogEntryView>,
    /// 性能计数器。
    pub performance: TaskPerformanceView,
}

/// 任务进度事件视图（`ServiceEvent::TaskProgress` 载荷；映射 SSE `progress` DTO）。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskProgressView {
    /// 任务 id。
    pub task_id: String,
    /// 任务当前状态。
    pub state: TaskState,
    /// 进度（core 单位；`percent` 0.0..=1.0）。
    pub progress: Progress,
    /// 已用时间（毫秒）。
    pub elapsed_ms: u64,
}

/// 队列整体视图（镜像 UI `QueueUiSnapshot`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueView {
    /// 任务列表（顺序即队列顺序）。
    pub tasks: Vec<TaskView>,
    /// 统计。
    pub stats: QueueStatsView,
    /// 当前查看的任务日志（兼容单日志入口：等于 `logs` 中第一个已请求任务）。
    pub log: Option<TaskLogView>,
    /// 按任务 id 的日志视图（仅包含已 `RequestLog` 的任务）。
    pub logs: HashMap<String, TaskLogView>,
    /// 各任务输入文件路径。
    pub input_paths: HashMap<String, String>,
    /// 各任务预设 JSON。
    pub presets: HashMap<String, String>,
    /// 各任务进度文本。
    pub progress_texts: HashMap<String, String>,
    /// 各任务当前步骤显示名。
    pub current_stages: HashMap<String, String>,
    /// 预估值超过输入大小的任务 id。
    pub estimate_size_over_input: HashSet<String>,
}

/// 从已发布 [`QueueView`] 组装任务详情（`GET /tasks/{id}` 数据源）。
///
/// 字段来源：
/// - `task`：任务视图的列表 DTO（不含预设全文）；
/// - `preset`：`view.presets` 中该任务的预设 JSON 还原的完整 [`PresetV6`]（命令行任务
///   无预设）；`runtime_use_output_location`/`extra_save_output_location` 为
///   `#[serde(skip)]`，因此与桌面 `snapshot.presets` 一样不在序列化 JSON 中往返；
/// - `steps`：由列表 DTO 的 `step_commands` 与当前步骤（`current_step`/`step_display`/
///   `step_state`）组装，非当前步骤显示名为空、状态 `pending`（与 `task_detail_dto` 一致）。
///
/// 不含日志：日志由 `log_snapshot`/SSE 独立提供，详情不读取日志缓存。
#[must_use]
fn task_detail_from_view(view: &QueueView, id: &str) -> Option<TaskDetailDto> {
    let task = &view.tasks.iter().find(|task| task.dto.id == id)?.dto;
    let preset = view
        .presets
        .get(id)
        .filter(|json| !json.is_empty())
        .and_then(|json| serde_json::from_str::<PresetV6>(json).ok());
    let steps = task
        .step_commands
        .iter()
        .enumerate()
        .map(|(index, command)| {
            let is_current = i32::try_from(index).ok() == Some(task.current_step);
            TaskStepDto {
                index,
                display: if is_current {
                    task.step_display.clone()
                } else {
                    String::new()
                },
                state: if is_current {
                    task.step_state.clone()
                } else {
                    "pending".to_owned()
                },
                command: command.clone(),
            }
        })
        .collect();
    Some(TaskDetailDto {
        task: task.clone(),
        preset,
        steps,
    })
}

impl QueueService {
    /// 任务详情（`GET /tasks/{id}`；不存在返回 `None` → 404 `task_not_found`）。
    ///
    /// 读取已发布的 [`QueueView`] 缓存（`task` + 预设 JSON + 步骤字段）：无文件 IO；若快照
    /// 代次变化会按既有缓存惰性重建一次内存快照。**不含日志**（日志由
    /// [`QueueService::log_snapshot`] 提供）。
    #[must_use]
    pub fn task_detail(&self, id: &str) -> Option<TaskDetailDto> {
        task_detail_from_view(&self.snapshot_shared(), id)
    }

    /// 语义命令透传：取消自动开始（`POST /queue/actions` → `cancel_auto_start`）。
    pub fn cancel_auto_start(&self, ids: &[String]) {
        self.queue().cancel_auto_start(ids);
    }

    /// 语义命令透传：上移任务（`POST /queue/actions` → `move_up`）。
    pub fn move_up(&self, id: &str) {
        self.queue().move_up(id);
    }

    /// 语义命令透传：下移任务（`POST /queue/actions` → `move_down`）。
    pub fn move_down(&self, id: &str) {
        self.queue().move_down(id);
    }

    /// 语义命令透传：将已解析预设应用到任务（`POST /queue/actions` → `apply_preset`）。
    pub fn apply_preset_tasks(&self, ids: &[String], preset: PresetV6) {
        self.queue().apply_preset_tasks(ids, preset);
    }
}
