//! 查看参数窗口：参数总览 + 实际命令行快照 + 复制。
//!
//! 数据来自 [`crate::pages::queue::QueueTaskUi`] 的 `parameter_overview` /
//! `command_line`（适配层从 core 预设与命令生成器取得）；本窗口只负责展示与复制。

use std::time::{Duration, Instant};

use eframe::egui;

use crate::pages::queue::QueueTaskUi;
use crate::theme::{self, Theme};
use crate::widgets;

/// 查看参数窗口的页面局部状态。
#[derive(Debug, Clone, Default)]
pub struct ParamsViewState {
    /// 窗口是否打开。
    pub open: bool,
    /// 当前查看的任务 id。
    pub task_id: Option<String>,
    /// 复制按钮反馈时间。
    copied_at: Option<Instant>,
}

impl ParamsViewState {
    /// 打开指定任务的参数窗口。
    pub fn open_task(&mut self, task_id: impl Into<String>) {
        self.task_id = Some(task_id.into());
        self.open = true;
    }

    /// 关闭窗口。
    pub fn close(&mut self) {
        self.open = false;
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParamsWindowOutcome {
    /// 用户关闭窗口（本帧）。
    pub closed: bool,
    /// 本帧二级窗口外框矩形（无窗口时为 `None`；布局回归测试用）。
    pub window_rect: Option<egui::Rect>,
}

/// 参数总览的分行结果（去空行、保留原文）。
pub fn overview_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// 参数总览行是否为警告/错误行（3FUI 参数总览用红色提示）。
pub fn is_warning_overview_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("警告：")
        || trimmed.starts_with("错误：")
        || line.contains("要出事")
        || line.contains("没有指定输出容器")
        || line.contains("没有指定输出后缀")
}

/// 参数总览行颜色（警告红、普通说明文字）。
pub fn overview_line_color(theme: Theme, line: &str) -> egui::Color32 {
    if is_warning_overview_line(line) {
        theme.error
    } else {
        theme.text_secondary
    }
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

/// 查看参数窗口列底复制按钮（3FUI 355/357×32，本地实现避免改 widgets 原语）。
fn queue_params_button(ui: &mut egui::Ui, text: &str, width: f32) -> egui::Response {
    let theme = theme::current(ui.ctx());
    ui.add_sized(
        egui::vec2(width.max(80.0), 32.0),
        egui::Button::new(egui::RichText::new(text).size(theme.font_button))
            .fill(theme.button_bg)
            .corner_radius(theme.corner_sm()),
    )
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
                    egui::ScrollArea::vertical()
                        .id_salt("queue-params-overview-scroll")
                        .auto_shrink([false, false])
                        .max_height((column_height - 36.0).max(80.0))
                        .show(ui, |ui| {
                            let overview = overview_lines(&task.parameter_overview);
                            if overview.is_empty() {
                                widgets::wrapped_label(
                                    ui,
                                    "没有可显示的任务参数",
                                    theme.text_secondary,
                                    theme.font_small,
                                );
                            } else {
                                for line in overview {
                                    widgets::wrapped_label(
                                        ui,
                                        line.to_owned(),
                                        overview_line_color(theme, line),
                                        theme.font_small,
                                    );
                                }
                            }
                        });
                    ui.add_space(4.0);
                    let copied_recently = state.copied_recently();
                    if queue_params_button(
                        ui,
                        if copied_recently {
                            "已复制参数总览"
                        } else {
                            "复制参数总览"
                        },
                        left_width - 8.0,
                    )
                    .clicked()
                    {
                        ctx.copy_text(task.parameter_overview.clone());
                        state.mark_copied();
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
                    egui::ScrollArea::both()
                        .id_salt("queue-params-command-scroll")
                        .auto_shrink([false, false])
                        .max_height((column_height - 36.0).max(80.0))
                        .show(ui, |ui| {
                            if task.command_line.trim().is_empty() {
                                widgets::wrapped_label(
                                    ui,
                                    "没有可显示的命令行快照",
                                    theme.text_secondary,
                                    theme.font_small,
                                );
                            } else {
                                let mono = egui::FontId::monospace(theme.font_mono.max(11.0));
                                egui::Frame::NONE
                                    .fill(theme.input_bg)
                                    .corner_radius(theme.corner_md())
                                    .inner_margin(egui::Margin::same(10))
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&task.command_line)
                                                    .font(mono)
                                                    .color(theme.text),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    });
                            }
                        });
                    ui.add_space(4.0);
                    let copied_recently = state.copied_recently();
                    if queue_params_button(
                        ui,
                        if copied_recently {
                            "已复制实际命令行"
                        } else {
                            "复制实际命令行"
                        },
                        right_width - 8.0,
                    )
                    .clicked()
                    {
                        ctx.copy_text(task.command_line.clone());
                        state.mark_copied();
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

    #[test]
    fn overview_lines_skip_blank_lines() {
        let text = "参数总览第一行\n\n  警告：没有指定输出容器  \n第三行\n";
        assert_eq!(
            overview_lines(text),
            vec!["参数总览第一行", "  警告：没有指定输出容器", "第三行"]
        );
        assert!(overview_lines("   \n\n").is_empty());
    }

    #[test]
    fn overview_warning_classification() {
        let theme = Theme::dark();
        assert!(is_warning_overview_line("警告：没有指定输出容器"));
        assert!(is_warning_overview_line("错误：ffmpeg 路径无效"));
        assert!(is_warning_overview_line("这样要出事"));
        assert!(!is_warning_overview_line("视频编码器：libx264"));
        assert_eq!(
            overview_line_color(theme, "警告：输出容器不支持附件"),
            theme.error
        );
        assert_eq!(
            overview_line_color(theme, "视频编码器：libx264"),
            theme.text_secondary
        );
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
        let task = QueueTaskUi {
            id: "task-1".to_owned(),
            name: "任务一".to_owned(),
            parameter_overview: "视频编码器：libx264\n警告：没有指定输出容器".to_owned(),
            command_line: "ffmpeg -i in.mkv out.mp4".to_owned(),
            ..QueueTaskUi::default()
        };
        let mut last_rect = None;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..egui::RawInput::default()
            };
            // 二级窗口是 ctx 级 Area（不在根 Ui 内），用 run_pass 直接驱动两帧。
            let mut output = ctx.run_pass(input, |ctx| {
                let outcome = show(ctx, Theme::dark(), &mut state, Some(&task));
                assert!(!outcome.closed, "窗口应保持打开");
                last_rect = outcome.window_rect;
            });
            output.textures_delta.clear();
        }
        assert!(state.open, "无输入时窗口应保持打开");
        let rect = last_rect.expect("应返回窗口外框矩形");
        assert!(
            (rect.width() - 742.0).abs() <= 1.0,
            "固定尺寸 742 的查看参数窗不应被内容撑宽（否则标题栏右侧会露出窗口底色）：{rect:?}"
        );
    }
}
