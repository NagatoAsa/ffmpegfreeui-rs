//! 任务日志窗口：单窗口多任务 Tab / 显示模式 / 复制当前视图
//! 自动滚动到底部 / 语法高亮 / 性能计数器行。
//!
//! 复刻 3FUI `Form_v6_编码队列_任务日志` 与 6.6.0 的每任务日志窗口组（第一步：单窗多 Tab）：
//! - 每个任务一个 Tab（标题 + 关闭按钮）；重复打开同一任务只激活已有 Tab；
//! - 关闭当前 Tab 激活相邻 Tab（右邻优先），关闭最后一个 Tab 关闭窗口；
//! - 每个 Tab 独立保存显示模式 / 自动滚动 / 渲染缓存 / 滚动位置（`ScrollArea` id 按任务区分）；
//! - 只显示日志条目的原始文本（3FUI `获取日志条目显示文本` 仅去掉 CR/LF，不添加时间/阶段前缀）；
//! - 「当前阶段输出」按当前步骤显示名精确过滤，阶段变化时强制重载；
//! - 日志行按 `FFmpeg输出语法高亮器_v6` 的 token 规则多色渲染（错误/警告整行优先）；
//! - 日志视图默认虚拟化（只布局可见行，固定行高、长行横向滚动），工具栏「选择文本」
//!   切换为整块可选文本（跨行选择 + Ctrl+C，同一套着色；选择模式暂停自动滚动）；
//! - 底部性能计数器按设置显示，文案对齐 3FUI（无进程/不可用/CPU+RAM+GPU）；
//! - 「导出日志」把当前 Tab、当前显示模式过滤后的文本写入 UTF-8 文件，内容与
//!   「复制当前视图」同源(`log_text`)；空日志不创建文件，失败经窗口提示展示；
//! - 活动 Tab 无日志数据时返回加载请求(`LogWindowOutcome::load_requests`)，不阻塞 UI。

use crate::time::Duration;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::time::Instant;

mod log_view;

use eframe::egui;
use ffmpegfreeui_rs_core::queue::log::{ColorSpan, highlight_spans};

use crate::file_picker::{FilePicker, FilePickerAction};
#[cfg(not(target_arch = "wasm32"))]
use crate::native_picker;
use crate::pages::queue::{
    PERFORMANCE_NO_PROCESS, PERFORMANCE_UNAVAILABLE, QueueLogEntryUi, QueueLogLevel, QueueLogUi,
    QueuePerformanceUi,
};
use crate::remote::browser::{CopyFeedback, CopyProgress};
use crate::theme::Theme;
use crate::widgets;
use log_view::{LogView, LogViewMode};

/// 浏览器会话代次：登出/401 后由 `QueueBridgeHttp` 递增；队列页据此重置日志窗
/// 每 Tab 的加载标记/缓存，使重登后重新 POST 订阅。
static LOG_SESSION_GENERATION: AtomicU64 = AtomicU64::new(0);

/// 标记浏览器会话结束（登出/401）：日志窗的加载标记与缓存需要在下次渲染时重置。
pub fn invalidate_session_log_state() {
    LOG_SESSION_GENERATION.fetch_add(1, Ordering::Release);
}

/// 当前日志会话代次（队列页与测试用）。
#[must_use]
pub fn session_generation() -> u64 {
    LOG_SESSION_GENERATION.load(Ordering::Acquire)
}

/// 是否渲染日志窗口底部的性能计数器行。
///
/// Web 端恒隐藏（服务端 DTO 无性能字段），原生仍按 `queue.log_performance` 显示。
#[must_use]
pub fn performance_counters_visible(requested: bool, on_web: bool) -> bool {
    requested && !on_web
}

/// 日志显示模式（对应 3FUI 任务日志窗口「显示模式」下拉）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogDisplayMode {
    /// 全部输出。
    All,
    /// 最新输出不含进度（3FUI 默认）。
    #[default]
    NonProgress,
    /// 仅错误信息。
    ErrorsOnly,
    /// 当前阶段输出。
    CurrentStage,
    /// 进度日志（3FUI 6.6.2 新增第 5 项）。
    Progress,
}

impl LogDisplayMode {
    /// 下拉候选（含顺序）。
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::NonProgress,
        Self::ErrorsOnly,
        Self::CurrentStage,
        Self::Progress,
    ];

    /// 中文标签（`Form_v6_编码队列_任务日志.Designer.vb` 原文）。
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "全部输出",
            Self::NonProgress => "最新输出（不含进度）",
            Self::ErrorsOnly => "仅错误信息",
            Self::CurrentStage => "当前阶段输出",
            Self::Progress => "进度日志",
        }
    }

    /// 由标签恢复（下拉框用）。
    pub fn from_label(label: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|mode| mode.label() == label)
            .unwrap_or_default()
    }

    /// 是否保留该类别条目（`CurrentStage` 需要当前步骤显示名做等值过滤）。
    pub fn keeps(self, entry: &QueueLogEntryUi, current_stage: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::NonProgress => entry.level != QueueLogLevel::Progress,
            Self::ErrorsOnly => entry.is_error || entry.level == QueueLogLevel::Error,
            Self::Progress => entry.level == QueueLogLevel::Progress,
            Self::CurrentStage => {
                let Some(stage) = current_stage.filter(|stage| !stage.is_empty()) else {
                    return false;
                };
                entry.stage == stage
            }
        }
    }
}

/// 已格式化的日志行（渲染缓存）。
#[derive(Debug, Clone)]
pub struct LogLineView {
    /// 原始文本（3FUI 只显示 `条目.文本`，不添加时间/阶段前缀）。
    pub text: String,
    /// 条目时间文本（`HH:MM:SS`；随行缓存保留，不参与显示前缀）。
    pub time_text: String,
    /// 条目阶段显示名（随行缓存保留，不参与显示前缀）。
    pub stage: String,
    /// 行颜色（错误红 / 警告黄 / 系统蓝 / 普通）。
    pub color: egui::Color32,
    /// 是否为错误行。
    pub is_error: bool,
    /// 语法高亮片段（字节偏移；来自 `core::queue::log::highlight_spans`）。
    pub spans: Vec<ColorSpan>,
}

/// 单个任务日志 Tab 的局部状态（缓存 / 显示模式 / 滚动跟随 Tab）。
#[derive(Debug, Clone)]
pub struct LogTab {
    /// 任务 id。
    task_id: String,
    /// Tab 标题（任务名；为空时回退任务 id）。
    title: String,
    /// 显示模式（每 Tab 独立回显）。
    pub mode: LogDisplayMode,
    /// 是否自动滚动到底部（每 Tab 独立）。
    pub auto_scroll: bool,
    /// 复制按钮反馈时间（短暂显示「已复制」）。
    copied_at: Option<Instant>,
    /// 缓存：上次重建时的数据版本。
    cached_version: u64,
    /// 缓存：上次重建时的结构版本。
    cached_structure_version: u64,
    /// 缓存：上次重建时的显示模式。
    cached_mode: Option<LogDisplayMode>,
    /// 缓存：上次重建时的当前阶段名。
    cached_stage: Option<String>,
    /// 缓存：上次重建时的主题（主题切换同时刷新行颜色与语法高亮色）。
    cached_theme: Option<Theme>,
    /// 缓存：已格式化的行。
    cached_lines: Vec<LogLineView>,
    /// 日志文本视图（虚拟化 / 选择模式 / 行缓存）。
    view: LogView,
    /// 是否已发送过日志加载请求（避免切换 Tab 后每帧重复请求）。
    load_requested: bool,
}

impl LogTab {
    fn new(task_id: String) -> Self {
        Self {
            task_id,
            title: String::new(),
            mode: LogDisplayMode::default(),
            auto_scroll: true,
            copied_at: None,
            cached_version: u64::MAX,
            cached_structure_version: u64::MAX,
            cached_mode: None,
            cached_stage: None,
            cached_theme: None,
            cached_lines: Vec::new(),
            view: LogView::default(),
            load_requested: false,
        }
    }

    /// 任务 id。
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// Tab 显示标题（无任务名时回退任务 id）。
    pub fn display_title(&self) -> &str {
        if self.title.is_empty() {
            &self.task_id
        } else {
            &self.title
        }
    }

    /// 以 `title` 更新标题（空标题忽略）。
    fn set_title(&mut self, title: &str) {
        if !title.is_empty() {
            self.title = title.to_owned();
        }
    }

    /// 当前 Tab 已缓存的行数。
    pub fn line_count(&self) -> usize {
        self.cached_lines.len()
    }

    /// 失效渲染缓存。
    ///
    /// 选择模式已冻结日志快照：保留 `cached_lines` 与整块可选内容（避免选区失效），
    /// 只把 `cached_*` 置脏；退出选择模式后由 [`Self::set_selectable`] 的 dirty 标记
    /// 在下一帧按最新设置/日志整体重建。
    fn invalidate(&mut self) {
        self.cached_version = u64::MAX;
        self.cached_structure_version = u64::MAX;
        self.cached_mode = None;
        self.cached_stage = None;
        self.cached_theme = None;
        if self.view.is_selectable() {
            return;
        }
        self.cached_lines.clear();
        self.view.reset_lines();
    }

    /// 会话结束（登出/401）：清掉加载标记与缓存行，保留 Tab 本身，使重登后
    /// `show_inner` 重新发出 `load_requests` 并重新 POST 订阅。
    fn reset_for_session(&mut self) {
        self.load_requested = false;
        self.cached_version = u64::MAX;
        self.cached_structure_version = u64::MAX;
        self.cached_mode = None;
        self.cached_stage = None;
        self.cached_theme = None;
        self.cached_lines.clear();
        self.view.reset_lines();
    }

    /// 切换「选择文本」模式。
    ///
    /// - 进入：视图在下一次渲染时按**当时**的 `cached_lines` 冻结整块文本；
    /// - 退出：释放冻结快照并置 dirty，下一帧 `rebuild` 拉取冻结期间新增的最新日志
    ///   （虚拟化恢复实时刷新与原有滚动位置）。
    fn set_selectable(&mut self, selectable: bool) {
        if self.view.is_selectable() == selectable {
            return;
        }
        self.view.set_mode(if selectable {
            LogViewMode::Selectable
        } else {
            LogViewMode::Virtualized
        });
        if !selectable {
            self.cached_version = u64::MAX;
            self.cached_structure_version = u64::MAX;
        }
    }

    /// 手动复制反馈。
    fn mark_copied(&mut self) {
        self.copied_at = Some(Instant::now());
    }

