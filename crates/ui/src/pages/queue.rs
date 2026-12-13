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
//! 动态行高（带最新日志行的任务更高，日志行在名称单元格下方显示）、状态色、输出/预估
//! 超输入标色、完成 100%、工具条 7 按钮 + 任务管理菜单、多选(Ctrl/Shift)、右键菜单、
//! Enter 开始 / Delete 移除 / Space 暂停恢复、名称内联编辑、拖动排序（运行中拒绝）、
//! 拖文件进列表批量加任务、双击（完成→打开输出 / 未处理→查看参数 / 其它→任务日志）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;
use egui_extras::{Column, TableBuilder};
use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_platform::paths::{reveal_many, RevealOutcome};

use crate::events::{NotificationLevel, UiCommand};
use crate::pages::{queue_log, queue_view_params};
use crate::state::{AppState, TaskSummaryState};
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
    /// 最新一行日志（显示在名称单元格下方）。
    pub latest_log: Option<String>,
    /// 最新日志行是否错误（红色显示）。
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
    /// 参数总览文本（查看参数窗口）。
    pub parameter_overview: String,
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

/// 队列页面 ↔ 引擎桥（app 侧 适配层实现）。
///
/// 约定：
/// - `snapshot` 每帧可能被调用（100ms 节流），实现应低成本（缓存 + `Mutex`）；
/// - `send` 不阻塞、无返回值；错误由适配层写入日志/通知；
/// - `id` 字符串均为 `core::queue::TaskId::as_str` 的产物。
pub trait QueueBridge: Send + Sync {
    /// 当前队列快照。
    fn snapshot(&self) -> QueueUiSnapshot;
    /// 发送 UI 命令。
    fn send(&self, command: QueueUiCommand);
    /// 设置保存后重载队列运行时设置（并发/自动开始/日志等即时生效）。
    ///
    /// 默认空实现：演示/截图等未接线环境忽略即可；app 适配层转发给
    /// `QueueWiring::reload_settings`。
    fn reload_settings(&self, _settings: &Settings) {}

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
    /// 最近一次快照时间（节流）。
    last_snapshot_at: Option<Instant>,
    /// 快照缓存（节流窗口内复用）。
    cached_snapshot: Option<QueueUiSnapshot>,
    /// 拖动排序中的任务 id。
    pub dragging: Option<String>,
    /// 上一帧表格整体矩形（拖文件命中测试）。
    table_rect: Option<egui::Rect>,
    /// 日志窗口状态。
    pub log_view: queue_log::LogWindowState,
    /// 查看参数窗口状态。
    pub params_view: queue_view_params::ParamsViewState,
    /// 上次日志窗口是否打开（检测关闭事件发送 `CloseLog`）。
    log_was_open: bool,
    /// 上次同步到日志窗口的单个选中任务（避免关闭 Tab 后同一选择下一帧又被自动重开）。
    log_synced_selection: Option<String>,
    /// 正在后台定位（防重入：同一时刻只允许一个批量定位任务）。
    pub locate_in_flight: bool,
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

/// 按队列顺序返回选中任务 id（未知 id 忽略）。
pub fn selected_ids(tasks: &[QueueTaskUi], selection: &HashSet<String>) -> Vec<String> {
    tasks
        .iter()
        .filter(|task| selection.contains(&task.id))
        .map(|task| task.id.clone())
        .collect()
}

// ---- / 纯逻辑：批量定位分类 / 复制命令行格式 / 右键选择 ----

/// 批量定位分类结果（上游 3FUI 6.6.0：输出存在→定位输出；否则回退输入；都缺只计数）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocateTargets {
    /// 可定位的输出文件（输出存在）。
    pub outputs: Vec<String>,
    /// 回退定位的输入文件（输出缺失但输入存在）。
    pub inputs: Vec<String>,
    /// 输出与输入都缺失的任务数。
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

/// 多选批量定位分类：按任务顺序，输出文件存在→定位输出；否则输入存在→回退输入；
/// 两者都不存在→`missing` 只计数（`exists` 可注入，便于单测）。
#[must_use]
pub fn classify_locate_targets(
    snapshot: &QueueUiSnapshot,
    ids: &[String],
    exists: impl Fn(&str) -> bool,
) -> LocateTargets {
    let mut targets = LocateTargets::default();
    let mut seen: HashSet<String> = HashSet::new();
    for id in ids {
        let Some(task) = task_by_id(snapshot, id) else {
            continue;
        };
        targets.tasks += 1;
        if let Some(output) = task.output_path.as_deref().filter(|path| !path.is_empty()) {
            if exists(output) {
                if seen.insert(output.to_owned()) {
                    targets.outputs.push(output.to_owned());
                }
                continue;
            }
        }
        if let Some(input) = task_input_path(snapshot, id).filter(|path| !path.is_empty()) {
            if exists(&input) {
                if seen.insert(input.clone()) {
                    targets.inputs.push(input);
                }
                continue;
            }
        }
        targets.missing += 1;
    }
    targets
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

/// 批量定位结果 → 通知文本（含成功/回退/缺失/失败明细）。
#[must_use]
pub fn locate_notice_text(targets: &LocateTargets, outcome: &RevealOutcome) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !outcome.selected.is_empty() {
        parts.push(format!("已定位 {} 个文件", outcome.selected.len()));
    }
    if !outcome.opened_dirs.is_empty() {
        parts.push(format!("已打开 {} 个目录", outcome.opened_dirs.len()));
    }
    if !targets.inputs.is_empty() {
        parts.push(format!("{} 个任务回退定位输入文件", targets.inputs.len()));
    }
    if targets.missing > 0 {
        parts.push(format!("{} 个任务输出与输入均缺失", targets.missing));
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

/// 行高（名称单元格下方有最新日志行时增高；仅运行/暂停/错误显示）。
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

/// 名称单元格底部行：按设置显示最新日志（关闭时为空）。
///
/// 断开任务的逐字提示不放在名称单元格（3FUI `item.BottomLines` 是跨整行底行，
/// 名称列 260pt 会截断 25 个全角字），改由 [`render_disconnected_hint`] 全宽横条渲染，
/// 因此断开行这里不显示最新日志/提示，避免重复。
fn render_task_bottom_line(
    ui: &mut egui::Ui,
    theme: &Theme,
    task: &QueueTaskUi,
    _row_color: egui::Color32,
    show_latest_log: bool,
) {
    if task.disconnected || !show_latest_log {
        return;
    }
    let Some(latest) = task.latest_log.as_deref() else {
        return;
    };
    let color = if task.log_is_error {
        theme.error
    } else {
        theme.text_secondary
    };
    ui.add_space(1.0);
    ui.add(
        egui::Label::new(
            egui::RichText::new(latest)
                .size(theme.font_small)
                .color(color),
        )
        .truncate(),
    );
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
            parameter_overview: String::new(),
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
    /// 「定位」触发控件矩形（ExFloatingTip 锚点：工具条按钮/右键菜单项）。
    locate_anchor: Option<egui::Rect>,
    open_log: Option<String>,
    open_params: Option<String>,
    open_path: Option<String>,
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
    let ctx = ui.ctx().clone();
    let theme = theme::current(&ctx);
    let mut page = take_page_state(&ctx);
    let interval = snapshot_interval(&state.settings);
    let snapshot = obtain_snapshot(&mut page, state, interval);
    prune_selection(&mut page.selected, &snapshot.tasks);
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
            if snapshot.tasks.iter().any(|task| task.disconnected) {
                ui.add_space(4.0);
                render_disconnected_hint(ui, &theme);
            }
            handle_shortcuts(&ctx, &snapshot, &mut page, &mut pending);
            handle_dropped_files(&ctx, &mut page, &mut pending, &state.preset);
        });

    poll_locate_completion(&mut page);
    apply_pending(state, &ctx, &mut page, pending, &snapshot, cmd_tx);
    sync_log_selection(&mut page, &snapshot);
    render_windows(&ctx, &theme, &snapshot, &mut page, state);
    put_page_state(&ctx, page);

    // 3FUI 队列页按设置刷新速度定时刷新；有运行任务时保持该节奏。
    ctx.request_repaint_after(interval);
}

/// 获取快照（按设置间隔节流；未接线时用 AppState 占位数据）。
fn obtain_snapshot(
    page: &mut QueuePageState,
    state: &AppState,
    interval: Duration,
) -> QueueUiSnapshot {
    let now = Instant::now();
    let due = page
        .last_snapshot_at
        .is_none_or(|at| now.duration_since(at) >= interval);
    if due {
        let snapshot = match bridge() {
            Some(bridge) => bridge.snapshot(),
            None => snapshot_from_app_state(state),
        };
        page.last_snapshot_at = Some(now);
        page.cached_snapshot = Some(snapshot);
    }
    page.cached_snapshot
        .clone()
        .unwrap_or_else(|| snapshot_from_app_state(state))
}

/// 3FUI 任务日志窗口 `同步选择`（多 Tab 适配）：
/// - 队列中已被移除的任务：关闭对应 Tab（发送 `CloseLogTask`）；最后一个 Tab 移除后
///   保留窗口并显示「任务已移除」空态（与旧单窗口行为一致）；
/// - 单选任务变化时新增/激活 Tab（同一任务只激活），并发送 `RequestLog`；
/// - 多选/未选择时保留已打开 Tab（多 Tab 场景下不再用空态覆盖已打开日志）；
///   仅在窗口没有任何 Tab 时显示原来的空态文案。
fn sync_log_selection(page: &mut QueuePageState, snapshot: &QueueUiSnapshot) {
    if !page.log_view.open {
        page.log_synced_selection = None;
        return;
    }
    // 1) 任务被移除：关闭其 Tab，避免继续请求已不存在任务的日志。
    let removed: Vec<String> = page
        .log_view
        .tabs()
        .iter()
        .map(|tab| tab.task_id().to_owned())
        .filter(|task_id| !snapshot.tasks.iter().any(|task| task.id == *task_id))
        .collect();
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
                if send_command(QueueUiCommand::RequestLog(id.clone())) {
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

/// 引擎未接线提示条。
fn render_engine_banner(ui: &mut egui::Ui, theme: Theme) {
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
                widgets::chip(ui, "队列引擎不可用", theme.warning);
                widgets::wrapped_label(
                    ui,
                    "队列引擎当前不可用（通常因未找到 ffmpeg）：任务列表可能为空、操作不会生效，\
                     请检查「软件设置 → 功能设定」中的 ffmpeg 路径后重启。",
                    theme.text_secondary,
                    theme.font_small,
                );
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

/// 队列工具条按钮：60×35（3FUI `Form_v6_编码队列.Designer.vb` 按钮统一 35 高）。
fn queue_toolbar_button(ui: &mut egui::Ui, text: &str, min_width: f32) -> egui::Response {
    let theme = theme::current(ui.ctx());
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(theme.font_button))
            .min_size(egui::vec2(min_width, theme.button_height_lg))
            .fill(theme.button_bg)
            .corner_radius(theme.corner_sm()),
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
    ui.scope(|ui| {
        // 3FUI `任务管理菜单` 约 120×35：加宽按钮内边距（高度由 interact_size.y=35 控制）。
        ui.spacing_mut().button_padding = egui::vec2(18.0, 6.0);
        ui.menu_button("任务管理菜单", |ui| {
            render_task_menu(ui, snapshot, page, pending, state);
        });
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
        if queue_toolbar_button(ui, label, 60.0).clicked() {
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
    let locate = queue_toolbar_button(ui, "定位", 60.0);
    if locate.clicked() {
        // 多选批量定位（输出优先、输入回退；空选择由执行阶段提示）。
        pending.locate_ids = Some(selected.clone());
        pending.locate_anchor = Some(locate.rect);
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
    if ui.button("添加文件到队列").clicked() {
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter("所有文件", &["*"])
            .set_title("添加文件到队列")
            .pick_files()
        {
            let paths: Vec<String> = paths
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            if let Ok(preset_json) = serde_json::to_string(&state.preset) {
                pending.command(QueueUiCommand::AddPresetFiles { paths, preset_json });
            }
        }
        ui.close();
    }
    let copy_selected = ui.button("复制选中任务命令行");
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
    if ui.button("打开任务日志").clicked() {
        open_log_for_selection(page, pending, &selected);
        ui.close();
    }
    if ui.button("将任务参数覆盖到参数面板").clicked() {
        // 3FUI：仅单选且任务有预设时生效，其余静默返回（菜单项始终可点）。
        if selected.len() == 1 {
            if let Some(id) = selected.first() {
                if let Some(preset_json) = snapshot.presets.get(id) {
                    if let Ok(preset) =
                        serde_json::from_str::<ffmpegfreeui_rs_core::preset::PresetV6>(preset_json)
                    {
                        state.preset = preset;
                        state.selected_preset_name = None;
                        state.preset_modified = true;
                    }
                }
            }
        }
        ui.close();
    }
    if ui.button("将参数面板应用到选中任务").clicked() {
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
    if ui.button("全选").clicked() {
        page.selected = snapshot.tasks.iter().map(|task| task.id.clone()).collect();
        ui.close();
    }
    if ui.button("选中所有错误任务").clicked() {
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
    if ui.button("上移选中任务").clicked() {
        if let Some(order) = move_selection(&snapshot.tasks, &page.selected, -1) {
            pending.command(QueueUiCommand::ReorderAll(order));
        }
        ui.close();
    }
    if ui.button("下移选中任务").clicked() {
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

/// 按可用宽度自适应 8 列宽度（窄列显示修复）。
///
/// 原实现固定 `initial/at_least` 合计 880pt，150% 档有效宽约 1067pt、内容区仅约 860pt，
/// 且 `TableBuilder` 无横向滚动，第 8 列被窗口右缘裁切。这里把列宽压到
/// `可用宽 - 7×列距` 内：宽屏保持基准宽（余量给末列），窄屏在基准/最小之间线性收缩，
/// 极窄时按最小宽等比收缩；返回的各列宽 + 间隙恒不超过可用宽，因此不再裁切。
#[must_use]
pub fn queue_column_widths(available_width: f32) -> [f32; 8] {
    let usable = (available_width - QUEUE_COLUMN_SPACING * 7.0).max(0.0);
    let base_total: f32 = QUEUE_COLUMN_BASE_WIDTHS.iter().sum();
    let min_total: f32 = QUEUE_COLUMN_MIN_WIDTHS.iter().sum();
    let mut widths = QUEUE_COLUMN_BASE_WIDTHS;
    if usable >= base_total {
        // 100% 宽屏：维持基准列宽，余量给末列（与旧 `Column::remainder` 行为一致）。
        widths[7] += usable - base_total;
    } else if usable >= min_total {
        let t = (usable - min_total) / (base_total - min_total);
        for (width, (base, min)) in widths.iter_mut().zip(
            QUEUE_COLUMN_BASE_WIDTHS
                .iter()
                .zip(QUEUE_COLUMN_MIN_WIDTHS.iter()),
        ) {
            *width = min + (base - min) * t;
        }
    } else if min_total > 0.0 {
        let scale = usable / min_total;
        for (width, min) in widths.iter_mut().zip(QUEUE_COLUMN_MIN_WIDTHS.iter()) {
            *width = min * scale;
        }
    }
    widths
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
    // 3FUI 右键菜单四项均作用于「当前选中任务」（`获取选中任务ID`）。
    let context_selected = selected_ids(&snapshot.tasks, selected);
    ui.set_min_width(170.0);
    if ui.button("打开任务日志").clicked() {
        open_log_for_selection(page, pending, &context_selected);
        ui.close();
    }
    let locate = ui.button("定位输出");
    if locate.clicked() {
        // 右键菜单同样支持多选批量定位。
        pending.locate_ids = Some(context_selected.clone());
        pending.locate_anchor = Some(locate.rect);
        ui.close();
    }
    let copy_command = ui.button("复制命令行");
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
    if ui.button("查看任务参数").clicked() {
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
    // 名称单元格下方显示最新原始日志行时，行高随之增加(3FUI BottomLines)。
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
    let mut dragging = page.dragging.take();
    let mut row_rects: Vec<egui::Rect> = Vec::with_capacity(snapshot.tasks.len());
    // ---- 键盘无障碍（表格焦点行）----
    // ↑/↓/Home/End/PageUp/PageDown 移动当前行并单选；Enter/Space/Delete 执行队列快捷键；
    // Alt+↑/↓ 移动选中任务（拖拽排序的键盘替代）；Shift+F10/菜单键 打开行菜单；Esc 释放焦点。
    let mut kb_scroll_to: Option<usize> = None;
    let mut kb_focused_row: Option<usize> = None;
    let mut kb_focused_id: Option<egui::Id> = None;
    let mut kb_visible: Option<(usize, usize)> = None;
    let ctx = ui.ctx().clone();
    let page_rows = ((ui.available_height()
        / heights
            .first()
            .copied()
            .unwrap_or(theme.table_row_height)
            .max(1.0))
    .floor() as usize)
        .max(1);
    if name_editing.is_none() {
        let kb_active = page
            .kb_focused_id
            .is_some_and(|id| ui.ctx().memory(|memory| memory.has_focus(id)));
        if let (true, Some(row)) = (kb_active, page.kb_focused_row) {
            if row < ids.len() {
                if modifiers.alt {
                    let up = ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp)
                    });
                    let down = ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown)
                    });
                    if up || down {
                        if let Some(order) =
                            move_selection(&snapshot.tasks, &selected, if up { -1 } else { 1 })
                        {
                            pending.command(QueueUiCommand::ReorderAll(order));
                        }
                    }
                } else if modifiers.command {
                    // Ctrl+A：全选（表格持有焦点时由这里接管；全局快捷键只在无焦点时生效）。
                    if ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::A))
                    {
                        selected = snapshot.tasks.iter().map(|task| task.id.clone()).collect();
                    }
                } else if !modifiers.any() {
                    if let Some(action) =
                        ui.input_mut(|input| widgets::consume_list_nav(input, page_rows))
                    {
                        if let Some(target) = widgets::list_nav_target(ids.len(), Some(row), action)
                        {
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
                    if ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    }) {
                        if let Some(command) =
                            shortcut_command(QueueShortcut::Enter, &selected, &snapshot.tasks)
                        {
                            pending.command(command);
                        }
                    }
                    if ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Space)
                    }) {
                        if let Some(command) =
                            shortcut_command(QueueShortcut::Space, &selected, &snapshot.tasks)
                        {
                            pending.command(command);
                        }
                    }
                    if ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Delete)
                    }) {
                        if let Some(command) =
                            shortcut_command(QueueShortcut::Delete, &selected, &snapshot.tasks)
                        {
                            pending.command(command);
                        }
                    }
                    if ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Menu)
                    }) {
                        page.kb_menu_row = Some(row);
                        page.kb_menu_open = true;
                    }
                    if ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                    }) {
                        if let Some(id) = page.kb_focused_id {
                            ui.ctx().memory_mut(|memory| memory.surrender_focus(id));
                        }
                        page.kb_focused_row = None;
                        page.kb_focused_id = None;
                        page.kb_menu_row = None;
                        page.kb_menu_open = false;
                    }
                } else if modifiers.shift
                    && ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)
                    })
                {
                    page.kb_menu_row = Some(row);
                    page.kb_menu_open = true;
                }
            }
        }
    }

    // 队列表格 token：行文字/斑马底/选中/表头（只在本表格作用域内覆盖）。
    let saved_visuals = ui.visuals().clone();
    {
        let visuals = ui.visuals_mut();
        visuals.override_text_color = Some(theme.table_row_text);
        visuals.faint_bg_color = theme.table_row_alt_bg;
        visuals.widgets.hovered.weak_bg_fill = theme.table_row_hover;
        visuals.selection.bg_fill = theme.table_row_selected;
        // egui_extras 选中行文字色取 `selection.stroke.color`；必须给不透明 token。
        visuals.selection.stroke = egui::Stroke::new(1.0, theme.table_row_text);
    }
    // 按实际可用宽度自适应列宽；TableBuilder 自带纵向滚动条，先扣除其占位。
    let table_width = (ui.available_width() - theme.scrollbar_width).max(1.0);
    let column_widths = queue_column_widths(table_width);
    let mut table = TableBuilder::new(ui)
        .id_salt("queue-task-table")
        .sense(egui::Sense::click_and_drag())
        .striped(false)
        .resizable(false)
        .vscroll(true)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .auto_shrink([false, false]);
    for width in column_widths {
        table = table.column(Column::exact(width));
    }
    if let Some(row) = kb_scroll_to {
        // 键盘导航目标行不在上一帧可见区：先滚到该行，下一帧渲染后再聚焦。
        table = table.scroll_to_row(row, None);
    }
    let table = table.header(theme.table_header_height, |mut header| {
        for title in [
            "任务名称",
            "状态",
            "进度",
            "效率",
            "大小/预估",
            "质量",
            "比特率",
            "剩余/已用",
        ] {
            header.col(|ui| {
                let rect = ui.max_rect();
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::ZERO, theme.table_header_bg);
                ui.add(egui::Label::new(
                    egui::RichText::new(title)
                        .size(theme.font_small)
                        .color(theme.table_header_text),
                ));
                ui.painter().hline(
                    rect.x_range(),
                    rect.bottom() - 1.0,
                    egui::Stroke::new(2.0, theme.table_header_separator),
                );
            });
        }
    });

    table.body(|body| {
        body.heterogeneous_rows(heights.into_iter(), |mut row| {
            let index = row.index();
            let Some(task) = snapshot.tasks.get(index) else {
                return;
            };
            let is_selected = selected.contains(&task.id);
            row.set_selected(is_selected);
            let row_color = task.state.color(theme);

            // 任务名称（可内联编辑；下方显示最新原始日志行）。
            row.col(|ui| {
                let editing = name_editing.as_deref() == Some(task.id.as_str());
                if editing {
                    let response = ui.add_sized(
                        egui::vec2(ui.available_width().max(80.0), theme.control_height),
                        egui::TextEdit::singleline(&mut name_buffer),
                    );
                    if !response.has_focus() {
                        response.request_focus();
                    }
                    let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
                    let escape = ui.input(|input| input.key_pressed(egui::Key::Escape));
                    if escape {
                        name_editing = None;
                        name_buffer.clear();
                    } else if enter || response.lost_focus() {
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
                    ui.vertical(|ui| {
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(egui::RichText::new(&task.name).color(row_color))
                                .truncate(),
                        );
                        render_task_bottom_line(ui, theme, task, row_color, show_latest_log);
                    });
                }
            });

            // 状态。
            row.col(|ui| {
                let cursor = ui.cursor();
                ui.painter().circle_filled(
                    egui::pos2(cursor.left() + 4.0, cursor.center().y),
                    4.0,
                    row_color,
                );
                ui.add_space(12.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(task.state.label())
                            .size(theme.font_small)
                            .color(row_color),
                    )
                    .truncate(),
                );
            });

            // 进度。
            row.col(|ui| {
                let progress_text = snapshot
                    .progress_texts
                    .get(&task.id)
                    .map(String::as_str)
                    .unwrap_or("");
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format_progress_text(task, progress_text))
                            .size(theme.font_small)
                            .color(row_color),
                    )
                    .truncate(),
                );
            });

            // 效率（断开任务清空，3FUI `:25`）。
            row.col(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format_speed_text(task))
                            .size(theme.font_small)
                            .color(row_color),
                    )
                    .truncate(),
                );
            });

            // 大小 / 预估（实际超输入红、预估超输入黄、否则整行色）。
            row.col(|ui| {
                let estimate_over = snapshot.estimate_size_over_input.contains(&task.id);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format_size_estimate(task))
                            .size(theme.font_small)
                            .color(size_color(*theme, task, row_color, estimate_over)),
                    )
                    .truncate(),
                );
            });

            // 质量（完成/停止/错误清空）。
            row.col(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format_quality_text(task))
                            .size(theme.font_small)
                            .color(row_color),
                    )
                    .truncate(),
                );
            });

            // 比特率（断开任务清空，3FUI `:30`）。
            row.col(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format_bitrate_text(task))
                            .size(theme.font_small)
                            .color(row_color),
                    )
                    .truncate(),
                );
            });

            // 剩余 / 已用（3FUI 文本；完成显示「耗时 …」）。
            row.col(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format_remaining_elapsed(task))
                            .size(theme.font_small)
                            .color(row_color),
                    )
                    .truncate(),
                );
            });

            // 行交互：单击选择、双击行为、右键菜单、拖动排序。
            let response = row.response();
            row_rects.push(response.rect);
            // 键盘焦点：点击行后焦点落到该行；键盘导航目标行渲染后聚焦。
            if response.clicked() || response.double_clicked() {
                response.request_focus();
            }
            if page.kb_pending_focus == Some(index) {
                response.request_focus();
                page.kb_pending_focus = None;
            }
            if response.has_focus() {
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
            {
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
            }
            if response.drag_started() {
                // 3FUI 允许开始拖动；释放时若运行中任务位置会变化再提示不能排序。
                dragging = Some(task.id.clone());
            }
            if response.double_clicked() {
                // WinForms 双击前会先选中该行；同步选择，避免随后日志窗口同步到旧选中任务。
                selected = HashSet::from([task.id.clone()]);
                anchor = Some(task.id.clone());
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
            if response.secondary_clicked() {
                let next = selection_for_context_click(&selected, &task.id);
                if next != selected {
                    selected = next;
                    anchor = Some(task.id.clone());
                }
            }
            response.context_menu(|ui| {
                queue_row_context_menu(ui, snapshot, &selected, page, pending);
            });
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
    *ui.visuals_mut() = saved_visuals;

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
        if let Some(pointer) = ui.input(|input| input.pointer.hover_pos()) {
            if let Some(target) = row_rects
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
                painter.hline(rect.x_range(), y, egui::Stroke::new(2.0, theme.accent));
            }
        }
        if ui.input(|input| input.pointer.any_released()) {
            if let Some(pointer) = ui.input(|input| input.pointer.hover_pos()) {
                if let Some(target) = row_rects
                    .iter()
                    .position(|rect| rect.y_range().contains(pointer.y))
                {
                    if let Some(from) = ids.iter().position(|id| id == drag_id) {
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
                }
            }
            dragging = None;
        }
    }
    page.table_rect = Some(ui.max_rect());
    page.selected = selected;
    page.anchor = anchor;
    page.name_editing = name_editing;
    page.name_buffer = name_buffer;
    page.dragging = dragging;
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
        if pressed {
            if let Some(command) = shortcut_command(shortcut, &page.selected, &snapshot.tasks) {
                pending.command(command);
            }
        }
    }
}

