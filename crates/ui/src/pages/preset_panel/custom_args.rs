//! 自定义参数：说明 / 流自定义参数 / 在位置插入参数 / 完全自己写。
//!
//! 对应 3FUI `Form_v6_参数面板_自定义参数`（含 `自定义参数说明`、`流自定义参数`、
//! `在位置插入参数`、`完全自己写模式` 四个横向子页）：
//! - **说明**：通配字符串清单（可复制）与注意事项；
//! - **流自定义参数**：视频流 / 音频流附加参数（滤镜请用滤镜排序）；
//! - **在位置插入参数**：开头（`-i` 前）/ 之前（第一个 `-i` 之后）/ 之后（输出文件前）/
//!   最后（输出文件后）四段自由参数；
//! - **完全自己写**：整体替换命令行（其余参数不生效），支持在光标处插入
//!   `<InputFile>` / `<OutputFile>` 占位符。
//!
//! 调试：`FFMPEGFREEUI_RS_DEMO_PRESET=1` 时填充示例内容（仅截图/演示）。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;

/// 调试演示数据开关（与其它参数页一致）。
const DEMO_ENV: &str = "FFMPEGFREEUI_RS_DEMO_PRESET";
/// 子页状态 key。
const TAB_ID: &str = "custom-args-tab";
/// 「完全自己写」文本框的稳定 id。
const FULL_COMMAND_EDIT_ID: &str = "custom-args-full-command-edit";

/// 3FUI `完全自己写模式.Panel5`：插入输入文件/输出文件按钮各 200 宽、间隔 11
/// （`MB_插入输入文件` 200 + `JustEmptyControl1` 11 + `MB_插入输出文件` 200）。
const INSERT_BUTTON_WIDTH: f32 = 200.0;
/// 插入按钮间隔(3FUI `JustEmptyControl1.Size.Width = 11`)。
const INSERT_BUTTON_GAP: f32 = 11.0;

/// 通配字符串（占位符, 说明）；命令生成时按输入/输出文件替换。
/// 说明逐字取自 `Form_v6_参数面板_自定义参数说明.vb:14-20`。
const PLACEHOLDERS: [(&str, &str); 7] = [
    ("<InputFile>", "表示输入文件完整路径"),
    (
        "<InputFileWithOutExtension>",
        "表示不包含后缀的输入文件路径，注意点号也是算在后缀里的",
    ),
    ("<InputFilePath>", "表示输入文件所在文件夹路径"),
    ("<InputFileName>", "表示输入文件名，不包含其路径"),
    (
        "<InputFileNameWithOutExtension>",
        "表示不包含后缀的输入文件名，也不包含其路径",
    ),
    (
        "<\\InputFileWithOutExtension>",
        "<InputFileWithOutExtension>的转义版本，可用于滤镜",
    ),
    ("<\\InputFilePath>", "<InputFilePath>的转义版本，可用于滤镜"),
];

/// 说明页正文（`Form_v6_参数面板_自定义参数说明.vb:4-23` 的 Markdown 原文）。
const HELP_INTRO: [&str; 2] = [
    "界面交互提供的需求有限，其余高级需求使用自定义参数来实现",
    "通配字符串为各种细分领域和深度专业人士提供最大程度的自由",
];
/// `> [!CAUTION]` 三行原文。
const HELP_CAUTION: [&str; 3] = [
    "所有换行都不会生效",
    "区分大小写",
    "不会对路径增加引号，请自行处理",
];
/// 「其他」段原文。
const HELP_OTHER: &str = "实际上这些字符串写在其他任何地方都能生效，不过没必要那样做就是了";

/// 自定义参数子页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CustomTab {
    /// 自定义参数说明。
    #[default]
    Help,
    /// 流自定义参数。
    Stream,
    /// 在位置插入参数。
    Positional,
    /// 完全自己写。
    Full,
}

impl CustomTab {
    /// 全部子页（渲染顺序）。
    const ALL: [Self; 4] = [Self::Help, Self::Stream, Self::Positional, Self::Full];

    /// 子页标签。
    fn label(self) -> &'static str {
        match self {
            Self::Help => "自定义参数说明",
            Self::Stream => "流自定义参数",
            Self::Positional => "在位置插入参数",
            Self::Full => "完全自己写",
        }
    }
}