    /// 按当前日志数据/显示模式/阶段/主题重建渲染缓存。
    fn rebuild(&mut self, log: Option<&QueueLogUi>, stage: Option<&str>, theme: Theme) {
        let stage_owned = stage.map(str::to_owned);
        let rebuild = self.cached_mode != Some(self.mode)
            || self.cached_stage != stage_owned
            || self.cached_theme != Some(theme)
            || log.is_some_and(|log| {
                log.version != self.cached_version
                    || log.structure_version != self.cached_structure_version
            });
        if !rebuild {
            return;
        }
        let mut lines = Vec::new();
        if let Some(log) = log {
            lines.reserve(log.entries.len());
            for entry in &log.entries {
                if !self.mode.keeps(entry, stage) {
                    continue;
                }
                lines.push(LogLineView {
                    text: entry.text.clone(),
                    time_text: entry.time_text.clone(),
                    stage: entry.stage.clone(),
                    color: log_line_color(theme, entry),
                    is_error: entry.is_error || entry.level == QueueLogLevel::Error,
                    spans: highlight_spans(&entry.text),
                });
            }
        }
        self.cached_lines = lines;
        self.view.reset_lines();
        self.cached_version = log.map_or(u64::MAX, |log| log.version);
        self.cached_structure_version = log.map_or(u64::MAX, |log| log.structure_version);
        self.cached_mode = Some(self.mode);
        self.cached_stage = stage_owned;
        self.cached_theme = Some(theme);
    }
}

/// 日志窗口页面局部状态（仅本窗口使用）。
///
/// 由单任务扩展为「单窗口 + 多任务 Tab」；`open` / `open_task` / `show_notice` /
/// `close` 保持既有语义，`task_id` 返回当前激活任务（旧单任务 API 迁移点）。
#[derive(Debug, Clone, Default)]
pub struct LogWindowState {
    /// 窗口是否打开。
    pub open: bool,
    /// 已打开的任务 Tab（按打开顺序）。
    tabs: Vec<LogTab>,
    /// 当前激活 Tab 下标（`tabs` 为空时无意义）。
    active: usize,
    /// 状态提示文本（无 Tab 时作为空状态显示；有 Tab 时显示在工具行下方，用于
    /// 「导出日志」成功/失败/空日志反馈）。
    pub notice: Option<String>,
    /// 内置保存选择器（仅强制自研策略/无头/容器模式使用；桌面默认仍用系统原生保存对话框）。
    file_picker: Option<FilePicker>,
    /// 保存选择器对应的任务 id（确认后按任务写当前日志缓存）。
    export_task: Option<String>,
    /// 浏览器异步剪贴板待确认状态：成功后才把原 Tab 标记「已复制」，失败只报失败。
    copy_feedback: CopyFeedback,
    /// 发起复制的任务 id（多 Tab 时结果回填到原 Tab）。
    copy_feedback_task: Option<String>,
}

impl LogWindowState {
    /// 打开指定任务的日志：已打开则只激活，否则新增 Tab 并激活（返回是否新建）。
    pub fn open_task(&mut self, task_id: impl Into<String>) -> bool {
        self.open_tab(task_id.into(), None)
    }

    /// 同 [`Self::open_task`]，同时给出 Tab 标题（任务名未知时稍后由快照补全）。
    pub fn open_task_with_title(
        &mut self,
        task_id: impl Into<String>,
        title: impl Into<String>,
    ) -> bool {
        self.open_tab(task_id.into(), Some(title.into()))
    }

    fn open_tab(&mut self, task_id: String, title: Option<String>) -> bool {
        self.open = true;
        self.notice = None;
        if let Some(index) = self.tabs.iter().position(|tab| tab.task_id == task_id) {
            if let Some(title) = title.as_deref() {
                self.tabs[index].set_title(title);
            }
            self.active = index;
            false
        } else {
            let mut tab = LogTab::new(task_id);
            if let Some(title) = title.as_deref() {
                tab.set_title(title);
            }
            self.tabs.push(tab);
            self.active = self.tabs.len() - 1;
            true
        }
    }

    /// 打开空状态（未选择任务 / 多选不显示日志 / 任务已移除）。
    ///
    /// 已有 Tab 时保留 Tab（空态仅在无 Tab 时显示），避免清掉用户已经打开的多任务日志。
    pub fn show_notice(&mut self, message: impl Into<String>) {
        self.notice = Some(message.into());
        self.open = true;
    }

    /// 关闭整个窗口（右上角 X；清空 Tab 与空态）。
    pub fn close(&mut self) {
        self.open = false;
        self.tabs.clear();
        self.active = 0;
        self.notice = None;
        self.file_picker = None;
        self.export_task = None;
        self.copy_feedback = CopyFeedback::default();
        self.copy_feedback_task = None;
    }

    /// 会话结束（登出/401）：清掉每个 Tab 的加载标记/缓存行与导出/选择器临时态，
    /// 保留已打开 Tab/窗口（401 保留 page、登出后重新进入队列页可继续查看并重新订阅）。
    pub fn reset_for_session(&mut self) {
        for tab in &mut self.tabs {
            tab.reset_for_session();
        }
        self.notice = None;
        self.file_picker = None;
        self.export_task = None;
        self.copy_feedback = CopyFeedback::default();
        self.copy_feedback_task = None;
    }

    /// 当前激活 Tab 是否已发送加载请求（测试/诊断用）。
    #[must_use]
    pub fn active_load_requested(&self) -> bool {
        self.active_tab().is_some_and(|tab| tab.load_requested)
    }

    /// 关闭当前激活 Tab；返回被关闭的任务 id（无 Tab 时 `None`）。
    pub fn close_active_tab(&mut self) -> Option<String> {
        let index = self.active_index()?;
        self.close_tab_at(index)
    }

    /// 按任务 id 关闭 Tab；返回被关闭的任务 id（不存在时 `None`）。
    pub fn close_tab(&mut self, task_id: &str) -> Option<String> {
        let index = self.tabs.iter().position(|tab| tab.task_id == task_id)?;
        self.close_tab_at(index)
    }

    /// 关闭指定下标 Tab：关闭最后一个时关闭窗口；否则激活相邻 Tab（右邻优先）。
    fn close_tab_at(&mut self, index: usize) -> Option<String> {
        if index >= self.tabs.len() {
            return None;
        }
        let tab = self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.close();
        } else if self.active > index {
            self.active -= 1;
        } else if self.active == index {
            // 被关闭的就是激活 Tab：优先激活右邻，没有右邻则回退左邻。
            self.active = index.min(self.tabs.len() - 1);
        }
        Some(tab.task_id)
    }

    /// 激活指定任务 Tab；不存在时返回 `false`。
    pub fn activate(&mut self, task_id: &str) -> bool {
        match self.tabs.iter().position(|tab| tab.task_id == task_id) {
            Some(index) => {
                self.active = index;
                self.notice = None;
                true
            }
            None => false,
        }
    }

    /// 已打开 Tab 列表。
    pub fn tabs(&self) -> &[LogTab] {
        &self.tabs
    }

    /// Tab 数量。
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// 当前激活 Tab 下标（无 Tab 时 `None`）。
    pub fn active_index(&self) -> Option<usize> {
        (!self.tabs.is_empty()).then_some(self.active)
    }

    /// 当前激活 Tab。
    pub fn active_tab(&self) -> Option<&LogTab> {
        self.tabs.get(self.active)
    }

    /// 当前激活 Tab（可变；测试/设置显示模式用）。
    pub fn active_tab_mut(&mut self) -> Option<&mut LogTab> {
        self.tabs.get_mut(self.active)
    }

    /// 当前激活任务 id。
    pub fn active_task_id(&self) -> Option<&str> {
        self.active_tab().map(LogTab::task_id)
    }

    /// 兼容旧单任务字段 `task_id`：当前激活任务 id。
    pub fn task_id(&self) -> Option<&str> {
        self.active_task_id()
    }

    /// 当前激活 Tab 的缓存行数（兼容旧 `line_count`）。
    pub fn line_count(&self) -> usize {
        self.active_tab().map_or(0, LogTab::line_count)
    }

    /// 标记某任务已发送日志加载请求（避免重复请求）。
    pub fn mark_load_requested(&mut self, task_id: &str) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.task_id == task_id) {
            tab.load_requested = true;
        }
    }

    /// 用快照任务名同步已打开 Tab 的标题（重命名即时更新；未知任务忽略）。
    pub fn sync_task_names<'a>(&mut self, names: impl Iterator<Item = (&'a str, &'a str)>) {
        let names: HashMap<&str, &str> = names.collect();
        for tab in &mut self.tabs {
            if let Some(name) = names.get(tab.task_id.as_str()) {
                tab.set_title(name);
            }
        }
    }

    /// 失效当前激活 Tab 的渲染缓存（兼容旧单任务 API）。
    pub fn invalidate(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.invalidate();
        }
    }

    /// 失效全部 Tab 的渲染缓存。
    pub fn invalidate_all(&mut self) {
        for tab in &mut self.tabs {
            tab.invalidate();
        }
    }

    /// 手动复制反馈（当前激活 Tab）。
    pub fn mark_copied(&mut self) {
        if let Some(tab) = self.active_tab_mut() {
            tab.mark_copied();
        }
    }
}

/// 窗口动作结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogWindowOutcome {
    /// 用户关闭整个窗口（本帧）。
    pub closed: bool,
    /// 本帧被关闭的单个 Tab（适配层据此发送 `CloseLogTask`；关闭最后一个 Tab 时
    /// 只返回 `closed`，由调用方发送 `CloseLog` 停止全部日志推送）。
    pub closed_tasks: Vec<String>,
    /// 需要请求日志数据的任务 id（激活 Tab 尚无快照数据；适配层发送 `RequestLog`）。
    pub load_requests: Vec<String>,
}

/// 窗口标题（3FUI：有任务 `任务日志 - 名称`，空状态 `编码队列任务日志`）。
fn window_title(state: &LogWindowState) -> String {
    match state.active_tab().map(LogTab::display_title) {
        Some(title) if !title.is_empty() => format!("任务日志 - {title}"),
        _ => "编码队列任务日志".to_owned(),
    }
}

/// 渲染任务日志窗口（单日志兼容入口；截图/演示与既有调用）。
///
/// - `log` 为单任务日志数据（`None` 时显示加载/空状态）；
/// - 关闭窗口返回 `closed = true`，调用方负责通知适配层 `CloseLog`。
pub fn show(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut LogWindowState,
    log: Option<&QueueLogUi>,
) -> LogWindowOutcome {
    // 兼容既有调用（截图/演示钩子）：默认显示全部阶段与性能计数器。
    show_with_context(ctx, theme, state, log, None, true)
}

/// 同 [`show`]，额外传入当前步骤显示名与性能计数器可见性（单日志兼容入口）。
pub fn show_with_context(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut LogWindowState,
    log: Option<&QueueLogUi>,
    current_stage: Option<&str>,
    show_performance: bool,
) -> LogWindowOutcome {
    show_inner(
        ctx,
        theme,
        state,
        |_| log,
        |_| current_stage,
        show_performance,
    )
}

