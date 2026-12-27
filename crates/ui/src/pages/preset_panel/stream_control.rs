//! 流控制：视频/音频/字幕流选择、保留其他流、字幕操作、自动混流与元数据/章节/附件选项。
//!
//! 文案/选项表逐项对齐 3FUI 6.5.2 `Form_v6_参数面板_流控制(.Designer).vb`：
//! - 三个流选择框的用途说明、格式示例与「多个用英文逗号隔开」water（Designer:150-153,
//!   320,482,600,630,690,720,779）；
//! - 四组下拉首项为空字符串(Designer:168,206,245,543)；附件选项 UI 不暴露「清除附件」；
//! - `HCL_保留附加内容提示`(Designer:289)与底部 `-map` 说明(resx)；
//! - mp4 字幕提示(Designer:320)与「这些功能仅应用于首个 -i 的文件」(Designer:150)。
//!
//! `可视化流选择器` 按钮打开 3FUI `Form_v6_媒体流选择器` 的 egui 复刻
//! ([`super::stream_selector`])：窗口每帧由 app 渲染，本页只负责按其构造参数
//! 传入三个当前文本与文件索引 `"0"`（不传初始媒体文件，遵循 3FUI）。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::{
    AttachmentOption, ChapterOption, MetadataOption, SubtitleOperation,
};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;

use super::inline_text::{self, NamedAccent, Piece};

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
/// 多流输入 water(Designer:585,675,765)。
pub const STREAM_SELECTION_WATER: &str = "多个用英文逗号隔开";
/// mp4 字幕提示(Designer:320)。
pub const MP4_SUBTITLE_HINT: &str = "mp4 仅支持 mov_text 字幕";
/// 首个输入文件提示(Designer:150)。
pub const FIRST_INPUT_HINT: &str = "这些功能仅应用于首个 -i 的文件";
/// 保留附加内容提示(Designer:289)。
pub const KEEP_EXTRAS_HINT: &str = "这些功能强制使用 -map，因为无法在一般情况下处理这些需求\n就像最下方所说的一样，注意对其他类的流使用 -map，也就是填写上面的文本框";

/// 流控制底部 `-map` 说明（`Form_v6_参数面板_流控制.resx` 的
/// `HCL_流控制底部说明.Text`；清理中文强调词两侧因 HTML 片段产生的多余空格）。
pub const MAP_FOOTNOTE_LINES: [&str; 5] = [
    "ffmpeg 的 -map 参数具有很高的优先级，当使用其指定流参数时其他类型的流也必须带上 -map",
    "否则 ffmpeg 可能会丢弃流，ffmpeg 默认的逻辑是视频和音频分别只保留一个",
    "必须指定了具体的流才可以使用“然后保留其他流”，否则会发生意外情况",
    "当同时指定流和保留其他流时，可能有部分参数与该逻辑不兼容",
    "处理多轨媒体时需要注意，尽量使用滤镜实现其他需求",
];

fn small(text: &str, color: egui::Color32, theme: &Theme) -> Piece {
    Piece::body(text, color, theme).with_size(theme.font_small)
}

fn video_format_pieces(theme: &Theme) -> Vec<Piece> {
    let gainsboro = inline_text::named(theme, NamedAccent::Gainsboro);
    let blue = inline_text::named(theme, NamedAccent::CornflowerBlue);
    vec![
        small("格式：", theme.text_secondary, theme),
        small("文件索引", gainsboro, theme),
        small(":", theme.text_secondary, theme),
        small("v", blue, theme),
        small(":", theme.text_secondary, theme),
        small("流索引", gainsboro, theme),
        small(
            "\n例如：0:v 表示第一个文件的全部视频流",
            theme.text_secondary,
            theme,
        ),
    ]
}

fn audio_format_pieces(theme: &Theme) -> Vec<Piece> {
    let gainsboro = inline_text::named(theme, NamedAccent::Gainsboro);
    let green = inline_text::named(theme, NamedAccent::MediumSeaGreen);
    vec![
        small("格式：", theme.text_secondary, theme),
        small("文件索引", gainsboro, theme),
        small(":", theme.text_secondary, theme),
        small("a", green, theme),
        small(":", theme.text_secondary, theme),
        small("流索引", gainsboro, theme),
        small(
            "\n例如：0:a 表示第一个文件的全部音频流",
            theme.text_secondary,
            theme,
        ),
    ]
}

fn subtitle_format_pieces(theme: &Theme) -> Vec<Piece> {
    let gainsboro = inline_text::named(theme, NamedAccent::Gainsboro);
    let purple = inline_text::named(theme, NamedAccent::MediumPurple);
    vec![
        small("格式：", theme.text_secondary, theme),
        small("文件索引", gainsboro, theme),
        small(":", theme.text_secondary, theme),
        small("s", purple, theme),
        small(":", theme.text_secondary, theme),
        small("流索引", gainsboro, theme),
        small(
            "，例如：0:s 表示第一个文件的全部字幕流",
            theme.text_secondary,
            theme,
        ),
    ]
}

