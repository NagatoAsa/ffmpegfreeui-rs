//! 共享只读输出区（自 `pages/probe_page.rs` 抽取）。
//!
//! 统一的 `ModernTextBox` 等价输出区：输入框边框/圆角/内边距、固定高度、行号高亮
//! 文本、内部滚动、运行中提示、空/错误占位、右键「复制全部」与滚轮目标。原生与
//! Web 探针页共用同一实现；后续只读输出面板可复用。

use eframe::egui;

use crate::theme::Theme;
use crate::widgets;

/// 输出区占位/提示文案（调用方按页面语义传入，避免在共享组件内写死页面文案）。
#[derive(Debug, Clone, Copy)]
pub struct OutputAreaTexts<'a> {
    /// 无输出且空闲时的占位。
    pub empty_hint: &'a str,
    /// 运行中的占位与底部加载提示。
    pub running_hint: &'a str,
    /// 失败且无输出时的占位。
    pub error_hint: &'a str,
    /// 悬停提示。
    pub hover_hint: &'a str,
    /// 右键菜单「复制全部」文案。
    pub copy_all_label: &'a str,
    /// e2e 复制全部菜单项锚点（仅 e2e feature 记录）。
    pub copy_all_e2e_anchor: Option<&'a str>,
}

/// 右键菜单「复制全部」；同时挂在输出区外框与可选中文本标签上，
/// 让文本区与空白/边距处的右键行为一致。
fn copy_all_menu(ui: &mut egui::Ui, lines: &[String], texts: OutputAreaTexts<'_>) {
    let copy = ui.button(texts.copy_all_label);
    #[cfg(feature = "e2e")]
    if let Some(anchor) = texts.copy_all_e2e_anchor {
        crate::e2e::record_control(anchor, copy.rect);
    }
    if copy.clicked() {
        ui.ctx().copy_text(lines.join("\n"));
        ui.close();
    }
}

/// 渲染共享只读输出区；`build_job` 负责把文本行排版为带行号/高亮的 `LayoutJob`。
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    lines: &[String],
    height: f32,
    running: bool,
    error_present: bool,
    id_salt: &'static str,
    theme: &Theme,
    texts: OutputAreaTexts<'_>,
    build_job: impl FnOnce(&[String], &Theme) -> egui::text::LayoutJob,
) -> egui::Response {
    let width = ui.available_width();
    let frame = egui::Frame::NONE
        .fill(theme.input_bg)
        .stroke(egui::Stroke::new(
            1.0,
            if running {
                theme.input_border_focus
            } else {
                theme.input_border
            },
        ))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(15, 10));
    let inner_width = (width - 30.0).max(80.0);
    let inner_height = (height - 20.0).max(120.0);
    let mut text_response: Option<egui::Response> = None;
    let response = frame
        .show(ui, |ui| {
            // 用显式分配的子 Ui 固定输出区大小（3FUI Dock=Fill 在默认 883×645 窗口下即
            // 843×563；本页保持 Designer 默认尺寸，窗口更高时下方留空）。
            ui.allocate_ui_with_layout(
                egui::vec2(inner_width, inner_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(inner_width);
                    let line_height = ui.fonts_mut(|fonts| {
                        fonts.row_height(&egui::FontId::monospace(theme.font_mono))
                    });
                    let scroll = egui::ScrollArea::vertical()
                        .id_salt(id_salt)
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            if lines.is_empty() {
                                ui.add_space(4.0);
                                let hint = if running {
                                    texts.running_hint
                                } else if error_present {
                                    texts.error_hint
                                } else {
                                    texts.empty_hint
                                };
                                widgets::wrapped_label(
                                    ui,
                                    hint,
                                    theme.placeholder,
                                    theme.font_small,
                                );
                            } else {
                                // 3FUI `ModernTextBox1`（多行、可选择、Ctrl+C 复制）：
                                // 整块文本用单个可选 Label 承载，选择可跨行；JSON 着色与行号
                                // 在同一个 LayoutJob 内（长行换行后不重复行号，只标逻辑行首）。
                                let job = build_job(lines, theme);
                                text_response =
                                    Some(ui.add(egui::Label::new(job).selectable(true)));
                            }
                            if running {
                                ui.horizontal(|ui| {
                                    widgets::spinner(ui);
                                    ui.label(
                                        egui::RichText::new(texts.running_hint)
                                            .size(theme.font_small)
                                            .color(theme.accent),
                                    );
                                });
                            }
                        });
                    crate::wheel::record_scroll_target(
                        ui,
                        &scroll,
                        crate::wheel::TargetKind::Text,
                        line_height,
                    );
                },
            );
        })
        .response;
    response.context_menu(|ui| copy_all_menu(ui, lines, texts));
    if let Some(text_response) = text_response {
        text_response.context_menu(|ui| copy_all_menu(ui, lines, texts));
    }
    response.on_hover_text(texts.hover_hint)
}