/// 多任务 Tab 入口：按 task_id 查询日志与当前阶段（队列页使用）。
///
/// - `logs`：适配层快照中的按任务日志映射（未请求/尚无数据的任务不在其中）；
/// - `stages`：按任务 id 的当前步骤显示名（`CurrentStage` 模式精确过滤）；
/// - 活动 Tab 缺数据时通过 `load_requests` 通知调用方请求加载，不阻塞渲染。
pub fn show_with_logs(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut LogWindowState,
    logs: &HashMap<String, QueueLogUi>,
    stages: &HashMap<String, String>,
    show_performance: bool,
) -> LogWindowOutcome {
    show_inner(
        ctx,
        theme,
        state,
        |id| logs.get(id),
        |id| stages.get(id).map(String::as_str),
        show_performance,
    )
}

/// Web 日志窗口入口：静默隐藏性能计数器行（无额外说明）。
pub fn show_with_logs_web(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut LogWindowState,
    logs: &HashMap<String, QueueLogUi>,
    stages: &HashMap<String, String>,
) -> LogWindowOutcome {
    show_inner(
        ctx,
        theme,
        state,
        |id| logs.get(id),
        |id| stages.get(id).map(String::as_str),
        false,
    )
}

fn show_inner<'a, F, S>(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut LogWindowState,
    lookup: F,
    stage_lookup: S,
    show_performance: bool,
) -> LogWindowOutcome
where
    F: Fn(&str) -> Option<&'a QueueLogUi>,
    S: Fn(&str) -> Option<&'a str>,
{
    let mut outcome = LogWindowOutcome::default();
    if !state.open {
        return outcome;
    }
    // 浏览器异步剪贴板确认：仅完成后标记原 Tab「已复制」或显示失败通知。
    match state.copy_feedback.poll() {
        CopyProgress::Done(Ok(())) => {
            if let Some(task_id) = state.copy_feedback_task.take()
                && let Some(index) = state.tabs.iter().position(|tab| tab.task_id() == task_id)
            {
                state.tabs[index].mark_copied();
            }
        }
        CopyProgress::Done(Err(notice)) => {
            state.copy_feedback_task = None;
            state.notice = Some(notice);
        }
        CopyProgress::Pending => {}
    }
    // 3FUI 日志刷新计时器 500ms。
    ctx.request_repaint_after(Duration::from_millis(500));

    // 任务名同步到 Tab 标题（日志数据自带任务名时优先，保证演示/单日志入口也有标题）。
    for index in 0..state.tabs.len() {
        let task_id = state.tabs[index].task_id().to_owned();
        if let Some(log) = lookup(&task_id) {
            state.tabs[index].set_title(&log.task_name);
        }
    }

    // 只重建当前激活 Tab 的缓存；切换 Tab 时按各自缓存/版本独立重建。
    if let Some(index) = state.active_index() {
        let task_id = state.tabs[index].task_id().to_owned();
        let log = lookup(&task_id);
        let stage = stage_lookup(&task_id).filter(|stage| !stage.is_empty());
        // 选择模式已冻结日志快照：跳过 rebuild（不更新 cached_lines/version/theme），
        // 避免每帧 O(n) 高亮重建并使选区稳定；退出选择模式后置 dirty 一次性刷新。
        let frozen =
            state.tabs[index].view.is_selectable() && state.tabs[index].view.is_selection_frozen();
        if !frozen {
            state.tabs[index].rebuild(log, stage, theme);
        }
        if log.is_none() && !state.tabs[index].load_requested {
            state.tabs[index].load_requested = true;
            outcome.load_requests.push(task_id);
        }
    }

    let mut window_open = state.open;
    let title = window_title(state);
    let mut closed_tasks: Vec<String> = Vec::new();
    widgets::secondary_window(egui::Id::unique("ffmpegfreeui-rs-task-log-window"), title)
        .open(&mut window_open)
        // 3FUI `Form_v6_编码队列_任务日志` ClientSize 634×461（最小 650×500 为外框尺寸）。
        // 新增「导出日志」后工具行单行需要约 680 逻辑点内容宽，显式加宽到 720
        // （高度保持 461），避免 egui 因内容最小宽自动撑宽导致窗口尺寸不确定。
        .fixed_size(egui::vec2(720.0, 461.0))
        .resizable(false)
        .show(ctx, |ui| {
            // ---- Tab 栏（横向滚动，避免多任务时换行挤压内容区） ----
            if !state.tabs.is_empty() {
                let mut activate: Option<usize> = None;
                let mut close: Option<usize> = None;
                egui::ScrollArea::horizontal()
                    .id_salt("task-log-tabs")
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            for index in 0..state.tabs.len() {
                                let active = index == state.active;
                                let (clicked, closed) = tab_header(
                                    ui,
                                    theme,
                                    state.tabs[index].display_title(),
                                    active,
                                    state.tabs[index].task_id(),
                                );
                                if clicked {
                                    activate = Some(index);
                                }
                                if closed {
                                    close = Some(index);
                                }
                            }
                        });
                    });
                if let Some(index) = activate {
                    state.active = index;
                    state.notice = None;
                }
                if let Some(index) = close {
                    let last = state.tabs.len() == 1;
                    if let Some(task_id) = state.close_tab_at(index)
                        && !last {
                            closed_tasks.push(task_id);
                        }
                }
            }
            ui.add_space(4.0);

            // ---- 工具行（显示模式 / 自动滚动 / 选择文本 / 复制当前视图；随激活 Tab 独立） ----
            if let Some(index) = state.active_index() {
                ui.horizontal(|ui| {
                    let mut mode = state.tabs[index].mode;
                    let mut mode_label = mode.label().to_owned();
                    let mode_response = widgets::combo_field(
                        ui,
                        "log-mode",
                        &mut mode_label,
                        &LogDisplayMode::ALL.map(LogDisplayMode::label),
                        190.0,
                        Some("显示模式：全部 / 不含进度 / 仅错误信息 / 当前阶段 / 进度"),
                    );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("log.mode", mode_response.rect);
                    let mode_changed = mode_response.changed();
                    if mode_changed {
                        mode = LogDisplayMode::from_label(&mode_label);
                    }
                    if mode != state.tabs[index].mode {
                        state.tabs[index].mode = mode;
                        state.tabs[index].invalidate();
                    }
                    ui.add_space(8.0);
                    let mut auto_scroll = state.tabs[index].auto_scroll;
                    let auto_scroll_resp = widgets::switch_field(
                        ui,
                        "log-auto-scroll",
                        &mut auto_scroll,
                        "自动滚动到底部",
                    );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("log.auto_scroll", auto_scroll_resp.rect);
                    let _ = auto_scroll_resp
                        .on_hover_text("新日志到达时自动滚动到底部；选择文本时暂停滚动（切回虚拟化后恢复）");
                    if auto_scroll != state.tabs[index].auto_scroll {
                        state.tabs[index].auto_scroll = auto_scroll;
                    }
                    ui.add_space(8.0);
                    // 虚拟化（默认）/ 选择模式切换：选择模式用单个可选 Label 承载整块日志。
                    let selectable = state.tabs[index].view.is_selectable();
                    let select_resp = widgets::secondary_button(
                        ui,
                        if selectable { "退出选择" } else { "选择文本" },
                    );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("log.select", select_resp.rect);
                    let select_clicked = select_resp.clicked();
                    let _ = select_resp.on_hover_text(
                        "选择文本：整块日志可选择（可跨行选择，Ctrl+C 复制）；选择模式下自动滚动暂停",
                    );
                    if select_clicked {
                        state.tabs[index].set_selectable(!selectable);
                    }
                    ui.add_space(8.0);
                    let copied_recently = state.tabs[index]
                        .copied_at
                        .is_some_and(|at| at.elapsed() < Duration::from_millis(1200));
                    let copy_resp = widgets::secondary_button(
                        ui,
                        if copied_recently {
                            "已复制"
                        } else {
                            "复制当前视图"
                        },
                    );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("log.copy", copy_resp.rect);
                    if copy_resp.clicked() {
                        let text = log_text(&state.tabs[index].cached_lines);
                        let task_id = state.tabs[index].task_id().to_owned();
                        match state.copy_feedback.begin(ctx, &text) {
                            CopyProgress::Done(Ok(())) => state.tabs[index].mark_copied(),
                            CopyProgress::Done(Err(notice)) => state.notice = Some(notice),
                            CopyProgress::Pending => {
                                state.copy_feedback_task = Some(task_id);
                            }
                        }
                    }
                    ui.add_space(8.0);
                    let export_resp = widgets::secondary_button(ui, "导出日志")
                        .on_hover_text(
                            "把当前显示模式过滤后的日志保存为 UTF-8 文本文件（内容与复制一致）",
                        );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("log.export", export_resp.rect);
                    if export_resp.clicked() {
                        #[cfg(not(target_arch = "wasm32"))]
                        let title = state.tabs[index].display_title().to_owned();
                        let text = log_text(&state.tabs[index].cached_lines);
                        if text.is_empty() {
                            // 空日志不弹保存对话框、不创建空文件。
                            state.notice = Some(LogExportError::Empty.notice());
                        }
                        #[cfg(target_arch = "wasm32")]
                        if !text.is_empty() {
                            // 浏览器导出：经 BrowserOps 下载服务端日志文本（`task-<id>-log.txt`，
                            // 与服务器 Content-Disposition 一致；不打开保存选择器）。
                            let task_id = state.tabs[index].task_id().to_owned();
                            state.notice = Some(
                                match crate::remote::browser::download_task_log(&task_id) {
                                    Ok(()) => "已开始下载日志".to_owned(),
                                    Err(error) => format!("导出日志失败：{error}"),
                                },
                            );
                        }
                        #[cfg(not(target_arch = "wasm32"))]
                        if !text.is_empty() && !native_picker::system_picker_available() {
                            // 无头/容器/强制自研模式：打开内置保存选择器，不调用 rfd/Portal。
                            open_internal_export_picker(state, index);
                            state.notice = Some("请选择保存位置与文件名".to_owned());
                        } else if !text.is_empty()
                            && let Some(path) = native_picker::save_file(
                                "导出任务日志",
                                &[("文本文档", &["txt"])],
                                &export_file_name(&title),
                            )
                        {
                            let result =
                                export_log_file(&path, &state.tabs[index].cached_lines);
                            state.notice = Some(match result {
                                Ok(()) => format!("已导出日志：{}", path.display()),
                                Err(error) => error.notice(),
                            });
                        }
                    }
                });
                if state.tabs[index].view.is_selectable()
                    && state.tabs[index].view.is_selection_frozen()
                    && !state.tabs[index].cached_lines.is_empty()
                {
                    // 冻结提示（中性文案，不新增弹窗）：仅在「选择模式且已实际冻结
                    // 非空日志」时提示；空日志/尚未冻结时不显示误导性的「已冻结」。
                    ui.add_space(2.0);
                    widgets::wrapped_label(
                        ui,
                        "已冻结选择时的日志；退出选择后更新",
                        theme.text_secondary,
                        theme.font_small,
                    );
                }
                // 有 Tab 时的状态提示（导出成功/失败/空日志；与无 Tab 空状态共用 notice）。
                if let Some(notice) = state.notice.as_deref() {
                    ui.add_space(2.0);
                    widgets::wrapped_label(ui, notice, theme.text_secondary, theme.font_small);
                }
            } else if let Some(notice) = state.notice.as_deref() {
                widgets::wrapped_label(ui, notice, theme.text_secondary, theme.font_body);
            }

            // ---- 性能计数器行（3FUI `MB_任务性能计数器`，按设置显隐） ----
            if show_performance {
                let performance = state
                    .active_tab()
                    .and_then(|tab| lookup(tab.task_id()))
                    .map(|log| log.performance.clone());
                ui.add_space(2.0);
                let text = performance_text(&performance.unwrap_or_else(|| QueuePerformanceUi {
                    process_text: PERFORMANCE_NO_PROCESS.to_owned(),
                    ..QueuePerformanceUi::default()
                }));
                ui.label(
                    egui::RichText::new(text)
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
            }
            ui.add_space(4.0);
            ui.separator();

            // ---- 日志内容（当前激活 Tab） ----
            let Some(index) = state.active_index() else {
                return;
            };
            let task_id = state.tabs[index].task_id().to_owned();
            let log = lookup(&task_id);
            if log.is_none() {
                ui.add_space(4.0);
                widgets::wrapped_label(
                    ui,
                    "正在加载任务日志…",
                    theme.text_secondary,
                    theme.font_body,
                );
                return;
            }
            let tab = &mut state.tabs[index];
            if tab.cached_lines.is_empty() && log.is_some_and(|log| log.entries.is_empty()) {
                ui.add_space(4.0);
                widgets::wrapped_label(ui, "该任务暂无日志", theme.text_secondary, theme.font_body);
                return;
            }

            // 滚动区 id 按任务区分：每个 Tab 保留自己的滚动位置；视图模式再派生不同
            // 后缀，选择模式不会清掉虚拟化模式的滚动位置（切回即恢复）。
            tab.view.show(
                ui,
                theme,
                &tab.cached_lines,
                tab.auto_scroll,
                ("task-log-scroll", task_id.as_str()),
            );
        });

    // 内置保存选择器（仅强制自研策略/无头/容器模式打开）。
    if let Some(mut picker) = state.file_picker.take() {
        match picker.show(ctx, &theme) {
            FilePickerAction::Open => state.file_picker = Some(picker),
            FilePickerAction::Cancelled => {
                state.export_task = None;
            }
            FilePickerAction::Confirmed(outcome) => {
                let task_id = state.export_task.take();
                if let (Some(task_id), Some(path)) = (task_id, outcome.paths.into_iter().next())
                    && let Some(index) = state.tabs.iter().position(|tab| tab.task_id() == task_id)
                {
                    let notice = match export_log_file(&path, &state.tabs[index].cached_lines) {
                        Ok(()) => format!("已导出日志：{}", path.display()),
                        Err(error) => error.notice(),
                    };
                    state.notice = Some(notice);
                }
            }
        }
    }

    // Esc 关闭日志窗口（标准对话框行为；3FUI 任务日志窗体同样可按 Esc 关闭）。
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        window_open = false;
    }
    if !window_open {
        // 右上角 X：关闭整个窗口（行为与旧单任务窗口一致）。
        state.close();
        closed_tasks.clear();
        outcome.closed = true;
    } else if !state.open {
        // 关闭了最后一个 Tab：窗口随之关闭，调用方发送 `CloseLog`。
        outcome.closed = true;
    }
    if outcome.closed {
        // 窗口已关闭：同帧的加载请求无意义（不再向适配层请求日志）。
        outcome.load_requests.clear();
    }
    outcome.closed_tasks = closed_tasks;
    outcome
}

