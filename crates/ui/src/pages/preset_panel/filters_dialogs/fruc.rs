//! NV FRUC 弹窗（fruc_vulkan，`视频参数_NV_FRUC_*` 3 字段）。
//!
//! 选项/文案逐字对齐 3FUI `Form_v6_参数面板_插帧_NV_FRUC.Designer.vb`。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;

use super::{filter_preview, hint, master_switch, FilterDialogKind};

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
/// 下拉候选与 3FUI `Items` 逐项一致（首项为空）。
fn editable_option_row(
    ui: &mut egui::Ui,
    label: &'static str,
    param: &'static str,
    value: &mut String,
    options: &'static [&'static str],
) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label).param(param), |ui| {
        widgets::text_field(ui, ("filter-dialog-fruc", label), value, "", 160.0);
        egui::ComboBox::from_id_salt(("filter-dialog-fruc-options", label))
            .selected_text("▾")
            .width(20.0)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                for option in options {
                    if ui.selectable_label(value == option, *option).clicked() {
                        *value = (*option).to_owned();
                    }
                }
            });
    });
}

/// 渲染 NV FRUC 弹窗内容（草稿 preset）。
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
    ui.add_space(4.0);
    ui.add_enabled_ui(enabled, |ui| {
        widgets::param_flat_card(ui, |ui| {
            hint(ui, "要使用此滤镜，必须设定 Vulkan 处理流程");
            widgets::param_group_title(ui, "目标帧率   然后就不要在其他地方设置帧率了");
            editable_option_row(
                ui,
                "目标帧率",
                "fps=",
                &mut preset.video_nv_fruc_target_fps,
                TARGET_FPS_OPTIONS,
            );
            widgets::param_group_title(ui, "质量和速度   越慢质量越好，越快质量越差");
            editable_option_row(
                ui,
                "质量和速度",
                "perf=",
                &mut preset.video_nv_fruc_quality_speed,
                QUALITY_SPEED_OPTIONS,
            );
            widgets::param_group_title(
                ui,
                "网格大小   单位：像素矩形边长。网格越小质量越高，同时越吃显存",
            );
            editable_option_row(
                ui,
                "网格大小",
                "grid=",
                &mut preset.video_nv_fruc_grid_size,
                GRID_SIZE_OPTIONS,
            );
        });
    });
    filter_preview(ui, preset, FilterDialogKind::Fruc);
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