/// 自定义参数页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    seed_demo(state);
    let mut tab = load_tab(ui);
    let mut selected = CustomTab::ALL
        .iter()
        .position(|candidate| *candidate == tab)
        .unwrap_or(0);
    let labels = CustomTab::ALL.map(CustomTab::label);
    if widgets::page_tab_bar(ui, "param-custom-args-tabs", &labels, &mut selected).changed() {
        tab = CustomTab::ALL[selected.min(CustomTab::ALL.len() - 1)];
    }
    store_tab(ui, tab);
    widgets::param_page_scroll(ui, "param-custom-args-body", |ui| {
        super::tab_body_frame(ui, |ui| match tab {
            CustomTab::Help => help_tab(ui),
            CustomTab::Stream => stream_tab(state, ui),
            CustomTab::Positional => positional_tab(state, ui),
            CustomTab::Full => full_command_tab(state, ui),
        });
    });
}

// ---------------------------------------------------------------------------
// 自定义参数说明
// ---------------------------------------------------------------------------

fn help_tab(ui: &mut egui::Ui) {
    let theme = crate::theme::current(ui.ctx());
    widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(20))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add_space(8.0);
            help_heading(ui, &theme, "通配字符串说明");
            for line in HELP_INTRO {
                widgets::wrapped_label(ui, line, theme.text, theme.font_body);
            }
            ui.add_space(10.0);

            // Markdown 引用/警示块：3px 红色左边条 + Caution 标题 + 说明。
            let start = ui.cursor().min;
            let block = ui.horizontal_top(|ui| {
                ui.add_space(14.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new("Caution")
                            .size(theme.font_body)
                            .strong()
                            .color(theme.error),
                    );
                    for line in HELP_CAUTION {
                        widgets::wrapped_label(ui, line, theme.text_secondary, theme.font_body);
                    }
                });
            });
            let bar = egui::Rect::from_min_max(
                egui::pos2(start.x, start.y + 2.0),
                egui::pos2(start.x + 3.0, block.response.rect.bottom() - 2.0),
            );
            ui.painter().rect_filled(
                bar,
                egui::CornerRadius::same(1),
                egui::Color32::from_rgb(229, 83, 75),
            );
            ui.add_space(14.0);

            help_heading(ui, &theme, "全部通配字符串");
            for (placeholder, description) in PLACEHOLDERS {
                ui.add_space(4.0);
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgb(36, 36, 36))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(8, 3))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(placeholder)
                                    .monospace()
                                    .size(theme.font_body)
                                    .color(theme.text),
                            )
                            .selectable(true),
                        );
                    });
                ui.add_space(3.0);
                widgets::wrapped_label(ui, description, theme.text, theme.font_body);
                ui.add_space(5.0);
            }

            help_heading(ui, &theme, "其他");
            widgets::wrapped_label(ui, HELP_OTHER, theme.text, theme.font_body);
            ui.add_space(8.0);
        });
}

fn help_heading(ui: &mut egui::Ui, theme: &crate::theme::Theme, text: &str) {
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .size(24.0)
                .strong()
                .color(theme.text),
        )
        .selectable(false),
    );
    ui.add_space(5.0);
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.0), egui::Sense::hover());
    ui.painter().rect_filled(
        rect,
        egui::CornerRadius::ZERO,
        egui::Color32::from_rgba_unmultiplied(220, 220, 220, 40),
    );
    ui.add_space(8.0);
}

// ---------------------------------------------------------------------------
// 流自定义参数
// ---------------------------------------------------------------------------

fn stream_tab(state: &mut AppState, ui: &mut egui::Ui) {
    widgets::param_flat_card(ui, |ui| {
        widgets::inline_title_description(
            ui,
            "视频流参数",
            "如果要写滤镜请用滤镜排序功能，否则逻辑会冲突",
        );
        ui.add_space(2.0);
        let mut changed = false;
        multiline_row(
            ui,
            "custom-video-params",
            &mut state.preset.custom_video_params,
            4,
            "拼接在已生成部分的末尾，图片参数也是用这个",
            &mut changed,
        );
        if changed {
            state.preset_modified = true;
        }
    });
    ui.add_space(8.0);

    widgets::param_flat_card(ui, |ui| {
        widgets::inline_title_description(
            ui,
            "音频流参数",
            "如果要写滤镜请用滤镜排序功能，否则逻辑会冲突",
        );
        ui.add_space(2.0);
        let mut changed = false;
        multiline_row(
            ui,
            "custom-audio-params",
            &mut state.preset.custom_audio_params,
            4,
            "拼接在已生成部分的末尾",
            &mut changed,
        );
        if changed {
            state.preset_modified = true;
        }
    });
    ui.add_space(8.0);

    widgets::param_flat_card(ui, |ui| {
        widgets::inline_title_description(
            ui,
            "字幕？",
            "请使用自带相关功能，或者使用在位置插入功能",
        );
    });
}

