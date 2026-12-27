//! 查看参数窗口：参数总览 + 实际命令行快照 + 复制。
//!
//! 数据来自 [`crate::pages::queue::QueueTaskUi`] 的 `parameter_overview` /
//! `command_line`（适配层从 core 预设与命令生成器取得）；本窗口只负责展示与复制。

use crate::time::Duration;
use std::sync::{Arc, Mutex};

use crate::time::Instant;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::overview::OverviewDocument;

use crate::components::overview::{OverviewSurface, OverviewViewConfig, show_document};
use crate::highlight::{HighlightedText, HighlightedTextStyle};
use crate::pages::queue::QueueTaskUi;
use crate::remote::browser::{CopyFeedback, CopyProgress};
use crate::theme::{self, Theme};
use crate::widgets;

/// 实际命令行高亮缓存：页面状态持有（克隆共享同一实例，缓存键含文本/主题/宽度）。
#[derive(Clone, Default)]
struct CommandHighlight(Arc<Mutex<HighlightedText>>);

impl std::fmt::Debug for CommandHighlight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CommandHighlight")
    }
}

impl CommandHighlight {
    fn show(&self, ui: &mut egui::Ui, text: &str, theme: &Theme, style: &HighlightedTextStyle) {
        let mut highlight = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = highlight.show(ui, "queue-params-command", text, theme, style);
    }
}

/// 查看参数窗口的页面局部状态。
#[derive(Debug, Clone, Default)]
pub struct ParamsViewState {
    /// 窗口是否打开。
    pub open: bool,
    /// 当前查看的任务 id。
    pub task_id: Option<String>,
    /// 复制按钮反馈时间。
    copied_at: Option<Instant>,
    /// 实际命令行高亮缓存（本窗口唯一实例）。
    command_highlight: CommandHighlight,
    /// 浏览器异步剪贴板待确认状态：成功/失败只在确认后反馈（不预发「已复制」）。
    copy_feedback: CopyFeedback,
}

impl ParamsViewState {
    /// 打开指定任务的参数窗口。
    pub fn open_task(&mut self, task_id: impl Into<String>) {
        self.task_id = Some(task_id.into());
        self.open = true;
        self.copy_feedback = CopyFeedback::default();
    }

    /// 关闭窗口。
    pub fn close(&mut self) {
        self.open = false;
        self.copy_feedback = CopyFeedback::default();
    }

    /// 复制成功反馈。
    pub fn mark_copied(&mut self) {
        self.copied_at = Some(Instant::now());
    }

    /// 是否刚复制过（按钮短暂显示「已复制」）。
    pub fn copied_recently(&self) -> bool {
        self.copied_at
            .is_some_and(|at| at.elapsed() < Duration::from_millis(1200))
    }
}

/// 窗口动作结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamsWindowOutcome {
    /// 用户关闭窗口（本帧）。
    pub closed: bool,
    /// 本帧二级窗口外框矩形（无窗口时为 `None`；布局回归测试用）。
    pub window_rect: Option<egui::Rect>,
    /// 复制失败时需展示的可见通知（成功/未复制为 `None`；由队列页统一通知）。
    pub notice: Option<String>,
}

/// 窗口标题。
fn window_title(state: &ParamsViewState, task: Option<&QueueTaskUi>) -> String {
    let name = task
        .map(|task| task.name.clone())
        .or_else(|| state.task_id.clone())
        .unwrap_or_default();
    if name.is_empty() {
        "查看任务参数".to_owned()
    } else {
        format!("查看任务参数 - {name}")
    }
}

/// 查看参数窗口列底复制按钮（3FUI 355/357×32；背景接入主题 button_bg/hover/pressed）。
fn queue_params_button(ui: &mut egui::Ui, text: &str, width: f32) -> egui::Response {
    let theme = theme::current(ui.ctx());
    let style = widgets::ButtonStyle::themed(&theme, theme.font_button, Some(theme.corner_sm()));
    widgets::surface_button_centered(ui, text, width.max(80.0), 32.0, style)
}

