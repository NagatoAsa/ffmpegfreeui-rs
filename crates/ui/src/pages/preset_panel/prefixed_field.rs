//! 参数面板页私有的「控件内彩色前缀」控件。
//!
//! 3FUI 的 `ModernComboBox.PrefixText` / `ModernTextBox.PrefixText` 把标签和
//! 控件色画在同一个 32px 控件内部；本文件仅用 egui 原生 `ComboBox` /
//! `TextEdit` 的富文本与 `prefix` 能力做等价排版，不改共享 widgets 模块。

use eframe::egui;

use crate::theme::{self, Theme};
use crate::widgets;

fn style_combo_control(ui: &mut egui::Ui, theme: &Theme) {
    let radius = egui::CornerRadius::same(theme.radius_lg);
    let visuals = ui.visuals_mut();
    let fg = egui::Stroke::new(1.0, theme.button_text);
    let widgets = &mut visuals.widgets;
    widgets.inactive.weak_bg_fill = theme.control_surface;
    widgets.hovered.weak_bg_fill = theme.control_surface_hover;
    widgets.active.weak_bg_fill = theme.control_surface_pressed;
    for widget in [
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        widget.bg_stroke = egui::Stroke::NONE;
        widget.corner_radius = radius;
        widget.fg_stroke = fg;
        widget.expansion = 0.0;
    }
    widgets.open.weak_bg_fill = theme.control_surface_pressed;
}

/// 供具体编码器下拉等自定义弹层复用：应用与共享下拉一致的扁平控件表面。
pub(super) fn apply_combo_visuals(ui: &mut egui::Ui, theme: &Theme) {
    style_combo_control(ui, theme);
    ui.spacing_mut().interact_size.y = theme.control_height_md;
    ui.spacing_mut().button_padding = egui::vec2(10.0, 0.0);
}

/// 弹出菜单与窗口左右边界保留的最小安全边距。
const POPUP_VIEWPORT_MARGIN: f32 = 8.0;

/// 弹出菜单 Frame 在内容宽度之外增加的水平占用（左右 menu_margin + 边框）。
fn popup_horizontal_chrome(ui: &egui::Ui) -> f32 {
    let margin = ui.spacing().menu_margin;
    (margin.left as f32 + margin.right as f32) + 2.0 * ui.visuals().window_stroke.width
}

/// 计算右对齐到控件右缘的弹出菜单内容宽度：外层宽度尽量与控件同宽
/// （内容不低于可读最小宽），且外层不超过从窗口左安全线到控件右缘的可用空间，
/// 避免菜单边框/长选项把弹层撑出控件右缘或窗口。
fn popup_content_width_for_control(
    ui: &egui::Ui,
    control: egui::Rect,
    minimum_content: f32,
) -> f32 {
    let chrome = popup_horizontal_chrome(ui).max(1.0);
    let viewport = ui.ctx().input(|input| input.viewport_rect());
    let left_limit = viewport.left() + POPUP_VIEWPORT_MARGIN;
    let right_limit = (viewport.right() - POPUP_VIEWPORT_MARGIN).max(left_limit + 1.0);
    let right = control.right().min(right_limit);
    let available = (right - left_limit).max(40.0);
    let minimum_outer = (minimum_content + chrome).min(available);
    let outer = control
        .width()
        .max(minimum_outer)
        .min(available)
        .max(chrome.min(available));
    (outer - chrome).max(1.0)
}

/// 控件内「橙色前缀 + 10px 左右间距 + 选中值/水印」的富文本布局。
pub(super) fn prefixed_job(
    theme: &Theme,
    prefix: &str,
    prefix_color: egui::Color32,
    value: &str,
    value_color: egui::Color32,
    empty_text: Option<&str>,
    width: f32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::proportional(theme.font_body);
    let format = |color| egui::TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    };
    if !prefix.is_empty() {
        job.append(prefix, 0.0, format(prefix_color));
        job.append("  ", 0.0, format(prefix_color));
    }
    if value.is_empty() {
        if let Some(empty) = empty_text.filter(|text| !text.is_empty()) {
            job.append(empty, 0.0, format(theme.watermark));
        }
    } else {
        job.append(value, 0.0, format(value_color));
    }
    job.wrap.max_width = (width - 44.0).max(20.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    job
}

