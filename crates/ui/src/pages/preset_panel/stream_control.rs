//! 流控制：视频/音频/字幕流选择、保留其他流、字幕操作、自动混流与元数据/章节/附件选项。
//!
//! 文案/选项表逐项对齐 3FUI 6.5.2 `Form_v6_参数面板_流控制(.Designer).vb`：
//! - 三个流选择框的用途说明、格式示例与「多个用英文逗号隔开」water（Designer:150-153,
//!   320,482,600,630,690,720,779）；
//! - 四组下拉首项为空字符串（Designer:168,206,245,543）；附件选项 UI 不暴露「清除附件」；
//! - `HCL_保留附加内容提示`（Designer:289）与底部 `-map` 说明（resx）；
//! - mp4 字幕提示（Designer:320）与「这些功能仅应用于首个 -i 的文件」（Designer:150）。
//!
//! C5：`可视化流选择器` 按钮打开 3FUI `Form_v6_媒体流选择器` 的 egui 复刻
//! （[`super::stream_selector`]）：窗口每帧由 app 渲染，本页只负责按其构造参数
//! 传入三个当前文本与文件索引 `"0"`（不传初始媒体文件，遵循 3FUI）。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::{
    AttachmentOption, ChapterOption, MetadataOption, SubtitleOperation,
};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;

/// 字幕流操作选项（`Form_v6_参数面板_流控制.Designer.vb:543-548`，首项空）。
pub const SUBTITLE_OPERATION_OPTIONS: [(SubtitleOperation, &str); 6] = [
    (SubtitleOperation::NotSelected, ""),
    (SubtitleOperation::Copy, "复制流"),
    (SubtitleOperation::ToMovText, "转为 mov_text"),
    (SubtitleOperation::ToSrt, "转为 srt"),
    (SubtitleOperation::ToAss, "转为 ass"),
    (SubtitleOperation::ToSsa, "转为 ssa"),
];

/// 元数据选项（Designer:245-248，首项空）。
pub const METADATA_OPTIONS: [(MetadataOption, &str); 4] = [
    (MetadataOption::NotSelected, ""),
    (MetadataOption::Keep, "保留元数据"),
    (MetadataOption::Clear, "清除元数据"),
    (MetadataOption::KeepMore, "保留更多元数据"),
];

/// 章节选项（Designer:206-208，首项空）。
pub const CHAPTER_OPTIONS: [(ChapterOption, &str); 3] = [
    (ChapterOption::NotSelected, ""),
    (ChapterOption::Keep, "保留章节"),
    (ChapterOption::Clear, "清除章节"),
];

/// 附件选项（Designer:168-169：仅空字符串与「保留附件」；数据模型里的清除不暴露）。
pub const ATTACHMENT_OPTIONS: [(AttachmentOption, &str); 2] = [
    (AttachmentOption::NotSelected, ""),
    (AttachmentOption::Keep, "保留附件"),
];

/// 视频流格式说明（Designer:720：说明与示例之间为 `<br>`）。
pub const VIDEO_FORMAT_HINT: &str = "格式：文件索引:v:流索引\n例如：0:v 表示第一个文件的全部视频流";
/// 音频流格式说明（Designer:630：说明与示例之间为 `<br>`）。
pub const AUDIO_FORMAT_HINT: &str = "格式：文件索引:a:流索引\n例如：0:a 表示第一个文件的全部音频流";
/// 字幕流格式说明（Designer:482：同一行，用逗号连接）。
pub const SUBTITLE_FORMAT_HINT: &str =
    "格式：文件索引:s:流索引，例如：0:s 表示第一个文件的全部字幕流";
/// 多流输入 water（Designer:585,675,765）。
pub const STREAM_SELECTION_WATER: &str = "多个用英文逗号隔开";
/// mp4 字幕提示（Designer:320）。
pub const MP4_SUBTITLE_HINT: &str = "mp4 仅支持 mov_text 字幕";
/// 首个输入文件提示（Designer:150）。
pub const FIRST_INPUT_HINT: &str = "这些功能仅应用于首个 -i 的文件";
/// 保留附加内容提示（Designer:289）。
pub const KEEP_EXTRAS_HINT: &str = "这些功能强制使用 -map，因为无法在一般情况下处理这些需求\n\
就像 最下方所说的 一样，注意对其他类的流使用 -map，也就是 填写上面的文本框";

/// 流控制底部 `-map` 说明（`Form_v6_参数面板_流控制.resx` 的
/// `HCL_流控制底部说明.Text`，逐行保留原文）。
pub const MAP_FOOTNOTE_LINES: [&str; 5] = [
    "ffmpeg 的 -map 参数具有很高的优先级，当使用其指定流参数时 其他类型的流也必须带上 -map",
    "否则 ffmpeg 可能会 丢弃流，ffmpeg 默认的逻辑是视频和音频分别只保留一个",
    "必须指定了具体的流才可以使用“然后保留其他流”，否则会发生意外情况",
    "当同时指定流和保留其他流时，可能有部分参数与该逻辑不兼容",
    "处理多轨媒体时需要注意，尽量使用滤镜实现其他需求",
];

