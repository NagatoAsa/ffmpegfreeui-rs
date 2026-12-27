//! 烧录字幕弹窗（四列：滤镜和来源 / 字体样式与颜色 / 对齐与距离 / 补充样式与自定义滤镜）。
//!
//! 文案沿用既有实现（选项/标签/提示语义对齐 3FUI `Form_v6_参数面板_烧录字幕`）：
//! - 选项列表首项为空；
//! - 后缀优先级为三个有序下拉「优先 / 然后 / 最后」，存 `Vec<SubtitleFormat>` 三槽；
//! - tooltip / water 沿用原文；
//! - 不保留自造分组标题/提示。
//!
//! 逐控件布局（`Form_v6_参数面板_烧录字幕.Designer.vb`）：内容区四列，
//! 列宽/列内控件宽度按 Designer（见各列函数注释与逐控件表）。

use ffmpegfreeui_rs_core::preset::{
    PresetV6, SubtitleAlignment, SubtitleBorderStyle, SubtitleBurnFilter, SubtitleColor,
    SubtitleFormat, SubtitleSource,
};

use crate::widgets;

use super::{
    field_block, field_caption, fixed_row, fixed_row_spaced, group_block, master_switch,
    record_layout, record_marker,
};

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
const CUSTOM_FILTER_WATER: &str = "一旦写了这个，本页所有设置除了总开关之外全部失效，以这里的为准，这就像是自定义参数里完全自己写模式一样";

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
/// 3FUI 存 `List（Of 烧字幕格式）` 固定三槽（`预设区段_画面帧_v6.vb:143-147`）。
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

/// 3FUI 左列（`Panel1`，内容宽 320）：滤镜和来源 → 外部来源配置 → 内嵌的流配置。
///
/// 顺序（Designer `Panel1` 自下而上 Dock=Top）：滤镜和来源标题 →
/// 滤镜选择 156 + 字幕来源 154 → 外部来源配置标题 → 后缀优先级（3×100）→
/// 字幕文件名多余字符(320)→ 字幕文件路径(320)→ 内嵌的流配置标题 → 流索引(100)。
fn left_column(ui: &mut egui::Ui, preset: &mut PresetV6) {
    group_block(ui, "滤镜和来源", "");
    fixed_row(ui, &[156.0, 10.0, 154.0], |ui, index| match index {
        0 => {
            let response = widgets::combo_enum_field(
                ui,
                "dialog-burn-filter",
                &mut preset.subtitle_burn_filter,
                &BURN_OPTIONS,
                156.0, // Designer `MCB_滤镜选择` 156×32。
                Some(FILTER_TOOLTIP),
            );
            record_layout("combo", "滤镜选择", Some(156.0), &response.response);
        }
        2 => {
            let response = widgets::combo_enum_field(
                ui,
                "dialog-burn-source",
                &mut preset.subtitle_source,
                &SOURCE_OPTIONS,
                154.0, // Designer `MCB_字幕来源` Fill=154×32。
                None,
            );
            record_layout("combo", "字幕来源", Some(154.0), &response.response);
        }
        _ => {}
    });

    group_block(ui, "外部来源配置", "");
    field_caption(ui, "后缀优先级（优先 -> 然后 -> 最后）");
    let mut slots = priority_slots(preset);
    let mut changed = false;
    fixed_row(ui, &[100.0, 10.0, 100.0, 10.0, 100.0], |ui, index| {
        if index % 2 != 0 || index / 2 >= slots.len() {
            return;
        }
        let slot_index = index / 2;
        let response = widgets::combo_enum_field(
            ui,
            ("dialog-burn-format-priority", slot_index),
            &mut slots[slot_index],
            &FORMAT_OPTIONS,
            100.0, // Designer `MCB_后缀优先级1/2/3` 各 100×32。
            None,
        );
        record_layout(
            "combo",
            ["优先", "然后", "最后"][slot_index],
            Some(100.0),
            &response.response,
        );
        changed |= response.changed();
    });
    if changed {
        set_priority_slots(preset, slots);
    }

    let response = field_block(ui, "字幕文件名多余字符", "", |ui| {
        widgets::text_field(
            ui,
            "filter-dialog-burn-name",
            &mut preset.subtitle_external_file_name,
            "",
            320.0, // Designer `MTB_字幕文件多余字符` Fill=320×32。
        )
    })
    .on_hover_text(SUBTITLE_NAME_TOOLTIP);
    record_layout("text", "字幕文件名多余字符", Some(320.0), &response);

    field_caption(ui, "字幕文件路径（不填是同目录）");
    let response = widgets::path_field(
        ui,
        "filter-dialog-burn-folder",
        &mut preset.subtitle_external_folder,
        "浏览 ...",
        320.0, // Designer `MCB_字幕文件路径` Fill=320×32。
        widgets::PathPickMode::Folder,
        "字幕文件夹",
    )
    .on_hover_text(SUBTITLE_FOLDER_TOOLTIP);
    record_layout("path", "字幕文件路径", Some(320.0), &response);
    crate::pages::tools::record_anchor(response.rect, "param.burn.subtitle_folder");

    group_block(ui, "内嵌的流配置", "");
    let response = field_block(ui, "流索引", "", |ui| {
        widgets::text_field(
            ui,
            "filter-dialog-burn-stream",
            &mut preset.subtitle_embedded_stream,
            "",
            100.0, // Designer `MTB_内嵌的流索引` 100×32。
        )
    });
    record_layout("text", "流索引", Some(100.0), &response);
}