/// 拖文件到队列表格 → `AddPresetFiles`（用当前预设直接建任务；无法序列化预设时降级为 `AddFiles`）。
fn handle_dropped_files(
    ctx: &egui::Context,
    page: &mut QueuePageState,
    pending: &mut Pending,
    preset: &ffmpegfreeui_rs_core::preset::PresetV6,
) {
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
    if !paths.is_empty() {
        match serde_json::to_string(preset) {
            Ok(preset_json) => {
                pending.command(QueueUiCommand::AddPresetFiles { paths, preset_json })
            }
            Err(_) => pending.command(QueueUiCommand::AddFiles { paths }),
        }
        page.invalidate_snapshot();
    }
}

// ---- 动作执行 / 窗口 ----

/// 执行本帧收集的动作。
fn apply_pending(
    state: &mut AppState,
    ctx: &egui::Context,
    page: &mut QueuePageState,
    pending: Pending,
    snapshot: &QueueUiSnapshot,
    cmd_tx: &Sender<UiCommand>,
) {
    if let Some(text) = pending.copy_text {
        if !text.trim().is_empty() {
            ctx.copy_text(text);
            // 提示带条数（「已复制 N 个任务命令行」），ExFloatingTip 锚定触发按钮。
            let notice = copy_commands_notice(pending.copy_count.unwrap_or(1));
            match pending.copy_anchor {
                Some(anchor) => state.info_at(anchor, notice),
                None => state.info(notice),
            }
        }
    }
    if let Some(message) = pending.prompt {
        state.info(message);
    }
    if let Some(ids) = pending.locate_ids {
        start_locate(
            state,
            ctx,
            page,
            snapshot,
            ids,
            cmd_tx,
            pending.locate_anchor,
        );
    }
    if let Some(path) = pending.open_path {
        open_output_file(state, &path);
    }
    if let Some(id) = pending.open_log {
        page.log_view.open_task(id.clone());
        page.log_synced_selection = Some(id.clone());
        if send_command(QueueUiCommand::RequestLog(id.clone())) {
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
            state.info("队列引擎不可用：操作未发送，请检查 ffmpeg 路径设置后重启");
        }
    }
}