/// 渲染查看参数窗口。
pub fn show(
    ctx: &egui::Context,
    theme: Theme,
    state: &mut ParamsViewState,
    task: Option<&QueueTaskUi>,
) -> ParamsWindowOutcome {
    let mut outcome = ParamsWindowOutcome::default();
    if !state.open {
        return outcome;
    }
    // 浏览器异步剪贴板只有确认完成才更新「已复制」或显示失败通知。
    match state.copy_feedback.poll() {
        CopyProgress::Done(Ok(())) => state.mark_copied(),
        CopyProgress::Done(Err(notice)) => outcome.notice = Some(notice),
        CopyProgress::Pending => {}
    }
    let mut open = state.open;
    let window = widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-queue-params-window"),
        window_title(state, task),
    )
    .open(&mut open)
    // 3FUI `Form_v6_编码队列_查看参数` ClientSize 742×537：左参数总览 370 + 右命令行 372。
    .fixed_size(egui::vec2(742.0, 537.0))
    .resizable(false)
    .show(ctx, |ui| {
        let Some(task) = task else {
            // 3FUI 窗口以打开时的快照构造；任务被移除后不再显示内容。
            return;
        };
        // 3FUI 双栏：左「参数总览」370 宽 + 右「实际命令行」372 宽，各列底部复制按钮。
        let column_height = (ui.available_height() - 6.0).max(120.0);
        // 空文档回退：显示与复制同源（页面回退文本保持既有空态文案）。
        let empty_fallback = (task.parameter_overview.lines().is_empty()
            && task.parameter_overview.fallback.is_empty())
        .then(|| OverviewDocument::from_lines(Vec::new(), "没有可显示的任务参数"));
        let overview_document = empty_fallback.as_ref().unwrap_or(&task.parameter_overview);
        ui.horizontal_top(|ui| {
            let left_width = 370.0_f32.min((ui.available_width() - 8.0) * 0.5);
            let right_width = (ui.available_width() - left_width - 8.0).max(240.0);
            ui.allocate_ui_with_layout(
                egui::vec2(left_width, column_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(left_width);
                    ui.horizontal(|ui| {
                        widgets::section_title(ui, "参数总览");
                    });
                    let overview_height = (ui.available_height() - 4.0 - 32.0).max(80.0);
                    let overview_width = ui.available_width().max(1.0);
                    let (overview_rect, _) = ui.allocate_exact_size(
                        egui::vec2(overview_width, overview_height),
                        egui::Sense::hover(),
                    );
                    let mut overview_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("queue-params-overview-ui")
                            .max_rect(overview_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    overview_ui.set_clip_rect(overview_rect);
                    let _ = show_document(
                        &mut overview_ui,
                        theme,
                        overview_document,
                        "queue-params-overview",
                        OverviewViewConfig {
                            show_line_numbers: true,
                            surface: OverviewSurface::List,
                            padding: egui::Margin {
                                left: 10,
                                // 与滚动条的间距由全局滚动条内容间距统一提供。
                                right: 0,
                                top: 8,
                                bottom: 10,
                            },
                            font: egui::FontId::proportional(theme.font_small),
                            line_height: Some(20.0),
                            wrap: true,
                            gutter_min_width: 29.0,
                            gutter_gap: 10.0,
                        },
                    );
                    ui.add_space(4.0);
                    let copied_recently = state.copied_recently();
                    let copy_overview = queue_params_button(
                        ui,
                        if copied_recently {
                            "已复制参数总览"
                        } else {
                            "复制参数总览"
                        },
                        left_width - 8.0,
                    );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control(
                        "queue.view_params.copy_overview",
                        copy_overview.rect,
                    );
                    if copy_overview.clicked() {
                        match state.copy_feedback.begin(ctx, &overview_document.text()) {
                            CopyProgress::Done(Ok(())) => state.mark_copied(),
                            CopyProgress::Done(Err(notice)) => outcome.notice = Some(notice),
                            CopyProgress::Pending => {}
                        }
                    }
                },
            );
            // 水平布局的 item_spacing 已提供 8px 列间距；不再显式 add_space，
            // 否则列宽 + 双倍间距会超出窗口宽度，把固定尺寸窗口撑宽约 8px，
            // 导致标题栏右侧露出一条窗口底色（用户反馈的“浅色边界未覆盖完整”）。
            ui.allocate_ui_with_layout(
                egui::vec2(right_width, column_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(right_width);
                    widgets::section_title(ui, "实际命令行");
                    let command_height = (ui.available_height() - 4.0 - 32.0).max(80.0);
                    let command_scroll = egui::ScrollArea::vertical()
                        .id_salt("queue-params-command-scroll")
                        .auto_shrink([false, false])
                        .max_height(command_height)
                        .show(ui, |ui| {
                            if task.command_line.trim().is_empty() {
                                widgets::wrapped_label(
                                    ui,
                                    "没有可显示的命令行快照",
                                    theme.text_secondary,
                                    theme.font_small,
                                );
                            } else {
                                egui::Frame::NONE
                                    .fill(theme.input_bg)
                                    .corner_radius(theme.corner_md())
                                    .inner_margin(egui::Margin::same(10))
                                    .show(ui, |ui| {
                                        let wrap_width = ui.available_width().max(1.0);
                                        let style = HighlightedTextStyle {
                                            font: egui::FontId::monospace(
                                                theme.font_mono.max(11.0),
                                            ),
                                            base_color: theme.text,
                                            wrap_width,
                                            line_height: Some(20.0),
                                            selectable: true,
                                        };
                                        state.command_highlight.show(
                                            ui,
                                            &task.command_line,
                                            &theme,
                                            &style,
                                        );
                                    });
                            }
                        });
                    crate::wheel::record_scroll_target(
                        ui,
                        &command_scroll,
                        crate::wheel::TargetKind::Text,
                        20.0,
                    );
                    ui.add_space(4.0);
                    let copied_recently = state.copied_recently();
                    let copy_command = queue_params_button(
                        ui,
                        if copied_recently {
                            "已复制实际命令行"
                        } else {
                            "复制实际命令行"
                        },
                        right_width - 8.0,
                    );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("queue.view_params.copy_command", copy_command.rect);
                    if copy_command.clicked() {
                        match state.copy_feedback.begin(ctx, &task.command_line) {
                            CopyProgress::Done(Ok(())) => state.mark_copied(),
                            CopyProgress::Done(Err(notice)) => outcome.notice = Some(notice),
                            CopyProgress::Pending => {}
                        }
                    }
                },
            );
        });
    });
    // Esc 关闭查看参数窗口（标准对话框行为）。
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        open = false;
    }
    if let Some(response) = window {
        outcome.window_rect = Some(response.response.rect);
    }
    state.open = open;
    if !open {
        state.close();
        outcome.closed = true;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    use ffmpegfreeui_rs_core::preset::overview::{
        OverviewCategory, OverviewDocument, OverviewLine,
    };
    use ffmpegfreeui_rs_core::queue::log::TokenKind;

    #[derive(Debug, Clone)]
    struct ParamsText {
        text: String,
        sections: Vec<(String, egui::Color32)>,
        rect: egui::Rect,
        first_row: egui::Rect,
        rows: Vec<egui::Rect>,
        font_id: egui::FontId,
    }

    #[derive(Debug, Clone)]
    struct ParamsRect {
        rect: egui::Rect,
        fill: egui::Color32,
    }

    fn collect_params_output(output: &egui::FullOutput) -> (Vec<ParamsText>, Vec<ParamsRect>) {
        fn walk(shape: &egui::Shape, texts: &mut Vec<ParamsText>, rects: &mut Vec<ParamsRect>) {
            match shape {
                egui::Shape::Text(text) => {
                    let Some(first_section) = text.galley.job.sections.first() else {
                        return;
                    };
                    let sections = text
                        .galley
                        .job
                        .sections
                        .iter()
                        .map(|section| {
                            let range = section.byte_range.start.0..section.byte_range.end.0;
                            (
                                text.galley
                                    .job
                                    .text
                                    .get(range)
                                    .unwrap_or_default()
                                    .to_owned(),
                                section.format.color,
                            )
                        })
                        .collect::<Vec<_>>();
                    let rows = text
                        .galley
                        .rows
                        .iter()
                        .map(|row| row.rect().translate(text.pos.to_vec2()))
                        .collect::<Vec<_>>();
                    let Some(first_row) = rows.first().copied() else {
                        return;
                    };
                    texts.push(ParamsText {
                        text: text.galley.text().to_owned(),
                        sections,
                        rect: text.galley.rect.translate(text.pos.to_vec2()),
                        first_row,
                        rows,
                        font_id: first_section.format.font_id.clone(),
                    });
                }
                egui::Shape::Rect(rect) if rect.fill.a() > 0 => {
                    rects.push(ParamsRect {
                        rect: rect.rect,
                        fill: rect.fill,
                    });
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, texts, rects);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts, &mut rects);
        }
        (texts, rects)
    }

    fn raw_input(events: Vec<egui::Event>, time: f64) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            time: Some(time),
            events,
            ..egui::RawInput::default()
        }
    }

    /// 渲染一帧；`time` 递增以推进二级窗口 0.15s 入场动画至不透明完成态。
    fn render_once(
        ctx: &egui::Context,
        theme: Theme,
        state: &mut ParamsViewState,
        task: &QueueTaskUi,
        events: Vec<egui::Event>,
        time: f64,
    ) -> (egui::FullOutput, ParamsWindowOutcome) {
        let mut outcome = ParamsWindowOutcome::default();
        let mut output = ctx.run_pass(raw_input(events, time), |ctx| {
            outcome = show(ctx, theme, state, Some(task));
        });
        output.textures_delta.clear();
        (output, outcome)
    }

    fn render_settled(
        theme: Theme,
        state: &mut ParamsViewState,
        task: &QueueTaskUi,
    ) -> (egui::Context, egui::FullOutput, ParamsWindowOutcome) {
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let mut outcome = ParamsWindowOutcome::default();
        let mut last = None;
        for frame in 0..3 {
            let (output, current) =
                render_once(&ctx, theme, state, task, Vec::new(), frame as f64 * 0.2);
            outcome = current;
            last = Some(output);
        }
        (ctx, last.expect("至少渲染一帧"), outcome)
    }

    fn press(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn release(pos: egui::Pos2) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn click_button_copy_text(task: &QueueTaskUi, theme: Theme, label: &str) -> String {
        let mut state = ParamsViewState::default();
        state.open_task("task-1");
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let mut center = None;
        for frame in 0..3 {
            let (output, _) = render_once(
                &ctx,
                theme,
                &mut state,
                task,
                Vec::new(),
                frame as f64 * 0.2,
            );
            let (texts, _) = collect_params_output(&output);
            center = texts
                .iter()
                .find(|text| text.text == label)
                .map(|text| text.rect.center());
        }
        let center = center.unwrap_or_else(|| panic!("查看参数窗口缺少按钮「{label}」"));
        let _ = render_once(
            &ctx,
            theme,
            &mut state,
            task,
            vec![egui::Event::PointerMoved(center)],
            0.6,
        );
        let _ = render_once(&ctx, theme, &mut state, task, vec![press(center)], 0.8);
        let (output, _) = render_once(&ctx, theme, &mut state, task, vec![release(center)], 1.0);
        output
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("点击「{label}」应产生 CopyText 命令"))
    }

    fn sample_task() -> QueueTaskUi {
        let video_prefix = "视频编码器：";
        let audio_prefix = "音频编码器：";
        let overview = OverviewDocument::from_lines(
            vec![
                OverviewLine {
                    text: format!("{video_prefix}libx264"),
                    category: OverviewCategory::Video,
                    label_len: video_prefix.len(),
                    warning: false,
                },
                OverviewLine::warning(
                    "警告：没有指定输出容器，常规输出文件可能无法生成正确扩展名，这条较长警告用于确认查看参数左栏自动换行时续行仍使用 20px 行距且续行不重复编号。",
                ),
                OverviewLine {
                    text: format!("{audio_prefix}aac"),
                    category: OverviewCategory::Audio,
                    label_len: audio_prefix.len(),
                    warning: false,
                },
                OverviewLine {
                    text: "续行值：保持正文色".to_owned(),
                    category: OverviewCategory::Audio,
                    label_len: 0,
                    warning: false,
                },
            ],
            "未设置参数",
        );
        QueueTaskUi {
            id: "task-1".to_owned(),
            name: "任务一".to_owned(),
            parameter_overview: overview,
            command_line: "ffmpeg -hide_banner -i \"in.mkv\" -c:v libx264 -b:v 5000k out.mp4"
                .to_owned(),
            ..QueueTaskUi::default()
        }
    }

    #[test]
    fn params_state_helpers() {
        let mut state = ParamsViewState::default();
        assert!(!state.open);
        state.open_task("task-1");
        assert!(state.open);
        assert_eq!(state.task_id.as_deref(), Some("task-1"));
        assert!(!state.copied_recently());
        state.mark_copied();
        assert!(state.copied_recently());
        state.close();
        assert!(!state.open);
    }

    #[test]
    fn window_renders_headless_with_secondary_style() {
        let ctx = egui::Context::default();
        Theme::dark().apply(&ctx, 1.0);
        let mut state = ParamsViewState::default();
        state.open_task("task-1");
        let task = sample_task();
        let mut last_rect = None;
        for frame in 0..2 {
            let (_output, outcome) = render_once(
                &ctx,
                Theme::dark(),
                &mut state,
                &task,
                Vec::new(),
                frame as f64 * 0.2,
            );
            assert!(!outcome.closed, "窗口应保持打开");
            last_rect = outcome.window_rect;
        }
        assert!(state.open, "无输入时窗口应保持打开");
        let rect = last_rect.expect("应返回窗口外框矩形");
        assert!(
            (rect.width() - 742.0).abs() <= 1.0,
            "固定尺寸 742 的查看参数窗不应被内容撑宽（否则标题栏右侧会露出窗口底色）：{rect:?}"
        );
    }

    /// 左栏使用共享 `OverviewView`：行号、类别前缀色、警告整行、续行正文色与 20px 行距；
    /// 右栏使用共享 `HighlightedText`：等宽、可选、高亮分段且原文完整。
    #[test]
    fn window_uses_shared_overview_and_highlighted_command() {
        let task = sample_task();
        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let mut state = ParamsViewState::default();
            state.open_task("task-1");
            let (_ctx, output, outcome) = render_settled(theme, &mut state, &task);
            let (texts, rects) = collect_params_output(&output);
            let window = outcome.window_rect.expect("应返回窗口外框");
            assert!(
                (window.width() - 742.0).abs() <= 1.0,
                "{theme_name} 固定尺寸 742 不应被内容撑宽：{window:?}"
            );
            assert!(
                rects
                    .iter()
                    .any(|rect| rect.fill == theme.list_surface && rect.rect.height() > 100.0),
                "{theme_name} 左栏应使用 List 表面绘制共享总览"
            );

            let lines = task.parameter_overview.lines();
            for (index, line) in lines.iter().enumerate() {
                let number = texts
                    .iter()
                    .find(|text| text.text == (index + 1).to_string())
                    .unwrap_or_else(|| panic!("{theme_name} 左栏缺少行号 {}", index + 1));
                let body = texts
                    .iter()
                    .find(|text| text.text == line.text)
                    .unwrap_or_else(|| panic!("{theme_name} 左栏缺少总览行「{}」", line.text));
                assert_eq!(number.sections, vec![(number.text.clone(), theme.text)]);
                assert!(
                    (number.first_row.center().y - body.first_row.center().y).abs() <= 0.75,
                    "{theme_name} 行号与首行正文应共轴"
                );
                if line.warning {
                    assert_eq!(
                        body.sections,
                        vec![(
                            line.text.clone(),
                            crate::components::overview::warning_color(&theme)
                        )],
                        "{theme_name} 警告行应整行使用共享警告色"
                    );
                } else if line.label_len == 0 {
                    assert_eq!(
                        body.sections,
                        vec![(line.text.clone(), theme.text)],
                        "{theme_name} 续行应整行正文色"
                    );
                } else {
                    let prefix = &line.text[..line.label_len];
                    let rest = &line.text[line.label_len..];
                    assert_eq!(
                        body.sections,
                        vec![
                            (
                                prefix.to_owned(),
                                crate::components::overview::category_color(&theme, line.category)
                            ),
                            (rest.to_owned(), theme.text),
                        ],
                        "{theme_name} 名称前缀应按类别着色"
                    );
                    for pair in body.rows.windows(2) {
                        assert!(
                            ((pair[1].top() - pair[0].top()) - 20.0).abs() <= 0.75,
                            "{theme_name} 左栏续行应使用 20px 行距：{:?}",
                            body.rows
                        );
                    }
                }
            }

            let command = texts
                .iter()
                .find(|text| text.text == task.command_line)
                .unwrap_or_else(|| panic!("{theme_name} 右栏应显示完整实际命令行"));
            assert_eq!(command.font_id.family, egui::FontFamily::Monospace);
            assert_eq!(
                command
                    .sections
                    .iter()
                    .map(|(fragment, _)| fragment.as_str())
                    .collect::<String>(),
                task.command_line,
                "{theme_name} 高亮片段拼回应与原文一致，不丢字"
            );
            let option_color = crate::highlight::span_color(&theme, TokenKind::Option);
            assert!(
                command
                    .sections
                    .iter()
                    .any(|(fragment, color)| *color == option_color
                        && fragment.contains("-hide_banner")),
                "{theme_name} 右栏命令行应由共享高亮器着色：{:?}",
                command.sections
            );
            assert!(
                command
                    .sections
                    .iter()
                    .any(|(_, color)| *color != theme.text),
                "{theme_name} 右栏命令行不得为单色纯文本"
            );
        }
    }

    /// 左栏复制内容来自 `OverviewDocument::text()`，右栏复制原始命令行。
    #[test]
    fn copy_buttons_copy_overview_document_text_and_command_line() {
        let task = sample_task();
        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let left = click_button_copy_text(&task, theme, "复制参数总览");
            assert_eq!(
                left,
                task.parameter_overview.text(),
                "{theme_name} 复制参数总览应与 OverviewDocument::text() 同源"
            );
            let right = click_button_copy_text(&task, theme, "复制实际命令行");
            assert_eq!(
                right, task.command_line,
                "{theme_name} 复制实际命令行应复制原始命令行快照"
            );
        }
    }

    /// 空文档回退：显示与复制都使用页面回退文本（保持既有空态文案）。
    #[test]
    fn empty_overview_falls_back_to_no_parameter_message() {
        let task = QueueTaskUi {
            id: "task-empty".to_owned(),
            name: "空任务".to_owned(),
            ..QueueTaskUi::default()
        };
        let theme = Theme::dark();
        let mut state = ParamsViewState::default();
        state.open_task("task-empty");
        let (_ctx, output, _) = render_settled(theme, &mut state, &task);
        let (texts, _) = collect_params_output(&output);
        assert!(
            texts.iter().any(|text| text.text == "没有可显示的任务参数"),
            "空文档应显示回退文案：{texts:#?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.text == "没有可显示的命令行快照"),
            "空命令行应保留既有回退文案：{texts:#?}"
        );
        let copied = click_button_copy_text(&task, theme, "复制参数总览");
        assert_eq!(copied, "没有可显示的任务参数");
    }

    /// 超过 16 KiB 的命令行回落纯文本：完整保留原文、无高亮分段、窗口不被撑宽。
    #[test]
    fn long_command_above_16k_falls_back_to_plain_text() {
        let long_command = format!(
            "ffmpeg -hide_banner {}",
            "-c:v libx264 -crf 23 -preset medium ".repeat(600)
        );
        assert!(
            long_command.encode_utf16().count() > 16 * 1024,
            "测试命令应超过 16 KiB UTF-16 守卫"
        );
        let task = QueueTaskUi {
            id: "task-long".to_owned(),
            name: "长命令任务".to_owned(),
            command_line: long_command.clone(),
            parameter_overview: OverviewDocument::from_plain("视频编码器：libx264"),
            ..QueueTaskUi::default()
        };
        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let mut state = ParamsViewState::default();
            state.open_task("task-long");
            let (_ctx, output, outcome) = render_settled(theme, &mut state, &task);
            let window = outcome.window_rect.expect("应返回窗口外框");
            assert!(
                (window.width() - 742.0).abs() <= 1.0,
                "{theme_name} 超长命令行不应撑宽固定窗口：{window:?}"
            );
            let (texts, _) = collect_params_output(&output);
            let command = texts
                .iter()
                .find(|text| text.text == long_command)
                .unwrap_or_else(|| panic!("{theme_name} 超长命令行应完整保留原文"));
            assert_eq!(
                command.sections,
                vec![(long_command.clone(), theme.text)],
                "{theme_name} 超过 16 KiB 应回落纯文本（无高亮分段）"
            );
            for text in &texts {
                assert!(
                    text.rect.left() >= window.left() - 1.0
                        && text.rect.right() <= window.right() + 1.0,
                    "{theme_name} 超长命令行文本越出窗口：{:?} vs {window:?}",
                    text.rect
                );
            }
            let copied = click_button_copy_text(&task, theme, "复制实际命令行");
            assert_eq!(
                copied, long_command,
                "{theme_name} 超长命令行复制应完整保留原文"
            );
        }
    }

    /// 0.75–2.0 缩放与固定 742 宽度：窗口尺寸不变，内容不水平溢出。
    #[test]
    fn window_stays_742_and_does_not_overflow_across_scales() {
        let task = sample_task();
        for scale in [0.75_f32, 1.0, 1.25, 1.5, 2.0] {
            let theme = Theme::dark();
            let ctx = egui::Context::default();
            theme.apply(&ctx, scale);
            let mut state = ParamsViewState::default();
            state.open_task("task-1");
            let mut outcome = ParamsWindowOutcome::default();
            let mut output = None;
            for frame in 0..3 {
                let (current, current_outcome) = render_once(
                    &ctx,
                    theme,
                    &mut state,
                    &task,
                    Vec::new(),
                    frame as f64 * 0.2,
                );
                outcome = current_outcome;
                output = Some(current);
            }
            let window = outcome.window_rect.expect("应返回窗口外框");
            assert!(
                (window.width() - 742.0).abs() <= 1.0,
                "缩放 {scale} 下固定窗口宽度应保持 742：{window:?}"
            );
            let (texts, rects) = collect_params_output(&output.expect("至少渲染一帧"));
            for text in &texts {
                assert!(
                    text.rect.left() >= window.left() - 1.0
                        && text.rect.right() <= window.right() + 1.0,
                    "缩放 {scale} 文本「{}」越出窗口：{:?} vs {window:?}",
                    text.text,
                    text.rect
                );
            }
            for rect in &rects {
                assert!(
                    rect.rect.left() >= window.left() - 1.0
                        && rect.rect.right() <= window.right() + 1.0,
                    "缩放 {scale} 矩形越出窗口：{:?} vs {window:?}",
                    rect.rect
                );
            }
        }
    }

    /// 查看参数窗口底部复制按钮：保持 32 高与既有圆角，背景按主题
    /// button_bg/hover/pressed 切换。
    /// 浏览器异步剪贴板拒绝/成功：确认前不得标记「已复制」，失败只产生失败通知。
    #[test]
    fn view_params_async_copy_marks_copied_only_after_confirmation() {
        use crate::remote::browser::{BrowserOps, CopyProgress, CopyRequest, FileInputData};
        use std::sync::Mutex;

        #[derive(Default)]
        struct PendingOps {
            ready: Mutex<Option<Result<(), String>>>,
        }

        impl BrowserOps for PendingOps {
            fn download(&self, _url: &str, _filename: &str) {}
            fn copy_text(&self, _text: &str) -> bool {
                true
            }
            fn begin_copy(&self, _text: &str) -> CopyRequest {
                CopyRequest::Pending(1)
            }
            fn poll_copy_result(&self, ticket: u64) -> Option<Result<(), String>> {
                (ticket == 1)
                    .then(|| self.ready.lock().unwrap().take())
                    .flatten()
            }
            fn set_dirty_guard(&self, _enabled: bool) {}
            fn open_file_input(&self, _accept: &str, _callback_id: u64) {}
            fn poll_file_input(&self, _callback_id: u64) -> Option<Result<FileInputData, String>> {
                None
            }
        }

        let ctx = egui::Context::default();
        let ops = PendingOps::default();
        let mut state = ParamsViewState::default();
        state.open_task("task-1");
        assert_eq!(
            state.copy_feedback.begin_with(&ctx, Some(&ops), "参数总览"),
            CopyProgress::Pending
        );
        assert!(
            !state.copied_recently(),
            "async clipboard write must not show 已复制 before confirmation"
        );
        assert_eq!(
            state.copy_feedback.poll_with(Some(&ops)),
            CopyProgress::Pending
        );
        *ops.ready.lock().unwrap() = Some(Err("复制失败：剪贴板不可用".to_owned()));
        assert_eq!(
            state.copy_feedback.poll_with(Some(&ops)),
            CopyProgress::Done(Err("复制失败：剪贴板不可用".to_owned()))
        );
        assert!(!state.copied_recently(), "failure must not mark copied");

        // Confirmed success marks copied.
        let mut state = ParamsViewState::default();
        state.open_task("task-1");
        let ops = PendingOps::default();
        assert_eq!(
            state.copy_feedback.begin_with(&ctx, Some(&ops), "命令行"),
            CopyProgress::Pending
        );
        assert!(!state.copied_recently());
        *ops.ready.lock().unwrap() = Some(Ok(()));
        let progress = state.copy_feedback.poll_with(Some(&ops));
        assert_eq!(progress, CopyProgress::Done(Ok(())));
        assert!(
            !state.copied_recently(),
            "the state machine itself never marks copied; only the page maps Done(Ok) to 已复制"
        );
        // show() maps a confirmed Done(Ok) to mark_copied(); emulate that transition.
        if matches!(progress, CopyProgress::Done(Ok(()))) {
            state.mark_copied();
        }
        assert!(state.copied_recently());
    }

    #[test]
    fn queue_params_button_has_hover_and_pressed_surface() {
        fn rect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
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
            let mut shapes = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut shapes);
            }
            shapes
        }
        for mut theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let input = |events| egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 400.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input(Vec::new()), |ui| {
                rect = queue_params_button(ui, "复制参数总览", 200.0).rect;
            });
            output.textures_delta.clear();
            let has_fill = |output: &egui::FullOutput, fill| {
                rect_shapes(output)
                    .iter()
                    .any(|shape| shape.rect == rect && shape.fill == fill)
            };
            assert!(
                has_fill(&output, theme.button_bg),
                "复制按钮常态应为 button_bg"
            );
            let center = rect.center();
            let mut output = ctx.run_ui(input(vec![egui::Event::PointerMoved(center)]), |ui| {
                let _ = queue_params_button(ui, "复制参数总览", 200.0);
            });
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_bg_hover),
                "复制按钮 hover 应为 button_bg_hover"
            );
            let mut output = ctx.run_ui(
                input(vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]),
                |ui| {
                    let _ = queue_params_button(ui, "复制参数总览", 200.0);
                },
            );
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_bg_pressed),
                "复制按钮 pressed 应为 button_bg_pressed"
            );
        }
    }

    /// 回归：查看任务参数窗口两个底部复制按钮的标签应水平居中。
    ///
    /// 旧实现 `surface_button` 在纵向布局下将标签左对齐；与 v0.11.0 基线视觉不符。
    #[test]
    fn queue_params_button_labels_are_centered() {
        fn text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
                match shape {
                    egui::Shape::Text(text) => out.push((
                        text.galley.text().to_owned(),
                        text.galley.rect.translate(text.pos.to_vec2()),
                    )),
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
        for theme in [Theme::dark(), Theme::light()] {
            for label in ["复制参数总览", "复制实际命令行"] {
                let ctx = egui::Context::default();
                theme.apply(&ctx, 1.0);
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 300.0),
                    )),
                    ..Default::default()
                };
                let mut button_rect = egui::Rect::NOTHING;
                let mut output = ctx.run_ui(input, |ui| {
                    button_rect = queue_params_button(ui, label, 300.0).rect;
                });
                output.textures_delta.clear();
                let text = text_rects(&output)
                    .into_iter()
                    .find(|(text, _)| text == label)
                    .map(|(_, rect)| rect)
                    .unwrap_or_else(|| panic!("查看参数按钮应绘制标签「{label}」"));
                assert!(
                    (text.center().x - button_rect.center().x).abs() <= 1.5,
                    "查看参数按钮「{label}」标签应居中：label={text:?} button={button_rect:?}"
                );
            }
        }
    }
}
