//! 任务日志窗口（Task 31 / R9）：单窗口多任务 Tab / 显示模式 / 复制当前视图 /
//! 自动滚动到底部 / 语法高亮 / 性能计数器行。
//!
//! 复刻 3FUI `Form_v6_编码队列_任务日志` 与 6.6.0 的每任务日志窗口组（R9 第一步：单窗多 Tab）：
//! - 每个任务一个 Tab（标题 + 关闭按钮）；重复打开同一任务只激活已有 Tab；
//! - 关闭当前 Tab 激活相邻 Tab（右邻优先），关闭最后一个 Tab 关闭窗口；
//! - 每个 Tab 独立保存显示模式 / 自动滚动 / 渲染缓存 / 滚动位置（`ScrollArea` id 按任务区分）；
//! - 只显示日志条目的原始文本（3FUI `获取日志条目显示文本` 仅去掉 CR/LF，不添加时间/阶段前缀）；
//! - 「当前阶段输出」按当前步骤显示名精确过滤，阶段变化时强制重载；
//! - 日志行按 `FFmpeg输出语法高亮器_v6` 的 token 规则多色渲染（错误/警告整行优先）；
//! - 底部性能计数器按设置显示，文案对齐 3FUI（无进程/不可用/CPU+RAM+GPU）；
//! - 活动 Tab 无日志数据时返回加载请求（`LogWindowOutcome::load_requests`），不阻塞 UI。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use eframe::egui;
use freefui_core::queue::log::{highlight_spans, TokenKind};

use crate::pages::queue::{
    QueueLogEntryUi, QueueLogLevel, QueueLogUi, QueuePerformanceUi, PERFORMANCE_NO_PROCESS,
    PERFORMANCE_UNAVAILABLE,
};
use crate::theme::Theme;
use crate::widgets;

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
    /// 原始文本（3FUI 只显示 `条目.文本`）。
    pub text: String,
    /// 行颜色（错误红 / 警告黄 / 系统蓝 / 普通）。
    pub color: egui::Color32,
    /// 是否为错误行。
    pub is_error: bool,
    /// 语法高亮片段（字节偏移；来自 `core::queue::log::highlight_spans`）。
    pub spans: Vec<freefui_core::queue::log::ColorSpan>,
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
    /// 缓存：已格式化的行。
    cached_lines: Vec<LogLineView>,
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
            cached_lines: Vec::new(),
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
    fn invalidate(&mut self) {
        self.cached_version = u64::MAX;
        self.cached_structure_version = u64::MAX;
        self.cached_mode = None;
        self.cached_stage = None;
        self.cached_lines.clear();
    }

    /// 手动复制反馈。
    fn mark_copied(&mut self) {
        self.copied_at = Some(Instant::now());
    }

    /// 按当前日志数据/显示模式/阶段重建渲染缓存。
    fn rebuild(&mut self, log: Option<&QueueLogUi>, stage: Option<&str>, theme: Theme) {
        let stage_owned = stage.map(str::to_owned);
        let rebuild = self.cached_mode != Some(self.mode)
            || self.cached_stage != stage_owned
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
                    color: log_line_color(theme, entry),
                    is_error: entry.is_error || entry.level == QueueLogLevel::Error,
                    spans: highlight_spans(&entry.text),
                });
            }
        }
        self.cached_lines = lines;
        self.cached_version = log.map_or(u64::MAX, |log| log.version);
        self.cached_structure_version = log.map_or(u64::MAX, |log| log.structure_version);
        self.cached_mode = Some(self.mode);
        self.cached_stage = stage_owned;
    }
}

