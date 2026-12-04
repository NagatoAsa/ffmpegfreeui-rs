//! 任务日志窗口（Task 31）：显示模式 / 复制当前视图 / 自动滚动到底部 / 语法高亮 / 性能计数器行。
//!
//! 复刻 3FUI `Form_v6_编码队列_任务日志`：
//! - 只显示日志条目的原始文本（3FUI `获取日志条目显示文本` 仅去掉 CR/LF，不添加时间/阶段前缀）；
//! - 「当前阶段输出」按当前步骤显示名精确过滤，阶段变化时强制重载；
//! - 日志行按 `FFmpeg输出语法高亮器_v6` 的 token 规则多色渲染（错误/警告整行优先）；
//! - 底部性能计数器按设置显示，文案对齐 3FUI（无进程/不可用/CPU+RAM+GPU）。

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

/// 日志窗口页面局部状态（仅本窗口使用）。
#[derive(Debug, Clone)]
pub struct LogWindowState {
    /// 窗口是否打开。
    pub open: bool,
    /// 当前查看的任务 id。
    pub task_id: Option<String>,
    /// 空状态文本（未选择任务 / 多选时不显示任务日志 / 任务已移除）。
    pub notice: Option<String>,
    /// 显示模式。
    pub mode: LogDisplayMode,
    /// 是否自动滚动到底部。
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
}

impl Default for LogWindowState {
    fn default() -> Self {
        Self {
            open: false,
            task_id: None,
            notice: None,
            mode: LogDisplayMode::default(),
            auto_scroll: true,
            copied_at: None,
            cached_version: u64::MAX,
            cached_structure_version: u64::MAX,
            cached_mode: None,
            cached_stage: None,
            cached_lines: Vec::new(),
        }
    }
}

impl LogWindowState {
    /// 打开指定任务的日志窗口（重置缓存以便立即重建）。
    pub fn open_task(&mut self, task_id: impl Into<String>) {
        self.task_id = Some(task_id.into());
        self.notice = None;
        self.open = true;
        self.invalidate();
    }

    /// 打开空状态（未选择任务 / 多选不显示日志 / 任务已移除）。
    pub fn show_notice(&mut self, message: impl Into<String>) {
        self.task_id = None;
        self.notice = Some(message.into());
        self.open = true;
        self.invalidate();
    }

    /// 关闭窗口。
    pub fn close(&mut self) {
        self.open = false;
    }

    /// 失效渲染缓存。
    pub fn invalidate(&mut self) {
        self.cached_version = u64::MAX;
        self.cached_structure_version = u64::MAX;
        self.cached_mode = None;
        self.cached_stage = None;
        self.cached_lines.clear();
    }

    /// 手动复制反馈。
    pub fn mark_copied(&mut self) {
        self.copied_at = Some(Instant::now());
    }

