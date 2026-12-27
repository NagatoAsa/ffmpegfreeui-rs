//! 共享上下文菜单项与分隔线：统一禁用原因 tooltip 与勾选态表达；不封装菜单锚点/弹层。
//!
//! 调用方继续使用 `Response::context_menu` 或 `egui::Popup::menu(&response).open_bool(...)`
//! 管理菜单打开/锚点；菜单项点击后由调用方决定是否 `ui.close()`（本模块不自动关闭）。

use eframe::egui;

use crate::theme::Theme;

/// 自定义菜单样式参数（供 [`styled_menu_config`] 复用；页面不再自写菜单 visuals）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MenuStyle {
    /// 菜单外边距（`Margin::same`）。
    pub margin: i8,
    /// 菜单项水平内边距（`button_padding.x`，高度留给 `item_height`）。
    pub item_padding_x: f32,
    /// 菜单项高度（`interact_size.y`）。
    pub item_height: f32,
    /// 菜单项圆角。
    pub item_radius: u8,
    /// 菜单项垂直间距。
    pub item_spacing_y: f32,
}

/// 共享菜单样式配置：3FUI 菜单项表面（hover/active/open 主题控件色、统一圆角/内边距）。
pub fn styled_menu_config(theme: &Theme, style: MenuStyle) -> egui::containers::menu::MenuConfig {
    let hover_fill = theme.control_surface_hover;
    let pressed_fill = theme.control_surface_pressed;
    egui::containers::menu::MenuConfig::new().style(move |egui_style: &mut egui::Style| {
        egui::containers::menu::menu_style(egui_style);
        egui_style.spacing.menu_margin = egui::Margin::same(style.margin);
        egui_style.spacing.button_padding = egui::vec2(style.item_padding_x, 0.0);
        egui_style.spacing.interact_size.y = style.item_height;
        egui_style.spacing.item_spacing.y = style.item_spacing_y;
        let widgets = &mut egui_style.visuals.widgets;
        for widget in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
            &mut widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::same(style.item_radius);
        }
        widgets.hovered.weak_bg_fill = hover_fill;
        widgets.active.weak_bg_fill = pressed_fill;
        widgets.open.weak_bg_fill = pressed_fill;
    })
}

/// 上下文菜单项：语义文本按钮；禁用时给出原因 tooltip；不自动关闭菜单。
pub fn menu_item(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    disabled_reason: Option<&str>,
) -> egui::Response {
    let response = ui.add_enabled(enabled, egui::Button::new(label));
    attach_disabled_reason(response, enabled, disabled_reason)
}

/// 带勾选态的菜单项：`checked` 用前置 `√` 与辅助技术选中态双重表达；
/// 不自动关闭菜单，调用方点击后自行 `ui.close()`。
pub fn menu_item_checked(
    ui: &mut egui::Ui,
    label: &str,
    checked: bool,
    enabled: bool,
    disabled_reason: Option<&str>,
) -> egui::Response {
    let text = if checked {
        format!("√ {label}")
    } else {
        format!("  {label}")
    };
    let response = ui.add_enabled(enabled, egui::Button::new(text).selected(checked));
    attach_disabled_reason(response, enabled, disabled_reason)
}

/// 统一菜单分隔线。
pub fn menu_separator(ui: &mut egui::Ui) {
    ui.separator();
}

fn attach_disabled_reason(
    response: egui::Response,
    enabled: bool,
    disabled_reason: Option<&str>,
) -> egui::Response {
    if enabled {
        return response;
    }
    match disabled_reason.filter(|reason| !reason.trim().is_empty()) {
        Some(reason) => response.on_disabled_hover_text(reason),
        None => response,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use eframe::egui;

    use crate::theme::Theme;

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

    #[test]
    fn menu_item_checked_and_disabled_reason() {
        let ctx = egui::Context::default();
        Theme::dark().apply(&ctx, 1.0);
        ctx.global_style_mut(|style| {
            style.interaction.tooltip_delay = 0.0;
            style.interaction.show_tooltips_only_when_still = false;
        });
        let reason = "当前任务没有输入文件";
        let mut disabled_rect: Option<egui::Rect> = None;
        let mut last_texts = Vec::new();
        for pass in 0..5 {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 300.0),
                )),
                time: Some(pass as f64),
                ..egui::RawInput::default()
            };
            if let Some(rect) = disabled_rect {
                input.events = vec![egui::Event::PointerMoved(rect.center())];
            }
            let mut frame = ctx.run_ui(input, |ui| {
                let checked = menu_item_checked(ui, "功能甲", true, true, None);
                assert!(!checked.clicked());
                let unchecked = menu_item_checked(ui, "功能乙", false, true, None);
                assert!(!unchecked.clicked());
                let disabled = menu_item(ui, "功能丙", false, Some(reason));
                assert!(!disabled.enabled(), "禁用菜单项应保持不可点击");
                assert!(!disabled.clicked());
                disabled_rect = Some(disabled.rect);
            });
            last_texts = collect_texts(&frame);
            frame.textures_delta.clear();
        }
        assert!(
            last_texts.iter().any(|text| text.contains("√ 功能甲")),
            "勾选项应带勾选标记：{last_texts:?}"
        );
        assert!(
            last_texts
                .iter()
                .any(|text| text.contains("功能乙") && !text.contains('√')),
            "未勾选项不应带勾选标记：{last_texts:?}"
        );
        assert!(
            last_texts.iter().any(|text| text.contains("功能丙")),
            "禁用项仍应显示：{last_texts:?}"
        );
        assert!(
            last_texts.iter().any(|text| text.contains(reason)),
            "悬停禁用菜单项应显示禁用原因 tooltip：{last_texts:?}"
        );
    }

    #[test]
    fn menu_separator_renders_divider() {
        let ctx = egui::Context::default();
        Theme::dark().apply(&ctx, 1.0);
        let mut shapes = 0usize;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 200.0),
                )),
                ..egui::RawInput::default()
            };
            let mut frame = ctx.run_ui(input, |ui| {
                menu_separator(ui);
            });
            shapes = frame.shapes.len();
            frame.textures_delta.clear();
        }
        assert!(shapes > 0, "菜单分隔线应绘制形状");
    }
}
