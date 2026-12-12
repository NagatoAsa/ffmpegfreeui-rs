//! 着色器超分弹窗（libplacebo；直接面板 + 滤镜叠加策略组）。
//!
//! 对齐 3FUI `Form_v6_参数面板_超分.Designer.vb` / `.vb`：
//! - 上/下采样算法各 28 项下拉（B-89）；
//! - 策略组按钮「读取 / 保存 / 移除 / 克隆」、双击读取、拖拽排序（B-88）；
//! - 不再逐条内联编辑策略，编辑流程为「读取 → 改直接面板 → 保存」。

use ffmpegfreeui_rs_core::preset::{PresetV6, SrPanel};

use crate::widgets;

use super::{filter_preview, hint, master_switch, FilterDialogKind};

/// 3FUI `MCB_上采样算法.Items` / `MCB_下采样算法.Items`（Designer:361-388,425-452）。
const ALGORITHM_OPTIONS: [&str; 28] = [
    "",
    "none",
    "oversample",
    "bilinear",
    "nearest",
    "bicubic",
    "lanczos",
    "ewa_lanczos",
    "ewa_lanczossharp",
    "ewa_lanczos4sharpest",
    "gaussian",
    "spline16",
    "spline36",
    "spline64",
    "mitchell",
    "sinc",
    "ginseng",
    "ewa_jinc",
    "ewa_ginseng",
    "ewa_hann",
    "hermite",
    "catmull_rom",
    "robidoux",
    "robidouxsharp",
    "ewa_robidoux",
    "ewa_robidouxsharp",
    "triangle",
    "ewa_hanning",
];

fn panel_is_set(panel: &SrPanel) -> bool {
    !panel.target_width.trim().is_empty()
        || !panel.target_height.trim().is_empty()
        || !panel.upscale_algorithm.trim().is_empty()
        || !panel.downscale_algorithm.trim().is_empty()
        || !panel.antiringing_strength.trim().is_empty()
        || !panel.shader_path.trim().is_empty()
}

fn is_enabled(preset: &PresetV6) -> bool {
    !preset.video_sr_strategy_group.is_empty() || panel_is_set(&preset.video_sr_direct_panel)
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.video_sr_strategy_group.clear();
        preset.video_sr_direct_panel = SrPanel::default();
    }
}

/// 3FUI `格式化策略`：`N. w=… | h=… | up=… | down=… | anti=… | 着色器文件名`。
fn format_strategy(index: usize, panel: &SrPanel) -> String {
    let mut parts = Vec::new();
    if !panel.target_width.is_empty() {
        parts.push(format!("w={}", panel.target_width));
    }
    if !panel.target_height.is_empty() {
        parts.push(format!("h={}", panel.target_height));
    }
    if !panel.upscale_algorithm.is_empty() {
        parts.push(format!("up={}", panel.upscale_algorithm));
    }
    if !panel.downscale_algorithm.is_empty() {
        parts.push(format!("down={}", panel.downscale_algorithm));
    }
    if !panel.antiringing_strength.is_empty() {
        parts.push(format!("anti={}", panel.antiringing_strength));
    }
    if !panel.shader_path.is_empty() {
        let file_name = std::path::Path::new(&panel.shader_path)
            .file_name()
            .map_or_else(
                || panel.shader_path.clone(),
                |name| name.to_string_lossy().into_owned(),
            );
        parts.push(file_name);
    }
    if parts.is_empty() {
        parts.push("空策略".to_owned());
    }
    format!("{}. {}", index + 1, parts.join(" | "))
}

/// 3FUI `MB_保存`：无选中则追加，有选中则覆盖；返回新选中项。
fn save_strategy(group: &mut Vec<SrPanel>, selected: Option<usize>, panel: &SrPanel) -> usize {
    if let Some(index) = selected.filter(|index| *index < group.len()) {
        group[index] = panel.clone();
        index
    } else {
        group.push(panel.clone());
        group.len() - 1
    }
}