    /// 当前缓存的日志行数。
    pub fn line_count(&self) -> usize {
        self.cached_lines.len()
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

/// 窗口动作结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogWindowOutcome {
    /// 用户关闭窗口（本帧）。
    pub closed: bool,
}

/// 窗口标题（3FUI：有任务 `任务日志 - 名称`，空状态 `编码队列任务日志`）。
fn window_title(log: Option<&QueueLogUi>) -> String {
    match log {
        Some(log) if !log.task_name.is_empty() => format!("任务日志 - {}", log.task_name),
        _ => "编码队列任务日志".to_owned(),
    }
}

/// 渲染任务日志窗口。
///
/// - `log` 为 [`crate::pages::queue::QueueUiSnapshot::log`]（未请求/未接线时为 `None`）；
/// - `current_stage` 为当前任务步骤显示名（`CurrentStage` 模式精确过滤）；
/// - `show_performance` 跟随设置「任务日志性能计数器」；
/// - 关闭按钮/右上角 X 关闭时返回 `closed = true`，调用方负责通知适配层 `CloseLog`。
pub fn show(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut LogWindowState,
    log: Option<&QueueLogUi>,
) -> LogWindowOutcome {
    // 兼容既有调用（截图/演示钩子）：默认显示全部阶段与性能计数器。
    show_with_context(ctx, theme, state, log, None, true)
}

/// 同 [`show`]，额外传入当前步骤显示名与性能计数器可见性（队列页使用）。
pub fn show_with_context(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut LogWindowState,
    log: Option<&QueueLogUi>,
    current_stage: Option<&str>,
    show_performance: bool,
) -> LogWindowOutcome {
    let mut outcome = LogWindowOutcome::default();
    if !state.open {
        return outcome;
    }
    // 3FUI 日志刷新计时器 500ms。
    ctx.request_repaint_after(Duration::from_millis(500));

    let stage_owned = current_stage
        .filter(|stage| !stage.is_empty())
        .map(str::to_owned);
    let stage_changed = state.cached_stage != stage_owned;
    let rebuild = stage_changed
        || state.cached_mode != Some(state.mode)
        || log.is_some_and(|log| {
            log.version != state.cached_version
                || log.structure_version != state.cached_structure_version
        });
    if rebuild {
        let entries: Vec<&QueueLogEntryUi> = log
            .map(|log| {
                log.entries
                    .iter()
                    .filter(|entry| state.mode.keeps(entry, current_stage))
                    .collect()
            })
            .unwrap_or_default();
        state.cached_lines = entries
            .into_iter()
            .map(|entry| LogLineView {
                text: entry.text.clone(),
                color: log_line_color(theme, entry),
                is_error: entry.is_error || entry.level == QueueLogLevel::Error,
                spans: highlight_spans(&entry.text),
            })
            .collect();
        state.cached_version = log.map_or(u64::MAX, |log| log.version);
        state.cached_structure_version = log.map_or(u64::MAX, |log| log.structure_version);
        state.cached_mode = Some(state.mode);
        state.cached_stage = stage_owned;
    }

    let mut open = state.open;
    egui::Window::new(window_title(log))
        .id(egui::Id::unique("freefui-task-log-window"))
        .open(&mut open)
        // 3FUI `Form_v6_编码队列_任务日志` ClientSize 634×461（最小 650×500 为外框尺寸）。
        .fixed_size(egui::vec2(634.0, 461.0))
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let mut mode_label = state.mode.label().to_owned();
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
                    state.mode = LogDisplayMode::from_label(&mode_label);
                    state.invalidate();
                }
                ui.add_space(8.0);
                let _ = widgets::switch_field(
                    ui,
                    "log-auto-scroll",
                    &mut state.auto_scroll,
                    "自动滚动到底部",
                );
                ui.add_space(8.0);
                let copied_recently = state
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
                    ctx.copy_text(log_text(&state.cached_lines));
                    state.mark_copied();
                }
            });

            // 性能计数器行（3FUI `MB_任务性能计数器`，按设置显隐）。
            if show_performance {
                if let Some(log) = log {
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(performance_text(&log.performance))
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                    );
                } else {
                    // 空状态 / 无日志时同样显示 3FUI 的「当前任务没有活动进程」。
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(performance_text(&QueuePerformanceUi {
                            process_text: PERFORMANCE_NO_PROCESS.to_owned(),
                            ..QueuePerformanceUi::default()
                        }))
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                    );
                }
            }
            ui.add_space(4.0);
            ui.separator();

            if log.is_none() {
                if let Some(notice) = state.notice.as_deref() {
                    widgets::wrapped_label(ui, notice, theme.text_secondary, theme.font_body);
                }
                return;
            }

            let mono = egui::FontId::monospace(theme.font_mono.max(11.0));
            egui::ScrollArea::vertical()
                .id_salt("task-log-scroll")
                .auto_shrink([false, false])
                .stick_to_bottom(state.auto_scroll)
                .show(ui, |ui| {
                    for line in &state.cached_lines {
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
    state.open = open;
    if !open {
        state.close();
        outcome.closed = true;
    }
    outcome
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

    /// 无头渲染日志窗两帧。
    fn render_window_texts(show_performance: bool, with_log: bool) -> Vec<String> {
        use crate::pages::queue::{QueueLogUi, QueuePerformanceUi};
        let log = QueueLogUi {
            task_id: "task-1".to_owned(),
            task_name: "任务".to_owned(),
            version: 1,
            structure_version: 1,
            entries: vec![entry(QueueLogLevel::Output, "frame= 1", "")],
            performance: QueuePerformanceUi {
                cpu_percent: Some(42.5),
                memory_text: "120M / 300M".to_owned(),
                gpu_text: "--".to_owned(),
                process_text: "pid 1".to_owned(),
            },
        };
        let mut state = LogWindowState::default();
        state.open_task("task-1");
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 600.0),
                )),
                ..egui::RawInput::default()
            };
            let log_ref = with_log.then_some(&log);
            let mut output = ctx.run_pass(input, |ctx| {
                let _ = show_with_context(
                    ctx,
                    Theme::dark(),
                    &mut state,
                    log_ref,
                    None,
                    show_performance,
                );
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        texts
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
        assert!(state.task_id.is_none());
        assert_eq!(state.notice.as_deref(), Some("多选时不显示任务日志"));
        state.open_task("task-1");
        assert!(state.notice.is_none());
    }
}
