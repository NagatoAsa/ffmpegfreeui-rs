//! 烧录字幕弹窗（三列：滤镜和来源 / 字体样式与颜色 / 距离与对齐）。
//!
//! 文案逐字对齐 3FUI `Form_v6_参数面板_烧录字幕.Designer.vb`：
//! - 选项列表首项为空（B-90）；
//! - 后缀优先级为三个有序下拉「优先 / 然后 / 最后」，存 `Vec<SubtitleFormat>` 三槽（B-91）；
//! - tooltip / water 原文（B-92）；
//! - 不保留自造分组标题/提示（B-93）。

use ffmpegfreeui_rs_core::preset::{
    PresetV6, SubtitleAlignment, SubtitleBorderStyle, SubtitleBurnFilter, SubtitleColor,
    SubtitleFormat, SubtitleSource,
};

use crate::widgets;

use super::{filter_preview, master_switch, FilterDialogKind};

/// 3FUI `Form_v6_参数面板_烧录字幕.Designer.vb:1499-1501`（首项为空）。
const BURN_OPTIONS: [(SubtitleBurnFilter, &str); 3] = [
    (SubtitleBurnFilter::NotSelected, ""),
    (SubtitleBurnFilter::Subtitles, "subtitles"),
    (SubtitleBurnFilter::Ass, "ass"),
];

/// 3FUI `Form_v6_参数面板_烧录字幕.Designer.vb:1461-1463`（首项为空）。
const SOURCE_OPTIONS: [(SubtitleSource, &str); 3] = [
    (SubtitleSource::NotSelected, ""),
    (SubtitleSource::ExternalFile, "外部文件"),
    (SubtitleSource::EmbeddedStream, "内嵌的流"),
];

/// 3FUI `Form_v6_参数面板_烧录字幕.Designer.vb:899-901`（首项为空）。
const BORDER_OPTIONS: [(SubtitleBorderStyle, &str); 3] = [
    (SubtitleBorderStyle::NotSelected, ""),
    (SubtitleBorderStyle::OutlineShadow, "边框+阴影"),
    (SubtitleBorderStyle::BackgroundBox, "背景框"),
];

/// 3FUI `Form_v6_参数面板_烧录字幕.Designer.vb:526-535`（首项为空）。
const ALIGNMENT_OPTIONS: [(SubtitleAlignment, &str); 10] = [
    (SubtitleAlignment::NotSelected, ""),
    (SubtitleAlignment::BottomLeft, "左下角"),
    (SubtitleAlignment::BottomCenter, "底部居中"),
    (SubtitleAlignment::BottomRight, "右下角"),
    (SubtitleAlignment::MiddleLeft, "左居中"),
    (SubtitleAlignment::Center, "正中"),
    (SubtitleAlignment::MiddleRight, "右居中"),
    (SubtitleAlignment::TopLeft, "左上角"),
    (SubtitleAlignment::TopCenter, "顶部居中"),
    (SubtitleAlignment::TopRight, "右上角"),
];

/// 后缀优先级三个下拉的选项（3FUI `MCB_后缀优先级1/2/3`，首项为空）。
const FORMAT_OPTIONS: [(SubtitleFormat, &str); 4] = [
    (SubtitleFormat::NotSelected, ""),
    (SubtitleFormat::Srt, "SRT"),
    (SubtitleFormat::Ass, "ASS"),
    (SubtitleFormat::Ssa, "SSA"),
];

const FILTER_TOOLTIP: &str =
    "建议使用默认 subtitles。ass 滤镜几乎只支持 ass 格式，而且几乎无法复写样式。";
const FONTS_DIR_TOOLTIP: &str =
    "要正确渲染 ass 中所使用的非常用字体，除了将字体文件安装到系统外，还可以手动指定文件夹";
const SUBTITLE_FOLDER_TOOLTIP: &str = "字幕文件在其他地方吗？可在此指定文件夹";
const SUBTITLE_NAME_TOOLTIP: &str = "字幕文件名不与视频同名？可在此指定多余字符 (不含后缀)";
const CUSTOM_FILTER_WATER: &str =
    "一旦写了这个，本页所有设置除了总开关之外全部失效，以这里的为准，这就像是自定义参数里完全自己写模式一样";

