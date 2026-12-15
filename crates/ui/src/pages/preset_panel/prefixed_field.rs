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
                        ui.set_min_width(width);
                        for item in options {
                            let display = if item.is_empty() {
                                widgets::EMPTY_LABEL
                            } else {
                                *item
                            };
                            if ui
                                .selectable_value(selected, (*item).to_owned(), display)
                                .changed()
                            {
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
    egui::Popup::menu(&arrow_response)
        .id(popup_id)
        .width(width.max(200.0))
        .show(|ui| {
            ui.set_min_width(width.max(200.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            widgets::apply_popup_item_visuals(ui, &theme);
            for option in options {
                let label = if option.is_empty() {
                    widgets::EMPTY_LABEL.to_owned()
                } else {
                    option.clone()
                };
                if ui
                    .selectable_label(value.as_str() == option.as_str(), label)
                    .clicked()
                {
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
                        ui.set_min_width(width);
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