/// 多行参数输入 + 变化标记（只借用缓冲区，避免与 `AppState` 双重可变借用）。
fn multiline_row(
    ui: &mut egui::Ui,
    id_salt: &str,
    buffer: &mut String,
    rows: usize,
    placeholder: &str,
    changed: &mut bool,
) {
    let width = (ui.available_width() - 2.0).max(200.0);
    let output = super::code_editor(ui, id_salt, buffer, rows, placeholder, Some(width));
    if output.response.changed() {
        *changed = true;
    }
}

// ---------------------------------------------------------------------------
// 在位置插入参数
// ---------------------------------------------------------------------------

/// 在位置插入参数的四段：字段、标题、位置说明（原文见
/// `Form_v6_参数面板_在位置插入参数.Designer.vb:51,86,121,177`）。
struct PositionalField {
    /// 字段取值函数。
    value: fn(&mut AppState) -> &mut String,
    /// 小节标题。
    title: &'static str,
    /// 插入位置说明。
    description: &'static str,
}

/// 四段位置参数（顺序与命令生成一致）。
const POSITIONAL_FIELDS: [PositionalField; 4] = [
    PositionalField {
        value: |state| &mut state.preset.custom_leading_params,
        title: "开头参数",
        description: "拼接在输入文件之前（ffmpeg 之后，-i 之前）",
    },
    PositionalField {
        value: |state| &mut state.preset.custom_before_input_params,
        title: "之前参数",
        description: "拼接在第一个 -i 的文件之后，通常用来导入更多文件",
    },
    PositionalField {
        value: |state| &mut state.preset.custom_after_params,
        title: "之后参数",
        description: "拼接在输出文件之前，在前面所有参数之后",
    },
    PositionalField {
        value: |state| &mut state.preset.custom_trailing_params,
        title: "最后参数",
        description: "拼接在输出文件之后，也就是最末尾的位置",
    },
];

fn positional_tab(state: &mut AppState, ui: &mut egui::Ui) {
    for field in POSITIONAL_FIELDS {
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, field.title, field.description);
            ui.add_space(2.0);
            let value = (field.value)(state);
            let width = (ui.available_width() - 2.0).max(200.0);
            let output = super::code_editor(
                ui,
                ("custom-positional", field.title),
                value,
                3,
                "",
                Some(width),
            );
            if output.response.changed() {
                state.preset_modified = true;
            }
        });
        ui.add_space(8.0);
    }
}

// ---------------------------------------------------------------------------
// 完全自己写
// ---------------------------------------------------------------------------