/// 日志窗口页面局部状态（仅本窗口使用）。
///
/// R9：由单任务扩展为「单窗口 + 多任务 Tab」；`open` / `open_task` / `show_notice` /
/// `close` 保持既有语义，`task_id()` 返回当前激活任务（旧单任务 API 迁移点）。
#[derive(Debug, Clone, Default)]
pub struct LogWindowState {
    /// 窗口是否打开。
    pub open: bool,
    /// 已打开的任务 Tab（按打开顺序）。
    tabs: Vec<LogTab>,
    /// 当前激活 Tab 下标（`tabs` 为空时无意义）。
    active: usize,
    /// 空状态文本（无 Tab 时显示；未选择任务 / 多选时不显示任务日志 / 任务已移除）。
    pub notice: Option<String>,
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
        state.tabs[index].rebuild(log, stage, theme);
        if log.is_none() && !state.tabs[index].load_requested {
            state.tabs[index].load_requested = true;
            outcome.load_requests.push(task_id);
        }
    }

    let mut window_open = state.open;
    let title = window_title(state);
    let mut closed_tasks: Vec<String> = Vec::new();
    egui::Window::new(title)
        .id(egui::Id::unique("freefui-task-log-window"))
        .open(&mut window_open)
        // 3FUI `Form_v6_编码队列_任务日志` ClientSize 634×461（最小 650×500 为外框尺寸）。
        .fixed_size(egui::vec2(634.0, 461.0))
        .resizable(false)
        .collapsible(false)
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
                    if let Some(task_id) = state.close_tab_at(index) {
                        if !last {
                            closed_tasks.push(task_id);
                        }
                    }
                }
            }
            ui.add_space(4.0);

            // ---- 工具行（显示模式 / 自动滚动 / 复制当前视图；随激活 Tab 独立） ----
            if let Some(index) = state.active_index() {
                ui.horizontal(|ui| {
                    let mut mode = state.tabs[index].mode;
                    let mut mode_label = mode.label().to_owned();
                    let mode_changed = widgets::combo_field(
                        ui,
                        "log-mode",
                        &mut mode_label,
                        &LogDisplayMode::ALL.map(LogDisplayMode::label),
                        190.0,
                        Some("显示模式：全部 / 不含进度 / 仅错误信息 / 当前阶段 / 进度"),
                    )
                    .changed();
                    if mode_changed {
                        mode = LogDisplayMode::from_label(&mode_label);
                    }
                    if mode != state.tabs[index].mode {
                        state.tabs[index].mode = mode;
                        state.tabs[index].invalidate();
                    }
                    ui.add_space(8.0);
                    let mut auto_scroll = state.tabs[index].auto_scroll;
                    let _ = widgets::switch_field(
                        ui,
                        "log-auto-scroll",
                        &mut auto_scroll,
                        "自动滚动到底部",
                    );
                    if auto_scroll != state.tabs[index].auto_scroll {
                        state.tabs[index].auto_scroll = auto_scroll;
                    }
                    ui.add_space(8.0);
                    let copied_recently = state.tabs[index]
                        .copied_at
                        .is_some_and(|at| at.elapsed() < Duration::from_millis(1200));
                    if widgets::secondary_button(
                        ui,
                        if copied_recently {
                            "已复制"
                        } else {
                            "复制当前视图"
                        },
                    )
                    .clicked()
                    {
                        ctx.copy_text(log_text(&state.tabs[index].cached_lines));
                        state.tabs[index].mark_copied();
                    }
                });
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
            let tab = &state.tabs[index];
            if tab.cached_lines.is_empty() && log.is_some_and(|log| log.entries.is_empty()) {
                ui.add_space(4.0);
                widgets::wrapped_label(ui, "该任务暂无日志", theme.text_secondary, theme.font_body);
                return;
            }

            let mono = egui::FontId::monospace(theme.font_mono.max(11.0));
            // `ScrollArea` id 按任务区分：每个 Tab 保留自己的滚动位置。
            egui::ScrollArea::vertical()
                .id_salt(("task-log-scroll", tab.task_id()))
                .auto_shrink([false, false])
                .stick_to_bottom(tab.auto_scroll)
                .show(ui, |ui| {
                    for line in &tab.cached_lines {
                        let mut job = egui::text::LayoutJob::default();
                        if line.spans.is_empty() {
                            job.append(
                                &line.text,
                                0.0,
                                egui::TextFormat {
                                    font_id: mono.clone(),
                                    color: line.color,
                                    ..Default::default()
                                },
                            );
                        } else {
                            append_highlighted(&mut job, &line.text, &line.spans, &mono, theme);
                        }
                        job.wrap.max_width = ui.available_width();
                        ui.label(job);
                    }
                });
        });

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

/// 单个 Tab：标题（点击激活）+ `×` 关闭按钮；返回 `(是否点击标题, 是否点击关闭)`。
fn tab_header(ui: &mut egui::Ui, theme: Theme, title: &str, active: bool) -> (bool, bool) {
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
                if close.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
            });
        });
    (clicked, closed)
}