fn is_enabled(preset: &PresetV6) -> bool {
    preset.subtitle_burn_filter != SubtitleBurnFilter::NotSelected
        || !preset.subtitle_custom_filter.trim().is_empty()
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.subtitle_burn_filter = SubtitleBurnFilter::NotSelected;
        preset.subtitle_custom_filter.clear();
    } else if preset.subtitle_burn_filter == SubtitleBurnFilter::NotSelected {
        preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
    }
}

/// 取三个后缀优先级槽位（不足补 `未选择`，多出截断）。
///
/// 3FUI 存 `List(Of 烧字幕格式)` 固定三槽（`预设区段_画面帧_v6.vb:143-147`）。
fn priority_slots(preset: &PresetV6) -> [SubtitleFormat; 3] {
    let mut slots = [SubtitleFormat::NotSelected; 3];
    for (slot, format) in slots.iter_mut().zip(&preset.subtitle_format_priority) {
        *slot = *format;
    }
    slots
}

/// 写回三个后缀优先级槽位（与 3FUI 一致，固定保留三槽，可含重复/未选择）。
fn set_priority_slots(preset: &mut PresetV6, slots: [SubtitleFormat; 3]) {
    preset.subtitle_format_priority = slots.to_vec();
}

fn priority_dropdowns(ui: &mut egui::Ui, preset: &mut PresetV6) {
    widgets::param_group_title(ui, "后缀优先级（优先 -> 然后 -> 最后）");
    let mut slots = priority_slots(preset);
    let mut changed = false;
    for (index, (label, slot)) in ["优先", "然后", "最后"]
        .into_iter()
        .zip(&mut slots)
        .enumerate()
    {
        widgets::labeled_row(ui, widgets::RowLabel::new(label), |ui| {
            if widgets::combo_enum_field(
                ui,
                ("dialog-burn-format-priority", index),
                slot,
                &FORMAT_OPTIONS,
                72.0,
                None,
            )
            .changed()
            {
                changed = true;
            }
        });
    }
    if changed {
        set_priority_slots(preset, slots);
    }
}

/// 字幕颜色行（与 3FUI「设置/清除」等价：勾选 = 已设置 + 取色）。
///
/// 不使用 mod.rs 的 `color_row`，避免其自造的 "A.. R.. G.. B.." 提示行（B-54/B-93）。
fn subtitle_color_row(ui: &mut egui::Ui, label: &str, color: &mut SubtitleColor) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label), |ui| {
        widgets::param_checkbox(ui, "启用", &mut color.is_set);
        let mut rgba = egui::Rgba::from_rgba_unmultiplied(
            color.r.clamp(0, 255) as f32 / 255.0,
            color.g.clamp(0, 255) as f32 / 255.0,
            color.b.clamp(0, 255) as f32 / 255.0,
            color.a.clamp(0, 255) as f32 / 255.0,
        );
        if egui::color_picker::color_edit_button_rgba(
            ui,
            &mut rgba,
            egui::color_picker::Alpha::OnlyBlend,
        )
        .changed()
        {
            let [r, g, b, a] = rgba.to_srgba_unmultiplied();
            color.r = r as i32;
            color.g = g as i32;
            color.b = b as i32;
            color.a = a as i32;
        }
    });
}

fn text_with_tooltip(
    ui: &mut egui::Ui,
    label: &'static str,
    tooltip: &'static str,
    id: (&'static str, usize),
    value: &mut String,
    placeholder: &'static str,
) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label).tooltip(tooltip), |ui| {
        widgets::text_field(ui, ("filter-dialog-burn", id), value, placeholder, 220.0);
    });
}

fn path_with_tooltip(
    ui: &mut egui::Ui,
    label: &'static str,
    tooltip: &'static str,
    id: (&'static str, usize),
    value: &mut String,
    mode: widgets::PathPickMode,
) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label).tooltip(tooltip), |ui| {
        widgets::path_field(
            ui,
            ("filter-dialog-burn-path", id),
            value,
            "浏览 ...",
            300.0,
            mode,
            label,
        );
    });
}

