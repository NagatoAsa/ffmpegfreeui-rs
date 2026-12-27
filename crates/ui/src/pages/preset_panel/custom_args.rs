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

use super::inline_text::{self, HEADING_NOTE_GAP, NamedAccent, Piece};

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

/// 参数面板 Markdown 阅读区共用的行内代码圆角（约 3）。
pub(super) const MD_INLINE_CODE_RADIUS: u8 = 3;
/// 行内代码左右内边距（3FUI Designer / LakeUI 行为规格：约 5）。
pub(super) const MD_INLINE_CODE_PAD_X: i8 = 5;
/// 行内代码上下内边距（约 3）。
pub(super) const MD_INLINE_CODE_PAD_Y: i8 = 3;
/// 围栏代码块圆角。
pub(super) const MD_CODE_BLOCK_RADIUS: u8 = 4;
/// 围栏代码块左右内边距（约 7）。
pub(super) const MD_CODE_BLOCK_PAD_X: i8 = 7;
/// 围栏代码块上下内边距（约 5）。
pub(super) const MD_CODE_BLOCK_PAD_Y: i8 = 5;
/// H2 约 16pt（10pt × 1.6，按本主题 10pt≈13.3 逻辑像素换算为约 21.3）。
pub(super) const MD_H2_SIZE: f32 = 21.3;
/// H3 比正文大一档，仍保持克制的层级（约 12pt）。
pub(super) const MD_H3_SIZE: f32 = 16.0;

/// 自定义参数说明与章节教程共用的 Markdown 角色色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MarkdownStyle {
    /// 正文（深色 Silver / 浅色主题正文）。
    pub(super) body: egui::Color32,
    /// `**粗体**` 与表头的强调色（egui 的 strong 语义为更醒目的前景色）。
    pub(super) strong: egui::Color32,
    /// 行内代码前景：深色为鲑橙 RGB(206,145,120)，浅色为可读的深暖棕。
    pub(super) inline_code_fg: egui::Color32,
    /// 行内代码底：深色为不透明 #242424，浅色为柔和暖灰。
    pub(super) inline_code_bg: egui::Color32,
    /// `[!CAUTION]` 标题与左侧竖条。
    pub(super) caution: egui::Color32,
    /// 引用/警示正文。
    pub(super) quote: egui::Color32,
    /// 围栏代码块前景（等宽 Silver / 浅色深灰）。
    pub(super) code_block_fg: egui::Color32,
    /// 围栏代码块底（深色近似 #363636 上叠 RGBA(0,0,0,120) 的 #1D1D1D）。
    pub(super) code_block_bg: egui::Color32,
}

/// 按当前主题选择 Markdown 语义色；浅色保留相同角色并保证正文对比度。
pub(super) fn markdown_style(theme: &crate::theme::Theme) -> MarkdownStyle {
    if theme.is_light() {
        MarkdownStyle {
            body: theme.text,
            strong: egui::Color32::from_rgb(25, 29, 34),
            inline_code_fg: egui::Color32::from_rgb(158, 82, 49),
            inline_code_bg: egui::Color32::from_rgb(243, 237, 232),
            caution: egui::Color32::from_rgb(180, 54, 46),
            quote: egui::Color32::from_rgb(74, 80, 86),
            code_block_fg: egui::Color32::from_rgb(42, 45, 48),
            code_block_bg: egui::Color32::from_rgb(232, 237, 242),
        }
    } else {
        MarkdownStyle {
            body: theme.text,
            strong: theme.text_strong,
            inline_code_fg: egui::Color32::from_rgb(206, 145, 120),
            inline_code_bg: egui::Color32::from_rgb(36, 36, 36),
            caution: egui::Color32::from_rgb(229, 83, 75),
            quote: egui::Color32::from_rgb(160, 160, 160),
            code_block_fg: egui::Color32::from_rgb(192, 192, 192),
            code_block_bg: egui::Color32::from_rgb(29, 29, 29),
        }
    }
}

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
    let style = markdown_style(&theme);
    widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(20))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add_space(8.0);
            help_heading(ui, &theme, "通配字符串说明");
            for line in HELP_INTRO {
                widgets::wrapped_label(ui, line, style.body, theme.font_body);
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
                            .color(style.caution),
                    );
                    for line in HELP_CAUTION {
                        widgets::wrapped_label(ui, line, style.quote, theme.font_body);
                    }
                });
            });
            let bar = egui::Rect::from_min_max(
                egui::pos2(start.x, start.y + 2.0),
                egui::pos2(start.x + 3.0, block.response.rect.bottom() - 2.0),
            );
            ui.painter()
                .rect_filled(bar, egui::CornerRadius::same(1), style.caution);
            ui.add_space(14.0);

            help_heading(ui, &theme, "全部通配字符串");
            for (placeholder, description) in PLACEHOLDERS {
                ui.add_space(4.0);
                inline_code_pill(ui, &theme, &style, placeholder);
                ui.add_space(3.0);
                widgets::wrapped_label(ui, description, style.body, theme.font_body);
                ui.add_space(5.0);
            }

            help_heading(ui, &theme, "其他");
            widgets::wrapped_label(ui, HELP_OTHER, style.body, theme.font_body);
            ui.add_space(8.0);
        });
}