/// 只读预设下拉：前缀与当前值画在同一个控件内。
#[allow(clippy::too_many_arguments)]
pub(super) fn prefixed_select(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    prefix: &str,
    prefix_color: egui::Color32,
    selected: &mut String,
    options: &[&str],
    width: f32,
    empty_text: Option<&str>,
) -> widgets::FieldResponse {
    let theme = theme::current(ui.ctx());
    let enabled = ui.is_enabled();
    let prefix_color = if enabled {
        prefix_color
    } else {
        theme.text_disabled
    };
    let value_color = if enabled {
        theme.text
    } else {
        theme.text_disabled
    };
    let mut changed = false;
    let response = ui
        .push_id(&id_salt, |ui| {
            ui.scope(|ui| {
                apply_combo_visuals(ui, &theme);
                let width = width.min(ui.available_width()).max(80.0);
                let selected_job = prefixed_job(
                    &theme,
                    prefix,
                    prefix_color,
                    selected.as_str(),
                    value_color,
                    empty_text,
                    width,
                );
                egui::ComboBox::from_id_salt("prefixed-select")
                    .width(width)
                    .selected_text(selected_job)
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, &theme);
                        // ComboBox 内部按控件宽设置弹层内容宽，但 Frame 还要加左右内边距/边框；
                        // 这里把内容宽扣掉外框占用，保证弹层外层右缘不超过控件右缘。
                        let chrome = popup_horizontal_chrome(ui).max(1.0);
                        let popup_width = (width - chrome).max(40.0);
                        ui.set_min_width(popup_width);
                        ui.set_max_width(popup_width);
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                        for item in options {
                            let display = if item.is_empty() {
                                widgets::EMPTY_LABEL
                            } else {
                                *item
                            };
                            let option_response = ui
                                .selectable_value(selected, (*item).to_owned(), display)
                                .on_hover_text(display);
                            if option_response.changed() {
                                changed = true;
                            }
                        }
                    })
                    .response
            })
            .inner
        })
        .inner;
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_EDITABLE_COMBO,
        || format!("id={id_salt:?} 水印="),
        &response,
        ui,
    );
    widgets::FieldResponse { response, changed }
}