fn full_command_tab(state: &mut AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    widgets::param_flat_card(ui, |ui| {
        widgets::inline_title_description(
            ui,
            "完全自己写",
            "使用此模式时，其他所有参数全都不生效！",
        )
        .on_hover_text("警告：其他所有参数都不会参与命令生成");
        widgets::wrapped_label(
            ui,
            "不要包含开头的 ffmpeg；用 <InputFile> 表示输入文件、<OutputFile> 表示输出文件；\
             不会自动写引号，注意区分大小写，可直接用下方按钮在光标处插入。",
            theme.text_secondary,
            theme.font_small,
        );
        ui.add_space(4.0);

        // 3FUI 顺序：说明 → 插入按钮行(Panel5)→ 大文本框(Dock=Fill)。
        // 「清空」是本实现补充的安全入口（上游没有）。
        let buttons = insert_placeholder_buttons(ui);
        let mut insert: Option<&'static str> = None;
        if buttons.input.clicked() {
            insert = Some("<InputFile>");
        }
        if buttons.output.clicked() {
            insert = Some("<OutputFile>");
        }
        if buttons.clear.clicked() && !state.preset.custom_full_command.is_empty() {
            state.preset.custom_full_command.clear();
            state.preset_modified = true;
            state.info("已清空「完全自己写」命令行");
        }
        ui.add_space(6.0);

        let output = super::code_editor(
            ui,
            (FULL_COMMAND_EDIT_ID, "full-command"),
            &mut state.preset.custom_full_command,
            12,
            "如 -hide_banner -y -i <InputFile> -c:v libsvtav1 -crf 32 <OutputFile>",
            None,
        );
        let edit_id = output.response.id;
        if output.response.changed() {
            state.preset_modified = true;
        }
        if let Some(text) = insert {
            insert_at_cursor(ui, edit_id, &mut state.preset.custom_full_command, text);
            state.preset_modified = true;
        }

        if !state.preset.custom_full_command.trim().is_empty() {
            widgets::wrapped_label(
                ui,
                "当前「完全自己写」已启用：参数面板其余设置不会参与命令生成（参数总览会显示危险提示）。",
                theme.warning,
                theme.font_small,
            );
        }
    });
}

/// 「完全自己写」的插入按钮行（3FUI `Panel5`：输入 200 → 11 → 输出 200；清空为补充项）。
struct InsertPlaceholderButtons {
    /// 插入 `<InputFile>`。
    input: egui::Response,
    /// 插入 `<OutputFile>`。
    output: egui::Response,
    /// 清空整段命令行（本实现补充）。
    clear: egui::Response,
}

fn insert_placeholder_buttons(ui: &mut egui::Ui) -> InsertPlaceholderButtons {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let input = widgets::toolbar_button(ui, "插入输入文件", INSERT_BUTTON_WIDTH);
        ui.add_space(INSERT_BUTTON_GAP);
        let output = widgets::toolbar_button(ui, "插入输出文件", INSERT_BUTTON_WIDTH);
        ui.add_space(INSERT_BUTTON_GAP);
        let clear = widgets::danger_button(ui, "清空");
        InsertPlaceholderButtons {
            input,
            output,
            clear,
        }
    })
    .inner
}

/// 在「完全自己写」文本框的光标处插入占位符；取不到光标时追加到末尾。
fn insert_at_cursor(ui: &egui::Ui, edit_id: egui::Id, buffer: &mut String, text: &str) {
    let cursor = egui::widgets::text_edit::TextEditState::load(ui.ctx(), edit_id)
        .and_then(|state| state.cursor.char_range())
        .map_or_else(|| buffer.chars().count(), |range| range.primary.index.0);
    let new_cursor = insert_at_char_index(buffer, cursor, text);
    if let Some(mut state) = egui::widgets::text_edit::TextEditState::load(ui.ctx(), edit_id) {
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(new_cursor),
            )));
        state.store(ui.ctx(), edit_id);
    }
    ui.ctx().memory_mut(|memory| memory.request_focus(edit_id));
}

/// 在字符下标处插入文本，返回插入后应放置的光标字符位置（超出范围按末尾处理）。
fn insert_at_char_index(buffer: &mut String, char_index: usize, text: &str) -> usize {
    let char_index = char_index.min(buffer.chars().count());
    let byte_index = buffer
        .char_indices()
        .nth(char_index)
        .map_or(buffer.len(), |(byte_index, _)| byte_index);
    buffer.insert_str(byte_index, text);
    char_index + text.chars().count()
}

// ---------------------------------------------------------------------------
// 调试数据与标签页状态
// ---------------------------------------------------------------------------

/// 调试演示数据：仅在 `FFMPEGFREEUI_RS_DEMO_PRESET=1` 且四组参数均为空时填充。
fn seed_demo(state: &mut AppState) {
    if std::env::var_os(DEMO_ENV).is_none() {
        return;
    }
    let preset = &mut state.preset;
    if !preset.custom_video_params.is_empty()
        || !preset.custom_audio_params.is_empty()
        || !preset.custom_leading_params.is_empty()
        || !preset.custom_before_input_params.is_empty()
        || !preset.custom_after_params.is_empty()
        || !preset.custom_trailing_params.is_empty()
        || !preset.custom_full_command.is_empty()
    {
        return;
    }
    preset.custom_video_params = "-profile:v high -level 4.1".to_owned();
    preset.custom_audio_params = "-b:a 192k -ac 2".to_owned();
    preset.custom_leading_params = "-threads 8".to_owned();
    preset.custom_before_input_params = "-itsoffset 0.5 -i 附加输入.mkv".to_owned();
    preset.custom_after_params = "-movflags +faststart".to_owned();
    preset.custom_trailing_params = "-report".to_owned();
    preset.custom_full_command =
        "-hide_banner -y -i <InputFile> -c:v libsvtav1 -crf 32 <OutputFile>".to_owned();
}