/// 行内代码药丸：普通正文字体 + 鲑橙字 + 不透明深底 + 小圆角与 5/3 内边距。
fn inline_code_pill(
    ui: &mut egui::Ui,
    theme: &crate::theme::Theme,
    style: &MarkdownStyle,
    text: &str,
) -> egui::Response {
    egui::Frame::NONE
        .fill(style.inline_code_bg)
        .corner_radius(egui::CornerRadius::same(MD_INLINE_CODE_RADIUS))
        .inner_margin(egui::Margin::symmetric(
            MD_INLINE_CODE_PAD_X,
            MD_INLINE_CODE_PAD_Y,
        ))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(text)
                        .font(egui::FontId::proportional(theme.font_body))
                        .color(style.inline_code_fg),
                )
                .selectable(true),
            )
        })
        .inner
}

fn help_heading(ui: &mut egui::Ui, theme: &crate::theme::Theme, text: &str) {
    let style = markdown_style(theme);
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .size(MD_H2_SIZE)
                .strong()
                .color(style.body),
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
    let warning_color = inline_text::named(&theme, NamedAccent::IndianRed);
    let placeholder_color = inline_text::named(&theme, NamedAccent::YellowGreen);
    widgets::param_flat_card(ui, |ui| {
        inline_text::rich_line(
            ui,
            vec![
                Piece::heading("完全自己写", theme.text, &theme),
                Piece::body(
                    "使用此模式时，其他所有参数全都不生效！",
                    warning_color,
                    &theme,
                )
                .with_gap(HEADING_NOTE_GAP),
            ],
        )
        .on_hover_text("警告：其他所有参数都不会参与命令生成");
        inline_text::rich_line(
            ui,
            vec![
                Piece::body("不要包含开头的 ffmpeg；用 ", theme.text_secondary, &theme)
                    .with_size(theme.font_small),
                Piece::body("<InputFile>", placeholder_color, &theme).with_size(theme.font_small),
                Piece::body(" 表示输入文件、", theme.text_secondary, &theme)
                    .with_size(theme.font_small),
                Piece::body("<OutputFile>", placeholder_color, &theme).with_size(theme.font_small),
                Piece::body(
                    " 表示输出文件；不会自动写引号，注意区分大小写，可直接用下方按钮在光标处插入。",
                    theme.text_secondary,
                    &theme,
                )
                .with_size(theme.font_small),
            ],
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

/// 调试演示数据：仅在 `FFMPEGFREEUI_RS_DEMO_PRESET=1` 且四组参数均为空时填充（仅桌面）。
fn seed_demo(state: &mut AppState) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = state;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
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
}

fn load_tab(ui: &egui::Ui) -> CustomTab {
    if let Some(tab) = ui.data_mut(|data| data.get_temp::<CustomTab>(egui::Id::unique(TAB_ID))) {
        return tab;
    }
    // 演示/截图模式可用 FFMPEGFREEUI_RS_DEMO_TAB 指定初始子页（正常用户不受影响；仅桌面）。
    #[cfg(not(target_arch = "wasm32"))]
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

    fn collect_text_shapes(output: &egui::FullOutput, out: &mut Vec<egui::epaint::TextShape>) {
        fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::TextShape>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.clone()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, out);
        }
    }

    fn collect_rect_shapes(output: &egui::FullOutput, out: &mut Vec<egui::epaint::RectShape>) {
        fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
            match shape {
                egui::Shape::Rect(rect) => out.push(rect.clone()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, out);
        }
    }

    fn render_help_for_audit(
        dark: bool,
    ) -> (Vec<egui::epaint::TextShape>, Vec<egui::epaint::RectShape>) {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        if dark {
            crate::theme::Theme::dark().apply(&ctx, 1.0);
        } else {
            crate::theme::Theme::light().apply(&ctx, 1.0);
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(920.0, 2200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(920.0, 2200.0),
                    egui::Layout::top_down(egui::Align::Min),
                    help_tab,
                );
            });
            texts.clear();
            rects.clear();
            collect_text_shapes(&output, &mut texts);
            collect_rect_shapes(&output, &mut rects);
            output.textures_delta.clear();
        }
        (texts, rects)
    }

    #[test]
    fn help_markdown_inline_code_uses_proportional_salmon_small_rounded_pill() {
        let (texts, rects) = render_help_for_audit(true);
        let code = texts
            .iter()
            .find(|text| text.galley.text() == "<InputFile>")
            .expect("应渲染 <InputFile> 行内代码");
        let format = &code.galley.job.sections[0].format;
        assert_eq!(format.font_id.family, egui::FontFamily::Proportional);
        assert!((format.font_id.size - crate::theme::Theme::dark().font_body).abs() < 0.01);
        assert_eq!(format.color, egui::Color32::from_rgb(206, 145, 120));

        let center = code.pos + code.galley.size() * 0.5;
        let pill = rects
            .iter()
            .filter(|rect| {
                rect.fill == egui::Color32::from_rgb(36, 36, 36)
                    && rect.rect.expand(1.0).contains(center)
            })
            .min_by(|a, b| {
                (a.rect.width() * a.rect.height())
                    .partial_cmp(&(b.rect.width() * b.rect.height()))
                    .expect("有限面积")
            })
            .expect("行内代码应有 #242424 不透明底");
        assert_eq!(pill.fill.a(), 255);
        assert_eq!(pill.corner_radius, egui::CornerRadius::same(3));
        let left = code.pos.x - pill.rect.left();
        let right = pill.rect.right() - (code.pos.x + code.galley.size().x);
        let top = code.pos.y - pill.rect.top();
        let bottom = pill.rect.bottom() - (code.pos.y + code.galley.size().y);
        assert!((left - 5.0).abs() <= 1.0, "左内边距 {left}");
        assert!((right - 5.0).abs() <= 1.0, "右内边距 {right}");
        assert!((top - 3.0).abs() <= 1.0, "上内边距 {top}");
        assert!((bottom - 3.0).abs() <= 1.0, "下内边距 {bottom}");
    }

    #[test]
    fn help_markdown_caution_and_headings_match_3fui_tones_and_scale() {
        let (texts, rects) = render_help_for_audit(true);
        let caution = texts
            .iter()
            .find(|text| text.galley.text() == "Caution")
            .expect("Caution 标题");
        let caution_format = &caution.galley.job.sections[0].format;
        assert_eq!(caution_format.color, egui::Color32::from_rgb(229, 83, 75));
        assert!((caution_format.font_id.size - crate::theme::Theme::dark().font_body).abs() < 0.01);
        let quote = texts
            .iter()
            .find(|text| text.galley.text() == "所有换行都不会生效")
            .expect("引用正文");
        assert_eq!(
            quote.galley.job.sections[0].format.color,
            egui::Color32::from_rgb(160, 160, 160)
        );
        assert!(
            rects.iter().any(|rect| {
                rect.fill == egui::Color32::from_rgb(229, 83, 75)
                    && (rect.rect.width() - 3.0).abs() <= 0.1
                    && rect.rect.height() > 20.0
            }),
            "引用左侧应有 3px Caution 色竖条"
        );
        let heading = texts
            .iter()
            .find(|text| text.galley.text() == "通配字符串说明")
            .expect("H2 标题");
        let heading_format = &heading.galley.job.sections[0].format;
        assert!(
            (heading_format.font_id.size - 21.3).abs() <= 0.2,
            "H2 应约 21.3 逻辑像素（16pt），实际 {}",
            heading_format.font_id.size
        );
        assert_eq!(heading_format.color, crate::theme::Theme::dark().text);
        let body = texts
            .iter()
            .find(|text| text.galley.text().starts_with("界面交互提供的需求有限"))
            .expect("正文");
        assert_eq!(
            body.galley.job.sections[0].format.color,
            crate::theme::Theme::dark().text
        );
    }

    #[test]
    fn help_markdown_light_theme_uses_readable_inline_code_variant() {
        let (texts, rects) = render_help_for_audit(false);
        let light = crate::theme::Theme::light();
        let style = markdown_style(&light);
        assert_ne!(style.inline_code_bg, egui::Color32::from_rgb(36, 36, 36));
        assert_eq!(style.inline_code_bg.a(), 255);
        let code = texts
            .iter()
            .find(|text| text.galley.text() == "<InputFile>")
            .expect("浅色主题应渲染 <InputFile>");
        let format = &code.galley.job.sections[0].format;
        assert_eq!(format.font_id.family, egui::FontFamily::Proportional);
        assert_eq!(format.color, style.inline_code_fg);
        let center = code.pos + code.galley.size() * 0.5;
        let pill = rects
            .iter()
            .filter(|rect| {
                rect.fill == style.inline_code_bg && rect.rect.expand(1.0).contains(center)
            })
            .min_by(|a, b| {
                (a.rect.width() * a.rect.height())
                    .partial_cmp(&(b.rect.width() * b.rect.height()))
                    .expect("有限面积")
            })
            .expect("浅色主题应保留行内代码底");
        assert_eq!(pill.corner_radius, egui::CornerRadius::same(3));

        let linear = |value: u8| {
            let channel = f32::from(value) / 255.0;
            if channel <= 0.03928 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        };
        let luminance = |color: egui::Color32| {
            0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
        };
        let fg = luminance(style.inline_code_fg);
        let bg = luminance(style.inline_code_bg);
        let ratio = (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05);
        assert!(ratio >= 4.5, "浅色行内代码对比度不足：{ratio:.2}");
    }

    fn render_full_command_page_for_audit(
        theme: crate::theme::Theme,
        width: f32,
    ) -> Vec<egui::epaint::TextShape> {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-full-command-audit-{width}-{}",
                theme.is_light()
            ))),
            Settings::default(),
        );
        state.theme = theme;
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::unique(TAB_ID), CustomTab::Full);
        });
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 1400.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 1400.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts.clear();
            collect_text_shapes(&output, &mut texts);
            output.textures_delta.clear();
        }
        texts
    }

    fn shape_sections(
        text: &egui::epaint::TextShape,
    ) -> Vec<(&str, &egui::epaint::text::TextFormat, f32)> {
        use egui::epaint::text::ByteRangeExt;
        let job = &text.galley.job;
        job.sections
            .iter()
            .map(|section| {
                (
                    &job.text[section.byte_range.as_usize()],
                    &section.format,
                    section.leading_space,
                )
            })
            .collect()
    }

    fn contrast_ratio(foreground: egui::Color32, background: egui::Color32) -> f32 {
        let linear = |value: u8| {
            let channel = f32::from(value) / 255.0;
            if channel <= 0.03928 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        };
        let luminance = |color: egui::Color32| {
            0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
        };
        let fg = luminance(foreground);
        let bg = luminance(background);
        (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05)
    }

    #[test]
    fn full_command_heading_warning_uses_indian_red_inline_and_wraps_cleanly() {
        const TITLE: &str = "完全自己写";
        const WARNING: &str = "使用此模式时，其他所有参数全都不生效！";
        const HEADING: &str = "完全自己写使用此模式时，其他所有参数全都不生效！";
        for theme in [crate::theme::Theme::dark(), crate::theme::Theme::light()] {
            let texts = render_full_command_page_for_audit(theme, 920.0);
            let heading = texts
                .iter()
                .find(|text| text.galley.text() == HEADING)
                .unwrap_or_else(|| {
                    panic!(
                        "完全自己写页应渲染标题+警告富文本（浅色={}）：{:?}",
                        theme.is_light(),
                        texts
                            .iter()
                            .map(|text| text.galley.text().to_owned())
                            .collect::<Vec<_>>()
                    )
                });
            let sections = shape_sections(heading);
            assert_eq!(sections.len(), 2);
            assert_eq!(sections[0].0, TITLE);
            assert_eq!(sections[1].0, WARNING);
            assert_eq!(sections[0].1.color, theme.text);
            let indian_red = super::super::inline_text::named(
                &theme,
                super::super::inline_text::NamedAccent::IndianRed,
            );
            assert_eq!(sections[1].1.color, indian_red);
            assert_eq!(
                sections[1].1.color,
                if theme.is_light() {
                    egui::Color32::from_rgb(163, 58, 58)
                } else {
                    egui::Color32::from_rgb(205, 92, 92)
                }
            );
            assert!((sections[0].1.font_id.size - theme.font_section).abs() < 0.01);
            assert!((sections[1].1.font_id.size - theme.font_body).abs() < 0.01);
            assert!((sections[1].2 - super::super::inline_text::HEADING_NOTE_GAP).abs() < 0.01);
            let warning_contrast = contrast_ratio(indian_red, theme.bg);
            assert!(
                warning_contrast >= if theme.is_light() { 4.5 } else { 3.0 },
                "{}主题警告对比度不足：{warning_contrast:.2}",
                if theme.is_light() { "浅色" } else { "深色" }
            );
            assert_eq!(heading.galley.rows.len(), 1, "宽窗应标题与警告同行");
            let row = &heading.galley.rows[0];
            let title_chars = TITLE.chars().count();
            let title_last = &row.glyphs[title_chars - 1];
            let warning_first = &row.glyphs[title_chars];
            assert_eq!(warning_first.chr, '使');
            assert!(
                warning_first.pos.x - title_last.max_x()
                    >= super::super::inline_text::HEADING_NOTE_GAP - 1.0,
                "标题与警告之间应保留 10px 间隔"
            );

            let narrow = render_full_command_page_for_audit(theme, 320.0);
            let wrapped = narrow
                .iter()
                .find(|text| text.galley.text() == HEADING)
                .expect("窄窗应完整保留标题+警告");
            assert!(wrapped.galley.rows.len() >= 2, "窄窗应合理换行");
            assert!(!wrapped.galley.elided, "窄窗不得省略警告文本");
            let joined: String = wrapped.galley.rows.iter().map(|row| row.text()).collect();
            assert_eq!(joined, HEADING);
            assert!(
                wrapped.galley.rows.iter().all(|row| row.pos.x.abs() <= 0.5),
                "换行后各行应共用左轴：{:?}",
                wrapped
                    .galley
                    .rows
                    .iter()
                    .map(|row| row.pos.x)
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn full_command_note_highlights_placeholders_yellow_green_and_rest_gray() {
        const NOTE: &str = "不要包含开头的 ffmpeg；用 <InputFile> 表示输入文件、<OutputFile> 表示输出文件；不会自动写引号，注意区分大小写，可直接用下方按钮在光标处插入。";
        let expected_texts = [
            "不要包含开头的 ffmpeg；用 ",
            "<InputFile>",
            " 表示输入文件、",
            "<OutputFile>",
            " 表示输出文件；不会自动写引号，注意区分大小写，可直接用下方按钮在光标处插入。",
        ];
        for theme in [crate::theme::Theme::dark(), crate::theme::Theme::light()] {
            let texts = render_full_command_page_for_audit(theme, 920.0);
            let note = texts
                .iter()
                .find(|text| text.galley.text() == NOTE)
                .expect("应渲染完整基线说明");
            let sections = shape_sections(note);
            let yellow_green = super::super::inline_text::named(
                &theme,
                super::super::inline_text::NamedAccent::YellowGreen,
            );
            assert_eq!(
                sections
                    .iter()
                    .map(|(text, _, _)| *text)
                    .collect::<Vec<_>>(),
                expected_texts
            );
            for (index, (_, format, _)) in sections.iter().enumerate() {
                assert!((format.font_id.size - theme.font_small).abs() < 0.01);
                assert_eq!(format.font_id.family, egui::FontFamily::Proportional);
                if matches!(index, 1 | 3) {
                    assert_eq!(format.color, yellow_green);
                    assert_eq!(
                        format.color,
                        if theme.is_light() {
                            egui::Color32::from_rgb(63, 107, 0)
                        } else {
                            egui::Color32::from_rgb(154, 205, 50)
                        }
                    );
                } else {
                    assert_eq!(format.color, theme.text_secondary);
                }
            }
            let placeholder_contrast = contrast_ratio(yellow_green, theme.bg);
            assert!(
                placeholder_contrast >= 4.5,
                "{}主题占位符对比度不足：{placeholder_contrast:.2}",
                if theme.is_light() { "浅色" } else { "深色" }
            );
        }
    }
}