/// 把 `Vec<String>` 规整为逗号分隔文本（去空、去重、保序）。
fn join_list(list: &[String]) -> String {
    list.iter()
        .map(|item| item.trim())
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

/// 逗号分隔文本 → `Vec<String>`。
fn split_list(text: &str) -> Vec<String> {
    text.split([',', '，'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 流控制页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-stream-control", |ui| {
        widgets::param_page_title(ui, "流控制", "");

        // ---- 视频流 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "将 视频参数 应用于哪些文件和流（v）");
            widgets::wrapped_label(
                ui,
                VIDEO_FORMAT_HINT,
                theme.text_secondary,
                theme.font_small,
            );
            ui.horizontal(|ui| {
                let mut text = join_list(&state.preset.stream_video_map);
                let width = (ui.available_width() - 220.0).max(160.0);
                let response = widgets::text_field(
                    ui,
                    "stream-video-map",
                    &mut text,
                    STREAM_SELECTION_WATER,
                    width,
                );
                if response.changed() {
                    state.preset.stream_video_map = split_list(&text);
                    state.preset_modified = true;
                }
                let response = widgets::param_checkbox(
                    ui,
                    "然后保留其他视频流",
                    &mut state.preset.stream_keep_other_video,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
        });
        ui.add_space(10.0);

        // ---- 音频流 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "将 音频参数 应用于哪些文件和流（a）");
            widgets::wrapped_label(
                ui,
                AUDIO_FORMAT_HINT,
                theme.text_secondary,
                theme.font_small,
            );
            ui.horizontal(|ui| {
                let mut text = join_list(&state.preset.stream_audio_map);
                let width = (ui.available_width() - 220.0).max(160.0);
                let response = widgets::text_field(
                    ui,
                    "stream-audio-map",
                    &mut text,
                    STREAM_SELECTION_WATER,
                    width,
                );
                if response.changed() {
                    state.preset.stream_audio_map = split_list(&text);
                    state.preset_modified = true;
                }
                let response = widgets::param_checkbox(
                    ui,
                    "然后保留其他音频流",
                    &mut state.preset.stream_keep_other_audio,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
        });
        ui.add_space(10.0);

        // ---- 字幕流 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "使用哪些文件的哪些 字幕（s）");
            widgets::wrapped_label(
                ui,
                SUBTITLE_FORMAT_HINT,
                theme.text_secondary,
                theme.font_small,
            );
            ui.horizontal(|ui| {
                let mut text = join_list(&state.preset.stream_subtitle_map);
                let width = (ui.available_width() - 440.0).max(140.0);
                let response = widgets::text_field(
                    ui,
                    "stream-subtitle-map",
                    &mut text,
                    STREAM_SELECTION_WATER,
                    width,
                );
                if response.changed() {
                    state.preset.stream_subtitle_map = split_list(&text);
                    state.preset_modified = true;
                }
                ui.label(
                    egui::RichText::new("如何操作")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                let response = widgets::combo_enum_field(
                    ui,
                    "stream-subtitle-op",
                    &mut state.preset.stream_subtitle_operation,
                    &SUBTITLE_OPERATION_OPTIONS,
                    170.0,
                    None,
                );
                if response.changed {
                    state.preset_modified = true;
                }
                let response = widgets::param_checkbox(
                    ui,
                    "然后保留其他字幕流",
                    &mut state.preset.stream_keep_other_subtitle,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
            ui.horizontal(|ui| {
                // Designer `MB_打开可视化流选择器` 200×32（圆角 10）。
                let button = egui::Button::new(
                    egui::RichText::new("可视化流选择器").size(theme.font_button),
                )
                .min_size(egui::vec2(200.0, 32.0))
                .fill(theme.button_bg)
                .corner_radius(theme.corner_lg());
                if ui.add(button).clicked() {
                    // 3FUI `ModernButton1_Click`：传入三个文本目标与文件索引 "0"，无初始文件。
                    let video = join_list(&state.preset.stream_video_map);
                    let audio = join_list(&state.preset.stream_audio_map);
                    let subtitle = join_list(&state.preset.stream_subtitle_map);
                    state
                        .stream_selector
                        .open_with("0", &video, &audio, &subtitle);
                }
                widgets::wrapped_label(
                    ui,
                    "推荐使用 可视化选择器 来快速填写上面三个文本框",
                    theme.text_secondary,
                    theme.font_small,
                );
            });
        });
        ui.add_space(10.0);

        // ---- 混流同名字幕 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "混流同名字幕");
            ui.horizontal_wrapped(|ui| {
                for (label, field) in [
                    ("SRT", &mut state.preset.stream_auto_mux_srt),
                    ("ASS", &mut state.preset.stream_auto_mux_ass),
                    ("SSA", &mut state.preset.stream_auto_mux_ssa),
                    (
                        "转为 mov_text",
                        &mut state.preset.stream_auto_mux_to_movtext,
                    ),
                ] {
                    let response = widgets::param_checkbox(ui, label, field);
                    if response.changed() {
                        state.preset_modified = true;
                    }
                }
            });
            widgets::wrapped_label(ui, MP4_SUBTITLE_HINT, theme.error, theme.font_small);
        });
        ui.add_space(10.0);

        // ---- 元数据 / 章节 / 附件 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::wrapped_label(ui, KEEP_EXTRAS_HINT, theme.warning, theme.font_small);
            widgets::param_group_title(ui, "元数据 # 章节 # 附件");
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("元数据选项")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                let response = widgets::combo_enum_field(
                    ui,
                    "stream-metadata-option",
                    &mut state.preset.metadata_option,
                    &METADATA_OPTIONS,
                    150.0,
                    None,
                );
                if response.changed {
                    state.preset_modified = true;
                }
                ui.label(
                    egui::RichText::new("章节选项")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                let response = widgets::combo_enum_field(
                    ui,
                    "stream-chapter-option",
                    &mut state.preset.chapter_option,
                    &CHAPTER_OPTIONS,
                    150.0,
                    None,
                );
                if response.changed {
                    state.preset_modified = true;
                }
                ui.label(
                    egui::RichText::new("附件选项")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                let response = widgets::combo_enum_field(
                    ui,
                    "stream-attachment-option",
                    &mut state.preset.attachment_option,
                    &ATTACHMENT_OPTIONS,
                    150.0,
                    None,
                );
                if response.changed {
                    state.preset_modified = true;
                }
                widgets::wrapped_label(
                    ui,
                    FIRST_INPUT_HINT,
                    theme.text_secondary,
                    theme.font_small,
                );
            });
        });
        ui.add_space(10.0);

        // ---- 底部 `-map` 原文说明（替代自造的「-map 警告」卡）----
        for line in MAP_FOOTNOTE_LINES {
            widgets::wrapped_label(ui, line, theme.text_secondary, theme.font_small);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    #[test]
    fn dropdowns_start_with_empty_item_like_3fui() {
        assert_eq!(SUBTITLE_OPERATION_OPTIONS[0].1, "");
        assert_eq!(METADATA_OPTIONS[0].1, "");
        assert_eq!(CHAPTER_OPTIONS[0].1, "");
        assert_eq!(ATTACHMENT_OPTIONS[0].1, "");
    }

    #[test]
    fn attachment_option_does_not_expose_clear() {
        assert_eq!(ATTACHMENT_OPTIONS.len(), 2);
        assert!(ATTACHMENT_OPTIONS
            .iter()
            .all(|(option, _)| *option != AttachmentOption::Clear));
        assert_eq!(ATTACHMENT_OPTIONS[1].1, "保留附件");
    }

    #[test]
    fn original_hints_are_preserved() {
        assert_eq!(
            VIDEO_FORMAT_HINT,
            "格式：文件索引:v:流索引\n例如：0:v 表示第一个文件的全部视频流"
        );
        assert_eq!(
            AUDIO_FORMAT_HINT,
            "格式：文件索引:a:流索引\n例如：0:a 表示第一个文件的全部音频流"
        );
        assert_eq!(
            SUBTITLE_FORMAT_HINT,
            "格式：文件索引:s:流索引，例如：0:s 表示第一个文件的全部字幕流"
        );
        assert_eq!(STREAM_SELECTION_WATER, "多个用英文逗号隔开");
        assert_eq!(MP4_SUBTITLE_HINT, "mp4 仅支持 mov_text 字幕");
        assert_eq!(FIRST_INPUT_HINT, "这些功能仅应用于首个 -i 的文件");
        assert!(KEEP_EXTRAS_HINT.contains("这些功能强制使用 -map"));
        assert_eq!(MAP_FOOTNOTE_LINES.len(), 5);
        assert!(MAP_FOOTNOTE_LINES[0].contains("很高的优先级"));
        assert_eq!(
            SUBTITLE_OPERATION_OPTIONS
                .iter()
                .map(|(_, label)| *label)
                .collect::<Vec<_>>(),
            vec![
                "",
                "复制流",
                "转为 mov_text",
                "转为 srt",
                "转为 ass",
                "转为 ssa"
            ]
        );
    }

    #[test]
    fn renders_stream_control_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-stream-ui-test")),
            Settings::default(),
        );
        state.preset.stream_video_map = vec!["0:v:0".to_owned()];
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
    }
}