/// 3FUI `MB_移除`：删除选中项；返回仍可用的选中项。
fn remove_strategy(group: &mut Vec<SrPanel>, selected: Option<usize>) -> Option<usize> {
    let index = selected.filter(|index| *index < group.len())?;
    group.remove(index);
    if group.is_empty() {
        None
    } else {
        // 3FUI `刷新策略组列表`：`Math.Min(Math.Max(0, oldIndex), count - 1)`。
        Some(index.min(group.len() - 1))
    }
}

/// 3FUI `MB_克隆`：在选中项之后插入副本；返回克隆项。
fn clone_strategy(group: &mut Vec<SrPanel>, selected: Option<usize>) -> Option<usize> {
    let index = selected.filter(|index| *index < group.len())?;
    group.insert(index + 1, group[index].clone());
    Some(index + 1)
}

fn algorithm_combo(
    ui: &mut egui::Ui,
    label: &'static str,
    param: &'static str,
    value: &mut String,
) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label).param(param), |ui| {
        egui::ComboBox::from_id_salt(("dialog-superres-algorithm", label))
            .selected_text(value.as_str())
            .width(200.0)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                for option in ALGORITHM_OPTIONS {
                    if ui.selectable_label(value == option, option).clicked() {
                        *value = option.to_owned();
                    }
                }
            });
    });
}

fn panel_ui(ui: &mut egui::Ui, panel: &mut SrPanel) {
    widgets::param_group_title(
        ui,
        "目标分辨率   此设置仅影响此滤镜的输出，后续处理仍可配合使用",
    );
    widgets::labeled_row(ui, widgets::RowLabel::new("宽度").param("w="), |ui| {
        widgets::text_field(
            ui,
            "dialog-superres-width",
            &mut panel.target_width,
            "w=",
            160.0,
        );
    });
    widgets::labeled_row(ui, widgets::RowLabel::new("高度").param("h="), |ui| {
        widgets::text_field(
            ui,
            "dialog-superres-height",
            &mut panel.target_height,
            "h=",
            160.0,
        );
    });
    widgets::param_group_title(
        ui,
        "算法设置   仅提供重要设置，如需深度控制请去自定义参数实现整套滤镜参数",
    );
    algorithm_combo(
        ui,
        "上采样算法 (放大用)",
        "upscaler=",
        &mut panel.upscale_algorithm,
    );
    algorithm_combo(
        ui,
        "下采样算法 (缩小用)",
        "downscaler=",
        &mut panel.downscale_algorithm,
    );
    widgets::labeled_row(
        ui,
        widgets::RowLabel::new("抗振铃强度 0~1 建议 0.3~0.7").param("antiringing="),
        |ui| {
            widgets::text_field(
                ui,
                "dialog-superres-antiringing",
                &mut panel.antiringing_strength,
                "antiringing=",
                160.0,
            );
        },
    );
    widgets::param_group_title(
        ui,
        "着色器   非常推荐使用着色器，支持 .glsl 和 .hook 格式，例如 Anime4K、FSRCNNX",
    );
    super::path_text_row(
        ui,
        "着色器文件路径",
        "custom_shader_path=",
        &mut panel.shader_path,
        "浏览 ...",
        widgets::PathPickMode::File,
    );
}