/// 可编辑预设下拉：前缀常驻控件内，正文可直接输入，右箭头打开候选。
#[allow(clippy::too_many_arguments)]
pub(super) fn prefixed_editable(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    prefix: &str,
    prefix_color: egui::Color32,
    value: &mut String,
    options: &[String],
    width: f32,
    water_text: &str,
) -> widgets::FieldResponse {
    let theme = theme::current(ui.ctx());
    let enabled = ui.is_enabled();
    let prefix_color = if enabled {
        prefix_color
    } else {
        theme.text_disabled
    };
    let popup_id = ui.make_persistent_id(("prefix-editable-popup", &id_salt));
    let text_id = ui.make_persistent_id(("prefix-editable-text", &id_salt));
    let mut changed = false;
    let width = width.min(ui.available_width()).max(120.0);
    let height = theme.control_height_md;
    let arrow_width = 28.0;
    let field_width = (width - arrow_width).max(60.0);
    let radius = egui::CornerRadius::same(theme.radius_lg);
    let planned = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
    let focused = enabled && ui.memory(|memory| memory.has_focus(text_id));
    let hovered = enabled && ui.rect_contains_pointer(planned);
    let pressed = enabled
        && (focused
            || ui.input(|input| {
                input.pointer.primary_down()
                    && input
                        .pointer
                        .hover_pos()
                        .is_some_and(|pos| planned.contains(pos))
            }));
    let (outer_rect, outer_response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter().clone();
    let fill = if pressed {
        theme.control_surface_pressed
    } else if hovered {
        theme.control_surface_hover
    } else {
        theme.control_surface
    };
    painter.rect_filled(outer_rect, radius, fill);
    if focused {
        painter.rect_stroke(
            outer_rect,
            radius,
            egui::Stroke::new(1.0, theme.focus_border),
            egui::StrokeKind::Inside,
        );
    }
    let text_color = if enabled {
        theme.text
    } else {
        theme.text_disabled
    };
    let prefix_text = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}  ")
    };
    let (text_response, arrow_response) = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(outer_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.spacing_mut().interact_size.y = height;
                let visuals = ui.visuals_mut();
                visuals.weak_text_color = Some(theme.watermark);
                visuals.override_text_color = None;
                let mut edit = egui::TextEdit::singleline(value)
                    .id(text_id)
                    .frame(
                        egui::Frame::NONE
                            .inner_margin(egui::Margin::symmetric(widgets::FORM_TEXT_INSET, 0)),
                    )
                    .hint_text(water_text.to_owned())
                    .text_color(text_color)
                    .align(egui::Align2::LEFT_CENTER);
                if !prefix_text.is_empty() {
                    edit = edit.prefix(
                        egui::RichText::new(prefix_text)
                            .color(prefix_color)
                            .size(theme.font_body),
                    );
                }
                let text = ui.add_sized(egui::vec2(field_width, height), edit);
                let (rect, arrow) = ui.allocate_exact_size(
                    egui::vec2((width - field_width).max(1.0), height),
                    egui::Sense::click(),
                );
                if ui.is_rect_visible(rect) {
                    let center = rect.center();
                    let size = egui::vec2(9.0, 5.0);
                    let points = vec![
                        egui::pos2(center.x - size.x / 2.0, center.y - size.y / 2.0),
                        egui::pos2(center.x + size.x / 2.0, center.y - size.y / 2.0),
                        egui::pos2(center.x, center.y + size.y / 2.0),
                    ];
                    ui.painter().add(egui::Shape::convex_polygon(
                        points,
                        if enabled {
                            theme.text
                        } else {
                            theme.text_disabled
                        },
                        egui::Stroke::NONE,
                    ));
                }
                (text, arrow)
            },
        )
        .inner;
    if enabled && !focused && ui.memory(|memory| memory.has_focus(text_id)) {
        painter.rect_stroke(
            outer_rect,
            radius,
            egui::Stroke::new(1.0, theme.focus_border),
            egui::StrokeKind::Inside,
        );
    }
    let arrow_response = arrow_response
        .on_hover_text("从候选列表选择（第一项为空，可清空后自行输入）；也可直接在左侧输入");
    let mut chosen: Option<String> = None;
    let popup_width = popup_content_width_for_control(ui, outer_rect, 200.0);
    egui::Popup::menu(&arrow_response)
        .id(popup_id)
        .align(egui::RectAlign::BOTTOM_END)
        .width(popup_width)
        .show(|ui| {
            // 右侧对齐到控件右缘（箭头/整条控件），并固定最大宽在窗口左安全线以内。
            // 超长候选项在行内截断，完整文本通过 hover tooltip 保留，不再向右撑破窗口。
            ui.set_min_width(popup_width);
            ui.set_max_width(popup_width);
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            widgets::apply_popup_item_visuals(ui, &theme);
            for option in options {
                let label = if option.is_empty() {
                    widgets::EMPTY_LABEL.to_owned()
                } else {
                    option.clone()
                };
                let option_response = ui
                    .selectable_label(value.as_str() == option.as_str(), label)
                    .on_hover_text(option.clone());
                if option_response.clicked() {
                    chosen = Some(option.clone());
                    ui.close();
                }
            }
        });
    if let Some(option) = chosen {
        if *value != option {
            *value = option;
            changed = true;
        }
    } else if text_response.changed() {
        changed = true;
    }
    let response = text_response.union(arrow_response).union(outer_response);
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_EDITABLE_COMBO,
        || format!("id={id_salt:?} 水印={water_text}"),
        &response,
        ui,
    );
    widgets::FieldResponse { response, changed }
}

