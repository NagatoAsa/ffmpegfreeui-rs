//! 抽帧参数弹窗（mpdecimate，`视频参数_抽帧_*` 5 字段）。
//!
//! 文案逐字对齐 3FUI `Form_v6_参数面板_抽帧参数.Designer.vb`（B-86）。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;

use super::{filter_preview, hint, master_switch, FilterDialogKind};

const MAX_EXPLANATION: &str = "正数：最多允许连续丢弃的帧数\n负数：两次丢帧之间的最小间隔帧数\n0：不限制，无论之前连续丢了多少帧都可以继续丢";
const KEEP_EXPLANATION: &str = "连续相似帧达到多少才开始丢";
const HI_EXPLANATION: &str = "格式：64 个像素 × 每像素平均差值 ?\n例如：64*10 或 640，写乘法和结果都可以\n表示：如果有任一 8*8 块中的每个像素平均变化了 10 灰度级则不丢帧";
const LO_EXPLANATION: &str =
    "（格式同上）在满足高阈值的前提下\n变化必须超过低阈值且不能超过最大占比才会丢帧";
const FRAC_EXPLANATION: &str = "例如 0.1 表示只有 10% 以下的变化才会丢帧";
const RISK_EXPLANATION: &str = "当你决定要对视频抽帧时，即代表你认为视频的细节不重要，且没有收藏意义。如果不能同时满足这两点，则不应考虑使用。抽帧是在能够正确传达信息的前提下以细节大量损失为代价换取体积大幅降低来极大增加信息传播效率的手段，属于压片战争的邪修流。如果你的存储空间紧张到需要对收藏内容进行抽帧了，此时你应该去扩充空间，而不是损失自己的收藏。";

fn is_enabled(preset: &PresetV6) -> bool {
    [
        &preset.video_mpdecimate_max,
        &preset.video_mpdecimate_keep,
        &preset.video_mpdecimate_hi,
        &preset.video_mpdecimate_lo,
        &preset.video_mpdecimate_frac,
    ]
    .iter()
    .any(|value| !value.trim().is_empty())
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.video_mpdecimate_max.clear();
        preset.video_mpdecimate_keep.clear();
        preset.video_mpdecimate_hi.clear();
        preset.video_mpdecimate_lo.clear();
        preset.video_mpdecimate_frac.clear();
    }
}

fn labeled_text(
    ui: &mut egui::Ui,
    label: &'static str,
    id: &'static str,
    value: &mut String,
    placeholder: &'static str,
) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label), |ui| {
        widgets::text_field(
            ui,
            ("filter-dialog-frame-extract", id),
            value,
            placeholder,
            160.0,
        );
    });
}

/// 渲染抽帧参数弹窗内容（草稿 preset）。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-frame-extract-enable",
        "抽帧总开关 / 勾选才会使用",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_space(4.0);
    ui.add_enabled_ui(enabled, |ui| {
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "如何决定是否需要抽帧   三思而后行");
            hint(ui, RISK_EXPLANATION);
        });
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "帧丢弃判定");
            labeled_text(
                ui,
                "连续丢帧数量    默认：0",
                "max",
                &mut preset.video_mpdecimate_max,
                "max",
            );
            hint(ui, MAX_EXPLANATION);
            labeled_text(
                ui,
                "连续相似要求    默认：0",
                "keep",
                &mut preset.video_mpdecimate_keep,
                "keep",
            );
            hint(ui, KEEP_EXPLANATION);
            labeled_text(
                ui,
                "高阈值，所有 8*8=64 的像素块差异最大值",
                "hi",
                &mut preset.video_mpdecimate_hi,
                "hi",
            );
            hint(ui, HI_EXPLANATION);
            labeled_text(
                ui,
                "低阈值，所有 8*8=64 的像素块差异最小值",
                "lo",
                &mut preset.video_mpdecimate_lo,
                "lo",
            );
            hint(ui, LO_EXPLANATION);
            labeled_text(
                ui,
                "允许超过低阈值的最大占比（1=整张图）",
                "frac",
                &mut preset.video_mpdecimate_frac,
                "frac",
            );
            hint(ui, FRAC_EXPLANATION);
        });
    });
    filter_preview(ui, preset, FilterDialogKind::FrameExtract);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn explanatory_texts_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_抽帧参数.Designer.vb:156,170,226,240,268,295,309,322,351,364,405,418,459,472`。
        assert_eq!(FRAC_EXPLANATION, "例如 0.1 表示只有 10% 以下的变化才会丢帧");
        assert_eq!(KEEP_EXPLANATION, "连续相似帧达到多少才开始丢");
        assert!(MAX_EXPLANATION.starts_with("正数：最多允许连续丢弃的帧数"));
        assert!(MAX_EXPLANATION.contains("0：不限制，无论之前连续丢了多少帧都可以继续丢"));
        assert!(HI_EXPLANATION.contains("64 个像素 × 每像素平均差值 ?"));
        assert!(LO_EXPLANATION.contains("变化必须超过低阈值且不能超过最大占比才会丢帧"));
        assert!(RISK_EXPLANATION.starts_with("当你决定要对视频抽帧时"));
        assert!(RISK_EXPLANATION.ends_with("而不是损失自己的收藏。"));
    }

    #[test]
    fn enable_roundtrip_clears_mpdecimate_fields() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        preset.video_mpdecimate_max = "16".to_owned();
        assert!(is_enabled(&preset));
        set_enabled(&mut preset, false);
        assert!(!is_enabled(&preset));
        assert!(preset.video_mpdecimate_max.is_empty());
    }
}