/// 启动后台批量定位（输出存在→输出；否则输入回退；都缺只计数）。
///
/// - 分类在 UI 线程完成（只做 `is_file` 判断，轻量）；
/// - `reveal_many` 在后台线程执行（D-Bus/打开目录可能慢），结果用**现有**
///   `UiCommand::Notify` 回填并请求重绘；
/// - `locate_in_flight` 防重入，完成后由 [`poll_locate_completion`] 清除；
/// - `anchor`：触发「定位」的按钮/菜单项矩形（ExFloatingTip 锚点；`None` = 无触发控件）。
fn start_locate(
    state: &mut AppState,
    ctx: &egui::Context,
    page: &mut QueuePageState,
    snapshot: &QueueUiSnapshot,
    ids: Vec<String>,
    cmd_tx: &Sender<UiCommand>,
    anchor: Option<egui::Rect>,
) {
    let info = |state: &mut AppState, text: String| match anchor {
        Some(rect) => state.info_at(rect, text),
        None => state.info(text),
    };
    if page.locate_in_flight {
        info(state, "正在定位，请稍候".to_owned());
        return;
    }
    if ids.is_empty() {
        info(state, "请先选择任务".to_owned());
        return;
    }
    let targets =
        classify_locate_targets(snapshot, &ids, |path| std::path::Path::new(path).is_file());
    if targets.is_empty() {
        let message = if targets.missing > 0 {
            format!("没有可定位的输出或输入文件（{} 个任务）", targets.missing)
        } else {
            "没有可定位的文件".to_owned()
        };
        info(state, message);
        return;
    }
    let paths = targets.paths();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    page.locate_in_flight = true;
    page.locate_done = Some(Arc::new(Mutex::new(done_rx)));
    let ctx = ctx.clone();
    let cmd_tx = cmd_tx.clone();
    let _ = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-queue-locate".to_owned())
        .spawn(move || {
            let outcome = reveal_many(&paths);
            let text = locate_notice_text(&targets, &outcome);
            let level = locate_notice_level(&targets, &outcome);
            let _ = cmd_tx.send(locate_result_command(level, anchor, text));
            // 完成信号（发送失败也不影响：线程结束时通道断开同样被视为完成）。
            let _ = done_tx.send(());
            ctx.request_repaint();
        });
}