/// 字幕颜色行（与 3FUI「设置/清除」等价：勾选 = 已设置 + 取色）。
///
/// 3FUI 为 256×45「主要颜色/次要颜色/…」按钮 + 64×45「清除」按钮（打开颜色对话框）；
/// egui 无 WinForms 颜色对话框，改为「启用」复选 + 颜色按钮（差异见表）。
fn subtitle_color_row(ui: &mut egui::Ui, label: &str, color: &mut SubtitleColor) {
    record_marker("color", label);
    ui.horizontal(|ui| {
        widgets::param_checkbox(ui, label, &mut color.is_set);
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

/// 3FUI 中列（`Panel2`，内容宽 330）：字体样式 → 边框类型/描边宽度/阴影距离 → 文字颜色 → 字体文件夹。
///
/// 3FUI 的「设置基本样式 / 清除」（256×45 + 64×45，打开字体对话框）在本移植中改为
/// 内联字体名/字号/样式复选；其余控件宽度按 Designer（边框 182、描边 64、阴影 64、路径 330）。
fn middle_column(ui: &mut egui::Ui, preset: &mut PresetV6) {
    group_block(ui, "字体样式", "");
    fixed_row(ui, &[220.0, 10.0, 100.0], |ui, index| match index {
        0 => {
            let response = widgets::text_field(
                ui,
                "filter-dialog-burn-font-name",
                &mut preset.subtitle_style_name,
                "FontName",
                220.0,
            );
            record_layout("text", "字体名称", Some(220.0), &response);
        }
        2 => {
            let theme = crate::theme::current(ui.ctx());
            let response = widgets::with_no_text_edit_focus_stroke(ui, &theme, |ui| {
                ui.add_sized(
                    egui::vec2(100.0, theme.control_height),
                    egui::DragValue::new(&mut preset.subtitle_style_size)
                        .range(0.0..=400.0)
                        .speed(1.0),
                )
            });
            record_layout("value", "字体大小", Some(100.0), &response);
        }
        _ => {}
    });
    ui.horizontal(|ui| {
        widgets::param_checkbox(ui, "粗体", &mut preset.subtitle_style_bold);
        widgets::param_checkbox(ui, "斜体", &mut preset.subtitle_style_italic);
    });
    ui.horizontal(|ui| {
        widgets::param_checkbox(ui, "下划线", &mut preset.subtitle_style_underline);
        widgets::param_checkbox(ui, "删除线", &mut preset.subtitle_style_strikeout);
    });

    fixed_row(ui, &[192.0, 74.0, 64.0], |ui, index| {
        header_cell_inline(ui, ["边框类型", "描边宽度", "阴影距离"][index]);
    });
    fixed_row(ui, &[192.0, 74.0, 64.0], |ui, index| match index {
        0 => {
            let response = widgets::combo_enum_field(
                ui,
                "dialog-burn-border",
                &mut preset.subtitle_border_style,
                &BORDER_OPTIONS,
                182.0, // Designer `MCB_边框类型` 182×32。
                None,
            );
            record_layout("combo", "边框类型", Some(182.0), &response.response);
        }
        1 => {
            let response = widgets::text_field(
                ui,
                "filter-dialog-burn-outline",
                &mut preset.subtitle_outline_width,
                "",
                64.0, // Designer `MTB_描边宽度` 64×32。
            );
            record_layout("text", "描边宽度", Some(64.0), &response);
        }
        _ => {
            let response = widgets::text_field(
                ui,
                "filter-dialog-burn-shadow",
                &mut preset.subtitle_shadow_distance,
                "",
                64.0, // Designer `MTB_阴影距离` 64×32。
            );
            record_layout("text", "阴影距离", Some(64.0), &response);
        }
    });

    field_caption(ui, "文字颜色");
    subtitle_color_row(ui, "主要颜色", &mut preset.subtitle_primary_color);
    subtitle_color_row(ui, "次要颜色", &mut preset.subtitle_secondary_color);
    subtitle_color_row(ui, "描边颜色", &mut preset.subtitle_outline_color);
    subtitle_color_row(ui, "背景颜色", &mut preset.subtitle_background_color);

    group_block(ui, "字体文件夹", "");
    let response = widgets::path_field(
        ui,
        "filter-dialog-burn-fonts-dir",
        &mut preset.subtitle_fonts_dir,
        "浏览 ...",
        330.0, // Designer `MCB_字体文件夹路径` Fill=330×32。
        widgets::PathPickMode::Folder,
        "字体文件夹",
    )
    .on_hover_text(FONTS_DIR_TOOLTIP);
    record_layout("path", "字体文件夹", Some(330.0), &response);
    crate::pages::tools::record_anchor(response.rect, "param.burn.fonts_dir");
}

/// 列内表头标签（3FUI `Panel11` 的 64/192 宽 HCL；无 10px 左内边距）。
fn header_cell_inline(ui: &mut egui::Ui, text: &str) {
    let theme = crate::theme::current(ui.ctx());
    let response = ui.add(egui::Label::new(
        egui::RichText::new(text)
            .size(theme.font_body)
            .color(theme.text),
    ));
    record_layout("header", text, None, &response);
}

/// 3FUI 右列（`Panel3`，内容宽 130）：对齐方位 → 垂直边距/左边距/右边距 → 文字距离（字距/行距）。
fn right_column(ui: &mut egui::Ui, preset: &mut PresetV6) {
    group_block(ui, "对齐方位", "");
    let response = widgets::combo_enum_field(
        ui,
        "dialog-burn-alignment",
        &mut preset.subtitle_alignment,
        &ALIGNMENT_OPTIONS,
        130.0, // Designer `MCB_对齐方位` Fill=130×32。
        None,
    );
    record_layout("combo", "对齐方位", Some(130.0), &response.response);

    for (label, value) in [
        ("垂直边距", &mut preset.subtitle_margin_vertical),
        ("左边距", &mut preset.subtitle_margin_left),
        ("右边距", &mut preset.subtitle_margin_right),
    ] {
        field_caption(ui, label);
        let response =
            widgets::text_field(ui, ("filter-dialog-burn-margin", label), value, "", 130.0);
        record_layout("text", label, Some(130.0), &response);
    }

    group_block(ui, "文字距离", "");
    for (label, value) in [
        ("字距", &mut preset.subtitle_spacing),
        ("行距", &mut preset.subtitle_line_spacing),
    ] {
        let response = field_block(ui, label, "", |ui| {
            widgets::text_field(ui, ("filter-dialog-burn-spacing", label), value, "", 130.0)
        });
        record_layout("text", label, Some(130.0), &response);
    }
}

/// 3FUI 最右列（`Panel16`，内容宽 304）：补充样式 (force_style) → 自己写滤镜取代所有设置。
fn rightmost_column(ui: &mut egui::Ui, preset: &mut PresetV6) {
    group_block(ui, "补充样式 (force_style)", "");
    let width = ui.available_width().min(304.0); // Designer `MTB_补充样式` 304×191。
    let response = widgets::multiline_field(
        ui,
        "dialog-burn-extra-style",
        &mut preset.subtitle_extra_style,
        6,
        width,
        "",
    );
    record_layout("multiline", "补充样式", Some(width), &response);

    group_block(ui, "自己写滤镜取代所有设置", "");
    let width = ui.available_width().min(304.0); // Designer `MTB_自己写整个滤镜` 304×250。
    let response = widgets::multiline_field(
        ui,
        "dialog-burn-custom-filter",
        &mut preset.subtitle_custom_filter,
        8,
        width,
        CUSTOM_FILTER_WATER,
    );
    record_layout("multiline", "自己写滤镜", Some(width), &response);
}

/// 渲染烧录字幕弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_烧录字幕.Designer.vb`）：总开关 → 四列内容
/// （左 320 / 中 330 / 右 130 / 最右 Fill≈304，列间 20px 由面板 Padding 提供）。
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
    ui.add_enabled_ui(enabled, |ui| {
        fixed_row_spaced(
            ui,
            &[320.0, 330.0, 130.0, f32::INFINITY],
            20.0,
            |ui, index| match index {
                0 => left_column(ui, preset),
                1 => middle_column(ui, preset),
                2 => right_column(ui, preset),
                _ => rightmost_column(ui, preset),
            },
        );
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn layout_matches_3fui_four_columns_order_and_widths() {
        // Designer：总开关 → 四列内容（左 320 / 中 330 / 右 130 / 最右 Fill≈304）。
        use super::super::{FilterDialogKind, tests_support};
        let mut preset = PresetV6::default();
        preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        preset.subtitle_source = SubtitleSource::ExternalFile;
        let trace = tests_support::trace(FilterDialogKind::BurnSubtitles, &mut preset, 1184.0);
        let expected = vec![
            (
                "switch",
                "烧录字幕总开关 / 勾选才会烧 / 这是把字幕画到视频帧上，是破坏画面的行为，混流字幕在流控制里"
                    .to_owned(),
                None,
            ),
            ("heading", "滤镜和来源".to_owned(), None),
            ("combo", "滤镜选择".to_owned(), Some(156)),
            ("combo", "字幕来源".to_owned(), Some(154)),
            ("heading", "外部来源配置".to_owned(), None),
            ("caption", "后缀优先级（优先 -> 然后 -> 最后）".to_owned(), None),
            ("combo", "优先".to_owned(), Some(100)),
            ("combo", "然后".to_owned(), Some(100)),
            ("combo", "最后".to_owned(), Some(100)),
            ("caption", "字幕文件名多余字符".to_owned(), None),
            ("text", "字幕文件名多余字符".to_owned(), Some(320)),
            ("caption", "字幕文件路径（不填是同目录）".to_owned(), None),
            ("path", "字幕文件路径".to_owned(), Some(320)),
            ("heading", "内嵌的流配置".to_owned(), None),
            ("caption", "流索引".to_owned(), None),
            ("text", "流索引".to_owned(), Some(100)),
            ("heading", "字体样式".to_owned(), None),
            ("text", "字体名称".to_owned(), Some(220)),
            ("value", "字体大小".to_owned(), Some(100)),
            ("header", "边框类型".to_owned(), None),
            ("header", "描边宽度".to_owned(), None),
            ("header", "阴影距离".to_owned(), None),
            ("combo", "边框类型".to_owned(), Some(182)),
            ("text", "描边宽度".to_owned(), Some(64)),
            ("text", "阴影距离".to_owned(), Some(64)),
            ("caption", "文字颜色".to_owned(), None),
            ("color", "主要颜色".to_owned(), None),
            ("color", "次要颜色".to_owned(), None),
            ("color", "描边颜色".to_owned(), None),
            ("color", "背景颜色".to_owned(), None),
            ("heading", "字体文件夹".to_owned(), None),
            ("path", "字体文件夹".to_owned(), Some(330)),
            ("heading", "对齐方位".to_owned(), None),
            ("combo", "对齐方位".to_owned(), Some(130)),
            ("caption", "垂直边距".to_owned(), None),
            ("text", "垂直边距".to_owned(), Some(130)),
            ("caption", "左边距".to_owned(), None),
            ("text", "左边距".to_owned(), Some(130)),
            ("caption", "右边距".to_owned(), None),
            ("text", "右边距".to_owned(), Some(130)),
            ("heading", "文字距离".to_owned(), None),
            ("caption", "字距".to_owned(), None),
            ("text", "字距".to_owned(), Some(130)),
            ("caption", "行距".to_owned(), None),
            ("text", "行距".to_owned(), Some(130)),
            ("heading", "补充样式 (force_style)".to_owned(), None),
            ("multiline", "补充样式".to_owned(), Some(304)),
            ("heading", "自己写滤镜取代所有设置".to_owned(), None),
            ("multiline", "自己写滤镜".to_owned(), Some(304)),
        ];
        assert_eq!(tests_support::summary(&trace), expected);

        // 四列横排位置：中列 - 左列 = 340，右列 - 中列 = 350，最右列 - 右列 = 150
        // （Designer 320/330/130 + 20px 列间 Padding）。
        let x = |role: &str, label: &str| {
            trace
                .iter()
                .find(|entry| entry.role == role && entry.label == label)
                .unwrap_or_else(|| panic!("缺少记录：{role}/{label}"))
                .rect
                .min
                .x
        };
        let left = x("combo", "滤镜选择");
        let middle = x("text", "字体名称");
        let right = x("combo", "对齐方位");
        let rightmost = x("multiline", "补充样式");
        assert!(
            (middle - left - 340.0).abs() <= 2.0,
            "中列偏移：{middle} - {left}"
        );
        assert!(
            (right - middle - 350.0).abs() <= 2.0,
            "右列偏移：{right} - {middle}"
        );
        assert!(
            (rightmost - right - 150.0).abs() <= 2.0,
            "最右列偏移：{rightmost} - {right}"
        );
    }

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
