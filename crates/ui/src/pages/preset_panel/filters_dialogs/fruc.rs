//! NV FRUC 弹窗（fruc_vulkan，`视频参数_NV_FRUC_*` 3 字段）。
//!
//! 选项/文案逐字对齐 3FUI `Form_v6_参数面板_插帧_NV_FRUC.Designer.vb`。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;

use super::{group_block, hint, master_switch, record_layout};

/// 3FUI `MCB_目标帧率.Items`（首项为空，可编辑）。
const TARGET_FPS_OPTIONS: &[&str] = &["", "source_fps*2", "48", "60", "120"];
/// 3FUI `MCB_质量和速度.Items`（首项为空）。
const QUALITY_SPEED_OPTIONS: &[&str] = &["", "slow", "medium", "fast"];
/// 3FUI `MCB_网格大小.Items`（首项为空）。
const GRID_SIZE_OPTIONS: &[&str] = &["", "auto", "1", "2", "4", "8"];

fn is_enabled(preset: &PresetV6) -> bool {
    !preset.video_nv_fruc_target_fps.trim().is_empty()
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.video_nv_fruc_target_fps.clear();
        preset.video_nv_fruc_quality_speed.clear();
        preset.video_nv_fruc_grid_size.clear();
    }
}

/// 可编辑下拉：文本输入保留 3FUI `ModernComboBox.Text` 的自由输入语义，
/// 下拉候选与 3FUI `Items` 逐项一致（首项为空）；`water` 对应 Designer `WaterText`。
fn editable_option(
    ui: &mut egui::Ui,
    id: &'static str,
    value: &mut String,
    options: &'static [&'static str],
    water: &'static str,
) -> egui::Response {
    let options: Vec<String> = options.iter().map(|option| (*option).to_owned()).collect();
    widgets::editable_combo(ui, id, value, &options, 150.0, water).response
}

/// 渲染 NV FRUC 弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_插帧_NV_FRUC.Designer.vb`）：总开关 →
/// 目标帧率（150×32）→ 质量和速度（150×32）→ 网格大小（150×32）；
/// 「要使用此滤镜，必须设定 Vulkan 处理流程」为 `Dock=Bottom` 提示，位于内容末尾。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-fruc-enable",
        "插帧总开关 / 勾选才会使用 / 至少需要 RTX30 显卡",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        group_block(ui, "目标帧率", crate::components::notice::FRAME_RATE_HINT);
        let response = editable_option(
            ui,
            "dialog-fruc-target-fps",
            &mut preset.video_nv_fruc_target_fps,
            TARGET_FPS_OPTIONS,
            "fps=",
        );
        record_layout("combo", "目标帧率", Some(150.0), &response);

        group_block(ui, "质量和速度", "越慢质量越好，越快质量越差");
        let response = widgets::combo_field(
            ui,
            "dialog-fruc-quality-speed",
            &mut preset.video_nv_fruc_quality_speed,
            QUALITY_SPEED_OPTIONS,
            150.0, // Designer `MCB_质量和速度` 150×32。
            None,
        )
        .response;
        record_layout("combo", "质量和速度", Some(150.0), &response);

        group_block(
            ui,
            "网格大小",
            "单位：像素矩形边长。网格越小质量越高，同时越吃显存",
        );
        let response = widgets::combo_field(
            ui,
            "dialog-fruc-grid-size",
            &mut preset.video_nv_fruc_grid_size,
            GRID_SIZE_OPTIONS,
            150.0, // Designer `MCB_网格大小` 150×32。
            None,
        )
        .response;
        record_layout("combo", "网格大小", Some(150.0), &response);

        hint(ui, "要使用此滤镜，必须设定 Vulkan 处理流程");
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn option_lists_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_插帧_NV_FRUC.Designer.vb:114-119,184-187,244-248`。
        assert_eq!(TARGET_FPS_OPTIONS, &["", "source_fps*2", "48", "60", "120"]);
        assert_eq!(QUALITY_SPEED_OPTIONS, &["", "slow", "medium", "fast"]);
        assert_eq!(GRID_SIZE_OPTIONS, &["", "auto", "1", "2", "4", "8"]);
    }

    #[test]
    fn layout_matches_3fui_control_order_and_widths() {
        // Designer：总开关 → 目标帧率 150 → 质量和速度 150 → 网格大小 150；
        // Vulkan 流程提示为 Dock=Bottom，渲染在末尾。
        use super::super::{FilterDialogKind, tests_support};
        let mut preset = PresetV6::default();
        preset.video_nv_fruc_target_fps = "60".to_owned();
        let trace = tests_support::trace(FilterDialogKind::Fruc, &mut preset, 584.0);
        assert_eq!(
            tests_support::summary(&trace),
            vec![
                (
                    "switch",
                    "插帧总开关 / 勾选才会使用 / 至少需要 RTX30 显卡".to_owned(),
                    None
                ),
                ("heading", "目标帧率".to_owned(), None),
                ("combo", "目标帧率".to_owned(), Some(150)),
                ("heading", "质量和速度".to_owned(), None),
                ("combo", "质量和速度".to_owned(), Some(150)),
                ("heading", "网格大小".to_owned(), None),
                ("combo", "网格大小".to_owned(), Some(150)),
            ]
        );
    }

    #[test]
    fn enable_roundtrip_clears_fruc_fields() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        preset.video_nv_fruc_target_fps = "120".to_owned();
        preset.video_nv_fruc_grid_size = "4".to_owned();
        assert!(is_enabled(&preset));
        set_enabled(&mut preset, false);
        assert!(!is_enabled(&preset));
        assert!(preset.video_nv_fruc_grid_size.is_empty());
    }
}
