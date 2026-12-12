//! 抽帧参数弹窗（mpdecimate，`视频参数_抽帧_*` 5 字段）。
//!
//! 文案逐字对齐 3FUI `Form_v6_参数面板_抽帧参数.Designer.vb`。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::widgets;

use super::{group_block, hint, master_switch, record_layout};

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

/// 3FUI `MCB_高阈值.Items`（Designer 代码里 `Items.Add`，可编辑下拉）。
const HI_OPTIONS: &[&str] = &["64*8", "64*10", "64*12"];
/// 3FUI `MCB_低阈值.Items`（可编辑下拉）。
const LO_OPTIONS: &[&str] = &["64*4", "64*6", "64*8", "64*10"];

/// 3FUI 高/低阈值可编辑下拉（150×32，`WaterText` = `hi`/`lo`）。
fn threshold_combo(
    ui: &mut egui::Ui,
    id: &'static str,
    label: &str,
    note: &str,
    value: &mut String,
    options: &[&str],
    water: &str,
) {
    group_block(ui, label, note);
    let options: Vec<String> = options.iter().map(|option| (*option).to_owned()).collect();
    let response = widgets::editable_combo(ui, id, value, &options, 150.0, water).response;
    record_layout("combo", label, Some(150.0), &response);
}

/// 3FUI 文本输入（标签/说明在上方，输入框固定 Designer 宽度）。
fn text_input(
    ui: &mut egui::Ui,
    id: &'static str,
    label: &str,
    note: &str,
    value: &mut String,
    placeholder: &'static str,
    width: f32,
) {
    group_block(ui, label, note);
    let response = widgets::text_field(ui, id, value, placeholder, width);
    record_layout("text", label, Some(width), &response);
}

/// 渲染抽帧参数弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_抽帧参数.Designer.vb`）为左右两列（各 472 宽）：
/// - 左列：连续丢帧数量（100×32）→ 连续相似要求（100×32）→ 如何决定是否需要抽帧（风险说明）；
/// - 右列：帧丢弃判定 → 高阈值（可编辑下拉 150×32）→ 低阈值（150×32）→
///   允许超过低阈值的最大占比（100×32）。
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
    ui.add_enabled_ui(enabled, |ui| {
        ui.columns(2, |columns| {
            {
                let ui = &mut columns[0];
                text_input(
                    ui,
                    "dialog-frame-extract-max",
                    "连续丢帧数量    默认：0",
                    MAX_EXPLANATION,
                    &mut preset.video_mpdecimate_max,
                    "max",
                    100.0, // Designer `MTB_连续丢帧数量` 100×32。
                );
                text_input(
                    ui,
                    "dialog-frame-extract-keep",
                    "连续相似要求    默认：0",
                    KEEP_EXPLANATION,
                    &mut preset.video_mpdecimate_keep,
                    "keep",
                    100.0, // Designer `MTB_连续相似要求` 100×32。
                );
                group_block(ui, "如何决定是否需要抽帧", "三思而后行");
                hint(ui, RISK_EXPLANATION);
            }
            {
                let ui = &mut columns[1];
                group_block(ui, "帧丢弃判定", "");
                threshold_combo(
                    ui,
                    "dialog-frame-extract-hi",
                    "高阈值，所有 8*8=64 的像素块差异最大值",
                    HI_EXPLANATION,
                    &mut preset.video_mpdecimate_hi,
                    HI_OPTIONS,
                    "hi",
                );
                threshold_combo(
                    ui,
                    "dialog-frame-extract-lo",
                    "低阈值，所有 8*8=64 的像素块差异最小值",
                    LO_EXPLANATION,
                    &mut preset.video_mpdecimate_lo,
                    LO_OPTIONS,
                    "lo",
                );
                text_input(
                    ui,
                    "dialog-frame-extract-frac",
                    "允许超过低阈值的最大占比（1=整张图）",
                    FRAC_EXPLANATION,
                    &mut preset.video_mpdecimate_frac,
                    "frac",
                    100.0, // Designer `MTB_最大变化占比` 100×32。
                );
            }
        });
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn layout_matches_3fui_two_columns_and_widths() {
        // Designer：左列（连续丢帧数量/连续相似要求/风险说明）在左，右列（帧丢弃判定 3 项）在右；
        // 输入框 100×32，高/低阈值可编辑下拉 150×32。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        preset.video_mpdecimate_max = "16".to_owned();
        let summary = tests_support::summary(&tests_support::trace(
            FilterDialogKind::FrameExtract,
            &mut preset,
            984.0,
        ));
        let expected = vec![
            ("switch", "抽帧总开关 / 勾选才会使用".to_owned(), None),
            ("heading", "连续丢帧数量    默认：0".to_owned(), None),
            ("text", "连续丢帧数量    默认：0".to_owned(), Some(100)),
            ("heading", "连续相似要求    默认：0".to_owned(), None),
            ("text", "连续相似要求    默认：0".to_owned(), Some(100)),
            ("heading", "如何决定是否需要抽帧".to_owned(), None),
            ("heading", "帧丢弃判定".to_owned(), None),
            (
                "heading",
                "高阈值，所有 8*8=64 的像素块差异最大值".to_owned(),
                None,
            ),
            (
                "combo",
                "高阈值，所有 8*8=64 的像素块差异最大值".to_owned(),
                Some(150),
            ),
            (
                "heading",
                "低阈值，所有 8*8=64 的像素块差异最小值".to_owned(),
                None,
            ),
            (
                "combo",
                "低阈值，所有 8*8=64 的像素块差异最小值".to_owned(),
                Some(150),
            ),
            (
                "heading",
                "允许超过低阈值的最大占比（1=整张图）".to_owned(),
                None,
            ),
            (
                "text",
                "允许超过低阈值的最大占比（1=整张图）".to_owned(),
                Some(100),
            ),
        ];
        assert_eq!(summary, expected);
    }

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