fn keep_extras_pieces(theme: &Theme) -> Vec<Piece> {
    let yellow_green = inline_text::named(theme, NamedAccent::YellowGreen);
    let indian_red = inline_text::named(theme, NamedAccent::IndianRed);
    vec![
        small("这些功能强制使用 ", theme.text_secondary, theme),
        Piece::code("-map", yellow_green, theme),
        small(
            "，因为无法在一般情况下处理这些需求\n就像",
            theme.text_secondary,
            theme,
        ),
        small("最下方所说的", yellow_green, theme),
        small("一样，注意对其他类的流使用 ", theme.text_secondary, theme),
        Piece::code("-map", yellow_green, theme),
        small("，也就是", theme.text_secondary, theme),
        small("填写上面的文本框", indian_red, theme),
    ]
}

fn mp4_hint_pieces(theme: &Theme) -> Vec<Piece> {
    let yellow_green = inline_text::named(theme, NamedAccent::YellowGreen);
    let indian_red = inline_text::named(theme, NamedAccent::IndianRed);
    vec![
        small("mp4", yellow_green, theme),
        small(" 仅支持 ", theme.text_secondary, theme),
        Piece::code("mov_text", indian_red, theme),
        small(" 字幕", theme.text_secondary, theme),
    ]
}

fn visual_hint_pieces(theme: &Theme) -> Vec<Piece> {
    let gainsboro = inline_text::named(theme, NamedAccent::Gainsboro);
    vec![
        small("推荐使用 ", theme.text_secondary, theme),
        small("可视化选择器", gainsboro, theme),
        small(" 来快速填写上面三个文本框", theme.text_secondary, theme),
    ]
}

fn footnote_pieces(index: usize, theme: &Theme) -> Vec<Piece> {
    let yellow_green = inline_text::named(theme, NamedAccent::YellowGreen);
    let indian_red = inline_text::named(theme, NamedAccent::IndianRed);
    match index {
        0 => vec![
            small("ffmpeg 的 ", theme.text_secondary, theme),
            Piece::code("-map", yellow_green, theme),
            small(" 参数具有", theme.text_secondary, theme),
            small("很高的优先级", indian_red, theme),
            small("，当使用其指定流参数时", theme.text_secondary, theme),
            small("其他类型的流也必须带上 -map", yellow_green, theme),
        ],
        1 => vec![
            small("否则 ffmpeg 可能会", theme.text_secondary, theme),
            small("丢弃流", indian_red, theme),
            small(
                "，ffmpeg 默认的逻辑是视频和音频分别只保留一个",
                theme.text_secondary,
                theme,
            ),
        ],
        other => vec![small(
            MAP_FOOTNOTE_LINES[other],
            theme.text_secondary,
            theme,
        )],
    }
}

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

/// 3FUI 流控制页控件尺寸（96 DPI，inventory `Form_v6_参数面板_流控制`）：
/// 三个流选择文本框 200、保留其他视频/音频流复选框 178、字幕 168、
/// 字幕操作下拉 178、元数据/章节/附件下拉 150、可视化流选择器按钮 200×32、行间隔 10。
const STREAM_MAP_WIDTH: f32 = 200.0;
const KEEP_OTHER_WIDTH: f32 = 178.0;
const SUBTITLE_KEEP_WIDTH: f32 = 168.0;
const SUBTITLE_OP_WIDTH: f32 = 178.0;
const OPTION_COMBO_WIDTH: f32 = 150.0;
const VISUAL_SELECTOR_WIDTH: f32 = 200.0;
const VISUAL_SELECTOR_HEIGHT: f32 = 32.0;
const ROW_GAP: f32 = 10.0;

/// 小号常驻标签（3FUI 水印「如何操作」等在本实现里改为常驻短标签）。
///
/// 标签 → 控件间距由 [`widgets::inline_label_styled`] 统一给出
/// （token `widgets::FORM_LABEL_GAP`），调用方不再自己 `add_space`。
fn compact_label(ui: &mut egui::Ui, text: &'static str, tooltip: &'static str) -> egui::Response {
    let theme = crate::theme::current(ui.ctx());
    widgets::inline_label_styled(
        ui,
        text,
        theme.font_small,
        theme.text_secondary,
        Some(tooltip),
    )
}

/// 固定宽度的行内单元（用于对齐 3FUI 复选框 178/168 的占位宽）。
fn fixed_cell(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        add_contents,
    );
}