/// 定位完成的回填命令：有触发控件（工具条「定位」/右键「定位输出」）时带锚点。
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

/// 已完成任务双击：用系统默认程序打开输出文件(Linux `xdg-open`)。
fn open_output_file(state: &mut AppState, path: &str) {
    let path = std::path::Path::new(path);
    if !path.is_file() {
        return;
    }
    if let Err(error) = spawn_default_program(path) {
        state.error(format!("打开输出文件失败：{error}"));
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

#[cfg(all(not(unix), not(windows)))]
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
    state: &AppState,
) {
    // 快照任务名 → Tab 标题（新建 Tab 立即显示任务名，重命名即时刷新）。
    page.log_view.sync_task_names(
        snapshot
            .tasks
            .iter()
            .map(|task| (task.id.as_str(), task.name.as_str())),
    );
    let was_open = page.log_was_open;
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
    let _outcome = queue_view_params::show(ctx, *theme, &mut page.params_view, task);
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
        for (show_latest_log, expect) in [(true, true), (false, false)] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(420.0, 200.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render_task_bottom_line(ui, &theme, &latest, egui::Color32::WHITE, show_latest_log);
            });
            let texts = collect_texts(&output);
            output.textures_delta.clear();
            assert_eq!(
                texts.iter().any(|text| text.contains("frame= 200")),
                expect,
                "show_latest_log={show_latest_log} 时最新日志显隐不符合预期：{texts:?}"
            );
        }
        // 断开任务行内不重复提示/日志（提示由页面固定横条负责）。
        let mut disconnected = task("c", QueueTaskState::Running);
        disconnected.disconnected = true;
        disconnected.latest_log = Some("frame= 300".to_owned());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(420.0, 200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            render_task_bottom_line(ui, &theme, &disconnected, egui::Color32::WHITE, true);
        });
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(!texts.iter().any(|text| text.contains("frame= 300")));
        assert!(!texts.iter().any(|text| text == DISCONNECTED_HINT));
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
        let targets = classify_locate_targets(&snapshot, &ids, exists);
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
        let targets = classify_locate_targets(&snapshot, &["a".to_owned()], |_| false);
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
        let text = locate_notice_text(&targets, &outcome);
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
        let ok_text = locate_notice_text(&ok_targets, &ok_outcome);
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
            ctx.memory(|memory| memory.focused().is_some()),
            "点击行后表格应持有键盘焦点"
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
        start_locate(
            &mut state,
            &ctx,
            &mut page,
            &snapshot,
            Vec::new(),
            &cmd_tx,
            Some(anchor),
        );
        let notice = state.notifications.back().expect("未选择任务时应提示");
        assert_eq!(notice.anchor, Some(anchor));
        // 无锚点路径（例如内部调用）保持普通通知。
        start_locate(
            &mut state,
            &ctx,
            &mut page,
            &snapshot,
            Vec::new(),
            &cmd_tx,
            None,
        );
        assert_eq!(state.notifications.back().unwrap().anchor, None);
    }
}
