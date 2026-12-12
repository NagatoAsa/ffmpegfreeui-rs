//! CPU 简易插帧弹窗（minterpolate，`视频参数_插帧_*` 9 字段）。
//!
//! 文案与选项逐字对齐 3FUI `Form_v6_参数面板_插帧_简易.Designer.vb`（B-87）。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;

use super::{filter_preview, master_switch, text_row, FilterDialogKind};

/// 3FUI `MCB_插帧模式.Items`（首项为空）。
const MODE_OPTIONS: &[(&str, &str)] =
    &[("", ""), ("blend", "两帧加权平均"), ("mci", "运动补偿插值")];
/// 3FUI `MCB_运动估计模式.Items`（首项为空）。
const ME_MODE_OPTIONS: &[(&str, &str)] = &[
    ("", ""),
    ("bidir", "双向运动估计"),
    ("bilat", "双侧运动估计"),
];
/// 3FUI `MCB_运动估计算法.Items`（首项为空）。
const ME_ALGORITHM_OPTIONS: &[(&str, &str)] = &[
    ("", ""),
    ("esa", "穷举搜索"),
    ("tss", "三步搜索"),
    ("tdls", "二维对数搜索"),
    ("ntss", "新三步搜索"),
    ("fss", "四步搜索"),
    ("ds", "菱形搜索"),
    ("hexbs", "基于 Hexagon"),
    ("epzs", "增强的预测区域"),
    ("umh", "不均匀多六边形"),
];
/// 3FUI `MCB_运动补偿模式.Items`（首项为空）。
const MC_MODE_OPTIONS: &[(&str, &str)] =
    &[("", ""), ("obmc", "重叠块运动补偿"), ("aobmc", "加权 obmc")];

/// 字符串下拉：首项空字符串，值即 3FUI 命令行值。
fn option_combo(
    ui: &mut egui::Ui,
    label: &'static str,
    param: &'static str,
    value: &mut String,
    options: &'static [(&'static str, &'static str)],
    width: f32,
) {
    let current = value.trim().to_owned();
    let selected = super::find_option_label(&current, options)
        .unwrap_or(current.as_str())
        .to_owned();
    widgets::labeled_row(ui, widgets::RowLabel::new(label).param(param), |ui| {
        egui::ComboBox::from_id_salt(("dialog-interp-option", label))
            .selected_text(selected)
            .width(width)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                for (option, display) in options {
                    if ui.selectable_label(current == *option, *display).clicked() {
                        *value = (*option).to_owned();
                    }
                }
            });
    });
}

fn is_enabled(preset: &PresetV6) -> bool {
    !preset.video_interp_target_fps.trim().is_empty()
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.video_interp_target_fps.clear();
        preset.video_interp_mode.clear();
        preset.video_interp_me_mode.clear();
        preset.video_interp_me_algorithm.clear();
        preset.video_interp_mc_mode.clear();
        preset.video_interp_variable_block = false;
        preset.video_interp_block_size.clear();
        preset.video_interp_search_range.clear();
        preset.video_interp_scene_change_strength.clear();
    }
}

/// 渲染 CPU 简易插帧弹窗内容（草稿 preset）。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-interp-enable",
        "插帧总开关 / 勾选才会使用 / 建议考虑 AI 软件，如 SVP、TopazAI",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_space(4.0);
    ui.add_enabled_ui(enabled, |ui| {
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "目标帧率   然后就不要在其他地方设置帧率了");
            text_row(
                ui,
                "目标帧率",
                "fps=",
                &mut preset.video_interp_target_fps,
                "fps=",
            );
            widgets::param_group_title(ui, "算法设置   推荐的最佳质量：运动补偿插值 + 加权 obmc");
            option_combo(
                ui,
                "插帧模式",
                "mi_mode=",
                &mut preset.video_interp_mode,
                MODE_OPTIONS,
                220.0,
            );
        });
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "识别设置   值越大计算需求越多越稳定");
            option_combo(
                ui,
                "运动估计模式",
                "me_mode=",
                &mut preset.video_interp_me_mode,
                ME_MODE_OPTIONS,
                220.0,
            );
            option_combo(
                ui,
                "运动估计算法",
                "me=",
                &mut preset.video_interp_me_algorithm,
                ME_ALGORITHM_OPTIONS,
                240.0,
            );
            option_combo(
                ui,
                "运动补偿模式",
                "mc_mode=",
                &mut preset.video_interp_mc_mode,
                MC_MODE_OPTIONS,
                220.0,
            );
            ui.horizontal(|ui| {
                widgets::param_checkbox(
                    ui,
                    "可变块大小的运动补偿 vsbmc=1",
                    &mut preset.video_interp_variable_block,
                );
            });
            text_row(
                ui,
                "块大小 (默认 16)",
                "mb_size=",
                &mut preset.video_interp_block_size,
                "mb_size=",
            );
            text_row(
                ui,
                "搜索范围 (默认 32)",
                "search_param=",
                &mut preset.video_interp_search_range,
                "search_param=",
            );
            text_row(
                ui,
                "场景变化检测强度 scd=fdiff 默认 10",
                "scd_threshold=",
                &mut preset.video_interp_scene_change_strength,
                "scd_threshold=",
            );
        });
    });
    filter_preview(ui, preset, FilterDialogKind::Interp);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn option_lists_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_插帧_简易.Designer.vb:291-293,364-373,410-412,449-451`。
        assert_eq!(
            MODE_OPTIONS,
            &[("", ""), ("blend", "两帧加权平均"), ("mci", "运动补偿插值")]
        );
        assert_eq!(
            ME_MODE_OPTIONS,
            &[
                ("", ""),
                ("bidir", "双向运动估计"),
                ("bilat", "双侧运动估计")
            ]
        );
        assert_eq!(
            ME_ALGORITHM_OPTIONS,
            &[
                ("", ""),
                ("esa", "穷举搜索"),
                ("tss", "三步搜索"),
                ("tdls", "二维对数搜索"),
                ("ntss", "新三步搜索"),
                ("fss", "四步搜索"),
                ("ds", "菱形搜索"),
                ("hexbs", "基于 Hexagon"),
                ("epzs", "增强的预测区域"),
                ("umh", "不均匀多六边形"),
            ]
        );
        assert_eq!(
            MC_MODE_OPTIONS,
            &[("", ""), ("obmc", "重叠块运动补偿"), ("aobmc", "加权 obmc")]
        );
        // 每组首项都是空（显示为空字符串，对应 3FUI 空首项）。
        for options in [
            MODE_OPTIONS,
            ME_MODE_OPTIONS,
            ME_ALGORITHM_OPTIONS,
            MC_MODE_OPTIONS,
        ] {
            assert_eq!(options[0], ("", ""));
        }
    }

    #[test]
    fn enable_roundtrip_clears_interp_fields() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        preset.video_interp_target_fps = "60".to_owned();
        preset.video_interp_mode = "mci".to_owned();
        assert!(is_enabled(&preset));
        set_enabled(&mut preset, false);
        assert!(!is_enabled(&preset));
        assert!(preset.video_interp_mode.is_empty());
    }
}