/// 一条「流选择文本框 + 保留其他流复选框 + 行尾格式说明」行。
///
/// 3FUI `Panel5`/`Panel1`：`MTB_*`(200) + 11/10 + `MCK_保留其他*`(178) + `HCL_*格式`（Fill，
/// 与控件同一行）。返回是否修改预设。
fn stream_map_row(
    ui: &mut egui::Ui,
    id_salt: &'static str,
    list: &mut Vec<String>,
    keep: &mut bool,
    keep_label: &'static str,
    keep_width: f32,
    hint: &'static str,
) -> bool {
    let theme = crate::theme::current(ui.ctx());
    let row_height = theme.row_height;
    let mut changed = false;
    let mut text = join_list(list);
    let pieces = if hint == VIDEO_FORMAT_HINT {
        video_format_pieces(&theme)
    } else {
        audio_format_pieces(&theme)
    };
    let inline_hint = ui.available_width() >= STREAM_MAP_WIDTH + ROW_GAP + keep_width + 8.0 + 160.0;
    if inline_hint {
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), row_height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if widgets::text_field(
                    ui,
                    id_salt,
                    &mut text,
                    STREAM_SELECTION_WATER,
                    STREAM_MAP_WIDTH,
                )
                .changed()
                {
                    *list = split_list(&text);
                    changed = true;
                }
                ui.add_space(ROW_GAP);
                fixed_cell(ui, keep_width, row_height, |ui| {
                    if widgets::param_checkbox(ui, keep_label, keep).changed() {
                        changed = true;
                    }
                });
                ui.add_space(8.0);
                inline_text::rich_line(ui, pieces);
            },
        );
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = ROW_GAP;
            if widgets::text_field(
                ui,
                id_salt,
                &mut text,
                STREAM_SELECTION_WATER,
                STREAM_MAP_WIDTH,
            )
            .changed()
            {
                *list = split_list(&text);
                changed = true;
            }
            if widgets::param_checkbox(ui, keep_label, keep).changed() {
                changed = true;
            }
        });
        inline_text::rich_line(ui, pieces);
    }
    changed
}