/// 无头/容器/强制自研模式：打开内置保存选择器并记录目标任务（不调用 rfd）。
#[cfg(not(target_arch = "wasm32"))]
fn open_internal_export_picker(state: &mut LogWindowState, index: usize) {
    let Some((task_id, title)) = state
        .tabs
        .get(index)
        .map(|tab| (tab.task_id().to_owned(), tab.display_title().to_owned()))
    else {
        return;
    };
    state.export_task = Some(task_id);
    state.file_picker = Some(FilePicker::new_save(
        FilePicker::default_start_dir(),
        export_file_name(&title),
    ));
}

/// 单个 Tab：标题（点击激活）+ `×` 关闭按钮；返回 `（是否点击标题, 是否点击关闭）`。
fn tab_header(
    ui: &mut egui::Ui,
    theme: Theme,
    title: &str,
    active: bool,
    task_id: &str,
) -> (bool, bool) {
    #[cfg(not(feature = "e2e"))]
    let _ = task_id;
    let title = widgets::ellipsize(
        ui,
        title,
        220.0,
        Some(egui::FontId::proportional(theme.font_small)),
    );
    let fill = if active {
        theme.tab_item_selected_bg
    } else {
        theme.tab_strip_bg
    };
    let text_color = if active {
        theme.tab_text_selected
    } else {
        theme.tab_text
    };
    let mut clicked = false;
    let mut closed = false;
    egui::Frame::NONE
        .fill(fill)
        .corner_radius(theme.corner_sm())
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let label = ui.add(
                    egui::Label::new(
                        egui::RichText::new(title)
                            .size(theme.font_small)
                            .color(text_color),
                    )
                    .sense(egui::Sense::click()),
                );
                if label.clicked() {
                    clicked = true;
                }
                #[cfg(feature = "e2e")]
                crate::e2e::record_control(&format!("log.tab.{task_id}"), label.rect);
                #[cfg(feature = "e2e")]
                if active {
                    crate::e2e::record_control(&format!("log.active.{task_id}"), label.rect);
                }
                if label.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let close = ui.add(
                    egui::Label::new(egui::RichText::new("×").size(theme.font_small).color(
                        if active {
                            theme.tab_text_selected
                        } else {
                            theme.text_weak
                        },
                    ))
                    .sense(egui::Sense::click()),
                );
                if close.clicked() {
                    closed = true;
                }
                #[cfg(feature = "e2e")]
                crate::e2e::record_control(&format!("log.tab_close.{task_id}"), close.rect);
                if close.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
            });
        });
    (clicked, closed)
}

/// 日志行颜色：错误红、警告黄、系统蓝、进度弱化、普通文字（整行优先级）。
pub fn log_line_color(theme: Theme, entry: &QueueLogEntryUi) -> egui::Color32 {
    if entry.is_error || entry.level == QueueLogLevel::Error {
        return theme.error;
    }
    if is_warning_text(&entry.text) {
        return theme.warning;
    }
    match entry.level {
        QueueLogLevel::System => theme.accent,
        QueueLogLevel::Progress => theme.text_weak,
        QueueLogLevel::Output | QueueLogLevel::Error => theme.text,
    }
}

/// 警告行判定（3FUI 语法高亮：warning/deprecated 黄）。
pub fn is_warning_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("warning") || lower.contains("deprecated")
}

/// 复制当前视图文本（3FUI：TextBox 内容，无末尾换行）。
pub fn log_text(lines: &[LogLineView]) -> String {
    lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 导出文件默认名后缀（3FUI 无此功能，按任务名 + 中文后缀命名）。
#[cfg(not(target_arch = "wasm32"))]
const EXPORT_FILE_SUFFIX: &str = "-日志.txt";

/// 默认文件名中任务名的最大字符数（避免超过常见文件系统 255 字节的文件名上限：
/// 80 个 CJK 字符 ≈ 240 字节，加 `-日志.txt` 仍在限内）。
#[cfg(not(target_arch = "wasm32"))]
const EXPORT_FILE_STEM_MAX_CHARS: usize = 80;

/// 导出文件默认名：任务名（安全字符）+ `-日志.txt`。
///
/// 安全字符规则与仓库其它导出/预设一致：Windows 非法文件名字符
/// (`<>:"/\|?*`)与控制字符替换为 `_`，首尾空白/句点清理；任务名为空或全部
/// 被清理时回退 `任务日志.txt`，过长时截断（保留文件系统可用性）。
#[cfg(not(target_arch = "wasm32"))]
fn export_file_name(task_title: &str) -> String {
    let mut stem: String = task_title
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    // Windows 不接受文件名以空格/句点结尾；同时避免生成隐藏文件（首尾句点）。
    stem = stem
        .trim_matches(|ch: char| ch.is_whitespace() || ch == '.')
        .to_owned();
    if stem.is_empty() {
        return "任务日志.txt".to_owned();
    }
    if stem.chars().count() > EXPORT_FILE_STEM_MAX_CHARS {
        stem = stem.chars().take(EXPORT_FILE_STEM_MAX_CHARS).collect();
        stem = stem
            .trim_end_matches(|ch: char| ch.is_whitespace() || ch == '.')
            .to_owned();
    }
    format!("{stem}{EXPORT_FILE_SUFFIX}")
}

/// 日志导出失败原因（映射为窗口提示文案，不 panic）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum LogExportError {
    /// 当前视图没有任何日志文本（不创建空文件）。
    Empty,
    /// 写文件失败（保留系统错误文本）。
    Write(String),
}

impl LogExportError {
    /// 窗口提示文案（中文）。
    fn notice(&self) -> String {
        match self {
            Self::Empty => "当前视图没有可导出的日志".to_owned(),
            Self::Write(error) => format!("导出日志失败：{error}"),
        }
    }
}

/// 把当前视图日志写入 `path`(UTF-8)。
///
/// 内容与「复制当前视图」完全同源([`log_text`])：行间 `\n`、无末尾换行；空日志
/// 返回 [`LogExportError::Empty`] 且不创建文件。
fn export_log_file(path: &Path, lines: &[LogLineView]) -> Result<(), LogExportError> {
    let text = log_text(lines);
    if text.is_empty() {
        return Err(LogExportError::Empty);
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (path, text);
        Err(LogExportError::Write("无法写入本机文件".to_owned()))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::fs::write(path, text.as_bytes())
            .map_err(|error| LogExportError::Write(error.to_string()))
    }
}