/// 控件内彩色前缀的单行输入框（如 `-gpu` / `-threads`）。
pub(super) fn prefixed_text_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    prefix: &str,
    prefix_color: egui::Color32,
    value: &mut String,
    water_text: &str,
    width: f32,
) -> egui::Response {
    let theme = theme::current(ui.ctx());
    let response = ui
        .push_id(&id_salt, |ui| {
            let enabled = ui.is_enabled();
            let prefix_color = if enabled {
                prefix_color
            } else {
                theme.text_disabled
            };
            let width = width.min(ui.available_width()).max(48.0);
            let height = theme.control_height_md;
            let radius = egui::CornerRadius::same(theme.radius_lg);
            let id = ui.make_persistent_id("prefixed-text-edit");
            let planned = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
            let hovered = enabled && ui.rect_contains_pointer(planned);
            let focused = enabled && ui.memory(|memory| memory.has_focus(id));
            let pressed = enabled && input_pointer_down_in(ui, planned);
            let (rect, outer_response) =
                ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
            let painter = ui.painter().clone();
            let fill = if pressed {
                theme.control_surface_pressed
            } else if hovered {
                theme.control_surface_hover
            } else {
                theme.control_surface
            };
            painter.rect_filled(rect, radius, fill);
            if focused {
                painter.rect_stroke(
                    rect,
                    radius,
                    egui::Stroke::new(1.0, theme.focus_border),
                    egui::StrokeKind::Inside,
                );
            }
            let inner = ui
                .scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.spacing_mut().interact_size.y = height;
                        let visuals = ui.visuals_mut();
                        visuals.weak_text_color = Some(theme.watermark);
                        visuals.override_text_color = None;
                        let prefix_text = if prefix.is_empty() {
                            String::new()
                        } else {
                            format!("{prefix}  ")
                        };
                        let mut edit =
                            egui::TextEdit::singleline(value)
                                .id(id)
                                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(
                                    widgets::FORM_TEXT_INSET,
                                    0,
                                )))
                                .hint_text(water_text.to_owned())
                                .text_color(if enabled {
                                    theme.text
                                } else {
                                    theme.text_disabled
                                })
                                .align(egui::Align2::LEFT_CENTER);
                        if !prefix_text.is_empty() {
                            edit = edit.prefix(
                                egui::RichText::new(prefix_text)
                                    .color(prefix_color)
                                    .size(theme.font_body),
                            );
                        }
                        ui.add_sized(egui::vec2(width, height), edit)
                    },
                )
                .inner;
            inner.union(outer_response)
        })
        .inner;
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_TEXT_FIELD,
        || format!("id={id_salt:?} 水印={water_text}"),
        &response,
        ui,
    );
    response
}