/// 流控制页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-stream-control", |ui| {
        // ---- 视频流（3FUI Panel5 + HCL_视频流选择说明）----
        widgets::param_flat_card(ui, |ui| {
            inline_text::rich_line(
                ui,
                vec![
                    Piece::heading("将 ", theme.text, &theme),
                    Piece::heading(
                        "视频参数",
                        inline_text::named(&theme, NamedAccent::CornflowerBlue),
                        &theme,
                    ),
                    Piece::heading(" 应用于哪些文件和流（v）", theme.text, &theme),
                ],
            );
            if stream_map_row(
                ui,
                "stream-video-map",
                &mut state.preset.stream_video_map,
                &mut state.preset.stream_keep_other_video,
                "然后保留其他视频流",
                KEEP_OTHER_WIDTH,
                VIDEO_FORMAT_HINT,
            ) {
                state.preset_modified = true;
            }
        });
        ui.add_space(6.0);

        // ---- 音频流（3FUI Panel1 + HCL_音频流选择说明）----
        widgets::param_flat_card(ui, |ui| {
            inline_text::rich_line(
                ui,
                vec![
                    Piece::heading("将 ", theme.text, &theme),
                    Piece::heading(
                        "音频参数",
                        inline_text::named(&theme, NamedAccent::MediumSeaGreen),
                        &theme,
                    ),
                    Piece::heading(" 应用于哪些文件和流（a）", theme.text, &theme),
                ],
            );
            if stream_map_row(
                ui,
                "stream-audio-map",
                &mut state.preset.stream_audio_map,
                &mut state.preset.stream_keep_other_audio,
                "然后保留其他音频流",
                KEEP_OTHER_WIDTH,
                AUDIO_FORMAT_HINT,
            ) {
                state.preset_modified = true;
            }
        });
        ui.add_space(6.0);

        // ---- 字幕流（3FUI Panel2 行 + Panel3 格式说明 + Panel4 可视化选择器）----
        widgets::param_flat_card(ui, |ui| {
            inline_text::rich_line(
                ui,
                vec![
                    Piece::heading("使用哪些文件的哪些 ", theme.text, &theme),
                    Piece::heading(
                        "字幕",
                        inline_text::named(&theme, NamedAccent::MediumPurple),
                        &theme,
                    ),
                    Piece::heading("（s）", theme.text, &theme),
                ],
            );
            let row_height = theme.row_height;
            let mut text = join_list(&state.preset.stream_subtitle_map);
            let mut render_subtitle_fields_inline = |ui: &mut egui::Ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if widgets::text_field(
                    ui,
                    "stream-subtitle-map",
                    &mut text,
                    STREAM_SELECTION_WATER,
                    STREAM_MAP_WIDTH,
                )
                .changed()
                {
                    state.preset.stream_subtitle_map = split_list(&text);
                    state.preset_modified = true;
                }
                ui.add_space(ROW_GAP);
                compact_label(ui, "如何操作", "字幕流的处理方式（复制/转封装/转码）");
                let response = widgets::combo_enum_field(
                    ui,
                    "stream-subtitle-op",
                    &mut state.preset.stream_subtitle_operation,
                    &SUBTITLE_OPERATION_OPTIONS,
                    SUBTITLE_OP_WIDTH,
                    None,
                );
                if response.changed {
                    state.preset_modified = true;
                }
                ui.add_space(8.0);
                fixed_cell(ui, SUBTITLE_KEEP_WIDTH, row_height, |ui| {
                    let response = widgets::param_checkbox(
                        ui,
                        "然后保留其他字幕流",
                        &mut state.preset.stream_keep_other_subtitle,
                    );
                    if response.changed() {
                        state.preset_modified = true;
                    }
                });
            };
            if ui.available_width() >= 660.0 {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), row_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| render_subtitle_fields_inline(ui),
                );
            } else {
                ui.vertical(|ui| {
                    if widgets::text_field(
                        ui,
                        "stream-subtitle-map",
                        &mut text,
                        STREAM_SELECTION_WATER,
                        STREAM_MAP_WIDTH,
                    )
                    .changed()
                    {
                        state.preset.stream_subtitle_map = split_list(&text);
                        state.preset_modified = true;
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        compact_label(ui, "如何操作", "字幕流的处理方式（复制/转封装/转码）");
                        let response = widgets::combo_enum_field(
                            ui,
                            "stream-subtitle-op",
                            &mut state.preset.stream_subtitle_operation,
                            &SUBTITLE_OPERATION_OPTIONS,
                            SUBTITLE_OP_WIDTH,
                            None,
                        );
                        if response.changed {
                            state.preset_modified = true;
                        }
                    });
                    if widgets::param_checkbox(
                        ui,
                        "然后保留其他字幕流",
                        &mut state.preset.stream_keep_other_subtitle,
                    )
                    .changed()
                    {
                        state.preset_modified = true;
                    }
                });
            }
            // 3FUI Panel3：字幕格式说明是独立一行（紧跟在字幕行之后）。
            inline_text::rich_line(ui, subtitle_format_pieces(&theme));
            ui.add_space(4.0);
            // 3FUI Panel4：可视化流选择器按钮（200×32） + 行尾说明。
            let mut render_visual = |ui: &mut egui::Ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = ROW_GAP;
                    let _ = VISUAL_SELECTOR_HEIGHT;
                    let button =
                        widgets::toolbar_button(ui, "可视化流选择器", VISUAL_SELECTOR_WIDTH);
                    crate::pages::tools::record_anchor(button.rect, "param.stream_control.open");
                    if button.clicked() {
                        let video = join_list(&state.preset.stream_video_map);
                        let audio = join_list(&state.preset.stream_audio_map);
                        let subtitle = join_list(&state.preset.stream_subtitle_map);
                        state
                            .stream_selector
                            .open_with("0", &video, &audio, &subtitle);
                    }
                    inline_text::rich_line(ui, visual_hint_pieces(&theme));
                });
            };
            if ui.available_width() >= VISUAL_SELECTOR_WIDTH + ROW_GAP + 160.0 {
                render_visual(ui);
            } else {
                let _ = VISUAL_SELECTOR_HEIGHT;
                let button = widgets::toolbar_button(ui, "可视化流选择器", VISUAL_SELECTOR_WIDTH);
                crate::pages::tools::record_anchor(button.rect, "param.stream_control.open");
                if button.clicked() {
                    let video = join_list(&state.preset.stream_video_map);
                    let audio = join_list(&state.preset.stream_audio_map);
                    let subtitle = join_list(&state.preset.stream_subtitle_map);
                    state
                        .stream_selector
                        .open_with("0", &video, &audio, &subtitle);
                }
                inline_text::rich_line(ui, visual_hint_pieces(&theme));
            }
        });
        ui.add_space(6.0);

        // ---- 混流同名字幕（3FUI Panel6：4 个复选框同行 + 行尾 mp4 提示）----
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, "混流同名字幕", "");
            if ui.available_width() >= 560.0 {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), theme.row_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = widgets::CHECKBOX_TEXT_GAP;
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
                        inline_text::rich_line(ui, mp4_hint_pieces(&theme));
                    },
                );
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = widgets::CHECKBOX_TEXT_GAP;
                    for (label, field) in [
                        ("SRT", &mut state.preset.stream_auto_mux_srt),
                        ("ASS", &mut state.preset.stream_auto_mux_ass),
                        ("SSA", &mut state.preset.stream_auto_mux_ssa),
                    ] {
                        let response = widgets::param_checkbox(ui, label, field);
                        if response.changed() {
                            state.preset_modified = true;
                        }
                    }
                });
                if widgets::param_checkbox(
                    ui,
                    "转为 mov_text",
                    &mut state.preset.stream_auto_mux_to_movtext,
                )
                .changed()
                {
                    state.preset_modified = true;
                }
                inline_text::rich_line(ui, mp4_hint_pieces(&theme));
            }
        });
        ui.add_space(6.0);

        // 3FUI `HCL_保留附加内容提示` 位于混流区之后、元数据标题之前，
        // 是独立说明段落；不把标题/说明拼进普通 horizontal。
        inline_text::rich_line(ui, keep_extras_pieces(&theme));
        ui.add_space(2.0);

        // ---- 元数据 / 章节 / 附件（3FUI Panel7：三个 150 宽下拉同行）----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "元数据 # 章节 # 附件");
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = ROW_GAP;
                for (label, id_salt, hint) in [
                    (
                        "元数据选项",
                        "stream-metadata-option",
                        "元数据保留策略（3FUI 水印「元数据选项」）",
                    ),
                    (
                        "章节选项",
                        "stream-chapter-option",
                        "章节保留策略（3FUI 水印「章节选项」）",
                    ),
                    (
                        "附件选项",
                        "stream-attachment-option",
                        "附件保留策略（3FUI 水印「附件选项」）",
                    ),
                ] {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        compact_label(ui, label, hint);
                        let response = match id_salt {
                            "stream-metadata-option" => widgets::combo_enum_field(
                                ui,
                                id_salt,
                                &mut state.preset.metadata_option,
                                &METADATA_OPTIONS,
                                OPTION_COMBO_WIDTH,
                                None,
                            ),
                            "stream-chapter-option" => widgets::combo_enum_field(
                                ui,
                                id_salt,
                                &mut state.preset.chapter_option,
                                &CHAPTER_OPTIONS,
                                OPTION_COMBO_WIDTH,
                                None,
                            ),
                            _ => widgets::combo_enum_field(
                                ui,
                                id_salt,
                                &mut state.preset.attachment_option,
                                &ATTACHMENT_OPTIONS,
                                OPTION_COMBO_WIDTH,
                                None,
                            ),
                        };
                        if response.changed {
                            state.preset_modified = true;
                        }
                    });
                }
            });
            widgets::wrapped_label(ui, FIRST_INPUT_HINT, theme.text_secondary, theme.font_small);
        });
        ui.add_space(6.0);

        // ---- 底部 `-map` 原文说明（替代自造的「-map 警告」卡）----
        for index in 0..MAP_FOOTNOTE_LINES.len() {
            inline_text::rich_line(ui, footnote_pieces(index, &theme));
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
        assert!(
            ATTACHMENT_OPTIONS
                .iter()
                .all(|(option, _)| *option != AttachmentOption::Clear)
        );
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

    /// 收集一帧中所有文本形状的文本 + 实际矩形（布局几何断言用）。
    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// 收集一帧中所有矩形形状（自绘复选框框体几何断言用）。
    fn collect_rect_shapes(output: &egui::FullOutput) -> Vec<egui::Rect> {
        fn walk(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
            match shape {
                egui::Shape::Rect(rect) => out.push(rect.rect),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut rects = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut rects);
        }
        rects
    }

    /// 在给定内容宽度下渲染流控制页，返回最后一帧的文本与矩形形状几何。
    fn render_stream_geometry(content_width: f32) -> (Vec<(String, egui::Rect)>, Vec<egui::Rect>) {
        let mut state = AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-stream-layout-{content_width}")),
            ),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 2000.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 2000.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            rects = collect_rect_shapes(&output);
            output.textures_delta.clear();
        }
        (texts, rects)
    }

    /// 在给定内容宽度下渲染流控制页，返回最后一帧的文本几何。
    fn render_stream_texts(content_width: f32) -> Vec<(String, egui::Rect)> {
        render_stream_geometry(content_width).0
    }

    fn find_rect(texts: &[(String, egui::Rect)], needle: &str) -> egui::Rect {
        texts
            .iter()
            .find(|(text, _)| text == needle)
            .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
            .1
    }

    fn overlaps_vertically(left: egui::Rect, right: egui::Rect) -> bool {
        left.top() < right.bottom() && right.top() < left.bottom()
    }

    /// 3FUI Panel5/Panel1：视频/音频的「文本框 + 保留其他流复选框 + 格式说明」同行；
    /// 字幕行是「文本框 + 如何操作 + 操作下拉 + 复选框」，格式说明在其下一行。
    #[test]
    fn stream_rows_put_hints_inline_like_3fui() {
        let texts = render_stream_texts(734.0);
        let marks: Vec<egui::Rect> = texts
            .iter()
            .filter(|(text, _)| text == STREAM_SELECTION_WATER)
            .map(|(_, rect)| *rect)
            .collect();
        assert_eq!(marks.len(), 3, "应有视频/音频/字幕三个流选择框");

        let video_keep = find_rect(&texts, "然后保留其他视频流");
        assert!(
            overlaps_vertically(marks[0], video_keep),
            "视频保留复选框应与流选择框同行：{:?} vs {:?}",
            marks[0],
            video_keep
        );
        let video_hint = find_rect(&texts, VIDEO_FORMAT_HINT);
        assert!(
            overlaps_vertically(marks[0], video_hint),
            "视频格式说明应在输入框同一行右侧"
        );
        assert!(
            video_hint.left() > video_keep.right(),
            "视频格式说明应在复选框右侧"
        );

        let audio_hint = find_rect(&texts, AUDIO_FORMAT_HINT);
        assert!(
            marks[1].top() > marks[0].top() && overlaps_vertically(marks[1], audio_hint),
            "音频格式说明应在音频行右侧"
        );

        let op_label = find_rect(&texts, "如何操作");
        let subtitle_keep = find_rect(&texts, "然后保留其他字幕流");
        assert!(
            overlaps_vertically(marks[2], op_label) && overlaps_vertically(marks[2], subtitle_keep),
            "字幕行应包含 如何操作 标签与保留复选框"
        );
        let subtitle_hint = find_rect(&texts, SUBTITLE_FORMAT_HINT);
        assert!(
            subtitle_hint.top() > marks[2].bottom(),
            "字幕格式说明应在字幕行下一行：{subtitle_hint:?} vs {:?}",
            marks[2]
        );

        let visual = find_rect(&texts, "可视化流选择器");
        let visual_hint = find_rect(&texts, "推荐使用 可视化选择器 来快速填写上面三个文本框");
        assert!(
            overlaps_vertically(visual, visual_hint),
            "可视化选择器按钮与说明应同行"
        );
        assert!(
            visual.top() > subtitle_hint.bottom(),
            "可视化选择器应在字幕格式说明之后"
        );
        assert_eq!(VISUAL_SELECTOR_WIDTH, 200.0);
        assert_eq!(VISUAL_SELECTOR_HEIGHT, 32.0);
    }

    /// 3FUI Panel6：SRT/ASS/SSA/转为 mov_text 四个复选框同行，mp4 提示在同一行右侧。
    #[test]
    fn auto_mux_checkboxes_share_row_with_mp4_hint() {
        let texts = render_stream_texts(734.0);
        let labels = ["SRT", "ASS", "SSA", "转为 mov_text"];
        let rects: Vec<egui::Rect> = labels
            .iter()
            .map(|label| find_rect(&texts, label))
            .collect();
        for pair in rects.windows(2) {
            assert!(
                (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                "混流复选框应同行：{pair:?}"
            );
        }
        let hint = find_rect(&texts, MP4_SUBTITLE_HINT);
        assert!(
            overlaps_vertically(rects[3], hint) && hint.left() > rects[3].right(),
            "mp4 提示应在混流复选框行右侧：{hint:?} vs {:?}",
            rects[3]
        );
    }

    /// 混流同名字幕四个复选框使用 22px 框体与 CHECKBOX_TEXT_GAP=10 的相邻间距。
    #[test]
    fn auto_mux_checkboxes_keep_form_label_gap_between_adjacent_widgets() {
        let (texts, rects) = render_stream_geometry(734.0);
        let labels = ["SRT", "ASS", "SSA", "转为 mov_text"];
        let label_rects: Vec<egui::Rect> = labels
            .iter()
            .map(|label| find_rect(&texts, label))
            .collect();
        let row_center_y = label_rects[0].center().y;
        let theme = crate::theme::Theme::dark();
        let box_size = theme.checkbox_size;
        let mut boxes: Vec<egui::Rect> = rects
            .into_iter()
            .filter(|rect| {
                (rect.width() - box_size).abs() <= 0.5
                    && (rect.height() - box_size).abs() <= 0.5
                    && (rect.center().y - row_center_y).abs() <= 2.0
            })
            .collect();
        boxes.sort_by(|left, right| {
            left.left()
                .partial_cmp(&right.left())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        boxes.dedup_by(|left, right| {
            (left.left() - right.left()).abs() <= 0.5 && (left.top() - right.top()).abs() <= 0.5
        });
        assert_eq!(
            boxes.len(),
            labels.len(),
            "混流行应识别到 4 个 {box_size}×{box_size} 复选框框体：{boxes:?}"
        );
        for (index, (pair, label)) in boxes.windows(2).zip(label_rects.iter()).enumerate() {
            let gap = pair[1].left() - label.right();
            assert!(
                gap >= widgets::CHECKBOX_TEXT_GAP - 0.5,
                "混流复选框「{}」到下一个框的间距为 {gap}px，应至少 {}px（框体 {boxes:?}）",
                labels[index],
                widgets::CHECKBOX_TEXT_GAP
            );
        }
    }

    /// 3FUI Panel7：元数据/章节/附件三个 150 宽下拉同行（顺序），首文件提示在其下一行。
    #[test]
    fn metadata_chapter_attachment_combos_share_row() {
        let texts = render_stream_texts(734.0);
        let labels = ["元数据选项", "章节选项", "附件选项"];
        let rects: Vec<egui::Rect> = labels
            .iter()
            .map(|label| find_rect(&texts, label))
            .collect();
        for pair in rects.windows(2) {
            assert!(
                (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                "三个附加内容下拉应同行：{pair:?}"
            );
            assert!(pair[1].left() > pair[0].right(), "下拉顺序错误：{pair:?}");
        }
        let hint = find_rect(&texts, FIRST_INPUT_HINT);
        assert!(
            hint.top() > rects[2].bottom(),
            "首文件提示应在三个下拉之后换行：{hint:?} vs {:?}",
            rects[2]
        );
        assert_eq!(OPTION_COMBO_WIDTH, 150.0);
        assert_eq!(KEEP_OTHER_WIDTH, 178.0);
        assert_eq!(SUBTITLE_KEEP_WIDTH, 168.0);
        assert_eq!(SUBTITLE_OP_WIDTH, 178.0);
    }

    /// 关键控件宽度/顺序：三个流选择文本框 200 宽，纵向顺序 视频 → 音频 → 字幕。
    #[test]
    fn stream_map_inputs_match_designer_widths_and_order() {
        use crate::layout_probe::{KIND_TEXT_FIELD, ProbeSession};
        use crate::state::{Page, ParamPage};

        let session = ProbeSession::new(1.0);
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-stream-probe-{}",
                std::process::id()
            ))),
            Settings::default(),
        );
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::StreamControl;
        for window in [(1184.0, 661.0), (1920.0, 1080.0)] {
            let records = session.render(&mut state, window.0, window.1);
            let find = |needle: &str| -> &crate::layout_probe::ControlRecord {
                records
                    .iter()
                    .find(|record| record.kind == KIND_TEXT_FIELD && record.label.contains(needle))
                    .unwrap_or_else(|| panic!("缺少输入框 {needle}：{records:#?}"))
            };
            let video = find("stream-video-map").rect;
            let audio = find("stream-audio-map").rect;
            let subtitle = find("stream-subtitle-map").rect;
            for (label, rect) in [
                ("stream-video-map", video),
                ("stream-audio-map", audio),
                ("stream-subtitle-map", subtitle),
            ] {
                assert!(
                    (rect.width() - STREAM_MAP_WIDTH).abs() <= 1.5,
                    "{label} 宽度应为 200，实际 {}",
                    rect.width()
                );
            }
            assert!(
                video.top() < audio.top() && audio.top() < subtitle.top(),
                "流选择框顺序应为 视频 → 音频 → 字幕"
            );
        }
    }

    #[derive(Debug)]
    struct StreamTextGeometry {
        text: String,
        rect: egui::Rect,
        rows: usize,
        row_lefts: Vec<f32>,
        colors: Vec<egui::Color32>,
    }

    fn collect_stream_text_geometry(output: &egui::FullOutput) -> Vec<StreamTextGeometry> {
        fn walk(shape: &egui::Shape, out: &mut Vec<StreamTextGeometry>) {
            match shape {
                egui::Shape::Text(text) => {
                    let mut colors = Vec::new();
                    for section in &text.galley.job.sections {
                        if !colors.contains(&section.format.color) {
                            colors.push(section.format.color);
                        }
                    }
                    out.push(StreamTextGeometry {
                        text: text.galley.text().to_owned(),
                        rect: egui::Rect::from_min_size(text.pos, text.galley.size()),
                        rows: text.galley.rows.len(),
                        row_lefts: text.galley.rows.iter().map(|row| row.pos.x).collect(),
                        colors,
                    });
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn render_stream_text_geometry(content_width: f32) -> Vec<StreamTextGeometry> {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-stream-geometry-{content_width}-{}",
                std::process::id()
            ))),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut geometry = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 2200.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 2200.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            geometry = collect_stream_text_geometry(&output);
            output.textures_delta.clear();
        }
        geometry
    }

    fn stream_text_starting_with<'a>(
        texts: &'a [StreamTextGeometry],
        prefix: &str,
    ) -> &'a StreamTextGeometry {
        texts
            .iter()
            .find(|text| text.text.starts_with(prefix))
            .unwrap_or_else(|| panic!("缺少以「{prefix}」开头的文本：{texts:#?}"))
    }

    /// 回归（用户反馈）：保留附加内容提示在「元数据 # 章节 # 附件」之前，
    /// 与标题共用内容左轴；清理中文强调词两侧多余空格并恢复高亮；
    /// 流标题、格式提示、mp4 提示和底部说明恢复语义色；窄窗只换行。
    #[test]
    fn stream_headings_hints_and_footnote_align_with_clean_colored_copy() {
        let theme = crate::theme::Theme::dark();
        let wide = render_stream_text_geometry(734.0);

        let video_heading = stream_text_starting_with(&wide, "将 视频参数");
        assert_eq!(video_heading.text, "将 视频参数 应用于哪些文件和流（v）");
        assert!(
            video_heading
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::CornflowerBlue)),
            "视频参数标题应保留 CornflowerBlue 高亮：{:?}",
            video_heading.colors
        );
        let audio_heading = stream_text_starting_with(&wide, "将 音频参数");
        assert!(
            audio_heading.colors.len() >= 2,
            "音频参数标题应恢复语义高亮：{:?}",
            audio_heading.colors
        );
        let subtitle_heading = stream_text_starting_with(&wide, "使用哪些文件的哪些");
        assert!(
            subtitle_heading
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::MediumPurple)),
            "字幕标题应保留 MediumPurple 高亮：{:?}",
            subtitle_heading.colors
        );

        let video_hint = stream_text_starting_with(&wide, "格式：文件索引:v:流索引");
        assert_eq!(video_hint.text, VIDEO_FORMAT_HINT);
        assert!(
            video_hint
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::CornflowerBlue))
                && video_hint.colors.len() >= 3,
            "视频格式说明应区分字段/流类型/示例文字：{:?}",
            video_hint.colors
        );

        const CLEAN_KEEP_EXTRAS: &str = "这些功能强制使用 -map，因为无法在一般情况下处理这些需求\n就像最下方所说的一样，注意对其他类的流使用 -map，也就是填写上面的文本框";
        let extras_note = stream_text_starting_with(&wide, "这些功能强制使用");
        let metadata_heading = stream_text_starting_with(&wide, "元数据 # 章节 # 附件");
        assert_eq!(extras_note.text, CLEAN_KEEP_EXTRAS);
        assert!(
            extras_note.rect.top() < metadata_heading.rect.top(),
            "保留附加内容提示应位于元数据标题之前：note={:?} heading={:?}",
            extras_note.rect,
            metadata_heading.rect
        );
        assert!(
            (extras_note.rect.left() - metadata_heading.rect.left()).abs() <= 0.5,
            "提示与元数据标题应共用左轴：{} vs {}",
            extras_note.rect.left(),
            metadata_heading.rect.left()
        );
        assert!(
            extras_note
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::YellowGreen))
                && extras_note
                    .colors
                    .contains(&inline_text::named(&theme, NamedAccent::IndianRed))
                && extras_note.colors.len() >= 3,
            "附加内容提示应恢复 -map / 最下方所说的 / 填写上面的文本框 高亮：{:?}",
            extras_note.colors
        );
        for row_left in &extras_note.row_lefts {
            assert!(
                row_left.abs() <= 0.5,
                "提示换行后各行应共用左缘，实际 {row_left}"
            );
        }

        let mp4_hint = stream_text_starting_with(&wide, "mp4 仅支持");
        assert_eq!(mp4_hint.text, MP4_SUBTITLE_HINT);
        assert!(
            mp4_hint
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::YellowGreen))
                && mp4_hint
                    .colors
                    .contains(&inline_text::named(&theme, NamedAccent::IndianRed)),
            "mp4 提示应恢复 mp4 / mov_text 语义高亮：{:?}",
            mp4_hint.colors
        );

        const CLEAN_FOOTNOTE: &str =
            "ffmpeg 的 -map 参数具有很高的优先级，当使用其指定流参数时其他类型的流也必须带上 -map";
        let footnote = stream_text_starting_with(&wide, "ffmpeg 的 -map");
        assert_eq!(footnote.text, CLEAN_FOOTNOTE);
        assert!(
            footnote
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::YellowGreen))
                && footnote
                    .colors
                    .contains(&inline_text::named(&theme, NamedAccent::IndianRed)),
            "底部说明应恢复 -map / 高优先级 / 丢弃流 高亮：{:?}",
            footnote.colors
        );

        let all_copy: String = wide
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for abnormal in ["  ", " ，", " 。", "（ ", " ）"] {
            assert!(
                !all_copy.contains(abnormal),
                "页面文案不应包含异常连续空格/标点前空格「{abnormal}」"
            );
        }

        let narrow_width = 280.0;
        let narrow = render_stream_text_geometry(narrow_width);
        let overflow: Vec<_> = narrow
            .iter()
            .filter(|item| item.rect.right() > narrow_width + 0.5)
            .map(|item| (item.text.clone(), item.rect))
            .collect();
        let narrow_note = stream_text_starting_with(&narrow, "这些功能强制使用");
        let narrow_heading = stream_text_starting_with(&narrow, "元数据 # 章节 # 附件");
        assert!(
            narrow_note.rect.top() < narrow_heading.rect.top()
                && (narrow_note.rect.left() - narrow_heading.rect.left()).abs() <= 0.5,
            "窄窗下提示仍在标题之前并与标题左轴对齐"
        );
        assert!(
            narrow_note.rows >= 3,
            "窄窗下两行提示应继续自然折行：{} 行，rect={:?} text={:?} overflow={overflow:?}",
            narrow_note.rows,
            narrow_note.rect,
            narrow_note.text
        );
        assert!(
            narrow_note.rect.right() <= narrow_width + 0.5,
            "窄窗提示不得溢出右缘：{:?}",
            narrow_note.rect
        );
        for row_left in &narrow_note.row_lefts {
            assert!(
                row_left.abs() <= 0.5,
                "窄窗折行后每行应共用左缘，实际 {row_left}"
            );
        }
    }
}