/// 性能计数器行文本：3FUI 原文「当前任务没有活动进程」/「任务性能计数器不可用」/
/// `CPU x.x%   |   RAM rssM / commitM   |   GPU --`。
pub fn performance_text(performance: &QueuePerformanceUi) -> String {
    if performance.process_text == PERFORMANCE_NO_PROCESS {
        return "当前任务没有活动进程".to_owned();
    }
    if performance.process_text == PERFORMANCE_UNAVAILABLE {
        return "任务性能计数器不可用".to_owned();
    }
    let cpu = performance
        .cpu_percent
        .map(|value| format!("{value:.1}%"))
        .unwrap_or_else(|| "--".to_owned());
    let memory = if performance.memory_text.is_empty() {
        "--"
    } else {
        performance.memory_text.as_str()
    };
    let gpu = if performance.gpu_text.is_empty() {
        "--"
    } else {
        performance.gpu_text.as_str()
    };
    format!("CPU {cpu}   |   RAM {memory}   |   GPU {gpu}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(level: QueueLogLevel, text: &str, stage: &str) -> QueueLogEntryUi {
        QueueLogEntryUi {
            time_text: "12:00:00".to_owned(),
            stage: stage.to_owned(),
            text: text.to_owned(),
            level,
            is_error: level == QueueLogLevel::Error,
        }
    }

    fn log_ui(
        task_id: &str,
        name: &str,
        version: u64,
        entries: Vec<QueueLogEntryUi>,
    ) -> QueueLogUi {
        QueueLogUi {
            task_id: task_id.to_owned(),
            task_name: name.to_owned(),
            version,
            structure_version: 1,
            entries,
            performance: QueuePerformanceUi {
                cpu_percent: Some(42.5),
                memory_text: "120M / 300M".to_owned(),
                gpu_text: "--".to_owned(),
                process_text: "pid 1".to_owned(),
            },
        }
    }

    #[test]
    fn log_display_mode_filters_entries() {
        let entries = [
            entry(QueueLogLevel::Output, "frame=1", ""),
            entry(QueueLogLevel::Progress, "frame=2", ""),
            entry(QueueLogLevel::Error, "Invalid argument", ""),
            entry(QueueLogLevel::System, "阶段开始", "二次编码 1/2"),
        ];
        let count = |mode: LogDisplayMode| {
            entries
                .iter()
                .filter(|entry| mode.keeps(entry, Some("二次编码 1/2")))
                .count()
        };
        assert_eq!(count(LogDisplayMode::All), 4);
        assert_eq!(count(LogDisplayMode::NonProgress), 3);
        assert_eq!(count(LogDisplayMode::ErrorsOnly), 1);
        assert_eq!(count(LogDisplayMode::CurrentStage), 1);
        assert_eq!(count(LogDisplayMode::Progress), 1);
        // 当前阶段为空时（无步骤）不显示任何行（3FUI 精确等值过滤）。
        assert_eq!(
            entries
                .iter()
                .filter(|entry| LogDisplayMode::CurrentStage.keeps(entry, None))
                .count(),
            0
        );
        assert_eq!(
            LogDisplayMode::from_label("仅错误信息"),
            LogDisplayMode::ErrorsOnly
        );
        assert_eq!(
            LogDisplayMode::from_label("进度日志"),
            LogDisplayMode::Progress
        );
        assert_eq!(
            LogDisplayMode::from_label("不存在的模式"),
            LogDisplayMode::NonProgress
        );
    }

    /// 新诊断分类下的「仅错误信息」/高亮回归：UI 只消费共享分类结果（`is_error`/级别 +
    /// `core::queue::log::highlight_spans`），不另写关键词表；三条系统错误行与原始错误行
    /// 全部显示并整行红，元数据/警告/进度行不进入仅错误模式。
    #[test]
    fn errors_only_filter_and_highlight_follow_new_classifier() {
        use ffmpegfreeui_rs_core::queue::DiagnosticSession;
        use ffmpegfreeui_rs_core::queue::log::{LogBuffer, LogCategory, TokenKind};

        let mut session = DiagnosticSession::new();
        let mut buffer = LogBuffer::new(64);
        let mut feed = |line: &str| {
            let is_error = session.accept(line);
            buffer.append_process("编码", line, is_error);
        };
        feed("Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'demo.mp4':");
        feed(
            "frame=   10 fps= 25 q=28.0 size=       1KiB time=00:00:01.00 bitrate=   1.0kbits/s speed=1x",
        );
        feed("[warning] deprecated pixel format used");
        let raw_error = "Error opening output file out.mp4: Invalid argument";
        feed(raw_error);
        // 引擎失败阶段写入的三条系统错误行（退出码/关键日志/处理建议）。
        buffer.append_with_category(
            "编码",
            "[ffmpegfreeui-rs] 阶段 编码 退出码 1",
            LogCategory::Error,
            true,
        );
        buffer.append_with_category(
            "编码",
            format!("[ffmpegfreeui-rs] 关键日志：{raw_error}"),
            LogCategory::Error,
            true,
        );
        buffer.append_with_category(
            "编码",
            "[ffmpegfreeui-rs] 处理建议：请检查输出路径与写入权限。",
            LogCategory::Error,
            true,
        );

        // 与桥接层一致：级别/错误标记只由共享分类结果映射，不重新判定文本。
        let entries: Vec<QueueLogEntryUi> = buffer
            .entries
            .iter()
            .map(|entry| {
                let level = match entry.category {
                    LogCategory::System => QueueLogLevel::System,
                    LogCategory::Progress => QueueLogLevel::Progress,
                    LogCategory::Error => QueueLogLevel::Error,
                    _ => QueueLogLevel::Output,
                };
                QueueLogEntryUi {
                    time_text: entry.time_text(),
                    stage: entry.stage.clone(),
                    text: entry.text.clone(),
                    level,
                    is_error: entry.is_error || entry.category == LogCategory::Error,
                }
            })
            .collect();
        assert_eq!(entries.len(), 7);
        assert_eq!(entries[0].level, QueueLogLevel::Output);
        assert_eq!(entries[1].level, QueueLogLevel::Progress);
        assert!(!entries[2].is_error, "警告行不是错误");
        assert_eq!(entries[3].level, QueueLogLevel::Error);
        assert!(entries[3].is_error);

        let kept: Vec<&QueueLogEntryUi> = entries
            .iter()
            .filter(|entry| LogDisplayMode::ErrorsOnly.keeps(entry, Some("编码")))
            .collect();
        assert_eq!(kept.len(), 4, "仅错误模式应保留原始错误行与三条系统错误行");
        for entry in &kept {
            assert!(entry.is_error, "保留行必须带错误标记：{}", entry.text);
            assert_eq!(
                log_line_color(Theme::dark(), entry),
                Theme::dark().error,
                "错误行应整行使用主题错误色：{}",
                entry.text
            );
            let spans = highlight_spans(&entry.text);
            assert_eq!(
                spans,
                vec![ColorSpan {
                    start: 0,
                    len: entry.text.len(),
                    kind: TokenKind::Error,
                }],
                "错误行应整行红色高亮（含关键日志/处理建议系统行）：{}",
                entry.text
            );
        }
        // 元数据/警告/进度行不进入仅错误模式，也不被错误高亮。
        for entry in &entries {
            if entry.is_error {
                continue;
            }
            assert!(
                !LogDisplayMode::ErrorsOnly.keeps(entry, Some("编码")),
                "非错误行不应进入仅错误模式：{}",
                entry.text
            );
            assert!(
                highlight_spans(&entry.text)
                    .iter()
                    .all(|span| span.kind != TokenKind::Error),
                "非错误行不应出现错误色片段：{}",
                entry.text
            );
        }
        // 其它模式行为不变：进度行仍只在 All/Progress 中。
        let progress = &entries[1];
        assert!(LogDisplayMode::All.keeps(progress, Some("编码")));
        assert!(!LogDisplayMode::NonProgress.keeps(progress, Some("编码")));
        assert!(LogDisplayMode::Progress.keeps(progress, Some("编码")));
    }

    #[test]
    fn log_line_is_raw_text_without_time_or_stage_prefix() {
        let with_stage = entry(QueueLogLevel::Output, "开始编码", "编码");
        let lines = vec![LogLineView {
            text: with_stage.text.clone(),
            time_text: with_stage.time_text.clone(),
            stage: with_stage.stage.clone(),
            color: log_line_color(Theme::dark(), &with_stage),
            is_error: false,
            spans: highlight_spans(&with_stage.text),
        }];
        assert_eq!(log_text(&lines), "开始编码");
        // 时间/阶段仅随行缓存保留，显示（与复制）仍是 3FUI 的原始文本。
        assert_eq!(lines[0].time_text, "12:00:00");
        assert_eq!(lines[0].stage, "编码");
    }

    // ---- 导出日志（与复制同源的纯函数 + 文件写入） ----

    /// 单行渲染缓存（导出/复制测试用）。
    fn line_view(text: &str) -> LogLineView {
        let entry = entry(QueueLogLevel::Output, text, "");
        LogLineView {
            text: entry.text.clone(),
            time_text: entry.time_text.clone(),
            stage: entry.stage.clone(),
            color: log_line_color(Theme::dark(), &entry),
            is_error: false,
            spans: highlight_spans(&entry.text),
        }
    }

    /// 独立临时目录（进程 id 隔离，避免并发用例互相影响）。
    fn temp_export_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-queue-log-export-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn export_file_name_uses_safe_task_name_and_txt_suffix() {
        assert_eq!(export_file_name("任务 A"), "任务 A-日志.txt");
        // Windows 非法文件名字符逐个替换为 `_`，首尾空白清理。
        assert_eq!(
            export_file_name(" a/b\\c:d*?\"<>| "),
            "a_b_c_d______-日志.txt"
        );
        // 首尾句点/空格清理（Windows 不允许文件名以它们结尾）。
        assert_eq!(export_file_name("任务...  "), "任务-日志.txt");
        // 控制字符同样替换为 `_`。
        assert_eq!(export_file_name("a\nb\t"), "a_b-日志.txt");
        // 空名 / 全部被清理时回退固定名。
        assert_eq!(export_file_name(""), "任务日志.txt");
        assert_eq!(export_file_name("   "), "任务日志.txt");
        assert_eq!(export_file_name("..."), "任务日志.txt");
        // 过长任务名截断，避免超过文件系统文件名上限。
        let long = "长".repeat(100);
        let name = export_file_name(&long);
        assert_eq!(
            name.chars().count(),
            EXPORT_FILE_STEM_MAX_CHARS + EXPORT_FILE_SUFFIX.chars().count()
        );
        assert!(name.ends_with(EXPORT_FILE_SUFFIX));
    }

    #[test]
    fn export_log_file_writes_copy_equivalent_utf8_text() {
        let dir = temp_export_dir("write");
        let path = dir.join(export_file_name("任务 A"));
        let lines = vec![
            line_view("第一行"),
            line_view("Stream #0:0: Video: h264"),
            line_view(""),
            line_view("最后一行"),
        ];
        export_log_file(&path, &lines).expect("导出应成功");
        let written = std::fs::read_to_string(&path).expect("读取导出文件（UTF-8）");
        assert_eq!(written, log_text(&lines), "导出内容必须与复制内容一致");
        assert_eq!(written, "第一行\nStream #0:0: Video: h264\n\n最后一行");
        assert!(!written.ends_with('\n'), "与复制一致：无末尾换行");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_uses_current_display_mode_filtered_lines() {
        let mut tab = LogTab::new("a".to_owned());
        let log = log_ui(
            "a",
            "任务 A",
            1,
            vec![
                entry(QueueLogLevel::Output, "out-line", ""),
                entry(QueueLogLevel::Error, "err-line", ""),
                entry(QueueLogLevel::Progress, "frame=2", ""),
            ],
        );
        tab.mode = LogDisplayMode::ErrorsOnly;
        tab.rebuild(Some(&log), None, Theme::dark());
        let dir = temp_export_dir("mode");
        let path = dir.join(export_file_name(tab.display_title()));
        export_log_file(&path, &tab.cached_lines).expect("导出应成功");
        let written = std::fs::read_to_string(&path).expect("读取导出文件");
        // 与「复制当前视图」同源（同一 cached_lines），且按当前显示模式过滤。
        assert_eq!(written, log_text(&tab.cached_lines));
        assert_eq!(written, "err-line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_log_file_skips_empty_log_and_reports_failures() {
        let dir = temp_export_dir("empty");
        let path = dir.join("empty-日志.txt");
        assert_eq!(export_log_file(&path, &[]), Err(LogExportError::Empty));
        assert!(!path.exists(), "空日志不得创建文件");
        // 仅空文本行时 `log_text` 仍为空（与复制一致），同样不写文件。
        assert_eq!(
            export_log_file(&path, &[line_view("")]),
            Err(LogExportError::Empty)
        );
        assert!(!path.exists());
        // 提示文案：空日志 / 写失败均为中文且带明确原因。
        assert_eq!(LogExportError::Empty.notice(), "当前视图没有可导出的日志");
        assert!(
            LogExportError::Write("磁盘已满".to_owned())
                .notice()
                .starts_with("导出日志失败：")
        );
        // 写入不存在的目录：返回错误而不是 panic。
        let missing = dir.join("missing").join("x-日志.txt");
        assert!(matches!(
            export_log_file(&missing, &[line_view("x")]),
            Err(LogExportError::Write(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_button_renders_next_to_copy_button() {
        let texts = render_window_texts(false, true);
        let copy = texts
            .iter()
            .position(|text| text == "复制当前视图")
            .unwrap_or_else(|| panic!("缺少复制按钮：{texts:#?}"));
        let export = texts
            .iter()
            .position(|text| text == "导出日志")
            .unwrap_or_else(|| panic!("缺少导出日志按钮：{texts:#?}"));
        assert!(
            export > copy,
            "「导出日志」应渲染在「复制当前视图」之后：{texts:#?}"
        );
    }

    #[test]
    fn export_notice_renders_below_tool_row_with_active_tab() {
        let logs = HashMap::from([(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                1,
                vec![entry(QueueLogLevel::Output, "line", "")],
            ),
        )]);
        let mut state = LogWindowState::default();
        state.open_task("a");
        state.notice = Some("导出日志失败：磁盘已满".to_owned());
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(
            texts.iter().any(|text| text == "导出日志失败：磁盘已满"),
            "有 Tab 时也应显示导出提示：{texts:#?}"
        );
    }

    #[test]
    fn tool_row_buttons_stay_inside_window() {
        // 用真实捆绑中文字体度量（默认 egui 字体没有 CJK 字形，宽度不可信）。
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        Theme::dark().apply(&ctx, 1.0);
        let mut state = LogWindowState::default();
        state.open_task_with_title("task-1", "样例任务 01 —— 动画电影片段.mkv");
        let logs = HashMap::from([(
            "task-1".to_owned(),
            log_ui(
                "task-1",
                "样例任务 01 —— 动画电影片段.mkv",
                1,
                vec![entry(QueueLogLevel::Output, "frame= 1", "")],
            ),
        )]);
        let _guard = crate::layout_probe::enable();
        let mut records = Vec::new();
        for _ in 0..2 {
            crate::layout_probe::reset();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 600.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_pass(input, |ctx| {
                show_with_logs(
                    ctx,
                    Theme::dark(),
                    &mut state,
                    &logs,
                    &HashMap::new(),
                    false,
                );
            });
            output.textures_delta.clear();
            records = crate::layout_probe::take();
        }
        let labels: Vec<&str> = records.iter().map(|record| record.label.as_str()).collect();
        for expected in ["选择文本", "复制当前视图", "导出日志"] {
            assert!(
                labels.contains(&expected),
                "布局探针未记录控件「{expected}」：{labels:?}"
            );
        }
        crate::layout_probe::assert_no_horizontal_overflow(
            "queue-log",
            (720.0, 461.0),
            1.0,
            &records,
        );
    }

    #[test]
    fn performance_line_matches_3fui_texts() {
        assert_eq!(
            performance_text(&QueuePerformanceUi {
                process_text: PERFORMANCE_NO_PROCESS.to_owned(),
                ..QueuePerformanceUi::default()
            }),
            "当前任务没有活动进程"
        );
        assert_eq!(
            performance_text(&QueuePerformanceUi {
                process_text: PERFORMANCE_UNAVAILABLE.to_owned(),
                ..QueuePerformanceUi::default()
            }),
            "任务性能计数器不可用"
        );
        let available = performance_text(&QueuePerformanceUi {
            cpu_percent: Some(42.5),
            memory_text: "120M / 300M".to_owned(),
            gpu_text: "--".to_owned(),
            process_text: "pid 1".to_owned(),
        });
        assert_eq!(available, "CPU 42.5%   |   RAM 120M / 300M   |   GPU --");
    }

    /// 收集一帧绘制出的全部文本（egui 无公开 DOM，渲染测试用它断言显隐）。
    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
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
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    /// 无头渲染日志窗 `passes` 帧：返回最后一帧文本与**第一帧** outcome
    /// （egui 首帧只做布局/字体准备，形状从第二帧起才可收集；加载请求只发生在首帧）。
    fn render_log_window(
        state: &mut LogWindowState,
        logs: &HashMap<String, QueueLogUi>,
        stages: &HashMap<String, String>,
        show_performance: bool,
        passes: usize,
    ) -> (Vec<String>, LogWindowOutcome) {
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        let mut outcome = LogWindowOutcome::default();
        for pass in 0..passes {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 600.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_pass(input, |ctx| {
                let current =
                    show_with_logs(ctx, Theme::dark(), state, logs, stages, show_performance);
                if pass == 0 {
                    outcome = current;
                }
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        (texts, outcome)
    }

    /// 无头渲染 Web 日志窗（`show_with_logs_web`：隐藏性能计数器并显示说明）。
    fn render_log_window_web(
        state: &mut LogWindowState,
        logs: &HashMap<String, QueueLogUi>,
        stages: &HashMap<String, String>,
        passes: usize,
    ) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..passes {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 600.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_pass(input, |ctx| {
                let _ = show_with_logs_web(ctx, Theme::dark(), state, logs, stages);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        texts
    }

    /// 无头渲染日志窗两帧（单日志入口）。
    fn render_window_texts(show_performance: bool, with_log: bool) -> Vec<String> {
        let log = log_ui(
            "task-1",
            "任务",
            1,
            vec![entry(QueueLogLevel::Output, "frame= 1", "")],
        );
        let mut state = LogWindowState::default();
        state.open_task("task-1");
        let mut logs = HashMap::new();
        if with_log {
            logs.insert("task-1".to_owned(), log);
        }
        render_log_window(&mut state, &logs, &HashMap::new(), show_performance, 2).0
    }

    #[test]
    fn performance_counter_row_follows_show_performance_setting() {
        // 设置「任务日志性能计数器」(`queue.log_performance`)→ 日志窗底部计数器行显隐
        // （3FUI `Form_v6_编码队列_任务日志.vb:423-425` 即时读取设置）。
        let shown = render_window_texts(true, true);
        assert!(
            shown.iter().any(|text| text.contains("CPU 42.5%")),
            "show_performance=true 时应显示性能计数器：{shown:#?}"
        );
        let hidden = render_window_texts(false, true);
        assert!(
            !hidden.iter().any(|text| text.contains("CPU 42.5%")),
            "show_performance=false 时不应显示性能计数器：{hidden:#?}"
        );
        // 无日志数据时，显示设置下展示 3FUI 原文「当前任务没有活动进程」。
        let empty_shown = render_window_texts(true, false);
        assert!(
            empty_shown
                .iter()
                .any(|text| text.contains("当前任务没有活动进程"))
        );
        let empty_hidden = render_window_texts(false, false);
        assert!(
            !empty_hidden
                .iter()
                .any(|text| text.contains("当前任务没有活动进程"))
        );
    }

    #[test]
    fn web_performance_counters_are_hidden_silently() {
        // Web 端没有服务端性能计时 DTO：即使日志数据带性能字段、设置打开，
        // 也静默隐藏计数器行，不显示任何 Web 专属说明。
        assert!(!performance_counters_visible(true, true));
        assert!(!performance_counters_visible(false, true));
        assert!(performance_counters_visible(true, false));

        let mut state = LogWindowState::default();
        state.open_task("task-1");
        let log = log_ui(
            "task-1",
            "任务",
            1,
            vec![entry(QueueLogLevel::Output, "frame= 1", "")],
        );
        let mut logs = HashMap::new();
        logs.insert("task-1".to_owned(), log);
        let texts = render_log_window_web(&mut state, &logs, &HashMap::new(), 2);
        assert!(
            !texts.iter().any(|text| text.contains("Web")),
            "Web 日志窗不得显示 Web 专属说明：{texts:#?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("性能计数器")),
            "Web 日志窗不应显示性能计数器或说明：{texts:#?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("CPU ")),
            "Web 日志窗不得渲染性能计数器行：{texts:#?}"
        );
    }

    #[test]
    fn reset_for_session_clears_load_request_and_reissues_load() {
        let mut state = LogWindowState::default();
        state.open_task("task-1");
        let log = log_ui(
            "task-1",
            "任务",
            2,
            vec![entry(QueueLogLevel::Output, "frame= 1", "")],
        );
        let mut logs = HashMap::new();
        logs.insert("task-1".to_owned(), log);
        let (_texts, _outcome) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(
            state.active_tab().is_some_and(|tab| tab.line_count() > 0),
            "日志行应已缓存"
        );
        state.mark_load_requested("task-1");
        assert!(state.active_load_requested());

        // 登出/401 清理：清加载标记与缓存行，但保留已打开 Tab。
        state.reset_for_session();
        assert!(
            state.open && state.tab_count() == 1,
            "会话清理保留日志窗/Tab"
        );
        assert!(!state.active_load_requested(), "加载标记必须清除");
        assert_eq!(state.active_tab().map(|tab| tab.line_count()), Some(0));

        // 重登后没有日志缓存（服务端订阅已随会话结束）：下一帧应重新请求加载。
        let (_texts, outcome) =
            render_log_window(&mut state, &HashMap::new(), &HashMap::new(), false, 2);
        assert_eq!(
            outcome.load_requests,
            vec!["task-1".to_owned()],
            "重登后必须重新发出 load_request（桥随后 POST /tasks/{{id}}/log）"
        );
        // 已重新请求后，同一帧状态不重复刷请求。
        let (_texts, again) =
            render_log_window(&mut state, &HashMap::new(), &HashMap::new(), false, 2);
        assert!(again.load_requests.is_empty(), "重复渲染不得每帧重复请求");
    }

    #[test]
    fn log_notice_state() {
        let mut state = LogWindowState::default();
        state.show_notice("多选时不显示任务日志");
        assert!(state.open);
        assert!(state.task_id().is_none());
        assert_eq!(state.notice.as_deref(), Some("多选时不显示任务日志"));
        state.open_task("task-1");
        assert!(state.notice.is_none());
        assert_eq!(state.task_id(), Some("task-1"));
    }

    // ---- ：单窗口多任务 Tab 状态机 ----

    #[test]
    fn tabs_open_activate_and_dedupe_same_task() {
        let mut state = LogWindowState::default();
        assert!(!state.open);
        assert!(state.open_task("a"));
        assert!(state.open);
        assert!(state.open_task("b"));
        assert_eq!(state.tab_count(), 2);
        assert_eq!(state.active_task_id(), Some("b"));
        // 同一任务重复打开：只激活已有 Tab，不重复新增。
        assert!(!state.open_task("a"));
        assert_eq!(state.tab_count(), 2);
        assert_eq!(state.active_task_id(), Some("a"));
        assert_eq!(
            state.tabs().iter().map(LogTab::task_id).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        // 快照任务名同步为 Tab 标题；未知任务忽略。
        state.sync_task_names([("a", "任务 A"), ("b", "任务 B")].into_iter());
        state.sync_task_names([("zzz", "未知")].into_iter());
        assert_eq!(state.tabs()[0].display_title(), "任务 A");
        assert_eq!(state.tabs()[1].display_title(), "任务 B");
        // 激活不存在的任务无副作用。
        assert!(!state.activate("missing"));
        assert_eq!(state.active_task_id(), Some("a"));
    }

    #[test]
    fn closing_active_tab_activates_neighbor_and_last_tab_closes_window() {
        let mut state = LogWindowState::default();
        state.open_task("a");
        state.open_task("b");
        state.open_task("c");
        assert!(state.activate("b"));
        // 关闭当前(b)→ 右邻 c 激活。
        assert_eq!(state.close_active_tab().as_deref(), Some("b"));
        assert_eq!(state.tab_count(), 2);
        assert_eq!(state.active_task_id(), Some("c"));
        // 关闭最后的右邻(c)→ 回退左邻 a。
        assert_eq!(state.close_active_tab().as_deref(), Some("c"));
        assert_eq!(state.active_task_id(), Some("a"));
        // 关闭最后一个 Tab → 整个窗口关闭并清空。
        assert_eq!(state.close_active_tab().as_deref(), Some("a"));
        assert!(!state.open);
        assert_eq!(state.tab_count(), 0);
        assert!(state.task_id().is_none());
    }

    #[test]
    fn closing_inactive_tab_keeps_active_selection() {
        let mut state = LogWindowState::default();
        state.open_task("a");
        state.open_task("b");
        state.open_task("c");
        assert!(state.activate("c"));
        assert_eq!(state.close_tab("a").as_deref(), Some("a"));
        assert_eq!(state.tab_count(), 2);
        assert_eq!(
            state.active_task_id(),
            Some("c"),
            "关闭非激活 Tab 不影响激活项"
        );
        assert_eq!(state.close_tab("missing"), None);
        // X 关闭整个窗口：Tab / 空态一起清空。
        state.show_notice("多余空态");
        state.close();
        assert!(!state.open);
        assert_eq!(state.tab_count(), 0);
        assert!(state.notice.is_none());
    }

    #[test]
    fn tab_switch_uses_own_cache_and_requests_missing_log() {
        let mut state = LogWindowState::default();
        state.open_task("a");
        state.open_task("b");
        // b 无数据：首帧返回加载请求并显示加载中。
        let mut logs = HashMap::new();
        logs.insert(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                1,
                vec![entry(QueueLogLevel::Output, "a-line", "")],
            ),
        );
        let (texts, outcome) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(outcome.load_requests, vec!["b".to_owned()]);
        assert!(
            texts.iter().any(|text| text == "正在加载任务日志…"),
            "缺数据 Tab 应显示加载中：{texts:#?}"
        );
        // 同一 Tab 再次渲染不重复请求。
        let (_, outcome) = render_log_window(&mut state, &logs, &HashMap::new(), false, 1);
        assert!(outcome.load_requests.is_empty(), "已请求过加载不得重复请求");

        // b 数据到达：只显示 b 的日志；a 的缓存独立保留。
        logs.insert(
            "b".to_owned(),
            log_ui(
                "b",
                "任务 B",
                1,
                vec![entry(QueueLogLevel::Output, "b-line", "")],
            ),
        );
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(texts.iter().any(|text| text.contains("b-line")));
        assert!(!texts.iter().any(|text| text.contains("a-line")));
        // 切回 a：显示 a 自己的日志（缓存按 Tab 隔离）。
        assert!(state.activate("a"));
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(texts.iter().any(|text| text.contains("a-line")));
        assert!(!texts.iter().any(|text| text.contains("b-line")));
        assert_eq!(state.tabs()[0].line_count(), 1);
        assert_eq!(state.tabs()[1].line_count(), 1);
    }

    #[test]
    fn loaded_empty_log_is_empty_state_not_loading_request() {
        let mut state = LogWindowState::default();
        state.open_task("a");
        let mut logs = HashMap::new();
        logs.insert("a".to_owned(), log_ui("a", "任务 A", 0, Vec::new()));
        let (texts, outcome) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(outcome.load_requests.is_empty());
        assert!(texts.iter().any(|text| text == "该任务暂无日志"));
    }

    #[test]
    fn display_mode_is_per_tab() {
        let output = entry(QueueLogLevel::Output, "out-line", "");
        let error = entry(QueueLogLevel::Error, "err-line", "");
        let logs = HashMap::from([
            (
                "a".to_owned(),
                log_ui("a", "任务 A", 1, vec![output.clone(), error.clone()]),
            ),
            (
                "b".to_owned(),
                log_ui("b", "任务 B", 1, vec![output, error]),
            ),
        ]);
        let mut state = LogWindowState::default();
        state.open_task("b");
        state.active_tab_mut().expect("b Tab").mode = LogDisplayMode::ErrorsOnly;
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(texts.iter().any(|text| text.contains("err-line")));
        assert!(!texts.iter().any(|text| text.contains("out-line")));
        // a 保持默认「最新输出（不含进度）」：两行都显示。
        state.open_task("a");
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(texts.iter().any(|text| text.contains("out-line")));
        assert!(texts.iter().any(|text| text.contains("err-line")));
        // 切回 b：仍按 b 自己的「仅错误信息」模式渲染。
        assert!(state.activate("b"));
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(!texts.iter().any(|text| text.contains("out-line")));
    }

    #[test]
    fn tab_bar_renders_titles_and_close_buttons() {
        let mut state = LogWindowState::default();
        state.open_task_with_title("a", "任务 A");
        state.open_task_with_title("b", "任务 B");
        let logs = HashMap::from([
            (
                "a".to_owned(),
                log_ui(
                    "a",
                    "任务 A",
                    1,
                    vec![entry(QueueLogLevel::Output, "a-line", "")],
                ),
            ),
            (
                "b".to_owned(),
                log_ui(
                    "b",
                    "任务 B",
                    1,
                    vec![entry(QueueLogLevel::Output, "b-line", "")],
                ),
            ),
        ]);
        let (texts, outcome) = render_log_window(&mut state, &logs, &HashMap::new(), true, 2);
        assert!(!outcome.closed);
        assert!(texts.iter().any(|text| text == "任务 A"));
        assert!(texts.iter().any(|text| text == "任务 B"));
        assert_eq!(
            texts.iter().filter(|text| text.as_str() == "×").count(),
            2,
            "每个 Tab 一个关闭按钮：{texts:#?}"
        );
        // 窗口标题跟随激活 Tab。
        assert!(texts.iter().any(|text| text.contains("任务日志 - 任务 B")));
    }

    #[test]
    fn view_mode_defaults_to_virtualized_and_is_per_tab() {
        let mut state = LogWindowState::default();
        state.open_task("a");
        state.open_task("b");
        assert!(!state.tabs[0].view.is_selectable(), "默认虚拟化");
        assert!(!state.tabs[1].view.is_selectable());
        assert!(state.tabs[0].auto_scroll, "默认自动滚动");
        // 只把 b 切到选择模式 / 关闭自动滚动：a 不受影响。
        state.tabs[1].set_selectable(true);
        state.tabs[1].auto_scroll = false;
        assert!(!state.tabs[0].view.is_selectable());
        assert!(state.tabs[0].auto_scroll);
        assert!(state.tabs[1].view.is_selectable());
        assert!(!state.tabs[1].auto_scroll);
        state.activate("a");
        assert!(!state.tabs[0].view.is_selectable());
    }

    #[test]
    fn selectable_mode_renders_all_lines_as_one_text_and_keeps_auto_scroll_setting() {
        let logs = HashMap::from([(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                1,
                vec![
                    entry(QueueLogLevel::Output, "line-1", ""),
                    entry(QueueLogLevel::Output, "line-2", ""),
                    entry(QueueLogLevel::Error, "line-3", ""),
                ],
            ),
        )]);
        let mut state = LogWindowState::default();
        state.open_task("a");
        // 默认虚拟化：逐行 Label。
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(texts.iter().any(|text| text == "line-1"));
        assert!(texts.iter().any(|text| text == "line-3"));
        // 选择模式：单个可选 Label 承载全部行（跨行选择 + Ctrl+C 的基础）。
        state.tabs[0].set_selectable(true);
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        let full = "line-1\nline-2\nline-3";
        assert!(
            texts.iter().any(|text| text == full),
            "选择模式应渲染整块文本：{texts:#?}"
        );
        assert!(
            !texts.iter().any(|text| text == "line-1"),
            "选择模式不再逐行渲染"
        );
        assert!(state.tabs[0].view.is_selection_frozen());
        assert!(
            texts
                .iter()
                .any(|text| text == "已冻结选择时的日志；退出选择后更新"),
            "选择模式应显示冻结提示"
        );
        // 「自动滚动到底部」用户设置不被选择模式改写（暂停的是生效逻辑，切回即恢复）。
        assert!(state.tabs[0].auto_scroll);
        state.tabs[0].set_selectable(false);
        assert!(state.tabs[0].auto_scroll);
        assert!(!state.tabs[0].view.is_selection_frozen());
    }

    #[test]
    fn selectable_mode_freezes_log_snapshot_and_refreshes_on_exit() {
        let mut logs = HashMap::from([(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                1,
                vec![
                    entry(QueueLogLevel::Output, "old-1", ""),
                    entry(QueueLogLevel::Output, "old-2", ""),
                ],
            ),
        )]);
        let mut state = LogWindowState::default();
        state.open_task("a");
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(state.tabs[0].line_count(), 2);
        assert!(texts.iter().any(|text| text == "old-1"));

        // 进入选择模式：首帧按当前行缓存冻结。
        state.tabs[0].set_selectable(true);
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(state.tabs[0].view.is_selection_frozen());
        let builds = state.tabs[0].view.selection_builds();
        assert!(texts.iter().any(|text| text == "old-1\nold-2"));
        assert!(
            texts
                .iter()
                .any(|text| text == "已冻结选择时的日志；退出选择后更新")
        );

        // 冻结后日志追加 2 条（version 提升）：不重建 cached_lines / 整块 Job，不渲染新行。
        logs.insert(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                2,
                vec![
                    entry(QueueLogLevel::Output, "old-1", ""),
                    entry(QueueLogLevel::Output, "old-2", ""),
                    entry(QueueLogLevel::Output, "new-1", ""),
                    entry(QueueLogLevel::Output, "new-2", ""),
                ],
            ),
        );
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(
            state.tabs[0].line_count(),
            2,
            "冻结期间不得重建 cached_lines"
        );
        assert_eq!(
            state.tabs[0].view.selection_builds(),
            builds,
            "冻结期间不得重建整块 LayoutJob"
        );
        assert!(
            texts.iter().any(|text| text == "old-1\nold-2"),
            "选择内容保持进入时快照"
        );
        assert!(
            !texts.iter().any(|text| text.contains("new-1")),
            "冻结期间不显示追加的新行"
        );

        // 退出选择：本次（下一帧）重建即刷新到最新 4 行，提示消失。
        state.tabs[0].set_selectable(false);
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(state.tabs[0].line_count(), 4, "退出后一次性刷新到最新");
        assert!(!state.tabs[0].view.is_selectable());
        assert!(!state.tabs[0].view.is_selection_frozen());
        assert!(texts.iter().any(|text| text == "new-2"));
        assert!(
            !texts
                .iter()
                .any(|text| text == "已冻结选择时的日志；退出选择后更新")
        );
    }

    #[test]
    fn display_mode_change_while_frozen_keeps_selection_snapshot() {
        let logs = HashMap::from([(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                1,
                vec![
                    entry(QueueLogLevel::Output, "out-1", ""),
                    entry(QueueLogLevel::Error, "err-1", ""),
                ],
            ),
        )]);
        let mut state = LogWindowState::default();
        state.open_task("a");
        state.tabs[0].set_selectable(true);
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(state.tabs[0].view.is_selection_frozen());
        let builds = state.tabs[0].view.selection_builds();
        assert!(texts.iter().any(|text| text == "out-1\nerr-1"));

        // 选择模式中切换显示模式（工具栏仍可操作）：invalidate 保留冻结快照。
        state.tabs[0].mode = LogDisplayMode::ErrorsOnly;
        state.tabs[0].invalidate();
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(state.tabs[0].view.is_selection_frozen());
        assert_eq!(state.tabs[0].view.selection_builds(), builds);
        assert_eq!(state.tabs[0].line_count(), 2, "冻结期间保留已冻结的渲染行");
        assert!(
            texts.iter().any(|text| text == "out-1\nerr-1"),
            "冻结内容不因显示模式变化而改变"
        );

        // 退出后按新显示模式重建（仅错误行）。
        state.tabs[0].set_selectable(false);
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(state.tabs[0].line_count(), 1);
        assert!(texts.iter().any(|text| text == "err-1"));
        assert!(!texts.iter().any(|text| text == "out-1"));
    }

    #[test]
    fn selectable_mode_on_empty_log_waits_for_data_without_panic() {
        let mut logs = HashMap::from([("a".to_owned(), log_ui("a", "任务 A", 0, Vec::new()))]);
        let mut state = LogWindowState::default();
        state.open_task("a");
        state.tabs[0].set_selectable(true);
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(state.tabs[0].line_count(), 0);
        assert!(texts.iter().any(|text| text == "该任务暂无日志"));
        assert!(
            !state.tabs[0].view.is_selection_frozen(),
            "空态未进入日志视图，不应冻结"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text == "已冻结选择时的日志；退出选择后更新"),
            "空日志进入选择模式不应显示「已冻结」误导提示"
        );

        // 日志到达：允许一次重建后冻结（不会一直空白）。
        logs.insert(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                1,
                vec![
                    entry(QueueLogLevel::Output, "late-1", ""),
                    entry(QueueLogLevel::Output, "late-2", ""),
                ],
            ),
        );
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(state.tabs[0].line_count(), 2);
        assert!(state.tabs[0].view.is_selection_frozen());
        assert!(texts.iter().any(|text| text == "late-1\nlate-2"));
        assert!(
            texts
                .iter()
                .any(|text| text == "已冻结选择时的日志；退出选择后更新"),
            "数据到达并实际冻结后应显示冻结提示"
        );
        let builds = state.tabs[0].view.selection_builds();

        // 之后的追加仍保持冻结。
        logs.insert(
            "a".to_owned(),
            log_ui(
                "a",
                "任务 A",
                2,
                vec![
                    entry(QueueLogLevel::Output, "late-1", ""),
                    entry(QueueLogLevel::Output, "late-2", ""),
                    entry(QueueLogLevel::Output, "late-3", ""),
                ],
            ),
        );
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert_eq!(state.tabs[0].line_count(), 2);
        assert_eq!(state.tabs[0].view.selection_builds(), builds);
        assert!(!texts.iter().any(|text| text.contains("late-3")));
    }

    #[test]
    fn log_cache_follows_trimmed_entries_and_ui_limit() {
        let mut tab = LogTab::new("a".to_owned());
        let full: Vec<_> = (0..600)
            .map(|index| entry(QueueLogLevel::Output, &format!("line-{index}"), ""))
            .collect();
        let log = log_ui("a", "任务 A", 10, full);
        let started = Instant::now();
        tab.rebuild(Some(&log), None, Theme::dark());
        let elapsed = started.elapsed();
        assert_eq!(tab.line_count(), 600, "UI 按引擎给出的条数缓存，不额外截断");
        assert_eq!(tab.cached_lines[599].text, "line-599");
        // 日志裁剪（上限/进度上限）：structure_version 递增后 UI 缓存跟随收缩。
        let mut trimmed = log_ui(
            "a",
            "任务 A",
            11,
            (0..100)
                .map(|index| entry(QueueLogLevel::Output, &format!("line-{index}"), ""))
                .collect(),
        );
        trimmed.structure_version = 2;
        tab.rebuild(Some(&trimmed), None, Theme::dark());
        assert_eq!(tab.line_count(), 100);
        assert_eq!(tab.cached_lines[99].text, "line-99");
        eprintln!("[queue_log] 600 行重建缓存：{elapsed:?}");
    }

    #[test]
    fn theme_switch_rebuilds_line_colors() {
        let mut tab = LogTab::new("a".to_owned());
        let log = log_ui(
            "a",
            "任务 A",
            1,
            vec![entry(QueueLogLevel::Output, "hello", "")],
        );
        tab.rebuild(Some(&log), None, Theme::dark());
        assert_eq!(tab.cached_lines[0].color, Theme::dark().text);
        tab.rebuild(Some(&log), None, Theme::light());
        assert_eq!(tab.cached_lines[0].color, Theme::light().text);
        assert_eq!(tab.cached_theme, Some(Theme::light()));
    }

    #[test]
    fn empty_time_stage_and_long_line_render_without_panic() {
        let long = "x".repeat(20_000);
        let entries = vec![
            QueueLogEntryUi {
                time_text: String::new(),
                stage: String::new(),
                text: "no-timestamp".to_owned(),
                level: QueueLogLevel::Output,
                is_error: false,
            },
            QueueLogEntryUi {
                time_text: "12:00:00".to_owned(),
                stage: "编码".to_owned(),
                text: long.clone(),
                level: QueueLogLevel::Output,
                is_error: false,
            },
        ];
        let logs = HashMap::from([("a".to_owned(), log_ui("a", "任务 A", 1, entries))]);
        let mut state = LogWindowState::default();
        state.open_task("a");
        // 虚拟化：超长行不换行（固定行高），单行文本仍完整。
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(texts.iter().any(|text| text == "no-timestamp"));
        assert!(
            texts.iter().any(|text| text == &long),
            "虚拟化模式长行不换行、不丢文本"
        );
        // 选择模式：同样不 panic 且完整。
        state.tabs[0].set_selectable(true);
        let (texts, _) = render_log_window(&mut state, &logs, &HashMap::new(), false, 2);
        assert!(texts.iter().any(|text| text.starts_with("no-timestamp\n")));
        assert!(texts.iter().any(|text| text.contains(&long)));
    }

    #[test]
    fn fifty_thousand_lines_rebuild_cache_is_bounded() {
        let entries: Vec<_> = (0..50_000)
            .map(|index| QueueLogEntryUi {
                time_text: "12:00:00".to_owned(),
                stage: "编码".to_owned(),
                text: format!("frame={index:>6} fps= 25 q=28.0 size= {index:>6}KiB"),
                level: QueueLogLevel::Output,
                is_error: false,
            })
            .collect();
        let log = log_ui("big", "大日志", 1, entries);
        let mut tab = LogTab::new("big".to_owned());
        let started = Instant::now();
        tab.rebuild(Some(&log), None, Theme::dark());
        let rebuild = started.elapsed();
        assert_eq!(tab.line_count(), 50_000);
        // 渲染（虚拟化）在 log_view 单测中验证只布局可见行；这里只保证长日志缓存
        // 重建不会出现平方级退化。
        assert!(
            rebuild < Duration::from_secs(10),
            "5 万行重建缓存耗时过高：{rebuild:?}"
        );
        eprintln!("[queue_log] 5 万行重建渲染缓存：{rebuild:?}");
    }

    #[test]
    fn demo_data_renders_single_tab_style() {
        // `--page queue-log` 截图/Demo 路径：单个演示任务也应带 Tab 样式。
        let data = crate::state::demo_queue_log_data();
        let mut state = LogWindowState::default();
        state.open_task("demo-task-1");
        let logs = HashMap::from([(data.task_id.clone(), data)]);
        let (texts, outcome) = render_log_window(&mut state, &logs, &HashMap::new(), true, 2);
        assert!(!outcome.closed);
        assert_eq!(state.tab_count(), 1);
        assert!(texts.iter().any(|text| text.contains("样例任务 01")));
        assert_eq!(texts.iter().filter(|text| text.as_str() == "×").count(), 1);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("ffmpeg version 8.1.3"))
        );
        assert!(texts.iter().any(|text| text.contains("CPU 187.5%")));
    }
    #[test]
    fn internal_export_picker_uses_builtin_save_mode() {
        let mut state = LogWindowState::default();
        state.open_task_with_title("task-1", "任务 A");
        let index = state.active_index().expect("应有活动 Tab");
        open_internal_export_picker(&mut state, index);
        assert_eq!(state.export_task.as_deref(), Some("task-1"));
        let picker = state.file_picker.as_ref().expect("应打开内置保存选择器");
        assert!(picker.is_save_mode());
        assert_eq!(picker.save_file_name(), Some("任务 A-日志.txt"));
        state.close();
        assert!(state.file_picker.is_none());
        assert!(state.export_task.is_none());
    }
}