/// 与 [`prefixed_select`] 相同的控件内前缀下拉，额外支持候选项逐项 tooltip，
/// 并保持 3FUI 首项空字符串显示为空白行的行为。
#[allow(clippy::too_many_arguments)]
pub(super) fn prefixed_select_with_tooltips(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    prefix: &str,
    prefix_color: egui::Color32,
    selected: &mut String,
    options: &[&str],
    tooltips: &[(&'static str, &'static str)],
    width: f32,
    empty_text: Option<&str>,
) -> widgets::FieldResponse {
    let theme = theme::current(ui.ctx());
    let enabled = ui.is_enabled();
    let prefix_color = if enabled {
        prefix_color
    } else {
        theme.text_disabled
    };
    let value_color = if enabled {
        theme.text
    } else {
        theme.text_disabled
    };
    let mut changed = false;
    let response = ui
        .push_id(&id_salt, |ui| {
            ui.scope(|ui| {
                apply_combo_visuals(ui, &theme);
                let width = width.min(ui.available_width()).max(80.0);
                let selected_job = prefixed_job(
                    &theme,
                    prefix,
                    prefix_color,
                    selected.as_str(),
                    value_color,
                    empty_text,
                    width,
                );
                egui::ComboBox::from_id_salt("prefixed-select")
                    .width(width)
                    .selected_text(selected_job)
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, &theme);
                        let chrome = popup_horizontal_chrome(ui).max(1.0);
                        let popup_width = (width - chrome).max(40.0);
                        ui.set_min_width(popup_width);
                        ui.set_max_width(popup_width);
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                        for item in options {
                            if item.is_empty() {
                                let clicked = ui
                                    .add_sized(
                                        egui::vec2(ui.available_width().max(120.0), 20.0),
                                        egui::Button::selectable(selected.is_empty(), ""),
                                    )
                                    .clicked();
                                if clicked && !selected.is_empty() {
                                    selected.clear();
                                    changed = true;
                                }
                            } else {
                                let response =
                                    ui.selectable_value(selected, (*item).to_owned(), *item);
                                let response = match tooltips
                                    .iter()
                                    .find(|(option, _)| *option == *item)
                                    .map(|(_, tooltip)| *tooltip)
                                {
                                    Some(tooltip) => response.on_hover_text(tooltip),
                                    None => response,
                                };
                                if response.changed() {
                                    changed = true;
                                }
                            }
                        }
                    })
                    .response
            })
            .inner
        })
        .inner;
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_EDITABLE_COMBO,
        || format!("id={id_salt:?} 水印="),
        &response,
        ui,
    );
    widgets::FieldResponse { response, changed }
}

