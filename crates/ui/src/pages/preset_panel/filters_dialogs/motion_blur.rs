//! 动态模糊参数弹窗(tmix)。
//!
//! 对齐 3FUI 6.5.2 `Form_v6_参数面板_动态模糊.Designer.vb`：
//! 总开关 + 4 个参数（连续混合帧数 / 每帧的权重 / 输出缩放系数 / 处理哪些颜色平面）。
//! 总开关只门禁「连续混合帧数」：关闭时清空该字段，其余 3 个参数照原样保存
//! （`功能/预设系统/预设区段_画面帧_v6.vb:101-104`）。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;

use super::{group_block, master_switch, record_layout};

/// 3FUI `MCK_动态模糊总开关.Text`(Designer:264)。
pub(crate) const MASTER_SWITCH_TEXT: &str = "动态模糊总开关 / 勾选才会启用";

/// 3FUI 总开关勾选判定：`视频参数_动态模糊_连续混合帧数 <> ""`
/// （`预设区段_画面帧_v6.vb:233`）。
pub(crate) fn tmix_configured(preset: &PresetV6) -> bool {
    !preset.video_tmix_frames.trim().is_empty()
}

/// 关闭总开关时只清空「连续混合帧数」（`预设区段_画面帧_v6.vb:101`）。
pub(crate) fn set_tmix_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.video_tmix_frames.clear();
    }
}

/// 渲染动态模糊弹窗内容（直接编辑当前预设）。
///
/// 3FUI（`Form_v6_参数面板_动态模糊.Designer.vb`）：总开关 →
/// 连续混合帧数（100×32）→ 每帧的权重（300×32）→ 输出缩放系数（100×32）→
/// 处理哪些颜色平面（100×32）；每个字段为 13 Silver 标题 + 同行说明，位于输入框上方。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = tmix_configured(preset);
    if master_switch(
        ui,
        "dialog-motion-blur-enable",
        MASTER_SWITCH_TEXT,
        &mut enabled,
    ) {
        set_tmix_enabled(preset, enabled);
    }

    group_block(ui, "连续混合帧数", "整数，1~1024，默认 3");
    let response = widgets::text_field(
        ui,
        "filter-dialog-motion-blur-frames",
        &mut preset.video_tmix_frames,
        "frames=",
        100.0, // Designer `MTB_连续混合帧数` 100×32。
    );
    record_layout("text", "连续混合帧数", Some(100.0), &response);

    group_block(
        ui,
        "每帧的权重",
        "用空格分割每帧权重值\nweights 数量可以少于 frames，不够的部分会重复最后一个权重",
    );
    let response = widgets::text_field(
        ui,
        "filter-dialog-motion-blur-weights",
        &mut preset.video_tmix_weights,
        "weights=",
        300.0, // Designer `MTB_每帧的权重` 300×32。
    );
    record_layout("text", "每帧的权重", Some(300.0), &response);

    group_block(ui, "输出缩放系数", "0~32767，默认 0 自动按权重归一化");
    let response = widgets::text_field(
        ui,
        "filter-dialog-motion-blur-scale",
        &mut preset.video_tmix_scale,
        "scale=",
        100.0, // Designer `MTB_输出缩放系数` 100×32。
    );
    record_layout("text", "输出缩放系数", Some(100.0), &response);

    group_block(ui, "处理哪些颜色平面", "0~15，默认 15 处理所有平面");
    let response = widgets::text_field(
        ui,
        "filter-dialog-motion-blur-planes",
        &mut preset.video_tmix_planes,
        "planes=",
        100.0, // Designer `MTB_处理哪些颜色平面` 100×32。
    )
    .on_hover_text(
        "1 = 只处理第 0 平面，常见是 Y / R；\n2 = 只处理第 1 平面，常见是 U / G\n；4 = 只处理第 2 平面，常见是 V / B\n；8 = 只处理第 3 平面，常见是 A\n；15 = 1+2+4+8，处理全部平面",
    );
    record_layout("text", "处理哪些颜色平面", Some(100.0), &response);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn master_switch_text_matches_3fui_designer() {
        assert_eq!(MASTER_SWITCH_TEXT, "动态模糊总开关 / 勾选才会启用");
    }

    #[test]
    fn layout_matches_3fui_control_order_and_widths() {
        // Designer：总开关 → 连续混合帧数 100 → 每帧的权重 300 → 输出缩放系数 100 →
        // 处理哪些颜色平面 100（各字段标题/说明在输入框上方）。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        preset.video_tmix_frames = "3".to_owned();
        let trace = tests_support::trace(FilterDialogKind::MotionBlur, &mut preset, 584.0);
        assert_eq!(
            tests_support::summary(&trace),
            vec![
                ("switch", "动态模糊总开关 / 勾选才会启用".to_owned(), None),
                ("heading", "连续混合帧数".to_owned(), None),
                ("text", "连续混合帧数".to_owned(), Some(100)),
                ("heading", "每帧的权重".to_owned(), None),
                ("text", "每帧的权重".to_owned(), Some(300)),
                ("heading", "输出缩放系数".to_owned(), None),
                ("text", "输出缩放系数".to_owned(), Some(100)),
                ("heading", "处理哪些颜色平面".to_owned(), None),
                ("text", "处理哪些颜色平面".to_owned(), Some(100)),
            ]
        );
    }

    #[test]
    fn disabling_master_switch_clears_only_frames() {
        // `预设区段_画面帧_v6.vb:101-104`：关闭总开关只清空连续混合帧数。
        let mut preset = PresetV6::default();
        assert!(!tmix_configured(&preset));
        preset.video_tmix_frames = "3".to_owned();
        preset.video_tmix_weights = "1 1 1".to_owned();
        preset.video_tmix_scale = "0".to_owned();
        preset.video_tmix_planes = "15".to_owned();
        assert!(tmix_configured(&preset));

        set_tmix_enabled(&mut preset, false);
        assert!(!tmix_configured(&preset));
        assert!(preset.video_tmix_frames.is_empty());
        // 其余 3 个参数不随总开关清空。
        assert_eq!(preset.video_tmix_weights, "1 1 1");
        assert_eq!(preset.video_tmix_scale, "0");
        assert_eq!(preset.video_tmix_planes, "15");
    }

    #[test]
    fn whitespace_frames_counts_as_disabled() {
        let mut preset = PresetV6::default();
        preset.video_tmix_frames = "   ".to_owned();
        assert!(!tmix_configured(&preset));
    }
}
