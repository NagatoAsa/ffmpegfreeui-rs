//! 动态模糊参数弹窗（tmix）。
//!
//! 对齐 3FUI 6.5.2 `Form_v6_参数面板_动态模糊.Designer.vb`：
//! 总开关 + 4 个参数（连续混合帧数 / 每帧的权重 / 输出缩放系数 / 处理哪些颜色平面）。
//! 总开关只门禁「连续混合帧数」：关闭时清空该字段，其余 3 个参数照原样保存
//! （`功能/预设系统/预设区段_画面帧_v6.vb:101-104`）。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;
use crate::widgets::RowLabel;

use super::{hint, master_switch, text_row};

/// 3FUI `MCK_动态模糊总开关.Text`（Designer:264）。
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
    ui.add_space(4.0);

    text_row(
        ui,
        "连续混合帧数",
        "frames=",
        &mut preset.video_tmix_frames,
        "frames=",
    );
    hint(ui, "整数，1~1024，默认 3");

    text_row(
        ui,
        "每帧的权重",
        "weights=",
        &mut preset.video_tmix_weights,
        "weights=",
    );
    hint(
        ui,
        "用空格分割每帧权重值\nweights 数量可以少于 frames，不够的部分会重复最后一个权重",
    );

    text_row(
        ui,
        "输出缩放系数",
        "scale=",
        &mut preset.video_tmix_scale,
        "scale=",
    );
    hint(ui, "0~32767，默认 0 自动按权重归一化");

    widgets::labeled_row(
        ui,
        RowLabel::new("处理哪些颜色平面").tooltip(
            "1 = 只处理第 0 平面，常见是 Y / R；\n2 = 只处理第 1 平面，常见是 U / G\n；4 = 只处理第 2 平面，常见是 V / B\n；8 = 只处理第 3 平面，常见是 A\n；15 = 1+2+4+8，处理全部平面",
        ),
        |ui| {
            widgets::text_field(
                ui,
                ("filter-dialog", "planes"),
                &mut preset.video_tmix_planes,
                "planes=",
                220.0,
            );
        },
    );
    hint(ui, "0~15，默认 15 处理所有平面");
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