fn input_pointer_down_in(ui: &egui::Ui, rect: egui::Rect) -> bool {
    ui.input(|input| {
        input.pointer.primary_down()
            && input
                .pointer
                .hover_pos()
                .is_some_and(|pos| rect.contains(pos))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG_PATH: &str = r"D:\用户\视频项目\2026\非常非常长的自定义输出目录\子文件夹\最终导出\成片备份\Final_Exports_With_Long_Name_2026";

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
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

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

    fn warm_ctx(theme: Theme) -> egui::Context {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        ctx.all_styles_mut(|style| style.interaction.tooltip_delay = 0.0);
        let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("预热");
        });
        warmup.textures_delta.clear();
        ctx
    }

    fn popup_rect_containing(
        shapes: &[egui::epaint::RectShape],
        text_rects: &[egui::Rect],
        control: egui::Rect,
    ) -> egui::Rect {
        shapes
            .iter()
            .filter(|shape| {
                shape.blur_width == 0.0
                    && shape.rect.top() >= control.bottom() - 1.0
                    && text_rects
                        .iter()
                        .all(|text| shape.rect.contains(text.center()))
            })
            .min_by(|a, b| {
                a.rect
                    .area()
                    .partial_cmp(&b.rect.area())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|shape| shape.rect)
            .expect("应找到包含所有候选项文字的弹层背景矩形")
    }

    /// 共享 `prefixed_editable`（输出目录/起始点/画面帧/色彩等复用）：超长候选路径
    /// 不再把弹层撑出控件/窗口；行内截断、hover 保留完整路径 tooltip；深浅/宽窄一致。
    #[test]
    fn editable_popup_clamps_long_options_and_keeps_full_tooltip() {
        for (tag, theme, width) in [
            ("dark-600", Theme::dark(), 600.0_f32),
            ("light-600", Theme::light(), 600.0),
            ("dark-narrow-340", Theme::dark(), 340.0),
        ] {
            let ctx = warm_ctx(theme);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 700.0));
            let options = [
                "输出到原目录".to_owned(),
                "输入文件所在目录".to_owned(),
                LONG_PATH.to_owned(),
            ];
            let mut value = String::new();
            let control_width = (width - 40.0 - 12.0 - 2.0).max(160.0);
            let mut control = egui::Rect::NOTHING;
            let mut now = 0.0_f64;
            let mut frame = |events: Vec<egui::Event>,
                             value: &mut String,
                             control: &mut egui::Rect|
             -> egui::FullOutput {
                now += 0.1;
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        time: Some(now),
                        events,
                        ..egui::RawInput::default()
                    },
                    |ui| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(20)))
                            .show(ui, |ui| {
                                let response = prefixed_editable(
                                    ui,
                                    "editable-long-options",
                                    "输出目录",
                                    theme.tone_warning,
                                    value,
                                    &options,
                                    control_width,
                                    "输出到原目录",
                                );
                                *control = response.response.rect;
                            });
                    },
                );
                output.textures_delta.clear();
                output
            };
            let _ = frame(Vec::new(), &mut value, &mut control);
            let arrow = egui::pos2(control.right() - 14.0, control.center().y);
            let _ = frame(
                vec![egui::Event::PointerMoved(arrow)],
                &mut value,
                &mut control,
            );
            let _ = frame(vec![press(arrow)], &mut value, &mut control);
            let _ = frame(vec![release(arrow)], &mut value, &mut control);
            let _ = frame(Vec::new(), &mut value, &mut control);
            let _ = frame(Vec::new(), &mut value, &mut control);
            let opened = frame(Vec::new(), &mut value, &mut control);
            let popup_texts: Vec<(String, egui::Rect)> = collect_text_rects(&opened)
                .into_iter()
                .filter(|(_, rect)| rect.top() >= control.bottom() - 1.0)
                .collect();
            let find_option = |needle: &str| {
                popup_texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| {
                        panic!("{tag}: 弹层应显示候选「{needle}」，实际={popup_texts:?}")
                    })
            };
            let short_rect = find_option("输出到原目录");
            let long_rect = popup_texts
                .iter()
                .filter(|(text, rect)| {
                    rect.top() > short_rect.top() + 20.0 && text.starts_with("D:\\用户")
                })
                .map(|(_, rect)| *rect)
                .next()
                .unwrap_or_else(|| {
                    panic!(
                        "{tag}: 超长候选应显示为截断行（以 D:\\用户 开头），实际={popup_texts:?}"
                    )
                });
            let shapes = collect_rect_shapes(&opened);
            let popup = popup_rect_containing(&shapes, &[short_rect, long_rect], control);
            assert!(
                popup.right() <= control.right() + 0.75,
                "{tag}: 长选项弹层右缘 {:.2} 不得越过控件右缘 {:.2}（popup={popup:?}, control={control:?}）",
                popup.right(),
                control.right()
            );
            assert!(
                popup.left() >= screen.left() + 8.0 - 0.75
                    && popup.right() <= screen.right() - 8.0 + 0.75,
                "{tag}: 弹层 {popup:?} 应位于窗口左右安全区内"
            );
            assert!(
                popup.width() >= control.width() - 0.75 && popup.width() <= control.width() + 0.75,
                "{tag}: 弹层外层宽度 {:.2} 应与控件宽 {:.2} 对齐（不额外撑宽/过窄）",
                popup.width(),
                control.width()
            );
            for (text, rect) in &popup_texts {
                assert!(
                    popup.contains(rect.center())
                        && rect.left() >= popup.left() + 4.0
                        && rect.right() <= popup.right() - 4.0,
                    "{tag}: 候选项「{text}」文字 {rect:?} 应位于弹层 {popup:?} 内且不贴边"
                );
            }
            // hover 被截断的长选项：tooltip 必须保留完整路径文本。
            let _ = frame(
                vec![egui::Event::PointerMoved(long_rect.center())],
                &mut value,
                &mut control,
            );
            let mut tooltip_seen = false;
            for _ in 0..4 {
                let hovered = frame(Vec::new(), &mut value, &mut control);
                if collect_text_rects(&hovered)
                    .iter()
                    .any(|(text, _)| text == LONG_PATH)
                {
                    tooltip_seen = true;
                    break;
                }
            }
            assert!(
                tooltip_seen,
                "{tag}: 截断的长选项 hover 应显示完整路径 tooltip"
            );
        }
    }

    /// 共享只读下拉 `prefixed_select` / `prefixed_select_with_tooltips`（编码器/画面帧/质量/色彩等复用）：
    /// 超长候选项不得把 ComboBox 弹层撑出控件右缘或窗口右界。
    #[test]
    fn select_popups_clamp_long_options_inside_control() {
        for with_tooltips in [false, true] {
            for theme in [Theme::dark(), Theme::light()] {
                let tag = format!(
                    "{}-{:?}",
                    if with_tooltips { "tooltips" } else { "select" },
                    theme.is_light()
                );
                let ctx = warm_ctx(theme);
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 700.0));
                let options = ["常规", LONG_PATH];
                let mut selected = "常规".to_owned();
                let mut control = egui::Rect::NOTHING;
                let frame = |events: Vec<egui::Event>,
                             selected: &mut String,
                             control: &mut egui::Rect|
                 -> egui::FullOutput {
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            events,
                            ..egui::RawInput::default()
                        },
                        |ui| {
                            egui::CentralPanel::default()
                                .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(20)))
                                .show(ui, |ui| {
                                    let response = if with_tooltips {
                                        prefixed_select_with_tooltips(
                                            ui,
                                            "select-long-options",
                                            "旋转",
                                            theme.tone_warning,
                                            selected,
                                            &options,
                                            &[(LONG_PATH, "完整路径提示")],
                                            260.0,
                                            None,
                                        )
                                    } else {
                                        prefixed_select(
                                            ui,
                                            "select-long-options",
                                            "旋转",
                                            theme.tone_warning,
                                            selected,
                                            &options,
                                            260.0,
                                            None,
                                        )
                                    };
                                    *control = response.response.rect;
                                });
                        },
                    );
                    output.textures_delta.clear();
                    output
                };
                let _ = frame(Vec::new(), &mut selected, &mut control);
                let center = control.center();
                let _ = frame(
                    vec![egui::Event::PointerMoved(center)],
                    &mut selected,
                    &mut control,
                );
                let _ = frame(vec![press(center)], &mut selected, &mut control);
                let _ = frame(vec![release(center)], &mut selected, &mut control);
                let _ = frame(Vec::new(), &mut selected, &mut control);
                let _ = frame(Vec::new(), &mut selected, &mut control);
                let opened = frame(Vec::new(), &mut selected, &mut control);
                let popup_texts: Vec<(String, egui::Rect)> = collect_text_rects(&opened)
                    .into_iter()
                    .filter(|(_, rect)| rect.top() >= control.bottom() - 1.0)
                    .collect();
                let short_rect = popup_texts
                    .iter()
                    .find(|(text, _)| text == "常规")
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| panic!("{tag}: 弹层应显示短选项，实际={popup_texts:?}"));
                let long_rect = popup_texts
                    .iter()
                    .filter(|(text, rect)| {
                        rect.top() > short_rect.top() + 10.0 && text.starts_with("D:\\用户")
                    })
                    .map(|(_, rect)| *rect)
                    .next()
                    .unwrap_or_else(|| {
                        panic!("{tag}: 弹层应显示截断后的长选项，实际={popup_texts:?}")
                    });
                let shapes = collect_rect_shapes(&opened);
                let popup = popup_rect_containing(&shapes, &[short_rect, long_rect], control);
                assert!(
                    popup.right() <= control.right() + 0.75,
                    "{tag}: 弹层右缘 {:.2} 不得越过控件右缘 {:.2}（popup={popup:?}, control={control:?}）",
                    popup.right(),
                    control.right()
                );
                assert!(
                    popup.left() >= control.left() - 0.75
                        && popup.right() <= screen.right() - 8.0 + 0.75
                        && popup.left() >= screen.left() + 8.0 - 0.75,
                    "{tag}: 弹层 {popup:?} 应位于控件左缘与窗口安全区内"
                );
                for (text, rect) in &popup_texts {
                    assert!(
                        popup.contains(rect.center())
                            && rect.left() >= popup.left() + 4.0
                            && rect.right() <= popup.right() - 4.0,
                        "{tag}: 候选项「{text}」文字 {rect:?} 应位于弹层 {popup:?} 内且不贴边"
                    );
                }
            }
        }
    }
}