/// 渲染着色器超分弹窗内容（草稿 preset）。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-superres-enable",
        "超分总开关 / 勾选才会使用 / 建议考虑 AI 软件，但合适的着色器配合性价比更高",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_space(4.0);
    ui.add_enabled_ui(enabled, |ui| {
        widgets::param_flat_card(ui, |ui| {
            panel_ui(ui, &mut preset.video_sr_direct_panel);
        });
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(
                ui,
                "滤镜叠加策略   要叠加多个着色器，必须使用这里的叠加策略",
            )
            .on_hover_text("策略组中有数据时单独设定不生效");
            hint(ui, "可直接拖拽排序");

            let selected_id = egui::Id::unique("dialog-superres-strategy-selected");
            let mut selected: Option<usize> = ui
                .ctx()
                .data_mut(|data| *data.get_temp_mut_or_default::<Option<usize>>(selected_id));
            if selected.is_some_and(|index| index >= preset.video_sr_strategy_group.len()) {
                selected = None;
            }
            // 3FUI `刷新策略组列表` 默认选中第一项。
            if selected.is_none() && !preset.video_sr_strategy_group.is_empty() {
                selected = Some(0);
            }

            let mut clicked: Option<usize> = None;
            let mut double_clicked: Option<usize> = None;
            let mut reorder: Option<(usize, usize)> = None;
            let theme = crate::theme::current(ui.ctx());
            let count = preset.video_sr_strategy_group.len();
            if count == 0 {
                // 3FUI Designer 列表占位项（运行时 `刷新策略组列表` 会清空，
                // 空策略组等价于使用直接面板，此处仅保留该占位文本）。
                ui.add_enabled(
                    false,
                    egui::Label::new(egui::RichText::new("默认策略").color(theme.text_weak)),
                );
            } else {
                for index in 0..count {
                    let label = preset
                        .video_sr_strategy_group
                        .get(index)
                        .map_or_else(String::new, |panel| format_strategy(index, panel));
                    let (rect, response) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), theme.control_height.max(30.0)),
                        egui::Sense::click_and_drag(),
                    );
                    if ui.is_rect_visible(rect) {
                        let fill = if selected == Some(index) {
                            theme.selected
                        } else if response.hovered() {
                            theme.hover
                        } else {
                            egui::Color32::TRANSPARENT
                        };
                        ui.painter().rect_filled(rect, theme.corner_md(), fill);
                        let font = egui::FontId::proportional(theme.font_body);
                        let text =
                            widgets::ellipsize(ui, &label, rect.width() - 16.0, Some(font.clone()));
                        ui.painter().text(
                            rect.left_center() + egui::vec2(8.0, 0.0),
                            egui::Align2::LEFT_CENTER,
                            text,
                            font,
                            theme.text_secondary,
                        );
                    }
                    response.dnd_set_drag_payload(index);
                    if response.clicked() {
                        clicked = Some(index);
                    }
                    if response.double_clicked() {
                        double_clicked = Some(index);
                    }
                    if let Some(from) = response.dnd_release_payload::<usize>() {
                        reorder = Some((*from, index));
                    }
                }
            }
            if let Some(index) = clicked {
                selected = Some(index);
            }
            if let Some(index) = double_clicked {
                selected = Some(index);
                if let Some(panel) = preset.video_sr_strategy_group.get(index) {
                    preset.video_sr_direct_panel = panel.clone();
                }
            }
            if let Some((from, to)) = reorder {
                if from < preset.video_sr_strategy_group.len() {
                    let item = preset.video_sr_strategy_group.remove(from);
                    let to = to.min(preset.video_sr_strategy_group.len());
                    preset.video_sr_strategy_group.insert(to, item);
                    selected = Some(to);
                }
            }

            ui.horizontal(|ui| {
                if widgets::secondary_button(ui, "读取").clicked() {
                    if let Some(panel) =
                        selected.and_then(|index| preset.video_sr_strategy_group.get(index))
                    {
                        preset.video_sr_direct_panel = panel.clone();
                    }
                }
                if widgets::secondary_button(ui, "保存").clicked() {
                    let panel = preset.video_sr_direct_panel.clone();
                    selected = Some(save_strategy(
                        &mut preset.video_sr_strategy_group,
                        selected,
                        &panel,
                    ));
                }
                if widgets::secondary_button(ui, "移除").clicked() {
                    selected = remove_strategy(&mut preset.video_sr_strategy_group, selected);
                }
                if widgets::secondary_button(ui, "克隆").clicked() {
                    selected = clone_strategy(&mut preset.video_sr_strategy_group, selected);
                }
            });

            ui.ctx().data_mut(|data| {
                data.insert_temp(selected_id, selected);
            });
        });
    });
    filter_preview(ui, preset, FilterDialogKind::Superres);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    fn panel(width: &str, shader: &str) -> SrPanel {
        SrPanel {
            target_width: width.to_owned(),
            shader_path: shader.to_owned(),
            ..SrPanel::default()
        }
    }

    #[test]
    fn algorithm_options_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_超分.Designer.vb:361-388,425-452`：共 28 项（含空首项）。
        assert_eq!(ALGORITHM_OPTIONS.len(), 28);
        assert_eq!(ALGORITHM_OPTIONS[0], "");
        assert_eq!(
            &ALGORITHM_OPTIONS[..10],
            &[
                "",
                "none",
                "oversample",
                "bilinear",
                "nearest",
                "bicubic",
                "lanczos",
                "ewa_lanczos",
                "ewa_lanczossharp",
                "ewa_lanczos4sharpest",
            ]
        );
        assert_eq!(ALGORITHM_OPTIONS[27], "ewa_hanning");
        // 上/下采样共用同一 3FUI 候选表。
        assert_eq!(ALGORITHM_OPTIONS[5], "bicubic");
    }

    #[test]
    fn format_strategy_matches_3fui() {
        let mut p = panel("1920", "/tmp/Anime4K.glsl");
        p.target_height = "1080".to_owned();
        p.upscale_algorithm = "ewa_lanczos".to_owned();
        p.downscale_algorithm = "bicubic".to_owned();
        p.antiringing_strength = "0.8".to_owned();
        assert_eq!(
            format_strategy(0, &p),
            "1. w=1920 | h=1080 | up=ewa_lanczos | down=bicubic | anti=0.8 | Anime4K.glsl"
        );
        assert_eq!(format_strategy(2, &SrPanel::default()), "3. 空策略");
    }

    #[test]
    fn save_replaces_selected_or_appends() {
        let mut group = vec![panel("1280", "")];
        let saved = save_strategy(&mut group, Some(0), &panel("1920", ""));
        assert_eq!(saved, 0);
        assert_eq!(group.len(), 1);
        assert_eq!(group[0].target_width, "1920");

        let saved = save_strategy(&mut group, None, &panel("3840", ""));
        assert_eq!(saved, 1);
        assert_eq!(group.len(), 2);
        assert_eq!(group[1].target_width, "3840");

        // 越界选中按追加处理。
        let saved = save_strategy(&mut group, Some(9), &panel("7680", ""));
        assert_eq!(saved, 2);
        assert_eq!(group.len(), 3);
    }

    #[test]
    fn remove_and_clone_match_3fui_listbox_semantics() {
        let mut group = vec![panel("1280", ""), panel("1920", "")];
        let next = clone_strategy(&mut group, Some(0));
        assert_eq!(next, Some(1));
        assert_eq!(group.len(), 3);
        assert_eq!(group[1].target_width, "1280");

        let next = remove_strategy(&mut group, Some(1));
        assert_eq!(next, Some(1));
        assert_eq!(group.len(), 2);
        assert_eq!(group[1].target_width, "1920");

        assert_eq!(remove_strategy(&mut group, None), None);
        assert_eq!(remove_strategy(&mut group, Some(9)), None);
        assert_eq!(clone_strategy(&mut group, None), None);
    }

    #[test]
    fn enable_roundtrip_clears_direct_panel_and_group() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        preset.video_sr_direct_panel.target_width = "1920".to_owned();
        preset
            .video_sr_strategy_group
            .push(preset.video_sr_direct_panel.clone());
        assert!(is_enabled(&preset));
        set_enabled(&mut preset, false);
        assert!(!is_enabled(&preset));
        assert!(preset.video_sr_strategy_group.is_empty());
        assert!(preset.video_sr_direct_panel.target_width.is_empty());
    }
}