/// 把语法高亮片段拼进 `LayoutJob`（片段之间的普通文本用默认色补全，避免丢字）。
fn append_highlighted(
    job: &mut egui::text::LayoutJob,
    text: &str,
    spans: &[freefui_core::queue::log::ColorSpan],
    mono: &egui::FontId,
    theme: Theme,
) {
    let mut cursor = 0usize;
    for span in spans {
        let end = span.end().min(text.len());
        if span.start < cursor
            || span.start >= end
            || !text.is_char_boundary(span.start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        if cursor < span.start {
            job.append(
                &text[cursor..span.start],
                0.0,
                egui::TextFormat {
                    font_id: mono.clone(),
                    color: theme.text,
                    ..Default::default()
                },
            );
        }
        job.append(
            &text[span.start..end],
            0.0,
            egui::TextFormat {
                font_id: mono.clone(),
                color: span_color(theme, span.kind),
                ..Default::default()
            },
        );
        cursor = end;
        if cursor >= text.len() {
            break;
        }
    }
    if cursor < text.len() {
        job.append(
            &text[cursor..],
            0.0,
            egui::TextFormat {
                font_id: mono.clone(),
                color: theme.text,
                ..Default::default()
            },
        );
    }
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

/// 语法高亮 token 颜色（`FFmpeg输出语法高亮器_v6.vb:9-20,116-131`；13 色深/浅成对）。
pub fn span_color(theme: Theme, kind: TokenKind) -> egui::Color32 {
    let colors = theme.log_colors();
    match kind {
        TokenKind::Error => colors[0],
        TokenKind::Warning => colors[1],
        TokenKind::System => colors[2],
        TokenKind::Input => colors[3],
        TokenKind::Output => colors[4],
        TokenKind::StreamNumber => colors[5],
        TokenKind::StreamType => colors[6],
        TokenKind::Key => colors[7],
        TokenKind::Value => colors[8],
        TokenKind::Format => colors[9],
        TokenKind::Path => colors[10],
        TokenKind::Option => colors[11],
        TokenKind::Progress => colors[12],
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

    #[test]
    fn log_line_is_raw_text_without_time_or_stage_prefix() {
        let with_stage = entry(QueueLogLevel::Output, "开始编码", "编码");
        let lines = vec![LogLineView {
            text: with_stage.text.clone(),
            color: log_line_color(Theme::dark(), &with_stage),
            is_error: false,
            spans: highlight_spans(&with_stage.text),
        }];
        assert_eq!(log_text(&lines), "开始编码");
    }

    #[test]
    fn syntax_highlight_spans_and_colors() {
        use freefui_core::queue::log::TokenKind;
        let theme = Theme::dark();
        assert_eq!(
            span_color(theme, TokenKind::Warning),
            egui::Color32::from_rgb(215, 174, 101)
        );
        assert_eq!(
            span_color(theme, TokenKind::Option),
            egui::Color32::from_rgb(176, 158, 225)
        );
        let spans = highlight_spans("Stream #0:0: Video: h264, yuv420p, 1920x1080");
        assert!(spans
            .iter()
            .any(|span| span.kind == TokenKind::StreamNumber));
        assert!(spans.iter().any(|span| span.kind == TokenKind::StreamType));
        assert!(spans.iter().any(|span| span.kind == TokenKind::Format));
        // 错误整行优先。
        let error_spans = highlight_spans("Error while decoding");
        assert_eq!(error_spans.len(), 1);
        assert_eq!(error_spans[0].kind, TokenKind::Error);
    }

    #[test]
    fn highlighted_layout_keeps_full_raw_text() {
        let theme = Theme::dark();
        let text = "Stream #0:0: Video: h264, yuv420p, 1920x1080";
        let spans = highlight_spans(text);
        let mut job = egui::text::LayoutJob::default();
        append_highlighted(
            &mut job,
            text,
            &spans,
            &egui::FontId::monospace(12.0),
            theme,
        );
        assert_eq!(job.text, text, "高亮片段间文本不得丢失");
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
        // 设置「任务日志性能计数器」（`queue.log_performance`）→ 日志窗底部计数器行显隐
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
        assert!(empty_shown
            .iter()
            .any(|text| text.contains("当前任务没有活动进程")));
        let empty_hidden = render_window_texts(false, false);
        assert!(!empty_hidden
            .iter()
            .any(|text| text.contains("当前任务没有活动进程")));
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

    // ---- R9：单窗口多任务 Tab 状态机 ----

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
        // 关闭当前（b）→ 右邻 c 激活。
        assert_eq!(state.close_active_tab().as_deref(), Some("b"));
        assert_eq!(state.tab_count(), 2);
        assert_eq!(state.active_task_id(), Some("c"));
        // 关闭最后的右邻（c）→ 回退左邻 a。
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
        assert!(texts
            .iter()
            .any(|text| text.contains("ffmpeg version 8.1.3")));
        assert!(texts.iter().any(|text| text.contains("CPU 187.5%")));
    }
}