fn load_tab(ui: &egui::Ui) -> CustomTab {
    if let Some(tab) = ui.data_mut(|data| data.get_temp::<CustomTab>(egui::Id::unique(TAB_ID))) {
        return tab;
    }
    // 演示/截图模式可用 FFMPEGFREEUI_RS_DEMO_TAB 指定初始子页（正常用户不受影响）。
    if std::env::var_os(DEMO_ENV).is_some()
        && let Ok(tab) = std::env::var("FFMPEGFREEUI_RS_DEMO_TAB")
    {
        let tab = match tab.trim().to_ascii_lowercase().as_str() {
            "stream" => CustomTab::Stream,
            "positional" => CustomTab::Positional,
            "full" => CustomTab::Full,
            _ => CustomTab::Help,
        };
        return tab;
    }
    CustomTab::Help
}

fn store_tab(ui: &egui::Ui, tab: CustomTab) {
    ui.data_mut(|data| data.insert_temp(egui::Id::unique(TAB_ID), tab));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::preset::overview::render_overview;

    fn overview_text(preset: &PresetV6) -> String {
        render_overview(preset, true)
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn placeholder_list_covers_3fui_documented_strings() {
        assert_eq!(PLACEHOLDERS.len(), 7);
        let placeholders: Vec<&str> = PLACEHOLDERS.iter().map(|(name, _)| *name).collect();
        assert!(placeholders.contains(&"<InputFile>"));
        assert!(placeholders.contains(&"<InputFileWithOutExtension>"));
        assert!(placeholders.contains(&"<InputFilePath>"));
        assert!(placeholders.contains(&"<InputFileName>"));
        assert!(placeholders.contains(&"<InputFileNameWithOutExtension>"));
        assert!(placeholders.contains(&"<\\InputFileWithOutExtension>"));
        assert!(placeholders.contains(&"<\\InputFilePath>"));
        for (name, description) in PLACEHOLDERS {
            assert!(name.starts_with('<') && name.ends_with('>'));
            assert!(!description.is_empty());
        }
        assert_eq!(PLACEHOLDERS[0].1, "表示输入文件完整路径");
        assert_eq!(
            PLACEHOLDERS[1].1,
            "表示不包含后缀的输入文件路径，注意点号也是算在后缀里的"
        );
    }

    #[test]
    fn help_text_restores_3fui_markdown_sections() {
        assert_eq!(HELP_INTRO.len(), 2);
        assert!(HELP_INTRO[1].contains("各种细分领域和深度专业人士"));
        assert_eq!(
            HELP_CAUTION,
            [
                "所有换行都不会生效",
                "区分大小写",
                "不会对路径增加引号，请自行处理"
            ]
        );
        assert_eq!(
            HELP_OTHER,
            "实际上这些字符串写在其他任何地方都能生效，不过没必要那样做就是了"
        );
    }

    #[test]
    fn positional_descriptions_match_3fui() {
        assert_eq!(POSITIONAL_FIELDS.len(), 4);
        assert_eq!(
            POSITIONAL_FIELDS
                .iter()
                .map(|field| field.title)
                .collect::<Vec<_>>(),
            vec!["开头参数", "之前参数", "之后参数", "最后参数"]
        );
        assert_eq!(
            POSITIONAL_FIELDS[0].description,
            "拼接在输入文件之前（ffmpeg 之后，-i 之前）"
        );
        assert_eq!(
            POSITIONAL_FIELDS[1].description,
            "拼接在第一个 -i 的文件之后，通常用来导入更多文件"
        );
        assert_eq!(
            POSITIONAL_FIELDS[2].description,
            "拼接在输出文件之前，在前面所有参数之后"
        );
        assert_eq!(
            POSITIONAL_FIELDS[3].description,
            "拼接在输出文件之后，也就是最末尾的位置"
        );
    }

    #[test]
    fn insert_at_char_index_handles_middle_end_and_clamping() {
        let mut text = String::from("abc");
        // 中间。
        let cursor = insert_at_char_index(&mut text, 1, "<X>");
        assert_eq!(text, "a<X>bc");
        assert_eq!(cursor, 4);
        // 末尾。
        let cursor = insert_at_char_index(&mut text, usize::MAX, "<Y>");
        assert_eq!(text, "a<X>bc<Y>");
        assert_eq!(cursor, text.chars().count());
        // 中文按字符而非字节。
        let mut text = String::from("输入输出");
        let cursor = insert_at_char_index(&mut text, 2, "<I>");
        assert_eq!(text, "输入<I>输出");
        assert_eq!(cursor, 5);
    }

    #[test]
    fn positional_presets_feed_parameter_overview() {
        let preset = PresetV6 {
            custom_leading_params: "-threads 8".to_owned(),
            custom_before_input_params: "-i 附加输入.mkv".to_owned(),
            custom_video_params: "-profile:v high".to_owned(),
            custom_audio_params: "-b:a 192k".to_owned(),
            custom_after_params: "-movflags +faststart".to_owned(),
            custom_trailing_params: "-report".to_owned(),
            ..PresetV6::default()
        };
        let text = overview_text(&preset);
        for expected in [
            "自定义开头参数：-threads 8",
            "自定义之前参数：-i 附加输入.mkv",
            "自定义视频参数：-profile:v high",
            "自定义音频参数：-b:a 192k",
            "自定义之后参数：-movflags +faststart",
            "自定义最后参数：-report",
        ] {
            assert!(text.contains(expected), "缺少 {expected}：{text}");
        }

        let preset = PresetV6 {
            custom_full_command: "-i <InputFile> -c:v libsvtav1 -crf 32 <OutputFile>".to_owned(),
            ..PresetV6::default()
        };
        let text = overview_text(&preset);
        assert!(
            text.contains("正在使用完全自己写参数模式，其他参数均不会生效"),
            "{text}"
        );
        assert!(text.contains("完全自己写参数：-i <InputFile>"), "{text}");
    }

    #[test]
    fn renders_custom_args_page_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-custom-args-ui-test")),
            Settings::default(),
        );
        state.preset.custom_after_params = "-movflags +faststart".to_owned();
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

    /// 子页顺序与 3FUI `ModernTabControl1` 一致：
    /// 自定义参数说明 | 流自定义参数 | 在位置插入参数 | 完全自己写（分隔符不计）。
    #[test]
    fn sub_tab_order_matches_3fui_tab_control() {
        assert_eq!(
            CustomTab::ALL.map(CustomTab::label),
            [
                "自定义参数说明",
                "流自定义参数",
                "在位置插入参数",
                "完全自己写"
            ]
        );
    }

    /// 插入按钮行：输入(200) → 输出(200) 同行，清空在最后（本实现补充）。
    #[test]
    fn insert_buttons_match_3fui_widths_and_order() {
        let ctx = egui::Context::default();
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut buttons = None;
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(800.0, 200.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| buttons = Some(insert_placeholder_buttons(ui)),
                );
            });
            output.textures_delta.clear();
        }
        let buttons = buttons.expect("插入按钮行应渲染");
        for (label, response) in [
            ("插入输入文件", &buttons.input),
            ("插入输出文件", &buttons.output),
        ] {
            assert!(
                (response.rect.width() - INSERT_BUTTON_WIDTH).abs() <= 1.5,
                "{label} 宽度应为 200，实际 {}",
                response.rect.width()
            );
        }
        assert!(
            (buttons.output.rect.center().y - buttons.input.rect.center().y).abs() <= 2.0,
            "两个插入按钮应同行"
        );
        assert!(
            buttons.input.rect.left() < buttons.output.rect.left(),
            "插入输入文件应在插入输出文件左侧（3FUI Panel5 顺序）"
        );
        assert!(
            buttons.clear.rect.left() > buttons.output.rect.right(),
            "清空应在插入按钮之后"
        );
        assert_eq!(INSERT_BUTTON_GAP, 11.0);
    }
}
