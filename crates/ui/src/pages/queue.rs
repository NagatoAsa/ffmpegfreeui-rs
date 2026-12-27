//! 编码队列页：8 列表格 + 工具条 + 任务日志窗口 + 查看参数窗口。
//!
//! 架构（UI 与引擎解耦，app 侧由 适配）：
//! - [`QueueBridge`]：app 侧实现的桥（`&self` 方法，内部自己加锁）；页面通过全局
//!   [`install_bridge`] 安装一次，之后每帧读取 [`QueueBridge::snapshot`]、发送
//!   [`QueueUiCommand`]；
//! - 未安装 bridge 时退化为 `AppState.queue` 占位数据渲染，并在顶部提示「队列引擎未接线」；
//! - 页面局部状态（选择/内联编辑/拖动/日志窗口/参数窗口）保存在 egui 临时数据中
//!   (`QueuePageState`)，不修改 `AppState`。
//!
//! 与 3FUI 一致的行为：8 列（任务名称/状态/进度/效率/大小-预估/质量/比特率/剩余-已用）、
//! 动态行高（带原始进度底行的任务更高，底行在卡片主行下方跨整行显示）、状态色、输出/预估
//! 超输入标色、完成 100%、工具条 7 按钮 + 任务管理菜单、多选(Ctrl/Shift)、右键菜单、
//! Enter 开始 / Delete 移除 / Space 暂停恢复、名称内联编辑、拖动排序（运行中拒绝）、
//! 拖文件进列表批量加任务、双击（完成→打开输出 / 未处理→查看参数 / 其它→任务日志）。

use crate::time::Duration;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

use crate::time::Instant;

use eframe::egui;
use egui_extras::{Column, TableBuilder};
use ffmpegfreeui_rs_core::preset::overview::OverviewDocument;
use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_platform::paths::RevealOutcome;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::paths::reveal_many;

use crate::components::menu;
use crate::events::{ConfirmAction, ConfirmDialog, NotificationLevel, UiCommand};
pub use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
use crate::native_picker;
use crate::pages::{queue_log, queue_view_params};
use crate::state::{AppState, TaskSummaryState};
use crate::table_layout::{ColumnLayoutState, ColumnSpec};
use crate::theme::{self, Theme};
use crate::widgets;

/// 页面状态在 egui 临时数据中的键。
const PAGE_STATE_KEY: &str = "ffmpegfreeui-rs-queue-page-state";

// ---------------------------------------------------------------------------
// 数据模型（UI 侧纯数据，适配层 core::queue → 这些类型）
// ---------------------------------------------------------------------------

/// 任务状态（与 3FUI `编码任务状态` 一致，UI 独立定义避免依赖引擎内部）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum QueueTaskState {
    /// 未处理。
    #[default]
    Pending,
    /// 正在处理。
    Running,
    /// 已暂停。
    Paused,
    /// 已完成。
    Completed,
    /// 已停止。
    Stopped,
    /// 错误。
    Error,
}

impl QueueTaskState {
    /// 中文状态名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "未处理",
            Self::Running => "正在处理",
            Self::Paused => "已暂停",
            Self::Completed => "已完成",
            Self::Stopped => "已停止",
            Self::Error => "错误",
        }
    }

    /// 状态色（3FUI 6.5.2 `编码队列展示策略_v6.vb:78-95`；独立 `queue_status_*` token）。
    ///
    /// 不复用全局 `completed`/`error`：3FUI 深色完成色是带 α 的军绿色
    /// `ARGB(210,132,184,72)`，浅色停止/错误是 `#BE2028`，与通用语义色不同。
    pub fn color(self, theme: &Theme) -> egui::Color32 {
        match self {
            Self::Pending => theme.queue_status_pending,
            Self::Running => theme.queue_status_running,
            Self::Paused => theme.queue_status_paused,
            Self::Completed => theme.queue_status_completed,
            Self::Stopped => theme.queue_status_stopped,
            Self::Error => theme.queue_status_error,
        }
    }

    /// 是否运行中/暂停（占并发槽）。
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }

    /// 是否终态（完成/停止/错误）。
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Stopped | Self::Error)
    }
}

/// 3FUI `获取进行中任务数量`：正在处理 + 已暂停（断开任务状态沿用两者，也计入）。
pub fn running_or_paused_count(tasks: &[QueueTaskUi]) -> usize {
    tasks.iter().filter(|task| task.state.is_active()).count()
}

/// 任务失败瞬态摘要（UI 侧类型；由桥从核心 `TaskFailureSummary` 机械映射）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueFailureUi {
    /// 启动进程失败（缺失 ffmpeg/ffprobe 引导）。
    SpawnFailed,
    /// FFmpeg/ffprobe 阶段非零退出。
    StageExit {
        /// 退出码（被信号结束时为 `None`）。
        exit_code: Option<i32>,
        /// 处理建议。
        advice: String,
        /// 命中的关键日志原文。
        key_log: Option<String>,
        /// 阶段显示名。
        stage_display: String,
        /// 是否 ffprobe 阶段。
        is_probe: bool,
    },
}

/// 单任务 UI 快照（适配层从 `core::queue::Task` 生成）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueTaskUi {
    /// 任务 id（`TaskId::as_str`；适配层用 `TaskId::from_string` 还原）。
    pub id: String,
    /// 任务名称。
    pub name: String,
    /// 状态。
    pub state: QueueTaskState,
    /// 是否「断开」：恢复的进程仍在运行但无法重连输入输出（3FUI `恢复进程仍在运行`）。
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
    /// 底行原始日志（显示在任务卡片主行下方、跨整行；运行/暂停优先最近一条完整进度行）。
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
    /// 实际命令行快照（复制命令行 / 查看参数窗口）。
    pub command_line: String,
    /// 参数总览文档（查看参数窗口；显示/复制同源于 `OverviewDocument::text()`）。
    pub parameter_overview: OverviewDocument,
    /// 失败阶段瞬态摘要（不持久化；由任务快照透传）。
    pub failure: Option<QueueFailureUi>,
}

/// 队列统计（顶部计数）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueStats {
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

impl QueueStats {
    /// 从任务列表统计。
    pub fn from_tasks(tasks: &[QueueTaskUi]) -> Self {
        let mut stats = Self {
            total: tasks.len(),
            ..Self::default()
        };
        for task in tasks {
            match task.state {
                QueueTaskState::Pending => stats.pending += 1,
                QueueTaskState::Running => stats.running += 1,
                QueueTaskState::Paused => stats.paused += 1,
                QueueTaskState::Completed => stats.completed += 1,
                QueueTaskState::Stopped => stats.stopped += 1,
                QueueTaskState::Error => stats.error += 1,
            }
        }
        stats
    }
}

/// 日志级别（映射 `core::queue::log::LogCategory`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueLogLevel {
    /// 系统消息。
    System,
    /// 普通输出。
    #[default]
    Output,
    /// 进度输出。
    Progress,
    /// 错误。
    Error,
}

/// 性能计数器状态标记：无活动进程（3FUI「当前任务没有活动进程」）。
pub const PERFORMANCE_NO_PROCESS: &str = "no-process";
/// 性能计数器状态标记：不可用（3FUI「任务性能计数器不可用」）。
pub const PERFORMANCE_UNAVAILABLE: &str = "unavailable";

/// 日志条目（适配层从 `LogSnapshot.entries` 生成）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueLogEntryUi {
    /// `HH:MM:SS`。
    pub time_text: String,
    /// 阶段显示名。
    pub stage: String,
    /// 单行文本（无换行）。
    pub text: String,
    /// 类别。
    pub level: QueueLogLevel,
    /// 是否错误。
    pub is_error: bool,
}

/// 任务进程性能计数器（日志窗口底部一行）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueuePerformanceUi {
    /// CPU 占用百分比。
    pub cpu_percent: Option<f32>,
    /// 内存文本（如 `120 MB`）。
    pub memory_text: String,
    /// GPU 文本（不可用为空）。
    pub gpu_text: String,
    /// 进程文本（如 `pid 1234`）。
    pub process_text: String,
}

/// 任务日志快照（全量有界缓冲；UI 本地按显示模式过滤）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueLogUi {
    /// 任务 id。
    pub task_id: String,
    /// 任务名称。
    pub task_name: String,
    /// 数据版本号（追加时递增）。
    pub version: u64,
    /// 结构版本号（清空/裁剪时递增）。
    pub structure_version: u64,
    /// 条目（按时间顺序）。
    pub entries: Vec<QueueLogEntryUi>,
    /// 性能计数器。
    pub performance: QueuePerformanceUi,
}

/// 队列整体快照。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueUiSnapshot {
    /// 任务列表（顺序即队列顺序）。
    pub tasks: Vec<QueueTaskUi>,
    /// 统计（适配层可在 `tasks` 基础上给全量统计；为 0 时页面按 tasks 重算）。
    pub stats: QueueStats,
    /// 当前查看的任务日志（兼容单日志入口：等于 `logs` 中第一个已请求任务）。
    pub log: Option<QueueLogUi>,
    /// 按任务 id 的日志快照（多 Tab：仅包含已 `RequestLog` 的任务
    /// 已请求但尚无日志数据的任务提供空日志，UI 据此区分「加载中」与「暂无日志」）。
    pub logs: HashMap<String, QueueLogUi>,
    /// 各任务输入文件路径（定位输出回退到输入文件用）。
    pub input_paths: std::collections::HashMap<String, String>,
    /// 各任务预设 JSON（预设任务；「将任务参数覆盖到参数面板」用）。
    pub presets: std::collections::HashMap<String, String>,
    /// 各任务进度文本（3FUI `进度.进度文本`：未开始时为空、停止保留最后值）。
    pub progress_texts: std::collections::HashMap<String, String>,
    /// 各任务当前步骤显示名（日志窗口「当前阶段输出」精确过滤）。
    pub current_stages: std::collections::HashMap<String, String>,
    /// 预估值超过输入大小的任务 id（3FUI 黄色告警；实际值超输入由 `size_over_input` 标红）。
    pub estimate_size_over_input: HashSet<String>,
}

impl QueueUiSnapshot {
    /// 页面实际展示的统计（stats.total 为 0 且任务非空时按 tasks 重算）。
    pub fn effective_stats(&self) -> QueueStats {
        if self.stats.total == 0 && !self.tasks.is_empty() {
            QueueStats::from_tasks(&self.tasks)
        } else {
            self.stats
        }
    }
}

/// 队列页 → 适配层命令（纯数据）。
#[derive(Debug, Clone, PartialEq)]
pub enum QueueUiCommand {
    /// 开始任务。
    Start(Vec<String>),
    /// 暂停任务。
    Pause(Vec<String>),
    /// 恢复任务。
    Resume(Vec<String>),
    /// 停止任务。
    Stop(Vec<String>),
    /// 移除任务。
    Remove(Vec<String>),
    /// 重置任务（终态 → 未处理）。
    Reset(Vec<String>),
    /// 拖动排序：把 `id` 移动到最终下标 `to_index`（先移除再插入语义）。
    Reorder {
        /// 任务 id。
        id: String,
        /// 移动后的最终下标。
        to_index: usize,
    },
    /// 按完整队列顺序重排（多选上移/下移集合式移动；运行中任务位置不得变化）。
    ReorderAll(Vec<String>),
    /// 设置任务「允许自动开始」。
    SetAutoStart {
        /// 任务 id。
        id: String,
        /// 是否允许自动开始。
        enabled: bool,
    },
    /// 重命名任务（3FUI 标签编辑允许空名）。
    Rename {
        /// 任务 id。
        id: String,
        /// 新名称。
        name: String,
    },
    /// 用参数面板预设覆盖选中的未处理任务（3FUI `修改预设任务核心`）。
    ApplyPreset {
        /// 任务 id 列表。
        ids: Vec<String>,
        /// `PresetV6` 的 JSON 序列化。
        preset_json: String,
    },
    /// 拖入窗口的文件批量加入队列。
    AddFiles {
        /// 文件路径（字符串，适配层转 `PathBuf`）。
        paths: Vec<String>,
    },
    /// 用当前参数面板的预设批量创建任务（准备文件页「加入编码队列」）。
    ///
    /// UI crate 不依赖 core 的队列/引擎类型，预设以 JSON 字符串传递；
    /// 适配层解析为 `PresetV6` 后为每个文件创建任务（输出由预设自动命名）。
    AddPresetFiles {
        /// 文件路径（字符串，适配层转 `PathBuf`）。
        paths: Vec<String>,
        /// `PresetV6` 的 JSON 序列化。
        preset_json: String,
    },
    /// 请求某任务的日志（打开/激活日志 Tab 时发送；重复请求幂等）。
    RequestLog(String),
    /// 关闭某任务的日志（关闭单个 Tab；停止该任务的日志推送，其它 Tab 不受影响）。
    CloseLogTask(String),
    /// 关闭整个日志窗口（停止继续推送全部任务的日志）。
    CloseLog,
}

/// 批量添加预设文件请求（由准备页/队列页经 [`QueueBridge::add_preset_files`] 发送）。
///
/// `request_id` 为 `0` 时由桥侧生成；结果经 [`crate::events::AppUiEvent::QueueBatchAddFinished`]
/// 异步返回，调用方据此解除 pending/提示/清表切页。
#[derive(Debug, Clone, PartialEq)]
pub struct QueueBatchAddRequest {
    /// 文件路径（字符串，适配层转 `PathBuf`）。
    pub paths: Vec<String>,
    /// `PresetV6` 的 JSON 序列化。
    pub preset_json: String,
    /// 已保存预设名称（Web `POST /queue/files` 的 `preset` 字段）。
    ///
    /// `Some` 时适配层只发送 `preset`（服务端按内置 → 用户 → 社区解析），
    /// 不再发送 `preset_json`；`None` 时发送 `preset_json`（未保存/新建预设，
    /// 仅内存不写盘）。
    pub preset_name: Option<String>,
    /// 来源（准备页/队列页）。
    pub origin: QueueBatchOrigin,
    /// 是否在展开前按输入顺序检查第一个缺失文件（目录也视为缺失）。
    pub check_missing: bool,
    /// 是否允许批内任务自动开始（Web `POST /queue/files` 的 `allow_auto_start`）。
    pub allow_auto_start: bool,
    /// 请求编号；`0` 表示由桥生成。
    pub request_id: u64,
}

impl QueueBatchAddRequest {
    /// 新建请求（请求编号为 `0`，由桥侧生成）。
    pub fn new(
        paths: Vec<String>,
        preset_json: String,
        origin: QueueBatchOrigin,
        check_missing: bool,
    ) -> Self {
        Self {
            paths,
            preset_json,
            preset_name: None,
            origin,
            check_missing,
            allow_auto_start: true,
            request_id: 0,
        }
    }

    /// 指定已保存预设名称（Web 端 `POST /queue/files` 用预设名入队）。
    #[must_use]
    pub fn with_preset_name(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.preset_name = (!name.trim().is_empty()).then_some(name);
        self
    }

    /// 指定批级 `allow_auto_start`（默认 `true`，对应旧桥语义）。
    #[must_use]
    pub fn with_allow_auto_start(mut self, allow: bool) -> Self {
        self.allow_auto_start = allow;
        self
    }

    /// 指定请求编号（UI 侧 pending 关联用）。
    pub fn with_request_id(mut self, request_id: u64) -> Self {
        self.request_id = request_id;
        self
    }
}

/// 队列页面 ↔ 引擎桥（app 侧 适配层实现）。
///
/// 约定：
/// - `snapshot` 每帧可能被调用（100ms 节流），实现应低成本（缓存 + `Mutex`）；
/// - `send` 不阻塞、无返回值；错误由适配层写入日志/通知；
/// - `id` 字符串均为 `core::queue::TaskId::as_str` 的产物。
pub trait QueueBridge: Send + Sync {
    /// 当前队列快照。
    fn snapshot(&self) -> QueueUiSnapshot;
    /// 共享只读快照：已预构建的 `Arc<QueueUiSnapshot>` 直接复用，避免逐帧深克隆。
    ///
    /// 默认实现用 `Arc::new(self.snapshot())` 包装，兼容演示/截图/测试假桥；
    /// app 适配层覆盖为返回事件转发线程预构建发布、按代次失效的 Arc。
    fn snapshot_shared(&self) -> Arc<QueueUiSnapshot> {
        Arc::new(self.snapshot())
    }
    /// 发送 UI 命令。
    fn send(&self, command: QueueUiCommand);
    /// 异步批量添加预设文件（默认退化为旧 `AddPresetFiles` 命令，兼容假桥）。
    ///
    /// 实现应非阻塞地把浏览器批请求交给单个 FIFO worker；结果经事件 sink 的
    /// `QueueBatchAddFinished` 返回（或按桥的通知降级）。
    fn add_preset_files(&self, request: QueueBatchAddRequest) {
        self.send(QueueUiCommand::AddPresetFiles {
            paths: request.paths,
            preset_json: request.preset_json,
        });
    }
    /// 立即把编码队列自恢复开关下发给运行时（默认空实现；app 适配层覆盖）。
    fn set_self_recovery(&self, _enabled: bool) {}
    /// 设置保存后重载队列运行时设置（并发/自动开始/日志等即时生效）。
    ///
    /// 默认空实现：演示/截图等未接线环境忽略即可；app 适配层转发给
    /// `QueueWiring::reload_settings`。
    fn reload_settings(&self, _settings: &Settings) {}

    /// 请求任务详情（`GET /tasks/{id}`；Web 查看参数窗口用它回填参数总览、
    /// 命令行与 `QueueUiSnapshot.presets`）。
    ///
    /// 默认空实现：原生/假桥的 `QueueTaskUi` 已携带 `parameter_overview` 与
    /// `command_line`，无需额外请求。
    fn request_task_detail(&self, _task_id: &str) {}

    /// 队列快照是否已从远端加载完成（Web 端登录/401 后异步拉取；原生默认 true）。
    ///
    /// 未加载时页面不得把空快照误判为「任务已移除」而关闭日志 Tab。
    fn is_loaded(&self) -> bool {
        true
    }

    /// 退出确认后立即保存编码队列（3FUI `编码队列_v6.立即保存队列`）。
    ///
    /// 默认空实现(Ok)：演示/截图等未接线环境没有持久化队列；app 适配层
    /// 覆盖为 `QueueWiring::save_now`。返回 `Err` 时 UI 弹「保存编码队列失败：…仍要退出吗？」。
    fn save_queue_before_quit(&self) -> Result<(), String> {
        Ok(())
    }
}

/// 全局桥（app 启动时安装一次）。
static BRIDGE: OnceLock<Arc<dyn QueueBridge>> = OnceLock::new();

/// 安装队列桥（只能安装一次）；已安装时返回传入的 `Arc`。
pub fn install_bridge(bridge: Arc<dyn QueueBridge>) -> Result<(), Arc<dyn QueueBridge>> {
    BRIDGE.set(bridge)
}

/// 当前桥（未接线时为 `None`）。
pub fn bridge() -> Option<Arc<dyn QueueBridge>> {
    BRIDGE.get().cloned()
}

/// 是否已接线队列引擎。
pub fn bridge_installed() -> bool {
    BRIDGE.get().is_some()
}

/// 向桥发送命令（未接线时返回 `false`，由页面提示）。
fn send_command(command: QueueUiCommand) -> bool {
    match bridge() {
        Some(bridge) => {
            bridge.send(command);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// 页面局部状态
// ---------------------------------------------------------------------------

/// 编码队列页局部状态（保存在 egui 临时数据中，避免改 AppState）。
#[derive(Debug, Clone, Default)]
pub struct QueuePageState {
    /// 多选的任务 id（顺序无意义，展示时按任务顺序重排）。
    pub selected: HashSet<String>,
    /// Shift 范围选择的锚点任务 id。
    pub anchor: Option<String>,
    /// 正在内联编辑名称的任务 id。
    pub name_editing: Option<String>,
    /// 名称编辑缓冲。
    pub name_buffer: String,
    /// 进入内联重命名的那次点击尚未遇到后续指针点击；用于把“快速双击”的第二击
    /// 归为行双击动作，同时避免把编辑框内稍后的双击（选词）吞成行双击。
    name_edit_click_pending: bool,
    /// 最近一次快照时间（节流）。
    last_snapshot_at: Option<Instant>,
    /// 共享快照缓存（节流窗口内复用桥发布的同一 `Arc`，不逐帧深克隆）。
    cached_snapshot: Option<Arc<QueueUiSnapshot>>,
    /// 拖动排序中的任务 id。
    pub dragging: Option<String>,
    /// 上一帧表格整体矩形（拖文件命中测试）。
    table_rect: Option<egui::Rect>,
    /// 日志窗口状态。
    pub log_view: queue_log::LogWindowState,
    /// 已同步的日志会话代次（桥在登出/401 清订阅时递增，用于重置日志窗加载标记）。
    log_session_generation: u64,
    /// 查看参数窗口状态。
    pub params_view: queue_view_params::ParamsViewState,
    /// 查看参数窗口已请求过任务详情的任务 id（避免重复/失败后逐帧重试；关闭窗口或切换任务后重置）。
    params_detail_requested: Option<String>,
    /// Web：等待 `GET /tasks/{id}` 回填预设后执行的「将任务参数覆盖到参数面板」任务 id。
    ///
    /// 会话代次变化（登出/401 重登）时与 `detail_requested` 一并清理，避免旧任务 id
    /// 的挂起动作/预取记录影响同 id 的新任务；原生不请求详情（字段仅原生测试/清理用）。
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pending_params_to_panel: Option<String>,
    /// Web：已请求过任务详情的选中任务 id（避免逐帧重复请求；任务移除/会话重置后清理）。
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    detail_requested: HashSet<String>,
    /// 待浏览器异步剪贴板确认的复制反馈（成功/失败通知只在 Promise 确认后显示）。
    pending_copies: Vec<QueuePendingCopy>,
    /// 上次日志窗口是否打开（检测关闭事件发送 `CloseLog`）。
    log_was_open: bool,
    /// 上次同步到日志窗口的单个选中任务（避免关闭 Tab 后同一选择下一帧又被自动重开）。
    log_synced_selection: Option<String>,
    /// 正在后台定位（防重入：同一时刻只允许一个批量定位任务）。
    pub locate_in_flight: bool,
    /// 等待用户确认的输出模式回退定位（跨帧保留；`None` = 无未决确认）。
    pub locate_confirm: Option<LocateConfirm>,
    /// 后台定位完成信号：线程结束（或发送失败）时页面轮询清除防重入标记。
    locate_done: Option<Arc<Mutex<std::sync::mpsc::Receiver<()>>>>,
    /// 键盘无障碍：上一帧持有焦点的任务行号。
    kb_focused_row: Option<usize>,
    /// 键盘无障碍：上一帧实际持有焦点的控件 id（表格单元格），用于判断焦点是否仍在表格内。
    kb_focused_id: Option<egui::Id>,
    /// 键盘无障碍：导航后等待聚焦的任务行号。
    kb_pending_focus: Option<usize>,
    /// 键盘无障碍：上一帧渲染出的可见任务行范围（闭区间）。
    kb_visible: Option<(usize, usize)>,
    /// 键盘打开的行上下文菜单（行号；None = 未打开）。
    kb_menu_row: Option<usize>,
    /// 键盘菜单是否仍打开（由菜单自身关闭时置 false）。
    kb_menu_open: bool,
    /// 框选（rubber band）进行中的状态；`None` = 未在框选。
    pub band: Option<BandSelect>,
    /// 上一帧 8 列表头单元格矩形（列宽拖动 / 单元格内边距回归测试用）。
    pub table_column_rects: Vec<egui::Rect>,
    /// 上一帧实际渲染出的任务行矩形（整行：首列左缘到末列右缘，不含列间距；行高亮卡片/测试用）。
    pub table_row_rects: Vec<egui::Rect>,
    /// 上一帧鼠标悬停的任务 id（行高亮卡片由本页自绘，悬停态与 egui_extras 一样滞后一帧）。
    hovered_task: Option<String>,
    /// 上一帧表格可用宽（列宽拖动后窗口变窄时用于重置列宽，见 [`render_table`]）。
    table_width: Option<f32>,
    /// 8 列当前布局与表头拖动状态（列宽求解/相邻列转移/释放提交共用）。
    column_layout: ColumnLayoutState,
    /// 无头/容器/强制自研模式下的内置文件选择器（任务管理菜单「添加文件到队列」）。
    picker: Option<FilePicker>,
    /// 数据目录根（`<数据目录>/ui-layout.json` 所在目录；由 [`render`] 每帧下发）。
    ///
    /// 为 `None` 时（直接调用 [`render_table`] 的测试/预览路径）列宽只在 egui 临时数据里
    /// 保留，不落盘。
    data_root: Option<PathBuf>,
}

/// 队列页待确认的浏览器剪贴板复制反馈（单个 ticket 一次消费）。
#[derive(Debug, Clone, Default)]
struct QueuePendingCopy {
    /// 异步复制状态机（`Pending` 时无任何可见成功/失败提示）。
    feedback: crate::remote::browser::CopyFeedback,
    /// 成功/失败通知锚点（触发按钮/菜单项）。
    anchor: Option<egui::Rect>,
    /// 确认成功后的通知文本（如「已复制 2 个路径」）。
    success: String,
}

/// 框选（rubber band）状态：在表格空白区按下主键拖动，选中与框选矩形相交的任务行。
///
/// 与「行上拖动 = 排序」互斥：起点必须落在表格空白区（不在任何行高亮卡矩形内；
/// 高亮卡与表左右边缘之间的侧边 gutter 属于空白），
/// 见 [`band_selection`] 与 [`render_table`] 里的手势分流。
#[derive(Debug, Clone)]
pub struct BandSelect {
    /// 拖拽起点（屏幕坐标）。
    pub start: egui::Pos2,
    /// 当前框选矩形（屏幕坐标，起点到当前指针）。
    pub rect: egui::Rect,
    /// 框选开始前的选择（Ctrl/Shift 追加时保留；普通框选为空集）。
    pub base: HashSet<String>,
    /// 是否已超过启动阈值（未超过即纯单击：在空白区释放时走清选）。
    pub moved: bool,
}

impl BandSelect {
    /// 以起点开始框选；`base` 为追加基础（普通框选传空集）。
    #[must_use]
    pub fn new(start: egui::Pos2, base: HashSet<String>) -> Self {
        Self {
            start,
            rect: egui::Rect::from_min_max(start, start),
            base,
            moved: false,
        }
    }

    /// 更新到当前指针位置（保持起点不动），并按拖动距离判定是否进入框选。
    pub fn update(&mut self, pointer: egui::Pos2) {
        self.rect = egui::Rect::from_two_pos(self.start, pointer);
        if self.start.distance(pointer) > QUEUE_BAND_MIN_DRAG {
            self.moved = true;
        }
    }
}

impl Default for BandSelect {
    fn default() -> Self {
        Self::new(egui::Pos2::ZERO, HashSet::new())
    }
}

impl QueuePageState {
    /// 失效快照缓存（发送命令后立即刷新）。
    pub fn invalidate_snapshot(&mut self) {
        self.last_snapshot_at = None;
        self.cached_snapshot = None;
    }
}

fn page_state_id() -> egui::Id {
    egui::Id::unique(PAGE_STATE_KEY)
}

fn take_page_state(ctx: &egui::Context) -> QueuePageState {
    ctx.data_mut(|data| data.remove_temp::<QueuePageState>(page_state_id()))
        .unwrap_or_default()
}

fn put_page_state(ctx: &egui::Context, state: QueuePageState) {
    ctx.data_mut(|data| data.insert_temp(page_state_id(), state));
}

// ---------------------------------------------------------------------------
// 纯逻辑（可单测）：选择 / 排序 / 快捷键 / 格式化
// ---------------------------------------------------------------------------

/// 单击选择逻辑：普通单选、Ctrl 切换、Shift 范围（基于锚点）。
pub fn apply_selection_click(
    selection: &HashSet<String>,
    anchor: Option<&String>,
    ids: &[String],
    index: usize,
    ctrl: bool,
    shift: bool,
) -> (HashSet<String>, Option<String>) {
    let Some(clicked) = ids.get(index) else {
        return (selection.clone(), anchor.cloned());
    };
    if shift {
        let anchor_index = anchor
            .and_then(|anchor| ids.iter().position(|id| id == anchor))
            .unwrap_or(index);
        let (start, end) = if anchor_index <= index {
            (anchor_index, index)
        } else {
            (index, anchor_index)
        };
        let mut result: HashSet<String> = selection.clone();
        for id in &ids[start..=end] {
            result.insert(id.clone());
        }
        return (result, anchor.cloned());
    }
    if ctrl {
        let mut result = selection.clone();
        if !result.remove(clicked) {
            result.insert(clicked.clone());
        }
        return (result, Some(clicked.clone()));
    }
    let mut result = HashSet::new();
    result.insert(clicked.clone());
    (result, Some(clicked.clone()))
}

/// 3FUI「慢速点击重命名」的命中判定：仅当行在点击前已选中、指针命中任务名，
/// 且没有 Ctrl/Shift/Alt/Command 等修饰键时才进入内联编辑；带修饰键的点击
/// 必须走原生选择逻辑（追加/范围/切换），不能抢成重命名。
fn should_begin_inline_rename(
    was_selected: bool,
    name_clicked: bool,
    modifiers: egui::Modifiers,
) -> bool {
    was_selected && name_clicked && !modifiers.any()
}

/// 按队列顺序返回选中任务 id（未知 id 忽略）。
pub fn selected_ids(tasks: &[QueueTaskUi], selection: &HashSet<String>) -> Vec<String> {
    tasks
        .iter()
        .filter(|task| selection.contains(&task.id))
        .map(|task| task.id.clone())
        .collect()
}

// ---- / 纯逻辑：批量定位分类 / 回退确认 / 复制命令行格式 / 右键选择 ----

/// 定位模式（上游 `定位任务文件(仅定位输入)`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LocateMode {
    /// 定位输出：未开始任务不定位输出；其余输出存在→定位输出，否则回退输入。
    #[default]
    Outputs,
    /// 定位输入：直接收集存在的输入文件，不看输出与任务状态。
    Inputs,
}

impl LocateMode {
    /// 定位通知/确认模态标题（`定位输出` / `定位输入`）。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Outputs => "定位输出",
            Self::Inputs => "定位输入",
        }
    }
}

/// 批量定位分类结果（输出存在→定位输出；未开始任务不定位输出；否则回退输入；都缺只计数）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocateTargets {
    /// 可定位的输出文件（非未开始任务且输出存在）。
    pub outputs: Vec<String>,
    /// 回退/直接定位的输入文件（输出缺失或未开始时输入存在）。
    pub inputs: Vec<String>,
    /// 没有可定位文件的任务数（输出模式为输出与输入均缺失；输入模式为输入缺失）。
    pub missing: usize,
    /// 参与分类的任务数（同一输出被多个任务引用时仍按任务计数）。
    pub tasks: usize,
}

impl LocateTargets {
    /// 待定位路径（输出优先、输入其次；已按任务顺序去重）。
    #[must_use]
    pub fn paths(&self) -> Vec<PathBuf> {
        self.outputs
            .iter()
            .chain(self.inputs.iter())
            .map(PathBuf::from)
            .collect()
    }

    /// 参与分类的任务数（按任务计，不受路径去重影响）。
    #[must_use]
    pub fn task_count(&self) -> usize {
        self.tasks
    }

    /// 是否有可定位路径。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.outputs.is_empty() && self.inputs.is_empty()
    }
}

/// 回退确认提示（复用共享确认模态；`ConfirmDialog` 由调用方组装）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatePrompt {
    /// 正文。
    pub message: String,
    /// 确认按钮文字。
    pub confirm_text: String,
    /// 取消按钮文字。
    pub cancel_text: String,
}

/// 等待用户确认的输出模式回退定位（确认后才后台定位；模态关闭前保留）。
#[derive(Debug, Clone, PartialEq)]
pub struct LocateConfirm {
    /// 定位模式（等待确认的仅输出模式回退）。
    pub mode: LocateMode,
    /// 已分类结果（输出 + 回退输入 + 缺失）。
    pub targets: LocateTargets,
    /// 回退任务数（多选提示中的 K；按任务计数，不受输入路径去重影响）。
    pub fallback_count: usize,
    /// 提示文案与按钮。
    pub prompt: LocatePrompt,
    /// 触发工具条按钮/菜单项矩形（通知锚点）。
    pub anchor: Option<egui::Rect>,
    /// 单选任务是否未开始（决定单选提示文案；多选为 `false`）。
    pub single_pending: bool,
}

/// 定位请求的纯逻辑决策（分类 / 询问 / 后台定位）。
#[derive(Debug, Clone, PartialEq)]
enum LocatePlan {
    /// 不弹确认，直接给通知（无选中 / 无目标）。
    Notice {
        /// 通知等级。
        level: NotificationLevel,
        /// 通知文本。
        message: String,
    },
    /// 输出模式存在回退输入：先确认再定位。
    Confirm(LocateConfirm),
    /// 直接后台定位。
    Spawn(LocateTargets),
}

/// 单任务定位候选（分类与回退任务计数共用同一判断，避免两处条件漂移）。
enum LocateCandidate {
    /// 可定位输出路径。
    Output(String),
    /// 可定位/回退输入路径。
    Input(String),
    /// 没有可定位文件。
    Missing,
}

/// 按定位模式判定单个任务的候选；不做路径去重。
fn locate_candidate(
    snapshot: &QueueUiSnapshot,
    task: &QueueTaskUi,
    mode: LocateMode,
    exists: &impl Fn(&str) -> bool,
) -> LocateCandidate {
    let input = || {
        task_input_path(snapshot, &task.id)
            .filter(|path| !path.is_empty())
            .filter(|path| exists(path.as_str()))
    };
    if mode == LocateMode::Inputs {
        return match input() {
            Some(input) => LocateCandidate::Input(input),
            None => LocateCandidate::Missing,
        };
    }
    // 未开始任务即使磁盘上存在同名输出也不定位输出（走输入回退）。
    let output = if matches!(task.state, QueueTaskState::Pending) {
        None
    } else {
        task.output_path
            .as_deref()
            .filter(|path| !path.is_empty() && exists(path))
    };
    match output {
        Some(output) => LocateCandidate::Output(output.to_owned()),
        None => match input() {
            Some(input) => LocateCandidate::Input(input),
            None => LocateCandidate::Missing,
        },
    }
}

/// 多选批量定位分类：按任务顺序，非未开始任务输出存在→定位输出；否则输入存在→回退输入；
/// 两者都不存在→`missing` 只计数（`exists` 可注入，便于单测）。
///
/// - 输出模式：仅当任务不是未开始（`QueueTaskState::Pending`）且输出存在才收集输出；
///   未开始任务即使磁盘上存在同名输出也不定位输出，按输入回退/缺失处理；
/// - 输入模式：只看输入是否存在，`outputs` 恒空；
/// - 去重：按路径去重（`seen` 集合；输出优先、输入其次），`tasks`/`missing` 按任务计数。
#[must_use]
pub fn classify_locate_targets(
    snapshot: &QueueUiSnapshot,
    ids: &[String],
    mode: LocateMode,
    exists: impl Fn(&str) -> bool,
) -> LocateTargets {
    let mut targets = LocateTargets::default();
    let mut seen: HashSet<String> = HashSet::new();
    for id in ids {
        let Some(task) = task_by_id(snapshot, id) else {
            continue;
        };
        targets.tasks += 1;
        match locate_candidate(snapshot, task, mode, &exists) {
            LocateCandidate::Output(path) => {
                if seen.insert(path.clone()) {
                    targets.outputs.push(path);
                }
            }
            LocateCandidate::Input(path) => {
                if seen.insert(path.clone()) {
                    targets.inputs.push(path);
                }
            }
            LocateCandidate::Missing => targets.missing += 1,
        }
    }
    targets
}

/// Web 端「复制路径」：选中任务的输出（优先）与输入路径，按队列顺序去重。
///
/// 浏览器不能打开本机文件管理器；「复制路径」保留原生定位输入/输出的路径信息，
/// 不依赖本机文件存在性，也不要求路径在媒体根内（路径来自队列快照）。
#[must_use]
pub fn web_locate_copy_paths(snapshot: &QueueUiSnapshot, ids: &[String]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut paths: Vec<String> = Vec::new();
    for id in ids {
        let Some(task) = task_by_id(snapshot, id) else {
            continue;
        };
        if let Some(output) = task
            .output_path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            && seen.insert(output.to_owned())
        {
            paths.push(output.to_owned());
        }
        if let Some(input) = task_input_path(snapshot, id).filter(|path| !path.trim().is_empty())
            && seen.insert(input.clone())
        {
            paths.push(input);
        }
    }
    paths
}

/// Web 端可下载输出：仅非未开始任务的输出且位于媒体根内（`/api/v1/media?path=`）。
///
/// 与原生定位输出语义一致：未开始任务不定位输出（即使有同名输出路径）；输出不在
/// 任何媒体根内时不可下载（菜单项静默禁用，不附 Web 说明），用户仍可「复制路径」。
#[must_use]
pub fn web_locate_downloads(
    snapshot: &QueueUiSnapshot,
    ids: &[String],
    roots: &[PathBuf],
) -> Vec<crate::remote::browser::DownloadTarget> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut targets = Vec::new();
    for id in ids {
        let Some(task) = task_by_id(snapshot, id) else {
            continue;
        };
        if matches!(task.state, QueueTaskState::Pending) {
            continue;
        }
        let Some(output) = task
            .output_path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
        else {
            continue;
        };
        if !crate::file_picker::is_within_media_roots(roots, std::path::Path::new(output))
            || !seen.insert(output.to_owned())
        {
            continue;
        }
        targets.push(crate::remote::browser::media_download_target(output));
    }
    targets
}

/// 输出模式回退确认提示（纯逻辑）。
///
/// - `candidate_count`：选中候选任务数（决定单选/多选文案）；
/// - `fallback_count`：回退任务数（多选文案中的 K；按任务计数）；
/// - `missing`：缺失任务数（多选时追加一行说明）；
/// - `single_pending`：单选任务是否未开始（`Some(true)` 未开始 / `Some(false)` 非未开始）。
///
/// 不存在回退输入（`fallback_count == 0`）时返回 `None`，不弹确认（缺失随结果通知体现）。
#[must_use]
pub fn locate_fallback_prompt(
    candidate_count: usize,
    fallback_count: usize,
    missing: usize,
    single_pending: Option<bool>,
) -> Option<LocatePrompt> {
    if fallback_count == 0 {
        return None;
    }
    let cancel_text = "取消".to_owned();
    if candidate_count <= 1 {
        let (message, confirm_text) = if single_pending.unwrap_or(false) {
            (
                "该任务尚未开始，没有可定位的输出文件。是否改为定位输入文件？",
                "定位输入",
            )
        } else {
            ("未找到输出文件，是否改为定位输入文件？", "定位输入")
        };
        return Some(LocatePrompt {
            message: message.to_owned(),
            confirm_text: confirm_text.to_owned(),
            cancel_text,
        });
    }
    let mut message =
        format!("{fallback_count} 个任务没有可定位的输出文件。是否同时定位这些任务的输入文件？");
    if missing > 0 {
        message.push_str(&format!("\n另有 {missing} 个任务没有可定位的文件。"));
    }
    Some(LocatePrompt {
        message,
        confirm_text: "一并定位".to_owned(),
        cancel_text,
    })
}

/// 无目标时的信息提示文案（输入 / 输出模式）。
#[must_use]
pub fn locate_empty_message(mode: LocateMode) -> &'static str {
    match mode {
        LocateMode::Inputs => "未找到可定位的输入文件",
        LocateMode::Outputs => "没有可定位的输出文件，输入文件也不存在",
    }
}

/// 定位请求的纯逻辑决策：无选中/无目标→提示；输出模式有回退输入→确认；其余→后台定位。
fn plan_locate(
    snapshot: &QueueUiSnapshot,
    ids: &[String],
    mode: LocateMode,
    exists: impl Fn(&str) -> bool,
) -> LocatePlan {
    if ids.is_empty() {
        return LocatePlan::Notice {
            level: NotificationLevel::Info,
            message: "请先选择任务".to_owned(),
        };
    }
    let targets = classify_locate_targets(snapshot, ids, mode, &exists);
    if targets.is_empty() {
        return LocatePlan::Notice {
            level: NotificationLevel::Info,
            message: locate_empty_message(mode).to_owned(),
        };
    }
    if mode == LocateMode::Outputs {
        // 确认文案的 K 按「回退任务数」统计（多个任务共用同一输入时仍各自计数）；
        // 实际定位路径仍按路径去重（`targets.inputs`）。
        let fallback_count = ids
            .iter()
            .filter_map(|id| task_by_id(snapshot, id))
            .filter(|task| {
                matches!(
                    locate_candidate(snapshot, task, mode, &exists),
                    LocateCandidate::Input(_)
                )
            })
            .count();
        if fallback_count > 0 {
            let single_pending = if targets.tasks == 1 {
                ids.iter()
                    .find_map(|id| task_by_id(snapshot, id))
                    .map(|task| task.state == QueueTaskState::Pending)
            } else {
                None
            };
            if let Some(prompt) = locate_fallback_prompt(
                targets.tasks,
                fallback_count,
                targets.missing,
                single_pending,
            ) {
                return LocatePlan::Confirm(LocateConfirm {
                    mode,
                    targets,
                    fallback_count,
                    prompt,
                    anchor: None,
                    single_pending: single_pending.unwrap_or(false),
                });
            }
        }
    }
    LocatePlan::Spawn(targets)
}

/// 复制命令行文本：非空行按任务顺序以**单换行** `\n` 连接。
#[must_use]
pub fn copy_commands_text(lines: &[String]) -> Option<String> {
    let lines: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n"))
}

/// 复制命令行提示（带条数）。
#[must_use]
pub fn copy_commands_notice(count: usize) -> String {
    format!("已复制 {count} 个任务命令行")
}

/// 右键行先选中：右键未选中行时只选中该行；已选中则保留多选。
#[must_use]
pub fn selection_for_context_click(selected: &HashSet<String>, task_id: &str) -> HashSet<String> {
    if selected.contains(task_id) {
        selected.clone()
    } else {
        HashSet::from([task_id.to_owned()])
    }
}

/// 批量定位结果 → 通知文本（含成功/回退/缺失/失败明细；按定位模式区分缺失措辞）。
#[must_use]
pub fn locate_notice_text(
    targets: &LocateTargets,
    outcome: &RevealOutcome,
    mode: LocateMode,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !outcome.selected.is_empty() {
        parts.push(format!("已定位 {} 个文件", outcome.selected.len()));
    }
    if !outcome.opened_dirs.is_empty() {
        parts.push(format!("已打开 {} 个目录", outcome.opened_dirs.len()));
    }
    match mode {
        LocateMode::Outputs => {
            if !targets.inputs.is_empty() {
                parts.push(format!("{} 个任务回退定位输入文件", targets.inputs.len()));
            }
            if targets.missing > 0 {
                parts.push(format!("{} 个任务输出与输入均缺失", targets.missing));
            }
        }
        LocateMode::Inputs => {
            if targets.missing > 0 {
                parts.push(format!(
                    "另有 {} 个任务没有可定位的输入文件",
                    targets.missing
                ));
            }
        }
    }
    if !outcome.failures.is_empty() {
        let details: Vec<String> = outcome
            .failures
            .iter()
            .take(3)
            .map(|failure| format!("{}（{}）", failure.path.display(), failure.error))
            .collect();
        let suffix = if outcome.failures.len() > 3 {
            " 等"
        } else {
            ""
        };
        parts.push(format!(
            "失败 {} 个：{}{}",
            outcome.failures.len(),
            details.join("；"),
            suffix
        ));
    }
    if parts.is_empty() {
        "没有可定位的文件".to_owned()
    } else {
        parts.join("；")
    }
}

/// 批量定位通知等级：有失败或缺失→Warning；全部成功→Success。
#[must_use]
pub fn locate_notice_level(targets: &LocateTargets, outcome: &RevealOutcome) -> NotificationLevel {
    if !outcome.failures.is_empty() || targets.missing > 0 {
        NotificationLevel::Warning
    } else {
        NotificationLevel::Success
    }
}

/// 清理选择中已不存在的任务 id；返回是否有变化。
pub fn prune_selection(selection: &mut HashSet<String>, tasks: &[QueueTaskUi]) -> bool {
    let valid: HashSet<&str> = tasks.iter().map(|task| task.id.as_str()).collect();
    let before = selection.len();
    selection.retain(|id| valid.contains(id.as_str()));
    before != selection.len()
}

/// 快捷键（Enter=开始 / Space=暂停恢复 / Delete=移除）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueShortcut {
    /// Enter：开始选中任务。
    Enter,
    /// Space：暂停/恢复选中任务。
    Space,
    /// Delete：移除选中任务。
    Delete,
}

/// 快捷键 → 命令（按任务能力过滤；无可执行任务时返回 `None`）。
pub fn shortcut_command(
    shortcut: QueueShortcut,
    selected: &HashSet<String>,
    tasks: &[QueueTaskUi],
) -> Option<QueueUiCommand> {
    let filter = |predicate: fn(&QueueTaskUi) -> bool| -> Vec<String> {
        tasks
            .iter()
            .filter(|task| selected.contains(&task.id) && predicate(task))
            .map(|task| task.id.clone())
            .collect()
    };
    match shortcut {
        QueueShortcut::Enter => {
            let start = filter(|task| task.can_start);
            (!start.is_empty()).then_some(QueueUiCommand::Start(start))
        }
        QueueShortcut::Space => {
            let pause = filter(|task| task.can_pause);
            if !pause.is_empty() {
                return Some(QueueUiCommand::Pause(pause));
            }
            let resume = filter(|task| task.can_resume);
            (!resume.is_empty()).then_some(QueueUiCommand::Resume(resume))
        }
        QueueShortcut::Delete => {
            let remove = filter(|task| task.can_remove);
            (!remove.is_empty()).then_some(QueueUiCommand::Remove(remove))
        }
    }
}

/// 拖动排序目标校验：源/目标任务都允许排序且不是同一位置。
pub fn can_reorder(tasks: &[QueueTaskUi], from: usize, to: usize) -> bool {
    if from == to || from >= tasks.len() || to >= tasks.len() {
        return false;
    }
    tasks[from].can_sort && tasks[to].can_sort
}

/// 3FUI `重新排序` 前置校验：必须完整顺序，且不可排序任务（运行中/暂停/执行中）位置不变。
pub fn reorder_preserves_locked_positions(tasks: &[QueueTaskUi], order: &[String]) -> bool {
    if order.len() != tasks.len() {
        return false;
    }
    let mut seen = HashSet::with_capacity(order.len());
    if order.iter().any(|id| !seen.insert(id.as_str())) {
        return false;
    }
    if order
        .iter()
        .any(|id| !tasks.iter().any(|task| &task.id == id))
    {
        return false;
    }
    tasks
        .iter()
        .zip(order)
        .all(|(task, id)| task.can_sort || &task.id == id)
}

/// 拖动排序：算完整顺序；若运行中任务位置会变化返回 `None`（3FUI 提示「运行中的任务不能排序」）。
pub fn dragged_order(tasks: &[QueueTaskUi], id: &str, to_index: usize) -> Option<Vec<String>> {
    let mut ids: Vec<String> = tasks.iter().map(|task| task.id.clone()).collect();
    let from = ids.iter().position(|existing| existing == id)?;
    if from == to_index {
        return None;
    }
    if !tasks[from].can_sort {
        return None;
    }
    let moved = ids.remove(from);
    let target = to_index.min(ids.len());
    ids.insert(target, moved);
    reorder_preserves_locked_positions(tasks, &ids).then_some(ids)
}

/// 3FUI `移动任务` 的集合式上移/下移：选中任务整体移动，跳过未选中的邻居；
/// 若任一选中任务不可排序则整体不动（返回 `None`）。
pub fn move_selection(
    tasks: &[QueueTaskUi],
    selected: &HashSet<String>,
    direction: isize,
) -> Option<Vec<String>> {
    if selected.is_empty() || direction == 0 {
        return None;
    }
    if tasks
        .iter()
        .any(|task| selected.contains(&task.id) && !task.can_sort)
    {
        return None;
    }
    let original: Vec<String> = tasks.iter().map(|task| task.id.clone()).collect();
    // （id, 是否可排序） —— 3FUI 逐个相邻交换，仅当邻居可排序时交换。
    let mut items: Vec<(String, bool)> = tasks
        .iter()
        .map(|task| (task.id.clone(), task.can_sort))
        .collect();
    if direction < 0 {
        for index in 1..items.len() {
            let current_selected = selected.contains(&items[index].0);
            let previous_selected = selected.contains(&items[index - 1].0);
            if current_selected && !previous_selected && items[index - 1].1 {
                items.swap(index - 1, index);
            }
        }
    } else {
        for index in (0..items.len().saturating_sub(1)).rev() {
            let current_selected = selected.contains(&items[index].0);
            let next_selected = selected.contains(&items[index + 1].0);
            if current_selected && !next_selected && items[index + 1].1 {
                items.swap(index, index + 1);
            }
        }
    }
    let reordered: Vec<String> = items.into_iter().map(|(id, _)| id).collect();
    (reordered != original).then_some(reordered)
}

/// 断开任务底部提示（3FUI `编码队列展示策略_v6.vb:153` 逐字）。
pub const DISCONNECTED_HINT: &str = "任务还在运行，请耐心等待完成，系统不允许重连进程";

/// 进度文本（3FUI `进度.进度文本`）：完成 `100%`、未处理为空、停止保留最后进度文本；
/// 断开任务进度清空（`编码队列展示策略_v6.vb:26`）。
pub fn format_progress_text(task: &QueueTaskUi, progress_text: &str) -> String {
    if task.disconnected {
        return String::new();
    }
    match task.state {
        QueueTaskState::Completed => "100%".to_owned(),
        QueueTaskState::Pending => String::new(),
        _ => progress_text.to_owned(),
    }
}

/// 效率列：断开任务清空（`编码队列展示策略_v6.vb:25`）。
pub fn format_speed_text(task: &QueueTaskUi) -> String {
    if task.disconnected {
        String::new()
    } else {
        task.speed_text.trim().to_owned()
    }
}

/// 比特率列：断开任务清空（`编码队列展示策略_v6.vb:30`）。
pub fn format_bitrate_text(task: &QueueTaskUi) -> String {
    if task.disconnected {
        String::new()
    } else {
        task.bitrate_text.trim().to_owned()
    }
}

/// 质量列（3FUI 展示策略：完成/停止/错误清空质量；断开任务清空）。
pub fn format_quality_text(task: &QueueTaskUi) -> String {
    if task.disconnected {
        return String::new();
    }
    match task.state {
        QueueTaskState::Completed | QueueTaskState::Stopped | QueueTaskState::Error => {
            String::new()
        }
        _ => task.quality_text.clone(),
    }
}

/// 大小/预估文本组合（3FUI `输出大小文本`：`已输出 - 预估`；都为空显示空）。
///
/// 断开任务按 3FUI `:28` 显示 `{恢复输出大小KB} 断开`（大小未知时只显示「断开」）。
pub fn format_size_estimate(task: &QueueTaskUi) -> String {
    if task.disconnected {
        let recovered = task.output_size_text.trim();
        return if recovered.is_empty() {
            "断开".to_owned()
        } else {
            format!("{recovered} 断开")
        };
    }
    let output = task.output_size_text.trim();
    let estimate = task.estimate_size_text.trim();
    match (output.is_empty(), estimate.is_empty()) {
        (true, true) => String::new(),
        (false, true) => output.to_owned(),
        (true, false) => estimate.to_owned(),
        (false, false) => format!("{output} - {estimate}"),
    }
}

/// 剩余/已用文本（3FUI `默认时间文本`：运行中 `ETA - 已用`；否则只显示已用/耗时）。
///
/// 断开任务按 3FUI `:31` 显示 `{已保存耗时 mm:ss} 断开`。
pub fn format_remaining_elapsed(task: &QueueTaskUi) -> String {
    if task.disconnected {
        let elapsed = task.elapsed_text.trim();
        return if elapsed.is_empty() {
            "00:00 断开".to_owned()
        } else {
            format!("{elapsed} 断开")
        };
    }
    let remaining = task.remaining_text.trim();
    let elapsed = task.elapsed_text.trim();
    match (remaining.is_empty(), elapsed.is_empty()) {
        (true, true) => String::new(),
        (false, true) => remaining.to_owned(),
        (true, false) => elapsed.to_owned(),
        (false, false) => format!("{remaining} - {elapsed}"),
    }
}

/// 行高（卡片主行下方有原始日志底行时增高；仅运行/暂停/错误显示）。
pub fn row_height(theme: &Theme, task: &QueueTaskUi, show_latest_log: bool) -> f32 {
    let shows_bottom = show_latest_log
        && task.latest_log.is_some()
        && matches!(
            task.state,
            QueueTaskState::Running | QueueTaskState::Paused | QueueTaskState::Error
        );
    if shows_bottom {
        theme.table_row_height + theme.font_small + 8.0
    } else {
        theme.table_row_height
    }
}

/// 行内「主行带」高度 = 没有底部日志行时的整行高度（`theme.table_row_height`）。
///
/// 所有列的主行文字（名称首行、状态、进度等）都在这条带内垂直居中；名称列的
/// 底部日志行按名称文字底边定位、不参与带内居中，[`row_height`] 为它新增的
/// 底部空间正好容纳这一行。这样有无日志行时各列第一行文字的垂直位置完全一致，
/// 日志行也不会把其它列文字顶偏。
fn main_line_band_height(theme: &Theme) -> f32 {
    theme.table_row_height
}

/// 单元格「主行带」矩形：顶部对齐、高 [`main_line_band_height`]、宽 = 单元格内容宽。
fn main_line_band_rect(theme: &Theme, ui: &egui::Ui) -> egui::Rect {
    let content = cell_content_rect(ui.max_rect());
    egui::Rect::from_min_size(
        content.left_top(),
        egui::vec2(content.width(), main_line_band_height(theme)),
    )
}

/// 在单元格「主行带」内渲染主行内容（带内左到右 + 垂直居中，与 `cell_layout` 一致）。
///
/// 用显式 `max_rect` 的 scope 而不是 `ui.vertical`/`allocate_ui`：后者在横向居中
/// 布局里会被当成块整体居中/顶端排布，导致名称首行与其它列文字错位。
fn cell_main_line<R>(
    theme: &Theme,
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(main_line_band_rect(theme, ui))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        add_contents,
    )
    .inner
}

/// 底行原始日志的命中区（仅在整行宽度放不下、文字被省略时显示完整文本 tooltip）。
#[derive(Debug, Clone)]
struct BottomLineHit {
    rect: egui::Rect,
    full_text: String,
    elided: bool,
}

/// 底行矩形：卡片内、名称主行下方，从卡片左内边距横跨整行到卡片右内边距。
fn task_bottom_line_rect(theme: &Theme, card_rect: egui::Rect, top: f32) -> egui::Rect {
    let content = cell_content_rect(card_rect);
    egui::Rect::from_min_size(
        egui::pos2(content.left(), top),
        egui::vec2(content.width().max(0.0), theme.font_small + 4.0),
    )
}

/// 任务卡片底部整行：按设置显示最新原始日志（关闭或断开时隐藏）。
///
/// `top` 是日志行顶边（由名称文字底边 + 1pt 得到，见名称列）：底行不参与主行带的
/// 垂直居中，不抬高名称首行、也不改变其它列。egui_extras 会把名称单元格的 painter
/// 裁剪到第一列，这里取表格所在图层并显式裁剪到「卡片 ∩ 表体可见区」，让底行从卡片
/// 左正文内边距起跨过全部 8 列；文字单行布局，只有超过整行可用宽度才尾部省略。
///
/// 断开任务的逐字提示由 [`render_disconnected_hint`] 全宽横条渲染，因此断开行这里
/// 不显示最新日志/提示，避免重复。
fn render_task_bottom_line(
    ui: &egui::Ui,
    theme: &Theme,
    task: &QueueTaskUi,
    top: f32,
    card_rect: egui::Rect,
    body_viewport: egui::Rect,
    show_latest_log: bool,
) -> Option<BottomLineHit> {
    if task.disconnected || !show_latest_log {
        return None;
    }
    let latest = task.latest_log.as_deref()?;
    let rect = task_bottom_line_rect(theme, card_rect, top);
    let clip = body_viewport.intersect(card_rect);
    if rect.width() <= 0.0 || !clip.is_positive() {
        return None;
    }
    let color = if task.log_is_error {
        theme.error
    } else {
        theme.text_secondary
    };
    let text = egui::WidgetText::from(
        egui::RichText::new(latest)
            .size(theme.font_small)
            .color(color),
    );
    let galley = text.into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        rect.width(),
        egui::TextStyle::Small,
    );
    let elided = galley.elided;
    let pos = egui::pos2(rect.left(), rect.center().y - galley.size().y * 0.5);
    ui.ctx()
        .layer_painter(ui.layer_id())
        .with_clip_rect(clip)
        .galley(pos, galley, color);
    Some(BottomLineHit {
        rect,
        full_text: latest.to_owned(),
        elided,
    })
}

/// 断开任务固定提示：跨整行全宽横条（逐字 3FUI `编码队列展示策略_v6.vb:150-153`）。
///
/// 放在表格下方而不是名称单元格内：名称列仅 260pt，25 个全角字会被截断；横条按
/// 可用宽度自动换行，窄窗(420px)也完整显示，且不受「编码队列显示最新日志」设置影响。
fn render_disconnected_hint(ui: &mut egui::Ui, theme: &Theme) {
    let warning = theme.warning;
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(
            warning.r(),
            warning.g(),
            warning.b(),
            36,
        ))
        .stroke(egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(warning.r(), warning.g(), warning.b(), 90),
        ))
        .corner_radius(egui::CornerRadius::same(theme.radius_md))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0));
            widgets::wrapped_label(ui, DISCONNECTED_HINT, warning, theme.font_body);
        });
}

/// 大小列颜色：实际超输入红、预估超输入黄，否则整行状态色。
pub fn size_color(
    theme: Theme,
    task: &QueueTaskUi,
    row_color: egui::Color32,
    estimate_over_input: bool,
) -> egui::Color32 {
    if task.size_over_input {
        theme.error
    } else if estimate_over_input {
        theme.warning
    } else {
        row_color
    }
}

/// 由 `AppState.queue` 占位数据构造快照（bridge 未接线时使用）。
pub fn snapshot_from_app_state(state: &AppState) -> QueueUiSnapshot {
    let mut tasks = Vec::with_capacity(state.queue.len());
    for (index, summary) in state.queue.iter().enumerate() {
        let (queue_state, can_start, can_pause, can_resume, can_stop) = match summary.state {
            TaskSummaryState::Pending => (QueueTaskState::Pending, true, false, false, false),
            TaskSummaryState::Running => (QueueTaskState::Running, false, true, false, true),
            TaskSummaryState::Paused => (QueueTaskState::Paused, false, false, true, true),
            TaskSummaryState::Completed => (QueueTaskState::Completed, false, false, false, false),
            TaskSummaryState::Stopped => (QueueTaskState::Stopped, false, false, false, false),
            TaskSummaryState::Error => (QueueTaskState::Error, false, false, false, true),
        };
        tasks.push(QueueTaskUi {
            id: format!("legacy-{index}"),
            name: summary.name.clone(),
            state: queue_state,
            disconnected: false,
            progress: summary.progress,
            speed_text: summary.speed.clone(),
            output_size_text: summary.output_size.clone(),
            estimate_size_text: summary.estimated_size.clone(),
            size_over_input: false,
            quality_text: summary.quality.clone(),
            bitrate_text: summary.bitrate.clone(),
            remaining_text: summary.remaining.clone(),
            elapsed_text: String::new(),
            latest_log: summary.latest_log.clone(),
            log_is_error: queue_state == QueueTaskState::Error,
            auto_start: queue_state == QueueTaskState::Pending,
            can_start,
            can_pause,
            can_resume,
            can_stop,
            can_remove: !queue_state.is_active(),
            can_reset: queue_state.is_finished(),
            can_sort: !queue_state.is_active(),
            output_path: None,
            command_line: String::new(),
            parameter_overview: OverviewDocument::default(),
            failure: None,
        });
    }
    let stats = QueueStats::from_tasks(&tasks);
    QueueUiSnapshot {
        tasks,
        stats,
        log: None,
        logs: HashMap::new(),
        input_paths: std::collections::HashMap::new(),
        presets: std::collections::HashMap::new(),
        progress_texts: std::collections::HashMap::new(),
        current_stages: std::collections::HashMap::new(),
        estimate_size_over_input: HashSet::new(),
    }
}

// ---------------------------------------------------------------------------
// 渲染
// ---------------------------------------------------------------------------

/// 待处理动作（表格/工具条/快捷键收集，渲染结束后统一执行，避免借用冲突）。
#[derive(Default)]
struct Pending {
    commands: Vec<QueueUiCommand>,
    copy_text: Option<String>,
    /// 「复制命令行」触发按钮矩形（ExFloatingTip 锚点）。
    copy_anchor: Option<egui::Rect>,
    /// 本帧复制的命令行条数（提示「已复制 N 个任务命令行」）。
    copy_count: Option<usize>,
    /// 待批量定位的任务 id（工具条/右键；多选）。
    locate_ids: Option<Vec<String>>,
    /// 定位模式（右键「定位输入」为 Inputs；工具条「定位」/「定位输出」为 Outputs）。
    locate_mode: LocateMode,
    /// 「定位」触发控件矩形（ExFloatingTip 锚点：工具条按钮/右键菜单项）。
    locate_anchor: Option<egui::Rect>,
    open_log: Option<String>,
    open_params: Option<String>,
    open_path: Option<String>,
    /// Web 定位：复制路径（输出优先 + 输入，按任务顺序去重）。
    web_locate_copy_paths: Option<Vec<String>>,
    /// Web 定位：可下载输出（媒体根内、非未开始任务）。
    web_locate_downloads: Option<Vec<crate::remote::browser::DownloadTarget>>,
    prompt: Option<String>,
}

impl Pending {
    fn command(&mut self, command: QueueUiCommand) {
        self.commands.push(command);
    }
}

/// 任务能力谓词（工具条按钮过滤）。
type TaskPredicate = fn(&QueueTaskUi) -> bool;

/// 队列页刷新间隔（3FUI `编码队列刷新速度` 5 档，默认 1000ms）。
fn snapshot_interval(settings: &ffmpegfreeui_rs_core::settings::Settings) -> Duration {
    let value = settings.queue.refresh_interval_ms;
    let value =
        if ffmpegfreeui_rs_core::settings::QUEUE_REFRESH_INTERVAL_OPTIONS_MS.contains(&value) {
            value
        } else {
            ffmpegfreeui_rs_core::settings::QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2]
        };
    Duration::from_millis(value)
}

/// 编码队列页入口（由 `pages::render_page` 调用）。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) {
    // 事件丢失兜底——超时解除队列来源 pending，避免添加/拖入永久禁用。
    state.expire_batch_add_pending();
    let ctx = ui.ctx().clone();
    let theme = theme::current(&ctx);
    let mut page = take_page_state(&ctx);
    // 登出/401 会话清理后（桥清空订阅/缓存）：重置日志窗加载标记与缓存行，
    // 使重登后已打开的日志 Tab 重新发起 POST 订阅并收到日志。
    sync_log_session(&mut page, queue_log::session_generation());
    // 列宽落盘位置：与窗口几何共用 `<数据目录>/ui-layout.json`（见 crate::ui_layout）。
    page.data_root = Some(state.data.root.clone());
    let interval = snapshot_interval(&state.settings);
    let snapshot = obtain_snapshot(&mut page, state, interval);
    // 错误弹窗「查看日志」：选中失败任务并打开日志窗口；任务已被移除时由
    // `sync_log_selection` 按既有「任务已移除」语义清理。
    if let Some(task_id) = crate::events::take_open_task_log() {
        page.selected = HashSet::from([task_id.clone()]);
        page.log_view.open_task(task_id);
        page.log_synced_selection = None;
    }
    prune_selection(&mut page.selected, &snapshot.tasks);
    sync_web_detail_requests(&mut page, &snapshot);
    sync_pending_params_to_panel(&mut page, &snapshot, state);
    let show_latest_log = state.settings.queue.show_latest_log;

    let mut pending = Pending::default();
    egui::Frame::NONE
        .inner_margin(egui::Margin::same(0))
        .show(ui, |ui| {
            // 3FUI `Panel1`：高 55(Dock Top)，内部按钮 35 高、上下各 10 内边距。
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(10, 10))
                .show(ui, |ui| {
                    ui.set_min_height(35.0);
                    ui.spacing_mut().interact_size.y = 35.0;
                    render_toolbar(ui, &theme, &snapshot, &mut page, &mut pending, state);
                });
            if !bridge_installed() {
                render_engine_banner(ui, theme);
            }
            render_table(
                ui,
                &theme,
                &snapshot,
                &mut page,
                &mut pending,
                show_latest_log,
            );
            // 记录队列表格矩形，供批量添加结果提示锚定（共享通知）。
            state.queue_list_anchor = page.table_rect;
            if snapshot.tasks.iter().any(|task| task.disconnected) {
                ui.add_space(4.0);
                render_disconnected_hint(ui, &theme);
            }
            // 定位回退确认模态打开期间阻断键盘快捷键/拖放，避免与模态并发触发。
            if page.locate_confirm.is_none() {
                handle_shortcuts(&ctx, &snapshot, &mut page, &mut pending);
                handle_dropped_files(&ctx, &mut page, state);
            }
        });

    poll_locate_completion(&mut page);
    apply_pending(state, &ctx, &mut page, pending, &snapshot, cmd_tx);
    poll_pending_copy_feedback(state, &mut page);
    sync_log_selection(&mut page, &snapshot);
    render_windows(&ctx, &theme, &snapshot, &mut page, state);
    render_locate_confirm(state, &ctx, &mut page, cmd_tx);
    poll_queue_picker(&mut page, &ctx, &theme, state);
    put_page_state(&ctx, page);

    // 3FUI 队列页按设置刷新速度定时刷新；有运行任务时保持该节奏。
    ctx.request_repaint_after(interval);
}

/// 同步日志窗会话状态：会话代次变化时清每 Tab 加载标记/缓存行并丢弃节流快照，
/// 让重登后的队列页从桥重新取快照、对仍打开的日志 Tab 重新订阅。
fn sync_log_session(page: &mut QueuePageState, generation: u64) {
    if page.log_session_generation == generation {
        return;
    }
    page.log_session_generation = generation;
    page.log_view.reset_for_session();
    page.log_synced_selection = None;
    // 登出/401 重登后清 Web 任务详情预取记录与延迟动作：任务 id 相同也会被重新
    // 预取；挂起的「任务参数覆盖到参数面板」不得在重登后套用到旧/新同 id 任务。
    page.detail_requested.clear();
    page.pending_params_to_panel = None;
    page.pending_copies.clear();
    page.invalidate_snapshot();
}

/// Web 选中任务时按需请求 `GET /tasks/{id}` 回填参数总览/命令行/预设
/// （供右键「查看任务参数」「将任务参数覆盖到参数面板」与「应用预设」计数使用）。
///
/// 每个任务只请求一次（失败不逐帧重试；打开查看参数窗口仍可重新请求）；任务被移除或
/// 会话代次变化后清理记录。原生的 `QueueTaskUi` 已携带这些字段，不做额外请求。
fn sync_web_detail_requests(page: &mut QueuePageState, snapshot: &QueueUiSnapshot) {
    #[cfg(target_arch = "wasm32")]
    {
        page.detail_requested
            .retain(|id| snapshot.tasks.iter().any(|task| task.id == *id));
        let selected = selected_ids(&snapshot.tasks, &page.selected);
        let mut requested = false;
        for id in selected {
            if page.detail_requested.contains(&id) {
                continue;
            }
            let Some(task) = task_by_id(snapshot, &id) else {
                continue;
            };
            if !task_needs_detail(task) {
                continue;
            }
            let Some(bridge_handle) = bridge() else {
                break;
            };
            bridge_handle.request_task_detail(&id);
            page.detail_requested.insert(id);
            requested = true;
        }
        if requested {
            page.invalidate_snapshot();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (page, snapshot);
}

/// 「将任务参数覆盖到参数面板」：任务详情已回填预设时立即应用（原生行为不变）；
/// Web 尚无详情时由 [`sync_pending_params_to_panel`] 在 `GET /tasks/{id}` 回来后应用。
fn apply_task_preset_to_panel(snapshot: &QueueUiSnapshot, state: &mut AppState, id: &str) -> bool {
    let Some(preset_json) = snapshot.presets.get(id) else {
        return false;
    };
    let Ok(preset) = serde_json::from_str::<ffmpegfreeui_rs_core::preset::PresetV6>(preset_json)
    else {
        return false;
    };
    state.preset = preset;
    state.selected_preset_name = None;
    state.preset_modified = true;
    true
}

/// Web：等待任务详情回填后执行「将任务参数覆盖到参数面板」；任务被移除时放弃。
fn sync_pending_params_to_panel(
    page: &mut QueuePageState,
    snapshot: &QueueUiSnapshot,
    state: &mut AppState,
) {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(id) = page.pending_params_to_panel.clone() else {
            return;
        };
        if task_by_id(snapshot, &id).is_none() {
            page.pending_params_to_panel = None;
            return;
        }
        if apply_task_preset_to_panel(snapshot, state, &id) {
            page.pending_params_to_panel = None;
            return;
        }
        if task_by_id(snapshot, &id).is_some_and(|task| !task_needs_detail(task)) {
            // 详情已回填但没有预设（命令行任务）：不再等待该动作。
            page.pending_params_to_panel = None;
            return;
        }
        if !page.detail_requested.contains(&id)
            && let Some(bridge_handle) = bridge()
        {
            bridge_handle.request_task_detail(&id);
            page.detail_requested.insert(id);
            page.invalidate_snapshot();
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (page, snapshot, state);
}

/// 任务是否尚无参数详情（`GET /tasks/{id}` 尚未回填总览/回退文本）。
fn task_needs_detail(task: &QueueTaskUi) -> bool {
    task.parameter_overview.lines().is_empty() && task.parameter_overview.fallback.is_empty()
}

/// 获取快照（按设置间隔节流；读取共享 `Arc<QueueUiSnapshot>`，间隔内复用）。
///
/// 未接线时用 AppState 占位数据（同样缓存为 `Arc`，间隔内不重建）。
fn obtain_snapshot(
    page: &mut QueuePageState,
    state: &AppState,
    interval: Duration,
) -> Arc<QueueUiSnapshot> {
    obtain_snapshot_with(page, state, interval, Instant::now(), &bridge)
}

/// 可注入时钟/桥获取器的快照读取实现（供 `obtain_snapshot` 与单测使用）。
fn obtain_snapshot_with(
    page: &mut QueuePageState,
    state: &AppState,
    interval: Duration,
    now: Instant,
    bridge_provider: &dyn Fn() -> Option<Arc<dyn QueueBridge>>,
) -> Arc<QueueUiSnapshot> {
    #[cfg(target_arch = "wasm32")]
    let _ = state;
    let due = page
        .last_snapshot_at
        .is_none_or(|at| now.saturating_duration_since(at) >= interval);
    if due {
        let snapshot = match bridge_provider() {
            Some(bridge) => bridge.snapshot_shared(),
            None => {
                // Web 端不得回退到本地 `AppState.queue` 占位数据（队列引擎在服务端）；
                // 桥未安装时由页面顶部的适配器缺失提示说明原因。
                #[cfg(target_arch = "wasm32")]
                {
                    Arc::new(QueueUiSnapshot::default())
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    Arc::new(snapshot_from_app_state(state))
                }
            }
        };
        page.last_snapshot_at = Some(now);
        page.cached_snapshot = Some(snapshot);
    }
    page.cached_snapshot.clone().unwrap_or_else(|| {
        #[cfg(target_arch = "wasm32")]
        {
            Arc::new(QueueUiSnapshot::default())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Arc::new(snapshot_from_app_state(state))
        }
    })
}

/// 3FUI 任务日志窗口 `同步选择`（多 Tab 适配）：
/// - 队列中已被移除的任务：关闭对应 Tab（发送 `CloseLogTask`）；最后一个 Tab 移除后
///   保留窗口并显示「任务已移除」空态（与旧单窗口行为一致）；
/// - 单选任务变化时新增/激活 Tab（同一任务只激活），并发送 `RequestLog`；
/// - 多选/未选择时保留已打开 Tab（多 Tab 场景下不再用空态覆盖已打开日志）；
///   仅在窗口没有任何 Tab 时显示原来的空态文案。
fn sync_log_selection(page: &mut QueuePageState, snapshot: &QueueUiSnapshot) {
    let snapshot_loaded = bridge().is_none_or(|bridge_handle| bridge_handle.is_loaded());
    sync_log_selection_with_loaded(page, snapshot, snapshot_loaded);
}

/// 可注入「快照是否已加载」的选择同步实现（供 `sync_log_selection` 与单测使用）。
fn sync_log_selection_with_loaded(
    page: &mut QueuePageState,
    snapshot: &QueueUiSnapshot,
    snapshot_loaded: bool,
) {
    if !page.log_view.open {
        page.log_synced_selection = None;
        return;
    }
    // 1) 任务被移除：关闭其 Tab，避免继续请求已不存在任务的日志。
    // Web 登录/401 后快照异步加载：未加载完成前的空快照不是「任务已移除」，
    // 不得据此关闭已打开日志 Tab（否则重登后无法重新订阅）。
    let removed: Vec<String> = if snapshot_loaded {
        page.log_view
            .tabs()
            .iter()
            .map(|tab| tab.task_id().to_owned())
            .filter(|task_id| !snapshot.tasks.iter().any(|task| task.id == *task_id))
            .collect()
    } else {
        Vec::new()
    };
    if !removed.is_empty() {
        for task_id in &removed {
            page.log_view.close_tab(task_id);
            let _ = send_command(QueueUiCommand::CloseLogTask(task_id.clone()));
        }
        page.invalidate_snapshot();
        page.log_synced_selection = None;
        if page.log_view.tab_count() == 0 {
            // 3FUI `队列已变化`：当前任务被移除后显示「任务已移除」空状态。
            page.log_view.show_notice("任务已移除");
            let _ = send_command(QueueUiCommand::CloseLog);
        }
        return;
    }

    let selected = selected_ids(&snapshot.tasks, &page.selected);
    match selected.as_slice() {
        [id] => {
            // 只在「选择变化」时新增/激活 Tab：用户关闭当前 Tab 后同一选择不再被自动重开。
            if page.log_synced_selection.as_deref() != Some(id.as_str()) {
                page.log_view.open_task(id.clone());
                // 已订阅/加载的日志不重复发送 RequestLog：服务端每任务只有一个订阅，
                // Web 桥按引用计数退订，重复请求会抬高计数导致关闭 Tab 后仍保留订阅。
                let needs_request = !snapshot.logs.contains_key(id);
                if needs_request && send_command(QueueUiCommand::RequestLog(id.clone())) {
                    page.log_view.mark_load_requested(id);
                }
                page.invalidate_snapshot();
                page.log_synced_selection = Some(id.clone());
            }
        }
        _ => {
            page.log_synced_selection = None;
            if page.log_view.tab_count() == 0 {
                let notice = if selected.is_empty() {
                    "未选择任务"
                } else {
                    "多选时不显示任务日志"
                };
                if page.log_view.notice.as_deref() != Some(notice) {
                    page.log_view.show_notice(notice);
                    let _ = send_command(QueueUiCommand::CloseLog);
                }
            }
        }
    }
}

/// 引擎/适配器未接线提示条。
///
/// Web 端队列由服务端 `QueueBridgeHttp` 驱动：不得显示桌面「队列引擎不可用」
/// 文案，也不得回退本地占位数据；桥未安装时只提示 Web 适配器缺失。
fn render_engine_banner(ui: &mut egui::Ui, theme: Theme) {
    #[cfg(not(target_arch = "wasm32"))]
    let (chip, message) = (
        "队列引擎不可用",
        "队列引擎当前不可用（通常因未找到 ffmpeg）：任务列表可能为空、操作不会生效，\
         请检查「设置 → FFmpeg 版本管理」中的 ffmpeg 功能分配后重启。",
    );
    #[cfg(target_arch = "wasm32")]
    let (chip, message) = ("队列不可用", "队列当前不可用，操作未发送：请刷新页面重试。");
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(
            theme.warning.r(),
            theme.warning.g(),
            theme.warning.b(),
            32,
        ))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                widgets::chip(ui, chip, theme.warning);
                widgets::wrapped_label(ui, message, theme.text_secondary, theme.font_small);
            });
        });
    ui.add_space(4.0);
}

// ---- 工具条 ----

/// 工具条：任务管理菜单 + 开始/暂停/恢复/停止/移除/重置/定位 7 个按钮 + 右侧统计。
fn render_toolbar(
    ui: &mut egui::Ui,
    theme: &Theme,
    snapshot: &QueueUiSnapshot,
    page: &mut QueuePageState,
    pending: &mut Pending,
    state: &mut AppState,
) {
    let narrow = ui.available_width() < 900.0;
    if narrow {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(10.0);
            toolbar_buttons(ui, snapshot, page, pending, state);
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            toolbar_stats(ui, theme, snapshot);
        });
    } else {
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            toolbar_buttons(ui, snapshot, page, pending, state);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(12.0);
                toolbar_stats(ui, theme, snapshot);
            });
        });
    }
}

/// 队列工具条按钮（7 个操作按钮与「任务管理菜单」共用）的共享表面样式：
/// 主题 `button_bg*`、圆角 `corner_sm`、无边框、主题按钮文字色（由共享
/// [`widgets::surface_button`] / [`widgets::surface_menu_button`] 应用）。
fn queue_toolbar_style(theme: &Theme) -> widgets::ButtonStyle {
    let mut style = widgets::ButtonStyle::themed(theme, theme.font_button, Some(theme.corner_sm()));
    style.state_fg = Some(theme.button_text);
    style.state_bg_stroke = Some(egui::Stroke::NONE);
    style.state_radius = Some(theme.corner_sm());
    style.expansion = Some(0.0);
    style
}

/// 队列工具条按钮：60×35（3FUI `Form_v6_编码队列.Designer.vb` 按钮统一 35 高）。
fn queue_toolbar_button(ui: &mut egui::Ui, text: &str, min_width: f32) -> egui::Response {
    let theme = theme::current(ui.ctx());
    widgets::surface_button(
        ui,
        text,
        min_width,
        theme.button_height_lg,
        queue_toolbar_style(&theme),
    )
}

/// 工具条左侧：任务管理菜单 + 7 个操作按钮（3FUI `Form_v6_编码队列.Designer.vb:307-338`）。
fn toolbar_buttons(
    ui: &mut egui::Ui,
    snapshot: &QueueUiSnapshot,
    page: &mut QueuePageState,
    pending: &mut Pending,
    state: &mut AppState,
) {
    let selected = selected_ids(&snapshot.tasks, &page.selected);
    let theme = theme::current(ui.ctx());
    ui.scope(|ui| {
        // 3FUI `任务管理菜单` 约 120×35：加宽按钮内边距（高度由 interact_size.y=35 控制）。
        ui.spacing_mut().button_padding = egui::vec2(18.0, 6.0);
        // 与 7 个操作按钮共用同一共享表面样式，避免菜单按钮与右侧按钮观感割裂。
        let menu = widgets::surface_menu_button(
            ui,
            "任务管理菜单",
            queue_toolbar_style(&theme),
            |ui| render_task_menu(ui, snapshot, page, pending, state),
        );
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("queue.menu", menu.rect);
        #[cfg(not(feature = "e2e"))]
        let _ = menu;
    });
    ui.add_space(6.0);
    let collect = |predicate: fn(&QueueTaskUi) -> bool| -> Vec<String> {
        snapshot
            .tasks
            .iter()
            .filter(|task| page.selected.contains(&task.id) && predicate(task))
            .map(|task| task.id.clone())
            .collect()
    };
    let buttons: [(&str, TaskPredicate); 6] = [
        ("开始", |task| task.can_start),
        ("暂停", |task| task.can_pause),
        ("恢复", |task| task.can_resume),
        ("停止", |task| task.can_stop),
        ("移除", |task| task.can_remove),
        ("重置", |task| task.can_reset),
    ];
    for (label, predicate) in buttons {
        let response = queue_toolbar_button(ui, label, 60.0);
        #[cfg(feature = "e2e")]
        crate::e2e::record_control(
            &format!("queue.{}", queue_toolbar_anchor(label)),
            response.rect,
        );
        if response.clicked() {
            let ids = collect(predicate);
            if !ids.is_empty() {
                let command = match label {
                    "开始" => QueueUiCommand::Start(ids),
                    "暂停" => QueueUiCommand::Pause(ids),
                    "恢复" => QueueUiCommand::Resume(ids),
                    "停止" => QueueUiCommand::Stop(ids),
                    "移除" => QueueUiCommand::Remove(ids),
                    _ => QueueUiCommand::Reset(ids),
                };
                pending.command(command);
            }
        }
    }
    // Web 无本机文件管理器：定位按钮改为「复制路径」（复制选中任务输出/输入路径，
    // 原生标签与行为保持不变）。锚点沿用 `queue.locate`。
    #[cfg(target_arch = "wasm32")]
    let locate = queue_toolbar_button(ui, "复制路径", 60.0);
    #[cfg(not(target_arch = "wasm32"))]
    let locate = queue_toolbar_button(ui, "定位", 60.0);
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.locate", locate.rect);
    if locate.clicked() {
        #[cfg(target_arch = "wasm32")]
        {
            if selected.is_empty() {
                pending.prompt = Some("请先选择任务".to_owned());
            } else {
                pending.web_locate_copy_paths = Some(web_locate_copy_paths(snapshot, &selected));
                pending.locate_anchor = Some(locate.rect);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            // 多选批量定位（输出模式；未开始任务不定位输出，回退输入前先确认；空选择由执行阶段提示）。
            pending.locate_ids = Some(selected.clone());
            pending.locate_mode = LocateMode::Outputs;
            pending.locate_anchor = Some(locate.rect);
        }
    }
}

/// 工具条动作按钮的 e2e 锚点后缀（3FUI 中文标签 → 稳定英文 id）。
#[cfg(feature = "e2e")]
fn queue_toolbar_anchor(label: &str) -> &'static str {
    match label {
        "开始" => "start",
        "暂停" => "pause",
        "恢复" => "resume",
        "停止" => "stop",
        "移除" => "remove",
        _ => "reset",
    }
}

/// 工具条右侧/第二行：3FUI 统计「数量 完成/总数  运行（含暂停）  错误」。
fn toolbar_stats(ui: &mut egui::Ui, theme: &Theme, snapshot: &QueueUiSnapshot) {
    let stats = snapshot.effective_stats();
    stat_pair(
        ui,
        theme,
        "数量 ",
        &format!("{}/{}", stats.completed, stats.total),
        theme.completed,
    );
    stat_pair(
        ui,
        theme,
        "运行 ",
        &(stats.running + stats.paused).to_string(),
        theme.running,
    );
    stat_pair(ui, theme, "错误 ", &stats.error.to_string(), theme.error);
}

fn stat_pair(ui: &mut egui::Ui, theme: &Theme, label: &str, value: &str, color: egui::Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.label(
            egui::RichText::new(label)
                .size(theme.font_body + 2.0)
                .color(theme.text_secondary),
        );
        ui.label(
            egui::RichText::new(value)
                .size(theme.font_body + 4.0)
                .strong()
                .color(color),
        );
    });
    ui.add_space(12.0);
}

/// 任务管理菜单（3FUI 十项：添加文件/复制命令行/打开日志/参数覆盖到面板/面板应用到选中/
/// 分隔符/全选/选中所有错误任务/上移选中任务/下移选中任务）。
fn render_task_menu(
    ui: &mut egui::Ui,
    snapshot: &QueueUiSnapshot,
    page: &mut QueuePageState,
    pending: &mut Pending,
    state: &mut AppState,
) {
    ui.set_min_width(250.0);
    let selected = selected_ids(&snapshot.tasks, &page.selected);
    // 队列来源异步添加；pending 时禁用菜单项并给出原因（共享菜单项）。
    let add_files = menu::menu_item(
        ui,
        "添加文件到队列",
        !state.queue_add_pending(),
        Some(crate::state::BATCH_ADD_PENDING_TIP),
    );
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.add_files", add_files.rect);
    if add_files.clicked() {
        if !native_picker::system_picker_available() {
            open_internal_queue_picker(state, page);
        } else if let Some(paths) =
            native_picker::pick_files("添加文件到队列", &[("所有文件", &["*"])])
        {
            let paths: Vec<String> = paths
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            if !paths.is_empty() {
                let _ = submit_queue_batch(state, paths);
            }
        }
        ui.close();
    }
    let copy_selected = ui.button("复制选中任务命令行");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.copy_commands", copy_selected.rect);
    if copy_selected.clicked() {
        let lines: Vec<String> = selected
            .iter()
            .filter_map(|id| task_by_id(snapshot, id))
            .map(|task| task.command_line.clone())
            .filter(|text| !text.is_empty())
            .collect();
        if let Some(text) = copy_commands_text(&lines) {
            pending.copy_anchor = Some(copy_selected.rect);
            pending.copy_count = Some(lines.len());
            pending.copy_text = Some(text);
        }
        ui.close();
    }
    let open_log = ui.button("打开任务日志");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.open_log", open_log.rect);
    if open_log.clicked() {
        open_log_for_selection(page, pending, &selected);
        ui.close();
    }
    // Web 端补齐单任务自动开始与关闭日志窗口入口（共享页面的原生菜单保持不变；
    // 桥命令映射 `SetAutoStart` / `CloseLog` 已由 core/queue 测试覆盖）。
    #[cfg(target_arch = "wasm32")]
    {
        let all_auto = !selected.is_empty()
            && selected
                .iter()
                .all(|id| task_by_id(snapshot, id).is_some_and(|task| task.auto_start));
        let auto_start = menu::menu_item_checked(
            ui,
            "允许自动开始",
            all_auto,
            !selected.is_empty(),
            Some("请先选择任务"),
        );
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("queue.auto_start", auto_start.rect);
        if auto_start.clicked() {
            let enabled = !all_auto;
            for id in &selected {
                pending.command(QueueUiCommand::SetAutoStart {
                    id: id.clone(),
                    enabled,
                });
            }
            ui.close();
        }
        if page.log_view.open {
            let close_log = menu::menu_item(ui, "关闭任务日志", true, None);
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("queue.close_log", close_log.rect);
            if close_log.clicked() {
                page.log_view.close();
                page.log_synced_selection = None;
                ui.close();
            }
        }
    }
    let params_to_panel = ui.button("将任务参数覆盖到参数面板");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.params_to_panel", params_to_panel.rect);
    if params_to_panel.clicked() {
        // 3FUI：仅单选且任务有预设时生效，其余静默返回（菜单项始终可点）。
        if selected.len() == 1
            && let Some(id) = selected.first()
            && !apply_task_preset_to_panel(snapshot, state, id)
        {
            // Web：任务详情尚未经 GET /tasks/{id} 回填预设时先请求详情，回填后由
            // `sync_pending_params_to_panel` 应用（原生保持静默返回）。
            #[cfg(target_arch = "wasm32")]
            {
                page.pending_params_to_panel = Some(id.clone());
                if !page.detail_requested.contains(id)
                    && let Some(bridge_handle) = bridge()
                {
                    bridge_handle.request_task_detail(id);
                    page.detail_requested.insert(id.clone());
                    page.invalidate_snapshot();
                }
            }
        }
        ui.close();
    }
    let apply_preset = ui.button("将参数面板应用到选中任务");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.apply_preset", apply_preset.rect);
    if apply_preset.clicked() {
        if selected.is_empty() {
            state.info("请先选择任务");
        } else {
            let mut updated = 0usize;
            let mut skipped_command = 0usize;
            let mut skipped_locked = 0usize;
            for id in &selected {
                let Some(task) = task_by_id(snapshot, id) else {
                    continue;
                };
                if snapshot.presets.contains_key(id) {
                    if task.can_start {
                        updated += 1;
                    } else {
                        skipped_locked += 1;
                    }
                } else if !task.command_line.is_empty() {
                    skipped_command += 1;
                }
            }
            let mut parts = vec![format!("已更新 {updated} 个任务")];
            if skipped_command > 0 {
                parts.push(format!("跳过 {skipped_command} 个命令行任务"));
            }
            if skipped_locked > 0 {
                parts.push(format!("跳过 {skipped_locked} 个已开始或已结束任务"));
            }
            state.info(parts.join("，"));
            if let Ok(preset_json) = serde_json::to_string(&state.preset) {
                pending.command(QueueUiCommand::ApplyPreset {
                    ids: selected.clone(),
                    preset_json,
                });
            }
        }
        ui.close();
    }
    ui.separator();
    let select_all = ui.button("全选");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.select_all", select_all.rect);
    if select_all.clicked() {
        page.selected = snapshot.tasks.iter().map(|task| task.id.clone()).collect();
        ui.close();
    }
    let select_errors = ui.button("选中所有错误任务");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.select_errors", select_errors.rect);
    if select_errors.clicked() {
        if let Some(index) = snapshot
            .tasks
            .iter()
            .position(|task| task.state == QueueTaskState::Error)
        {
            page.selected = HashSet::from([snapshot.tasks[index].id.clone()]);
            page.anchor = Some(snapshot.tasks[index].id.clone());
        }
        ui.close();
    }
    let move_up = ui.button("上移选中任务");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.move_up", move_up.rect);
    if move_up.clicked() {
        if let Some(order) = move_selection(&snapshot.tasks, &page.selected, -1) {
            pending.command(QueueUiCommand::ReorderAll(order));
        }
        ui.close();
    }
    let move_down = ui.button("下移选中任务");
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.move_down", move_down.rect);
    if move_down.clicked() {
        if let Some(order) = move_selection(&snapshot.tasks, &page.selected, 1) {
            pending.command(QueueUiCommand::ReorderAll(order));
        }
        ui.close();
    }
}

/// 打开选中任务日志；3FUI `同步选择`：未选择/多选时显示对应空状态文本。
/// 单选时新增/激活 Tab（已有 Tab 只激活）；同步记录当前选择，避免下一帧重复打开。
fn open_log_for_selection(page: &mut QueuePageState, pending: &mut Pending, selected: &[String]) {
    match selected {
        [] => {
            page.log_view.show_notice("未选择任务");
            page.log_synced_selection = None;
        }
        [id] => {
            page.log_view.open_task(id.clone());
            page.log_synced_selection = Some(id.clone());
            pending.open_log = Some(id.clone());
        }
        _ => {
            page.log_view.show_notice("多选时不显示任务日志");
            page.log_synced_selection = None;
        }
    }
}

/// 任务列表按 id 查找。
fn task_by_id<'a>(snapshot: &'a QueueUiSnapshot, id: &str) -> Option<&'a QueueTaskUi> {
    snapshot.tasks.iter().find(|task| task.id == id)
}

// ---- 表格 ----

/// 队列 8 列基准宽度（3FUI Designer 初始列宽，合计 880）。
pub const QUEUE_COLUMN_BASE_WIDTHS: [f32; 8] = [200.0, 70.0, 80.0, 80.0, 150.0, 80.0, 100.0, 120.0];
/// 队列 8 列最小宽度（窄窗/高 DPI 下仍保证表头与数值可辨识，合计 660）。
pub const QUEUE_COLUMN_MIN_WIDTHS: [f32; 8] = [140.0, 60.0, 60.0, 60.0, 110.0, 60.0, 70.0, 100.0];
/// egui_extras 表格列间距（取主题 `item_spacing.x = 8`；8 列共 7 个间隙）。
pub const QUEUE_COLUMN_SPACING: f32 = 8.0;
/// 单元格左内边距（表头与数据行一致；对齐 3FUI 原版列表项文字距单元格左 8px）。
pub const QUEUE_CELL_PADDING_LEFT: f32 = 8.0;
/// 单元格右内边距（至少 4px：`truncate` 文字不贴住列分隔线/下一列）。
pub const QUEUE_CELL_PADDING_RIGHT: f32 = 4.0;
/// 表头列分隔线宽度（2px：3FUI 原版 `1200×700` 截图实测 —— 队列表头 x=456–457、
/// 准备页 x=389–390/963–964，均为两列像素）。
///
/// 队列页与准备文件页口径一致（同为 2px）：准备页此前只显示 1px，是它的 `vline`
/// 画在单元格 `Ui` 内、被 egui_extras 的单元格 clip 截掉一半，t8 已统一为 2px
/// （见 `crate::pages::prepare`）。
/// 本文件只负责队列页的表头带，具体绘制见 [`render_table`]。
pub const QUEUE_HEADER_SEPARATOR_WIDTH: f32 = 2.0;
/// 内部列宽拖动边界相对**列右缘**的偏移 = 列间距的一半（两列间隙正中）。
///
/// 表头 2px 分隔线与共享手柄状态机都使用该中心，不绘制任何悬停/拖动辅助线。
pub const QUEUE_HEADER_SEPARATOR_GAP_OFFSET: f32 = QUEUE_COLUMN_SPACING * 0.5;
/// 框选启动阈值：指针离开起点超过该距离才进入框选（空白区单击不清空选择）。
pub const QUEUE_BAND_MIN_DRAG: f32 = 3.0;
/// 队列 8 列宽度在 egui 临时数据中的键（`ui-layout.json` 不可写时的会话内回退）。
const QUEUE_COLUMN_WIDTHS_KEY: &str = "ffmpegfreeui-rs-queue-column-widths";
/// 队列 8 列宽度在 `ui-layout.json` 里的键（与窗口几何共用布局文件，各写各的键）。
const QUEUE_COLUMN_WIDTHS_LAYOUT_KEY: &str = "queue_column_widths";
/// 队列表格列布局状态在页面状态中的稳定标识。
const QUEUE_COLUMN_LAYOUT_ID: &str = "ffmpegfreeui-rs-queue-task-table-layout";

/// 单元格内容矩形：左右各留内边距（表头与数据行共用同一套内边距）。
///
/// 数据行与表头都走这一个函数，保证「表头文字左缘 = 数据文字左缘」；
/// 右侧至少 [`QUEUE_CELL_PADDING_RIGHT`]，避免 `truncate` 文字贴住列边界。
#[must_use]
pub fn cell_content_rect(cell: egui::Rect) -> egui::Rect {
    let left = cell.left() + QUEUE_CELL_PADDING_LEFT;
    let right = (cell.right() - QUEUE_CELL_PADDING_RIGHT).max(left);
    egui::Rect::from_min_max(
        egui::pos2(left, cell.top()),
        egui::pos2(right, cell.bottom()),
    )
}

/// 给单元格左侧增加内缩（右缘不变），让首列文字/日志按卡片左 gutter 整体右移，
/// 同时收窄其可用宽；只在首列使用，其它列仍直接走 [`cell_content_rect`]。
fn inset_cell_left(cell: egui::Rect, left_inset: f32) -> egui::Rect {
    let inset = left_inset.clamp(0.0, cell.width().max(0.0));
    egui::Rect::from_min_max(egui::pos2(cell.left() + inset, cell.top()), cell.max)
}

/// 列间表头分隔线矩形：**中心**落在内部列宽拖动边界上（列间隙正中）。
///
/// `spacing` = `ui.spacing().item_spacing.x`（通常 8）。背景带在 `TableBuilder` 之外
/// 一次绘制；悬停/拖动只改变光标与列宽，不画辅助线。
#[must_use]
pub fn header_separator_rect(cell: egui::Rect, spacing: f32) -> egui::Rect {
    let center = cell.right() + spacing * 0.5;
    let half = QUEUE_HEADER_SEPARATOR_WIDTH * 0.5;
    egui::Rect::from_min_max(
        egui::pos2(center - half, cell.top()),
        egui::pos2(center + half, cell.bottom()),
    )
}

/// 表头最右边界（`band.right()`，与界面右缘重合）的竖线矩形：贴着右缘内侧画。
///
/// 第 8 列单元格只到滚动条槽之前；表头右侧视觉边框仍锚定表头背景带右缘（界面右缘），
/// 且只注册内部 N-1 条拖动手柄，末列右边框不可拖。
#[must_use]
pub fn header_trailing_edge_rect(band: egui::Rect) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(band.right() - QUEUE_HEADER_SEPARATOR_WIDTH, band.top()),
        egui::pos2(band.right(), band.bottom()),
    )
}

/// 两帧列宽是否有任一列变化超过 0.5px（持久化写入节流用）。
#[must_use]
pub fn column_widths_changed(previous: &[f32; 8], current: &[f32; 8]) -> bool {
    previous
        .iter()
        .zip(current.iter())
        .any(|(previous, current)| (previous - current).abs() > 0.5)
}

/// 从表头单元格矩形取 8 列实际宽度（不足 8 列时返回 `None`）。
#[must_use]
pub fn column_widths_from_rects(rects: &[egui::Rect]) -> Option<[f32; 8]> {
    if rects.len() != 8 {
        return None;
    }
    let mut widths = [0.0f32; 8];
    for (width, rect) in widths.iter_mut().zip(rects.iter()) {
        *width = rect.width();
    }
    Some(widths)
}

/// 读取已保存的 8 列宽度（用户第 4 项：列宽持久化）。
///
/// 优先读 `<数据目录>/ui-layout.json` 的 `queue_column_widths` 键（与窗口 size/pos 共用
/// 同一个布局文件，见 [`crate::ui_layout`]）；文件缺失/损坏或键非法时回退 egui 临时数据
/// （同一进程内切页不丢），两者都没有则返回 `None`（用自适应默认列宽）。
#[must_use]
pub fn queue_load_column_widths(
    ctx: &egui::Context,
    root: Option<&std::path::Path>,
) -> Option<[f32; 8]> {
    if let Some(root) = root
        && let Some(widths) = load_column_widths_from_layout(root)
    {
        return Some(widths);
    }
    ctx.data(|data| data.get_temp::<[f32; 8]>(egui::Id::unique(QUEUE_COLUMN_WIDTHS_KEY)))
}

/// 从 `ui-layout.json` 解析 8 列宽度（长度/数值非法时返回 `None`）。
fn load_column_widths_from_layout(root: &std::path::Path) -> Option<[f32; 8]> {
    let map = crate::ui_layout::load_raw(root)?;
    let values = map.get(QUEUE_COLUMN_WIDTHS_LAYOUT_KEY)?.as_array()?;
    if values.len() != 8 {
        return None;
    }
    let mut widths = [0.0f32; 8];
    for (width, value) in widths.iter_mut().zip(values.iter()) {
        let number = value.as_f64()?;
        if !number.is_finite() || number <= 0.0 {
            return None;
        }
        *width = number as f32;
    }
    Some(widths)
}

/// 保存 8 列宽度：写 `ui-layout.json`（原子替换、保留窗口几何等其它键），
/// 同时写 egui 临时数据作为会话内回退（数据目录只读时列宽仍然有效）。
pub fn queue_store_column_widths(
    ctx: &egui::Context,
    root: Option<&std::path::Path>,
    widths: [f32; 8],
) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(QUEUE_COLUMN_WIDTHS_KEY), widths));
    if let Some(root) = root {
        let value = serde_json::Value::Array(
            widths
                .iter()
                .map(|width| serde_json::Value::from(f64::from(*width)))
                .collect(),
        );
        // 写入失败（只读目录/磁盘满）不打断渲染：本会话内仍用临时数据里的列宽。
        let _ = crate::ui_layout::save_raw(root, QUEUE_COLUMN_WIDTHS_LAYOUT_KEY, value);
    }
}

/// 表头背景带的列矩形：优先复用上一帧的实际列矩形（拖动列宽后即本帧几何），
/// 首帧或窗口宽变化的那一帧退回本帧自适应列宽的推定矩形。
///
/// 背景带在 [`render_table`] 里按这些矩形**在 `TableBuilder` 之外**一次性绘制：
/// 单元格 `Ui` 有 egui_extras 设的 clip，外扩到列间隙的填充与横跨间隙的底线会被裁掉。
fn header_band_cells(
    stored: &[egui::Rect],
    band_left: f32,
    band_top: f32,
    width_changed: bool,
    column_widths: &[f32],
    spacing_x: f32,
    header_height: f32,
) -> Vec<egui::Rect> {
    let reuse = !width_changed
        && stored.len() == column_widths.len()
        && stored.first().is_some_and(|cell| {
            (cell.left() - band_left).abs() <= 0.5 && (cell.top() - band_top).abs() <= 0.5
        });
    if reuse {
        return stored.to_vec();
    }
    let mut cells = Vec::with_capacity(column_widths.len());
    let mut x = band_left;
    for width in column_widths {
        cells.push(egui::Rect::from_min_size(
            egui::pos2(x, band_top),
            egui::vec2(*width, header_height),
        ));
        x += *width + spacing_x;
    }
    cells
}

/// 框选结果：`base` ∪ 与 `band` 相交的可见行 id（按任务顺序）。
///
/// 「相交」包含部分覆盖（3FUI 框选按行矩形与框选矩形是否相交判定），
/// 因此从表格下方空白处往上拖也能选中被覆盖的行。
#[must_use]
pub fn band_selection(
    base: &HashSet<String>,
    ids: &[String],
    row_rects: &[egui::Rect],
    band: egui::Rect,
) -> HashSet<String> {
    let mut selection = base.clone();
    for (id, rect) in ids.iter().zip(row_rects.iter()) {
        if rect.intersects(band) {
            selection.insert(id.clone());
        }
    }
    selection
}

/// 队列 8 列的布局约束：前 7 列保持基准/最小宽，第 8 列吃剩余空间。
fn queue_column_specs() -> [ColumnSpec; 8] {
    std::array::from_fn(|index| ColumnSpec {
        preferred: QUEUE_COLUMN_BASE_WIDTHS[index],
        min: QUEUE_COLUMN_MIN_WIDTHS[index],
        max: f32::INFINITY,
        grow: index == 7,
    })
}

fn queue_widths_from(preferred: &[f32; 8], available_width: f32) -> [f32; 8] {
    let specs = queue_column_specs();
    let widths =
        crate::table_layout::solve_widths(preferred, &specs, available_width, QUEUE_COLUMN_SPACING);
    let mut result = [0.0f32; 8];
    result.copy_from_slice(&widths);
    result
}

/// 按可用宽度自适应 8 列宽度：宽屏保持基准宽（余量给末列），窄屏在基准/最小之间
/// 按可压缩量比例收缩，极窄时按最小宽等比收缩；各列宽 + 间隙恒等于表格内容宽。
#[must_use]
pub fn queue_column_widths(available_width: f32) -> [f32; 8] {
    queue_widths_from(&QUEUE_COLUMN_BASE_WIDTHS, available_width)
}

/// 按「已保存列宽」初始化 8 列宽度；`saved = None` 时与 [`queue_column_widths`] 完全一致。
///
/// 保存值先夹紧到各列最小/最大宽；超出可用宽时按可压缩量比例收缩到下限，仍不足则
/// 等比压缩全部列；未超出时末列吸收剩余空间，因此总宽恒等于表格内容宽。
#[must_use]
pub fn queue_column_widths_with_saved(available_width: f32, saved: Option<[f32; 8]>) -> [f32; 8] {
    queue_widths_from(&saved.unwrap_or(QUEUE_COLUMN_BASE_WIDTHS), available_width)
}

/// 8 列任务表格（动态行高、选择、内联编辑、双击、右键、拖动排序）。
/// 队列行上下文菜单内容（右键菜单与 Shift+F10/菜单键共用，作用于「当前选中任务」）。
fn queue_row_context_menu(
    ui: &mut egui::Ui,
    snapshot: &QueueUiSnapshot,
    selected: &HashSet<String>,
    page: &mut QueuePageState,
    pending: &mut Pending,
) {
    // 3FUI 右键菜单五项均作用于「当前选中任务」（`获取选中任务ID`）；顺序与上游一致：
    // 打开任务日志 → 定位输入 → 定位输出 → 复制命令行 → 查看任务参数（无分隔线）。
    // 右键与 Shift+F10/菜单键共用本函数；菜单项始终可用（不因状态/缺失预禁用），
    // 点击后按分类给出提示、确认或定位。
    let context_selected = selected_ids(&snapshot.tasks, selected);
    ui.set_min_width(170.0);
    let open_log = menu::menu_item(ui, "打开任务日志", true, None);
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.open_log", open_log.rect);
    if open_log.clicked() {
        open_log_for_selection(page, pending, &context_selected);
        ui.close();
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let locate_input = menu::menu_item(ui, "定位输入", true, None);
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("queue.locate_input", locate_input.rect);
        if locate_input.clicked() {
            // 输入模式：直接定位存在的输入文件（不看输出与状态）。
            pending.locate_ids = Some(context_selected.clone());
            pending.locate_mode = LocateMode::Inputs;
            pending.locate_anchor = Some(locate_input.rect);
            ui.close();
        }
        let locate_output = menu::menu_item(ui, "定位输出", true, None);
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("queue.locate_output", locate_output.rect);
        if locate_output.clicked() {
            // 右键菜单同样支持多选批量定位（输出模式；回退输入前先确认）。
            pending.locate_ids = Some(context_selected.clone());
            pending.locate_mode = LocateMode::Outputs;
            pending.locate_anchor = Some(locate_output.rect);
            ui.close();
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        // Web 无本机文件管理器：原「定位输入/输出」位置改为「复制路径」与
        // 「下载」（输出在媒体根内且非未开始才可下载；不可用项静默禁用，不附 Web 说明）。
        let copy_paths = menu::menu_item(ui, "复制路径", true, None);
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("queue.locate_copy", copy_paths.rect);
        if copy_paths.clicked() {
            if context_selected.is_empty() {
                pending.prompt = Some("请先选择任务".to_owned());
            } else {
                pending.web_locate_copy_paths =
                    Some(web_locate_copy_paths(snapshot, &context_selected));
                pending.locate_anchor = Some(copy_paths.rect);
            }
            ui.close();
        }
        let roots = crate::pages::prepare::remote_media_roots().unwrap_or_default();
        let downloads = web_locate_downloads(snapshot, &context_selected, &roots);
        let download = menu::menu_item(ui, "下载", !downloads.is_empty(), None);
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("queue.locate_download", download.rect);
        if download.clicked() {
            pending.locate_anchor = Some(download.rect);
            pending.web_locate_downloads = Some(downloads);
            ui.close();
        }
    }
    let copy_command = menu::menu_item(ui, "复制命令行", true, None);
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.copy_command", copy_command.rect);
    if copy_command.clicked() {
        let lines: Vec<String> = context_selected
            .iter()
            .filter_map(|id| task_by_id(snapshot, id))
            .map(|task| task.command_line.clone())
            .filter(|text| !text.is_empty())
            .collect();
        if let Some(text) = copy_commands_text(&lines) {
            pending.copy_anchor = Some(copy_command.rect);
            pending.copy_count = Some(lines.len());
            pending.copy_text = Some(text);
        }
        ui.close();
    }
    let view_params = menu::menu_item(ui, "查看任务参数", true, None);
    #[cfg(feature = "e2e")]
    crate::e2e::record_control("queue.view_params", view_params.rect);
    if view_params.clicked() {
        if let Some(id) = context_selected.first() {
            pending.open_params = Some(id.clone());
        }
        ui.close();
    }
}

fn render_table(
    ui: &mut egui::Ui,
    theme: &Theme,
    snapshot: &QueueUiSnapshot,
    page: &mut QueuePageState,
    pending: &mut Pending,
    show_latest_log: bool,
) {
    let ids: Vec<String> = snapshot.tasks.iter().map(|task| task.id.clone()).collect();
    // 卡片主行下方显示原始日志底行时，行高随之增加(3FUI BottomLines)。
    let heights: Vec<f32> = snapshot
        .tasks
        .iter()
        .map(|task| row_height(theme, task, show_latest_log))
        .collect();
    let modifiers = ui.input(|input| input.modifiers);
    let mut selected = std::mem::take(&mut page.selected);
    let mut anchor = page.anchor.take();
    let mut name_editing = page.name_editing.take();
    let mut name_buffer = std::mem::take(&mut page.name_buffer);
    let mut name_edit_click_pending = page.name_edit_click_pending && name_editing.is_some();
    let mut dragging = page.dragging.take();
    // 本帧实际布局的**行高亮卡矩形**（首列左缘内缩滚动槽 gutter 到界面右缘内缩同一 gutter，
    // 整行高；不含 egui_extras 单元格响应因内容溢出而外扩的宽度）：行交互命中区（行点击/
    // 框选/空白清选判定）与回归测试用（只含本帧渲染出的可见行）。
    let mut row_rects: Vec<egui::Rect> = Vec::with_capacity(snapshot.tasks.len());
    let mut hovered_task_next: Option<String> = None;
    // ---- 键盘无障碍（表格焦点行）----
    // ↑/↓/Home/End/PageUp/PageDown 移动当前行并单选；Enter/Space/Delete 执行队列快捷键；
    // Alt+↑/↓ 移动选中任务（拖拽排序的键盘替代）；Shift+F10/菜单键 打开行菜单；Esc 释放焦点。
    let mut kb_scroll_to: Option<usize> = None;
    let mut kb_focused_row: Option<usize> = None;
    let mut kb_focused_id: Option<egui::Id> = None;
    let mut kb_visible: Option<(usize, usize)> = None;
    let ctx = ui.ctx().clone();
    if name_edit_click_pending {
        let (clicked, double_clicked) = ctx.input(|input| {
            (
                input.pointer.button_clicked(egui::PointerButton::Primary),
                input
                    .pointer
                    .button_double_clicked(egui::PointerButton::Primary),
            )
        });
        // 进入编辑后的下一次单击若不是双击第二击，说明进入编辑的那次双击窗口
        // 已经结束；之后编辑框内的双击只做文本选词，不再走行双击回退。
        if clicked && !double_clicked {
            name_edit_click_pending = false;
        }
    }
    let page_rows = ((ui.available_height()
        / heights
            .first()
            .copied()
            .unwrap_or(theme.table_row_height)
            .max(1.0))
    .floor() as usize)
        .max(1);
    // 定位回退确认模态打开期间不接收表格键盘导航/快捷键，避免 Esc/Enter 等被后台表格抢先消费。
    if name_editing.is_none() && page.locate_confirm.is_none() {
        let kb_active = page
            .kb_focused_id
            .is_some_and(|id| ui.ctx().memory(|memory| memory.has_focus(id)));
        if let (true, Some(row)) = (kb_active, page.kb_focused_row)
            && row < ids.len()
        {
            if modifiers.alt {
                let up = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp));
                let down = ui.input_mut(|input| {
                    input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown)
                });
                if (up || down)
                    && let Some(order) =
                        move_selection(&snapshot.tasks, &selected, if up { -1 } else { 1 })
                {
                    pending.command(QueueUiCommand::ReorderAll(order));
                }
            } else if modifiers.command {
                // Ctrl+A：全选（表格持有焦点时由这里接管；全局快捷键只在无焦点时生效）。
                if ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::A)) {
                    selected = snapshot.tasks.iter().map(|task| task.id.clone()).collect();
                }
            } else if !modifiers.any() {
                if let Some(action) =
                    ui.input_mut(|input| widgets::consume_list_nav(input, page_rows))
                {
                    if let Some(target) = widgets::list_nav_target(ids.len(), Some(row), action) {
                        selected = HashSet::from([ids[target].clone()]);
                        anchor = Some(ids[target].clone());
                        page.kb_pending_focus = Some(target);
                        let already_visible = page
                            .kb_visible
                            .is_some_and(|(first, last)| (first..=last).contains(&target));
                        if !already_visible {
                            kb_scroll_to = Some(target);
                        }
                    }
                    ui.ctx()
                        .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
                }
                // Enter/Space/Delete 与无焦点时的队列快捷键同义；在创建行之前消费，避免
                // egui 对焦点单元格的假点击先把多选收敛成单选。
                if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                    && let Some(command) =
                        shortcut_command(QueueShortcut::Enter, &selected, &snapshot.tasks)
                {
                    pending.command(command);
                }
                if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Space))
                    && let Some(command) =
                        shortcut_command(QueueShortcut::Space, &selected, &snapshot.tasks)
                {
                    pending.command(command);
                }
                if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Delete))
                    && let Some(command) =
                        shortcut_command(QueueShortcut::Delete, &selected, &snapshot.tasks)
                {
                    pending.command(command);
                }
                if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Menu)) {
                    page.kb_menu_row = Some(row);
                    page.kb_menu_open = true;
                }
                if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    if let Some(id) = page.kb_focused_id {
                        ui.ctx().memory_mut(|memory| memory.surrender_focus(id));
                    }
                    page.kb_focused_row = None;
                    page.kb_focused_id = None;
                    page.kb_menu_row = None;
                    page.kb_menu_open = false;
                }
            } else if modifiers.shift
                && ui.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10))
            {
                page.kb_menu_row = Some(row);
                page.kb_menu_open = true;
            }
        }
    }

    // 队列表格 token：行文字/斑马底/选中/表头（只在本表格作用域内覆盖）。
    let saved_visuals = crate::table_layout::save_visuals(ui);
    // 行高亮（选中/悬停）由本页自绘为 3FUI 式圆角浅色卡片（见 `paint_queue_row_highlight`）；
    // 悬停整行 fill/描边置透明/NONE，关闭 egui_extras 外扩到列间隙的整行矩形填充与交互描边。
    crate::table_layout::TableVisuals {
        row_text: Some(theme.table_row_text),
        alt_bg: Some(theme.table_row_alt_bg),
        hover_weak_bg: Some(theme.table_row_hover),
        hover_bg: Some(egui::Color32::TRANSPARENT),
        noninteractive_bg_stroke: Some(egui::Stroke::NONE),
        hover_bg_stroke: Some(egui::Stroke::NONE),
        active_bg_stroke: Some(egui::Stroke::NONE),
        ..Default::default()
    }
    .apply(ui);
    // 按实际可用宽度自适应列宽；TableBuilder 自带纵向滚动条，先按 egui_extras 的同一口径
    // 扣除 `scroll.allocated_width()`（本主题 bar 8 + 全局内容间距 8 = 16px，不是仅 8px），
    // 否则计划列宽、首帧推定 band_cells 与真实 remainder 末列会相差 8px。
    // `table_area.right()` 是队列表格/界面右缘：表头背景带与底线一直铺到这里，
    // 最后的竖线由下面的 `header_trailing_edge_rect(band)` 锚定在这个右缘。
    let table_area = ui.available_rect_before_wrap();
    let scroll_reserve = ui.spacing().scroll.allocated_width();
    let table_width = (table_area.width() - scroll_reserve).max(1.0);
    // 卡片左右 gutter 统一使用稳定的滚动槽预留宽；首列标题/名称/日志同步内缩同一值，
    // 保证文字左 padding 仍从「卡片左缘 + 8px」起算，不依赖窗口宽度硬编码。
    let row_side_inset = scroll_reserve.max(0.0);
    let ui_spacing_x = ui.spacing().item_spacing.x;
    // 启动/窗口宽变化时用已保存的列宽初始化（无保存值时 = 自适应基准宽）；
    // 拖动中沿用当前列宽，释放提交后写回 ui-layout.json。
    let specs = queue_column_specs();
    let saved_widths = queue_load_column_widths(&ctx, page.data_root.as_deref());
    let preferred_widths = saved_widths.unwrap_or(QUEUE_COLUMN_BASE_WIDTHS);
    let layout_id = egui::Id::unique(QUEUE_COLUMN_LAYOUT_ID);
    let widths_vec = page.column_layout.widths_for_preferred(
        &specs,
        &preferred_widths,
        table_width,
        ui_spacing_x,
    );
    let mut column_widths = [0.0_f32; 8];
    column_widths.copy_from_slice(&widths_vec);
    let width_changed = page
        .table_width
        .is_none_or(|width| (width - table_width).abs() > 0.5);
    let band_width_changed = width_changed
        || page.table_column_rects.len() != 8
        || page
            .table_column_rects
            .iter()
            .zip(column_widths.iter())
            .any(|(rect, width)| (rect.width() - *width).abs() > 0.5);

    // ---- 表头背景带（整表一次绘制，在 TableBuilder 之外）----
    //
    // 背景 / 列分隔线 / 底线不能在单元格 `Ui` 里画：egui_extras 给每个单元格设了 clip
    // （`StripLayout::cell` 的 `shrink_clip_rect`），外扩到列间隙的填充与横跨间隙的
    // hline 都会被裁掉 —— 列间隙露出 8px 页面底色、底线在间隙处断开（复审 R1 实测
    // `review-after/queue-dark.png` y=112 竖条 / y=141 断开）。这里按整表矩形一次性
    // 画连续背景带（覆盖全部列间隙）、每列右缘 2px 分隔线与底部 2px 线；单元格内只排文字。
    let band_left = ui.cursor().min.x;
    let band_top = ui.cursor().min.y;
    let band_cells = header_band_cells(
        &page.table_column_rects,
        band_left,
        band_top,
        band_width_changed,
        &column_widths,
        ui_spacing_x,
        theme.table_header_height,
    );
    // 表头背景带右缘 = 界面右缘（`table_area.right()`）。末列单元格止于滚动条槽之前，
    // 但表头作为一整条带继续铺到界面右缘；末列右边框画在 band
    // 右缘内侧最后 2px，边框右侧不再有残余表头填色（不会出现视觉上的第 9 格）。
    // 底线随 `band.x_range()` 连续铺到界面右缘。
    let band_right = table_area
        .right()
        .max(band_cells.last().map_or(f32::MIN, |cell| cell.right()))
        .max(band_left);
    let band = egui::Rect::from_min_max(
        egui::pos2(band_left, band_top),
        egui::pos2(band_right, band_top + theme.table_header_height),
    );
    {
        let painter = ui.painter();
        painter.rect_filled(band, egui::CornerRadius::ZERO, theme.table_header_bg);
        for (index, cell) in band_cells.iter().enumerate() {
            // 列间 7 条分隔线画在「列间隙正中」= 共享列宽手柄的边界 x
            // （[`header_separator_rect`]）；最后一条是末列右边框，锚定 band.right()，
            // 不注册手柄，也不会在滚动条槽左侧提前结束。
            let separator = if index + 1 == band_cells.len() {
                header_trailing_edge_rect(band)
            } else {
                header_separator_rect(*cell, ui_spacing_x)
            };
            painter.rect_filled(
                separator,
                egui::CornerRadius::ZERO,
                theme.table_header_separator,
            );
        }
        // 表头底部 2px 线：横跨整条背景带（含列间隙），不再逐列断线。
        painter.hline(
            band.x_range(),
            band.bottom() - QUEUE_HEADER_SEPARATOR_WIDTH * 0.5,
            egui::Stroke::new(QUEUE_HEADER_SEPARATOR_WIDTH, theme.table_header_separator),
        );
    }

    let mut column_rects: Vec<egui::Rect> = Vec::with_capacity(column_widths.len());
    let mut table = TableBuilder::new(ui)
        .id_salt("queue-task-table")
        // 单元格可点击/拖动但**不可聚焦**：焦点改由每行一个行级控件承载（整行键盘焦点，
        // 不绘制焦点环），
        // 避免 8 列/行都成为 Tab 停靠点，也避免鼠标点击把焦点落到首列单元格上画蓝框。
        .sense(egui::Sense::CLICK | egui::Sense::DRAG)
        .striped(false)
        .resizable(false)
        .vscroll(true)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .auto_shrink([false, false]);
    // 列宽全部由共享布局求解并以 exact 宽渲染；egui_extras 不接管任何 resize。
    if width_changed {
        table.reset();
        page.table_width = Some(table_width);
    }
    for width in &column_widths {
        table = table.column(Column::exact(*width).clip(true).resizable(false));
    }
    if let Some(row) = kb_scroll_to {
        // 键盘导航目标行不在上一帧可见区：先滚到该行，下一帧渲染后再聚焦。
        table = table.scroll_to_row(row, None);
    }
    let table = table.header(theme.table_header_height, |mut header| {
        const TITLES: [&str; 8] = [
            "任务名称",
            "状态",
            "进度",
            "效率",
            "大小/预估",
            "质量",
            "比特率",
            "剩余/已用",
        ];
        for (index, title) in TITLES.iter().enumerate() {
            header.col(|ui| {
                let cell = ui.max_rect();
                column_rects.push(cell);
                let content_cell = if index == 0 {
                    inset_cell_left(cell, row_side_inset)
                } else {
                    cell
                };
                // 背景带/分隔线/底线已在 TableBuilder 之外整表画过一次（R1），
                // 单元格内只排文字：用与数据行同一套内边距，主行带内左对齐 + 垂直居中。
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(cell_content_rect(content_cell))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(*title)
                                    .size(theme.font_small)
                                    .color(theme.table_header_text),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    },
                );
            });
        }
    });

    let mut body_viewport = egui::Rect::NOTHING;
    let body_output = table.body(|body| {
        // 表格主体可见区（含行下方空白）：框选起点的命中范围，也是自绘行高亮卡片的裁剪区。
        body_viewport = body.max_rect();
        body.heterogeneous_rows(heights.into_iter(), |mut row| {
            let index = row.index();
            let Some(task) = snapshot.tasks.get(index) else {
                return;
            };
            let is_selected = selected.contains(&task.id);
            let row_color = task.state.color(theme);
            // 行级键盘焦点控件：整行一个可聚焦 id（单元格在 TableBuilder 里设为不可聚焦）。
            // 鼠标点击不请求焦点（不画蓝框）；键盘 Tab/导航聚焦它，app 帧末的全局键盘
            // 焦点控件读到的 rect 即整行矩形，焦点覆盖整行而不是某个列单元格（不绘制焦点环）。
            let row_focus_id =
                egui::Id::unique(("ffmpegfreeui-rs-queue-row-focus", task.id.as_str()));
            let hovered = page.hovered_task.as_deref() == Some(task.id.as_str());
            let mut row_focus: Option<egui::Response> = None;
            let mut row_pointer: Option<egui::Response> = None;
            let mut card_rect = egui::Rect::NOTHING;
            let mut bottom_line: Option<BottomLineHit> = None;
            let mut name_hit: Option<egui::Rect> = None;

            // 任务名称（可内联编辑；主行下方显示跨整行的原始日志底行）。
            //
            // 名称首行在「主行带」内垂直居中（与其它列同一条带），原始日志底行画在
            // 主行下方新增的底部空间里并横跨整张任务卡片：底行不再决定名称首行的位置。
            row.col(|ui| {
                let cell = ui.max_rect();
                // 3FUI 式选中/悬停卡片：带圆角、不画内框/列框、不铺满列间隙。
                // 左右统一按稳定的滚动槽预留宽 `row_side_inset` 内缩，互相对称；
                // 首列文字/日志随后在卡片左缘基础上再留 8px 单元格内边距。
                let row_left = cell.left() + row_side_inset;
                let row_right = (table_area.right() - row_side_inset).max(row_left);
                let row_rect = egui::Rect::from_min_max(
                    egui::pos2(row_left, cell.top()),
                    egui::pos2(row_right, cell.bottom()),
                );
                let highlight = if is_selected {
                    Some(theme.table_row_selected)
                } else if hovered {
                    Some(theme.table_row_hover)
                } else {
                    None
                };
                if let Some(fill) = highlight {
                    paint_queue_row_highlight(
                        ui,
                        row_rect,
                        body_viewport,
                        fill,
                        theme.table_row_radius,
                    );
                }
                // 高亮卡矩形 = 行交互命中区（见 `row_rects` 声明注释）；首列之外的单元格
                // 响应仍覆盖整行（含卡片外 gutter），行交互统一用指针是否落在卡片内把关。
                card_rect = row_rect;
                row_rects.push(row_rect);
                #[cfg(feature = "e2e")]
                crate::e2e::record_control(&format!("queue.row.{index}"), row_rect);
                #[cfg(feature = "e2e")]
                if is_selected {
                    crate::e2e::record_control(&format!("queue.selected.{}", task.id), row_rect);
                }
                #[cfg(feature = "e2e")]
                {
                    let state_id = match task.state {
                        QueueTaskState::Pending => "pending",
                        QueueTaskState::Running => "running",
                        QueueTaskState::Paused => "paused",
                        QueueTaskState::Completed => "completed",
                        QueueTaskState::Stopped => "stopped",
                        QueueTaskState::Error => "error",
                    };
                    crate::e2e::record_control(&format!("queue.rendered.{}", task.id), row_rect);
                    crate::e2e::record_control(
                        &format!("queue.rowstate.{}.{}", task.id, state_id),
                        row_rect,
                    );
                    crate::e2e::record_control(
                        &format!("queue.rowauto.{}.{}", task.id, u8::from(task.auto_start)),
                        row_rect,
                    );
                    crate::e2e::record_control(
                        &format!("queue.rowpos.{}.{}", index, task.id),
                        row_rect,
                    );
                }
                row_focus = Some(ui.interact(
                    row_rect,
                    row_focus_id,
                    egui::Sense::focusable_noninteractive(),
                ));
                // 列间隙没有单元格子控件承载点击/拖动：补一个整行宽透明交互层，
                // 只负责表体分隔线附近也归属整行（列宽拖动只在表头注册手柄）。
                row_pointer = Some(ui.interact(
                    row_rect,
                    egui::Id::unique(("ffmpegfreeui-rs-queue-row-pointer", task.id.as_str())),
                    egui::Sense::CLICK | egui::Sense::DRAG,
                ));
                // 首列名称/编辑框/最新日志统一在左侧内缩 `row_side_inset` 的单元格 scope
                // 内绘制；`cell_content_rect` 再补 8px，使内容左缘 = 卡片左缘 + 8px，
                // 文字和日志墨迹都不会落进卡片外的 gutter。
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(inset_cell_left(cell, row_side_inset))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        let editing = name_editing.as_deref() == Some(task.id.as_str());
                        if editing {
                            let (name_bottom, lost_focus, edit_rect) =
                                cell_main_line(theme, ui, |ui| {
                                    let response = ui.add_sized(
                                        egui::vec2(
                                            ui.available_width().max(80.0),
                                            theme.control_height,
                                        ),
                                        egui::TextEdit::singleline(&mut name_buffer).frame(
                                            widgets::plain_text_edit_frame(
                                                theme,
                                                egui::Margin::symmetric(10, 5),
                                            ),
                                        ),
                                    );
                                    if !response.has_focus() {
                                        response.request_focus();
                                    }
                                    (response.rect.bottom(), response.lost_focus(), response.rect)
                                });
                            name_hit = Some(edit_rect);
                            #[cfg(feature = "e2e")]
                            crate::e2e::record_control(
                                &format!("queue.name_edit.{index}"),
                                edit_rect,
                            );
                            bottom_line = render_task_bottom_line(
                                ui,
                                theme,
                                task,
                                name_bottom + 1.0,
                                row_rect,
                                body_viewport,
                                show_latest_log,
                            );
                            let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
                            let escape = ui.input(|input| input.key_pressed(egui::Key::Escape));
                            if escape {
                                name_editing = None;
                                name_buffer.clear();
                            } else if enter || lost_focus {
                                // 3FUI `AfterLabelEdit`：原样写回，允许空名（展示回退输入文件名）。
                                if name_buffer != task.name {
                                    pending.command(QueueUiCommand::Rename {
                                        id: task.id.clone(),
                                        name: name_buffer.clone(),
                                    });
                                }
                                name_editing = None;
                                name_buffer.clear();
                            }
                        } else {
                            let name_bottom = cell_main_line(theme, ui, |ui| {
                                let label = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&task.name).color(row_color),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                                #[cfg(feature = "e2e")]
                                crate::e2e::record_control(
                                    &format!("queue.name.{index}"),
                                    label.rect,
                                );
                                name_hit = Some(label.rect);
                                label.rect.bottom()
                            });
                            bottom_line = render_task_bottom_line(
                                ui,
                                theme,
                                task,
                                name_bottom + 1.0,
                                row_rect,
                                body_viewport,
                                show_latest_log,
                            );
                        }
                    },
                );
            });

            // 状态。
            row.col(|ui| {
                cell_main_line(theme, ui, |ui| {
                    // 圆点与状态文字同在主行带内垂直居中。圆点画在左内边距内（不外挤
                    // 文字宽度）：默认列宽 70 下「正在处理」需 48px，文字从内容左缘
                    // +8px 起才能完整显示（修复前从 +16px 起会被截断成「正在…」）。
                    let band = ui.max_rect();
                    ui.painter().circle_filled(
                        egui::pos2(band.left() + 3.5, band.center().y),
                        3.0,
                        row_color,
                    );
                    ui.add_space(8.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(task.state.label())
                                .size(theme.font_small)
                                .color(row_color),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            });

            // 进度。
            row.col(|ui| {
                let progress_text = snapshot
                    .progress_texts
                    .get(&task.id)
                    .map(String::as_str)
                    .unwrap_or("");
                cell_main_line(theme, ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format_progress_text(task, progress_text))
                                .size(theme.font_small)
                                .color(row_color),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            });

            // 效率（断开任务清空，3FUI `:25`）。
            row.col(|ui| {
                cell_main_line(theme, ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format_speed_text(task))
                                .size(theme.font_small)
                                .color(row_color),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            });

            // 大小 / 预估（实际超输入红、预估超输入黄、否则整行色）。
            row.col(|ui| {
                let estimate_over = snapshot.estimate_size_over_input.contains(&task.id);
                cell_main_line(theme, ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format_size_estimate(task))
                                .size(theme.font_small)
                                .color(size_color(*theme, task, row_color, estimate_over)),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            });

            // 质量（完成/停止/错误清空）。
            row.col(|ui| {
                cell_main_line(theme, ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format_quality_text(task))
                                .size(theme.font_small)
                                .color(row_color),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            });

            // 比特率（断开任务清空，3FUI `:30`）。
            row.col(|ui| {
                cell_main_line(theme, ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format_bitrate_text(task))
                                .size(theme.font_small)
                                .color(row_color),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            });

            // 剩余 / 已用（3FUI 文本；完成显示「耗时 …」）。
            row.col(|ui| {
                cell_main_line(theme, ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format_remaining_elapsed(task))
                                .size(theme.font_small)
                                .color(row_color),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            });

            // 行交互：单击选择、双击行为、右键菜单、拖动排序。
            let row_pointer = row_pointer.expect("名称列应创建整行透明交互层");
            // egui_extras 的单元格响应覆盖整列（含高亮卡左右两侧的 gutter），行级响应不能用
            // `response.rect` 当行命中区；这里统一用指针是否落在高亮卡 `card_rect` 内把关，
            // 使卡片之外、仍在表体矩形内的侧边空白按「表体空白」处理（单击清选、拖动框选、
            // 右键不弹行菜单、悬停不高亮行），卡片之内（含列间隙）仍是行点击。
            let response = row.response().union(row_pointer);
            let pointer = ctx.input(|input| input.pointer.interact_pos());
            let pointer_in_card = pointer.is_some_and(|pos| card_rect.contains(pos));
            let press_origin_in_card = ctx
                .input(|input| input.pointer.press_origin())
                .or(pointer)
                .is_some_and(|pos| card_rect.contains(pos));
            // 底行超出整行可用宽度被省略时，复用整行响应在底行区域内提供完整原文 tooltip
            // （不新增控件，不截击整行悬停/选择/拖动）。
            let response = if let Some(hit) = bottom_line.as_ref()
                && hit.elided
                && response.hovered()
                && pointer.is_some_and(|pointer| hit.rect.contains(pointer))
            {
                response.on_hover_text(hit.full_text.clone())
            } else {
                response
            };
            // 悬停态记录给下一帧自绘行高亮卡片用（与 egui_extras 的悬停判定同一滞后节奏）。
            // 只覆盖命中的行：未被悬停的行不能把已命中的 id 清掉；侧边空白不算悬停行。
            if response.hovered() && pointer_in_card {
                hovered_task_next = Some(task.id.clone());
            }
            // 键盘焦点只由键盘导航/Tab 建立（行级焦点控件）；鼠标单击/双击**不**请求焦点，
            // 因此不会出现鼠标点到的列持有键盘焦点的列级焦点框（且全局不再绘制焦点环）。
            let row_focus = row_focus.expect("名称列应创建行级键盘焦点控件");
            if page.kb_pending_focus == Some(index) {
                row_focus.request_focus();
                page.kb_pending_focus = None;
            }
            if row_focus.has_focus() {
                kb_focused_row = Some(index);
                kb_focused_id = ctx.memory(|memory| memory.focused());
            }
            kb_visible = Some(match kb_visible {
                Some((first, last)) => (first.min(index), last.max(index)),
                None => (index, index),
            });
            if response.clicked()
                && !response.double_clicked()
                && name_editing.as_deref() != Some(task.id.as_str())
                && pointer_in_card
            {
                let pointer = ctx.input(|input| input.pointer.interact_pos());
                let name_clicked =
                    pointer.is_some_and(|pos| name_hit.is_some_and(|rect| rect.contains(pos)));
                let was_selected = is_selected;
                let (next, next_anchor) = apply_selection_click(
                    &selected,
                    anchor.as_ref(),
                    &ids,
                    index,
                    modifiers.ctrl || modifiers.command,
                    modifiers.shift,
                );
                selected = next;
                anchor = next_anchor;
                if should_begin_inline_rename(was_selected, name_clicked, modifiers) {
                    // 3FUI 「慢速点击重命名」：已选中行再次单击任务名进入内联编辑；
                    // 原生选择仍先结算（多选收拢等），修饰键点击不会进入编辑。
                    name_editing = Some(task.id.clone());
                    name_buffer = task.name.clone();
                    name_edit_click_pending = true;
                }
            }
            if response.drag_started() && press_origin_in_card {
                // 3FUI 允许开始拖动；释放时若运行中任务位置会变化再提示不能排序。
                dragging = Some(task.id.clone());
            }
            // 编辑态的内联 TextEdit 会盖住整行响应：只有“进入编辑的那次快速
            // 双击窗口”或编辑框外的双击才允许用全局双击状态补齐行双击动作；
            // 编辑框内稍后的双击必须留给 TextEdit 做选词，不能退出编辑或打开
            // 参数/日志。
            let editing_this_task = name_editing.as_deref() == Some(task.id.as_str());
            let pointer_inside_edit = editing_this_task
                && pointer.is_some_and(|pos| name_hit.is_some_and(|rect| rect.contains(pos)));
            let global_double_clicked = ctx.input(|input| {
                input
                    .pointer
                    .button_double_clicked(egui::PointerButton::Primary)
            });
            let row_double_clicked = if pointer_inside_edit && !name_edit_click_pending {
                // 编辑框内的普通双击属于文本选词；只有进入编辑的那次快速双击
                // 窗口仍打开时才按行双击处理。
                false
            } else {
                response.double_clicked()
                    || (editing_this_task
                        && global_double_clicked
                        && (name_edit_click_pending || !pointer_inside_edit))
            };
            if row_double_clicked && pointer_in_card {
                // WinForms 双击前会先选中该行；同步选择，避免随后日志窗口同步到旧选中任务。
                selected = HashSet::from([task.id.clone()]);
                anchor = Some(task.id.clone());
                // 快速双击的第一击可能已经落入慢速点击重命名；双击必须以动作
                // （打开参数/日志/输出）为准，退出内联编辑，不能残留编辑态。
                name_editing = None;
                name_buffer.clear();
                name_edit_click_pending = false;
                // 3FUI `ItemDoubleClick`：完成→默认程序打开输出；未处理→查看参数；其它→任务日志。
                match task.state {
                    QueueTaskState::Completed => {
                        if let Some(path) = &task.output_path {
                            pending.open_path = Some(path.clone());
                        }
                    }
                    QueueTaskState::Pending => {
                        pending.open_params = Some(task.id.clone());
                    }
                    _ => {
                        pending.open_log = Some(task.id.clone());
                    }
                }
            }
            // 右键未选中行时先选中该行，再按「当前选中任务」弹菜单。
            if response.secondary_clicked() && pointer_in_card {
                let next = selection_for_context_click(&selected, &task.id);
                if next != selected {
                    selected = next;
                    anchor = Some(task.id.clone());
                }
            }
            // 右键菜单只在卡片内起手时打开（或菜单已打开时继续渲染，避免指针移到菜单项
            // 后菜单消失）；侧边空白右键不弹所在行的菜单。
            let secondary_in_card = response.secondary_clicked() && pointer_in_card;
            if secondary_in_card || response.context_menu_opened() {
                response.context_menu(|ui| {
                    queue_row_context_menu(ui, snapshot, &selected, page, pending);
                });
            }
            // Shift+F10 / 菜单键：在键盘焦点行上打开同一份上下文菜单；打开后每帧持续渲染，
            // 菜单关闭（点击别处/Esc）时清除行号。
            if page.kb_menu_row == Some(index) {
                // 键盘触发没有鼠标指针位置，用 `menu`（锚定行矩形）+ `open_bool`（本页维护
                // 开关）而不是 `context_menu`（锚定鼠标位置，键盘打开时拿不到位置会不显示）。
                let mut open = page.kb_menu_open;
                egui::Popup::menu(&response)
                    .open_bool(&mut open)
                    .show(|ui| {
                        queue_row_context_menu(ui, snapshot, &selected, page, pending);
                    });
                page.kb_menu_open = open;
                if !open {
                    page.kb_menu_row = None;
                }
            }
        });
    });
    crate::wheel::record_scroll_target(
        ui,
        &body_output,
        crate::wheel::TargetKind::Rows,
        theme.table_row_height,
    );
    // ScrollArea 的 inner_rect 才是扣除滚动槽后的真实表体命中区；空白单击清选用它，
    // 表头/滚动条/表外区域不触发。框选仍使用同一可见内容区。
    let body_rect = body_output.inner_rect.intersect(egui::Rect::from_min_max(
        egui::pos2(table_area.left(), body_output.inner_rect.top()),
        egui::pos2(
            (table_area.right() - scroll_reserve).max(table_area.left()),
            body_output.inner_rect.bottom(),
        ),
    ));
    crate::table_layout::restore_visuals(ui, saved_visuals);
    // 表头内部 N-1 条分隔线手柄：仅表头内起拖、可离开表头继续、释放提交一次；
    // 窗口宽变化只由布局求解归一化，不在这里落盘。
    let resize = crate::table_layout::handle_header_resize(
        ui,
        layout_id,
        &mut page.column_layout,
        &specs,
        band,
        ui_spacing_x,
    );
    if let Some(committed) = resize.committed
        && let Ok(widths) = <[f32; 8]>::try_from(committed)
    {
        queue_store_column_widths(&ctx, page.data_root.as_deref(), widths);
    }

    // 跨帧保存键盘焦点状态（下一帧在创建行之前消费按键）。
    page.kb_focused_row = kb_focused_row;
    page.kb_focused_id = kb_focused_id;
    if let Some(visible) = kb_visible {
        page.kb_visible = Some(visible);
    }
    if page.kb_pending_focus.is_some() && kb_scroll_to.is_none() {
        // 目标行既不可见也没有滚动请求：放弃待聚焦行，避免之后误抢焦点。
        page.kb_pending_focus = None;
    }

    // 拖动插入指示线 + 释放时排序（前景层绘制，避免被表格裁剪）。
    if let Some(drag_id) = &dragging {
        if let Some(pointer) = ui.input(|input| input.pointer.hover_pos())
            && let Some(target) = row_rects
                .iter()
                .position(|rect| rect.y_range().contains(pointer.y))
        {
            let rect = row_rects[target];
            let y = if pointer.y < rect.center().y {
                rect.top()
            } else {
                rect.bottom()
            };
            let painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("queue-drag-insert-line"),
            ));
            // 插入线仍横跨整个表体内容宽（含高亮卡两侧 gutter），与改动前一致。
            painter.hline(
                egui::Rangef::new(
                    table_area.left(),
                    (table_area.right() - scroll_reserve).max(table_area.left()),
                ),
                y,
                egui::Stroke::new(2.0, theme.accent),
            );
        }
        if ui.input(|input| input.pointer.any_released()) {
            if let Some(pointer) = ui.input(|input| input.pointer.hover_pos())
                && let Some(target) = row_rects
                    .iter()
                    .position(|rect| rect.y_range().contains(pointer.y))
                && let Some(from) = ids.iter().position(|id| id == drag_id)
            {
                let mut order = ids.clone();
                let moved = order.remove(from);
                order.insert(target.min(order.len()), moved);
                if reorder_preserves_locked_positions(&snapshot.tasks, &order) {
                    pending.command(QueueUiCommand::ReorderAll(order));
                } else {
                    // 3FUI `ItemOrderChanged`：失败提示并刷新整表。
                    pending.prompt = Some("运行中的任务不能排序".to_owned());
                }
            }
            dragging = None;
        }
    }
    // ---- 框选（rubber band）----
    // 手势分流：行上按下 = 拖动排序（上一段），表格空白区按下拖动 = 框选多选。
    if body_rect.is_positive() {
        update_band_selection(
            ui,
            &mut page.band,
            body_rect,
            &row_rects,
            &ids,
            &mut selected,
            &mut anchor,
            theme,
        );
    }
    page.table_rect = Some(ui.max_rect());
    page.table_column_rects = column_rects;
    page.table_row_rects = row_rects;
    page.hovered_task = hovered_task_next;
    page.selected = selected;
    page.anchor = anchor;
    page.name_editing = name_editing;
    page.name_buffer = name_buffer;
    page.name_edit_click_pending = page.name_editing.is_some() && name_edit_click_pending;
    page.dragging = dragging;
}

/// 自绘队列行高亮卡片（选中/悬停）：3FUI 官方行高亮是带圆角的浅色块（截图实测半径 12px），
/// 不画内框/列框、不外扩填满列间隙。
///
/// 不用单元格 `ui.painter()`：egui_extras 把每个单元格的 painter clip 到单列，
/// 跨列/跨间隙的填充会被裁掉。这里取整层 painter（与表格同层，形状按调用顺序叠放：在
/// 名称列内容之前画，位于本行文字之下），再与表格主体可见区相交裁剪（滚出视口不画）。
fn paint_queue_row_highlight(
    ui: &egui::Ui,
    row_rect: egui::Rect,
    body_viewport: egui::Rect,
    fill: egui::Color32,
    radius: u8,
) {
    if !row_rect.is_positive() || !body_viewport.is_positive() {
        return;
    }
    ui.ctx()
        .layer_painter(ui.layer_id())
        .with_clip_rect(body_viewport)
        .rect_filled(row_rect, egui::CornerRadius::same(radius), fill);
}

/// 框选手势：表格空白区按下主键拖动 → 选中与框选矩形相交的行；Ctrl/Shift 追加。
///
/// - 起点必须在表体可见矩形内、且不在任何行高亮卡矩形中（高亮卡外的侧边 gutter 视为
///   表体空白；高亮卡内——含列间隙——拖动仍是行排序或行点击）；
/// - 拖动距离超过 [`QUEUE_BAND_MIN_DRAG`] 才进入框选；未超过即纯单击，在空白区释放时清选；
/// - 框选矩形画在前景层，不会被表格裁剪；释放即结束框选（选择结果保留）。
#[allow(clippy::too_many_arguments)]
fn update_band_selection(
    ui: &egui::Ui,
    band: &mut Option<BandSelect>,
    body_rect: egui::Rect,
    row_rects: &[egui::Rect],
    ids: &[String],
    selected: &mut HashSet<String>,
    anchor: &mut Option<String>,
    theme: &Theme,
) {
    let (pointer, pressed, down, released, modifiers) = ui.input(|input| {
        (
            input.pointer.interact_pos(),
            input.pointer.primary_pressed(),
            input.pointer.primary_down(),
            input.pointer.any_released(),
            input.modifiers,
        )
    });
    let table_layer = ui.layer_id();
    let on_table_layer = |pos: egui::Pos2| ui.ctx().layer_id_at(pos) == Some(table_layer);
    if pressed
        && band.is_none()
        && let Some(pos) = pointer
        && on_table_layer(pos)
        && body_rect.contains(pos)
        && !row_rects.iter().any(|rect| rect.contains(pos))
    {
        let base = if modifiers.ctrl || modifiers.command || modifiers.shift {
            selected.clone()
        } else {
            HashSet::new()
        };
        *band = Some(BandSelect::new(pos, base));
    }
    let Some(state) = band.as_mut() else {
        return;
    };
    if down && let Some(pos) = pointer {
        state.update(pos);
    }
    if state.moved {
        *selected = band_selection(&state.base, ids, row_rects, state.rect);
        if let Some(first) = ids.iter().find(|id| selected.contains(*id)) {
            *anchor = Some(first.clone());
        }
        let painter = ui.ctx().layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("queue-band-select"),
        ));
        painter.rect_filled(
            state.rect,
            egui::CornerRadius::ZERO,
            theme.accent.gamma_multiply(0.18),
        );
        painter.rect_stroke(
            state.rect,
            egui::CornerRadius::ZERO,
            egui::Stroke::new(1.0, theme.accent),
            egui::StrokeKind::Inside,
        );
    }
    if released || !down {
        let moved = state.moved;
        let released_on_table_blank = pointer.is_some_and(|pos| {
            on_table_layer(pos)
                && body_rect.contains(pos)
                && !row_rects.iter().any(|rect| rect.contains(pos))
        });
        if released && !moved && released_on_table_blank {
            // 表体项目区空白处的纯主键单击（无拖动）取消当前选中；空白区拖动仍走框选。
            selected.clear();
            *anchor = None;
        }
        *band = None;
    }
}

// ---- 快捷键 / 拖放 ----

/// Enter/Delete/Space/Ctrl+A/Esc 快捷键（无文本焦点时生效）。
fn handle_shortcuts(
    ctx: &egui::Context,
    snapshot: &QueueUiSnapshot,
    page: &mut QueuePageState,
    pending: &mut Pending,
) {
    let focused = ctx.memory(|memory| memory.focused().is_some());
    if page.name_editing.is_some() || focused {
        return;
    }
    let (ctrl_a, escape) = ctx.input(|input| {
        (
            input.modifiers.ctrl && input.key_pressed(egui::Key::A),
            input.key_pressed(egui::Key::Escape),
        )
    });
    if ctrl_a {
        page.selected = snapshot.tasks.iter().map(|task| task.id.clone()).collect();
        return;
    }
    if escape {
        page.selected.clear();
        page.dragging = None;
        page.band = None;
        return;
    }
    let shortcuts = ctx.input(|input| {
        [
            (QueueShortcut::Enter, input.key_pressed(egui::Key::Enter)),
            (QueueShortcut::Space, input.key_pressed(egui::Key::Space)),
            (QueueShortcut::Delete, input.key_pressed(egui::Key::Delete)),
        ]
    });
    for (shortcut, pressed) in shortcuts {
        if pressed
            && let Some(command) = shortcut_command(shortcut, &page.selected, &snapshot.tasks)
        {
            pending.command(command);
        }
    }
}

/// 无头/容器/强制自研/浏览器模式：打开内置文件选择器（任务管理菜单「添加文件到队列」）。
/// 浏览器端 `FilePicker` 经已安装的 `FileSource` 读取服务端媒体根（`/fs/roots` +
/// `/fs/list`），`default_start_dir` 返回首个媒体根，`with_data_dir` 在远程模式无效。
fn open_internal_queue_picker(state: &AppState, page: &mut QueuePageState) {
    if page.picker.is_some() {
        return;
    }
    page.picker = Some(
        FilePicker::new(FilePickerMode::OpenFiles, FilePicker::default_start_dir())
            .with_data_dir(state.data.root.clone()),
    );
}

/// 渲染队列页内置文件选择器并在确认后提交批量添加（仅强制自研策略下会打开）。
fn poll_queue_picker(
    page: &mut QueuePageState,
    ctx: &egui::Context,
    theme: &Theme,
    state: &mut AppState,
) {
    let Some(mut picker) = page.picker.take() else {
        return;
    };
    match picker.show(ctx, theme) {
        FilePickerAction::Open => page.picker = Some(picker),
        FilePickerAction::Cancelled => {}
        FilePickerAction::Confirmed(outcome) => {
            let paths: Vec<String> = outcome
                .paths
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            if !paths.is_empty() {
                let _ = submit_queue_batch(state, paths);
            }
        }
    }
}

/// 队列来源异步批量提交：任务管理菜单/队列表格拖放/窗口拖入共用。
///
/// - 已存在队列来源 pending（`state.queue_add_pending()`）时消费本次操作但不重复提交，
///   仅提示稍候（防重入；菜单项/拖放同时禁用）；
/// - 无桥时返回 `false` 且不提示（调用方决定回退准备列表/提示引擎不可用）；
/// - 路径为空返回 `false`；预设无法序列化等失败展示共享错误提示并返回 `true`
///   （已消费，避免误入准备列表）。
pub(crate) fn submit_queue_batch_with(
    state: &mut AppState,
    bridge: Option<&dyn QueueBridge>,
    paths: Vec<String>,
) -> bool {
    if paths.is_empty() {
        return false;
    }
    if state.queue_add_pending() {
        let anchor = state.queue_list_anchor;
        state.notify_timed_at(
            NotificationLevel::Info,
            anchor,
            crate::state::BATCH_ADD_PENDING_TIP,
            crate::state::BATCH_ADD_PENDING_TIP_TTL,
        );
        return true;
    }
    let Some(bridge) = bridge else {
        return false;
    };
    match state.start_batch_add(bridge, QueueBatchOrigin::Queue, paths, false) {
        Ok(_) => true,
        Err(message) => {
            let anchor = state.queue_list_anchor;
            state.notify_timed_at(
                NotificationLevel::Error,
                anchor,
                crate::state::batch_add_failure_tip(&message),
                crate::state::BATCH_ADD_FAILURE_TIP_TTL,
            );
            true
        }
    }
}

/// 队列来源异步提交（取全局桥；无桥时提示队列引擎不可用）。
fn submit_queue_batch(state: &mut AppState, paths: Vec<String>) -> bool {
    let bridge_handle = bridge();
    if bridge_handle.is_none() {
        let anchor = state.queue_list_anchor;
        state.notify_timed_at(
            NotificationLevel::Error,
            anchor,
            crate::state::BATCH_ADD_ENGINE_UNAVAILABLE_TIP,
            crate::state::BATCH_ADD_FAILURE_TIP_TTL,
        );
        return false;
    }
    submit_queue_batch_with(state, bridge_handle.as_deref(), paths)
}

/// 拖文件到队列表格 → 异步批量提交（Queue 来源）。
///
/// 正常应用窗口拖放先由 app 层 `drop_into_queue` 消费；此路径用于嵌入/直接渲染场景。
fn handle_dropped_files(ctx: &egui::Context, page: &mut QueuePageState, state: &mut AppState) {
    let dropped = ctx.input(|input| input.raw.dropped_files.clone());
    if dropped.is_empty() {
        return;
    }
    let pointer = ctx.input(|input| input.pointer.hover_pos());
    let over_table = pointer
        .zip(page.table_rect)
        .is_some_and(|(pointer, rect)| rect.contains(pointer));
    if !over_table {
        return;
    }
    let paths: Vec<String> = dropped
        .into_iter()
        .map(|file| file.path().to_path_buf())
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if paths.is_empty() {
        return;
    }
    // 无桥（截图/演示/嵌入）时不提示：完整应用里 app 已回退到准备列表路径。
    if let Some(bridge_handle) = bridge() {
        let _ = submit_queue_batch_with(state, Some(bridge_handle.as_ref()), paths);
        page.invalidate_snapshot();
    }
}

// ---- 动作执行 / 窗口 ----

/// 发起一次复制并把反馈纳入队列页：同步结果立即提示；异步剪贴板待确认
/// （`Pending` 时不显示成功/失败，确认后由 [`poll_pending_copy_feedback`] 通知）。
fn dispatch_copy(
    state: &mut AppState,
    page: &mut QueuePageState,
    ctx: &egui::Context,
    text: &str,
    anchor: Option<egui::Rect>,
    success: String,
) {
    let mut feedback = crate::remote::browser::CopyFeedback::default();
    match feedback.begin(ctx, text) {
        crate::remote::browser::CopyProgress::Done(Ok(())) => {
            notify_locate(state, anchor, NotificationLevel::Info, success);
        }
        crate::remote::browser::CopyProgress::Done(Err(notice)) => {
            notify_locate(state, anchor, NotificationLevel::Error, notice);
        }
        crate::remote::browser::CopyProgress::Pending => {
            page.pending_copies.push(QueuePendingCopy {
                feedback,
                anchor,
                success,
            });
        }
    }
}

/// 轮询待确认的浏览器剪贴板结果：仅在确认完成后显示成功或失败通知。
fn poll_pending_copy_feedback(state: &mut AppState, page: &mut QueuePageState) {
    let mut index = 0;
    while index < page.pending_copies.len() {
        match page.pending_copies[index].feedback.poll() {
            crate::remote::browser::CopyProgress::Pending => index += 1,
            crate::remote::browser::CopyProgress::Done(result) => {
                let pending = page.pending_copies.remove(index);
                match result {
                    Ok(()) => notify_locate(
                        state,
                        pending.anchor,
                        NotificationLevel::Info,
                        pending.success,
                    ),
                    Err(notice) => {
                        notify_locate(state, pending.anchor, NotificationLevel::Error, notice)
                    }
                }
            }
        }
    }
}

/// 执行本帧收集的动作。
fn apply_pending(
    state: &mut AppState,
    ctx: &egui::Context,
    page: &mut QueuePageState,
    pending: Pending,
    snapshot: &QueueUiSnapshot,
    cmd_tx: &Sender<UiCommand>,
) {
    if let Some(text) = pending.copy_text
        && !text.trim().is_empty()
    {
        // 同步（原生/同步 fallback）立即提示；浏览器异步剪贴板待确认后才提示成功/失败。
        let notice = copy_commands_notice(pending.copy_count.unwrap_or(1));
        dispatch_copy(state, page, ctx, &text, pending.copy_anchor, notice);
    }
    if let Some(message) = pending.prompt {
        state.info(message);
    }
    if let Some(paths) = pending.web_locate_copy_paths {
        if paths.is_empty() {
            notify_locate(
                state,
                pending.locate_anchor,
                NotificationLevel::Info,
                "没有可复制的路径".to_owned(),
            );
        } else {
            let text = paths.join("\n");
            let success = format!("已复制 {} 个路径", paths.len());
            dispatch_copy(state, page, ctx, &text, pending.locate_anchor, success);
        }
    }
    if let Some(targets) = pending.web_locate_downloads {
        if targets.is_empty() {
            notify_locate(
                state,
                pending.locate_anchor,
                NotificationLevel::Info,
                "没有可下载的输出文件".to_owned(),
            );
        } else {
            match crate::remote::browser::download_targets(&targets) {
                Ok(count) => notify_locate(
                    state,
                    pending.locate_anchor,
                    NotificationLevel::Info,
                    format!("已开始下载 {count} 个文件"),
                ),
                Err(notice) => notify_locate(
                    state,
                    pending.locate_anchor,
                    NotificationLevel::Error,
                    notice,
                ),
            }
        }
    }
    if let Some(ids) = pending.locate_ids {
        request_locate(
            state,
            ctx,
            page,
            snapshot,
            ids,
            pending.locate_mode,
            cmd_tx,
            pending.locate_anchor,
        );
    }
    if let Some(path) = pending.open_path {
        open_output_file(state, &path);
    }
    if let Some(id) = pending.open_log {
        let created = page.log_view.open_task(id.clone());
        page.log_synced_selection = Some(id.clone());
        // 只有新开 Tab 或日志尚未订阅时才请求；重复打开已加载 Tab 保持订阅计数不变。
        let needs_request = created || !snapshot.logs.contains_key(&id);
        if needs_request && send_command(QueueUiCommand::RequestLog(id.clone())) {
            // 已在打开的 Tab 中；标记已请求，避免日志窗同帧重复请求。
            page.log_view.mark_load_requested(&id);
            page.invalidate_snapshot();
        }
    }
    if let Some(id) = pending.open_params {
        page.params_view.open_task(id);
    }
    for command in pending.commands {
        if send_command(command) {
            page.invalidate_snapshot();
        } else {
            state.info(crate::state::BATCH_ADD_ENGINE_UNAVAILABLE_TIP);
        }
    }
}

/// 响应定位请求（工具条「定位」/右键「定位输入」「定位输出」）。
///
/// - 分类在 UI 线程完成（只做 `is_file` 判断，轻量）；
/// - 无选中/无目标/进行中/未决确认期间直接给提示或忽略（未决确认期间新请求忽略，
///   避免覆盖确认状态与叠加模态）；
/// - 输出模式存在回退输入时先设 [`QueuePageState::locate_confirm`]，由
///   [`render_locate_confirm`] 等用户确认后再定位；输入模式或无需回退时直接后台定位；
/// - `anchor`：触发「定位」的按钮/菜单项矩形（ExFloatingTip 锚点；`None` = 无触发控件）。
#[allow(clippy::too_many_arguments)]
fn request_locate(
    state: &mut AppState,
    ctx: &egui::Context,
    page: &mut QueuePageState,
    snapshot: &QueueUiSnapshot,
    ids: Vec<String>,
    mode: LocateMode,
    cmd_tx: &Sender<UiCommand>,
    anchor: Option<egui::Rect>,
) {
    if page.locate_in_flight {
        notify_locate(
            state,
            anchor,
            NotificationLevel::Info,
            "正在定位，请稍候".to_owned(),
        );
        return;
    }
    if page.locate_confirm.is_some() {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let plan = plan_locate(snapshot, &ids, mode, |path| {
        std::path::Path::new(path).is_file()
    });
    #[cfg(target_arch = "wasm32")]
    let plan = plan_locate(snapshot, &ids, mode, |_| {
        // 浏览器没有本机文件可定位；改为复制路径/媒体根内下载。
        false
    });
    match plan {
        LocatePlan::Notice { level, message } => notify_locate(state, anchor, level, message),
        LocatePlan::Confirm(mut confirm) => {
            confirm.anchor = anchor;
            page.locate_confirm = Some(confirm);
        }
        LocatePlan::Spawn(targets) => {
            spawn_locate(state, ctx, page, targets, mode, anchor, cmd_tx);
        }
    }
}

/// 锚定到触发控件（有锚点）或普通通知（无触发控件）。
fn notify_locate(
    state: &mut AppState,
    anchor: Option<egui::Rect>,
    level: NotificationLevel,
    message: String,
) {
    match anchor {
        Some(rect) => state.notify_at(level, rect, message),
        None => state.notify(level, message),
    }
}

/// 取出/结算等待中的定位确认：确认→输出+回退输入；取消→仅已有输出
/// （为空则不定位、不再提示）。返回 `None` 表示不启动定位。
fn take_locate_confirm(
    page: &mut QueuePageState,
    confirmed: bool,
) -> Option<(LocateTargets, LocateMode, Option<egui::Rect>)> {
    let confirm = page.locate_confirm.take()?;
    let targets = if confirmed {
        confirm.targets
    } else {
        LocateTargets {
            inputs: Vec::new(),
            ..confirm.targets
        }
    };
    if targets.is_empty() {
        None
    } else {
        Some((targets, confirm.mode, confirm.anchor))
    }
}

/// 每帧渲染输出模式回退确认（复用共享 [`widgets::show_confirm_modal`]；`ConfirmAction::None`，
/// 在队列页本地处理返回值，不依赖全局确认分发）。
///
/// 全局确认/错误/信息模态同帧存在时让位（共享模态使用固定 Id，避免同帧叠加）。
fn render_locate_confirm(
    state: &mut AppState,
    ctx: &egui::Context,
    page: &mut QueuePageState,
    cmd_tx: &Sender<UiCommand>,
) {
    let Some((title, prompt)) = page
        .locate_confirm
        .as_ref()
        .map(|confirm| (confirm.mode.title().to_owned(), confirm.prompt.clone()))
    else {
        return;
    };
    if state.confirm.is_some()
        || state.error_dialog.is_some()
        || state.message_dialog.is_some()
        || state.notice_guide.is_some()
    {
        return;
    }
    let dialog = ConfirmDialog {
        title,
        message: prompt.message,
        confirm_text: prompt.confirm_text,
        cancel_text: prompt.cancel_text,
        danger: false,
        action: ConfirmAction::None,
    };
    let Some(confirmed) = widgets::show_confirm_modal(ctx, &dialog) else {
        return;
    };
    if let Some((targets, mode, anchor)) = take_locate_confirm(page, confirmed)
        && !page.locate_in_flight
    {
        spawn_locate(state, ctx, page, targets, mode, anchor, cmd_tx);
    }
}

/// 后台定位线程创建失败文案（`定位输入失败：…` / `定位输出失败：…`）。
#[cfg(not(target_arch = "wasm32"))]
fn locate_spawn_failed(mode: LocateMode, error: &std::io::Error) -> String {
    format!("{}失败：{error}", mode.title())
}

/// 后台批量定位：`reveal_many` 在线程执行（D-Bus/打开目录可能慢），结果用现有
/// `UiCommand::Notify` 回填并请求重绘；`locate_in_flight` 防重入，完成后由
/// [`poll_locate_completion`] 清除；线程创建失败立即通知并复位（避免静默）。
fn spawn_locate(
    state: &mut AppState,
    ctx: &egui::Context,
    page: &mut QueuePageState,
    targets: LocateTargets,
    mode: LocateMode,
    anchor: Option<egui::Rect>,
    cmd_tx: &Sender<UiCommand>,
) {
    let paths = targets.paths();
    if paths.is_empty() {
        notify_locate(
            state,
            anchor,
            NotificationLevel::Info,
            "没有可定位的文件".to_owned(),
        );
        return;
    }
    #[cfg(target_arch = "wasm32")]
    {
        // 浏览器不能调用本机文件管理器/启动后台线程：复制路径。
        // 正常入口（队列工具条/右键）已直接走复制路径/下载，这里只作兜底。
        let _ = (mode, cmd_tx);
        let text = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let success = format!("已复制 {} 个路径", paths.len());
        dispatch_copy(state, page, ctx, &text, anchor, success);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let ctx = ctx.clone();
        let cmd_tx = cmd_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-queue-locate".to_owned())
            .spawn(move || {
                let outcome = reveal_many(&paths);
                let text = locate_notice_text(&targets, &outcome, mode);
                let level = locate_notice_level(&targets, &outcome);
                let _ = cmd_tx.send(locate_result_command(level, anchor, text));
                // 完成信号（发送失败也不影响：线程结束时通道断开同样被视为完成）。
                let _ = done_tx.send(());
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => {
                page.locate_in_flight = true;
                page.locate_done = Some(Arc::new(Mutex::new(done_rx)));
            }
            Err(error) => {
                page.locate_in_flight = false;
                page.locate_done = None;
                let message = locate_spawn_failed(mode, &error);
                notify_locate(state, anchor, NotificationLevel::Warning, message);
            }
        }
    }
}

/// 定位完成的回填命令：有触发控件（工具条「定位」/右键「定位输出」）时带锚点。
#[cfg(not(target_arch = "wasm32"))]
fn locate_result_command(
    level: NotificationLevel,
    anchor: Option<egui::Rect>,
    text: String,
) -> UiCommand {
    match anchor {
        Some(rect) => UiCommand::notify_with_anchor(level, rect, text),
        None => UiCommand::Notify {
            level,
            text,
            anchor: None,
        },
    }
}

/// 每帧轮询后台定位是否结束（成功信号或线程丢失）；结束即清除防重入标记。
fn poll_locate_completion(page: &mut QueuePageState) {
    let Some(receiver) = page.locate_done.as_ref().cloned() else {
        return;
    };
    let finished = match receiver.lock() {
        Ok(receiver) => !matches!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ),
        Err(_) => true,
    };
    if finished {
        page.locate_done = None;
        page.locate_in_flight = false;
    }
}

/// 任务输入文件（UI 快照未直接保存输入路径时从命令行/输出路径无法还原，使用扩展字段）。
fn task_input_path(snapshot: &QueueUiSnapshot, id: &str) -> Option<String> {
    snapshot.input_paths.get(id).cloned()
}

/// 已完成任务双击：原生用系统默认程序打开输出文件(Linux `xdg-open`)；Web 不能启动
/// 本机程序，输出在媒体根内时改为下载，否则保留中性提示。
fn open_output_file(state: &mut AppState, path: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        let roots = crate::pages::prepare::remote_media_roots().unwrap_or_default();
        if crate::file_picker::is_within_media_roots(&roots, std::path::Path::new(path)) {
            let target = crate::remote::browser::media_download_target(path);
            match crate::remote::browser::download_targets(std::slice::from_ref(&target)) {
                Ok(_) => state.info(format!("已开始下载 {}", target.filename)),
                Err(error) => state.error(error),
            }
        } else {
            state.error("无法打开文件；请使用下载或复制路径".to_owned());
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let path = std::path::Path::new(path);
        if !path.is_file() {
            return;
        }
        if let Err(error) = spawn_default_program(path) {
            state.error(format!("打开输出文件失败：{error}"));
        }
    }
}

#[cfg(unix)]
fn spawn_default_program(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new("xdg-open")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()?;
    let _ = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-open-output-reaper".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(windows)]
fn spawn_default_program(path: &std::path::Path) -> std::io::Result<()> {
    ffmpegfreeui_rs_platform::paths::open_file(path).map_err(std::io::Error::other)
}

#[cfg(all(not(unix), not(windows), not(target_arch = "wasm32")))]
fn spawn_default_program(path: &std::path::Path) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
}

/// 渲染任务日志窗口、查看参数窗口与定位提示。
fn render_windows(
    ctx: &egui::Context,
    theme: &Theme,
    snapshot: &QueueUiSnapshot,
    page: &mut QueuePageState,
    state: &mut AppState,
) {
    // 快照任务名 → Tab 标题（新建 Tab 立即显示任务名，重命名即时刷新）。
    page.log_view.sync_task_names(
        snapshot
            .tasks
            .iter()
            .map(|task| (task.id.as_str(), task.name.as_str())),
    );
    let was_open = page.log_was_open;
    // Web 端 `/tasks` DTO 无性能计数字段，静默隐藏计数器行（不附说明）；
    // 原生仍按 `queue.log_performance` 显示/隐藏（并保留原有导出/选择行为）。
    #[cfg(target_arch = "wasm32")]
    let log_outcome = queue_log::show_with_logs_web(
        ctx,
        *theme,
        &mut page.log_view,
        &snapshot.logs,
        &snapshot.current_stages,
    );
    #[cfg(not(target_arch = "wasm32"))]
    let log_outcome = queue_log::show_with_logs(
        ctx,
        *theme,
        &mut page.log_view,
        &snapshot.logs,
        &snapshot.current_stages,
        state.settings.queue.log_performance,
    );
    // 关闭单个 Tab → 停止该任务日志推送（其它 Tab 不受影响）。
    for task_id in &log_outcome.closed_tasks {
        let _ = send_command(QueueUiCommand::CloseLogTask(task_id.clone()));
        page.invalidate_snapshot();
    }
    // 激活 Tab 尚无数据 → 请求加载（关闭同帧的 Tab 不再请求）。
    for task_id in &log_outcome.load_requests {
        if page
            .log_view
            .tabs()
            .iter()
            .any(|tab| tab.task_id() == task_id)
        {
            let _ = send_command(QueueUiCommand::RequestLog(task_id.clone()));
            page.invalidate_snapshot();
        }
    }
    if log_outcome.closed || (was_open && !page.log_view.open) {
        // 窗口关闭（X 或关闭最后一个 Tab）→ 停止全部日志推送。
        let _ = send_command(QueueUiCommand::CloseLog);
        page.log_synced_selection = None;
        page.invalidate_snapshot();
    }
    page.log_was_open = page.log_view.open;

    let target_params_id = page.params_view.task_id.clone();
    let task = target_params_id
        .as_deref()
        .and_then(|id| task_by_id(snapshot, id));
    // 查看参数 wasm 数据来源：打开窗口但任务尚无参数总览时，经桥请求
    // `GET /tasks/{id}`（桥/模型去重；失败后需重新打开或切换任务再试）。
    if page.params_view.open {
        if let (Some(id), Some(task)) = (target_params_id.as_deref(), task)
            && task_needs_detail(task)
        {
            if page.params_detail_requested.as_deref() != Some(id) {
                if let Some(bridge_handle) = bridge() {
                    bridge_handle.request_task_detail(id);
                    page.params_detail_requested = Some(id.to_owned());
                    // Detail arrives asynchronously through the bridge cache;
                    // drop the throttled snapshot so the next frame picks it up.
                    page.invalidate_snapshot();
                }
            } else {
                // The detail request was sent for this open window: keep the
                // page snapshot fresh until the overview is populated.
                page.invalidate_snapshot();
            }
        }
    } else {
        page.params_detail_requested = None;
    }
    let outcome = queue_view_params::show(ctx, *theme, &mut page.params_view, task);
    if let Some(notice) = outcome.notice {
        // 浏览器剪贴板拒绝/不可用时显示可见通知（原生无 BrowserOps 时回退 egui 复制）。
        state.notify(NotificationLevel::Error, notice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TaskSummary;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn task(id: &str, state: QueueTaskState) -> QueueTaskUi {
        let mut task = QueueTaskUi {
            id: id.to_owned(),
            name: format!("任务 {id}"),
            state,
            ..QueueTaskUi::default()
        };
        task.can_start = state == QueueTaskState::Pending;
        task.can_pause = state == QueueTaskState::Running;
        task.can_resume = state == QueueTaskState::Paused;
        task.can_stop = matches!(
            state,
            QueueTaskState::Running | QueueTaskState::Paused | QueueTaskState::Error
        );
        task.can_remove = !state.is_active();
        task.can_reset = state.is_finished();
        task.can_sort = !state.is_active();
        task
    }

    fn ids(tasks: &[QueueTaskUi]) -> Vec<String> {
        tasks.iter().map(|task| task.id.clone()).collect()
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn app_state() -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-ui-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        AppState::new(DataPaths::from_root(root), Settings::default())
    }

    #[test]
    fn selection_single_ctrl_shift() {
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Pending),
            task("c", QueueTaskState::Completed),
        ];
        let all = ids(&tasks);
        let empty = HashSet::new();
        let (selection, anchor) = apply_selection_click(&empty, None, &all, 1, false, false);
        assert_eq!(selection, set(&["b"]));
        assert_eq!(anchor.as_deref(), Some("b"));
        let (selection, _) =
            apply_selection_click(&selection, anchor.as_ref(), &all, 2, true, false);
        assert_eq!(selection, set(&["b", "c"]));
        let (selection, _) =
            apply_selection_click(&selection, anchor.as_ref(), &all, 2, true, false);
        assert_eq!(selection, set(&["b"]));
        let (selection, _) =
            apply_selection_click(&set(&["b"]), Some(&"b".to_owned()), &all, 2, false, true);
        assert_eq!(selection, set(&["b", "c"]));
        let (selection, _) =
            apply_selection_click(&empty, Some(&"c".to_owned()), &all, 0, false, true);
        assert_eq!(selection, set(&["a", "b", "c"]));
    }

    #[test]
    fn inline_rename_requires_selected_name_and_no_modifiers() {
        assert!(should_begin_inline_rename(
            true,
            true,
            egui::Modifiers::NONE
        ));
        for modifiers in [
            egui::Modifiers::CTRL,
            egui::Modifiers::SHIFT,
            egui::Modifiers::ALT,
            egui::Modifiers::COMMAND,
            egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
        ] {
            assert!(
                !should_begin_inline_rename(true, true, modifiers),
                "带修饰键 {modifiers:?} 的任务名点击不得进入重命名"
            );
        }
        assert!(
            !should_begin_inline_rename(false, true, egui::Modifiers::NONE),
            "未选中行首次点击只能选择，不能直接改名"
        );
        assert!(
            !should_begin_inline_rename(true, false, egui::Modifiers::NONE),
            "点击任务名之外不得进入改名"
        );
    }

    #[test]
    fn selection_prune_and_order() {
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Running),
        ];
        let mut selection = set(&["a", "b", "gone"]);
        assert!(prune_selection(&mut selection, &tasks));
        assert_eq!(selection, set(&["a", "b"]));
        assert_eq!(selected_ids(&tasks, &selection), vec!["a", "b"]);
        assert!(!prune_selection(&mut selection, &tasks));
    }

    #[test]
    fn shortcut_commands_respect_capabilities() {
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Running),
            task("c", QueueTaskState::Paused),
            task("d", QueueTaskState::Completed),
        ];
        let selection = set(&["a", "b", "c", "d"]);
        assert_eq!(
            shortcut_command(QueueShortcut::Enter, &selection, &tasks),
            Some(QueueUiCommand::Start(vec!["a".to_owned()]))
        );
        assert_eq!(
            shortcut_command(QueueShortcut::Space, &selection, &tasks),
            Some(QueueUiCommand::Pause(vec!["b".to_owned()]))
        );
        let paused_only = set(&["c"]);
        assert_eq!(
            shortcut_command(QueueShortcut::Space, &paused_only, &tasks),
            Some(QueueUiCommand::Resume(vec!["c".to_owned()]))
        );
        assert_eq!(
            shortcut_command(QueueShortcut::Delete, &selection, &tasks),
            // 暂停中的任务属于「执行中」，按 3FUI 规则不可移除。
            Some(QueueUiCommand::Remove(vec!["a".to_owned(), "d".to_owned()]))
        );
        assert_eq!(
            shortcut_command(QueueShortcut::Enter, &HashSet::new(), &tasks),
            None
        );
        let empty_tasks: Vec<QueueTaskUi> = Vec::new();
        assert_eq!(
            shortcut_command(QueueShortcut::Delete, &selection, &empty_tasks),
            None
        );
    }

    #[test]
    fn reorder_guard_rejects_running_and_edges() {
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Running),
            task("c", QueueTaskState::Pending),
        ];
        assert!(can_reorder(&tasks, 0, 2));
        assert!(!can_reorder(&tasks, 0, 0));
        assert!(!can_reorder(&tasks, 0, 1), "目标运行中不可排序");
        assert!(!can_reorder(&tasks, 1, 2), "源运行中不可排序");
        assert!(!can_reorder(&tasks, 0, 9));
    }

    #[test]
    fn set_based_moves_and_locked_positions() {
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Pending),
            task("c", QueueTaskState::Running),
            task("d", QueueTaskState::Pending),
        ];
        // 多选 {b,d} 上移：b 越过 a；d 被运行中的 c 挡住（3FUI 移动任务逐相邻交换）。
        let moved = move_selection(&tasks, &set(&["b", "d"]), -1).expect("应可移动");
        assert_eq!(
            moved,
            vec![
                "b".to_owned(),
                "a".to_owned(),
                "c".to_owned(),
                "d".to_owned()
            ]
        );
        // 含运行中任务的选中集合整体不动（3FUI `移动任务` 前置检查）。
        assert_eq!(move_selection(&tasks, &set(&["c"]), 1), None);
        // 完整顺序若改变运行中任务位置 → 非法。
        assert!(!reorder_preserves_locked_positions(
            &tasks,
            &[
                "b".to_owned(),
                "c".to_owned(),
                "a".to_owned(),
                "d".to_owned()
            ]
        ));
        assert!(reorder_preserves_locked_positions(
            &tasks,
            &[
                "b".to_owned(),
                "a".to_owned(),
                "c".to_owned(),
                "d".to_owned()
            ]
        ));
        // 拖动：a 与 b 交换合法；把 d 拖到 c 前会改变运行中 c 的位置 → 非法。
        assert_eq!(
            dragged_order(&tasks, "a", 1),
            Some(vec![
                "b".to_owned(),
                "a".to_owned(),
                "c".to_owned(),
                "d".to_owned()
            ])
        );
        assert_eq!(dragged_order(&tasks, "d", 2), None);
    }

    /// 收集本帧文本段：（文字, 换行行数, 是否被 max_rows 截断）。
    fn collect_text_galleys(output: &egui::FullOutput) -> Vec<(String, usize, bool)> {
        let mut out = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, usize, bool)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    text.galley.rows.len(),
                    text.galley.elided,
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for shape in &output.shapes {
            walk(&shape.shape, &mut out);
        }
        out
    }

    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
        let mut texts = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn disconnected_hint_bar_renders_full_text_wrapped_in_narrow_window() {
        let ctx = egui::Context::default();
        let theme = Theme::default();
        // 窄窗(420px)也必须完整显示逐字提示：跨整行、自动换行、不 truncate。
        fn render_width(
            ctx: &egui::Context,
            theme: &Theme,
            width: f32,
        ) -> Vec<(String, usize, bool)> {
            let mut galleys = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 400.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    render_disconnected_hint(ui, theme);
                });
                galleys = collect_text_galleys(&output);
                output.textures_delta.clear();
            }
            galleys
        }

        // 窄窗(420px)：逐字提示完整绘制、无 max_rows 截断（不依赖 truncate）。
        let galleys = render_width(&ctx, &theme, 420.0);
        let hint = galleys
            .iter()
            .find(|(text, _, _)| text == DISCONNECTED_HINT)
            .unwrap_or_else(|| panic!("整行提示应完整绘制，实际：{galleys:?}"));
        assert!(!hint.2, "提示不得被 max_rows 截断");
        // 极窄内容区（160px，模拟 420px 窗口减去侧栏/内边距）：自动换行，仍完整显示。
        let galleys = render_width(&ctx, &theme, 160.0);
        let hint = galleys
            .iter()
            .find(|(text, _, _)| text == DISCONNECTED_HINT)
            .unwrap_or_else(|| panic!("整行提示应完整绘制，实际：{galleys:?}"));
        assert!(!hint.2, "提示不得被 max_rows 截断");
        assert!(hint.1 >= 2, "160px 内容区应换行显示完整提示");
    }

    #[test]
    fn latest_log_bottom_line_follows_setting_and_is_hidden_for_disconnected() {
        let ctx = egui::Context::default();
        let theme = Theme::default();
        let mut latest = task("b", QueueTaskState::Running);
        latest.latest_log = Some("frame= 200".to_owned());
        let mut disconnected = task("c", QueueTaskState::Running);
        disconnected.disconnected = true;
        disconnected.latest_log = Some("frame= 300".to_owned());
        let snapshot = QueueUiSnapshot {
            tasks: vec![latest, disconnected],
            ..QueueUiSnapshot::default()
        };
        for (show_latest_log, expect) in [(true, true), (false, false)] {
            let mut page = QueuePageState::default();
            let mut pending = Pending::default();
            let mut texts = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(420.0, 200.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    render_table(
                        ui,
                        &theme,
                        &snapshot,
                        &mut page,
                        &mut pending,
                        show_latest_log,
                    );
                });
                texts = collect_texts(&output);
                output.textures_delta.clear();
            }
            assert_eq!(
                texts.iter().any(|text| text.contains("frame= 200")),
                expect,
                "show_latest_log={show_latest_log} 时最新日志显隐不符合预期：{texts:?}"
            );
            // 断开任务行内不重复提示/日志（提示由页面固定横条负责）。
            assert!(
                !texts.iter().any(|text| text.contains("frame= 300")),
                "断开任务不应显示底部日志：{texts:?}"
            );
            assert!(!texts.iter().any(|text| text == DISCONNECTED_HINT));
        }
    }

    #[test]
    fn running_or_paused_count_matches_3fui_in_progress_count() {
        let tasks = vec![
            task("running", QueueTaskState::Running),
            task("paused", QueueTaskState::Paused),
            task("pending", QueueTaskState::Pending),
            task("completed", QueueTaskState::Completed),
            task("stopped", QueueTaskState::Stopped),
            task("error", QueueTaskState::Error),
        ];
        // 3FUI `获取进行中任务数量`：正在处理 + 已暂停（断开任务状态沿用两者，也计入）。
        assert_eq!(running_or_paused_count(&tasks), 2);
        assert_eq!(running_or_paused_count(&[]), 0);
        let mut disconnected = task("disconnected", QueueTaskState::Running);
        disconnected.disconnected = true;
        assert_eq!(running_or_paused_count(&[disconnected]), 1);
    }

    #[test]
    fn disconnected_row_renders_3fui_cells_headless() {
        let ctx = egui::Context::default();
        let theme = Theme::default();
        let mut disconnected = task("a", QueueTaskState::Running);
        disconnected.disconnected = true;
        disconnected.progress = 0.5;
        disconnected.speed_text = "1.25x".to_owned();
        disconnected.output_size_text = "2048 KB".to_owned();
        disconnected.estimate_size_text = "9 GB".to_owned();
        disconnected.quality_text = "q=28".to_owned();
        disconnected.bitrate_text = "4000 kbit/s".to_owned();
        disconnected.remaining_text = "00:10:00".to_owned();
        disconnected.elapsed_text = "00:01:05".to_owned();
        disconnected.latest_log = Some("frame= 1".to_owned());
        let mut snapshot = QueueUiSnapshot {
            tasks: vec![disconnected],
            ..QueueUiSnapshot::default()
        };
        snapshot
            .progress_texts
            .insert("a".to_owned(), "50.0%".to_owned());
        let mut page = QueuePageState::default();
        let mut pending = Pending::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 600.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render_table(ui, &theme, &snapshot, &mut page, &mut pending, true);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        assert!(texts.iter().any(|text| text == "正在处理"));
        assert!(texts.iter().any(|text| text == "2048 KB 断开"));
        assert!(texts.iter().any(|text| text == "00:01:05 断开"));
        // 行内不渲染提示（由页面固定横条负责）。
        assert!(!texts.iter().any(|text| text == DISCONNECTED_HINT));
        for hidden in ["1.25x", "4000 kbit/s", "q=28", "frame= 1", "50.0%"] {
            assert!(
                !texts.iter().any(|text| text.contains(hidden)),
                "断开行不应显示「{hidden}」，实际：{texts:?}"
            );
        }
    }

    #[test]
    fn disconnected_task_clears_active_cells_and_marks_size_time() {
        let mut task = task("a", QueueTaskState::Running);
        task.disconnected = true;
        task.progress = 0.5;
        task.speed_text = "1.25x".to_owned();
        task.output_size_text = "1234 KB".to_owned();
        task.estimate_size_text = "9 GB".to_owned();
        task.quality_text = "q=28".to_owned();
        task.bitrate_text = "4000 kbit/s".to_owned();
        task.remaining_text = "00:10:00".to_owned();
        task.elapsed_text = "1m5s".to_owned();
        assert_eq!(format_progress_text(&task, "50.0%"), "");
        assert_eq!(format_speed_text(&task), "");
        assert_eq!(format_quality_text(&task), "");
        assert_eq!(format_bitrate_text(&task), "");
        assert_eq!(format_size_estimate(&task), "1234 KB 断开");
        assert_eq!(format_remaining_elapsed(&task), "1m5s 断开");
        // 3FUI：断开不改状态列/行色（仍按 正在处理 / 已暂停 着色）。
        assert_eq!(task.state, QueueTaskState::Running);
        assert_eq!(task.state.label(), "正在处理");
        assert_eq!(
            DISCONNECTED_HINT,
            "任务还在运行，请耐心等待完成，系统不允许重连进程"
        );
    }

    #[test]
    fn disconnected_task_without_size_or_elapsed_uses_bare_hints() {
        let mut disconnected = task("b", QueueTaskState::Paused);
        disconnected.disconnected = true;
        assert_eq!(format_size_estimate(&disconnected), "断开");
        assert_eq!(format_remaining_elapsed(&disconnected), "00:00 断开");
        // 提示横条跨整行显示，不在行内增加行高。
        assert_eq!(
            row_height(&Theme::default(), &disconnected, false),
            Theme::default().table_row_height
        );
        // 默认（未连通/正常任务）仍显示原值。
        let normal = task("c", QueueTaskState::Running);
        assert!(!normal.disconnected);
        assert_eq!(format_size_estimate(&normal), "");
    }

    #[test]
    fn formatting_helpers() {
        let mut running = task("a", QueueTaskState::Running);
        running.progress = 0.425;
        running.output_size_text = "120 MB".to_owned();
        running.estimate_size_text = "300 MB".to_owned();
        running.remaining_text = "00:01:30".to_owned();
        running.elapsed_text = "00:00:30".to_owned();
        assert_eq!(format_progress_text(&running, "42.5%"), "42.5%");
        assert_eq!(format_size_estimate(&running), "120 MB - 300 MB");
        assert_eq!(format_remaining_elapsed(&running), "00:01:30 - 00:00:30");
        let mut completed = task("b", QueueTaskState::Completed);
        completed.progress = 0.7;
        assert_eq!(format_progress_text(&completed, "70.0%"), "100%");
        let pending = task("c", QueueTaskState::Pending);
        // 3FUI：未处理任务的进度/大小/时间列均为空（不是「—」）。
        assert_eq!(format_progress_text(&pending, ""), "");
        assert_eq!(format_size_estimate(&pending), "");
        assert_eq!(format_remaining_elapsed(&pending), "");
        // 3FUI：完成/停止/错误清空质量列。
        completed.quality_text = "28".to_owned();
        assert_eq!(format_quality_text(&completed), "");
        let mut stopped = task("d", QueueTaskState::Stopped);
        stopped.quality_text = "28".to_owned();
        assert_eq!(format_quality_text(&stopped), "");
        let theme = Theme::dark();
        let row_color = QueueTaskState::Running.color(&theme);
        let mut over = running.clone();
        over.size_over_input = true;
        assert_eq!(size_color(theme, &over, row_color, false), theme.error);
        assert_eq!(size_color(theme, &running, row_color, true), theme.warning);
        assert_eq!(size_color(theme, &running, row_color, false), row_color);
        let mut over_completed = completed.clone();
        over_completed.size_over_input = true;
        over_completed.output_size_text = "9 MB".to_owned();
        assert_eq!(
            size_color(theme, &over_completed, row_color, false),
            theme.error
        );
        // 底部日志行只给运行/暂停/错误增高，且受设置开关控制。
        let base = theme.table_row_height;
        let mut with_log = task("e", QueueTaskState::Running);
        with_log.latest_log = Some("frame= 1".to_owned());
        assert!(row_height(&theme, &with_log, true) > base);
        assert_eq!(row_height(&theme, &with_log, false), base);
        let mut completed_log = task("f", QueueTaskState::Completed);
        completed_log.latest_log = Some("done".to_owned());
        assert_eq!(row_height(&theme, &completed_log, true), base);
    }

    #[test]
    fn stats_and_effective_stats() {
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Running),
            task("c", QueueTaskState::Completed),
            task("d", QueueTaskState::Error),
        ];
        let stats = QueueStats::from_tasks(&tasks);
        assert_eq!(stats.total, 4);
        assert_eq!(stats.pending, 1);
        assert_eq!(stats.running, 1);
        assert_eq!(stats.completed, 1);
        assert_eq!(stats.error, 1);
        let snapshot = QueueUiSnapshot {
            tasks,
            stats: QueueStats::default(),
            ..QueueUiSnapshot::default()
        };
        assert_eq!(snapshot.effective_stats().total, 4);
        let explicit = QueueUiSnapshot {
            stats: QueueStats {
                total: 99,
                ..QueueStats::default()
            },
            ..QueueUiSnapshot::default()
        };
        assert_eq!(explicit.effective_stats().total, 99);
    }

    #[test]
    fn fallback_snapshot_from_app_state_maps_tasks() {
        let mut state = app_state();
        state.queue = vec![
            TaskSummary {
                name: "任务 A".to_owned(),
                state: TaskSummaryState::Pending,
                progress: 0.0,
                speed: String::new(),
                output_size: String::new(),
                estimated_size: String::new(),
                quality: "CRF 23".to_owned(),
                bitrate: String::new(),
                remaining: String::new(),
                latest_log: Some("[ffmpegfreeui-rs] 等待开始".to_owned()),
            },
            TaskSummary {
                name: "任务 B".to_owned(),
                state: TaskSummaryState::Running,
                progress: 0.4,
                speed: "1.25x".to_owned(),
                output_size: "120 MB".to_owned(),
                estimated_size: "300 MB".to_owned(),
                quality: "CRF 20".to_owned(),
                bitrate: "4000 kbit/s".to_owned(),
                remaining: "00:01:30".to_owned(),
                latest_log: None,
            },
        ];
        let snapshot = snapshot_from_app_state(&state);
        assert_eq!(snapshot.tasks.len(), 2);
        assert_eq!(snapshot.tasks[0].id, "legacy-0");
        assert_eq!(snapshot.tasks[0].state, QueueTaskState::Pending);
        assert!(snapshot.tasks[0].can_start);
        assert_eq!(snapshot.tasks[1].state, QueueTaskState::Running);
        assert!(snapshot.tasks[1].can_pause && !snapshot.tasks[1].can_start);
        assert_eq!(snapshot.effective_stats().running, 1);
    }

    /// 回归（用户反馈：队列任务无法被选中）：用模拟指针点击任务行，
    /// 至少有一个位置应触发选中；若表格未启用点击感应，任何位置都不会选中。
    #[test]
    fn clicking_task_row_selects_it() {
        use crate::events::UiCommand;

        let ctx = egui::Context::default();
        let mut state = app_state();
        state.queue = vec![
            TaskSummary {
                name: "任务 A".to_owned(),
                state: TaskSummaryState::Pending,
                progress: 0.0,
                speed: String::new(),
                output_size: String::new(),
                estimated_size: String::new(),
                quality: String::new(),
                bitrate: String::new(),
                remaining: String::new(),
                latest_log: Some("[ffmpegfreeui-rs] 等待开始".to_owned()),
            },
            TaskSummary {
                name: "任务 B".to_owned(),
                state: TaskSummaryState::Running,
                progress: 0.3,
                speed: "1.0x".to_owned(),
                output_size: "10 MB".to_owned(),
                estimated_size: "30 MB".to_owned(),
                quality: String::new(),
                bitrate: String::new(),
                remaining: String::new(),
                latest_log: Some("frame= 100".to_owned()),
            },
        ];
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();

        fn frame(
            ctx: &egui::Context,
            state: &mut AppState,
            cmd_tx: &std::sync::mpsc::Sender<UiCommand>,
            events: Vec<egui::Event>,
        ) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(state, ui, cmd_tx);
            });
            // 测试里没有真实后端消费纹理增量；显式清理，避免 epaint 的 drop 断言。
            output.textures_delta.clear();
        }

        for _ in 0..3 {
            frame(&ctx, &mut state, &cmd_tx, Vec::new());
        }

        let mut selected = false;
        'scan: for y in (60..520).step_by(10) {
            for x in [90.0_f32, 260.0, 520.0, 760.0] {
                let pos = egui::pos2(x, y as f32);
                frame(
                    &ctx,
                    &mut state,
                    &cmd_tx,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::default(),
                        },
                    ],
                );
                frame(
                    &ctx,
                    &mut state,
                    &cmd_tx,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::default(),
                    }],
                );
                let page = take_page_state(&ctx);
                selected = !page.selected.is_empty();
                put_page_state(&ctx, page);
                if selected {
                    break 'scan;
                }
                frame(
                    &ctx,
                    &mut state,
                    &cmd_tx,
                    vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))],
                );
            }
        }
        assert!(
            selected,
            "点击队列任务行应选中任务；当前表格未启用点击感应（用户反馈无法选中任务）"
        );
    }

    #[test]
    fn queue_status_uses_independent_3fui_tokens() {
        let dark = Theme::dark();
        let light = Theme::light();
        for state in [
            QueueTaskState::Pending,
            QueueTaskState::Running,
            QueueTaskState::Paused,
            QueueTaskState::Completed,
            QueueTaskState::Stopped,
            QueueTaskState::Error,
        ] {
            let dark_color = state.color(&dark);
            assert_eq!(
                dark_color,
                match state {
                    QueueTaskState::Pending => dark.queue_status_pending,
                    QueueTaskState::Running => dark.queue_status_running,
                    QueueTaskState::Paused => dark.queue_status_paused,
                    QueueTaskState::Completed => dark.queue_status_completed,
                    QueueTaskState::Stopped => dark.queue_status_stopped,
                    QueueTaskState::Error => dark.queue_status_error,
                }
            );
            assert!(dark_color.a() > 0, "{state:?} 深色状态色不能透明");
            assert_eq!(
                state.color(&light),
                match state {
                    QueueTaskState::Pending => light.queue_status_pending,
                    QueueTaskState::Running => light.queue_status_running,
                    QueueTaskState::Paused => light.queue_status_paused,
                    QueueTaskState::Completed => light.queue_status_completed,
                    QueueTaskState::Stopped => light.queue_status_stopped,
                    QueueTaskState::Error => light.queue_status_error,
                }
            );
        }
        // 深色完成色回到 3FUI ARGB(210,132,184,72)，不再复用全局 completed 蓝。
        assert_eq!(
            QueueTaskState::Completed.color(&dark),
            egui::Color32::from_rgba_unmultiplied(132, 184, 72, 210)
        );
        assert_ne!(QueueTaskState::Completed.color(&dark), dark.completed);
        // 浅色已停止/错误为 3FUI #BE2028，不与全局 error #9E4040 混用。
        assert_eq!(
            QueueTaskState::Stopped.color(&light),
            egui::Color32::from_rgb(0xBE, 0x20, 0x28)
        );
        assert_eq!(
            QueueTaskState::Error.color(&light),
            egui::Color32::from_rgb(0xBE, 0x20, 0x28)
        );
    }

    #[test]
    fn queue_columns_fit_150_percent_and_wide_screens() {
        // 150% 档：FFMPEGFREEUI_RS_SCREENSHOT_SIZE=1600x1000 经 zoom 1.5 = 1066.7 点宽，
        // 扣一级侧栏 200 与 8px 滚动条后约 858.7 点；修复前 8 列固定最小 880 点被裁切。
        let available_150 = 1600.0 / 1.5 - 200.0 - 8.0;
        let widths = queue_column_widths(available_150);
        let total: f32 = widths.iter().sum::<f32>() + QUEUE_COLUMN_SPACING * 7.0;
        assert!(
            total <= available_150 + 0.01,
            "150% 列宽合计 {total:.1} 超过可用宽 {available_150:.1}，第 8 列会裁切"
        );
        assert!(
            widths.iter().all(|width| *width >= 60.0),
            "自适应列宽不应压到不可读：{widths:?}"
        );
        assert!(widths[7] >= 100.0, "末列仍需容纳「剩余/已用」：{widths:?}");

        // 100% 宽屏：保持基准列宽，剩余空间给末列。
        let wide_available = 1600.0 - 200.0 - 8.0;
        let wide = queue_column_widths(wide_available);
        let wide_total: f32 = wide.iter().sum::<f32>() + QUEUE_COLUMN_SPACING * 7.0;
        assert!(wide_total <= wide_available + 0.01);
        assert!(wide[7] > QUEUE_COLUMN_BASE_WIDTHS[7]);
        assert_eq!(&wide[..7], &QUEUE_COLUMN_BASE_WIDTHS[..7]);

        // 极端窄宽（防御性）：也要压进可用宽，不向右溢出。
        let narrow = queue_column_widths(420.0);
        let narrow_total: f32 = narrow.iter().sum::<f32>() + QUEUE_COLUMN_SPACING * 7.0;
        assert!(narrow_total <= 420.0 + 0.01);
    }

    #[test]
    fn page_state_default_and_invalidate() {
        let mut state = QueuePageState::default();
        assert!(state.selected.is_empty());
        assert!(!state.log_view.open);
        assert!(!state.params_view.open);
        state.invalidate_snapshot();
        assert!(state.cached_snapshot.is_none());
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<QueuePageState>();
        assert_send_sync::<QueueUiSnapshot>();
    }

    #[test]
    fn session_generation_change_resets_log_window_and_snapshot() {
        let mut page = QueuePageState::default();
        page.log_view.open_task("a");
        page.log_view.mark_load_requested("a");
        page.log_synced_selection = Some("a".to_owned());
        page.cached_snapshot = Some(Arc::new(QueueUiSnapshot::default()));
        // Same generation: no-op (normal rendering must not drop cached state).
        sync_log_session(&mut page, 0);
        assert_eq!(page.log_synced_selection.as_deref(), Some("a"));
        assert!(page.cached_snapshot.is_some());
        assert!(page.log_view.active_load_requested());

        // Session cleanup (logout/401) bumped the generation: clear per-tab load
        // markers/caches and the throttled snapshot, keep the tab open so the
        // next render re-subscribes after re-login.
        sync_log_session(&mut page, 1);
        assert_eq!(page.log_session_generation, 1);
        assert!(page.log_view.open && page.log_view.tab_count() == 1);
        assert!(!page.log_view.active_load_requested());
        assert!(page.log_synced_selection.is_none());
        assert!(page.cached_snapshot.is_none());

        // Subsequent frames with the same generation do not reset again.
        page.log_view.mark_load_requested("a");
        sync_log_session(&mut page, 1);
        assert!(page.log_view.active_load_requested());
    }

    // ---- ：单窗口多任务日志 Tab（选择同步 / 打开 / 移除） ----

    #[test]
    fn open_log_for_selection_opens_one_tab_and_records_synced_selection() {
        let mut page = QueuePageState::default();
        let mut pending = Pending::default();
        open_log_for_selection(&mut page, &mut pending, &["a".to_owned()]);
        assert_eq!(pending.open_log.as_deref(), Some("a"));
        assert_eq!(page.log_synced_selection.as_deref(), Some("a"));
        assert_eq!(page.log_view.active_task_id(), Some("a"));
        // 同一任务再次打开：只激活，不重复新增。
        let mut pending = Pending::default();
        open_log_for_selection(&mut page, &mut pending, &["a".to_owned()]);
        assert_eq!(page.log_view.tab_count(), 1);
        // 多选/未选择：显示空态，不设置同步选择（已有 Tab 保留）。
        open_log_for_selection(&mut page, &mut pending, &["a".to_owned(), "b".to_owned()]);
        assert_eq!(
            page.log_view.notice.as_deref(),
            Some("多选时不显示任务日志")
        );
        assert!(page.log_synced_selection.is_none());
        assert_eq!(page.log_view.tab_count(), 1, "多选不得清掉已打开 Tab");
    }

    #[test]
    fn log_selection_sync_opens_tabs_without_reopening_closed_tab() {
        let snapshot = snapshot_with(
            vec![
                task("a", QueueTaskState::Running),
                task("b", QueueTaskState::Running),
                task("c", QueueTaskState::Pending),
            ],
            &[],
        );
        let mut page = QueuePageState::default();
        // 工具栏/双击打开 a：新增 Tab 并记录同步选择。
        page.log_view.open_task("a");
        page.log_synced_selection = Some("a".to_owned());
        // 选中 b（单选变化）→ 同步新增/激活 b Tab。
        page.selected = set(&["b"]);
        sync_log_selection(&mut page, &snapshot);
        assert_eq!(page.log_view.tab_count(), 2);
        assert_eq!(page.log_view.active_task_id(), Some("b"));
        // 用户关闭 b Tab 后，同一选择不得被自动重开。
        assert_eq!(page.log_view.close_active_tab().as_deref(), Some("b"));
        sync_log_selection(&mut page, &snapshot);
        assert_eq!(page.log_view.tab_count(), 1);
        // 切回 a：只激活已有 Tab，不重复新增。
        page.selected = set(&["a"]);
        sync_log_selection(&mut page, &snapshot);
        assert_eq!(page.log_view.tab_count(), 1);
        assert_eq!(page.log_view.active_task_id(), Some("a"));
        // 多选/空选保留已打开 Tab（多 Tab 场景不再用空态覆盖日志）。
        page.selected = set(&["a", "b"]);
        sync_log_selection(&mut page, &snapshot);
        assert_eq!(page.log_view.tab_count(), 1);
        page.selected.clear();
        sync_log_selection(&mut page, &snapshot);
        assert_eq!(page.log_view.tab_count(), 1);
    }

    #[test]
    fn removed_task_closes_its_log_tab_and_last_removal_shows_notice() {
        let mut page = QueuePageState {
            selected: set(&["b"]),
            ..QueuePageState::default()
        };
        page.log_view.open_task("a");
        page.log_view.open_task("b");
        // 移除 b：其 Tab 关闭，相邻 a 激活。
        let without_b = snapshot_with(vec![task("a", QueueTaskState::Running)], &[]);
        sync_log_selection(&mut page, &without_b);
        assert_eq!(page.log_view.tab_count(), 1);
        assert_eq!(page.log_view.active_task_id(), Some("a"));
        assert!(!page.log_view.tabs().iter().any(|tab| tab.task_id() == "b"));
        // 移除最后一个日志任务：窗口保留「任务已移除」空态（旧单窗口行为）。
        sync_log_selection(&mut page, &snapshot_with(Vec::new(), &[]));
        assert!(page.log_view.open);
        assert_eq!(page.log_view.tab_count(), 0);
        assert_eq!(page.log_view.notice.as_deref(), Some("任务已移除"));
    }

    #[test]
    fn unloaded_snapshot_does_not_close_open_log_tabs() {
        let mut page = QueuePageState::default();
        page.log_view.open_task("a");
        let empty = snapshot_with(Vec::new(), &[]);
        // Post-login/401: the queue snapshot is still loading, so the empty
        // snapshot must not be treated as "task removed" (the tab survives and
        // can re-subscribe once the page renders its log window).
        sync_log_selection_with_loaded(&mut page, &empty, false);
        assert_eq!(page.log_view.tab_count(), 1);
        assert_eq!(page.log_view.active_task_id(), Some("a"));
        assert!(page.log_view.notice.is_none());
        // A loaded empty snapshot really means the task was removed.
        sync_log_selection_with_loaded(&mut page, &empty, true);
        assert_eq!(page.log_view.tab_count(), 0);
        assert_eq!(page.log_view.notice.as_deref(), Some("任务已移除"));
    }

    // ---- / ：批量定位分类、复制文本、右键选择、异步完成轮询 ----

    fn snapshot_with(tasks: Vec<QueueTaskUi>, inputs: &[(&str, &str)]) -> QueueUiSnapshot {
        QueueUiSnapshot {
            tasks,
            input_paths: inputs
                .iter()
                .map(|(id, path)| ((*id).to_owned(), (*path).to_owned()))
                .collect(),
            ..QueueUiSnapshot::default()
        }
    }

    #[test]
    fn classify_locate_prefers_output_then_input_then_missing() {
        let mut completed = task("a", QueueTaskState::Completed);
        completed.output_path = Some("/out/a.mkv".to_owned());
        let mut fallback = task("b", QueueTaskState::Pending);
        fallback.output_path = Some("/out/missing-b.mkv".to_owned());
        let mut fallback_no_output = task("c", QueueTaskState::Pending);
        fallback_no_output.output_path = None;
        let missing = task("d", QueueTaskState::Pending);
        let mut duplicate = task("e", QueueTaskState::Completed);
        duplicate.output_path = Some("/out/a.mkv".to_owned());

        let snapshot = snapshot_with(
            vec![completed, fallback, fallback_no_output, missing, duplicate],
            &[
                ("a", "/in/a.mkv"),
                ("b", "/in/b.mkv"),
                ("c", "/in/c.mkv"),
                ("d", "/in/missing-d.mkv"),
                ("e", "/in/e.mkv"),
            ],
        );
        let ids: Vec<String> = snapshot.tasks.iter().map(|task| task.id.clone()).collect();
        let exists = |path: &str| {
            matches!(
                path,
                "/out/a.mkv" | "/in/a.mkv" | "/in/b.mkv" | "/in/c.mkv" | "/in/e.mkv"
            )
        };
        let targets = classify_locate_targets(&snapshot, &ids, LocateMode::Outputs, exists);
        assert_eq!(targets.outputs, vec!["/out/a.mkv"], "输出存在优先且去重");
        assert_eq!(
            targets.inputs,
            vec!["/in/b.mkv", "/in/c.mkv"],
            "输出缺失/未开始时回退输入"
        );
        assert_eq!(targets.missing, 1, "输出与输入都缺失的任务只计数");
        assert_eq!(targets.task_count(), 5);
        assert_eq!(
            targets.paths(),
            vec![
                PathBuf::from("/out/a.mkv"),
                PathBuf::from("/in/b.mkv"),
                PathBuf::from("/in/c.mkv")
            ]
        );
        assert!(!targets.is_empty());
    }

    #[test]
    fn classify_locate_all_missing_is_empty_targets() {
        let snapshot = snapshot_with(vec![task("a", QueueTaskState::Pending)], &[]);
        let targets =
            classify_locate_targets(&snapshot, &["a".to_owned()], LocateMode::Outputs, |_| false);
        assert!(targets.is_empty());
        assert_eq!(targets.missing, 1);
        assert_eq!(targets.task_count(), 1);
    }

    #[test]
    fn copy_commands_uses_single_newline_and_counts() {
        let lines = vec![
            "ffmpeg -i a.mkv out-a.mkv".to_owned(),
            String::new(),
            "ffmpeg -i b.mkv out-b.mkv".to_owned(),
        ];
        let text = copy_commands_text(&lines).expect("应生成复制文本");
        assert_eq!(text, "ffmpeg -i a.mkv out-a.mkv\nffmpeg -i b.mkv out-b.mkv");
        assert!(!text.contains("\n\n"), "多条命令之间必须是单换行");
        assert_eq!(copy_commands_notice(2), "已复制 2 个任务命令行");
        assert!(copy_commands_text(&[]).is_none());
        assert!(copy_commands_text(&[" ".to_owned()]).is_none());
    }

    #[test]
    fn context_click_selects_unselected_row_only() {
        let selected = set(&["a", "b"]);
        assert_eq!(
            selection_for_context_click(&selected, "a"),
            set(&["a", "b"]),
            "已选中的行右键应保留多选"
        );
        assert_eq!(
            selection_for_context_click(&selected, "c"),
            set(&["c"]),
            "未选中行右键应先只选中该行"
        );
    }

    #[test]
    fn locate_notice_reports_success_fallback_missing_and_failures() {
        use ffmpegfreeui_rs_platform::paths::RevealFailure;

        let targets = LocateTargets {
            outputs: vec!["/out/a.mkv".to_owned()],
            inputs: vec!["/in/b.mkv".to_owned()],
            missing: 1,
            tasks: 3,
        };
        let outcome = RevealOutcome {
            selected: vec![PathBuf::from("/out/a.mkv")],
            opened_dirs: Vec::new(),
            failures: vec![RevealFailure {
                path: PathBuf::from("/in/b.mkv"),
                error: "无法打开文件管理器".to_owned(),
            }],
        };
        let text = locate_notice_text(&targets, &outcome, LocateMode::Outputs);
        assert!(text.contains("已定位 1 个文件"), "{text}");
        assert!(text.contains("1 个任务回退定位输入文件"), "{text}");
        assert!(text.contains("1 个任务输出与输入均缺失"), "{text}");
        assert!(text.contains("失败 1 个"), "{text}");
        assert_eq!(
            locate_notice_level(&targets, &outcome),
            NotificationLevel::Warning
        );

        let ok_targets = LocateTargets {
            outputs: vec!["/out/a.mkv".to_owned(), "/out/b.mkv".to_owned()],
            inputs: Vec::new(),
            missing: 0,
            tasks: 2,
        };
        let ok_outcome = RevealOutcome {
            selected: ok_targets.outputs.iter().map(PathBuf::from).collect(),
            opened_dirs: Vec::new(),
            failures: Vec::new(),
        };
        let ok_text = locate_notice_text(&ok_targets, &ok_outcome, LocateMode::Outputs);
        assert!(ok_text.contains("已定位 2 个文件"), "{ok_text}");
        assert!(!ok_text.contains("失败"), "{ok_text}");
        assert_eq!(
            locate_notice_level(&ok_targets, &ok_outcome),
            NotificationLevel::Success
        );
    }

    #[test]
    fn locate_completion_poll_clears_in_flight() {
        let mut page = QueuePageState::default();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        page.locate_in_flight = true;
        page.locate_done = Some(Arc::new(Mutex::new(done_rx)));
        poll_locate_completion(&mut page);
        assert!(page.locate_in_flight, "后台线程未结束时应保持防重入");
        done_tx.send(()).expect("发送完成信号失败");
        poll_locate_completion(&mut page);
        assert!(!page.locate_in_flight, "完成后应清除防重入标记");
        assert!(page.locate_done.is_none());
    }

    fn temp_locate_file(tag: &str, name: &str) -> (PathBuf, String) {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-locate-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("应能创建定位测试临时目录");
        let path = root.join(name);
        std::fs::write(&path, b"x").expect("应能写入定位测试临时文件");
        (root, path.to_string_lossy().into_owned())
    }

    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    const LOCATE_MENU_ITEMS: [&str; 5] = [
        "打开任务日志",
        "定位输入",
        "定位输出",
        "复制命令行",
        "查看任务参数",
    ];

    fn menu_items_in_order(rects: &[(String, egui::Rect)]) -> Vec<String> {
        let mut items: Vec<(f32, String)> = rects
            .iter()
            .filter(|(text, _)| LOCATE_MENU_ITEMS.contains(&text.as_str()))
            .map(|(text, rect)| (rect.top(), text.clone()))
            .collect();
        items.sort_by(|a, b| a.0.total_cmp(&b.0));
        items.into_iter().map(|(_, text)| text).collect()
    }

    fn click_press(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn click_release(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn secondary_press(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn secondary_release(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn queue_menu_has_five_items_with_locate_input() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Running),
            task("c", QueueTaskState::Completed),
        ];
        let snapshot = QueueUiSnapshot {
            tasks,
            ..QueueUiSnapshot::default()
        };
        let mut page = QueuePageState::default();
        let mut pending = Pending::default();
        let frame = |page: &mut QueuePageState,
                     pending: &mut Pending,
                     events: Vec<egui::Event>|
         -> Vec<(String, egui::Rect)> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 700.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render_table(ui, &theme, &snapshot, page, pending, false);
            });
            let rects = collect_text_rects(&output);
            output.textures_delta.clear();
            rects
        };
        for _ in 0..2 {
            let _ = frame(&mut page, &mut pending, Vec::new());
        }
        let row = page.table_row_rects[0];
        page.selected = set(&["a", "c"]);
        page.anchor = Some("a".to_owned());
        let pos = row.center();
        let _ = frame(
            &mut page,
            &mut pending,
            vec![egui::Event::PointerMoved(pos)],
        );
        let _ = frame(&mut page, &mut pending, vec![secondary_press(pos)]);
        let _ = frame(&mut page, &mut pending, vec![secondary_release(pos)]);
        let mut rects = Vec::new();
        for _ in 0..3 {
            rects = frame(&mut page, &mut pending, Vec::new());
        }
        assert_eq!(
            menu_items_in_order(&rects),
            LOCATE_MENU_ITEMS.to_vec(),
            "右键菜单应固定为 5 项且顺序与上游一致：{rects:?}"
        );
        // 点击「定位输入」：携带多选 ids（按任务顺序）、输入模式与菜单项锚点。
        let item = rects
            .iter()
            .find(|(text, _)| text == "定位输入")
            .expect("右键菜单应渲染「定位输入」");
        let click = item.1.center();
        let _ = frame(
            &mut page,
            &mut pending,
            vec![egui::Event::PointerMoved(click)],
        );
        let _ = frame(&mut page, &mut pending, vec![click_press(click)]);
        pending = Pending::default();
        let _ = frame(&mut page, &mut pending, vec![click_release(click)]);
        assert_eq!(
            pending.locate_ids,
            Some(vec!["a".to_owned(), "c".to_owned()]),
            "定位输入应作用于当前选中任务集合（按任务顺序）"
        );
        assert_eq!(pending.locate_mode, LocateMode::Inputs);
        let anchor = pending.locate_anchor.expect("菜单项应提供定位锚点");
        assert!(
            anchor.contains(click),
            "定位锚点应为被点击菜单项矩形：anchor={anchor:?} click={click:?}"
        );
        assert_eq!(
            page.selected,
            set(&["a", "c"]),
            "右键已选中行应保留多选，不得被菜单点击清选"
        );
    }

    #[test]
    fn menu_keyboard_path_shares_items() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Pending),
            task("c", QueueTaskState::Pending),
        ];
        let snapshot = QueueUiSnapshot {
            tasks,
            ..QueueUiSnapshot::default()
        };
        let mut page = QueuePageState::default();
        let mut pending = Pending::default();
        let frame = |page: &mut QueuePageState,
                     pending: &mut Pending,
                     events: Vec<egui::Event>|
         -> Vec<(String, egui::Rect)> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 700.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render_table(ui, &theme, &snapshot, page, pending, false);
            });
            let rects = collect_text_rects(&output);
            output.textures_delta.clear();
            rects
        };
        for _ in 0..2 {
            let _ = frame(&mut page, &mut pending, Vec::new());
        }
        // 点击首行 → Tab 聚焦 → ↓ 到第二行 → Shift+F10 打开同一行菜单。
        let pos = page.table_row_rects[0].center();
        let _ = frame(
            &mut page,
            &mut pending,
            vec![egui::Event::PointerMoved(pos)],
        );
        let _ = frame(&mut page, &mut pending, vec![click_press(pos)]);
        let _ = frame(&mut page, &mut pending, vec![click_release(pos)]);
        assert_eq!(page.selected, set(&["a"]), "点击首行应选中 a");
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::Tab, egui::Modifiers::NONE)],
        );
        let _ = frame(&mut page, &mut pending, Vec::new());
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        );
        assert_eq!(page.selected, set(&["b"]), "↓ 应聚焦并单选 b");
        let _ = frame(
            &mut page,
            &mut pending,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
                keyboard_event(egui::Key::F10, egui::Modifiers::SHIFT),
            ],
        );
        assert!(
            page.kb_menu_row.is_some(),
            "Shift+F10 应在键盘焦点行打开行上下文菜单"
        );
        let mut rects = Vec::new();
        for _ in 0..3 {
            rects = frame(&mut page, &mut pending, Vec::new());
        }
        assert_eq!(
            menu_items_in_order(&rects),
            LOCATE_MENU_ITEMS.to_vec(),
            "键盘菜单应与右键菜单共用同一 5 项内容：{rects:?}"
        );
        // 键盘菜单同样能触发「定位输入」（证明共用 queue_row_context_menu）。
        let item = rects
            .iter()
            .find(|(text, _)| text == "定位输入")
            .expect("键盘菜单应渲染「定位输入」");
        let click = item.1.center();
        let _ = frame(
            &mut page,
            &mut pending,
            vec![egui::Event::PointerMoved(click)],
        );
        let _ = frame(&mut page, &mut pending, vec![click_press(click)]);
        pending = Pending::default();
        let _ = frame(&mut page, &mut pending, vec![click_release(click)]);
        assert_eq!(pending.locate_ids, Some(vec!["b".to_owned()]));
        assert_eq!(pending.locate_mode, LocateMode::Inputs);
    }

    #[test]
    fn locate_output_skips_pending_and_asks_before_input_fallback() {
        // 1) 分类：未开始任务即使输出存在也不定位输出；非未开始任务输出存在→输出。
        let mut pending_task = task("pending", QueueTaskState::Pending);
        pending_task.output_path = Some("/out/pending.mkv".to_owned());
        let mut pending_no_input = task("pending-no-input", QueueTaskState::Pending);
        pending_no_input.output_path = Some("/out/pending-no-input.mkv".to_owned());
        let mut running = task("running", QueueTaskState::Running);
        running.output_path = Some("/out/running.mkv".to_owned());
        let mut paused = task("paused", QueueTaskState::Paused);
        paused.output_path = Some("/out/paused.mkv".to_owned());
        let mut stopped = task("stopped", QueueTaskState::Stopped);
        stopped.output_path = Some("/out/stopped.mkv".to_owned());
        let mut error = task("error", QueueTaskState::Error);
        error.output_path = Some("/out/error.mkv".to_owned());
        let mut completed = task("completed", QueueTaskState::Completed);
        completed.output_path = Some("/out/completed.mkv".to_owned());
        let snapshot = snapshot_with(
            vec![
                pending_task,
                pending_no_input,
                running,
                paused,
                stopped,
                error,
                completed,
            ],
            &[
                ("pending", "/in/pending.mkv"),
                ("pending-no-input", "/in/missing.mkv"),
                ("running", "/in/running.mkv"),
                ("paused", "/in/paused.mkv"),
                ("stopped", "/in/stopped.mkv"),
                ("error", "/in/error.mkv"),
                ("completed", "/in/completed.mkv"),
            ],
        );
        let all = ids(&snapshot.tasks);
        let exists = |path: &str| {
            matches!(
                path,
                "/out/pending.mkv"
                    | "/out/pending-no-input.mkv"
                    | "/out/running.mkv"
                    | "/out/paused.mkv"
                    | "/out/stopped.mkv"
                    | "/out/error.mkv"
                    | "/out/completed.mkv"
                    | "/in/pending.mkv"
            )
        };
        let targets = classify_locate_targets(&snapshot, &all, LocateMode::Outputs, exists);
        assert_eq!(
            targets.outputs,
            vec![
                "/out/running.mkv",
                "/out/paused.mkv",
                "/out/stopped.mkv",
                "/out/error.mkv",
                "/out/completed.mkv"
            ],
            "未开始任务不得进入输出目标；其它状态输出存在→输出"
        );
        assert_eq!(
            targets.inputs,
            vec!["/in/pending.mkv"],
            "未开始任务即使输出存在也应走输入回退"
        );
        assert_eq!(targets.missing, 1, "未开始任务输出存在但输入缺失应计入缺失");
        assert_eq!(targets.task_count(), 7);

        // 2) 回退确认文案（纯函数）。
        let pending_prompt = locate_fallback_prompt(1, 1, 0, Some(true)).expect("单选未开始应询问");
        assert_eq!(
            pending_prompt.message,
            "该任务尚未开始，没有可定位的输出文件。是否改为定位输入文件？"
        );
        assert_eq!(pending_prompt.confirm_text, "定位输入");
        assert_eq!(pending_prompt.cancel_text, "取消");
        let other_prompt =
            locate_fallback_prompt(1, 1, 0, Some(false)).expect("单选非未开始应询问");
        assert_eq!(
            other_prompt.message,
            "未找到输出文件，是否改为定位输入文件？"
        );
        let multi = locate_fallback_prompt(3, 2, 1, None).expect("多选应询问");
        assert_eq!(
            multi.message,
            "2 个任务没有可定位的输出文件。是否同时定位这些任务的输入文件？\n另有 1 个任务没有可定位的文件。"
        );
        assert_eq!(multi.confirm_text, "一并定位");
        assert_eq!(multi.cancel_text, "取消");
        assert!(
            locate_fallback_prompt(6, 0, 1, Some(false)).is_none(),
            "不存在回退输入时不得弹确认；缺失随结果通知体现"
        );

        // 3) 计划：输出模式存在回退输入 → 确认，不直接定位。
        let plan = plan_locate(
            &snapshot,
            &["pending".to_owned()],
            LocateMode::Outputs,
            exists,
        );
        match plan {
            LocatePlan::Confirm(confirm) => {
                assert_eq!(confirm.mode, LocateMode::Outputs);
                assert!(confirm.targets.outputs.is_empty());
                assert_eq!(confirm.targets.inputs, vec!["/in/pending.mkv"]);
                assert_eq!(confirm.fallback_count, 1);
                assert!(confirm.single_pending);
                assert_eq!(confirm.prompt.message, pending_prompt.message);
            }
            other => panic!("存在回退输入应进入确认，实际：{other:?}"),
        }

        // 4) 流程：真实临时文件 → 未决确认；未决期间新请求忽略；确认/取消目标集合。
        let (root, input_path) = temp_locate_file("fallback-flow", "input.mkv");
        let output_path = root.join("output.mkv").to_string_lossy().into_owned();
        std::fs::write(&output_path, b"x").expect("应能写入临时输出文件");
        let mut flow_task = task("p", QueueTaskState::Pending);
        flow_task.output_path = Some(output_path.clone());
        let flow_snapshot = snapshot_with(vec![flow_task], &[("p", &input_path)]);
        let ctx = egui::Context::default();
        let mut state = app_state();
        let mut page = QueuePageState::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let anchor = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(60.0, 35.0));
        request_locate(
            &mut state,
            &ctx,
            &mut page,
            &flow_snapshot,
            vec!["p".to_owned()],
            LocateMode::Outputs,
            &cmd_tx,
            Some(anchor),
        );
        let confirm = page
            .locate_confirm
            .as_ref()
            .expect("存在回退输入时应先询问");
        assert!(!page.locate_in_flight, "询问阶段不得启动后台定位线程");
        assert_eq!(confirm.mode, LocateMode::Outputs);
        assert_eq!(confirm.anchor, Some(anchor));
        assert!(
            confirm.targets.outputs.is_empty(),
            "未开始任务不得定位既有输出"
        );
        assert_eq!(confirm.targets.inputs, vec![input_path.clone()]);
        assert!(
            confirm.prompt.message.contains("尚未开始"),
            "实际：{}",
            confirm.prompt.message
        );
        assert!(
            state.notifications.is_empty(),
            "询问阶段不应额外弹空目标提示：{:?}",
            state.notifications
        );
        let before = page.locate_confirm.clone();
        request_locate(
            &mut state,
            &ctx,
            &mut page,
            &flow_snapshot,
            vec!["p".to_owned()],
            LocateMode::Inputs,
            &cmd_tx,
            Some(anchor),
        );
        assert_eq!(page.locate_confirm, before, "未决确认期间新请求不得覆盖");
        assert!(!page.locate_in_flight, "被忽略的请求不得启动定位");
        // 确认：输出 + 回退输入都作为目标（此处无输出，仅回退输入）。
        let (targets, mode, got_anchor) =
            take_locate_confirm(&mut page, true).expect("确认应产生目标");
        assert_eq!(mode, LocateMode::Outputs);
        assert_eq!(got_anchor, Some(anchor));
        assert_eq!(
            targets.paths(),
            vec![PathBuf::from(&input_path)],
            "确认后应定位回退输入"
        );
        assert!(page.locate_confirm.is_none());
        // 取消且没有可定位输出：不产生定位，也不再提示。
        let notices_before = state.notifications.len();
        request_locate(
            &mut state,
            &ctx,
            &mut page,
            &flow_snapshot,
            vec!["p".to_owned()],
            LocateMode::Outputs,
            &cmd_tx,
            Some(anchor),
        );
        assert!(page.locate_confirm.is_some());
        assert!(
            take_locate_confirm(&mut page, false).is_none(),
            "取消且无输出时不应产生定位"
        );
        assert!(page.locate_confirm.is_none());
        assert_eq!(
            state.notifications.len(),
            notices_before,
            "取消且无输出时不应再弹提示"
        );

        // 5) 批量混合：确认并入回退输入；取消只保留已有输出；缺失说明进确认提示与结果通知。
        let mut done = task("done", QueueTaskState::Completed);
        done.output_path = Some("/out/done.mkv".to_owned());
        let mut pending_mix = task("pending", QueueTaskState::Pending);
        pending_mix.output_path = Some("/out/pending.mkv".to_owned());
        let error_mix = task("missing", QueueTaskState::Error);
        let mix_snapshot = snapshot_with(
            vec![done, pending_mix, error_mix],
            &[
                ("done", "/in/done.mkv"),
                ("pending", "/in/pending.mkv"),
                ("missing", "/in/missing.mkv"),
            ],
        );
        let mix_ids = ids(&mix_snapshot.tasks);
        let mix_exists = |path: &str| {
            matches!(
                path,
                "/out/done.mkv" | "/out/pending.mkv" | "/in/pending.mkv"
            )
        };
        let LocatePlan::Confirm(confirm_plan) =
            plan_locate(&mix_snapshot, &mix_ids, LocateMode::Outputs, mix_exists)
        else {
            panic!("批量混合应进入确认");
        };
        assert_eq!(
            confirm_plan.prompt.message,
            "1 个任务没有可定位的输出文件。是否同时定位这些任务的输入文件？\n另有 1 个任务没有可定位的文件。"
        );
        assert_eq!(confirm_plan.fallback_count, 1);
        assert_eq!(confirm_plan.targets.outputs, vec!["/out/done.mkv"]);
        assert_eq!(confirm_plan.targets.inputs, vec!["/in/pending.mkv"]);
        let mut page = QueuePageState {
            locate_confirm: Some(confirm_plan.clone()),
            ..QueuePageState::default()
        };
        let (confirmed, _, _) = take_locate_confirm(&mut page, true).expect("确认应产生目标");
        assert_eq!(confirmed.outputs, vec!["/out/done.mkv"]);
        assert_eq!(confirmed.inputs, vec!["/in/pending.mkv"]);
        let mut page = QueuePageState {
            locate_confirm: Some(confirm_plan),
            ..QueuePageState::default()
        };
        let (cancelled, _, _) =
            take_locate_confirm(&mut page, false).expect("取消仍应定位已有输出");
        assert_eq!(cancelled.outputs, vec!["/out/done.mkv"]);
        assert!(cancelled.inputs.is_empty(), "取消后不得包含回退输入");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn locate_inputs_targets_inputs_directly() {
        let mut a = task("a", QueueTaskState::Pending);
        a.output_path = Some("/out/a.mkv".to_owned());
        let mut b = task("b", QueueTaskState::Completed);
        b.output_path = Some("/out/b.mkv".to_owned());
        let c = task("c", QueueTaskState::Running);
        let mut d = task("d", QueueTaskState::Stopped);
        d.output_path = Some("/out/d.mkv".to_owned());
        let snapshot = snapshot_with(
            vec![a, b, c, d],
            &[
                ("a", "/in/a.mkv"),
                ("b", "/in/a.mkv"),
                ("c", "/in/missing.mkv"),
                ("d", "/in/d.mkv"),
            ],
        );
        let exists = |path: &str| {
            matches!(
                path,
                "/out/a.mkv" | "/out/b.mkv" | "/out/d.mkv" | "/in/a.mkv" | "/in/d.mkv"
            )
        };
        let all = ids(&snapshot.tasks);
        let input_targets = classify_locate_targets(&snapshot, &all, LocateMode::Inputs, exists);
        assert!(input_targets.outputs.is_empty(), "输入模式 outputs 恒空");
        assert_eq!(
            input_targets.inputs,
            vec!["/in/a.mkv", "/in/d.mkv"],
            "输入存在即收集（按路径去重）；输出存在不影响分类"
        );
        assert_eq!(input_targets.missing, 1, "输入缺失只计数");
        assert_eq!(input_targets.task_count(), 4, "去重后仍按任务数计数");
        let plan = plan_locate(&snapshot, &all, LocateMode::Inputs, exists);
        match plan {
            LocatePlan::Spawn(targets) => {
                assert_eq!(targets.inputs, vec!["/in/a.mkv", "/in/d.mkv"]);
                assert!(targets.outputs.is_empty());
                assert_eq!(targets.missing, 1);
            }
            other => panic!("输入模式应直接定位，不进入确认：{other:?}"),
        }
        // 输入模式全部缺失 → 无目标提示，不弹确认。
        let missing_plan = plan_locate(&snapshot, &["c".to_owned()], LocateMode::Inputs, exists);
        match missing_plan {
            LocatePlan::Notice { level, message } => {
                assert_eq!(level, NotificationLevel::Info);
                assert_eq!(message, "未找到可定位的输入文件");
            }
            other => panic!("输入模式无目标应提示：{other:?}"),
        }
        assert_eq!(
            locate_empty_message(LocateMode::Inputs),
            "未找到可定位的输入文件"
        );
        assert_eq!(
            locate_empty_message(LocateMode::Outputs),
            "没有可定位的输出文件，输入文件也不存在"
        );
        // 输入模式请求：全部缺失时只提示，不设确认、不启动线程。
        let mut state = app_state();
        let mut page = QueuePageState::default();
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let anchor = egui::Rect::from_min_size(egui::pos2(1.0, 2.0), egui::vec2(60.0, 35.0));
        request_locate(
            &mut state,
            &ctx,
            &mut page,
            &snapshot,
            vec!["c".to_owned()],
            LocateMode::Inputs,
            &cmd_tx,
            Some(anchor),
        );
        assert!(page.locate_confirm.is_none(), "输入模式不弹回退确认");
        assert!(!page.locate_in_flight, "无目标不得启动后台定位");
        let notice = state.notifications.back().expect("无目标应给提示");
        assert_eq!(notice.text, "未找到可定位的输入文件");
        assert_eq!(notice.anchor, Some(anchor));
    }

    #[test]
    fn locate_fallback_count_uses_task_count_with_duplicate_inputs() {
        // 两个未开始任务共用同一输入路径：定位路径仍按路径去重，但确认文案的 K 按任务数。
        let mut a = task("a", QueueTaskState::Pending);
        a.output_path = Some("/out/a.mkv".to_owned());
        let mut b = task("b", QueueTaskState::Pending);
        b.output_path = Some("/out/b.mkv".to_owned());
        let mut c = task("c", QueueTaskState::Completed);
        c.output_path = Some("/out/c.mkv".to_owned());
        let snapshot = snapshot_with(
            vec![a, b, c],
            &[
                ("a", "/in/shared.mkv"),
                ("b", "/in/shared.mkv"),
                ("c", "/in/missing-c.mkv"),
            ],
        );
        let all = ids(&snapshot.tasks);
        let exists = |path: &str| path == "/in/shared.mkv";
        let targets = classify_locate_targets(&snapshot, &all, LocateMode::Outputs, exists);
        assert!(targets.outputs.is_empty());
        assert_eq!(
            targets.inputs,
            vec!["/in/shared.mkv"],
            "定位路径仍按路径去重（a、b 共用同一输入只收集一次）"
        );
        assert_eq!(targets.missing, 1, "c 输出不存在且输入不存在→缺失");
        assert_eq!(targets.task_count(), 3);
        match plan_locate(&snapshot, &all, LocateMode::Outputs, exists) {
            LocatePlan::Confirm(confirm) => {
                assert_eq!(
                    confirm.fallback_count, 2,
                    "回退任务数应按任务计数（a、b），不是去重后的输入路径数 1"
                );
                assert_eq!(
                    confirm.targets.inputs,
                    vec!["/in/shared.mkv"],
                    "去重后的定位路径保持不变"
                );
                assert_eq!(
                    confirm.prompt.message,
                    "2 个任务没有可定位的输出文件。是否同时定位这些任务的输入文件？\n另有 1 个任务没有可定位的文件。"
                );
                assert_eq!(confirm.prompt.confirm_text, "一并定位");
            }
            other => panic!("应进入回退确认：{other:?}"),
        }

        // 仅两个重复输入任务、无缺失：K 仍为 2，确认后只定位一次去重路径。
        let snapshot_dup = snapshot_with(
            vec![
                task("a", QueueTaskState::Pending),
                task("b", QueueTaskState::Pending),
            ],
            &[("a", "/in/shared.mkv"), ("b", "/in/shared.mkv")],
        );
        let exists_dup = |path: &str| path == "/in/shared.mkv";
        let LocatePlan::Confirm(confirm) = plan_locate(
            &snapshot_dup,
            &ids(&snapshot_dup.tasks),
            LocateMode::Outputs,
            exists_dup,
        ) else {
            panic!("重复输入应进入确认");
        };
        assert_eq!(confirm.fallback_count, 2);
        assert_eq!(
            confirm.prompt.message,
            "2 个任务没有可定位的输出文件。是否同时定位这些任务的输入文件？"
        );
        assert_eq!(confirm.targets.inputs, vec!["/in/shared.mkv"]);
        let mut page = QueuePageState {
            locate_confirm: Some(confirm),
            ..QueuePageState::default()
        };
        let (confirmed, _, _) = take_locate_confirm(&mut page, true).expect("确认应产生目标");
        assert_eq!(
            confirmed.paths(),
            vec![PathBuf::from("/in/shared.mkv")],
            "重复输入路径只定位一次"
        );

        // 输出模式既有语义不变：非未开始任务输出存在→定位输出，不被重复输入影响。
        let mut d = task("d", QueueTaskState::Completed);
        d.output_path = Some("/out/d.mkv".to_owned());
        let snapshot_out = snapshot_with(vec![d], &[("d", "/in/shared.mkv")]);
        let output_targets = classify_locate_targets(
            &snapshot_out,
            &["d".to_owned()],
            LocateMode::Outputs,
            |path| matches!(path, "/out/d.mkv" | "/in/shared.mkv"),
        );
        assert_eq!(output_targets.outputs, vec!["/out/d.mkv"]);
        assert!(output_targets.inputs.is_empty());
    }

    #[test]
    fn locate_batch_and_failure_notifications() {
        use ffmpegfreeui_rs_platform::paths::RevealFailure;

        // 输出模式：回退 + 缺失 + 失败（≤3 条明细，超出「等」）。
        let targets = LocateTargets {
            outputs: vec!["/out/a.mkv".to_owned(), "/out/b.mkv".to_owned()],
            inputs: vec!["/in/c.mkv".to_owned(), "/in/d.mkv".to_owned()],
            missing: 2,
            tasks: 6,
        };
        let failures: Vec<RevealFailure> = (1..=4)
            .map(|index| RevealFailure {
                path: PathBuf::from(format!("/out/f{index}.mkv")),
                error: "无法打开文件管理器".to_owned(),
            })
            .collect();
        let outcome = RevealOutcome {
            selected: vec![
                PathBuf::from("/out/a.mkv"),
                PathBuf::from("/out/b.mkv"),
                PathBuf::from("/in/c.mkv"),
                PathBuf::from("/in/d.mkv"),
            ],
            opened_dirs: vec![PathBuf::from("/out")],
            failures,
        };
        let text = locate_notice_text(&targets, &outcome, LocateMode::Outputs);
        assert!(text.contains("已定位 4 个文件"), "{text}");
        assert!(text.contains("已打开 1 个目录"), "{text}");
        assert!(text.contains("2 个任务回退定位输入文件"), "{text}");
        assert!(text.contains("2 个任务输出与输入均缺失"), "{text}");
        assert!(
            text.contains(
                "失败 4 个：/out/f1.mkv（无法打开文件管理器）；/out/f2.mkv（无法打开文件管理器）；/out/f3.mkv（无法打开文件管理器） 等"
            ),
            "{text}"
        );
        assert!(!text.contains("/out/f4.mkv"), "失败明细最多 3 条：{text}");
        assert_eq!(
            locate_notice_level(&targets, &outcome),
            NotificationLevel::Warning
        );

        // 输入模式：不出现回退/输出缺失措辞，缺失用输入模式文案。
        let input_targets = LocateTargets {
            outputs: Vec::new(),
            inputs: vec!["/in/a.mkv".to_owned(), "/in/b.mkv".to_owned()],
            missing: 2,
            tasks: 4,
        };
        let input_outcome = RevealOutcome {
            selected: vec![PathBuf::from("/in/a.mkv"), PathBuf::from("/in/b.mkv")],
            opened_dirs: Vec::new(),
            failures: Vec::new(),
        };
        let input_text = locate_notice_text(&input_targets, &input_outcome, LocateMode::Inputs);
        assert!(input_text.contains("已定位 2 个文件"), "{input_text}");
        assert!(
            input_text.contains("另有 2 个任务没有可定位的输入文件"),
            "{input_text}"
        );
        assert!(!input_text.contains("回退定位输入文件"), "{input_text}");
        assert!(!input_text.contains("输出与输入均缺失"), "{input_text}");
        assert_eq!(
            locate_notice_level(&input_targets, &input_outcome),
            NotificationLevel::Warning
        );
        // 全部成功 → Success。
        let ok_targets = LocateTargets {
            outputs: Vec::new(),
            inputs: vec!["/in/a.mkv".to_owned()],
            missing: 0,
            tasks: 1,
        };
        let ok_outcome = RevealOutcome {
            selected: vec![PathBuf::from("/in/a.mkv")],
            opened_dirs: Vec::new(),
            failures: Vec::new(),
        };
        assert_eq!(
            locate_notice_level(&ok_targets, &ok_outcome),
            NotificationLevel::Success
        );
        assert!(!locate_notice_text(&ok_targets, &ok_outcome, LocateMode::Inputs).contains("回退"));
        // 空结果（不应到达）。
        let empty = LocateTargets::default();
        let empty_outcome = RevealOutcome {
            selected: Vec::new(),
            opened_dirs: Vec::new(),
            failures: Vec::new(),
        };
        assert_eq!(
            locate_notice_text(&empty, &empty_outcome, LocateMode::Outputs),
            "没有可定位的文件"
        );
        // 线程创建失败文案（静态分支；实际 spawn 失败无法在本机单测注入）。
        let error = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert_eq!(
            locate_spawn_failed(LocateMode::Inputs, &error),
            "定位输入失败：denied"
        );
        assert_eq!(
            locate_spawn_failed(LocateMode::Outputs, &error),
            "定位输出失败：denied"
        );
    }

    #[test]
    fn locate_confirm_modal_renders_prompt_through_shared_modal() {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        Theme::dark().apply(&ctx, 1.0);
        let mut state = app_state();
        let mut page = QueuePageState {
            locate_confirm: Some(LocateConfirm {
                mode: LocateMode::Outputs,
                targets: LocateTargets {
                    outputs: Vec::new(),
                    inputs: vec!["/in/p.mkv".to_owned()],
                    missing: 0,
                    tasks: 1,
                },
                fallback_count: 1,
                prompt: locate_fallback_prompt(1, 1, 0, Some(true)).expect("应生成提示"),
                anchor: None,
                single_pending: true,
            }),
            ..QueuePageState::default()
        };
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut texts = Vec::new();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |_ui| {
                render_locate_confirm(&mut state, &ctx, &mut page, &cmd_tx);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        assert!(
            texts.iter().any(|text| text == "定位输出"),
            "模态标题应为定位输出：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| {
                text == "该任务尚未开始，没有可定位的输出文件。是否改为定位输入文件？"
            }),
            "模态应展示共享确认提示文案：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "定位输入"),
            "确认按钮文案应为定位输入：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "取消"),
            "取消按钮文案：{texts:?}"
        );
        assert!(page.locate_confirm.is_some(), "未点击时确认保持未决");
        assert!(!page.locate_in_flight, "未点击时不得启动后台定位");
    }

    fn keyboard_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// 队列表格键盘无障碍：点击行 → ↑/↓/Home/End/PageDown 移动并单选；Enter 执行队列快捷键；
    /// Alt+↑ 移动选中任务（拖拽排序的键盘替代）；Shift+F10 打开行菜单；Esc 释放焦点。
    #[test]
    fn queue_table_keyboard_navigation_selection_reorder_and_menu() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        let tasks = vec![
            task("a", QueueTaskState::Pending),
            task("b", QueueTaskState::Pending),
            task("c", QueueTaskState::Pending),
        ];
        let snapshot = QueueUiSnapshot {
            tasks,
            ..QueueUiSnapshot::default()
        };
        let mut page = QueuePageState::default();
        let mut pending = Pending::default();
        let frame = |page: &mut QueuePageState,
                     pending: &mut Pending,
                     events: Vec<egui::Event>|
         -> Vec<String> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 700.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render_table(ui, &theme, &snapshot, page, pending, false);
            });
            let texts = collect_texts(&output);
            output.textures_delta.clear();
            texts
        };
        // 稳定布局（首帧是 sizing pass）。
        let _ = frame(&mut page, &mut pending, Vec::new());
        let _ = frame(&mut page, &mut pending, Vec::new());
        // 点击第一行（表头 40 + 行高内），扫描少量位置保证点击落到任务 a。
        let mut clicked = false;
        for y in (50..240).step_by(8).map(|value| value as f32) {
            let pos = egui::pos2(120.0, y);
            let _ = frame(
                &mut page,
                &mut pending,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            if page.selected == set(&["a"]) {
                clicked = true;
                break;
            }
            page.selected.clear();
        }
        assert!(clicked, "点击首行应选中任务 a");
        assert!(
            ctx.memory(|memory| memory.focused()).is_none(),
            "鼠标点击行只改变选择，不应把键盘焦点落到行/列（列级蓝框根因）"
        );
        // Tab 进入表格：焦点落到行级键盘焦点控件（整行一个停靠点），随后方向键生效。
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::Tab, egui::Modifiers::NONE)],
        );
        let _ = frame(&mut page, &mut pending, Vec::new());
        assert!(
            ctx.memory(|memory| memory.focused().is_some()),
            "Tab 应把键盘焦点交给队列表格（行级焦点控件）"
        );
        // ↓ → b；End → c；Home → a；PageDown → c。
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        );
        assert_eq!(page.selected, set(&["b"]), "↓ 应单选下一行");
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::End, egui::Modifiers::NONE)],
        );
        assert_eq!(page.selected, set(&["c"]), "End 应到末行");
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::Home, egui::Modifiers::NONE)],
        );
        assert_eq!(page.selected, set(&["a"]), "Home 应到首行");
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::PageDown, egui::Modifiers::NONE)],
        );
        assert_eq!(page.selected, set(&["c"]), "PageDown 应向下移动一屏");
        // Enter（Pending 任务 = 开始）作用于当前选中行，不依赖无焦点时的全局快捷键。
        let _ = frame(
            &mut page,
            &mut pending,
            vec![keyboard_event(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert!(
            pending.commands.iter().any(|command| matches!(
                command,
                QueueUiCommand::Start(ids) if ids == &vec!["c".to_owned()]
            )),
            "Enter 应开始当前选中任务，实际：{:?}",
            pending.commands
        );
        // Alt+↑：拖拽排序的键盘替代（c 上移 → a,c,b）。
        pending.commands.clear();
        let _ = frame(
            &mut page,
            &mut pending,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::ALT),
                keyboard_event(egui::Key::ArrowUp, egui::Modifiers::ALT),
            ],
        );
        assert!(
            pending.commands.iter().any(|command| matches!(
                command,
                QueueUiCommand::ReorderAll(order)
                    if order == &vec!["a".to_owned(), "c".to_owned(), "b".to_owned()]
            )),
            "Alt+↑ 应把选中任务上移一位，实际：{:?}",
            pending.commands
        );
        // Shift+F10：打开行上下文菜单（复用右键菜单内容）。
        let _texts = frame(
            &mut page,
            &mut pending,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
                keyboard_event(egui::Key::F10, egui::Modifiers::SHIFT),
            ],
        );
        assert_eq!(
            page.kb_menu_row,
            Some(2),
            "Shift+F10 应在键盘焦点行打开行上下文菜单（行号 2）"
        );
        let mut menu_texts: Vec<String> = Vec::new();
        for _ in 0..3 {
            menu_texts.extend(frame(&mut page, &mut pending, Vec::new()));
        }
        assert!(
            menu_texts.iter().any(|text| text == "打开任务日志"),
            "键盘菜单应渲染与右键一致的菜单项，实际文本：{menu_texts:?}"
        );
        assert!(
            menu_texts.iter().any(|text| text == "定位输入"),
            "键盘菜单应包含新增的「定位输入」，实际文本：{menu_texts:?}"
        );
        // Esc：释放表格焦点（不形成键盘陷阱）。
        let _ = frame(
            &mut page,
            &mut pending,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::NONE),
                keyboard_event(egui::Key::Escape, egui::Modifiers::NONE),
            ],
        );
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            None,
            "Esc 应释放表格焦点"
        );
    }

    #[test]
    fn locate_notices_are_anchored_to_trigger() {
        let anchor = egui::Rect::from_min_size(egui::pos2(21.0, 22.0), egui::vec2(60.0, 35.0));
        // 完成回填命令：有锚点时带矩形，无触发控件时退回普通通知。
        match locate_result_command(NotificationLevel::Success, Some(anchor), "完成".to_owned()) {
            UiCommand::Notify { anchor: got, .. } => assert_eq!(got, Some(anchor)),
            other => panic!("意外命令：{other:?}"),
        }
        match locate_result_command(NotificationLevel::Info, None, "完成".to_owned()) {
            UiCommand::Notify { anchor, .. } => assert_eq!(anchor, None),
            other => panic!("意外命令：{other:?}"),
        }
        // 触发前的即时提示（正在定位/未选择/无可定位）也锚定到「定位」按钮/菜单项。
        let ctx = egui::Context::default();
        let mut state = app_state();
        let mut page = QueuePageState::default();
        let snapshot = QueueUiSnapshot::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        request_locate(
            &mut state,
            &ctx,
            &mut page,
            &snapshot,
            Vec::new(),
            LocateMode::Outputs,
            &cmd_tx,
            Some(anchor),
        );
        let notice = state.notifications.back().expect("未选择任务时应提示");
        assert_eq!(notice.anchor, Some(anchor));
        // 无锚点路径（例如内部调用）保持普通通知。
        request_locate(
            &mut state,
            &ctx,
            &mut page,
            &snapshot,
            Vec::new(),
            LocateMode::Outputs,
            &cmd_tx,
            None,
        );
        assert_eq!(state.notifications.back().unwrap().anchor, None);
    }

    /// 队列页快照读取必须直接复用桥发布的 `Arc<QueueUiSnapshot>`，
    /// 刷新间隔内不重新取快照/不深克隆；失效或到期后才再次读取。
    #[test]
    fn ui_renders_shared_snapshot_without_rebuild() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct SharedSnapshotBridge {
            shared: Arc<QueueUiSnapshot>,
            snapshot_calls: AtomicUsize,
            shared_calls: AtomicUsize,
        }

        impl QueueBridge for SharedSnapshotBridge {
            fn snapshot(&self) -> QueueUiSnapshot {
                self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
                (*self.shared).clone()
            }

            fn snapshot_shared(&self) -> Arc<QueueUiSnapshot> {
                self.shared_calls.fetch_add(1, Ordering::SeqCst);
                Arc::clone(&self.shared)
            }

            fn send(&self, _command: QueueUiCommand) {}
        }

        let shared_snapshot = Arc::new(QueueUiSnapshot {
            tasks: vec![task("shared", QueueTaskState::Pending)],
            ..QueueUiSnapshot::default()
        });
        let bridge_impl = Arc::new(SharedSnapshotBridge {
            shared: Arc::clone(&shared_snapshot),
            snapshot_calls: AtomicUsize::new(0),
            shared_calls: AtomicUsize::new(0),
        });
        let bridge_handle: Arc<dyn QueueBridge> = bridge_impl.clone();
        let provider = || Some(Arc::clone(&bridge_handle));
        let state = app_state();
        let mut page = QueuePageState::default();
        let interval = Duration::from_millis(1000);
        let t0 = Instant::now();

        let first = obtain_snapshot_with(&mut page, &state, interval, t0, &provider);
        assert!(
            Arc::ptr_eq(&first, &shared_snapshot),
            "UI 应直接拿到桥发布的共享 Arc，而不是重建快照"
        );
        assert_eq!(first.tasks.len(), 1);
        assert_eq!(first.tasks[0].id, "shared");
        assert_eq!(
            bridge_impl.shared_calls.load(Ordering::SeqCst),
            1,
            "首次到期读取共享快照一次"
        );
        assert_eq!(
            bridge_impl.snapshot_calls.load(Ordering::SeqCst),
            0,
            "不得走 owned snapshot 重建/深克隆"
        );
        assert!(
            page.cached_snapshot
                .as_ref()
                .is_some_and(|cached| Arc::ptr_eq(cached, &shared_snapshot)),
            "页面缓存应为同一 Arc"
        );

        // 刷新间隔内复用缓存 Arc，不再次取快照。
        let second = obtain_snapshot_with(
            &mut page,
            &state,
            interval,
            t0 + Duration::from_millis(999),
            &provider,
        );
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(
            bridge_impl.shared_calls.load(Ordering::SeqCst),
            1,
            "刷新间隔内不得重新读取共享快照"
        );

        // 到期后只读取一次共享快照，仍为同一发布的 Arc。
        let third = obtain_snapshot_with(&mut page, &state, interval, t0 + interval, &provider);
        assert!(Arc::ptr_eq(&third, &shared_snapshot));
        assert_eq!(bridge_impl.shared_calls.load(Ordering::SeqCst), 2);
        assert_eq!(bridge_impl.snapshot_calls.load(Ordering::SeqCst), 0);

        // 页面失效（发送命令后）会触发下一次重新读取。
        page.invalidate_snapshot();
        let fourth = obtain_snapshot_with(
            &mut page,
            &state,
            interval,
            t0 + interval + Duration::from_millis(1),
            &provider,
        );
        assert!(Arc::ptr_eq(&fourth, &shared_snapshot));
        assert_eq!(bridge_impl.shared_calls.load(Ordering::SeqCst), 3);

        // 无桥回退路径同样按间隔复用 Arc（不逐帧重建占位快照）。
        let mut fallback_page = QueuePageState::default();
        let fallback_bridge = || None;
        let fallback_first =
            obtain_snapshot_with(&mut fallback_page, &state, interval, t0, &fallback_bridge);
        let fallback_second = obtain_snapshot_with(
            &mut fallback_page,
            &state,
            interval,
            t0 + Duration::from_millis(10),
            &fallback_bridge,
        );
        assert!(Arc::ptr_eq(&fallback_first, &fallback_second));

        // 真实 render 路径：同一刷新间隔内连续两帧复用同一缓存快照 Arc（无桥占位路径）。
        let ctx = egui::Context::default();
        let mut render_state = app_state();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let run_frame = |state: &mut AppState, ctx: &egui::Context| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| render(state, ui, &cmd_tx));
            output.textures_delta.clear();
        };
        run_frame(&mut render_state, &ctx);
        let first_cached = ctx
            .data(|data| data.get_temp::<QueuePageState>(page_state_id()))
            .expect("render 应写回页面状态")
            .cached_snapshot
            .expect("render 应缓存快照 Arc");
        run_frame(&mut render_state, &ctx);
        let second_cached = ctx
            .data(|data| data.get_temp::<QueuePageState>(page_state_id()))
            .expect("render 应写回页面状态")
            .cached_snapshot
            .expect("render 应缓存快照 Arc");
        assert!(
            Arc::ptr_eq(&first_cached, &second_cached),
            "刷新间隔内 render 应复用同一快照 Arc，不逐帧重建"
        );
    }

    /// 队列页拖放/菜单共用异步批量提交：登记 Queue 来源 pending、一次请求、
    /// 不查缺失、不触碰准备列表；pending 期间防重入并提示。
    #[test]
    fn queue_drop_submits_async_batch_and_blocks_reentry() {
        use crate::state::PreparedFile;

        struct CaptureBridge {
            requests: Mutex<Vec<QueueBatchAddRequest>>,
        }

        impl QueueBridge for CaptureBridge {
            fn snapshot(&self) -> QueueUiSnapshot {
                QueueUiSnapshot::default()
            }

            fn send(&self, _command: QueueUiCommand) {}

            fn add_preset_files(&self, request: QueueBatchAddRequest) {
                self.requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(request);
            }
        }

        let bridge = CaptureBridge {
            requests: Mutex::new(Vec::new()),
        };
        let mut state = app_state();
        state.prepared_files = vec![PreparedFile::from_path(PathBuf::from("/videos/keep.mp4"))];
        let anchor = egui::Rect::from_min_size(egui::pos2(10.0, 100.0), egui::vec2(600.0, 300.0));
        state.queue_list_anchor = Some(anchor);

        assert!(submit_queue_batch_with(
            &mut state,
            Some(&bridge),
            vec![
                "/videos/drop.mp4".to_owned(),
                "/videos/drop2.mkv".to_owned()
            ],
        ));
        assert!(state.queue_add_pending(), "拖入后应进入队列来源 pending");
        let requests = bridge
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(requests.len(), 1, "一次拖入只提交一个批量请求");
        assert_eq!(requests[0].origin, QueueBatchOrigin::Queue);
        assert!(!requests[0].check_missing, "队列来源不做缺失检查");
        assert_ne!(requests[0].request_id, 0);
        assert_eq!(
            requests[0].paths,
            vec![
                "/videos/drop.mp4".to_owned(),
                "/videos/drop2.mkv".to_owned()
            ]
        );
        assert_eq!(
            state.prepared_files.len(),
            1,
            "队列页批量提交不得触碰准备列表"
        );

        // pending 期间再次拖入：被消费但不再发请求，提示稍候。
        assert!(submit_queue_batch_with(
            &mut state,
            Some(&bridge),
            vec!["/videos/again.mp4".to_owned()],
        ));
        assert_eq!(
            bridge
                .requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            1,
            "pending 期间不得重复提交"
        );
        let notice = state.notifications.back().expect("应有 pending 提示");
        assert_eq!(notice.level, NotificationLevel::Info);
        assert_eq!(notice.text, crate::state::BATCH_ADD_PENDING_TIP);
        assert_eq!(notice.anchor, Some(anchor));

        // 无桥：不登记 pending、不提示（由调用方决定回退准备列表）。
        let mut idle = app_state();
        assert!(!submit_queue_batch_with(
            &mut idle,
            None,
            vec!["/videos/x.mp4".to_owned()],
        ));
        assert!(!idle.queue_add_pending());
        assert!(idle.notifications.is_empty());
    }
}

// ---------------------------------------------------------------------------
// 队列表格「主行带」对齐回归（headless 渲染 + 软件光栅化截图）
// ---------------------------------------------------------------------------
//
// 用户反馈：编码队列页里任务名文字与其它列文字在垂直方向不齐，为显示日志行预留
// 空间后更明显。本模块把这条反馈变成可复现的 headless 断言：
// 1. 构造 3 类行（无日志 / Running + 日志 / Error + 日志），用真实 `render_table`
//    渲染两帧，按 `Shape::Text` 的几何量出名称首行与状态/进度列文字的 `rect.top`
//    与文字基线；
// 2. 断言「主行带」不变量：名称首行与其它列文字基线一致、日志行仍完整落在名称
//    下方、有日志行时不把其它列文字顶偏；
// 3. 同一帧的网格用软件光栅化器画成 PNG（仅在设置
//    `FFMPEGFREEUI_RS_QUEUE_ALIGN_PNG` 时落盘），供人眼复核修前/修后差异。
//
// 说明：表格「主行带」= 行顶部起 `theme.table_row_height` 高的区域，等价于没有
// 日志行时的整行高度；所有列的主行文字都在这个带内垂直居中，日志行只占用名称列
// 下方新增的底部带。
#[cfg(test)]
mod row_alignment_tests {
    use super::*;
    use crate::theme::Theme;
    use ffmpegfreeui_rs_core::settings::DataPaths;
    use std::collections::HashMap;

    /// 截图画幅（逻辑点；像素比 1.0，与既有 1280 宽截图画幅一致）。
    const SCREEN_WIDTH: f32 = 1280.0;
    /// 表头 + 3 行（40 + 60 + 60）留白后的画幅高度。
    const SCREEN_HEIGHT: f32 = 240.0;
    /// 输出 PNG 的环境变量（值 = 目标文件路径）；未设置时不落盘。
    const PNG_ENV: &str = "FFMPEGFREEUI_RS_QUEUE_ALIGN_PNG";

    /// 基线容差：名称用 body（13.3，行高 16、ascent 13）字号、其它列用 small（12，
    /// 行高 14、ascent 11）字号，同一主行带内垂直居中后基线差只有字号缩放的零头
    /// （实测 1.0px）；留 0.5px 亚像素余量。修复前实测差 9px（无日志行）/ 19px（有日志行）。
    const BASELINE_TOLERANCE: f32 = 1.5;
    /// `rect.top` 容差：两字号行高 16/14 居中后 top 天然差 (16-14)/2 = 1.0px，
    /// 同样留 0.5px 亚像素余量。修复前实测差 11px（无日志行）/ 21px（有日志行）。
    const TOP_TOLERANCE: f32 = 1.5;

    const NAME_NO_LOG: &str = "无日志任务.mkv";
    const NAME_RUNNING: &str = "运行中任务.mkv";
    const NAME_ERROR: &str = "错误任务.mkv";
    /// Issue #10 的 3FUI 原版完整原始进度行（8 个字段原样保留，供布局与截图回归）。
    const LOG_RUNNING: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
    const LOG_ERROR: &str = "Conversion failed after retry; 输出已保留";

    /// 一帧中某个文本段的几何（左上角/底边/文字基线，逻辑点）。
    #[derive(Debug, Clone, PartialEq)]
    struct TextProbe {
        /// 文本内容。
        text: String,
        /// 绘制起点 x（= Label rect 左边）。
        left: f32,
        /// 绘制终点 x（= Label 文字右边界）。
        right: f32,
        /// 绘制起点 y（= Label rect 顶边）。
        top: f32,
        /// 文本底边。
        bottom: f32,
        /// 第一行文字基线（屏幕坐标）。
        baseline: f32,
        /// 布局是否因可用宽度不足而尾部省略（`Galley::elided`）。
        elided: bool,
    }

    /// 收集本帧所有文本段的几何。
    fn text_probes(output: &egui::FullOutput) -> Vec<TextProbe> {
        let mut out = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<TextProbe>) {
            match shape {
                egui::Shape::Text(text) => {
                    // TextShape.pos 是 galley 原点；行内 glyph.pos.y 是相对行的基线偏移。
                    let baseline = text.galley.rows.first().map_or(text.pos.y, |placed| {
                        let glyph_offset =
                            placed.row.glyphs.first().map_or(0.0, |glyph| glyph.pos.y);
                        text.pos.y + placed.pos.y + glyph_offset
                    });
                    out.push(TextProbe {
                        text: text.galley.text().to_owned(),
                        left: text.pos.x,
                        right: text.pos.x + text.galley.size().x,
                        top: text.pos.y,
                        bottom: text.pos.y + text.galley.size().y,
                        baseline,
                        elided: text.galley.elided,
                    });
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    /// 按文本精确查找一段文字（找不到时把本帧全部文本写进失败信息）。
    fn probe<'a>(probes: &'a [TextProbe], needle: &str) -> &'a TextProbe {
        probes
            .iter()
            .find(|entry| entry.text == needle)
            .unwrap_or_else(|| {
                let texts: Vec<&str> = probes.iter().map(|entry| entry.text.as_str()).collect();
                panic!("本帧没有文本「{needle}」，实际文本：{texts:?}")
            })
    }

    /// 3 类行共用的任务快照字段（数值不参与对齐断言，只为截图可读）。
    fn probe_task(id: &str, name: &str, state: QueueTaskState) -> QueueTaskUi {
        QueueTaskUi {
            id: id.to_owned(),
            name: name.to_owned(),
            state,
            progress: 0.42,
            speed_text: "1.02x".to_owned(),
            output_size_text: "8.0 MiB".to_owned(),
            estimate_size_text: "19.1 MiB".to_owned(),
            quality_text: "CRF 38".to_owned(),
            bitrate_text: "1677.7 kb/s".to_owned(),
            remaining_text: "00:25:12".to_owned(),
            elapsed_text: "00:17:20".to_owned(),
            ..QueueTaskUi::default()
        }
    }

    /// 无日志 / Running + 日志 / Error + 日志 三类行。
    fn probe_snapshot() -> QueueUiSnapshot {
        let no_log = probe_task("no-log", NAME_NO_LOG, QueueTaskState::Completed);
        let mut running = probe_task("running", NAME_RUNNING, QueueTaskState::Running);
        running.latest_log = Some(LOG_RUNNING.to_owned());
        let mut error = probe_task("error", NAME_ERROR, QueueTaskState::Error);
        error.latest_log = Some(LOG_ERROR.to_owned());
        error.log_is_error = true;
        let mut snapshot = QueueUiSnapshot {
            tasks: vec![no_log, running, error],
            ..QueueUiSnapshot::default()
        };
        for (id, text) in [("no-log", "100%"), ("running", "42.0%"), ("error", "17.5%")] {
            snapshot
                .progress_texts
                .insert(id.to_owned(), text.to_owned());
        }
        snapshot
    }

    /// 一次 headless 渲染的结果：活着的 `Context`（tessellate 需要字体/纹理配置）、
    /// 最后一帧输出、本帧文本几何、累计纹理（字体图集）与最后一帧的页面状态
    /// （列矩形、选择集合等回归断言用）。
    struct Frame {
        ctx: egui::Context,
        output: egui::FullOutput,
        probes: Vec<TextProbe>,
        textures: HashMap<egui::TextureId, egui::ColorImage>,
        page: QueuePageState,
    }

    /// 累计纹理增删（字体图集第一帧是整图、后续帧是补丁）。
    fn apply_textures(
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        delta: &egui::TexturesDelta,
    ) {
        for (id, image_deltas) in &delta.set {
            for image_delta in image_deltas {
                let egui::ImageData::Color(image) = &image_delta.image;
                let Some([patch_x, patch_y]) = image_delta.pos else {
                    textures.insert(*id, image.as_ref().clone());
                    continue;
                };
                let Some(target) = textures.get_mut(id) else {
                    continue;
                };
                let target_width = target.size[0];
                let target_height = target.size[1];
                for (row, chunk) in image.pixels.chunks_exact(image.size[0]).enumerate() {
                    for (col, pixel) in chunk.iter().enumerate() {
                        let (x, y) = (patch_x + col, patch_y + row);
                        if x < target_width && y < target_height {
                            target.pixels[y * target_width + x] = *pixel;
                        }
                    }
                }
            }
        }
    }

    /// 渲染队列表格两帧（第二帧布局已稳定），返回最后一帧的几何与纹理。
    fn render_frame(theme: &Theme) -> Frame {
        render_scenario(
            theme,
            &probe_snapshot(),
            HashSet::new(),
            None,
            None,
            egui::vec2(SCREEN_WIDTH, SCREEN_HEIGHT),
        )
    }

    /// 按指定快照/选择/指针/框选渲染队列表格三帧（悬停高亮在第二帧才生效），
    /// 返回最后一帧的几何与纹理。截图与几何回归共用同一条渲染路径。
    fn render_scenario(
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        selected: HashSet<String>,
        pointer: Option<egui::Pos2>,
        band: Option<BandSelect>,
        size: egui::Vec2,
    ) -> Frame {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        // 预设框选状态逐帧回填：截图取最后一帧，框选矩形与选中结果都要留在画面上。
        let preset_band = band.clone();
        let mut page = QueuePageState {
            selected,
            band,
            ..QueuePageState::default()
        };
        let mut pending = Pending::default();
        let mut textures = HashMap::new();
        let mut probes = Vec::new();
        let mut last_output = None;
        for frame_index in 0..3 {
            page.band = preset_band.clone();
            let mut events = Vec::new();
            // 第 1 帧把指针移到目标行：egui_extras 第 2 帧按上一帧 response 画悬停底色。
            if let Some(pos) = pointer
                && frame_index == 1
            {
                events.push(egui::Event::PointerMoved(pos));
            }
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::NONE
                            .fill(theme.bg)
                            .inner_margin(egui::Margin::same(8)),
                    )
                    .show(ui, |ui| {
                        render_table(ui, theme, snapshot, &mut page, &mut pending, true);
                    });
            });
            apply_textures(&mut textures, &output.textures_delta);
            // 纹理增量必须被“消费”掉（epaint 在 Drop 时断言），这里已累计到本地图集。
            output.textures_delta.clear();
            probes = text_probes(&output);
            last_output = Some(output);
        }
        Frame {
            ctx,
            output: last_output.expect("至少渲染一帧"),
            probes,
            textures,
            page,
        }
    }

    /// 断言主行带对齐不变量：名称首行与状态/进度列文字的基线与 `rect.top` 一致。
    ///
    /// 由 dark/light 两个主题共用（几何与调色板无关，浅色只是换色板）：
    /// 修复前 dark 主题实测 Δtop 为 -11px（无日志行）/ -21px（有日志行）。
    fn assert_main_line_alignment(theme: &Theme, tag: &str) {
        let frame = render_frame(theme);
        for (name, status, progress) in [
            (NAME_NO_LOG, "已完成", "100%"),
            (NAME_RUNNING, "正在处理", "42.0%"),
            (NAME_ERROR, "错误", "17.5%"),
        ] {
            let name_probe = probe(&frame.probes, name);
            for other in [probe(&frame.probes, status), probe(&frame.probes, progress)] {
                let baseline_gap = (name_probe.baseline - other.baseline).abs();
                assert!(
                    baseline_gap <= BASELINE_TOLERANCE,
                    "{tag}：「{name}」首行基线 {:.2} 与「{}」基线 {:.2} 差 {baseline_gap:.2}px\
                     （容差 {BASELINE_TOLERANCE}）",
                    name_probe.baseline,
                    other.text,
                    other.baseline
                );
                let top_gap = (name_probe.top - other.top).abs();
                assert!(
                    top_gap <= TOP_TOLERANCE,
                    "{tag}：「{name}」首行 rect.top {:.2} 与「{}」rect.top {:.2} 差 {top_gap:.2}px\
                     （容差 {TOP_TOLERANCE}；body/small 行高差本身 2px）",
                    name_probe.top,
                    other.text,
                    other.top
                );
            }
        }
    }

    /// 名称首行（第一行）与状态/进度列文字的基线与 `rect.top` 一致——无论该行是否
    /// 在主行下方显示原始日志底行（用户反馈的核心问题）。
    ///
    /// 深色 + 浅色两个调色板都断言同一不变量：状态圆点/行底色在浅色下是不同 token，
    /// 若哪天有人按主题单独调布局，这里会红。
    #[test]
    fn queue_name_first_line_matches_status_and_progress_columns() {
        assert_main_line_alignment(&Theme::dark(), "dark");
        let light = Theme::light();
        assert!(light.is_light(), "浅色用当前提：应拿到浅色调色板");
        assert_main_line_alignment(&light, "light");
    }

    /// 原始日志底行只占主行下方新增的底部带：名字与其它列的主行位置不受影响，
    /// 底行本身落在名称文字下方、与名称左对齐并向右跨过整行。
    #[test]
    fn queue_latest_log_keeps_main_line_and_sits_below_name() {
        let frame = render_frame(&Theme::dark());
        let mut gaps = Vec::new();
        for (name, status, log) in [
            (NAME_NO_LOG, "已完成", None),
            (NAME_RUNNING, "正在处理", Some(LOG_RUNNING)),
            (NAME_ERROR, "错误", Some(LOG_ERROR)),
        ] {
            let name_probe = probe(&frame.probes, name);
            let status_probe = probe(&frame.probes, status);
            gaps.push(name_probe.top - status_probe.top);
            let Some(log) = log else {
                continue;
            };
            let log_probe = probe(&frame.probes, log);
            assert!(
                log_probe.top >= name_probe.bottom,
                "日志行「{log}」应完整落在名称下方：log.top={:.2}，name.bottom={:.2}",
                log_probe.top,
                name_probe.bottom
            );
            assert!(
                (log_probe.left - name_probe.left).abs() <= 0.5,
                "日志行应与名称左对齐：log.left={:.2}，name.left={:.2}",
                log_probe.left,
                name_probe.left
            );
        }
        // 无日志行与有日志行的「名称首行 - 状态列」偏移必须一致：
        // 日志行不得把其它列文字顶偏，也不得把名称首行抬高/压低。
        let base_gap = gaps[0];
        for (index, gap) in gaps.iter().enumerate() {
            assert!(
                (gap - base_gap).abs() <= BASELINE_TOLERANCE,
                "第 {index} 行的「名称首行 - 状态列」偏移 {gap:.2}px 与无日志行 {base_gap:.2}px 不一致"
            );
        }
    }

    /// Issue #10：运行中任务卡片底行显示 3FUI 原版整条原始进度行，从卡片左正文内边距
    /// 横跨全部 8 列到卡片右侧可用宽度；1200×700 标准宽下完整不省略，主行各列仍在
    /// 原位、底行位于主行下方且不越出卡片/不与相邻行重叠。
    #[test]
    fn queue_issue10_bottom_progress_line_spans_card_and_shows_full_raw_line() {
        let theme = Theme::dark();
        let size = egui::vec2(1200.0, 700.0);
        let snapshot = scenario_snapshot();
        let frame = render_scenario(&theme, &snapshot, set(&["running"]), None, None, size);
        let rows = frame.page.table_row_rects.clone();
        let cols = frame.page.table_column_rects.clone();
        assert_eq!(cols.len(), 8, "主行必须保持 8 列结构");
        assert_eq!(rows.len(), 4, "应渲染 4 条任务行");
        let card = rows[1];
        let log = probe(&frame.probes, LOG_RUNNING);
        assert_eq!(log.text, LOG_RUNNING, "底行应逐字保留原始进度行");
        for field in [
            "frame= 557",
            "fps=542",
            "q=97.0",
            "size= 768KiB",
            "time=00:00:09.99",
            "bitrate= 629.6kbits/s",
            "speed=9.72x",
            "elapsed=0:00:01.02",
        ] {
            assert!(
                log.text.contains(field),
                "底行应包含原始字段「{field}」：{}",
                log.text
            );
        }
        assert!(
            !log.elided,
            "1200×700 标准宽下应完整显示整条进度行（不得尾部省略）"
        );
        let expected_left = card.left() + QUEUE_CELL_PADDING_LEFT;
        assert!(
            (log.left - expected_left).abs() <= 0.5,
            "底行左缘 {:.2} 应从卡片左正文内边距 {expected_left:.2} 起绘",
            log.left
        );
        assert!(
            log.right > cols[0].right() + 200.0,
            "底行右缘 {:.2} 应大幅跨过第一列右缘 {:.2}（不是第一列内截断）",
            log.right,
            cols[0].right()
        );
        assert!(
            log.right > cols[4].right(),
            "底行应延伸越过大小/预估列右缘：log.right={:.2}，col4.right={:.2}",
            log.right,
            cols[4].right()
        );
        assert!(
            log.right <= card.right() - QUEUE_CELL_PADDING_RIGHT + 0.5,
            "底行右缘 {:.2} 应落在卡片可用宽度内（card.right={:.2}）",
            log.right,
            card.right()
        );
        assert!(
            log.left >= card.left() && log.bottom <= card.bottom(),
            "底行 {log:?} 不得越出任务卡片 {card:?}"
        );
        let main_cells = [
            NAME_RUNNING,
            "正在处理",
            "42.0%",
            "1.02x",
            "8.0 MiB - 19.1 MiB",
            "CRF 38",
            "1677.7 kb/s",
            "00:25:12 - 00:17:20",
        ];
        let mut name_bottom = 0.0;
        for text in main_cells {
            let main = frame
                .probes
                .iter()
                .find(|entry| {
                    entry.text == text && entry.top >= card.top() && entry.bottom <= card.bottom()
                })
                .unwrap_or_else(|| panic!("运行中行缺少主行文本「{text}」"));
            assert!(
                main.bottom <= log.top + 0.01,
                "主行「{text}」底边 {:.2} 不得被底行 top {:.2} 覆盖",
                main.bottom,
                log.top
            );
            if text == NAME_RUNNING {
                name_bottom = main.bottom;
            }
        }
        assert!(
            log.top >= name_bottom + 0.5,
            "底行 top {:.2} 应位于名称主行底边 {:.2} 下方",
            log.top,
            name_bottom
        );
        assert!(
            (card.height() - row_height(&theme, &snapshot.tasks[1], true)).abs() <= 0.5,
            "带底行的行高应沿用 row_height 口径：card={:.2}，expected={:.2}",
            card.height(),
            row_height(&theme, &snapshot.tasks[1], true)
        );
        for pair in rows.windows(2) {
            assert!(
                pair[0].bottom() <= pair[1].top(),
                "相邻任务行不应重叠/受底行挤压：{:?} / {:?}",
                pair[0],
                pair[1]
            );
        }
        println!(
            "Issue #10 几何：card=({:.1}..{:.1}, {:.1}..{:.1}) col0.right={:.1} col4.right={:.1} log=(left={:.1}, right={:.1}, top={:.1}, bottom={:.1}) elided={}",
            card.left(),
            card.right(),
            card.top(),
            card.bottom(),
            cols[0].right(),
            cols[4].right(),
            log.left,
            log.right,
            log.top,
            log.bottom,
            log.elided
        );
        // 人工复核用截图：设置 FFMPEGFREEUI_RS_QUEUE_ISSUE10_PNG=<文件路径> 时落盘。
        let Some(path) = std::env::var_os("FFMPEGFREEUI_RS_QUEUE_ISSUE10_PNG") else {
            return;
        };
        let dims = [size.x as usize, size.y as usize];
        let pixels = rasterize(&frame, dims, theme.bg);
        write_png(std::path::Path::new(&path), dims, &pixels);
        println!(
            "已写出 Issue #10 队列底行截图：{}",
            std::path::Path::new(&path).display()
        );
    }

    /// Issue #10：`show_latest_log=false` 时底行保持隐藏、行高恢复；主行 8 列内容仍在。
    #[test]
    fn queue_bottom_progress_line_respects_show_latest_log_setting() {
        let theme = Theme::dark();
        let size = egui::vec2(1200.0, 700.0);
        let snapshot = scenario_snapshot();
        for (show_latest_log, expect_bottom) in [(true, true), (false, false)] {
            let ctx = harness_context(&theme);
            let mut page = QueuePageState::default();
            let mut textures = HashMap::new();
            let mut probes = Vec::new();
            for _ in 0..2 {
                probes = harness_frame_ex(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut textures,
                    size,
                    Vec::new(),
                    show_latest_log,
                    None,
                );
            }
            assert_eq!(
                probes.iter().any(|entry| entry.text == LOG_RUNNING),
                expect_bottom,
                "show_latest_log={show_latest_log} 时运行中底行显隐不符"
            );
            assert_eq!(
                probes.iter().any(|entry| entry.text == LOG_PAUSED),
                expect_bottom,
                "show_latest_log={show_latest_log} 时已暂停底行显隐不符"
            );
            assert_eq!(page.table_column_rects.len(), 8, "主行 8 列结构不变");
            let running_row = page.table_row_rects[1];
            let expected_height = if show_latest_log {
                theme.table_row_height + theme.font_small + 8.0
            } else {
                theme.table_row_height
            };
            assert!(
                (running_row.height() - expected_height).abs() <= 0.5,
                "show_latest_log={show_latest_log} 时运行中行高 {:.2} 应为 {:.2}",
                running_row.height(),
                expected_height
            );
            for text in [
                NAME_RUNNING,
                "正在处理",
                "42.0%",
                "1.02x",
                "8.0 MiB - 19.1 MiB",
                "CRF 38",
                "1677.7 kb/s",
                "00:25:12 - 00:17:20",
            ] {
                assert!(
                    probes.iter().any(|entry| entry.text == text),
                    "show_latest_log={show_latest_log} 时主行「{text}」应保持显示"
                );
            }
        }
    }

    /// Issue #10：窄幅时底行单行尾部省略并裁剪在卡片内；悬停被省略的底行弹出完整原文
    /// tooltip，整行悬停/点击（含第一列之外）不被底行截击。
    #[test]
    fn queue_issue10_bottom_progress_line_truncates_inside_card_and_hover_shows_full_text() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(520.0, 320.0);
        let mut probes = Vec::new();
        for _ in 0..3 {
            probes = harness_frame_ex(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
                true,
                Some(0.1),
            );
        }
        let rows = page.table_row_rects.clone();
        let cols = page.table_column_rects.clone();
        assert_eq!(cols.len(), 8);
        assert_eq!(rows.len(), 4);
        let card = rows[1];
        let log = probe(&probes, LOG_RUNNING).clone();
        assert!(
            log.elided,
            "窄幅 520px 下完整原始进度行应尾部省略而不是换行：right={:.2}",
            log.right
        );
        assert!(
            (log.left - (card.left() + QUEUE_CELL_PADDING_LEFT)).abs() <= 0.5,
            "窄幅底行仍应从卡片左正文内边距起绘：left={:.2}，card.left={:.2}",
            log.left,
            card.left()
        );
        assert!(
            log.right <= card.right() + 0.01,
            "窄幅底行不得溢出卡片右边界：right={:.2}，card.right={:.2}",
            log.right,
            card.right()
        );
        assert!(
            log.top >= card.top() && log.bottom <= card.bottom(),
            "窄幅底行不得纵向越出卡片：{log:?} / {card:?}"
        );
        assert!(
            log.bottom - log.top <= theme.font_small + 4.5,
            "底行必须保持单行：高度 {:.2}",
            log.bottom - log.top
        );
        // 指针落在第一列右边界之外、底行文字区域内。
        let pointer = egui::pos2(
            (cols[0].right() + 60.0).min(card.right() - 24.0),
            log.top + 6.0,
        );
        assert!(
            pointer.x > cols[0].right(),
            "悬停/点击探针应位于第一列之外：pointer={pointer:?}，col0.right={:.2}",
            cols[0].right()
        );
        let mut time = 0.2;
        let mut tooltip_seen = false;
        for _ in 0..14 {
            let events = if tooltip_seen {
                Vec::new()
            } else if time <= 0.25 {
                vec![egui::Event::PointerMoved(pointer)]
            } else {
                Vec::new()
            };
            probes = harness_frame_ex(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                events,
                true,
                Some(time),
            );
            if probes
                .iter()
                .any(|entry| entry.text == LOG_RUNNING && !entry.elided)
            {
                tooltip_seen = true;
                break;
            }
            time += 0.1;
        }
        assert!(
            tooltip_seen,
            "悬停被省略的底行应显示完整原文 tooltip；当前文本：{:?}",
            probes.iter().map(|entry| &entry.text).collect::<Vec<_>>()
        );
        assert_eq!(
            page.hovered_task.as_deref(),
            Some("running"),
            "悬停底行文字仍应保持整行悬停高亮"
        );
        // 点击底行（已跨过第一列）仍由整行响应选中任务，不被底行文字截击。
        page.selected.clear();
        probes = harness_frame_ex(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![
                egui::Event::PointerMoved(pointer),
                pointer_press(pointer, egui::Modifiers::NONE),
                pointer_release(pointer),
            ],
            true,
            Some(time + 0.1),
        );
        assert_eq!(
            page.selected,
            set(&["running"]),
            "点击跨列底行区域仍应选中所在行；当前文本：{:?}",
            probes.iter().map(|entry| &entry.text).collect::<Vec<_>>()
        );
    }

    /// 复核截图：设置 `FFMPEGFREEUI_RS_QUEUE_ALIGN_PNG=<文件路径>` 时把同一帧的
    /// 网格软件光栅化后写 PNG（常规测试运行不落盘），并打印每段文字的几何。
    #[test]
    fn queue_table_alignment_screenshot() {
        let frame = render_frame(&Theme::dark());
        for entry in &frame.probes {
            println!(
                "top={:>6.1} bottom={:>6.1} baseline={:>6.1} left={:>6.1} {:?}",
                entry.top, entry.bottom, entry.baseline, entry.left, entry.text
            );
        }
        let Some(path) = std::env::var_os(PNG_ENV) else {
            return;
        };
        let size = [SCREEN_WIDTH as usize, SCREEN_HEIGHT as usize];
        let pixels = rasterize(&frame, size, Theme::dark().bg);
        let path = std::path::Path::new(&path);
        write_png(path, size, &pixels);
        println!("已写出队列对齐截图：{}", path.display());
    }

    // ---- 表头/内边距/选中/框选 截图与几何回归 ----

    /// 截图/回归场景画幅（逻辑点；1280 宽与既有截图画幅一致）。
    const SCENARIO_WIDTH: f32 = 1280.0;
    /// 4 行（40×4）+ 表头 40 + 余量，留出表格下方空白（框选起点区）。
    const SCENARIO_HEIGHT: f32 = 320.0;
    /// 输出 PNG 的环境变量（值 = 文件前缀，如 `artifacts/ui-polish/before`）；
    /// 未设置时不落盘。
    const UI_PNG_ENV: &str = "FFMPEGFREEUI_RS_QUEUE_UI_PNG";

    const NAME_PENDING: &str = "等待开始片段.mkv";
    const NAME_PAUSED: &str = "已暂停任务.mkv";
    const NAME_DONE: &str = "已完成任务.mkv";
    const LOG_PAUSED: &str =
        "frame= 2401 fps= 33 q=28.0 size= 20480KiB speed=0.471x elapsed=0:00:12.05";

    /// 截图/回归场景：未处理 / 运行中（带日志）/ 已暂停（带日志 + 剩余/已用）/ 已完成。
    ///
    /// 覆盖 3FUI 原版截图的四个要点：表头、选中行（多选）、行内最新日志、暂停任务的
    /// `剩余 - 已用`（`5m52s - 2s`）。
    fn scenario_snapshot() -> QueueUiSnapshot {
        let mut pending = probe_task("pending", NAME_PENDING, QueueTaskState::Pending);
        // 未处理任务的时间列为空（3FUI `默认时间文本`）。
        pending.remaining_text.clear();
        pending.elapsed_text.clear();
        let mut running = probe_task("running", NAME_RUNNING, QueueTaskState::Running);
        running.latest_log = Some(LOG_RUNNING.to_owned());
        let mut paused = probe_task("paused", NAME_PAUSED, QueueTaskState::Paused);
        paused.latest_log = Some(LOG_PAUSED.to_owned());
        paused.remaining_text = "5m52s".to_owned();
        paused.elapsed_text = "2s".to_owned();
        // 完成任务的时间列为「耗时 …」（适配层 `format_old_elapsed` 的产物）。
        let mut done = probe_task("done", NAME_DONE, QueueTaskState::Completed);
        done.remaining_text.clear();
        done.elapsed_text = "耗时 3 分 12 秒".to_owned();
        let mut snapshot = QueueUiSnapshot {
            tasks: vec![pending, running, paused, done],
            ..QueueUiSnapshot::default()
        };
        for (id, text) in [
            ("pending", ""),
            ("running", "42.0%"),
            ("paused", "17.5%"),
            ("done", "100%"),
        ] {
            snapshot
                .progress_texts
                .insert(id.to_owned(), text.to_owned());
        }
        snapshot
    }

    /// 场景选中集合：多选「运行中 + 已暂停」两行。
    fn scenario_selection() -> HashSet<String> {
        HashSet::from(["running".to_owned(), "paused".to_owned()])
    }

    /// 选择集合字面量（本模块内使用；`tests` 模块的同名 helper 不可见）。
    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    /// 把一帧按主题渲染成 PNG（`prefix-<theme>-<scenario>.png`）；未设置环境变量时不落盘。
    fn write_scenario_png(
        frame: &Frame,
        prefix: &std::ffi::OsStr,
        theme_tag: &str,
        scenario: &str,
        background: egui::Color32,
    ) {
        let size = [SCENARIO_WIDTH as usize, SCENARIO_HEIGHT as usize];
        let pixels = rasterize(frame, size, background);
        let path = format!(
            "{}-{theme_tag}-{scenario}.png",
            std::path::Path::new(prefix).display()
        );
        let path = std::path::Path::new(&path);
        write_png(path, size, &pixels);
        println!("已写出队列 UI 截图：{}", path.display());
    }

    /// 修前/修后复核截图：多选两行 + 悬停未选中行，深色/浅色各一张。
    ///
    /// 运行方式（`cargo test ... queue_table_polish_screenshot`）：
    /// `FFMPEGFREEUI_RS_QUEUE_UI_PNG=artifacts/ui-polish/before`。
    #[test]
    fn queue_table_polish_screenshot() {
        let snapshot = scenario_snapshot();
        let hover = Some(egui::pos2(600.0, 75.0));
        let Some(prefix) = std::env::var_os(UI_PNG_ENV) else {
            return;
        };
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let frame = render_scenario(
                &theme,
                &snapshot,
                scenario_selection(),
                hover,
                None,
                egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT),
            );
            write_scenario_png(&frame, &prefix, tag, "selected", theme.bg);
        }
    }

    /// 框选进行中的截图（同时断言框选矩形确实结算出选中行）。
    #[test]
    fn queue_band_selection_screenshot() {
        let theme = Theme::dark();
        let mut band = BandSelect::new(egui::pos2(600.0, 300.0), HashSet::new());
        band.update(egui::pos2(900.0, 150.0));
        assert!(band.moved);
        let frame = render_scenario(
            &theme,
            &scenario_snapshot(),
            HashSet::new(),
            None,
            Some(band),
            egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT),
        );
        assert!(
            !frame.page.selected.is_empty(),
            "框选矩形覆盖行时应结算出选中集合"
        );
        let Some(prefix) = std::env::var_os(UI_PNG_ENV) else {
            return;
        };
        write_scenario_png(&frame, &prefix, "dark", "band", theme.bg);
    }

    /// 一帧 headless 渲染（可注入指针事件），返回本帧文本几何。
    #[allow(clippy::too_many_arguments)]
    fn harness_frame(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> Vec<TextProbe> {
        harness_frame_ex(
            ctx, theme, snapshot, page, textures, size, events, true, None,
        )
    }

    /// 一帧 headless 渲染（可指定底行日志开关与帧时间；tooltip 延迟/设置回归使用）。
    #[allow(clippy::too_many_arguments)]
    fn harness_frame_ex(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        events: Vec<egui::Event>,
        show_latest_log: bool,
        time: Option<f64>,
    ) -> Vec<TextProbe> {
        harness_frame_ex_pending(
            ctx,
            theme,
            snapshot,
            page,
            textures,
            size,
            events,
            show_latest_log,
            time,
        )
        .0
    }

    /// 同 [`harness_frame_ex`]，同时返回本帧待处理动作（供双击不应触发动作的断言）。
    #[allow(clippy::too_many_arguments)]
    fn harness_frame_ex_pending(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        events: Vec<egui::Event>,
        show_latest_log: bool,
        time: Option<f64>,
    ) -> (Vec<TextProbe>, Pending) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            time,
            ..egui::RawInput::default()
        };
        let mut pending = Pending::default();
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::NONE
                        .fill(theme.bg)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    render_table(ui, theme, snapshot, page, &mut pending, show_latest_log);
                });
        });
        apply_textures(textures, &output.textures_delta);
        output.textures_delta.clear();
        (text_probes(&output), pending)
    }

    /// 用固定主题/画幅起一个 headless 表格会话（字体与样式已安装）。
    fn harness_context(theme: &Theme) -> egui::Context {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        ctx
    }

    /// 键盘按键按下事件（`modifiers` 显式给出）。
    fn keyboard_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// Tab 键按下事件（键盘进入表格行级焦点控件的入口）。
    fn tab_event() -> egui::Event {
        keyboard_event(egui::Key::Tab, egui::Modifiers::NONE)
    }

    /// 一帧 headless 渲染并返回完整 [`Frame`]；与真实 app 一致不绘制任何键盘焦点环。
    #[allow(clippy::too_many_arguments)]
    fn harness_frame_full(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> Frame {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..egui::RawInput::default()
        };
        let mut pending = Pending::default();
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::NONE
                        .fill(theme.bg)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    render_table(ui, theme, snapshot, page, &mut pending, true);
                });
        });
        apply_textures(textures, &output.textures_delta);
        output.textures_delta.clear();
        let probes = text_probes(&output);
        Frame {
            ctx: ctx.clone(),
            output,
            probes,
            textures: textures.clone(),
            page: page.clone(),
        }
    }

    /// 在像素缓冲的 `region` 内查找与 `color` 各通道差 ≤ `tolerance` 的像素包围盒
    /// `(min_x, min_y, max_x, max_y)`；一个都没有时返回 `None`。
    fn color_bounds(
        pixels: &[[u8; 4]],
        size: [usize; 2],
        color: [u8; 3],
        tolerance: u8,
        region: egui::Rect,
    ) -> Option<(usize, usize, usize, usize)> {
        let close = |pixel: [u8; 4]| {
            [pixel[0], pixel[1], pixel[2]]
                .iter()
                .zip(color.iter())
                .all(|(actual, expected)| actual.abs_diff(*expected) <= tolerance)
        };
        let x0 = region.min.x.floor().max(0.0) as usize;
        let y0 = region.min.y.floor().max(0.0) as usize;
        let x1 = (region.max.x.ceil() as usize).min(size[0]);
        let y1 = (region.max.y.ceil() as usize).min(size[1]);
        let mut bounds: Option<(usize, usize, usize, usize)> = None;
        for y in y0..y1 {
            for x in x0..x1 {
                if close(pixels[y * size[0] + x]) {
                    bounds = Some(match bounds {
                        Some((min_x, min_y, max_x, max_y)) => {
                            (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
                        }
                        None => (x, y, x, y),
                    });
                }
            }
        }
        bounds
    }

    /// 表头单元格矩形（按列）。
    fn column_rects(page: &QueuePageState) -> &[egui::Rect] {
        &page.table_column_rects
    }

    /// 指针按下事件。
    fn pointer_press(pos: egui::Pos2, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers,
        }
    }

    /// 指针释放事件。
    fn pointer_release(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// 在行表 harness 中完成一次真实指针点击（可带修饰键）；每帧推进 0.05s，
    /// 点击后清空修饰键并继续渲染一帧。返回该次点击各帧产生的待处理动作
    /// （用于断言双击编辑框选词不会打开参数/日志）。
    #[allow(clippy::too_many_arguments)]
    fn harness_click_at(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        time: &mut f64,
        pos: egui::Pos2,
        modifiers: egui::Modifiers,
    ) -> Pending {
        let frames = [
            vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::PointerMoved(pos),
            ],
            vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                },
            ],
            vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                },
            ],
            vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)],
        ];
        let mut actions = Pending::default();
        for events in frames {
            *time += 0.05;
            let (_, frame_pending) = harness_frame_ex_pending(
                ctx,
                theme,
                snapshot,
                page,
                textures,
                size,
                events,
                false,
                Some(*time),
            );
            actions.open_log = actions.open_log.or(frame_pending.open_log);
            actions.open_params = actions.open_params.or(frame_pending.open_params);
            actions.open_path = actions.open_path.or(frame_pending.open_path);
            actions.commands.extend(frame_pending.commands);
        }
        actions
    }

    // ---- 表头/内边距/列宽/选中/框选 回归 ----

    /// 像素探针：读软件光栅化后的 RGB（测试画幅固定为 `SCENARIO_*`）。
    fn pixel_at(pixels: &[[u8; 4]], size: [usize; 2], x: f32, y: f32) -> [u8; 3] {
        let index = y as usize * size[0] + x as usize;
        let pixel = pixels[index];
        [pixel[0], pixel[1], pixel[2]]
    }

    /// RGB 三元组（`Color32` → 断言用）。
    fn rgb(color: egui::Color32) -> [u8; 3] {
        [color.r(), color.g(), color.b()]
    }

    /// 像素颜色近似比较（软件光栅化的纹理采样/取整会带来 ±1 误差）。
    fn assert_rgb_near(actual: [u8; 3], expected: [u8; 3], message: &str) {
        let close = actual
            .iter()
            .zip(expected.iter())
            .all(|(actual, expected)| actual.abs_diff(*expected) <= 1);
        assert!(
            close,
            "{message}：实际 {actual:?}，期望 {expected:?}（容差 1）"
        );
    }

    /// R1（复审阻断）：表头背景带与底线必须是**像素级**连续 —— 列间隙不能露出页面底色，
    /// 底线不能在间隙断开。深/浅各断言一次。
    ///
    /// 旧断言只比较相邻填充矩形首尾相接（`header_fill_rect`），而实际绘制发生在
    /// 单元格 `Ui` 内、被 egui_extras 的单元格 clip 裁掉，所以假绿。这里直接光栅化
    /// 真实渲染结果，在列间隙中点取像素：
    /// - 表头中部：必须是 `table_header_bg`（页面底色 `theme.bg` 紧邻其外）；
    /// - 底线 y：必须是 `table_header_separator`。
    #[test]
    fn queue_header_band_is_pixel_continuous_across_column_gaps() {
        let size = [SCENARIO_WIDTH as usize, SCENARIO_HEIGHT as usize];
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let frame = render_scenario(
                &theme,
                &scenario_snapshot(),
                HashSet::new(),
                None,
                None,
                egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT),
            );
            let rects = column_rects(&frame.page).to_vec();
            assert_eq!(rects.len(), 8, "{tag}：队列表格应有 8 列");
            let pixels = rasterize(&frame, size, theme.bg);
            let header_bg = rgb(theme.table_header_bg);
            let separator = rgb(theme.table_header_separator);
            let page_bg = rgb(theme.bg);
            assert_ne!(
                header_bg, page_bg,
                "{tag}：表头底色不能等于页面底色（否则断言无意义）"
            );
            // 表头带竖向中部（文字只占列内，间隙里没有文字）。
            let y = ((rects[0].top() + rects[0].bottom()) * 0.5).floor();
            for index in 0..rects.len() - 1 {
                let gap_mid = ((rects[index].right() + rects[index + 1].left()) * 0.5).floor();
                assert!(
                    (rects[index].right() - rects[index + 1].left()).abs() >= 6.0,
                    "{tag}：第 {index}/{index} 列间隙应存在（egui_extras 列间距 8px）"
                );
                // 间隙左侧（紧贴列右缘、分隔线之外）仍是表头底色：背景带连续，
                // 不会露出页面底色（旧实现整段间隙是表头底色；R1 回归点保持不变）。
                let gap_edge = (rects[index].right() + 1.0).floor();
                assert_rgb_near(
                    pixel_at(&pixels, size, gap_edge, y),
                    header_bg,
                    &format!(
                        "{tag}：第 {index}/{} 列间隙靠列侧（x={gap_edge}, y={y}）应为表头底色 {header_bg:?}（被单元格 clip 裁掉就会是页面底色 {page_bg:?}）",
                        index + 1
                    ),
                );
                // 间隙正中 = 表头分隔线：与 egui_extras 拖动参考线（hover 竖线）同一 x
                // —— 用户问题 2 的「拖动线与表头边框线对齐」由本断言守住。
                assert_rgb_near(
                    pixel_at(&pixels, size, gap_mid, y),
                    separator,
                    &format!(
                        "{tag}：第 {index}/{} 列间隙正中（x={gap_mid}, y={y}）应为分隔线色 {separator:?}（分隔线必须画在拖动参考线中心）",
                        index + 1
                    ),
                );
            }
            // 底线：2px 线覆盖 [bottom-2, bottom)，取 bottom-1 一行；在间隙 x 处必须连续。
            let y_line = (rects[0].bottom() - 1.0).floor();
            for index in 0..rects.len() - 1 {
                let gap_mid = ((rects[index].right() + rects[index + 1].left()) * 0.5).floor();
                let pixel = pixel_at(&pixels, size, gap_mid, y_line);
                assert_rgb_near(
                    pixel,
                    separator,
                    &format!(
                        "{tag}：第 {index}/{} 列间隙的底线（x={gap_mid}, y={y_line}）应为分隔线色 {separator:?}（旧实现逐列画 hline，间隙处断开）",
                        index + 1
                    ),
                );
            }
            // 反证：表头带下方一行应是页面底色，确保 y 采样没落在表头带下方。
            let below = pixel_at(&pixels, size, 600.0, (rects[0].bottom() + 6.0).floor());
            assert_rgb_near(below, page_bg, &format!("{tag}：表头带下方应为页面底色"));
        }
    }

    /// R2：内边距断言用**字面量**（8 / 4 / 2），不用 token 自身 —— 把
    /// `QUEUE_CELL_PADDING_LEFT` 改成 0 时这里必须失败。
    #[test]
    fn queue_cell_content_rect_uses_literal_padding() {
        let cell = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(200.0, 40.0));
        let content = cell_content_rect(cell);
        assert_eq!(content.left(), cell.left() + 8.0, "左内边距必须是 8px");
        assert_eq!(content.right(), cell.right() - 4.0, "右内边距必须是 4px");
        // 极窄单元格：右内边距不得把内容宽压成负值。
        let narrow = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(6.0, 10.0));
        assert_eq!(cell_content_rect(narrow).width(), 0.0);
        // R5：队列表头分隔线口径 2px（3FUI 原版实测 x=456–457 两列像素；准备页 t8 起
        // 同为 2px —— 此前只显示 1px 是 vline 被单元格 clip 截掉一半）。
        assert_eq!(QUEUE_HEADER_SEPARATOR_WIDTH, 2.0);
    }

    /// 表头带复用上一帧列矩形（拖动列宽后对齐），首帧/窗口宽变化退回自适应列宽。
    #[test]
    fn queue_header_band_cells_reuse_previous_rects_until_width_changes() {
        let stored = vec![
            egui::Rect::from_min_size(egui::pos2(8.0, 48.0), egui::vec2(200.0, 40.0)),
            egui::Rect::from_min_size(egui::pos2(216.0, 48.0), egui::vec2(70.0, 40.0)),
        ];
        let widths = [180.0f32, 70.0];
        let reused = header_band_cells(
            &stored,
            8.0,
            48.0,
            false,
            &widths,
            QUEUE_COLUMN_SPACING,
            40.0,
        );
        assert_eq!(reused, stored, "未变宽时应复用上一帧列矩形");
        let fresh = header_band_cells(
            &stored,
            8.0,
            48.0,
            true,
            &widths,
            QUEUE_COLUMN_SPACING,
            40.0,
        );
        assert_eq!(fresh.len(), 2);
        assert_eq!(fresh[0].width(), 180.0, "变宽后退回自适应列宽");
        assert_eq!(fresh[1].left(), 8.0 + 180.0 + 8.0, "推定列矩形含列间距");
        // 首帧（无上一帧矩形）同样走推定路径。
        let first = header_band_cells(&[], 8.0, 48.0, false, &widths, QUEUE_COLUMN_SPACING, 40.0);
        assert_eq!(first.len(), 2);
    }

    /// 表头/数据文字沿用 `列左缘 + 8px`；首列额外加与卡片一致的稳定 `side_inset`，
    /// 使标题、名称首行、最新日志都从卡片左缘 + 8px 起绘（当前滚动槽 inset 16 + 8 = 24px）。
    #[test]
    fn queue_header_and_cells_use_the_same_left_padding() {
        let theme = Theme::dark();
        let frame = render_scenario(
            &theme,
            &scenario_snapshot(),
            HashSet::new(),
            None,
            None,
            egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT),
        );
        let side_inset = frame
            .ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width()
            .max(0.0);
        let expected_inset = theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
        assert!(
            (side_inset - expected_inset).abs() <= 0.01,
            "首列内容应使用与卡片相同的稳定滚动槽 inset={expected_inset}（bar + 全局内容间距），实际 {side_inset:.2}"
        );
        let rects = column_rects(&frame.page).to_vec();
        assert_eq!(rects.len(), 8, "队列表格应有 8 列");
        let titles = [
            "任务名称",
            "状态",
            "进度",
            "效率",
            "大小/预估",
            "质量",
            "比特率",
            "剩余/已用",
        ];
        for (index, title) in titles.iter().enumerate() {
            let entry = probe(&frame.probes, title);
            // R2：字面量 8px（不用 token，token 改 0 时本断言必须失败）。
            let first_column_inset = if index == 0 { side_inset } else { 0.0 };
            let expected = rects[index].left() + first_column_inset + 8.0;
            assert!(
                (entry.left - expected).abs() <= 0.5,
                "表头「{title}」左缘 {:.2} 应为列左缘 + 首列 inset + 8 = {expected:.2}",
                entry.left
            );
        }
        // 运行中行 8 列都有文本：逐列核对数据行左内边距。
        let running_cells = [
            NAME_RUNNING,
            "正在处理",
            "42.0%",
            "1.02x",
            "8.0 MiB - 19.1 MiB",
            "CRF 38",
            "1677.7 kb/s",
            "00:25:12 - 00:17:20",
        ];
        for (index, text) in running_cells.iter().enumerate() {
            let entry = probe(&frame.probes, text);
            // 状态列先画状态圆点（在内边距内）再 `add_space(8)`，文字额外右移 8px。
            let inner_offset = if index == 1 { 8.0 } else { 0.0 };
            let first_column_inset = if index == 0 { side_inset } else { 0.0 };
            let expected = rects[index].left() + first_column_inset + 8.0 + inner_offset;
            assert!(
                (entry.left - expected).abs() <= 0.5,
                "第 {index} 列「{text}」左缘 {:.2} 应为列左缘 + 首列 inset + 8 (+{inner_offset}) = {expected:.2}（文字贴边回归）",
                entry.left
            );
            assert!(
                entry.left >= rects[index].left() + first_column_inset + 8.0 - 0.5,
                "第 {index} 列文字不得贴住单元格左缘"
            );
        }
        // 主行下方的原始日志底行同样带内边距。
        let log = probe(&frame.probes, LOG_RUNNING);
        assert!(
            (log.left - (rects[0].left() + side_inset + 8.0)).abs() <= 0.5,
            "日志行左缘 {:.2} 应与名称列卡片左缘 + 8px 内边距一致",
            log.left
        );
    }

    /// 暂停行显示「剩余 - 已用」（3FUI `5m52s - 2s`）；完成行只显示「耗时 …」；
    /// 未处理行时间列为空。
    #[test]
    fn queue_paused_row_shows_remaining_and_elapsed() {
        let theme = Theme::dark();
        let frame = render_scenario(
            &theme,
            &scenario_snapshot(),
            HashSet::new(),
            None,
            None,
            egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT),
        );
        let count = |needle: &str| {
            frame
                .probes
                .iter()
                .filter(|entry| entry.text == needle)
                .count()
        };
        assert_eq!(
            count("5m52s - 2s"),
            1,
            "暂停任务应同时显示剩余与已用：{:?}",
            frame
                .probes
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(count("00:25:12 - 00:17:20"), 1, "运行中任务显示剩余 - 已用");
        assert_eq!(
            count("耗时 3 分 12 秒"),
            1,
            "完成任务只显示「耗时 …」（不显示剩余）"
        );
        // 未处理行的时间列为空：整帧不应出现未处理行的剩余/已用文本。
        assert!(
            !frame.probes.iter().any(|entry| entry.text == "00:25:12"),
            "未处理任务不应显示剩余时间"
        );
    }

    /// 默认列宽 = 自适应结果（拖动支持不改变默认宽度）；窗口变窄后重新自适应；
    /// 拖动列分隔线后宽度按位移变化（会话内生效）。
    #[test]
    fn queue_default_column_widths_and_drag_resize() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let scroll_reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let wide = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                wide,
                Vec::new(),
            );
        }
        let default_widths: Vec<f32> = column_rects(&page)
            .iter()
            .map(|rect| rect.width())
            .collect();
        let expected = queue_column_widths(wide.x - 16.0 - scroll_reserve);
        for (index, (width, expected)) in default_widths.iter().zip(expected.iter()).enumerate() {
            // 末列是 `Column::remainder()`：egui_extras 的 `Sizing::to_lengths` 会 floor，
            // 与 `queue_column_widths` 的估算最多差 1px；前 7 列仍是精确 initial 宽。
            let tolerance = if index == 7 { 1.0 } else { 0.5 };
            assert!(
                (width - expected).abs() <= tolerance,
                "第 {index} 列默认宽 {width:.2} 与自适应结果 {expected:.2} 不一致（默认列宽回归）"
            );
        }
        // 变窄：列宽重新自适应（拖动宽度不会破坏窄窗不裁切的修复）。
        let narrow = egui::vec2(900.0, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                narrow,
                Vec::new(),
            );
        }
        let narrow_widths: Vec<f32> = column_rects(&page)
            .iter()
            .map(|rect| rect.width())
            .collect();
        let narrow_expected = queue_column_widths(narrow.x - 16.0 - scroll_reserve);
        for (index, (width, expected)) in
            narrow_widths.iter().zip(narrow_expected.iter()).enumerate()
        {
            // 末列 remainder 同宽屏说明（取整后最多差 1px）。
            let tolerance = if index == 7 { 1.0 } else { 0.5 };
            assert!(
                (width - expected).abs() <= tolerance,
                "窄窗第 {index} 列宽 {width:.2} 应为自适应结果 {expected:.2}"
            );
        }
        // 拖动第 1 条列间分隔线（列间隙中点）左移 40px：相邻两列一减一增，其余列不变。
        let handle = egui::pos2(
            (narrow_widths[0] + 8.0 + (narrow_widths[0] + 8.0 + QUEUE_COLUMN_SPACING)) * 0.5,
            column_rects(&page)[0].center().y,
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            narrow,
            vec![
                egui::Event::PointerMoved(handle),
                pointer_press(handle, egui::Modifiers::NONE),
            ],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            narrow,
            vec![egui::Event::PointerMoved(handle - egui::vec2(40.0, 0.0))],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            narrow,
            vec![pointer_release(handle - egui::vec2(40.0, 0.0))],
        );
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                narrow,
                Vec::new(),
            );
        }
        let dragged: Vec<f32> = column_rects(&page)
            .iter()
            .map(|rect| rect.width())
            .collect();
        assert!(
            (dragged[0] - (narrow_widths[0] - 40.0)).abs() <= 2.0,
            "拖动列分隔线 -40px 后第 1 列宽应为 {:.2}，实际 {:.2}（列宽拖动未生效）",
            narrow_widths[0] - 40.0,
            dragged[0]
        );
        assert!(
            (dragged[1] - (narrow_widths[1] + 40.0)).abs() <= 2.0,
            "相邻第二列应吸收 +40px：期望 {:.2}，实际 {:.2}",
            narrow_widths[1] + 40.0,
            dragged[1]
        );
        assert!(
            dragged[2..]
                .iter()
                .zip(narrow_widths[2..].iter())
                .all(|(actual, expected)| (actual - expected).abs() <= 2.0),
            "其余六列不应随该边界拖动变化：{dragged:?}"
        );
    }

    /// 计划列宽必须扣除 egui_extras 实际使用的 `scroll.allocated_width()`（bar 8 + 全局内容间距 8 = 16px），
    /// 不能只扣主题 `bar_width=8`，否则首帧推定表头带与真实 remainder 末列相差 8px。
    #[test]
    fn queue_table_width_uses_allocated_scroll_reserve() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let expected = (theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN).max(0.0);
        assert!(
            (reserve - expected).abs() <= 0.01,
            "本主题 solid 滚动条总预留应为 bar {}px + 全局内容间距 {}px = {expected:.2}px，实际 {reserve:.2}",
            theme.scrollbar_width,
            crate::theme::SCROLLBAR_CONTENT_MARGIN
        );
        assert!(
            (theme.scrollbar_width - 8.0).abs() <= 0.01,
            "主题滚动条 bar 宽仍是 8px，与总预留不同"
        );
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let expected = (size.x - 16.0 - reserve).max(1.0);
        assert_eq!(
            page.table_width,
            Some(expected),
            "计划表格宽应等于界面可用宽减去 egui_extras 的 allocated reserve"
        );
        let expected_widths = queue_column_widths(expected);
        let rects = column_rects(&page);
        assert_eq!(rects.len(), 8, "队列表格应有 8 列");
        assert!(
            (rects[7].width() - expected_widths[7]).abs() <= 1.0,
            "末列 remainder 宽 {:.2} 应与同一 allocated reserve 下的自适应宽 {:.2} 一致",
            rects[7].width(),
            expected_widths[7]
        );
        let expected_right = size.x - 8.0 - reserve;
        assert!(
            (rects[7].right() - expected_right).abs() <= 0.5,
            "实际末列右缘 {:.2} 应为界面右缘减 allocated reserve（{expected_right:.2}）",
            rects[7].right()
        );
    }

    /// 一帧 headless 渲染并返回平台输出里的鼠标光标图标。
    ///
    /// egui_extras 只在 hover 到列分隔线手柄时 `set_cursor_icon(ResizeColumn)`，
    /// 因此可以用它**实测**拖动参考线的 x 与命中半径（不靠读实现常量）。
    #[allow(clippy::too_many_arguments)]
    fn harness_frame_cursor(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::CursorIcon {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..egui::RawInput::default()
        };
        let mut pending = Pending::default();
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::NONE
                        .fill(theme.bg)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    render_table(ui, theme, snapshot, page, &mut pending, true);
                });
        });
        apply_textures(textures, &output.textures_delta);
        output.textures_delta.clear();
        output.platform_output.cursor_icon
    }

    /// 指针按下 → 移动 → 释放（模拟一次列宽拖动），结束后多跑两帧让布局稳定。
    #[allow(clippy::too_many_arguments)]
    fn harness_drag(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        from: egui::Pos2,
        to: egui::Pos2,
    ) {
        harness_frame(
            ctx,
            theme,
            snapshot,
            page,
            textures,
            size,
            vec![
                egui::Event::PointerMoved(from),
                pointer_press(from, egui::Modifiers::NONE),
            ],
        );
        harness_frame(
            ctx,
            theme,
            snapshot,
            page,
            textures,
            size,
            vec![egui::Event::PointerMoved(to)],
        );
        harness_frame(
            ctx,
            theme,
            snapshot,
            page,
            textures,
            size,
            vec![pointer_release(to)],
        );
        for _ in 0..2 {
            harness_frame(ctx, theme, snapshot, page, textures, size, Vec::new());
        }
    }

    /// 用户问题 2：egui_extras 的拖动参考线必须落在表头 2px 分隔线中心（实测光标命中区间），
    /// 且只有 7 条列间边界可拖：表头左缘（首列左）与表格右缘（末列右）不可拖。
    #[test]
    fn queue_header_drag_line_aligns_with_separator_and_edges_are_locked() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let rects = column_rects(&page).to_vec();
        assert_eq!(rects.len(), 8, "队列表格应有 8 列");
        let y = rects[0].center().y;
        // egui 命中区 = 2px 分隔线外扩 `interaction.resize_grab_radius_side`（默认 3px）：
        // 中心 ±(1 + 3) = ±4px 内仍命中，因而「离开手柄」的探针取 手柄半径 + 1.5 = 4.5px
        // （留 0.5px 取整余量，不依赖 egui 的默认值改动）。
        let grab_radius = ctx
            .style_of(egui::Theme::Dark)
            .interaction
            .resize_grab_radius_side;
        let outside_grab = grab_radius + 1.5;
        let mut cursor_at = |page: &mut QueuePageState, pos: egui::Pos2| {
            harness_frame_cursor(
                &ctx,
                &theme,
                &snapshot,
                page,
                &mut textures,
                size,
                vec![egui::Event::PointerMoved(pos)],
            )
        };
        for index in 0..7 {
            let separator = header_separator_rect(rects[index], QUEUE_COLUMN_SPACING);
            let center = separator.center().x;
            let gap_mid = (rects[index].right() + rects[index + 1].left()) * 0.5;
            assert!(
                (center - gap_mid).abs() <= 0.01,
                "第 {index} 条分隔线中心 {center:.2} 应等于列间隙中点 {gap_mid:.2}"
            );
            assert_eq!(
                cursor_at(&mut page, egui::pos2(center, y)),
                egui::CursorIcon::ResizeColumn,
                "第 {index} 条列间分隔线中心必须可拖（参考线在此）"
            );
            // 手柄内（中心偏右 2.5px）仍命中；超出「2px 分隔线 + 3px 抓取半径」后不再命中
            // → 参考线中心与分隔线中心偏差 < 0.5px（用户要求「降到 1px 内」）。
            assert_eq!(
                cursor_at(&mut page, egui::pos2(center + 2.5, y)),
                egui::CursorIcon::ResizeColumn,
                "第 {index} 条参考线中心偏右 2.5px 应仍在拖动手柄内"
            );
            assert_ne!(
                cursor_at(&mut page, egui::pos2(center + outside_grab, y)),
                egui::CursorIcon::ResizeColumn,
                "第 {index} 条参考线中心偏右 {outside_grab}px 应已离开手柄（中心偏差 < 1px）"
            );
        }
        assert_ne!(
            cursor_at(&mut page, egui::pos2(rects[0].left() + 1.0, y)),
            egui::CursorIcon::ResizeColumn,
            "表头左缘（最左边界）不可拖：只注册内部 N-1 条分隔线手柄"
        );
        let center_first = header_separator_rect(rects[0], QUEUE_COLUMN_SPACING)
            .center()
            .x;
        assert_ne!(
            cursor_at(&mut page, egui::pos2(center_first, rects[0].top() - 6.0)),
            egui::CursorIcon::ResizeColumn,
            "表头可见区域上方不注册列宽手柄"
        );
        assert_ne!(
            cursor_at(&mut page, egui::pos2(center_first, rects[0].bottom() + 6.0)),
            egui::CursorIcon::ResizeColumn,
            "表体列分隔线位置不注册列宽手柄（只在表头区域内起拖）"
        );
        let last_cell_right = rects[7].right();
        for x in [
            last_cell_right - 1.0,
            last_cell_right,
            last_cell_right + 1.0,
        ] {
            assert_ne!(
                cursor_at(&mut page, egui::pos2(x, y)),
                egui::CursorIcon::ResizeColumn,
                "末列右缘（x={x:.1}，最右边界，不注册手柄）不可拖"
            );
        }
        assert_ne!(
            cursor_at(&mut page, egui::pos2(size.x - 8.0 - 1.0, y)),
            egui::CursorIcon::ResizeColumn,
            "界面右缘的表头末边框不可拖（只有内部 N-1 条手柄）"
        );
    }

    /// 用户问题 2 续：拖动表头左缘/末列右缘不改变任何列宽；拖动列间分隔线生效
    /// （实测「首末边界禁拖、7 条列间可拖」）。
    #[test]
    fn queue_only_inner_column_separators_are_draggable() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let baseline: Vec<f32> = column_rects(&page).iter().map(|r| r.width()).collect();
        let widths_now = |page: &QueuePageState| -> Vec<f32> {
            column_rects(page).iter().map(|rect| rect.width()).collect()
        };
        let y = column_rects(&page)[0].center().y;
        // 最左边界：从表头左缘向右拖 40px，列宽必须全部不变。
        let left_edge = egui::pos2(column_rects(&page)[0].left() + 1.0, y);
        harness_drag(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            left_edge,
            left_edge + egui::vec2(40.0, 0.0),
        );
        let after_left = widths_now(&page);
        for index in 0..8 {
            assert!(
                (after_left[index] - baseline[index]).abs() <= 0.5,
                "拖动表头左缘不得改变第 {index} 列宽（最左边界不可拖）：{baseline:?} -> {after_left:?}"
            );
        }
        // 最右边界：从末列右缘向左拖 40px，列宽必须全部不变。
        let right_edge = egui::pos2(size.x - 8.0 - 1.0, y);
        harness_drag(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            right_edge,
            right_edge - egui::vec2(40.0, 0.0),
        );
        let after_right = widths_now(&page);
        for index in 0..8 {
            assert!(
                (after_right[index] - baseline[index]).abs() <= 1.0,
                "拖动末列右缘不得改变第 {index} 列宽（最右边界不可拖）：{baseline:?} -> {after_right:?}"
            );
        }
        // 列间：第 1 条分隔线左拖 40px → 首列变窄、相邻第二列变宽，其余列不变。
        let rects = column_rects(&page).to_vec();
        let separator = header_separator_rect(rects[0], QUEUE_COLUMN_SPACING).center();
        harness_drag(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            egui::pos2(separator.x, y),
            egui::pos2(separator.x - 40.0, y),
        );
        let after_inner = widths_now(&page);
        assert!(
            (after_inner[0] - (baseline[0] - 40.0)).abs() <= 2.0,
            "拖动第 1 条列间分隔线 -40px 后首列宽应为 {:.2}，实际 {:.2}",
            baseline[0] - 40.0,
            after_inner[0]
        );
        assert!(
            (after_inner[1] - (baseline[1] + 40.0)).abs() <= 2.0,
            "相邻第二列应吸收 +40px：期望 {:.2}，实际 {:.2}",
            baseline[1] + 40.0,
            after_inner[1]
        );
        assert!(
            after_inner[2..]
                .iter()
                .zip(baseline[2..].iter())
                .all(|(actual, expected)| (actual - expected).abs() <= 2.0),
            "其余六列不应变化：{baseline:?} -> {after_inner:?}"
        );
    }

    /// 用户反馈：点击队列任务文字无法选中。逐列点击 8 个数据 Label 的真实文字中心，
    /// Label 必须 inert（不截击 click/drag），由整行响应完成选中。
    #[test]
    fn queue_label_centers_click_each_of_eight_columns() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let mut probes = Vec::new();
        for _ in 0..2 {
            probes = harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let running_cells = [
            NAME_RUNNING,
            "正在处理",
            "42.0%",
            "1.02x",
            "8.0 MiB - 19.1 MiB",
            "CRF 38",
            "1677.7 kb/s",
            "00:25:12 - 00:17:20",
        ];
        let running_row = page.table_row_rects[1];
        for text in running_cells {
            let entry = probes
                .iter()
                .find(|entry| {
                    entry.text == text
                        && entry.top >= running_row.top()
                        && entry.top < running_row.bottom()
                })
                .unwrap_or_else(|| {
                    let texts: Vec<&str> = probes.iter().map(|entry| entry.text.as_str()).collect();
                    panic!("运行中行缺少文本「{text}」，实际文本：{texts:?}")
                });
            let pos = egui::pos2(
                (entry.left + entry.right) * 0.5,
                (entry.top + entry.bottom) * 0.5,
            );
            page.selected.clear();
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![
                    egui::Event::PointerMoved(pos),
                    pointer_press(pos, egui::Modifiers::NONE),
                    pointer_release(pos),
                ],
            );
            assert_eq!(
                page.selected,
                set(&["running"]),
                "点击「{text}」文字中心（{pos:?}）应选中所在行；Label 默认 selectable 会截走点击"
            );
            let _ = harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))],
            );
        }
    }

    /// 表体列分隔线附近点击应选中行；拖动应触发整行拖动，绝不允许从表体起拖改变列宽。
    #[test]
    fn queue_body_separator_click_and_drag_never_resize_columns() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let widths = |page: &QueuePageState| -> Vec<f32> {
            column_rects(page).iter().map(|rect| rect.width()).collect()
        };
        let baseline = widths(&page);
        let handle_x = header_separator_rect(column_rects(&page)[0], QUEUE_COLUMN_SPACING)
            .center()
            .x;
        let row_y = page.table_row_rects[1].center().y;
        let pos = egui::pos2(handle_x, row_y);

        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![
                egui::Event::PointerMoved(pos),
                pointer_press(pos, egui::Modifiers::NONE),
                pointer_release(pos),
            ],
        );
        assert_eq!(
            page.selected,
            set(&["running"]),
            "表体列分隔线附近单击应选中所在行"
        );
        assert_eq!(widths(&page), baseline, "表体列分隔线附近单击不得改变列宽");

        page.selected.clear();
        let target = pos + egui::vec2(40.0, 0.0);
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![
                egui::Event::PointerMoved(pos),
                pointer_press(pos, egui::Modifiers::NONE),
            ],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![egui::Event::PointerMoved(target)],
        );
        assert_eq!(
            widths(&page),
            baseline,
            "从表体列分隔线附近横向拖动绝不得改变任何列宽"
        );
        assert_eq!(
            page.dragging.as_deref(),
            Some("running"),
            "从表体列分隔线附近拖动应进入整行排序拖动，而不是列宽拖动"
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![pointer_release(target)],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            Vec::new(),
        );
        assert_eq!(widths(&page), baseline, "表体拖动释放后列宽仍保持不变");
    }

    /// 从表头分隔线起拖后离开表头/进入表体仍按总位移调整相邻两列；仅在释放时落盘一次，
    /// 拖动中不写 `ui-layout.json`。
    #[test]
    fn queue_header_drag_continues_outside_header_and_saves_on_release() {
        let theme = Theme::dark();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-drag-outside-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState {
            data_root: Some(root.clone()),
            ..QueuePageState::default()
        };
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let widths = |page: &QueuePageState| -> Vec<f32> {
            column_rects(page).iter().map(|rect| rect.width()).collect()
        };
        let baseline = widths(&page);
        let rects = column_rects(&page).to_vec();
        let start = egui::pos2(
            header_separator_rect(rects[0], QUEUE_COLUMN_SPACING)
                .center()
                .x,
            rects[0].center().y,
        );
        let target = egui::pos2(start.x - 40.0, page.table_row_rects[1].center().y + 12.0);
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![
                egui::Event::PointerMoved(start),
                pointer_press(start, egui::Modifiers::NONE),
            ],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![egui::Event::PointerMoved(target)],
        );
        // 指针仍按下：再渲染一帧取得新的实际列几何，此时不得落盘。
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            Vec::new(),
        );
        let during = widths(&page);
        assert!(
            (during[0] - (baseline[0] - 40.0)).abs() <= 1.0,
            "离开表头继续拖动 -40px 后首列应 {:.2}，实际 {:.2}",
            baseline[0] - 40.0,
            during[0]
        );
        assert!(
            (during[1] - (baseline[1] + 40.0)).abs() <= 1.0,
            "相邻第二列应吸收 +40px：期望 {:.2}，实际 {:.2}",
            baseline[1] + 40.0,
            during[1]
        );
        for index in 2..8 {
            assert!(
                (during[index] - baseline[index]).abs() <= 0.5,
                "第 {index} 列不应随第 0/1 列边界拖动变化：{baseline:?} -> {during:?}"
            );
        }
        assert!(
            crate::ui_layout::load_raw(&root)
                .and_then(|map| map.get("queue_column_widths").cloned())
                .is_none(),
            "指针未释放时不得写入 ui-layout.json"
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![pointer_release(target)],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            Vec::new(),
        );
        let saved = queue_load_column_widths(&ctx, Some(&root))
            .expect("离开表头后释放也应提交列宽到 ui-layout.json");
        assert!(
            (saved[0] - during[0]).abs() <= 1.0,
            "落盘首列宽应为拖动值：{saved:?}"
        );
        assert!(
            (saved[1] - during[1]).abs() <= 1.0,
            "落盘相邻列宽应为拖动值：{saved:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 悬停或拖动表头列分隔线时不得绘制任何强调色辅助线（深/浅主题、整帧像素扫描）。
    #[test]
    fn queue_header_hover_and_active_drag_have_no_accent_guide() {
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let dims = [size.x as usize, size.y as usize];
        let snapshot = scenario_snapshot();
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let ctx = harness_context(&theme);
            let mut page = QueuePageState::default();
            let mut textures = HashMap::new();
            for _ in 0..3 {
                let _ = harness_frame_full(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut textures,
                    size,
                    Vec::new(),
                );
            }
            let rects = column_rects(&page).to_vec();
            let point = egui::pos2(
                header_separator_rect(rects[2], QUEUE_COLUMN_SPACING)
                    .center()
                    .x,
                rects[2].center().y,
            );
            let whole = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let accent = rgb(theme.accent);

            let hovered = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![egui::Event::PointerMoved(point)],
            );
            let pixels = rasterize(&hovered, dims, theme.bg);
            assert_eq!(
                color_bounds(&pixels, dims, accent, 6, whole),
                None,
                "{tag}：悬停表头列手柄时整帧不得出现 accent 辅助线（accent={accent:?}）"
            );

            let target = egui::pos2(point.x + 24.0, page.table_row_rects[1].center().y);
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![
                    egui::Event::PointerMoved(point),
                    pointer_press(point, egui::Modifiers::NONE),
                ],
            );
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![egui::Event::PointerMoved(target)],
            );
            let active = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
            assert!(
                page.column_layout.is_dragging(),
                "{tag}：像素扫描时应处于表头列宽拖动中"
            );
            let pixels = rasterize(&active, dims, theme.bg);
            assert_eq!(
                color_bounds(&pixels, dims, accent, 6, whole),
                None,
                "{tag}：拖动表头列手柄期间整帧不得出现 accent 辅助线（accent={accent:?}）"
            );
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![pointer_release(target)],
            );
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
    }

    /// 拖动到极限时按相邻两列的最小宽夹紧（总宽不变），不会把列压成负宽或挤出右边界。
    #[test]
    fn queue_header_drag_clamps_at_minimum_widths() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let baseline: Vec<f32> = column_rects(&page)
            .iter()
            .map(|rect| rect.width())
            .collect();
        let total_before: f32 = baseline.iter().sum::<f32>() + QUEUE_COLUMN_SPACING * 7.0;
        let rects = column_rects(&page).to_vec();
        let start = egui::pos2(
            header_separator_rect(rects[0], QUEUE_COLUMN_SPACING)
                .center()
                .x,
            rects[0].center().y,
        );
        let target = egui::pos2(start.x - 1000.0, start.y);
        harness_drag(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            start,
            target,
        );
        let dragged: Vec<f32> = column_rects(&page)
            .iter()
            .map(|rect| rect.width())
            .collect();
        let total_after: f32 = dragged.iter().sum::<f32>() + QUEUE_COLUMN_SPACING * 7.0;
        assert!(
            (total_after - total_before).abs() <= 0.5,
            "拖动夹紧后总宽必须保持 {total_before:.2}，实际 {total_after:.2}"
        );
        assert!(
            (dragged[0] - QUEUE_COLUMN_MIN_WIDTHS[0]).abs() <= 0.5,
            "首列应夹紧到最小宽 {:.2}，实际 {:.2}",
            QUEUE_COLUMN_MIN_WIDTHS[0],
            dragged[0]
        );
        assert!(
            (dragged[1] - (baseline[1] + baseline[0] - QUEUE_COLUMN_MIN_WIDTHS[0])).abs() <= 0.5,
            "第二列应吸收首列让出的宽度：期望 {:.2}，实际 {:.2}",
            baseline[1] + baseline[0] - QUEUE_COLUMN_MIN_WIDTHS[0],
            dragged[1]
        );
        for index in 2..8 {
            assert!(
                (dragged[index] - baseline[index]).abs() <= 0.5,
                "第 {index} 列不应变化：{baseline:?} -> {dragged:?}"
            );
        }
    }

    /// 窗口宽变化只做自适应重排，不写回 `ui-layout.json`；只有表头列宽拖动释放才落盘。
    #[test]
    fn queue_window_resize_reflows_without_writing_layout() {
        let theme = Theme::dark();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-resize-nowrite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState {
            data_root: Some(root.clone()),
            ..QueuePageState::default()
        };
        let mut textures = HashMap::new();
        let wide = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for size in [
            wide,
            wide,
            egui::vec2(920.0, SCENARIO_HEIGHT),
            egui::vec2(920.0, SCENARIO_HEIGHT),
        ] {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        assert!(
            crate::ui_layout::load_raw(&root)
                .and_then(|map| map.get("queue_column_widths").cloned())
                .is_none(),
            "启动与窗口缩放自适应不得写列宽"
        );
        let narrow: Vec<f32> = column_rects(&page)
            .iter()
            .map(|rect| rect.width())
            .collect();
        let total: f32 = narrow.iter().sum::<f32>() + QUEUE_COLUMN_SPACING * 7.0;
        assert!(
            total <= 920.0 - 16.0 + 0.5,
            "窄窗列宽总和 {total:.2} 不得超过内容可用宽"
        );

        let rects = column_rects(&page).to_vec();
        let start = egui::pos2(
            header_separator_rect(rects[0], QUEUE_COLUMN_SPACING)
                .center()
                .x,
            rects[0].center().y,
        );
        harness_drag(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            egui::vec2(920.0, SCENARIO_HEIGHT),
            start,
            start + egui::vec2(24.0, 0.0),
        );
        let saved_after_drag = crate::ui_layout::load_raw(&root)
            .and_then(|map| map.get("queue_column_widths").cloned())
            .expect("拖动释放应写入 queue_column_widths");
        for size in [
            egui::vec2(1080.0, SCENARIO_HEIGHT),
            egui::vec2(1080.0, SCENARIO_HEIGHT),
        ] {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let saved_after_resize = crate::ui_layout::load_raw(&root)
            .and_then(|map| map.get("queue_column_widths").cloned())
            .expect("之前保存的列宽键应保留");
        assert_eq!(
            saved_after_resize, saved_after_drag,
            "窗口调整后的自适应列宽不得覆盖用户拖动保存值"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 用户第 4 项：列宽落盘到 `<数据目录>/ui-layout.json`，重启（新 ctx/新页面状态）后
    /// 用保存值初始化列表头列宽。
    #[test]
    fn queue_column_widths_persist_to_layout_and_seed_initial() {
        let theme = Theme::dark();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-widths-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState {
            data_root: Some(root.clone()),
            ..QueuePageState::default()
        };
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        for _ in 0..2 {
            harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let rects = column_rects(&page).to_vec();
        let y = rects[0].center().y;
        let separator = header_separator_rect(rects[0], QUEUE_COLUMN_SPACING).center();
        harness_drag(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            egui::pos2(separator.x, y),
            egui::pos2(separator.x + 40.0, y),
        );
        let dragged = column_widths_from_rects(column_rects(&page)).expect("8 列");
        let saved =
            queue_load_column_widths(&ctx, Some(&root)).expect("拖动后应写入 ui-layout.json");
        assert!(
            (saved[0] - dragged[0]).abs() <= 1.0,
            "保存的首列宽 {:.2} 应等于拖动后实际宽 {:.2}",
            saved[0],
            dragged[0]
        );
        // 「重启」：新 Context + 新页面状态（内存态全空）→ 只能用布局文件里的列宽。
        let restarted = harness_context(&theme);
        let mut page = QueuePageState {
            data_root: Some(root.clone()),
            ..QueuePageState::default()
        };
        let mut textures = HashMap::new();
        for _ in 0..2 {
            harness_frame(
                &restarted,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let restored = column_widths_from_rects(column_rects(&page)).expect("8 列");
        assert!(
            (restored[0] - saved[0]).abs() <= 1.5,
            "重启后首列宽 {:.2} 应恢复为保存值 {:.2}（列宽持久化未生效）",
            restored[0],
            saved[0]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 行高亮形态对齐 3FUI：选中/悬停 = 带圆角的浅色卡片，左右按右侧 gutter 对称内缩。
    ///
    /// 3FUI 截图（1200×700，深色）像素采样：页面底 `#181818`（24,24,24）、第一行选中高亮
    /// 填充 `#363636`（54,54,54）、行高 46px、圆角半径按覆盖率拟合 ≈12px；高亮 x=211..1170
    /// 与表头底线起点/末列右缘对齐，**不**外扩填满列间隙（旧 v0.10.4「整行纯色」口径作废）。
    /// 期望色写**字面量**（不引用 token），token 漂移时本测试必须失败；深/浅两主题都断言。
    #[test]
    fn queue_row_highlight_matches_3fui_rounded_card() {
        const DARK_SELECTED: [u8; 3] = [54, 54, 54];
        const DARK_HOVER: [u8; 3] = [46, 46, 46];
        const DARK_PAGE_BG: [u8; 3] = [24, 24, 24];
        const LIGHT_SELECTED: [u8; 3] = [214, 222, 230];
        const LIGHT_HOVER: [u8; 3] = [223, 237, 247];
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let dims = [size.x as usize, size.y as usize];
        let light = Theme::light();
        let light_page_bg = rgb(light.bg);
        for (tag, theme, selected_rgb, hover_rgb, page_bg) in [
            (
                "dark",
                Theme::dark(),
                DARK_SELECTED,
                DARK_HOVER,
                DARK_PAGE_BG,
            ),
            ("light", light, LIGHT_SELECTED, LIGHT_HOVER, light_page_bg),
        ] {
            assert_eq!(
                rgb(theme.table_row_selected),
                selected_rgb,
                "{tag}：选中卡片底色 token（3FUI 实测选中 = 54,54,54）"
            );
            assert_eq!(
                rgb(theme.table_row_hover),
                hover_rgb,
                "{tag}：悬停卡片底色 token"
            );
            assert_eq!(
                theme.table_row_radius, 12,
                "{tag}：3FUI 截图拟合圆角半径 ≈12px"
            );
            let frame = render_scenario(
                &theme,
                &scenario_snapshot(),
                scenario_selection(),
                Some(egui::pos2(600.0, 75.0)),
                None,
                size,
            );
            let rows = frame.page.table_row_rects.clone();
            assert_eq!(rows.len(), 4, "{tag}：应记录 4 条任务行矩形");
            let table_left = column_rects(&frame.page)[0].left();
            let table_right = size.x - 8.0;
            let last_column_right = column_rects(&frame.page)[7].right();
            let right_gutter = table_right - last_column_right;
            let reserve = theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
            assert!(
                (right_gutter - reserve).abs() <= 0.5,
                "{tag}：右侧滚动条槽应留 {reserve}px（bar + 全局内容间距），实际 {right_gutter:.2}"
            );
            for (index, row) in rows.iter().enumerate() {
                let left_gutter = row.left() - table_left;
                let actual_right_gutter = table_right - row.right();
                assert!(
                    (left_gutter - right_gutter).abs() <= 0.5,
                    "{tag}：第 {index} 行高亮左 gutter {left_gutter:.2} 应与右 gutter {right_gutter:.2} 对称"
                );
                assert!(
                    (actual_right_gutter - right_gutter).abs() <= 0.5,
                    "{tag}：第 {index} 行高亮右边界不得继续内缩（右 gutter {actual_right_gutter:.2}，应 {right_gutter:.2}）"
                );
            }
            let pixels = rasterize(&frame, dims, theme.bg);
            let sample = |x: f32, y: f32| pixel_at(&pixels, dims, x, y);
            // 行 0 = pending（悬停），行 1/2 = running/paused（选中），行 3 = done（未选中）。
            for index in [1usize, 2] {
                let row = rows[index];
                let mid_y = row.center().y;
                // 整行卡片：行内上/左/右（避开圆角与文字）都是选中填充色。
                // 像素容差 ±1：软件光栅化/顶点取整会让纯色填充出现 53 vs 54 的抖动
                // （旧截图里的 53 也是同一来源）。
                assert_rgb_near(
                    sample(row.center().x, row.top() + 2.0),
                    selected_rgb,
                    &format!("{tag}：选中行 {index} 顶部应为卡片填充色（整行卡片，不是文字底色）"),
                );
                assert_rgb_near(
                    sample(row.left() + 1.0, mid_y),
                    selected_rgb,
                    &format!("{tag}：选中行 {index} 卡片左缘（直边）应为填充色"),
                );
                assert_rgb_near(
                    sample(table_left + 1.0, mid_y),
                    page_bg,
                    &format!("{tag}：选中行 {index} 左侧 gutter 应为页面底色（不得贴左缘）"),
                );
                assert_rgb_near(
                    sample(row.right() - 2.0, mid_y),
                    selected_rgb,
                    &format!("{tag}：选中行 {index} 右缘应铺到末列右边界"),
                );
                assert_rgb_near(
                    sample(row.right() + 1.0, mid_y),
                    page_bg,
                    &format!("{tag}：选中行 {index} 右侧 gutter 应保持页面底色"),
                );
                // 圆角：左上角 (left+1, top+1) 在圆角外 → 页面底色；(left+8, top+8) 在圆角内 → 填充色。
                assert_rgb_near(
                    sample(row.left() + 1.0, row.top() + 1.0),
                    page_bg,
                    &format!("{tag}：选中行 {index} 左上角必须在圆角外（圆角卡片，不是矩形）"),
                );
                assert_rgb_near(
                    sample(row.left() + 8.0, row.top() + 6.0),
                    selected_rgb,
                    &format!("{tag}：选中行 {index} 圆角内侧应为卡片填充色"),
                );
                // 旧 v0.10.4 的整行矩形会在表格左缘外侧 3px（x=5）以及列间隙处也铺满：
                // 行左缘以外（CentralPanel 内边距区）必须是页面底色，不得外扩。
                assert_rgb_near(
                    sample(5.0, mid_y),
                    page_bg,
                    &format!("{tag}：选中行 {index} 不得外扩到行矩形之外（x=5 应为页面底色）"),
                );
                // 列间隙（列 0/列 1 之间 8px 间隙正中）在行内也是卡片填充色（自绘整行，无列框），
                // 但行间 6px 间隙必须是页面底色（不桥接相邻选中行）。
                let gap_mid_x = ((frame.page.table_column_rects[0].right()
                    + frame.page.table_column_rects[1].left())
                    * 0.5)
                    .floor();
                // 采样点在行顶部文字带之外（row.top()+3），避免与任意列文字的 AA 像素混淆。
                assert_rgb_near(
                    sample(gap_mid_x, row.top() + 3.0),
                    selected_rgb,
                    &format!("{tag}：选中行 {index} 列间隙处应为卡片填充色（无列框/无间隙）"),
                );
            }
            let gap_y = ((rows[1].bottom() + rows[2].top()) * 0.5).floor();
            assert_rgb_near(
                sample(rows[1].center().x, gap_y),
                page_bg,
                &format!("{tag}：相邻选中行之间应露出页面底色（行高亮不铺满行间隙）"),
            );
            // 悬停行（行 0，未选中）：同样是圆角卡片，底色 = 悬停 token。
            let hover_row = rows[0];
            assert_rgb_near(
                sample(hover_row.center().x, hover_row.top() + 2.0),
                hover_rgb,
                &format!("{tag}：悬停行顶部应为悬停卡片填充色"),
            );
            assert_rgb_near(
                sample(hover_row.left() + 1.0, hover_row.center().y),
                hover_rgb,
                &format!("{tag}：悬停行卡片左缘（直边）应为悬停填充色"),
            );
            assert_rgb_near(
                sample(table_left + 1.0, hover_row.center().y),
                page_bg,
                &format!("{tag}：悬停行左侧 gutter 应为页面底色（不得贴左缘）"),
            );
            assert_rgb_near(
                sample(hover_row.left() + 1.0, hover_row.top() + 1.0),
                page_bg,
                &format!("{tag}：悬停行左上角必须在圆角外"),
            );
            let gap_hover_y = ((rows[0].bottom() + rows[1].top()) * 0.5).floor();
            assert_rgb_near(
                sample(hover_row.center().x, gap_hover_y),
                page_bg,
                &format!("{tag}：悬停行下方行间隙应为页面底色（不外扩）"),
            );
            // 未选中行：无卡片底色。
            assert_rgb_near(
                sample(rows[3].right() - 8.0, rows[3].center().y),
                page_bg,
                &format!("{tag}：未选中行不应有高亮底色"),
            );
            // 不画内框、不画列框、不画焦点框：整帧不得出现强调色描边像素
            // （egui_extras 选中行/列描边、自绘边框都会用 `theme.accent`）。
            let accent = rgb(theme.accent);
            assert_eq!(
                color_bounds(
                    &pixels,
                    dims,
                    accent,
                    6,
                    egui::Rect::from_min_size(egui::Pos2::ZERO, size)
                ),
                None,
                "{tag}：行高亮卡片不得带任何强调色内框/列框/焦点框（accent={accent:?}）"
            );
        }
    }

    /// 首列名称标题与最新日志都必须从「卡片左缘 + 8px」起绘；在深/浅主题下直接扫描
    /// 选中行与悬停行卡片左缘之外的 gutter 像素，任何字形墨迹都不得落在 row_rect.left() 左侧
    /// （旧的 x=16..17 是第一列文字/日志越出 x=18 卡片左缘的直接回归点）。
    #[test]
    fn queue_first_column_ink_stays_inside_highlight_card_padding() {
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let dims = [size.x as usize, size.y as usize];
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let reserve = theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
            let snapshot = scenario_snapshot();
            // 选中 running、悬停 paused：两张卡片都有名称标题和 latest log。
            let probe_frame =
                render_scenario(&theme, &snapshot, set(&["running"]), None, None, size);
            let hover_at = probe_frame.page.table_row_rects[2].center();
            let frame = render_scenario(
                &theme,
                &snapshot,
                set(&["running"]),
                Some(hover_at),
                None,
                size,
            );
            let rows = frame.page.table_row_rects.clone();
            assert_eq!(rows.len(), 4, "{tag}：应记录 4 条任务行矩形");
            let table_left = column_rects(&frame.page)[0].left();
            let pixels = rasterize(&frame, dims, theme.bg);
            let page_bg = rgb(theme.bg);
            for (index, state) in [(1usize, "选中"), (2usize, "悬停")] {
                let row = rows[index];
                let left_gutter = row.left() - table_left;
                assert!(
                    left_gutter > 0.0 && (left_gutter - reserve).abs() <= 0.5,
                    "{tag}：{state}行 {index} 左 gutter 应保持滚动槽 inset {reserve}px，实际 {left_gutter:.2}"
                );
                let x_start = table_left.floor().max(0.0) as usize;
                let x_end = row.left().floor().max(0.0) as usize;
                let y_start = row.top().floor().max(0.0) as usize;
                let y_end = row.bottom().ceil().max(0.0) as usize;
                let mut outside_ink = Vec::new();
                for y in y_start..y_end {
                    for x in x_start..x_end {
                        let actual = pixel_at(&pixels, dims, x as f32, y as f32);
                        let close = actual
                            .iter()
                            .zip(page_bg.iter())
                            .all(|(actual, expected)| actual.abs_diff(*expected) <= 1);
                        if !close {
                            outside_ink.push((x, y, actual));
                        }
                    }
                }
                assert!(
                    outside_ink.is_empty(),
                    "{tag}：{state}行 {index} 在卡片左缘 {:.1} 之外出现首列标题/日志墨迹（或非页面底色）：{:?}",
                    row.left(),
                    &outside_ink[..outside_ink.len().min(16)]
                );
                let expected_left = row.left() + 8.0;
                let title_text = if index == 1 {
                    NAME_RUNNING
                } else {
                    NAME_PAUSED
                };
                let log_text = if index == 1 { LOG_RUNNING } else { LOG_PAUSED };
                let title = probe(&frame.probes, title_text);
                let log = probe(&frame.probes, log_text);
                assert!(
                    (title.left - expected_left).abs() <= 0.5,
                    "{tag}：{state}行 {index} 标题左缘 {:.2} 应为卡片左缘 + 8 = {expected_left:.2}",
                    title.left
                );
                assert!(
                    (log.left - expected_left).abs() <= 0.5,
                    "{tag}：{state}行 {index} 最新日志左缘 {:.2} 应为卡片左缘 + 8 = {expected_left:.2}",
                    log.left
                );
            }
        }
    }

    /// 表头只有 8 个可见格子：前 7 条列间线 + 末列右边框。
    /// 末列「剩余/已用」的视觉右边界锚定 band.right()/界面右缘，最后 2px 为边框，
    /// 边框右侧不得再残留表头底色或内部竖线（否则会像多出第 9 格）。
    #[test]
    fn queue_header_ends_at_interface_edge_without_extra_cell() {
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let dims = [size.x as usize, size.y as usize];
        // CentralPanel 内边距 8px → 界面右缘内最后一列像素 x = 1280 - 8 - 1 = 1271。
        let edge_right = size.x - 8.0;
        let edge_x = edge_right - 1.0;
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let frame = render_scenario(
                &theme,
                &scenario_snapshot(),
                HashSet::new(),
                None,
                None,
                size,
            );
            let rects = column_rects(&frame.page).to_vec();
            assert_eq!(rects.len(), 8, "{tag}：队列表格应有 8 列");
            let pixels = rasterize(&frame, dims, theme.bg);
            let header_bg = rgb(theme.table_header_bg);
            let separator = rgb(theme.table_header_separator);
            let page_bg = rgb(theme.bg);
            let y_mid = ((rects[0].top() + rects[0].bottom()) * 0.5).floor();
            let y_line = (rects[0].bottom() - 1.0).floor();
            let last_right = rects[7].right();
            assert!(
                edge_right > last_right + 1.0,
                "{tag}：末列 cell 右缘 {last_right:.1} 与界面右缘 {edge_right:.1} 之间应有滚动条槽可验证"
            );
            // 界面右缘内侧最后 2px 必须就是末列右边框（红：旧实现此处仍是表头底色）。
            for x in [(edge_right - QUEUE_HEADER_SEPARATOR_WIDTH).floor(), edge_x] {
                assert_rgb_near(
                    pixel_at(&pixels, dims, x, y_mid),
                    separator,
                    &format!(
                        "{tag}：末列右边框必须锚定界面右缘（x={x} 处应为分隔线色 {separator:?}）"
                    ),
                );
            }
            // 旧末列 cell 右缘及滚动条槽内属于第 8 列内部，不能再出现一条内部竖线。
            for x in [
                (last_right - QUEUE_HEADER_SEPARATOR_WIDTH).floor(),
                last_right.floor(),
                (last_right + 4.0).floor(),
            ] {
                assert_rgb_near(
                    pixel_at(&pixels, dims, x, y_mid),
                    header_bg,
                    &format!(
                        "{tag}：第 8 列内部（x={x}）应为表头底色 {header_bg:?}，不得残留内部竖线或页面底色"
                    ),
                );
            }
            // 表头 2px 底线仍须从第 8 列内部连续铺到界面右缘。
            for x in [(last_right + 4.0).floor(), edge_x] {
                assert_rgb_near(
                    pixel_at(&pixels, dims, x, y_line),
                    separator,
                    &format!("{tag}：表头底线应连续铺到界面右缘（x={x} 处应为分隔线色）"),
                );
            }
            // 界外（画幅边缘）与表头带下方仍应是页面底色：确认采样位置正确。
            assert_rgb_near(
                pixel_at(&pixels, dims, edge_x, (rects[0].bottom() + 2.0).floor()),
                page_bg,
                &format!("{tag}：表头带下方应为页面底色"),
            );
        }
    }

    /// 鼠标单击行内列：只选中行，不请求键盘焦点、不画焦点框；
    /// 键盘导航（Tab 聚焦行级控件 + ↓）仍可用，但不再绘制任何焦点环。
    #[test]
    fn queue_mouse_click_and_keyboard_navigation_never_paint_focus_ring() {
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let dims = [size.x as usize, size.y as usize];
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let ctx = harness_context(&theme);
            let snapshot = scenario_snapshot();
            let mut page = QueuePageState::default();
            let mut textures = HashMap::new();
            for _ in 0..3 {
                let _ = harness_frame_full(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut textures,
                    size,
                    Vec::new(),
                );
            }
            let cols = column_rects(&page).to_vec();
            assert_eq!(cols.len(), 8, "{tag}：队列表格应有 8 列");
            // 单击第一行（pending）第 3 列「进度」：选中 pending，焦点不落到任何控件。
            let click = egui::pos2(cols[2].center().x, cols[0].bottom() + 6.0 + 20.0);
            let clicked_frame = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![
                    egui::Event::PointerMoved(click),
                    pointer_press(click, egui::Modifiers::NONE),
                    pointer_release(click),
                ],
            );
            assert_eq!(
                page.selected,
                set(&["pending"]),
                "{tag}：点击第一行「进度」列应选中 pending 行"
            );
            // 选择结果在下一帧才画成卡片（与旧 egui_extras 选中填充同一节奏）；再渲染一帧
            // （指针仍停在点击处）作为「点击后」的稳定画面，焦点框/卡片都在这一帧检查。
            let clicked_settled = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
            assert!(
                ctx.memory(|memory| memory.focused()).is_none(),
                "{tag}：鼠标点击行不得请求键盘焦点（否则行级焦点控件会持有焦点）"
            );
            let accent = rgb(theme.accent);
            let whole = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            // 点击发生的那一帧与下一帧都不能有强调色焦点框。
            let click_pixels = rasterize(&clicked_frame, dims, theme.bg);
            assert_eq!(
                color_bounds(&click_pixels, dims, accent, 6, whole),
                None,
                "{tag}：鼠标点击帧不得出现强调色焦点框/列框（accent={accent:?}）"
            );
            let pixels = rasterize(&clicked_settled, dims, theme.bg);
            assert_eq!(
                color_bounds(&pixels, dims, accent, 6, whole),
                None,
                "{tag}：鼠标点击后整帧不得出现强调色焦点框/列框（accent={accent:?}）"
            );
            // 选中卡片本身仍要渲染（避免“没蓝框只是没渲染”的假绿）。
            let rows = page.table_row_rects.clone();
            assert_eq!(rows.len(), 4, "{tag}：应记录 4 条任务行矩形");
            assert_rgb_near(
                pixel_at(&pixels, dims, rows[0].right() - 8.0, rows[0].center().y),
                rgb(theme.table_row_selected),
                &format!("{tag}：点击选中的行应显示 3FUI 式圆角选中卡片"),
            );
            // 键盘导航入口：Tab 聚焦行级控件（整行 rect），不是单列单元格。
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![tab_event()],
            );
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
            let focused = ctx.memory(|memory| memory.focused());
            assert!(
                focused.is_some(),
                "{tag}：Tab 应把键盘焦点交给表格的行级焦点控件"
            );
            let rows_after_tab = page.table_row_rects.clone();
            let focus_rect = focused
                .and_then(|id| ctx.read_response(id))
                .map(|response| response.rect);
            let row0 = rows_after_tab[0];
            assert!(
                focus_rect.is_some_and(|rect| {
                    (rect.left() - row0.left()).abs() <= 0.5
                        && (rect.right() - row0.right()).abs() <= 0.5
                        && (rect.top() - row0.top()).abs() <= 0.5
                        && (rect.bottom() - row0.bottom()).abs() <= 0.5
                }),
                "{tag}：键盘焦点控件应覆盖整行 {row0:?}（实际 {focus_rect:?}），不是单列单元格"
            );
            // ↓：选中移到下一行（running），焦点仍保留在该行级控件上，但不绘制焦点环。
            let moved = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![keyboard_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
            );
            assert_eq!(
                page.selected,
                set(&["running"]),
                "{tag}：键盘 ↓ 应单选下一行（running）"
            );
            // 行间移动在下一帧才把焦点交给目标行；稳定帧仍保留键盘焦点。
            let moved_settled = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
            assert!(
                ctx.memory(|memory| memory.focused()).is_some(),
                "{tag}：键盘导航后焦点应保持在行级焦点控件上"
            );
            for frame in [&moved, &moved_settled] {
                let pixels = rasterize(frame, dims, theme.bg);
                assert_eq!(
                    color_bounds(&pixels, dims, accent, 6, whole),
                    None,
                    "{tag}：键盘导航帧不得出现强调色焦点框（焦点环已移除）"
                );
            }
        }
    }

    /// 修前/修后截图：`FFMPEGFREEUI_RS_QUEUE_UI_PNG=<前缀>`（如 `artifacts/ui-2/before`）。
    ///
    /// 输出 `<前缀>-<theme>-selected.png`（选中两行 + 悬停未选中行）、
    /// `<前缀>-<theme>-click-progress-col.png`（鼠标点击「进度」列后的真实帧）、
    /// `<前缀>-<theme>-keyboard-focus.png`（Tab + ↓ 键盘导航后的画面，无焦点环）。
    #[test]
    fn queue_row_highlight_screenshot() {
        let Some(prefix) = std::env::var_os(UI_PNG_ENV) else {
            return;
        };
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let snapshot = scenario_snapshot();
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let frame = render_scenario(
                &theme,
                &snapshot,
                scenario_selection(),
                Some(egui::pos2(600.0, 75.0)),
                None,
                size,
            );
            write_scenario_png(&frame, &prefix, tag, "selected", theme.bg);
            let ctx = harness_context(&theme);
            let mut page = QueuePageState::default();
            let mut textures = HashMap::new();
            for _ in 0..3 {
                let _ = harness_frame_full(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut textures,
                    size,
                    Vec::new(),
                );
            }
            let cols = column_rects(&page).to_vec();
            let click = egui::pos2(cols[2].center().x, cols[0].bottom() + 6.0 + 20.0);
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![
                    egui::Event::PointerMoved(click),
                    pointer_press(click, egui::Modifiers::NONE),
                    pointer_release(click),
                ],
            );
            let clicked_settled = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
            write_scenario_png(
                &clicked_settled,
                &prefix,
                tag,
                "click-progress-col",
                theme.bg,
            );
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![tab_event()],
            );
            let _ = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
            let focused = harness_frame_full(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![keyboard_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
            );
            write_scenario_png(&focused, &prefix, tag, "keyboard-focus", theme.bg);
        }
    }

    /// 框选纯逻辑：与框选矩形相交的行并入集合，Ctrl/Shift 基础选择保留；
    /// 拖动距离小于阈值不算框选。
    #[test]
    fn queue_band_selection_merges_intersecting_rows_and_base() {
        let ids: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        let rects: Vec<egui::Rect> = (0..4)
            .map(|index| {
                egui::Rect::from_min_size(
                    egui::pos2(0.0, index as f32 * 40.0),
                    egui::vec2(100.0, 40.0),
                )
            })
            .collect();
        let band = egui::Rect::from_min_max(egui::pos2(10.0, 20.0), egui::pos2(90.0, 119.0));
        assert_eq!(
            band_selection(&HashSet::new(), &ids, &rects, band),
            set(&["a", "b", "c"]),
            "框选应包含部分覆盖的行"
        );
        assert_eq!(
            band_selection(&set(&["d"]), &ids, &rects, band),
            set(&["a", "b", "c", "d"]),
            "Ctrl 追加时应保留框选前的选择"
        );
        let empty_band =
            egui::Rect::from_min_max(egui::pos2(500.0, 500.0), egui::pos2(500.0, 500.0));
        assert_eq!(
            band_selection(&set(&["d"]), &ids, &rects, empty_band),
            set(&["d"]),
            "框选矩形不在任何行上时只保留基础选择"
        );
        let mut state = BandSelect::new(egui::pos2(10.0, 10.0), set(&["a"]));
        state.update(egui::pos2(12.0, 12.0));
        assert!(!state.moved, "位移小于阈值不算框选（空白区单击走清选分支）");
        state.update(egui::pos2(40.0, 30.0));
        assert!(state.moved, "位移超过阈值进入框选");
        assert_eq!(
            state.rect,
            egui::Rect::from_min_max(egui::pos2(10.0, 10.0), egui::pos2(40.0, 30.0))
        );
    }

    /// 手势分流：空白区按拖 = 框选多选（选择集合按行矩形相交结算）；
    /// 空白区纯单击取消选中；行上拖动仍走排序（不产生框选）。
    #[test]
    fn queue_band_drag_in_blank_area_selects_rows() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let mut probes = Vec::new();
        for _ in 0..2 {
            probes = harness_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
            );
        }
        let done = probe(&probes, NAME_DONE);
        let blank = egui::pos2(600.0, done.top + 40.0);
        assert!(
            blank.y < size.y - 8.0,
            "表格下方需要有空白区供框选起点：{blank:?}"
        );
        // 1) 空白区单击（无位移）：清除既有选择。
        page.selected = set(&["running"]);
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![
                egui::Event::PointerMoved(blank),
                pointer_press(blank, egui::Modifiers::NONE),
            ],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![pointer_release(blank)],
        );
        assert!(page.selected.is_empty(), "空白区单击应清空既有选择");
        assert!(page.anchor.is_none(), "空白区单击清选后锚点应同步清除");
        // 2) 空白区按下后向上拖到「已暂停」行：选中被覆盖的行（paused + done）。
        let paused = probe(&probes, NAME_PAUSED);
        let target = egui::pos2(320.0, paused.top - 15.0);
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![
                egui::Event::PointerMoved(blank),
                pointer_press(blank, egui::Modifiers::NONE),
            ],
        );
        assert!(page.band.is_some(), "空白区按下应进入框选状态");
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![egui::Event::PointerMoved(target)],
        );
        assert_eq!(
            page.selected,
            set(&["paused", "done"]),
            "框选应选中与矩形相交的行，实际：{:?}",
            page.selected
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![pointer_release(target)],
        );
        assert!(page.band.is_none(), "释放后结束框选");
        assert_eq!(page.selected, set(&["paused", "done"]), "框选结果保留");
        // 3) 行上拖动仍是排序手势：不产生框选状态。
        let running = probe(&probes, NAME_RUNNING);
        let row_pos = egui::pos2(300.0, running.top - 4.0);
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![
                egui::Event::PointerMoved(row_pos),
                pointer_press(row_pos, egui::Modifiers::NONE),
            ],
        );
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![egui::Event::PointerMoved(row_pos + egui::vec2(0.0, 20.0))],
        );
        assert!(page.band.is_none(), "行上拖动应为排序手势，不得启动框选");
        harness_frame(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            vec![pointer_release(row_pos + egui::vec2(0.0, 20.0))],
        );
    }

    #[test]
    fn queue_blank_body_click_clears_only_inside_item_area_and_row_click_wins() {
        fn run(
            ctx: &egui::Context,
            theme: &Theme,
            snapshot: &QueueUiSnapshot,
            page: &mut QueuePageState,
            textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
            size: egui::Vec2,
            events: Vec<egui::Event>,
        ) {
            let _ = harness_frame(ctx, theme, snapshot, page, textures, size, events);
        }
        #[allow(clippy::too_many_arguments)]
        fn click(
            ctx: &egui::Context,
            theme: &Theme,
            snapshot: &QueueUiSnapshot,
            page: &mut QueuePageState,
            textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
            size: egui::Vec2,
            pos: egui::Pos2,
            button: egui::PointerButton,
        ) {
            run(
                ctx,
                theme,
                snapshot,
                page,
                textures,
                size,
                vec![egui::Event::PointerMoved(pos)],
            );
            for pressed in [true, false] {
                run(
                    ctx,
                    theme,
                    snapshot,
                    page,
                    textures,
                    size,
                    vec![egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
        }

        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let ctx = harness_context(&theme);
            let snapshot = scenario_snapshot();
            let mut page = QueuePageState::default();
            let mut textures = HashMap::new();
            let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
            for _ in 0..3 {
                let _ = harness_frame(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut textures,
                    size,
                    Vec::new(),
                );
            }
            let rows = page.table_row_rects.clone();
            let columns = page.table_column_rects.clone();
            assert!(rows.len() >= 4, "{tag}: 场景应有 4 行");
            assert!(columns.len() == 8, "{tag}: 队列表应有 8 列");
            let done = rows[3];
            let blank = egui::pos2(done.center().x, done.bottom() + 24.0);

            // 1) 先有多选 → 表体项目区空白左键单击 → 清空并清锚点。
            page.selected = set(&["running", "done"]);
            page.anchor = Some("done".to_owned());
            click(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                blank,
                egui::PointerButton::Primary,
            );
            assert!(
                page.selected.is_empty(),
                "{tag}: 点击队列表体空白应清除全部选中"
            );
            assert!(page.anchor.is_none(), "{tag}: 空白清选应清除锚点");

            // 2) 表格上方/表外区域同 x 点击：不清选。
            page.selected = set(&["running", "done"]);
            page.anchor = Some("running".to_owned());
            click(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                egui::pos2(blank.x, 4.0),
                egui::PointerButton::Primary,
            );
            assert_eq!(
                page.selected,
                set(&["running", "done"]),
                "{tag}: 点击表格之外不得清选"
            );

            // 3) 表头点击：不清选。
            let header = columns[0];
            click(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                egui::pos2(header.center().x, header.center().y),
                egui::PointerButton::Primary,
            );
            assert_eq!(
                page.selected,
                set(&["running", "done"]),
                "{tag}: 点击表头不得清选"
            );

            // 4) 滚动槽区域点击：不清选。
            let content_right = columns[7].right();
            let window_right = size.x - 8.0;
            let scrollbar = egui::pos2((content_right + window_right) * 0.5, blank.y);
            click(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                scrollbar,
                egui::PointerButton::Primary,
            );
            assert_eq!(
                page.selected,
                set(&["running", "done"]),
                "{tag}: 点击滚动槽不得清选"
            );

            // 5) 空白处右键点击：不清选。
            click(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                blank,
                egui::PointerButton::Secondary,
            );
            assert_eq!(
                page.selected,
                set(&["running", "done"]),
                "{tag}: 空白处右键点击不得清选"
            );

            // 6) 空白处拖动属于框选手势，不按纯点击清选；行点击仍选中行。
            run(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![egui::Event::PointerMoved(blank)],
            );
            run(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![pointer_press(blank, egui::Modifiers::NONE)],
            );
            run(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![egui::Event::PointerMoved(blank + egui::vec2(0.0, -18.0))],
            );
            run(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                vec![pointer_release(blank + egui::vec2(0.0, -18.0))],
            );
            assert!(page.band.is_none(), "{tag}: 空白拖动释放后应结束框选状态");
            let target = rows[3].center();
            click(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                target,
                egui::PointerButton::Primary,
            );
            assert_eq!(
                page.selected,
                set(&["done"]),
                "{tag}: 点击队列行仍应选中该行"
            );
        }
    }

    #[test]
    fn queue_menu_overlay_over_blank_body_does_not_start_band_or_clear_selection() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, 760.0);
        let run = |page: &mut QueuePageState,
                   textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
                   events: Vec<egui::Event>| {
            harness_frame(&ctx, &theme, &snapshot, page, textures, size, events)
        };
        for _ in 0..4 {
            let _ = run(&mut page, &mut textures, Vec::new());
        }
        let rows = page.table_row_rects.clone();
        let done = rows[3];
        page.selected = set(&["running", "done"]);
        page.anchor = Some("running".to_owned());

        let right_click =
            |page: &mut QueuePageState,
             textures: &mut HashMap<egui::TextureId, egui::ColorImage>| {
                let pos = egui::pos2(done.center().x, done.bottom() - 6.0);
                let _ = run(page, textures, vec![egui::Event::PointerMoved(pos)]);
                for pressed in [true, false] {
                    let _ = run(
                        page,
                        textures,
                        vec![egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Secondary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        }],
                    );
                }
            };
        let menu_blank_item = |probes: &[TextProbe]| -> egui::Pos2 {
            let item = [
                "打开任务日志",
                "定位输入",
                "定位输出",
                "复制命令行",
                "查看任务参数",
            ]
            .iter()
            .filter_map(|label| probes.iter().find(|probe| probe.text == *label))
            .max_by(|a, b| a.bottom.total_cmp(&b.bottom))
            .expect("右键后应渲染行上下文菜单文本");
            let pos = egui::pos2(
                (item.left + item.right) * 0.5,
                (item.top + item.bottom) * 0.5,
            );
            assert!(
                pos.y > done.bottom() + 2.0,
                "所选菜单项中心应真实落在末行下方表体空白带：pos={pos:?} done={done:?} item={}~{}",
                item.top,
                item.bottom
            );
            assert!(
                pos.x > done.left() && pos.x < done.right(),
                "菜单项应覆盖队列表体横向范围：pos={pos:?} done={done:?}"
            );
            pos
        };

        // 1) 菜单浮层覆盖表体空白：点击菜单项不得清空原选中，也不得启动框选。
        right_click(&mut page, &mut textures);
        let probes = run(&mut page, &mut textures, Vec::new());
        let item_pos = menu_blank_item(&probes);
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(item_pos)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerButton {
                pos: item_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(
            page.band.is_none(),
            "在菜单浮层上按下主键不得进入表体空白框选状态"
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerButton {
                pos: item_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = run(&mut page, &mut textures, Vec::new());
        assert_eq!(
            page.selected,
            set(&["running", "done"]),
            "点击覆盖表体空白的菜单项不得误清当前选中"
        );
        assert_eq!(
            page.anchor,
            Some("running".to_owned()),
            "点击菜单项不得改变选择锚点"
        );
        assert!(page.band.is_none(), "点击菜单项后不应残留框选状态");

        // 2) 菜单浮层覆盖表体空白：在菜单项上拖动也不得误启动框选/改写选中。
        right_click(&mut page, &mut textures);
        let probes = run(&mut page, &mut textures, Vec::new());
        let drag_start = menu_blank_item(&probes);
        let drag_end = drag_start + egui::vec2(24.0, 10.0);
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(drag_start)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerButton {
                pos: drag_start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(page.band.is_none(), "在菜单浮层上拖拽起点不得进入框选");
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(drag_end)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerButton {
                pos: drag_end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert_eq!(
            page.selected,
            set(&["running", "done"]),
            "在覆盖表体空白的菜单浮层上拖动不得改写/清空选中"
        );
        assert!(page.band.is_none(), "菜单浮层拖动后不应残留框选状态");
    }

    // ---- 软件光栅化（测试专用：把 epaint 网格画成 RGBA，供截图人眼复核）----

    /// 采样纹理（双线性；egui 的颜色是预乘 alpha，sRGB 空间直接乘顶点色）。
    fn sample_texture(texture: &egui::ColorImage, uv: egui::Pos2) -> [f32; 4] {
        let width = texture.size[0];
        let height = texture.size[1];
        if width == 0 || height == 0 {
            return [0.0; 4];
        }
        let fetch = |x: i64, y: i64| -> [f32; 4] {
            let x = x.clamp(0, width as i64 - 1) as usize;
            let y = y.clamp(0, height as i64 - 1) as usize;
            let color = texture.pixels[y * width + x];
            [
                color.r() as f32,
                color.g() as f32,
                color.b() as f32,
                color.a() as f32,
            ]
        };
        let x = uv.x * width as f32 - 0.5;
        let y = uv.y * height as f32 - 0.5;
        let (x0, y0) = (x.floor(), y.floor());
        let (fx, fy) = (x - x0, y - y0);
        let (x0, y0) = (x0 as i64, y0 as i64);
        let corners = [
            fetch(x0, y0),
            fetch(x0 + 1, y0),
            fetch(x0, y0 + 1),
            fetch(x0 + 1, y0 + 1),
        ];
        let mut out = [0.0f32; 4];
        for (channel, value) in out.iter_mut().enumerate() {
            let top = corners[0][channel] * (1.0 - fx) + corners[1][channel] * fx;
            let bottom = corners[2][channel] * (1.0 - fx) + corners[3][channel] * fx;
            *value = top * (1.0 - fy) + bottom * fy;
        }
        out
    }

    /// 三角形边函数（用于重心坐标）。
    fn edge(a: egui::Pos2, b: egui::Pos2, c: egui::Pos2) -> f32 {
        (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
    }

    /// 光栅化一个三角形（重心坐标 + 纹理采样 + 预乘 alpha 的 src-over 混合）。
    fn rasterize_triangle(
        buffer: &mut [[f32; 4]],
        size: [usize; 2],
        vertices: &[egui::epaint::Vertex; 3],
        clip: egui::Rect,
        texture: &egui::ColorImage,
        pixels_per_point: f32,
    ) {
        let points = vertices.map(|vertex| vertex.pos * pixels_per_point);
        let clip_min = clip.min * pixels_per_point;
        let clip_max = clip.max * pixels_per_point;
        let x_start = points
            .iter()
            .map(|point| point.x)
            .fold(f32::INFINITY, f32::min)
            .floor()
            .max(clip_min.x.floor())
            .max(0.0);
        let x_end = points
            .iter()
            .map(|point| point.x)
            .fold(f32::NEG_INFINITY, f32::max)
            .ceil()
            .min(clip_max.x.ceil())
            .min(size[0] as f32);
        let y_start = points
            .iter()
            .map(|point| point.y)
            .fold(f32::INFINITY, f32::min)
            .floor()
            .max(clip_min.y.floor())
            .max(0.0);
        let y_end = points
            .iter()
            .map(|point| point.y)
            .fold(f32::NEG_INFINITY, f32::max)
            .ceil()
            .min(clip_max.y.ceil())
            .min(size[1] as f32);
        let area = edge(points[0], points[1], points[2]);
        if area.abs() < 1.0e-6 {
            return;
        }
        let mut y = y_start as i64;
        while y < y_end as i64 {
            let mut x = x_start as i64;
            while x < x_end as i64 {
                let sample = egui::pos2(x as f32 + 0.5, y as f32 + 0.5);
                let weights = [
                    edge(points[1], points[2], sample) / area,
                    edge(points[2], points[0], sample) / area,
                    edge(points[0], points[1], sample) / area,
                ];
                if weights.iter().all(|weight| *weight >= -1.0e-5) {
                    let uv = egui::pos2(
                        weights[0] * vertices[0].uv.x
                            + weights[1] * vertices[1].uv.x
                            + weights[2] * vertices[2].uv.x,
                        weights[0] * vertices[0].uv.y
                            + weights[1] * vertices[1].uv.y
                            + weights[2] * vertices[2].uv.y,
                    );
                    let color = [
                        weights[0] * vertices[0].color.r() as f32
                            + weights[1] * vertices[1].color.r() as f32
                            + weights[2] * vertices[2].color.r() as f32,
                        weights[0] * vertices[0].color.g() as f32
                            + weights[1] * vertices[1].color.g() as f32
                            + weights[2] * vertices[2].color.g() as f32,
                        weights[0] * vertices[0].color.b() as f32
                            + weights[1] * vertices[1].color.b() as f32
                            + weights[2] * vertices[2].color.b() as f32,
                        weights[0] * vertices[0].color.a() as f32
                            + weights[1] * vertices[1].color.a() as f32
                            + weights[2] * vertices[2].color.a() as f32,
                    ];
                    let texel = sample_texture(texture, uv);
                    let source = [
                        texel[0] * color[0] / 255.0,
                        texel[1] * color[1] / 255.0,
                        texel[2] * color[2] / 255.0,
                        texel[3] * color[3] / 255.0,
                    ];
                    let keep = 1.0 - (source[3] / 255.0).clamp(0.0, 1.0);
                    let target = &mut buffer[y as usize * size[0] + x as usize];
                    for (channel, value) in target.iter_mut().enumerate() {
                        *value = source[channel] + *value * keep;
                    }
                }
                x += 1;
            }
            y += 1;
        }
    }

    /// 把本帧网格画成 RGBA 缓冲（底色 = 页面背景）。
    fn rasterize(frame: &Frame, size: [usize; 2], background: egui::Color32) -> Vec<[u8; 4]> {
        let pixels_per_point = frame.output.pixels_per_point;
        let mut buffer = vec![
            [
                background.r() as f32,
                background.g() as f32,
                background.b() as f32,
                255.0,
            ];
            size[0] * size[1]
        ];
        for primitive in frame
            .ctx
            .tessellate(frame.output.shapes.clone(), pixels_per_point)
        {
            let egui::epaint::Primitive::Mesh(mesh) = primitive.primitive else {
                continue;
            };
            let Some(texture) = frame.textures.get(&mesh.texture_id) else {
                continue;
            };
            for triangle in mesh.indices.as_chunks::<3>().0 {
                let vertices = [
                    mesh.vertices[triangle[0] as usize],
                    mesh.vertices[triangle[1] as usize],
                    mesh.vertices[triangle[2] as usize],
                ];
                rasterize_triangle(
                    &mut buffer,
                    size,
                    &vertices,
                    primitive.clip_rect,
                    texture,
                    pixels_per_point,
                );
            }
        }
        buffer
            .into_iter()
            .map(|pixel| {
                [
                    pixel[0].clamp(0.0, 255.0) as u8,
                    pixel[1].clamp(0.0, 255.0) as u8,
                    pixel[2].clamp(0.0, 255.0) as u8,
                    255,
                ]
            })
            .collect()
    }

    /// 写 PNG（失败即 panic：截图是验收产物，静默失败没有意义）。
    fn write_png(path: &std::path::Path, size: [usize; 2], pixels: &[[u8; 4]]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建截图目录");
        }
        let raw: Vec<u8> = pixels.iter().flatten().copied().collect();
        let image = image::RgbaImage::from_raw(size[0] as u32, size[1] as u32, raw)
            .expect("RGBA 缓冲与画幅尺寸一致");
        image.save(path).expect("写出 PNG 截图");
    }

    // ---- 工具条按钮交互（真实指针/形状）与侧边空白清选 ----

    /// 收集本帧所有圆角矩形图元（顺序与绘制顺序一致）。
    fn collect_rect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
        fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
            match shape {
                egui::Shape::Rect(rect) => out.push(rect.clone()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut rects);
        }
        rects
    }

    /// 工具条测试用的独立数据目录（避免读写真实用户数据 / 并行测试互相覆盖）。
    fn toolbar_app_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-toolbar-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        AppState::new(DataPaths::from_root(root), Settings::default())
    }

    /// 工具条 headless 一帧：容器内边距与 `render()` 一致，返回文本几何、矩形图元与待处理动作。
    #[allow(clippy::too_many_arguments)]
    fn toolbar_frame(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        state: &mut AppState,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> (Vec<TextProbe>, Vec<egui::epaint::RectShape>, Pending) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..egui::RawInput::default()
        };
        let mut pending = Pending::default();
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::NONE
                        .fill(theme.bg)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin::symmetric(10, 10))
                        .show(ui, |ui| {
                            ui.set_min_height(35.0);
                            ui.spacing_mut().interact_size.y = 35.0;
                            render_toolbar(ui, theme, snapshot, page, &mut pending, state);
                        });
                });
        });
        let probes = text_probes(&output);
        let shapes = collect_rect_shapes(&output);
        output.textures_delta.clear();
        (probes, shapes, pending)
    }

    /// 工具条按钮文字中心（按钮 60×35 / 菜单 120×35，文字居中，中心必在按钮矩形内）。
    fn toolbar_text_center(probes: &[TextProbe], label: &str) -> egui::Pos2 {
        let probe = probe(probes, label);
        egui::pos2(
            (probe.left + probe.right) * 0.5,
            (probe.top + probe.bottom) * 0.5,
        )
    }

    /// 找到覆盖文字中心、高 35 的按钮表面矩形图元（7 个操作按钮与任务管理菜单共用）。
    fn toolbar_button_surface(
        shapes: &[egui::epaint::RectShape],
        center: egui::Pos2,
        label: &str,
        tag: &str,
    ) -> egui::epaint::RectShape {
        let candidates: Vec<egui::epaint::RectShape> = shapes
            .iter()
            .filter(|shape| {
                shape.rect.contains(center)
                    && (shape.rect.height() - 35.0).abs() <= 0.75
                    && shape.rect.width() >= 40.0
            })
            .cloned()
            .collect();
        assert_eq!(
            candidates.len(),
            1,
            "{tag}/{label}: 文字中心 {center:?} 应恰有一个 35 高按钮表面，实际候选：{candidates:?}"
        );
        candidates.into_iter().next().expect("已断言恰有一个候选")
    }

    /// 工具条动作测试用任务：能力谓词与 `tests::task` 同口径。
    fn toolbar_task(id: &str, state: QueueTaskState) -> QueueTaskUi {
        QueueTaskUi {
            id: id.to_owned(),
            name: format!("任务 {id}"),
            state,
            can_start: state == QueueTaskState::Pending,
            can_pause: state == QueueTaskState::Running,
            can_resume: state == QueueTaskState::Paused,
            can_stop: matches!(
                state,
                QueueTaskState::Running | QueueTaskState::Paused | QueueTaskState::Error
            ),
            can_remove: !state.is_active(),
            can_reset: state.is_finished(),
            can_sort: !state.is_active(),
            ..QueueTaskUi::default()
        }
    }

    /// 工具条动作测试快照：未处理 / 运行中 / 已暂停 / 已完成 各一。
    fn toolbar_snapshot() -> QueueUiSnapshot {
        QueueUiSnapshot {
            tasks: vec![
                toolbar_task("pending", QueueTaskState::Pending),
                toolbar_task("running", QueueTaskState::Running),
                toolbar_task("paused", QueueTaskState::Paused),
                toolbar_task("done", QueueTaskState::Completed),
            ],
            ..QueueUiSnapshot::default()
        }
    }

    /// 全选 4 个任务后，点击 7 个操作按钮各自应发出的队列命令。
    fn expected_toolbar_command(label: &str) -> Option<QueueUiCommand> {
        Some(match label {
            "开始" => QueueUiCommand::Start(vec!["pending".to_owned()]),
            "暂停" => QueueUiCommand::Pause(vec!["running".to_owned()]),
            "恢复" => QueueUiCommand::Resume(vec!["paused".to_owned()]),
            "停止" => QueueUiCommand::Stop(vec!["running".to_owned(), "paused".to_owned()]),
            "移除" => QueueUiCommand::Remove(vec!["pending".to_owned(), "done".to_owned()]),
            "重置" => QueueUiCommand::Reset(vec!["done".to_owned()]),
            _ => return None,
        })
    }

    /// 7 个操作按钮（开始/暂停/恢复/停止/移除/重置/定位）：真实指针 hover/pressed 时按钮表面
    /// 必须切换主题表面 token（深/浅主题），松开/移出后恢复；保留 60×35/圆角/无边框/点击逻辑。
    #[test]
    fn queue_toolbar_buttons_show_hover_and_pressed_surfaces() {
        let size = egui::vec2(SCENARIO_WIDTH, 120.0);
        let labels = ["开始", "暂停", "恢复", "停止", "移除", "重置", "定位"];
        let snapshot = toolbar_snapshot();
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            assert_ne!(
                theme.button_bg, theme.button_bg_hover,
                "{tag}: 主题 button_bg_hover 应与常态不同"
            );
            assert_ne!(
                theme.button_bg_hover, theme.button_bg_pressed,
                "{tag}: 主题 button_bg_pressed 应与 hover 不同"
            );
            assert_ne!(
                theme.button_bg, theme.button_bg_pressed,
                "{tag}: 主题 button_bg_pressed 应与常态不同"
            );
            for label in labels {
                let ctx = harness_context(&theme);
                let mut state = toolbar_app_state(&format!("{tag}-{label}"));
                let mut page = QueuePageState {
                    selected: ["pending", "running", "paused", "done"]
                        .iter()
                        .map(|id| (*id).to_owned())
                        .collect(),
                    ..QueuePageState::default()
                };
                // 1) 常态：无指针。
                let (probes, shapes, _) = toolbar_frame(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut state,
                    size,
                    Vec::new(),
                );
                let center = toolbar_text_center(&probes, label);
                let inactive = toolbar_button_surface(&shapes, center, label, tag);
                assert_eq!(
                    inactive.fill, theme.button_bg,
                    "{tag}/{label}: 常态表面应为 button_bg"
                );
                assert_eq!(
                    inactive.corner_radius,
                    theme.corner_sm(),
                    "{tag}/{label}: 圆角应保留 theme.corner_sm()"
                );
                assert_eq!(
                    inactive.stroke,
                    egui::Stroke::NONE,
                    "{tag}/{label}: 按钮不应有边框"
                );
                assert!(
                    (inactive.rect.height() - 35.0).abs() <= 0.5,
                    "{tag}/{label}: 按钮高度应保持 35，实际 {}",
                    inactive.rect.height()
                );
                assert!(
                    (inactive.rect.width() - 60.0).abs() <= 0.5,
                    "{tag}/{label}: 操作按钮宽度应保持 60，实际 {}",
                    inactive.rect.width()
                );
                // 2) hover：指针移到按钮上。
                let (_, shapes, _) = toolbar_frame(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut state,
                    size,
                    vec![egui::Event::PointerMoved(center)],
                );
                let hovered = toolbar_button_surface(&shapes, center, label, tag);
                assert_eq!(
                    hovered.rect, inactive.rect,
                    "{tag}/{label}: hover 不得改变按钮几何"
                );
                assert_eq!(
                    hovered.fill, theme.button_bg_hover,
                    "{tag}/{label}: hover 表面应为 button_bg_hover"
                );
                assert_ne!(
                    hovered.fill, inactive.fill,
                    "{tag}/{label}: hover 表面必须与常态不同"
                );
                // 3) pressed：主键按下。
                let (_, shapes, _) = toolbar_frame(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut state,
                    size,
                    vec![egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
                let pressed = toolbar_button_surface(&shapes, center, label, tag);
                assert_eq!(
                    pressed.rect, inactive.rect,
                    "{tag}/{label}: pressed 不得改变按钮几何"
                );
                assert_eq!(
                    pressed.fill, theme.button_bg_pressed,
                    "{tag}/{label}: pressed 表面应为 button_bg_pressed"
                );
                assert_ne!(
                    pressed.fill, hovered.fill,
                    "{tag}/{label}: pressed 表面必须与 hover 不同"
                );
                // 4) 松开：点击逻辑照常触发；随后（指针仍悬停）恢复 hover。
                let (_, _, pending) = toolbar_frame(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut state,
                    size,
                    vec![egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
                if label == "定位" {
                    assert!(
                        pending.locate_ids.is_some(),
                        "{tag}/{label}: 松开后应触发定位，实际 {:?}",
                        pending.locate_ids
                    );
                } else {
                    assert_eq!(
                        pending.commands.len(),
                        1,
                        "{tag}/{label}: 松开后应触发队列命令，实际 {:?}",
                        pending.commands
                    );
                }
                let (_, after_shapes, _) = toolbar_frame(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut state,
                    size,
                    Vec::new(),
                );
                let released = toolbar_button_surface(&after_shapes, center, label, tag);
                assert_eq!(
                    released.fill, theme.button_bg_hover,
                    "{tag}/{label}: 松开后（仍悬停）应恢复 button_bg_hover"
                );
                // 5) 移出按钮：恢复常态。
                let away = egui::pos2(center.x, size.y - 6.0);
                let (_, shapes, _) = toolbar_frame(
                    &ctx,
                    &theme,
                    &snapshot,
                    &mut page,
                    &mut state,
                    size,
                    vec![egui::Event::PointerMoved(away)],
                );
                let left = toolbar_button_surface(&shapes, center, label, tag);
                assert_eq!(
                    left.fill, theme.button_bg,
                    "{tag}/{label}: 指针移出后应恢复 button_bg"
                );
            }
        }
    }

    /// 「任务管理菜单」与 7 个操作按钮风格协调：同一 button_bg 表面 family / 圆角 / 无边框 /
    /// 35 高，保留加宽按钮与菜单展开逻辑，hover/pressed 有明确反馈。
    #[test]
    fn queue_toolbar_menu_matches_operation_button_surfaces() {
        let size = egui::vec2(SCENARIO_WIDTH, 120.0);
        let snapshot = scenario_snapshot();
        let label = "任务管理菜单";
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let ctx = harness_context(&theme);
            let mut state = toolbar_app_state(&format!("menu-{tag}"));
            let mut page = QueuePageState::default();
            let (probes, shapes, _) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                Vec::new(),
            );
            let center = toolbar_text_center(&probes, label);
            let inactive = toolbar_button_surface(&shapes, center, label, tag);
            assert_eq!(
                inactive.fill, theme.button_bg,
                "{tag}/{label}: 菜单按钮常态表面应与 7 按钮同为 button_bg"
            );
            assert_eq!(
                inactive.corner_radius,
                theme.corner_sm(),
                "{tag}/{label}: 菜单按钮圆角应与 7 按钮同为 theme.corner_sm()"
            );
            assert_eq!(
                inactive.stroke,
                egui::Stroke::NONE,
                "{tag}/{label}: 菜单按钮不应有边框"
            );
            assert!(
                (inactive.rect.height() - 35.0).abs() <= 0.5,
                "{tag}/{label}: 菜单按钮高度应保持 35，实际 {}",
                inactive.rect.height()
            );
            assert!(
                inactive.rect.width() > 60.0,
                "{tag}/{label}: 任务管理菜单应保持加宽按钮，实际宽 {}",
                inactive.rect.width()
            );
            // hover。
            let (_, shapes, _) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                vec![egui::Event::PointerMoved(center)],
            );
            let hovered = toolbar_button_surface(&shapes, center, label, tag);
            assert_eq!(
                hovered.rect, inactive.rect,
                "{tag}/{label}: hover 不得改变菜单按钮几何"
            );
            assert_eq!(
                hovered.fill, theme.button_bg_hover,
                "{tag}/{label}: 菜单按钮 hover 表面应为 button_bg_hover"
            );
            // pressed。
            let (_, shapes, _) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                vec![egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            let pressed = toolbar_button_surface(&shapes, center, label, tag);
            assert_eq!(
                pressed.fill, theme.button_bg_pressed,
                "{tag}/{label}: 菜单按钮 pressed 表面应为 button_bg_pressed"
            );
            // 松开：照常展开任务管理菜单；随后（仍悬停）恢复 hover。
            let _ = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                vec![egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            let (after_probes, after_shapes, _) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                Vec::new(),
            );
            assert!(
                after_probes
                    .iter()
                    .any(|probe| probe.text == "添加文件到队列"),
                "{tag}/{label}: 松开菜单按钮应照常展开任务管理菜单"
            );
            let released = toolbar_button_surface(&after_shapes, center, label, tag);
            assert_eq!(
                released.fill, theme.button_bg_hover,
                "{tag}/{label}: 松开后（仍悬停）应恢复 button_bg_hover"
            );
            // 移出：恢复常态。
            let away = egui::pos2(center.x, size.y - 6.0);
            let (_, shapes, _) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                vec![egui::Event::PointerMoved(away)],
            );
            let left = toolbar_button_surface(&shapes, center, label, tag);
            assert_eq!(
                left.fill, theme.button_bg,
                "{tag}/{label}: 指针移出后应恢复 button_bg"
            );
        }
    }

    /// 7 个操作按钮点击后的命令/定位状态逻辑保持不变（真实指针松开发出命令）。
    #[test]
    fn queue_toolbar_clicks_still_trigger_commands_and_locate() {
        let size = egui::vec2(SCENARIO_WIDTH, 120.0);
        let theme = Theme::dark();
        let snapshot = toolbar_snapshot();
        let selected: Vec<String> = ["pending", "running", "paused", "done"]
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        for label in ["开始", "暂停", "恢复", "停止", "移除", "重置", "定位"] {
            let ctx = harness_context(&theme);
            let mut state = toolbar_app_state(&format!("click-{label}"));
            let mut page = QueuePageState::default();
            let (probes, shapes, _) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                Vec::new(),
            );
            let center = toolbar_text_center(&probes, label);
            let surface = toolbar_button_surface(&shapes, center, label, "dark");
            page.selected = selected.iter().cloned().collect();

            let (_, _, pending) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                vec![egui::Event::PointerMoved(center)],
            );
            assert!(
                pending.commands.is_empty() && pending.locate_ids.is_none(),
                "{label}: 仅悬停不得触发动作"
            );
            let (_, _, pending) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                vec![egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            assert!(
                pending.commands.is_empty() && pending.locate_ids.is_none(),
                "{label}: 仅按下（未松开）不得触发动作"
            );
            let (_, _, pending) = toolbar_frame(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut state,
                size,
                vec![egui::Event::PointerButton {
                    pos: center,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            if label == "定位" {
                assert!(
                    pending.commands.is_empty(),
                    "定位不得产生队列命令：{:?}",
                    pending.commands
                );
                assert_eq!(
                    pending.locate_ids,
                    Some(selected.clone()),
                    "定位应携带全部选中任务 id（按任务顺序）"
                );
                assert_eq!(
                    pending.locate_anchor,
                    Some(surface.rect),
                    "定位锚点应为被点击按钮的矩形"
                );
                assert_eq!(
                    pending.locate_mode,
                    LocateMode::Outputs,
                    "工具条「定位」保持输出模式"
                );
            } else {
                let expected = expected_toolbar_command(label).expect("已知操作按钮");
                assert_eq!(
                    pending.commands,
                    vec![expected],
                    "{label}: 点击应触发对应命令，实际 {:?}",
                    pending.commands
                );
                assert_eq!(pending.locate_ids, None, "{label}: 不应触发定位");
            }
        }
    }

    /// 表格帧（返回文本几何与待处理动作；供侧边空白框选/排序回归检查 pending）。
    #[allow(clippy::too_many_arguments)]
    fn harness_frame_pending(
        ctx: &egui::Context,
        theme: &Theme,
        snapshot: &QueueUiSnapshot,
        page: &mut QueuePageState,
        textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> (Vec<TextProbe>, Pending) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..egui::RawInput::default()
        };
        let mut pending = Pending::default();
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::NONE
                        .fill(theme.bg)
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ui, |ui| {
                    render_table(ui, theme, snapshot, page, &mut pending, true);
                });
        });
        apply_textures(textures, &output.textures_delta);
        output.textures_delta.clear();
        (text_probes(&output), pending)
    }

    /// 队列表选中高亮卡与表左缘之间的侧边空白（gutter）属于表体空白：
    /// 左键单击清选、悬停不高亮行、右键不选行/不弹行菜单、拖动进入框选而非排序；
    /// 行内（含列间隙）仍为行点击，表体空白拖动/右键/浮层等既有语义不变。
    #[test]
    fn queue_side_gutter_is_blank_while_card_and_gaps_still_click_rows() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState::default();
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let run = |page: &mut QueuePageState,
                   textures: &mut HashMap<egui::TextureId, egui::ColorImage>,
                   events: Vec<egui::Event>| {
            harness_frame_pending(&ctx, &theme, &snapshot, page, textures, size, events)
        };
        for _ in 0..3 {
            let _ = run(&mut page, &mut textures, Vec::new());
        }
        let rows = page.table_row_rects.clone();
        let columns = page.table_column_rects.clone();
        assert!(rows.len() >= 4, "场景应有 4 行");
        assert_eq!(columns.len(), 8, "队列表应有 8 列");
        let table_left = columns[0].left();
        let gutter_x = (table_left + rows[1].left()) * 0.5;
        assert!(
            rows[1].left() - table_left >= 8.0,
            "行高亮卡左缘与表左缘之间应存在侧边空白 gutter：table_left={table_left}, row_left={}",
            rows[1].left()
        );
        let gutter = egui::pos2(gutter_x, rows[1].center().y);

        // 1) 左键单击侧边空白：清选并清锚点（按下可进入框选，不再被当作行）。
        page.selected = set(&["running", "done"]);
        page.anchor = Some("done".to_owned());
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(gutter)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![pointer_press(gutter, egui::Modifiers::NONE)],
        );
        let band_started_in_gutter = page.band.is_some();
        let _ = run(&mut page, &mut textures, vec![pointer_release(gutter)]);
        assert!(
            page.selected.is_empty(),
            "点击选中行高亮卡左侧空白应清空全部选中，实际：{:?}",
            page.selected
        );
        assert_eq!(page.anchor, None, "侧边空白清选应清除锚点");
        assert!(page.band.is_none(), "侧边空白单击后不应残留框选状态");
        assert!(
            band_started_in_gutter,
            "侧边空白按下应可按空白手势进入框选，而不是被当作行拖动"
        );

        // 2) 点击未选中行旁的侧边空白：同样清选，不得改选该行。
        page.selected = set(&["running", "done"]);
        page.anchor = Some("done".to_owned());
        let unselected_gutter = egui::pos2(gutter_x, rows[0].center().y);
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(unselected_gutter)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![pointer_press(unselected_gutter, egui::Modifiers::NONE)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![pointer_release(unselected_gutter)],
        );
        assert!(
            page.selected.is_empty(),
            "点击未选中行旁的侧边空白应清空选中，不得改选该行，实际：{:?}",
            page.selected
        );
        assert_eq!(page.anchor, None, "侧边空白清选应清除锚点");

        // 3) 悬停侧边空白：不得把行标记为悬停（高亮卡之外是表体空白）。
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(gutter)],
        );
        assert_eq!(page.hovered_task, None, "悬停高亮卡左侧空白不应高亮任务行");

        // 4) 行内（高亮卡中心）点击仍选中该行。
        page.selected = set(&["running", "done"]);
        page.anchor = Some("done".to_owned());
        let card = rows[3].center();
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(card)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![pointer_press(card, egui::Modifiers::NONE)],
        );
        let _ = run(&mut page, &mut textures, vec![pointer_release(card)]);
        assert_eq!(
            page.selected,
            set(&["done"]),
            "点击高亮卡内仍应选中该行（行点击优先）"
        );
        assert_eq!(page.anchor.as_deref(), Some("done"), "行点击应设置锚点");

        // 5) 行内列间隙（同一高亮卡内）点击仍为行点击，不得按空白清选。
        page.selected = set(&["running", "done"]);
        page.anchor = Some("done".to_owned());
        let gap = egui::pos2(
            (columns[1].right() + columns[2].left()) * 0.5,
            rows[2].center().y,
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(gap)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![pointer_press(gap, egui::Modifiers::NONE)],
        );
        let _ = run(&mut page, &mut textures, vec![pointer_release(gap)]);
        assert_eq!(
            page.selected,
            set(&["paused"]),
            "高亮卡内列间隙仍是行点击（选中所在行，不清选）"
        );
        assert_eq!(
            page.anchor.as_deref(),
            Some("paused"),
            "行内列间隙点击应设置锚点"
        );

        // 6) 侧边空白右键：不改选中、不打开行上下文菜单。
        page.selected = set(&["running", "done"]);
        page.anchor = Some("done".to_owned());
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(unselected_gutter)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerButton {
                pos: unselected_gutter,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerButton {
                pos: unselected_gutter,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let (probes, _) = run(&mut page, &mut textures, Vec::new());
        assert_eq!(
            page.selected,
            set(&["running", "done"]),
            "右键侧边空白不得改变选中（不得改选行，也不得清选）"
        );
        assert_eq!(
            page.anchor.as_deref(),
            Some("done"),
            "右键侧边空白不得改变锚点"
        );
        assert!(
            !probes.iter().any(|probe| probe.text == "打开任务日志"),
            "右键侧边空白不得弹出所在行的上下文菜单"
        );

        // 7) 从侧边空白按下拖入行区：进入框选并选中相交行，不得触发行排序拖动/重排。
        page.selected.clear();
        page.anchor = None;
        let drag_start = egui::pos2(gutter_x, rows[0].center().y);
        let drag_end = egui::pos2(rows[2].left() + 40.0, rows[2].center().y);
        let _ = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(drag_start)],
        );
        let _ = run(
            &mut page,
            &mut textures,
            vec![pointer_press(drag_start, egui::Modifiers::NONE)],
        );
        assert!(page.band.is_some(), "侧边空白按下应进入框选状态");
        assert!(
            page.dragging.is_none(),
            "侧边空白按下不得开始行排序拖动，实际：{:?}",
            page.dragging
        );
        let (_, pending_move) = run(
            &mut page,
            &mut textures,
            vec![egui::Event::PointerMoved(drag_end)],
        );
        assert!(
            page.band.as_ref().is_some_and(|band| band.moved),
            "侧边空白拖动应超过阈值进入框选位移"
        );
        assert!(
            pending_move
                .commands
                .iter()
                .all(|command| !matches!(command, QueueUiCommand::ReorderAll(_))),
            "侧边空白拖动过程中不得触发行重排：{:?}",
            pending_move.commands
        );
        let (_, pending_release) = run(&mut page, &mut textures, vec![pointer_release(drag_end)]);
        assert!(page.band.is_none(), "释放后框选状态应结束");
        assert!(page.dragging.is_none(), "侧边空白拖动释放后不得残留行拖动");
        assert_eq!(
            page.selected,
            set(&["pending", "running", "paused"]),
            "从侧边空白拖入行区应框选与矩形相交的行"
        );
        assert!(
            pending_release
                .commands
                .iter()
                .all(|command| !matches!(command, QueueUiCommand::ReorderAll(_))),
            "侧边空白拖动释放不得触发行重排：{:?}",
            pending_release.commands
        );
    }

    /// `QueueBridge` 新增默认方法（`snapshot_shared`/`set_self_recovery`/
    /// 批量 `add_preset_files`）保持假桥/演示桥向后兼容。
    #[test]
    fn queue_bridge_trait_defaults_compatible_with_fake_bridge() {
        use std::sync::Mutex;

        struct FakeBridge {
            commands: Mutex<Vec<QueueUiCommand>>,
        }
        impl QueueBridge for FakeBridge {
            fn snapshot(&self) -> QueueUiSnapshot {
                QueueUiSnapshot::default()
            }
            fn send(&self, command: QueueUiCommand) {
                self.commands
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(command);
            }
        }

        let bridge = FakeBridge {
            commands: Mutex::new(Vec::new()),
        };
        // 默认 snapshot_shared 包装 snapshot（假桥无需实现新方法）。
        let shared = bridge.snapshot_shared();
        assert_eq!(*shared, QueueUiSnapshot::default());
        // 默认 set_self_recovery 为无操作。
        bridge.set_self_recovery(true);
        // 默认批量接口退化为旧 AddPresetFiles 命令（把请求转交 send）。
        let request = QueueBatchAddRequest::new(
            vec!["/videos/输入.mp4".to_owned()],
            "{\"output_container\":\"mkv\"}".to_owned(),
            QueueBatchOrigin::Prepare,
            true,
        )
        .with_request_id(7);
        assert_eq!(request.request_id, 7);
        bridge.add_preset_files(request);
        let commands = bridge
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(commands.len(), 1, "默认批量接口应转发一条命令");
        match &commands[0] {
            QueueUiCommand::AddPresetFiles { paths, preset_json } => {
                assert_eq!(paths, &vec!["/videos/输入.mp4".to_owned()]);
                assert_eq!(preset_json, "{\"output_container\":\"mkv\"}");
            }
            other => panic!("默认批量接口应发送 AddPresetFiles：{other:?}"),
        }
    }
    #[test]
    fn internal_queue_picker_opens_builtin_picker() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-picker-{}",
            std::process::id()
        ));
        let state = AppState::new(DataPaths::from_root(root.clone()), Settings::default());
        let mut page = QueuePageState::default();
        assert!(page.picker.is_none());
        open_internal_queue_picker(&state, &mut page);
        assert!(
            page.picker
                .as_ref()
                .is_some_and(|picker| !picker.is_save_mode())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Web 会话代次变化（登出/401 重登）必须清任务详情预取记录与挂起的
    /// 「任务参数覆盖到参数面板」/待确认复制反馈：同 id 任务重登后重新预取，
    /// 旧挂起动作不得覆盖参数面板；同一代次内不做无谓清理。
    #[test]
    fn sync_log_session_clears_web_detail_and_pending_state() {
        let mut page = QueuePageState::default();
        page.detail_requested.insert("task-a".to_owned());
        page.pending_params_to_panel = Some("task-a".to_owned());
        page.pending_copies.push(QueuePendingCopy {
            anchor: None,
            success: "已复制 1 个路径".to_owned(),
            ..QueuePendingCopy::default()
        });
        let generation = page.log_session_generation.wrapping_add(1);
        sync_log_session(&mut page, generation);
        assert!(
            page.detail_requested.is_empty(),
            "re-login must drop detail prefetch markers"
        );
        assert!(
            page.pending_params_to_panel.is_none(),
            "re-login must drop a pending task->panel override"
        );
        assert!(
            page.pending_copies.is_empty(),
            "re-login must drop pending clipboard feedback"
        );

        // Same session generation keeps in-progress Web state.
        page.detail_requested.insert("task-b".to_owned());
        page.pending_params_to_panel = Some("task-b".to_owned());
        sync_log_session(&mut page, generation);
        assert!(page.detail_requested.contains("task-b"));
        assert_eq!(page.pending_params_to_panel.as_deref(), Some("task-b"));
    }

    #[test]
    fn queue_name_click_rename_respects_modifiers_and_native_selection() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState {
            selected: set(&["pending"]),
            anchor: Some("pending".to_owned()),
            ..QueuePageState::default()
        };
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let mut time = 0.0;
        let mut probes = Vec::new();
        for _ in 0..3 {
            time += 0.05;
            probes = harness_frame_ex(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
                false,
                Some(time),
            );
        }
        let name_pos = |name: &str| {
            let probe = probes
                .iter()
                .find(|probe| probe.text == name)
                .unwrap_or_else(|| panic!("未找到任务名文本：{name}"));
            egui::pos2(probe.left + 20.0, (probe.top + probe.bottom) * 0.5)
        };
        let pending_pos = name_pos(NAME_PENDING);
        let paused_pos = name_pos(NAME_PAUSED);

        // Ctrl 点击已选中行任务名：保持原生选择切换（取消选中），不进入重命名。
        time += 0.5;
        harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            pending_pos,
            egui::Modifiers::CTRL,
        );
        assert!(page.name_editing.is_none(), "Ctrl 点击不得进入内联重命名");
        assert!(
            page.selected.is_empty(),
            "Ctrl 点击已选中任务名应保持原生 ctrl 切换取消选中：{:?}",
            page.selected
        );

        // Shift 点击已选中行任务名：保持原生范围选择，不进入重命名。
        page.selected = set(&["pending", "paused"]);
        page.anchor = Some("pending".to_owned());
        time += 0.5;
        harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            paused_pos,
            egui::Modifiers::SHIFT,
        );
        assert!(page.name_editing.is_none(), "Shift 点击不得进入内联重命名");
        assert_eq!(
            page.selected,
            set(&["pending", "running", "paused"]),
            "Shift 点击任务名应保持原生范围选择"
        );

        // 无修饰键慢速点击已选中行任务名：进入内联重命名。
        page.selected = set(&["pending"]);
        page.anchor = Some("pending".to_owned());
        time += 0.5;
        harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            pending_pos,
            egui::Modifiers::NONE,
        );
        assert_eq!(
            page.name_editing.as_deref(),
            Some("pending"),
            "无修饰键慢速点击任务名应进入内联重命名"
        );
        assert_eq!(page.selected, set(&["pending"]));
    }

    #[test]
    fn queue_fast_double_click_clears_inline_rename() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState {
            selected: set(&["pending"]),
            anchor: Some("pending".to_owned()),
            ..QueuePageState::default()
        };
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let mut time = 0.0;
        let mut probes = Vec::new();
        for _ in 0..3 {
            time += 0.05;
            probes = harness_frame_ex(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
                false,
                Some(time),
            );
        }
        let pending_probe = probes
            .iter()
            .find(|probe| probe.text == NAME_PENDING)
            .expect("未找到待处理任务名");
        let pending_pos = egui::pos2(
            pending_probe.left + 20.0,
            (pending_probe.top + pending_probe.bottom) * 0.5,
        );

        // 双击第一击在已选中行任务名上先落入慢速点击重命名。
        let first_actions = harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            pending_pos,
            egui::Modifiers::NONE,
        );
        assert_eq!(
            page.name_editing.as_deref(),
            Some("pending"),
            "第一击应进入内联重命名（随后双击必须退出）"
        );
        assert!(
            first_actions.open_params.is_none()
                && first_actions.open_log.is_none()
                && first_actions.open_path.is_none(),
            "双击第一击只进入编辑，不应提前打开参数/日志/输出"
        );

        // 同一位置在双击时间窗内第二击：进入双击分支，清除编辑态。
        let second_actions = harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            pending_pos,
            egui::Modifiers::NONE,
        );
        assert!(
            page.name_editing.is_none(),
            "快速双击后不得残留内联重命名状态"
        );
        assert!(
            page.name_buffer.is_empty(),
            "快速双击清除编辑态时应同时清空编辑缓冲"
        );
        assert_eq!(
            second_actions.open_params.as_deref(),
            Some("pending"),
            "快速双击第二击应执行查看参数动作"
        );
        assert!(
            second_actions.open_log.is_none() && second_actions.open_path.is_none(),
            "待处理任务双击应打开参数而非日志/输出"
        );
        assert_eq!(page.selected, set(&["pending"]));
    }

    #[test]
    fn queue_double_click_inside_rename_edit_keeps_editing_without_actions() {
        let theme = Theme::dark();
        let ctx = harness_context(&theme);
        let snapshot = scenario_snapshot();
        let mut page = QueuePageState {
            selected: set(&["pending"]),
            anchor: Some("pending".to_owned()),
            ..QueuePageState::default()
        };
        let mut textures = HashMap::new();
        let size = egui::vec2(SCENARIO_WIDTH, SCENARIO_HEIGHT);
        let mut time = 0.0;
        let mut probes = Vec::new();
        for _ in 0..3 {
            time += 0.05;
            probes = harness_frame_ex(
                &ctx,
                &theme,
                &snapshot,
                &mut page,
                &mut textures,
                size,
                Vec::new(),
                false,
                Some(time),
            );
        }
        let pending_probe = probes
            .iter()
            .find(|probe| probe.text == NAME_PENDING)
            .expect("未找到待处理任务名");
        let pending_pos = egui::pos2(
            pending_probe.left + 20.0,
            (pending_probe.top + pending_probe.bottom) * 0.5,
        );

        // 慢速点击已选中任务名进入内联编辑。
        let enter_actions = harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            pending_pos,
            egui::Modifiers::NONE,
        );
        assert_eq!(
            page.name_editing.as_deref(),
            Some("pending"),
            "慢速点击应进入内联编辑"
        );
        assert!(
            enter_actions.open_params.is_none()
                && enter_actions.open_log.is_none()
                && enter_actions.open_path.is_none(),
            "进入编辑不应打开参数/日志/输出"
        );

        // 超过进入编辑的双击窗口后，在编辑框内做一次新的双击选词。
        // 第一击是普通单击（清除“进入编辑点击”窗口），第二击是编辑框内双击。
        time += 0.5;
        let first_select_actions = harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            pending_pos,
            egui::Modifiers::NONE,
        );
        assert_eq!(
            page.name_editing.as_deref(),
            Some("pending"),
            "编辑框内第一次单击仍应保留编辑"
        );
        assert!(
            !page.name_edit_click_pending,
            "进入编辑后的普通单击应结束“进入编辑那次双击”窗口"
        );
        let second_select_actions = harness_click_at(
            &ctx,
            &theme,
            &snapshot,
            &mut page,
            &mut textures,
            size,
            &mut time,
            pending_pos,
            egui::Modifiers::NONE,
        );
        assert_eq!(
            page.name_editing.as_deref(),
            Some("pending"),
            "编辑框内双击选词必须保留内联编辑，不能被行双击回退吞掉"
        );
        assert_eq!(
            page.name_buffer, NAME_PENDING,
            "编辑框内双击选词不应清空/改动名称编辑缓冲"
        );
        assert!(
            first_select_actions.open_params.is_none()
                && first_select_actions.open_log.is_none()
                && first_select_actions.open_path.is_none(),
            "编辑框内第一次单击不应打开参数/日志/输出"
        );
        assert!(
            second_select_actions.open_params.is_none()
                && second_select_actions.open_log.is_none()
                && second_select_actions.open_path.is_none(),
            "编辑框内双击选词不得打开参数/日志/输出"
        );
        assert!(
            second_select_actions.commands.is_empty(),
            "编辑框内双击选词不得提交重命名命令：{:?}",
            second_select_actions.commands
        );
    }
}