/// 渲染烧录字幕弹窗内容（草稿 preset）。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-burn-subtitles-enable",
        "烧录字幕总开关 / 勾选才会烧 / 这是把字幕画到视频帧上，是破坏画面的行为，混流字幕在流控制里",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_space(4.0);
    ui.add_enabled_ui(enabled, |ui| {
        ui.columns(3, |columns| {
            // 左：滤镜和来源 / 外部来源配置 / 内嵌的流配置 / 字体文件夹
            {
                let ui = &mut columns[0];
                widgets::param_group_title(ui, "滤镜和来源").on_hover_text(FILTER_TOOLTIP);
                widgets::combo_enum_field(
                    ui,
                    "dialog-burn-filter",
                    &mut preset.subtitle_burn_filter,
                    &BURN_OPTIONS,
                    180.0,
                    Some(FILTER_TOOLTIP),
                );
                widgets::combo_enum_field(
                    ui,
                    "dialog-burn-source",
                    &mut preset.subtitle_source,
                    &SOURCE_OPTIONS,
                    180.0,
                    None,
                );
                match preset.subtitle_source {
                    SubtitleSource::ExternalFile => {
                        widgets::param_group_title(ui, "外部来源配置");
                        text_with_tooltip(
                            ui,
                            "字幕文件名多余字符",
                            SUBTITLE_NAME_TOOLTIP,
                            ("subtitle-name", 0),
                            &mut preset.subtitle_external_file_name,
                            "",
                        );
                        path_with_tooltip(
                            ui,
                            "字幕文件路径（不填是同目录）",
                            SUBTITLE_FOLDER_TOOLTIP,
                            ("subtitle-folder", 1),
                            &mut preset.subtitle_external_folder,
                            widgets::PathPickMode::Folder,
                        );
                        priority_dropdowns(ui, preset);
                    }
                    SubtitleSource::EmbeddedStream => {
                        widgets::param_group_title(ui, "内嵌的流配置");
                        widgets::labeled_row(ui, widgets::RowLabel::new("流索引"), |ui| {
                            widgets::text_field(
                                ui,
                                "filter-dialog-burn-stream",
                                &mut preset.subtitle_embedded_stream,
                                "",
                                120.0,
                            );
                        });
                    }
                    SubtitleSource::NotSelected | SubtitleSource::Unknown(_) => {}
                }
                path_with_tooltip(
                    ui,
                    "字体文件夹",
                    FONTS_DIR_TOOLTIP,
                    ("subtitle-fonts", 2),
                    &mut preset.subtitle_fonts_dir,
                    widgets::PathPickMode::Folder,
                );
            }
            // 中：字体样式 / 边框 / 文字颜色
            {
                let ui = &mut columns[1];
                widgets::param_group_title(ui, "字体样式");
                widgets::labeled_row(ui, widgets::RowLabel::new("字体名称"), |ui| {
                    widgets::text_field(
                        ui,
                        "filter-dialog-burn-font-name",
                        &mut preset.subtitle_style_name,
                        "FontName",
                        180.0,
                    );
                });
                widgets::labeled_row(
                    ui,
                    widgets::RowLabel::new("字体大小").param("FontSize"),
                    |ui| {
                        ui.add(
                            egui::DragValue::new(&mut preset.subtitle_style_size)
                                .range(0.0..=400.0)
                                .speed(1.0),
                        );
                    },
                );
                ui.horizontal(|ui| {
                    widgets::param_checkbox(ui, "粗体", &mut preset.subtitle_style_bold);
                    widgets::param_checkbox(ui, "斜体", &mut preset.subtitle_style_italic);
                });
                ui.horizontal(|ui| {
                    widgets::param_checkbox(ui, "下划线", &mut preset.subtitle_style_underline);
                    widgets::param_checkbox(ui, "删除线", &mut preset.subtitle_style_strikeout);
                });
                widgets::labeled_row(ui, widgets::RowLabel::new("边框类型"), |ui| {
                    widgets::combo_enum_field(
                        ui,
                        "dialog-burn-border",
                        &mut preset.subtitle_border_style,
                        &BORDER_OPTIONS,
                        160.0,
                        None,
                    );
                });
                widgets::labeled_row(
                    ui,
                    widgets::RowLabel::new("描边宽度").param("Outline"),
                    |ui| {
                        widgets::text_field(
                            ui,
                            "filter-dialog-burn-outline",
                            &mut preset.subtitle_outline_width,
                            "",
                            120.0,
                        );
                    },
                );
                widgets::labeled_row(
                    ui,
                    widgets::RowLabel::new("阴影距离").param("Shadow"),
                    |ui| {
                        widgets::text_field(
                            ui,
                            "filter-dialog-burn-shadow",
                            &mut preset.subtitle_shadow_distance,
                            "",
                            120.0,
                        );
                    },
                );
                widgets::param_group_title(ui, "文字颜色");
                subtitle_color_row(ui, "主要颜色", &mut preset.subtitle_primary_color);
                subtitle_color_row(ui, "次要颜色", &mut preset.subtitle_secondary_color);
                subtitle_color_row(ui, "描边颜色", &mut preset.subtitle_outline_color);
                subtitle_color_row(ui, "背景颜色", &mut preset.subtitle_background_color);
            }
            // 右：文字距离 / 对齐方位 / 补充样式
            {
                let ui = &mut columns[2];
                widgets::param_group_title(ui, "文字距离");
                widgets::labeled_row(
                    ui,
                    widgets::RowLabel::new("垂直边距").param("MarginV"),
                    |ui| {
                        widgets::text_field(
                            ui,
                            "filter-dialog-burn-margin-v",
                            &mut preset.subtitle_margin_vertical,
                            "",
                            120.0,
                        );
                    },
                );
                widgets::labeled_row(
                    ui,
                    widgets::RowLabel::new("左边距").param("MarginL"),
                    |ui| {
                        widgets::text_field(
                            ui,
                            "filter-dialog-burn-margin-l",
                            &mut preset.subtitle_margin_left,
                            "",
                            120.0,
                        );
                    },
                );
                widgets::labeled_row(
                    ui,
                    widgets::RowLabel::new("右边距").param("MarginR"),
                    |ui| {
                        widgets::text_field(
                            ui,
                            "filter-dialog-burn-margin-r",
                            &mut preset.subtitle_margin_right,
                            "",
                            120.0,
                        );
                    },
                );
                widgets::labeled_row(ui, widgets::RowLabel::new("字距").param("Spacing"), |ui| {
                    widgets::text_field(
                        ui,
                        "filter-dialog-burn-spacing",
                        &mut preset.subtitle_spacing,
                        "",
                        120.0,
                    );
                });
                widgets::labeled_row(
                    ui,
                    widgets::RowLabel::new("行距").param("LineSpacing"),
                    |ui| {
                        widgets::text_field(
                            ui,
                            "filter-dialog-burn-line-spacing",
                            &mut preset.subtitle_line_spacing,
                            "",
                            120.0,
                        );
                    },
                );
                widgets::param_group_title(ui, "对齐方位");
                widgets::combo_enum_field(
                    ui,
                    "dialog-burn-alignment",
                    &mut preset.subtitle_alignment,
                    &ALIGNMENT_OPTIONS,
                    160.0,
                    None,
                );
                widgets::param_group_title(ui, "补充样式 (force_style)");
                widgets::multiline_field(
                    ui,
                    "dialog-burn-extra-style",
                    &mut preset.subtitle_extra_style,
                    3,
                    240.0,
                    "",
                );
            }
        });
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "自己写滤镜取代所有设置");
            widgets::multiline_field(
                ui,
                "dialog-burn-custom-filter",
                &mut preset.subtitle_custom_filter,
                3,
                ui.available_width().max(240.0),
                CUSTOM_FILTER_WATER,
            );
        });
    });
    filter_preview(ui, preset, FilterDialogKind::BurnSubtitles);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn option_lists_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_烧录字幕.Designer.vb:1461-1463,1499-1501,899-901,526-535`。
        assert_eq!(
            BURN_OPTIONS,
            [
                (SubtitleBurnFilter::NotSelected, ""),
                (SubtitleBurnFilter::Subtitles, "subtitles"),
                (SubtitleBurnFilter::Ass, "ass"),
            ]
        );
        assert_eq!(
            SOURCE_OPTIONS,
            [
                (SubtitleSource::NotSelected, ""),
                (SubtitleSource::ExternalFile, "外部文件"),
                (SubtitleSource::EmbeddedStream, "内嵌的流"),
            ]
        );
        assert_eq!(
            BORDER_OPTIONS,
            [
                (SubtitleBorderStyle::NotSelected, ""),
                (SubtitleBorderStyle::OutlineShadow, "边框+阴影"),
                (SubtitleBorderStyle::BackgroundBox, "背景框"),
            ]
        );
        assert_eq!(ALIGNMENT_OPTIONS.len(), 10);
        assert_eq!(ALIGNMENT_OPTIONS[0], (SubtitleAlignment::NotSelected, ""));
        assert_eq!(ALIGNMENT_OPTIONS[9].1, "右上角");
        assert_eq!(
            FORMAT_OPTIONS,
            [
                (SubtitleFormat::NotSelected, ""),
                (SubtitleFormat::Srt, "SRT"),
                (SubtitleFormat::Ass, "ASS"),
                (SubtitleFormat::Ssa, "SSA"),
            ]
        );
    }

    #[test]
    fn priority_slots_pad_and_truncate_like_3fui() {
        let mut preset = PresetV6::default();
        assert_eq!(priority_slots(&preset), [SubtitleFormat::NotSelected; 3]);

        preset.subtitle_format_priority = vec![SubtitleFormat::Srt, SubtitleFormat::Ass];
        assert_eq!(
            priority_slots(&preset),
            [
                SubtitleFormat::Srt,
                SubtitleFormat::Ass,
                SubtitleFormat::NotSelected
            ]
        );

        // 3FUI 固定三槽，多出部分截断。
        preset.subtitle_format_priority = vec![
            SubtitleFormat::Ssa,
            SubtitleFormat::Srt,
            SubtitleFormat::Ass,
            SubtitleFormat::Srt,
        ];
        assert_eq!(
            priority_slots(&preset),
            [
                SubtitleFormat::Ssa,
                SubtitleFormat::Srt,
                SubtitleFormat::Ass
            ]
        );
    }

    #[test]
    fn set_priority_slots_stores_exactly_three_entries() {
        let mut preset = PresetV6::default();
        set_priority_slots(
            &mut preset,
            [
                SubtitleFormat::Ass,
                SubtitleFormat::NotSelected,
                SubtitleFormat::Srt,
            ],
        );
        // 3FUI `预设区段_画面帧_v6.vb:143-147` 总是写 3 个枚举（含未选择）。
        assert_eq!(
            preset.subtitle_format_priority,
            vec![
                SubtitleFormat::Ass,
                SubtitleFormat::NotSelected,
                SubtitleFormat::Srt
            ]
        );
        assert_eq!(
            priority_slots(&preset),
            [
                SubtitleFormat::Ass,
                SubtitleFormat::NotSelected,
                SubtitleFormat::Srt
            ]
        );
    }

    #[test]
    fn priority_checkbox_replacement_is_ordered_and_keeps_duplicates() {
        // 旧实现为 3 个复选（无序）；新实现必须保序，重复项由 core 去重。
        let mut preset = PresetV6::default();
        set_priority_slots(
            &mut preset,
            [
                SubtitleFormat::Ssa,
                SubtitleFormat::Ssa,
                SubtitleFormat::Srt,
            ],
        );
        assert_eq!(
            priority_slots(&preset),
            [
                SubtitleFormat::Ssa,
                SubtitleFormat::Ssa,
                SubtitleFormat::Srt
            ]
        );
    }

    #[test]
    fn enable_roundtrip_resets_burn_filter_and_custom() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        set_enabled(&mut preset, true);
        assert_eq!(preset.subtitle_burn_filter, SubtitleBurnFilter::Subtitles);
        preset.subtitle_custom_filter = "subtitles=x".to_owned();
        assert!(is_enabled(&preset));
        set_enabled(&mut preset, false);
        assert_eq!(preset.subtitle_burn_filter, SubtitleBurnFilter::NotSelected);
        assert!(preset.subtitle_custom_filter.is_empty());
    }
}
