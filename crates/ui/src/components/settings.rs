//! 设置页共享布局原语（自 `pages/settings.rs` 抽取）。
//!
//! `settings_row` / `flat_group` / `setting_note` 同时供设置页、编码队列自恢复页、
//! 集成工具页与性能监控页复用；桌面专属项仍由调用方按平台 `#[cfg]` 静默过滤，
//! 不渲染 Web 专属说明。

use eframe::egui;

use crate::widgets;

/// 设置页行高（3FUI `ModernPanel` 42；每行含 10px 上下 padding）。
pub const SETTINGS_ROW_HEIGHT: f32 = 42.0;

/// 42 高单控件行（3FUI 设置页的控件在行首，行说明在同一行右侧）。
pub(crate) fn settings_row(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), SETTINGS_ROW_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            // 3FUI 行的控件间间隔由 JustEmptyControl 精确给出，这里统一显式 add_space。
            ui.spacing_mut().item_spacing.x = 0.0;
            add_contents(ui);
        },
    )
    .response
}

/// 3FUI 平铺分组：无卡片边框，内容后统一 8px 间距。
pub(crate) fn flat_group(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    add_contents(ui);
    ui.add_space(8.0);
}

/// 3FUI 原文说明行（用于补充说明，不替代行标签）。
pub(crate) fn setting_note(ui: &mut egui::Ui, text: &str) {
    let theme = crate::theme::current(ui.ctx());
    widgets::wrapped_label(ui, text.to_owned(), theme.text_secondary, theme.font_small);
}
