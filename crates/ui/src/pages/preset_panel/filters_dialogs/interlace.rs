//! 扫描方式弹窗（yadif/bwdif/tinterlace/fieldmatch/IVTC 等 14 种固定串）。

use ffmpegfreeui_rs_core::preset::{PresetV6, ScanMethod};

use crate::widgets;

use super::{master_switch, record_layout};

/// 3FUI `Form_v6_参数面板_扫描方式.Designer.vb:70-84` 原文（首项为空）。
const METHOD_OPTIONS: [(ScanMethod, &str); 15] = [
    (ScanMethod::NotSelected, ""),
    (
        ScanMethod::YadifFrameAutoSpatial,
        "隔行转逐行 - yadif 单帧输入+自动场序+空间检查",
    ),
    (
        ScanMethod::YadifFrameTffSpatial,
        "隔行转逐行 - yadif 单帧输入+顶场优先+空间检查",
    ),
    (
        ScanMethod::YadifFrameBffSpatial,
        "隔行转逐行 - yadif 单帧输入+底场优先+空间检查",
    ),
    (
        ScanMethod::TinterlaceTop,
        "逐行转隔行 - tinterlace 顶场优先",
    ),
    (
        ScanMethod::TinterlaceBottom,
        "逐行转隔行 - tinterlace 底场优先",
    ),
    (
        ScanMethod::NtscStandardIvTc,
        "NTSC 标准 IVTC 胶片 3:2 pulldown 转逐行",
    ),
    (ScanMethod::NtscPureInterlaced, "NTSC 纯隔行 非胶片 转逐行"),
    (
        ScanMethod::NtscAutoPulldownTo25,
        "NTSC 自动检测 pulldown 模式至 25fps",
    ),
    (ScanMethod::PalStandardDeinterlace, "PAL 标准反交错"),
    (
        ScanMethod::PalStandardDeinterlaceDouble,
        "PAL 标准反交错 双倍帧率",
    ),
    (ScanMethod::PalHighQualityDeinterlace, "PAL 高质量反交错"),
    (
        ScanMethod::PalHighQualityDeinterlaceDouble,
        "PAL 高质量反交错 双倍帧率",
    ),
    (
        ScanMethod::YadifCudaAuto,
        "CUDA 隔行转逐行 - yadif_cuda 自动场序",
    ),
    (
        ScanMethod::BwdifCudaAuto,
        "CUDA 高质量反交错 - bwdif_cuda 自动场序",
    ),
];

fn method_label(method: ScanMethod) -> &'static str {
    METHOD_OPTIONS
        .iter()
        .find(|(value, _)| *value == method)
        .map_or("", |(_, label)| *label)
}

fn is_enabled(preset: &PresetV6) -> bool {
    preset.video_scan_method != ScanMethod::NotSelected
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    preset.video_scan_method = if enabled {
        ScanMethod::YadifFrameAutoSpatial
    } else {
        ScanMethod::NotSelected
    };
}

/// 渲染扫描方式弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_扫描方式.Designer.vb`）：总开关 → `MCB_扫描方式`
/// （`Dock=Fill`，544×32），没有分组标题或说明段落；滤镜链说明放在 tooltip。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-interlace-enable",
        "扫描方式总开关 / 勾选才会启用",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        let width = ui.available_width();
        let response = egui::ComboBox::from_id_salt("dialog-interlace-method")
            .selected_text(method_label(preset.video_scan_method))
            .width(width)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                for (method, label) in METHOD_OPTIONS {
                    ui.selectable_value(&mut preset.video_scan_method, method, label);
                }
            })
            .response
            .on_hover_text(
                "每种方式对应一条固定滤镜链；CUDA 方式需 N 卡与对应滤镜。\
                 「双倍帧率」输出帧率为输入两倍，注意与帧率/插帧设置配合。",
            );
        record_layout("combo", "扫描方式", None, &response);
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn method_options_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_扫描方式.Designer.vb:70-84`，共 14 项 + 空首项。
        assert_eq!(METHOD_OPTIONS.len(), 15);
        assert_eq!(METHOD_OPTIONS[0], (ScanMethod::NotSelected, ""));
        assert_eq!(
            METHOD_OPTIONS[1].1,
            "隔行转逐行 - yadif 单帧输入+自动场序+空间检查"
        );
        assert_eq!(
            METHOD_OPTIONS[14].1,
            "CUDA 高质量反交错 - bwdif_cuda 自动场序"
        );
        for (method, label) in METHOD_OPTIONS {
            if method != ScanMethod::NotSelected {
                assert!(!label.is_empty());
            }
            assert_eq!(method_label(method), label);
        }
    }

    #[test]
    fn layout_is_switch_then_full_width_combo() {
        // Designer：MCK_扫描方式总开关 → MCB_扫描方式（Fill 544×32），无分组标题/说明行。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        preset.video_scan_method = ScanMethod::YadifFrameAutoSpatial;
        let trace = tests_support::trace(FilterDialogKind::Interlace, &mut preset, 584.0);
        assert_eq!(
            tests_support::summary(&trace),
            vec![
                ("switch", "扫描方式总开关 / 勾选才会启用".to_owned(), None),
                ("combo", "扫描方式".to_owned(), None),
            ]
        );
    }

    #[test]
    fn enable_roundtrip_sets_default_scan_method() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        set_enabled(&mut preset, true);
        assert_eq!(preset.video_scan_method, ScanMethod::YadifFrameAutoSpatial);
        set_enabled(&mut preset, false);
        assert_eq!(preset.video_scan_method, ScanMethod::NotSelected);
    }
}
