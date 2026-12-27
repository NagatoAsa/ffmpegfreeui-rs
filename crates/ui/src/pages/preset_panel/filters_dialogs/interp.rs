//! CPU 简易插帧弹窗（minterpolate，`视频参数_插帧_*` 9 字段）。
//!
//! 文案与选项逐字对齐 3FUI `Form_v6_参数面板_插帧_简易.Designer.vb`。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;

use super::{fixed_row, group_block, header_cell, master_switch, record_layout};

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

/// 字符串下拉（首项空字符串，值即 3FUI 命令行值）。
fn option_combo(
    ui: &mut egui::Ui,
    id: &'static str,
    value: &mut String,
    options: &'static [(&'static str, &'static str)],
    width: f32,
) -> egui::Response {
    let current = value.trim().to_owned();
    let selected = super::find_option_label(&current, options)
        .unwrap_or(current.as_str())
        .to_owned();
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .width(width)
        .show_ui(ui, |ui| {
            widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
            for (option, display) in options {
                if ui.selectable_label(current == *option, *display).clicked() {
                    *value = (*option).to_owned();
                }
            }
        })
        .response
}

/// 三个 160 宽表头列（3FUI `Panel4`/`Panel7` Dock=Left 的等效）。
fn header_columns(ui: &mut egui::Ui, labels: [&str; 3]) {
    fixed_row(ui, &[160.0, 160.0, f32::INFINITY], |ui, index| {
        header_cell(ui, labels[index]);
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
///
/// 3FUI（`Form_v6_参数面板_插帧_简易.Designer.vb`）：总开关 → 目标帧率（100×32）→
/// 「算法设置」：插帧模式/运动估计模式/运动估计算法（各 160 表头列 + 150×32 下拉）→
/// 运动补偿模式（150×32）+ 可变块大小复选(Fill)→ 「识别设置」：
/// 块大小/搜索范围/场景变化检测强度（各 160 表头列 + 150×32 输入框）。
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
    ui.add_enabled_ui(enabled, |ui| {
        group_block(ui, "目标帧率", crate::components::notice::FRAME_RATE_HINT);
        let response = widgets::text_field(
            ui,
            "dialog-interp-target-fps",
            &mut preset.video_interp_target_fps,
            "fps=",
            100.0, // Designer `MTB_目标帧率` 100×32。
        );
        record_layout("text", "目标帧率", Some(100.0), &response);

        group_block(ui, "算法设置", "推荐的最佳质量：运动补偿插值 + 加权 obmc");
        header_columns(ui, ["插帧模式", "运动估计模式", "运动估计算法"]);
        fixed_row(
            ui,
            &[160.0, 160.0, f32::INFINITY],
            |ui, index| match index {
                0 => {
                    let response = option_combo(
                        ui,
                        "dialog-interp-mode",
                        &mut preset.video_interp_mode,
                        MODE_OPTIONS,
                        150.0,
                    );
                    record_layout("combo", "插帧模式", Some(150.0), &response);
                }
                1 => {
                    let response = option_combo(
                        ui,
                        "dialog-interp-me-mode",
                        &mut preset.video_interp_me_mode,
                        ME_MODE_OPTIONS,
                        150.0,
                    );
                    record_layout("combo", "运动估计模式", Some(150.0), &response);
                }
                _ => {
                    let response = option_combo(
                        ui,
                        "dialog-interp-me-algorithm",
                        &mut preset.video_interp_me_algorithm,
                        ME_ALGORITHM_OPTIONS,
                        150.0,
                    );
                    record_layout("combo", "运动估计算法", Some(150.0), &response);
                }
            },
        );

        fixed_row(ui, &[160.0, f32::INFINITY], |ui, index| {
            if index == 0 {
                header_cell(ui, "运动补偿模式");
            }
        });
        fixed_row(ui, &[160.0, f32::INFINITY], |ui, index| {
            if index == 0 {
                let response = option_combo(
                    ui,
                    "dialog-interp-mc-mode",
                    &mut preset.video_interp_mc_mode,
                    MC_MODE_OPTIONS,
                    150.0,
                );
                record_layout("combo", "运动补偿模式", Some(150.0), &response);
            } else {
                let response = widgets::param_checkbox(
                    ui,
                    "可变块大小的运动补偿 vsbmc=1",
                    &mut preset.video_interp_variable_block,
                );
                record_layout("check", "可变块大小的运动补偿 vsbmc=1", None, &response);
            }
        });

        group_block(ui, "识别设置", "值越大计算需求越多越稳定");
        header_columns(
            ui,
            [
                "块大小 (默认 16)",
                "搜索范围 (默认 32)",
                "场景变化检测强度 scd=fdiff 默认 10",
            ],
        );
        fixed_row(ui, &[160.0, 160.0, f32::INFINITY], |ui, index| {
            let (id, label, value, placeholder) = match index {
                0 => (
                    "dialog-interp-block-size",
                    "块大小",
                    &mut preset.video_interp_block_size,
                    "mb_size=",
                ),
                1 => (
                    "dialog-interp-search-range",
                    "搜索范围",
                    &mut preset.video_interp_search_range,
                    "search_param=",
                ),
                _ => (
                    "dialog-interp-scd-threshold",
                    "场景变化检测强度",
                    &mut preset.video_interp_scene_change_strength,
                    "scd_threshold=",
                ),
            };
            let response = widgets::text_field(ui, id, value, placeholder, 150.0);
            record_layout("text", label, Some(150.0), &response);
        });
    });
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
    fn layout_matches_3fui_group_order_columns_and_widths() {
        // Designer：目标帧率 → 算法设置（3 列，160 表头 / 150 控件）→ 运动补偿模式 +
        // 可变块大小 → 识别设置（3 列，160 表头 / 150 控件）。
        use super::super::{FilterDialogKind, tests_support};
        let mut preset = PresetV6::default();
        preset.video_interp_target_fps = "60".to_owned();
        let summary = tests_support::summary(&tests_support::trace(
            FilterDialogKind::Interp,
            &mut preset,
            634.0,
        ));
        let expected = vec![
            (
                "switch",
                "插帧总开关 / 勾选才会使用 / 建议考虑 AI 软件，如 SVP、TopazAI".to_owned(),
                None,
            ),
            ("heading", "目标帧率".to_owned(), None),
            ("text", "目标帧率".to_owned(), Some(100)),
            ("heading", "算法设置".to_owned(), None),
            ("header", "插帧模式".to_owned(), None),
            ("header", "运动估计模式".to_owned(), None),
            ("header", "运动估计算法".to_owned(), None),
            ("combo", "插帧模式".to_owned(), Some(150)),
            ("combo", "运动估计模式".to_owned(), Some(150)),
            ("combo", "运动估计算法".to_owned(), Some(150)),
            ("header", "运动补偿模式".to_owned(), None),
            ("combo", "运动补偿模式".to_owned(), Some(150)),
            ("check", "可变块大小的运动补偿 vsbmc=1".to_owned(), None),
            ("heading", "识别设置".to_owned(), None),
            ("header", "块大小 (默认 16)".to_owned(), None),
            ("header", "搜索范围 (默认 32)".to_owned(), None),
            (
                "header",
                "场景变化检测强度 scd=fdiff 默认 10".to_owned(),
                None,
            ),
            ("text", "块大小".to_owned(), Some(150)),
            ("text", "搜索范围".to_owned(), Some(150)),
            ("text", "场景变化检测强度".to_owned(), Some(150)),
        ];
        assert_eq!(summary, expected);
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
