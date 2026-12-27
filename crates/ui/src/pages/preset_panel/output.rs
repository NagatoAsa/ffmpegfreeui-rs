//! 输出文件设置：后缀、输出参数使用方法、输出位置、自动命名与时间戳保留。
//!
//! 选项表/文案逐项对齐 3FUI 6.5.2：
//! - `Form_v6_参数面板_输出文件设置.Designer.vb`（后缀菜单、下拉项、water 文本、HCL 提示）；
//! - `Form_v6_参数面板_输出文件设置.vb:148-151`（MP4 索引前置仅在 `.mp4` 时可用）；
//! - `Form_v6_参数面板_预设管理.Designer.vb:262-278`（「额外保存输出位置」在预设管理页，
//!   输出页不再提供该复选框）。
//!
//! 已知移植差异：3FUI 的「选择后缀」是分组右键菜单（视频/音频/图片/常用容器），egui 用
//! 嵌套菜单实现同一份分组列表；输出位置/子文件夹起始点是可编辑下拉（首项语义保留），
//! 浏览动作仍调用系统文件夹选择器。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::{AutoNamingOption, OutputFileParamUsage};

use crate::events::UiCommand;
#[cfg(target_arch = "wasm32")]
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
use crate::pages::preset_panel::combo_labeled_field;
use crate::pages::preset_panel::prefixed_field;
use crate::state::AppState;
use crate::widgets;
use crate::widgets::RowLabel;

/// 3FUI「视频」后缀菜单（`Form_v6_参数面板_输出文件设置.vb:58-68`，值含点）。
pub const VIDEO_SUFFIXES: [&str; 11] = [
    ".mp4", ".mkv", ".flv", ".mov", ".webm", ".m2ts", ".wmv", ".avi", ".rmvb", ".ts", ".3gp",
];

/// 3FUI「音频」后缀菜单（`.vb:70-80`，值含点）。
pub const AUDIO_SUFFIXES: [&str; 11] = [
    ".mp3", ".aac", ".opus", ".m4a", ".wav", ".flac", ".alac", ".aiff", ".ac3", ".ogg", ".mka",
];

/// 3FUI「图片」后缀菜单（`.vb:82-90`，值含点）。
pub const IMAGE_SUFFIXES: [&str; 9] = [
    ".png", ".jpg", ".jpeg", ".jxl", ".webp", ".avif", ".bmp", ".gif", ".ico",
];

/// 3FUI 后缀菜单「常用容器」组(`.vb:97-99`)。
pub const COMMON_SUFFIXES: [&str; 2] = [".mp4", ".mkv"];

/// 起始点常驻标签（上游 `PrefixText` 语义）。
const STRUCTURE_ROOT_LABEL: &str = "保留子文件夹结构的起始点";

/// Web：输出目录/起始点的远端目录选择器（媒体根已有目录；不创建目录）。
#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
struct PendingOutputPicker {
    picker: Option<FilePicker>,
    target: OutputPickTarget,
}

#[cfg(target_arch = "wasm32")]
impl Default for PendingOutputPicker {
    fn default() -> Self {
        Self {
            picker: None,
            target: OutputPickTarget::Location,
        }
    }
}

/// Web 目录选择目标。
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputPickTarget {
    Location,
    StructureRoot,
}

#[cfg(target_arch = "wasm32")]
fn output_picker_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-output-folder-picker")
}

/// 每帧驱动远端目录选择器（媒体根内已有目录；无 mkdir）；确认后写回预设字段。
#[cfg(target_arch = "wasm32")]
fn poll_output_picker(state: &mut AppState, ctx: &egui::Context) {
    let pending = ctx.data_mut(|data| data.remove_temp::<PendingOutputPicker>(output_picker_id()));
    let Some(mut pending) = pending else {
        return;
    };
    let Some(mut picker) = pending.picker.take() else {
        return;
    };
    match picker.show(ctx, &state.theme) {
        FilePickerAction::Open => {
            pending.picker = Some(picker);
            ctx.data_mut(|data| data.insert_temp(output_picker_id(), pending));
        }
        FilePickerAction::Cancelled => {}
        FilePickerAction::Confirmed(outcome) => {
            if let Some(path) = outcome.paths.into_iter().next() {
                let value = path.to_string_lossy().into_owned();
                match pending.target {
                    OutputPickTarget::Location => {
                        state.preset.output_location = value;
                        state.preset_modified = true;
                    }
                    OutputPickTarget::StructureRoot => {
                        state.preset.output_location_structure_root = value;
                        state.preset_modified = true;
                    }
                }
            }
        }
    }
}

fn record_output_anchor(name: &str, rect: egui::Rect) {
    #[cfg(feature = "e2e")]
    crate::e2e::record_control(name, rect);
    #[cfg(not(feature = "e2e"))]
    let _ = (name, rect);
}

/// 起始点输入框水印（说明这是输入文件路径的一部分）。
const STRUCTURE_ROOT_WATER: &str = "这是输入文件路径的一部分";

/// 起始点说明（用途、适用条件与右键清空）。
const STRUCTURE_ROOT_TOOLTIP: &str = "这是输入文件路径的一部分：从输入文件所在目录开始截取，保留其下的子文件夹结构。仅在输出目录选择自定义目录时有效；切回「输出到原目录」会清空。右键点击输入框可直接清空。";

/// 3FUI 6.6.8 `Panel1`：选择后缀按钮 100 + 后缀输入框 100 + 输出模式下拉填满剩余。
const SUFFIX_BUTTON_WIDTH: f32 = 100.0;
const SUFFIX_FIELD_WIDTH: f32 = 100.0;
/// 3FUI `MCB_自动命名方式` 与三个文本输入框宽 350。
const NAMING_CONTROL_WIDTH: f32 = 350.0;
/// 后缀菜单项文字相对 hover 高亮框左缘的内边距（对应 3FUI `ItemPadding.Left = 10`）。
const SUFFIX_MENU_ITEM_PADDING_X: f32 = 10.0;
/// 后缀菜单项高度（3FUI `ItemHeight = 28`）。
const SUFFIX_MENU_ITEM_HEIGHT: f32 = 28.0;
/// 后缀菜单项圆角（3FUI `HoverRadius = 5`）。
const SUFFIX_MENU_ITEM_RADIUS: u8 = 5;
/// 后缀菜单外边距（3FUI `MenuPadding = 10`）。
const SUFFIX_MENU_MARGIN: i8 = 10;

/// 测试用：后缀行（选择后缀/后缀/输出模式）与 MP4 复选框矩形。
#[cfg(test)]
pub(crate) static TEST_SUFFIX_ROW_RECTS: std::sync::Mutex<Vec<(&'static str, egui::Rect)>> =
    std::sync::Mutex::new(Vec::new());
#[cfg(test)]
pub(crate) static TEST_MP4_CHECKBOX_RECT: std::sync::Mutex<Option<egui::Rect>> =
    std::sync::Mutex::new(None);

/// 当前行剩余可见宽度：以滚动视口右边界裁剪，避免把滚动内容撑宽导致水平越界。
fn remaining_visible_width(ui: &egui::Ui) -> f32 {
    // 以当前 Ui 的 `max_rect` 右缘为硬上限：页面/卡片内边距与滚动槽已在父 Ui 的
    // max_rect 中扣除；`clip_rect` 仍是窗口级裁剪矩形（不随 Frame 内边距收缩），
    // 直接用它会把宽控件画进页面右内边距，贴到窗口右缘。
    let safe_right = ui.max_rect().right();
    (safe_right - ui.cursor().left() - 2.0).max(0.0)
}

/// 行尾 ⓘ 图标预留宽度（`info_icon` 14 + 间距 8）。
const INFO_ICON_RESERVE: f32 = 22.0;

/// 3FUI 42px 参数行：行内并排多列（间距 10；窄窗自动换行，不撑出视口）。
fn multi_column_row(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    let theme = crate::theme::current(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        // 行内「标签 → 控件」与「控件 → 标签」统一走 token（此前写死 10）。
        ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
        ui.set_min_height(theme.row_height);
        add_contents(ui);
    });
}

/// 自动命名方式下拉选项（值 → 中文显示）。
///
/// 显示文本逐字取自 `Form_v6_参数面板_输出文件设置.Designer.vb:445-457`；
/// 序列化名由 core 的 `AutoNamingOption` 成员名决定；UI 显示文本按原文。
#[must_use]
pub fn auto_naming_options() -> Vec<(String, String)> {
    const DISPLAY_NAMES: [(AutoNamingOption, &str); 13] = [
        (AutoNamingOption::Disabled, "不使用自动命名（危险）"),
        (
            AutoNamingOption::AppendIncrementTimestamp,
            "附加 _递增时间戳（默认）",
        ),
        (AutoNamingOption::AppendIncrementNumber, "附加 ~递增数字"),
        (AutoNamingOption::AppendCompat, "附加兼容后缀"),
        (
            AutoNamingOption::CommonEncodeAppendEncoderAndQuality,
            "常规压片，附加编码器和质量参数",
        ),
        (AutoNamingOption::AppendRandom8Digits, "附加 _随机8位数字"),
        (AutoNamingOption::AppendRandom8Letters, "附加 _随机8位字母"),
        (
            AutoNamingOption::AppendRandom8Alnum,
            "附加 _随机8位数字和字母组合",
        ),
        (AutoNamingOption::AppendRandom16Digits, "附加 _随机16位数字"),
        (
            AutoNamingOption::AppendRandom16Letters,
            "附加 _随机16位字母",
        ),
        (
            AutoNamingOption::AppendRandom16Alnum,
            "附加 _随机16位数字和字母组合",
        ),
        (
            AutoNamingOption::Append2DigitSequence,
            "附加 2 位结尾递增序号",
        ),
        (
            AutoNamingOption::Append3DigitSequence,
            "附加 3 位结尾递增序号",
        ),
    ];
    DISPLAY_NAMES
        .into_iter()
        .map(|(option, label)| (option.as_i32().to_string(), label.to_owned()))
        .collect()
}

/// 输出参数使用方法下拉选项（逐字对齐 Designer:647-649）。
#[must_use]
pub fn output_usage_options() -> Vec<(String, String)> {
    [
        (
            OutputFileParamUsage::Normal,
            "常规模式：正常附加输出文件参数",
        ),
        (
            OutputFileParamUsage::NoAttach,
            "[高危] 特殊用途：不附加输出文件参数",
        ),
        (
            OutputFileParamUsage::DeclareDiscardOutput,
            "[高危] 特殊用途：附加丢弃输出文件参数",
        ),
    ]
    .into_iter()
    .map(|(usage, label)| (usage.as_i32().to_string(), label.to_owned()))
    .collect()
}

/// 后缀是否为 mp4（3FUI `.vb:150`：`Trim.ToLowerInvariant` 后比较；
/// 本实现额外容忍用户输入不带点的 `mp4`，便于启用勾选框）。
#[must_use]
pub fn container_is_mp4(container: &str) -> bool {
    let trimmed = container.trim();
    trimmed
        .strip_prefix('.')
        .unwrap_or(trimmed)
        .eq_ignore_ascii_case("mp4")
}

/// 「选择后缀」分组菜单（`MB_选择后缀` 点击行为，`.vb:192-195`）。
///
/// 返回是否选中了某个后缀（写入 `current`）。
fn suffix_menu_button(ui: &mut egui::Ui, current: &mut String) -> bool {
    let mut changed = false;
    let theme = crate::theme::current(ui.ctx());
    // 菜单样式复用共享 3FUI 菜单配置：保留 10px 左内边距、项高 28、圆角 5、
    // 悬停/按下灰 α60/α80 与菜单外边距 10（子菜单继承同一配置）。
    let menu_config = crate::components::menu::styled_menu_config(
        &theme,
        crate::components::menu::MenuStyle {
            margin: SUFFIX_MENU_MARGIN,
            item_padding_x: SUFFIX_MENU_ITEM_PADDING_X,
            item_height: SUFFIX_MENU_ITEM_HEIGHT,
            item_radius: SUFFIX_MENU_ITEM_RADIUS,
            item_spacing_y: 0.0,
        },
    );
    let (_menu_button_response, _) = egui::containers::menu::MenuButton::new("选择后缀")
        .config(menu_config)
        .ui(ui, |ui| {
            ui.set_min_width(180.0);
            ui.add_enabled(
                false,
                egui::Label::new(egui::RichText::new("全部分类").small()),
            );
            for (label, suffixes) in [
                ("视频", &VIDEO_SUFFIXES[..]),
                ("音频", &AUDIO_SUFFIXES[..]),
                ("图片", &IMAGE_SUFFIXES[..]),
            ] {
                ui.menu_button(label, |ui| {
                    ui.set_min_width(120.0);
                    for suffix in suffixes {
                        if ui.button(*suffix).clicked() {
                            *current = (*suffix).to_owned();
                            changed = true;
                            ui.close();
                        }
                    }
                });
            }
            ui.separator();
            ui.add_enabled(
                false,
                egui::Label::new(egui::RichText::new("常用容器").small()),
            );
            for suffix in COMMON_SUFFIXES {
                if ui.button(suffix).clicked() {
                    *current = suffix.to_owned();
                    changed = true;
                    ui.close();
                }
            }
        });
    #[cfg(test)]
    if crate::layout_probe::is_enabled()
        && let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock()
    {
        slot.push(("选择后缀", _menu_button_response.rect));
    }
    changed
}

/// 输出文件设置页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    #[cfg(target_arch = "wasm32")]
    poll_output_picker(state, ui.ctx());
    #[cfg(test)]
    if crate::layout_probe::is_enabled() {
        if let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock() {
            slot.clear();
        }
        if let Ok(mut slot) = TEST_MP4_CHECKBOX_RECT.lock() {
            *slot = None;
        }
    }
    // 3FUI 在保存面板时自动置位 `运行时使用输出位置`（`预设区段_输出解码编码_v6.vb:143-154`），
    // UI 没有勾选框；这里按输出位置是否非空同步该运行时标志，并只读展示状态。
    state.preset.runtime_use_output_location = !state.preset.output_location.trim().is_empty();

    widgets::page_scroll(ui, "param-output", |ui| {
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(
                ui,
                "后缀和位置",
                "输出目录默认不会保存到预设中，需要额外打开保存开关",
            );
            ui.add_space(2.0);

            // 3FUI `Panel1` 一行：选择后缀(100)→ 后缀(100)→ 输出模式（填满剩余）。
            multi_column_row(ui, |ui| {
                let mut container = state.preset.output_container.clone();
                let mut changed = false;
                ui.allocate_ui_with_layout(
                    egui::vec2(SUFFIX_BUTTON_WIDTH, theme.row_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        changed = suffix_menu_button(ui, &mut container);
                    },
                );
                let response = widgets::text_field(
                    ui,
                    "output-container",
                    &mut container,
                    "后缀",
                    SUFFIX_FIELD_WIDTH,
                );
                record_output_anchor("param.output_container", response.rect);
                #[cfg(test)]
                if crate::layout_probe::is_enabled()
                    && let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock()
                {
                    slot.push(("后缀", response.rect));
                }
                if response.changed() {
                    changed = true;
                }
                if changed {
                    state.preset.output_container = container;
                    state.preset_modified = true;
                }
                let options = output_usage_options();
                let selected_value = state.preset.output_file_param_usage.as_i32().to_string();
                let mut selected = options
                    .iter()
                    .find(|(value, _)| *value == selected_value)
                    .map(|(_, label)| label.clone())
                    .unwrap_or(selected_value);
                let labels: Vec<&str> = options.iter().map(|(_, label)| label.as_str()).collect();
                let width = remaining_visible_width(ui);
                let response = ui
                    .scope(|ui| {
                        // 输出模式当前值较长：局部收紧最大宽并启用截断，窄窗下省略超长值，
                        // 不把带前缀的整条下拉撑出页面右安全区。
                        ui.set_max_width(width.max(80.0));
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                        prefixed_field::prefixed_select(
                            ui,
                            "output-param-usage",
                            "输出模式",
                            theme.tone_warning,
                            &mut selected,
                            &labels,
                            width,
                            None,
                        )
                    })
                    .inner;
                #[cfg(test)]
                if crate::layout_probe::is_enabled()
                    && let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock()
                {
                    slot.push(("输出模式", response.response.rect));
                }
                if response.changed
                    && let Some(index) = labels.iter().position(|label| *label == selected.as_str())
                {
                    state.preset.output_file_param_usage =
                        OutputFileParamUsage::from_i32(index as i32);
                    state.preset_modified = true;
                }
            });

            // 3FUI `MCK_MP4索引前置`：无标签行，勾选框文本即标题；仅在 `.mp4` 时可用。
            // 上游是 32 高紧凑行（复选框 22 高），不套 42 高「标签 + 控件」行。
            let mp4_enabled = container_is_mp4(&state.preset.output_container);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(mp4_enabled, |ui| {
                    let response = widgets::param_checkbox(
                        ui,
                        "MP4 索引前置 / 快速启动",
                        &mut state.preset.output_mp4_faststart,
                    );
                    #[cfg(test)]
                    if crate::layout_probe::is_enabled()
                        && let Ok(mut slot) = TEST_MP4_CHECKBOX_RECT.lock()
                    {
                        *slot = Some(response.rect);
                    }
                    if response.changed() {
                        state.preset_modified = true;
                    }
                });
            });

            let mut location = state.preset.output_location.clone();
            let options = ["输出到原目录".to_owned(), "浏览 ...".to_owned()];
            let response = prefixed_field::prefixed_editable(
                ui,
                "output-location",
                "输出目录",
                theme.tone_warning,
                &mut location,
                &options,
                remaining_visible_width(ui),
                "输出到原目录",
            );
            let browse_output = response.changed && location == "浏览 ...";
            record_output_anchor("param.output_location", response.response.rect);
            #[cfg(target_arch = "wasm32")]
            if browse_output {
                let picker =
                    FilePicker::new(FilePickerMode::OpenFolder, FilePicker::default_start_dir());
                ui.ctx().data_mut(|data| {
                    data.insert_temp(
                        output_picker_id(),
                        PendingOutputPicker {
                            picker: Some(picker),
                            target: OutputPickTarget::Location,
                        },
                    );
                });
                ui.ctx().request_repaint();
            }
            if let Some(paths) = crate::native_picker::pick_paths(
                ui.ctx(),
                egui::Id::unique("preset-output-location"),
                crate::native_picker::FallbackPickKind::Folder,
                "选择输出位置",
                &[],
                None,
                None,
                browse_output,
            ) && let Some(path) = paths.into_iter().next()
            {
                state.preset.output_location = path.to_string_lossy().into_owned();
                state.preset_modified = true;
            }
            if response.changed {
                if location == "输出到原目录" {
                    state.preset.output_location.clear();
                    // 3FUI `.vb:170-171`：选「输出到原目录」时清空子文件夹起始点。
                    state.preset.output_location_structure_root.clear();
                    state.preset_modified = true;
                } else if location == "浏览 ..." {
                    // 浏览由统一选择器入口处理（桌面系统对话框/内置回退）。
                } else {
                    state.preset.output_location = location;
                    state.preset_modified = true;
                }
            }

            // 只读状态（3FUI 无勾选框；该标志由保存逻辑自动置位）。
            let location = state.preset.output_location.trim();
            let status = if location.is_empty() {
                "运行时使用输出位置：未设置（输出到输入文件所在目录）".to_owned()
            } else {
                format!("运行时使用输出位置：{location}（保存预设时自动设置，无需勾选）")
            };
            ui.add_space(2.0);
            widgets::wrapped_label(ui, status, theme.text_secondary, theme.font_small);

            let structure_root_note = widgets::wrapped_label(
                ui,
                "要保留子文件夹结构时设置起始点；仅在输出目录选择自定义目录时有效，右键点击可清空",
                theme.text_secondary,
                theme.font_small,
            );
            structure_root_note.on_hover_text(STRUCTURE_ROOT_TOOLTIP);
            let root_width = (remaining_visible_width(ui) - INFO_ICON_RESERVE).max(0.0);
            let response = ui
                .horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
                    let mut root = state.preset.output_location_structure_root.clone();
                    let options = ["浏览 ...".to_owned()];
                    let response = prefixed_field::prefixed_editable(
                        ui,
                        "output-location-root",
                        STRUCTURE_ROOT_LABEL,
                        theme.tone_move,
                        &mut root,
                        &options,
                        root_width,
                        STRUCTURE_ROOT_WATER,
                    );
                    widgets::info_icon(ui, STRUCTURE_ROOT_TOOLTIP);
                    let browse_root = response.changed && root == "浏览 ...";
                    record_output_anchor("param.output_structure_root", response.response.rect);
                    #[cfg(target_arch = "wasm32")]
                    if browse_root {
                        let picker = FilePicker::new(
                            FilePickerMode::OpenFolder,
                            FilePicker::default_start_dir(),
                        );
                        ui.ctx().data_mut(|data| {
                            data.insert_temp(
                                output_picker_id(),
                                PendingOutputPicker {
                                    picker: Some(picker),
                                    target: OutputPickTarget::StructureRoot,
                                },
                            );
                        });
                        ui.ctx().request_repaint();
                    }
                    if let Some(paths) = crate::native_picker::pick_paths(
                        ui.ctx(),
                        egui::Id::unique("preset-output-structure-root"),
                        crate::native_picker::FallbackPickKind::Folder,
                        "选择保留子文件夹结构的起始目录",
                        &[],
                        None,
                        None,
                        browse_root,
                    ) && let Some(path) = paths.into_iter().next()
                    {
                        state.preset.output_location_structure_root =
                            path.to_string_lossy().into_owned();
                        state.preset_modified = true;
                    }
                    if response.changed {
                        if root == "浏览 ..." {
                            // 浏览由统一选择器入口处理。
                        } else {
                            state.preset.output_location_structure_root = root;
                            state.preset_modified = true;
                        }
                    }
                    // 3FUI `.vb:211-213`：右键点击清空。
                    if response.response.secondary_clicked() {
                        state.preset.output_location_structure_root.clear();
                        state.preset_modified = true;
                    }
                    response
                })
                .inner;
            let _ = response.response.on_hover_text(STRUCTURE_ROOT_TOOLTIP);
        });
        ui.add_space(6.0);

        widgets::param_flat_card(ui, |ui| {
            super::inline_title_toned(
                ui,
                "命名方式",
                "新手请保持附加时间戳的自动命名以避免重大损失！",
                theme.tone_danger,
            );
            ui.add_space(2.0);

            widgets::labeled_row(ui, RowLabel::new("自动命名方式"), |ui| {
                let mut selected = state.preset.auto_naming_option.as_i32().to_string();
                let options = auto_naming_options();
                let width = NAMING_CONTROL_WIDTH.min(remaining_visible_width(ui));
                let response =
                    combo_labeled_field(ui, "auto-naming", &mut selected, &options, width, None);
                if response.changed
                    && let Ok(value) = selected.parse::<i32>()
                {
                    state.preset.auto_naming_option = AutoNamingOption::from_i32(value);
                    state.preset_modified = true;
                }
            });
            widgets::labeled_row(ui, RowLabel::new("开头文本"), |ui| {
                let width = NAMING_CONTROL_WIDTH.min(remaining_visible_width(ui));
                let response = widgets::text_field(
                    ui,
                    "naming-prefix",
                    &mut state.preset.naming_prefix_text,
                    "输出文件以什么开头",
                    width,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
            widgets::labeled_row(ui, RowLabel::new("替代文件名"), |ui| {
                let width = NAMING_CONTROL_WIDTH.min(remaining_visible_width(ui));
                let response = widgets::text_field(
                    ui,
                    "naming-replacement",
                    &mut state.preset.naming_replacement_text,
                    "不使用输入文件的名称，而是使用这里的",
                    width,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
            widgets::labeled_row(ui, RowLabel::new("结尾文本"), |ui| {
                let width = NAMING_CONTROL_WIDTH.min(remaining_visible_width(ui));
                let response = widgets::text_field(
                    ui,
                    "naming-suffix",
                    &mut state.preset.naming_suffix_text,
                    "输出文件以什么结尾",
                    width,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
        });
        ui.add_space(6.0);

        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(
                ui,
                "文件时间",
                "这些功能在任务结束时由本程序处理，与 ffmpeg 无关",
            );
            ui.horizontal_wrapped(|ui| {
                for (label, field) in [
                    ("保留创建时间", &mut state.preset.naming_keep_creation_time),
                    (
                        "保留修改时间",
                        &mut state.preset.naming_keep_modification_time,
                    ),
                    ("保留访问时间", &mut state.preset.naming_keep_access_time),
                ] {
                    let response = widgets::param_checkbox(ui, label, field);
                    if response.changed() {
                        state.preset_modified = true;
                    }
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    #[test]
    fn auto_naming_labels_match_3fui_designer() {
        let options = auto_naming_options();
        assert_eq!(options.len(), 13);
        assert_eq!(options[0].1, "不使用自动命名（危险）");
        assert_eq!(options[1].1, "附加 _递增时间戳（默认）");
        assert_eq!(options[2].1, "附加 ~递增数字");
        assert_eq!(options[3].1, "附加兼容后缀");
        assert_eq!(options[4].1, "常规压片，附加编码器和质量参数");
        assert_eq!(options[10].1, "附加 _随机16位数字和字母组合");
        assert_eq!(options[11].1, "附加 2 位结尾递增序号");
        assert_eq!(options[12].1, "附加 3 位结尾递增序号");
        // 值仍是 core 的 0..12（序列化名不变）。
        for (index, (value, _)) in options.iter().enumerate() {
            assert_eq!(value, &index.to_string());
        }
    }

    #[test]
    fn output_usage_labels_match_3fui_designer() {
        let options = output_usage_options();
        assert_eq!(
            options
                .iter()
                .map(|(_, label)| label.as_str())
                .collect::<Vec<_>>(),
            vec![
                "常规模式：正常附加输出文件参数",
                "[高危] 特殊用途：不附加输出文件参数",
                "[高危] 特殊用途：附加丢弃输出文件参数",
            ]
        );
    }

    #[test]
    fn suffix_groups_match_3fui_menu() {
        assert_eq!(VIDEO_SUFFIXES.len(), 11);
        assert_eq!(AUDIO_SUFFIXES.len(), 11);
        assert_eq!(IMAGE_SUFFIXES.len(), 9);
        assert_eq!(COMMON_SUFFIXES, [".mp4", ".mkv"]);

        assert_eq!(
            VIDEO_SUFFIXES,
            [
                ".mp4", ".mkv", ".flv", ".mov", ".webm", ".m2ts", ".wmv", ".avi", ".rmvb", ".ts",
                ".3gp"
            ]
        );
        assert_eq!(
            AUDIO_SUFFIXES,
            [
                ".mp3", ".aac", ".opus", ".m4a", ".wav", ".flac", ".alac", ".aiff", ".ac3", ".ogg",
                ".mka"
            ]
        );
        assert_eq!(
            IMAGE_SUFFIXES,
            [
                ".png", ".jpg", ".jpeg", ".jxl", ".webp", ".avif", ".bmp", ".gif", ".ico"
            ]
        );
        // 3FUI 原菜单不含 m4v；后缀值带点（保存/命令都按 `.mp4` 比较）。
        let all: Vec<&str> = VIDEO_SUFFIXES
            .into_iter()
            .chain(AUDIO_SUFFIXES)
            .chain(IMAGE_SUFFIXES)
            .collect();
        assert!(!all.contains(&".m4v"));
        assert!(all.iter().all(|suffix| suffix.starts_with('.')));
    }

    #[test]
    fn mp4_detection_is_trim_and_dot_insensitive() {
        for value in [".mp4", "mp4", " .MP4 ", "mp4 ", ".Mp4"] {
            assert!(container_is_mp4(value), "{value}");
        }
        for value in ["", ".mkv", "mp4x", "x.mp4"] {
            assert!(!container_is_mp4(value), "{value}");
        }
    }

    #[test]
    fn structure_root_copy_matches_spec() {
        // 常驻短标签 + “输入文件路径的一部分”语义 + 右键清空说明。
        assert_eq!(STRUCTURE_ROOT_LABEL, "保留子文件夹结构的起始点");
        assert_eq!(STRUCTURE_ROOT_WATER, "这是输入文件路径的一部分");
        assert!(STRUCTURE_ROOT_TOOLTIP.contains("输入文件路径的一部分"));
        assert!(STRUCTURE_ROOT_TOOLTIP.contains("自定义目录"));
        assert!(STRUCTURE_ROOT_TOOLTIP.contains("右键"));
    }

    /// 收集一帧中文本及其矩形（行对齐断言用）。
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
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    /// 收集一帧中文本、矩形与实际颜色（高光/说明色回归用）。
    fn collect_text_styles(output: &egui::FullOutput) -> Vec<(String, egui::Rect, egui::Color32)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect, egui::Color32)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    let job = &text.galley.job;
                    if job.sections.is_empty() {
                        out.push((
                            text.galley.text().to_owned(),
                            rect,
                            text.override_text_color.unwrap_or(text.fallback_color),
                        ));
                    } else {
                        // 富文本同行标题/说明合成一个 LayoutJob，颜色按 section 携带；
                        // 测试按 section 文本与颜色展开，便于逐段校验高光。
                        for section in &job.sections {
                            let range = section.byte_range.start.0..section.byte_range.end.0;
                            let slice = job.text.get(range).unwrap_or_default();
                            let color = text.override_text_color.unwrap_or(section.format.color);
                            out.push((slice.to_owned(), rect, color));
                        }
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    fn collect_rect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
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
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut rects);
        }
        rects
    }

    /// 串行化共享静态槽位的布局用例（cargo 测试默认并行，多个 render 会互相覆盖）。
    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 一帧的输出侧探针：文本位置 + 控件记录(kind, rect)。
    struct OutputProbe {
        rects: Vec<(String, egui::Rect)>,
        records: Vec<(String, egui::Rect)>,
        suffix_row: Vec<(&'static str, egui::Rect)>,
        mp4_checkbox: Option<egui::Rect>,
    }

    fn render_output_probe(container: &str) -> OutputProbe {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-output-layout-test")),
            Settings::default(),
        );
        state.preset.output_container = container.to_owned();
        state.preset.output_location = std::env::temp_dir().to_string_lossy().into_owned();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut probe = OutputProbe {
            rects: Vec::new(),
            records: Vec::new(),
            suffix_row: Vec::new(),
            mp4_checkbox: None,
        };
        let _guard = crate::layout_probe::enable();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| render(&mut state, ui, &cmd_tx));
            probe.rects = collect_text_rects(&output);
            probe.records = crate::layout_probe::take()
                .iter()
                .map(|record| (record.kind.to_owned(), record.rect))
                .collect();
            // 页面静态探针槽是进程级共享的，而 `layout_probe::enable()` 的全局锁在函数
            // 返回时释放；必须在仍持有该锁时快照，避免其它线程的跨页矩阵测试覆盖后再读。
            probe.suffix_row = TEST_SUFFIX_ROW_RECTS
                .lock()
                .map(|slot| slot.clone())
                .unwrap_or_default();
            probe.mp4_checkbox = TEST_MP4_CHECKBOX_RECT.lock().ok().and_then(|slot| *slot);
            output.textures_delta.clear();
        }
        probe
    }

    #[test]
    fn suffix_row_and_naming_widths_match_3fui_668() {
        let _guard = serial_guard();
        // 3FUI 6.6.8 `Panel1`：选择后缀(100)+ 后缀(100)+ 输出模式（填满）同一行；
        // 命名区下拉/输入框宽 350。
        assert_eq!((SUFFIX_BUTTON_WIDTH, SUFFIX_FIELD_WIDTH), (100.0, 100.0));
        assert_eq!(NAMING_CONTROL_WIDTH, 350.0);
        let probe = render_output_probe(".mp4");
        let texts: Vec<String> = probe.rects.iter().map(|(text, _)| text.clone()).collect();
        let records = &probe.records;
        let suffix = records
            .iter()
            .find(|(kind, _)| kind.as_str() == crate::layout_probe::KIND_TEXT_FIELD)
            .map(|(_, rect)| *rect)
            .expect("应记录后缀输入框");
        assert!(
            (suffix.width() - SUFFIX_FIELD_WIDTH).abs() < 1.0,
            "后缀输入框应为 100 宽，实际 {}",
            suffix.width()
        );
        let rects = &probe.suffix_row;
        let find = |needle: &str| -> egui::Rect {
            rects
                .iter()
                .find(|(name, _)| *name == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少后缀行控件「{needle}」：{rects:?}"))
        };
        let menu = find("选择后缀");
        let mode = find("输出模式");
        assert!(
            (menu.center().y - suffix.center().y).abs() < 8.0,
            "选择后缀按钮与后缀输入框应同处一行"
        );
        assert!(
            (mode.center().y - suffix.center().y).abs() < 8.0,
            "输出模式下拉与后缀输入框应同处一行"
        );
        assert!(menu.right() < suffix.left(), "按钮在后缀输入框左侧");
        assert!(suffix.right() < mode.left(), "输出模式在后缀输入框右侧");
        assert!(mode.width() > 200.0, "输出模式应填满剩余宽度");
        // 文本绘制顺序：选择后缀 → 输出模式。
        let pos = |needle: &str| texts.iter().position(|text| text.contains(needle)).unwrap();
        assert!(pos("选择后缀") < pos("输出模式"));
    }

    #[test]
    fn output_location_and_naming_controls_use_3fui_widths() {
        let _guard = serial_guard();
        let probe = render_output_probe(".mp4");
        let texts: Vec<String> = probe.rects.iter().map(|(text, _)| text.clone()).collect();
        let records = &probe.records;
        // 输出目录/起始点下拉为 Fill：宽于 480（3FUI 660 Fill，我方随内容区拉伸）。
        let mut combos: Vec<f32> = records
            .iter()
            .filter(|(kind, _)| kind.as_str() == crate::layout_probe::KIND_EDITABLE_COMBO)
            .map(|(_, rect)| rect.width())
            .collect();
        combos.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let widest = combos.last().copied().unwrap_or(0.0);
        assert!(
            widest > 480.0,
            "输出目录/起始点下拉应填满剩余宽度，实际 {widest}"
        );
        // 命名区三个输入框均 350。
        let naming: Vec<f32> = records
            .iter()
            .filter(|(kind, _)| kind.as_str() == crate::layout_probe::KIND_TEXT_FIELD)
            .map(|(_, rect)| rect.width())
            .filter(|width| (width - NAMING_CONTROL_WIDTH).abs() < 1.0)
            .collect();
        assert_eq!(naming.len(), 3, "开头/替代/结尾文本输入框应各 350 宽");
        for label in ["开头文本", "替代文件名", "结尾文本"] {
            assert!(
                texts.iter().any(|text| text.as_str() == label),
                "缺少「{label}」"
            );
        }
    }

    #[test]
    fn mp4_checkbox_is_compact_and_left_aligned() {
        let _guard = serial_guard();
        // 3FUI `ModernPanel2`：复选框行高 32、从行首开始，不套 42 高标签列。
        let probe = render_output_probe(".mp4");
        let checkbox = probe.mp4_checkbox.expect("应记录 MP4 复选框");
        assert!(
            checkbox.left() < 40.0,
            "复选框左边界应接近行首（实际 {}）",
            checkbox.left()
        );
        assert!(
            (checkbox.height() - 32.0).abs() < 6.0,
            "复选框行应紧凑（控件高 32），实际 {}",
            checkbox.height()
        );
    }

    #[test]
    fn renders_output_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-output-ui-test")),
            Settings::default(),
        );
        state.preset.output_container = ".mp4".to_owned();
        state.preset.output_mp4_faststart = true;
        state.preset.output_location = std::env::temp_dir().to_string_lossy().into_owned();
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
        assert!(state.preset.runtime_use_output_location);
    }

    /// 输出页内容右安全区：任意宽度下整行控件/行尾 ⓘ 均停在页内右 gutter 之前；
    /// 深/浅主题的高光语义色对齐原版命名色（深色 Orange/CornflowerBlue/IndianRed）。
    #[test]
    fn output_page_right_gutter_and_named_highlights() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let _guard = serial_guard();
        let render_at = |theme: crate::theme::Theme, width: f32| {
            let mut state = AppState::new(
                DataPaths::from_root(
                    std::env::temp_dir().join("ffmpegfreeui-rs-output-gutter-highlight-test"),
                ),
                Settings::default(),
            );
            state.theme = theme;
            state.preset.output_container = ".mp4".to_owned();
            state.preset.output_location = std::env::temp_dir().to_string_lossy().into_owned();
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            theme.apply(&ctx, 1.0);
            let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.label("预热");
            });
            warmup.textures_delta.clear();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 1200.0),
                )),
                ..egui::RawInput::default()
            };
            let _probe = crate::layout_probe::enable();
            let _ = crate::layout_probe::take();
            let mut texts = Vec::new();
            let mut records = Vec::new();
            for _ in 0..2 {
                let mut output = ctx.run_ui(input.clone(), |ui| {
                    ui.set_width(width);
                    render(&mut state, ui, &cmd_tx);
                });
                texts = collect_text_styles(&output);
                records = crate::layout_probe::take()
                    .iter()
                    .map(|record| {
                        (
                            record.kind.to_owned(),
                            record.label.clone(),
                            record.rect,
                            record.viewport,
                        )
                    })
                    .collect();
                output.textures_delta.clear();
            }
            let row_rects = TEST_SUFFIX_ROW_RECTS
                .lock()
                .map(|slot| slot.clone())
                .unwrap_or_default();
            (texts, records, row_rects)
        };
        let find_text = |texts: &[(String, egui::Rect, egui::Color32)], needle: &str| {
            texts
                .iter()
                .find(|(text, _, _)| text.trim() == needle)
                .cloned()
                .unwrap_or_else(|| panic!("缺少文本「{needle}」"))
        };
        let dark = crate::theme::Theme::dark();
        assert_eq!(dark.tone_warning, egui::Color32::from_rgb(255, 165, 0));
        assert_eq!(dark.tone_move, egui::Color32::from_rgb(100, 149, 237));
        assert_eq!(dark.tone_danger, egui::Color32::from_rgb(205, 92, 92));
        for (tag, theme, width) in [
            ("dark-wide", crate::theme::Theme::dark(), 740.0_f32),
            ("light-wide", crate::theme::Theme::light(), 740.0),
            ("dark-narrow", crate::theme::Theme::dark(), 420.0),
            ("light-narrow", crate::theme::Theme::light(), 420.0),
        ] {
            let (texts, records, row_rects) = render_at(theme, width);
            let (_, _, output_mode_color) = find_text(&texts, "输出模式");
            assert_eq!(
                output_mode_color, theme.tone_warning,
                "{tag}: 输出模式前缀应为 Orange/语义警告高光"
            );
            let (_, _, output_dir_color) = find_text(&texts, "输出目录");
            assert_eq!(
                output_dir_color, theme.tone_warning,
                "{tag}: 输出目录前缀应为 Orange/语义警告高光"
            );
            let (_, _, structure_color) = find_text(&texts, "保留子文件夹结构的起始点");
            assert_eq!(
                structure_color, theme.tone_move,
                "{tag}: 子文件夹起始点前缀应为 CornflowerBlue/语义移动高光"
            );
            let (_, _, naming_warning_color) =
                find_text(&texts, "新手请保持附加时间戳的自动命名以避免重大损失！");
            assert_eq!(
                naming_warning_color, theme.tone_danger,
                "{tag}: 命名方式警告应为 IndianRed/语义危险高光（不是 theme.error）"
            );
            let (_, _, title_color) = find_text(&texts, "后缀和位置");
            assert_eq!(title_color, theme.text, "{tag}: 分组标题应为主文字 Silver");
            let (_, _, desc_color) =
                find_text(&texts, "输出目录默认不会保存到预设中，需要额外打开保存开关");
            assert_eq!(
                desc_color, theme.text_description,
                "{tag}: 标题说明应为白 α120 说明色"
            );
            // U6：三个彩色前缀必须真正画在各自控件矩形内部（控件内 Prefix），
            // 不能再是排在控件左侧的外部标签。
            for (record_id, prefix, expected_color) in [
                ("output-param-usage", "输出模式", theme.tone_warning),
                ("output-location", "输出目录", theme.tone_warning),
                (
                    "output-location-root",
                    "保留子文件夹结构的起始点",
                    theme.tone_move,
                ),
            ] {
                let control = records
                    .iter()
                    .find(|(kind, label, _, _)| {
                        kind.as_str() == crate::layout_probe::KIND_EDITABLE_COMBO
                            && label.contains(record_id)
                    })
                    .map(|(_, _, rect, _)| *rect)
                    .unwrap_or_else(|| panic!("{tag}: 缺少前缀控件 {record_id} 的矩形记录"));
                let (_, prefix_rect, prefix_color) = find_text(&texts, prefix);
                assert_eq!(
                    prefix_color, expected_color,
                    "{tag}: 控件内前缀「{prefix}」应使用语义高光色"
                );
                assert!(
                    control.contains(prefix_rect.center()),
                    "{tag}: 前缀「{prefix}」必须位于 {record_id} 控件内部（control={control:?}, prefix={prefix_rect:?}）"
                );
                assert!(
                    prefix_rect.left() > control.left() + 2.0
                        && prefix_rect.left() < control.right() - 10.0,
                    "{tag}: 前缀「{prefix}」应内嵌在控件左侧且有内边距（control={control:?}, prefix={prefix_rect:?}）"
                );
            }
            assert!(
                !records.iter().any(|(kind, label, _, _)| {
                    kind.as_str() == crate::layout_probe::KIND_LABELED_ROW
                        && (label.contains("输出目录")
                            || label.contains("保留子文件夹结构的起始点"))
                }),
                "{tag}: 输出目录/起始点不应再作为外部 labeled_row 标签渲染"
            );

            // 内容右缘：不应越过滚动视口右缘（直接 render 无外层 20 margin）；与滚动条的
            // 间距由全局 `bar_inner_margin` 统一提供，不再有本页手工右 gutter。
            // `labeled_row` 的响应矩形是整行透明命中区（受 ScrollArea 内容 Ui 宽度影响），
            // 不代表可见内容；验收量测实际可见控件 + 行尾 ⓘ。
            let visible_records: Vec<_> = records
                .iter()
                .filter(|(kind, _, _, _)| kind.as_str() != crate::layout_probe::KIND_LABELED_ROW)
                .collect();
            let max_right = visible_records
                .iter()
                .map(|(_, _, rect, _)| rect.right())
                .fold(0.0_f32, f32::max)
                .max(
                    row_rects
                        .iter()
                        .map(|(_, rect)| rect.right())
                        .fold(0.0_f32, f32::max),
                );
            let info_right = texts
                .iter()
                .find(|(text, _, _)| text == "i")
                .map(|(_, rect, _)| rect.right())
                .unwrap_or(0.0);
            let limit = width - 2.0;
            let offenders: Vec<_> = visible_records
                .iter()
                .filter(|(_, _, rect, _)| rect.right() > limit + 0.75)
                .collect();
            assert!(
                max_right <= limit + 0.75,
                "{tag}: 控件最右 {max_right:.2} 应止于内容右界 {limit:.2} 之前（宽度 {width}，越界项={offenders:?}）"
            );
            assert!(
                info_right <= limit + 0.75,
                "{tag}: 行尾 ⓘ 最右 {info_right:.2} 应止于内容右界 {limit:.2} 之前"
            );
            // 窄窗关键行仍在一行并保持最小可用宽度，不因 gutter 被压成 0。
            let mode = row_rects
                .iter()
                .find(|(name, _)| *name == "输出模式")
                .map(|(_, rect)| *rect)
                .expect("应记录输出模式矩形");
            assert!(
                mode.width() >= 120.0,
                "{tag}: 窄窗下输出模式仍应有可用宽度，实际 {:.1}",
                mode.width()
            );
        }
    }

    /// 后缀菜单鼠标 hover：项目/hover 高亮框左内边距 ≥10px，项高 28、圆角 5、灰 α60；
    /// 子菜单项（视频 → .mp4）与顶层直接项（常用容器 → .mkv）都生效；深/浅主题一致；
    /// 外层「选择后缀」按钮文字保持同一 10px 左内边距（当前值/菜单文字视觉对齐）。
    #[test]
    fn suffix_menu_hover_items_keep_padding_and_geometry_in_both_themes() {
        let _guard = serial_guard();
        for theme in [crate::theme::Theme::dark(), crate::theme::Theme::light()] {
            let mut theme = theme;
            theme.animations = false;
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            theme.apply(&ctx, 1.0);
            let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.label("预热");
            });
            warmup.textures_delta.clear();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 760.0));
            let _probe = crate::layout_probe::enable();
            if let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock() {
                slot.clear();
            }
            let mut current = ".mp4".to_owned();
            let run = |events: Vec<egui::Event>,
                       current: &mut String,
                       slot: &std::sync::Mutex<Vec<(&'static str, egui::Rect)>>|
             -> egui::FullOutput {
                if let Ok(mut records) = slot.lock() {
                    records.clear();
                }
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..egui::RawInput::default()
                    },
                    |ui| {
                        ui.set_min_width(760.0);
                        let _ = suffix_menu_button(ui, current);
                    },
                );
                output.textures_delta.clear();
                output
            };
            let press = |pos: egui::Pos2| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            };
            let release = |pos: egui::Pos2| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            };
            let slot = &TEST_SUFFIX_ROW_RECTS;

            let first = run(Vec::new(), &mut current, slot);
            let outer_button = TEST_SUFFIX_ROW_RECTS
                .lock()
                .ok()
                .and_then(|records| {
                    records
                        .iter()
                        .find(|(name, _)| *name == "选择后缀")
                        .map(|(_, rect)| *rect)
                })
                .expect("应记录选择后缀按钮矩形");
            let first_texts = collect_text_rects(&first);
            let outer_text = first_texts
                .iter()
                .find(|(text, _)| text == "选择后缀")
                .map(|(_, rect)| *rect)
                .expect("应绘制选择后缀按钮文字");
            let outer_inset = outer_text.left() - outer_button.left();
            assert!(
                outer_inset >= 9.0,
                "当前值按钮文字左内边距应保留（约 10px），实际 {outer_inset:.2}"
            );

            // 真实指针点击打开主菜单，并让弹层完成布局。
            let center = outer_button.center();
            let _ = run(vec![egui::Event::PointerMoved(center)], &mut current, slot);
            let _ = run(vec![press(center)], &mut current, slot);
            let _ = run(vec![release(center)], &mut current, slot);
            let _ = run(Vec::new(), &mut current, slot);
            let opened = run(Vec::new(), &mut current, slot);
            let opened_texts = collect_text_rects(&opened);
            let video_rect = opened_texts
                .iter()
                .find(|(text, _)| text == "视频")
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| {
                    panic!(
                        "主菜单应显示「视频」子菜单项，实际文本：{:?}",
                        opened_texts.iter().map(|(t, _)| t).collect::<Vec<_>>()
                    )
                });
            let video_center = video_rect.center();
            let _ = run(
                vec![egui::Event::PointerMoved(video_center)],
                &mut current,
                slot,
            );
            // 悬停打开子菜单（可能需要一帧布局）。
            let _ = run(Vec::new(), &mut current, slot);
            let submenu_open = run(Vec::new(), &mut current, slot);
            let submenu_texts = collect_text_rects(&submenu_open);
            let mut mp4_candidates: Vec<egui::Rect> = submenu_texts
                .iter()
                .filter(|(text, _)| text == ".mp4")
                .map(|(_, rect)| *rect)
                .collect();
            mp4_candidates.sort_by(|a, b| a.left().partial_cmp(&b.left()).unwrap());
            let submenu_mp4 = *mp4_candidates.last().expect("视频子菜单应包含 .mp4 项");
            assert!(
                mp4_candidates.len() >= 2,
                "主菜单常用容器与视频子菜单应同时显示 .mp4（实际 {} 处）",
                mp4_candidates.len()
            );
            let _ = run(
                vec![egui::Event::PointerMoved(submenu_mp4.center())],
                &mut current,
                slot,
            );
            let hovered_sub = run(Vec::new(), &mut current, slot);
            let sub_texts = collect_text_rects(&hovered_sub);
            let sub_mp4_rect = sub_texts
                .iter()
                .filter(|(text, _)| text == ".mp4")
                .map(|(_, rect)| *rect)
                .max_by(|a, b| a.left().partial_cmp(&b.left()).unwrap())
                .expect("悬停帧应仍绘制子菜单 .mp4");
            let sub_rects = collect_rect_shapes(&hovered_sub);
            let containing_shapes: Vec<(egui::Rect, egui::Color32, egui::CornerRadius)> = sub_rects
                .iter()
                .filter(|shape| shape.rect.contains(sub_mp4_rect.center()))
                .map(|shape| (shape.rect, shape.fill, shape.corner_radius))
                .collect();
            let sub_hover = sub_rects
                .iter()
                .find(|shape| {
                    shape.fill == theme.control_surface_hover
                        && shape.rect.contains(sub_mp4_rect.center())
                })
                .unwrap_or_else(|| {
                    panic!(
                        "悬停视频子菜单 .mp4 应绘制 control_surface_hover 高亮框（theme={}，期望 fill={:?}，text={sub_mp4_rect:?}，包含该点的矩形={containing_shapes:?}）",
                        if theme.is_light() { "light" } else { "dark" },
                        theme.control_surface_hover
                    )
                });
            assert!(
                (sub_hover.rect.height() - 28.0).abs() <= 1.0,
                "菜单项高应为 28，实际 {:.2}: {:?}",
                sub_hover.rect.height(),
                sub_hover.rect
            );
            assert_eq!(
                sub_hover.corner_radius,
                egui::CornerRadius::same(5),
                "菜单项 hover 圆角应为 5"
            );
            let left_inset = sub_mp4_rect.left() - sub_hover.rect.left();
            assert!(
                (9.0..=11.5).contains(&left_inset),
                "子菜单项文字左内边距应约 10px，实际 {left_inset:.2}（text={sub_mp4_rect:?}, hover={:?}）",
                sub_hover.rect
            );
            assert!(
                sub_hover.rect.right() - sub_mp4_rect.right() >= 9.0,
                "子菜单项文字右侧也应保留合理内边距"
            );
            assert!(
                sub_mp4_rect.top() - sub_hover.rect.top() >= 4.0
                    && sub_hover.rect.bottom() - sub_mp4_rect.bottom() >= 4.0,
                "菜单项文字上下不应贴住高亮框"
            );

            // 顶层直接项「常用容器 → .mkv」（无子菜单）也走同一局部菜单样式。
            let mkv_rect = sub_texts
                .iter()
                .filter(|(text, _)| text == ".mkv")
                .map(|(_, rect)| *rect)
                .min_by(|a, b| a.left().partial_cmp(&b.left()).unwrap())
                .unwrap_or_else(|| panic!("主菜单应包含常用容器 .mkv"));
            let _ = run(
                vec![egui::Event::PointerMoved(mkv_rect.center())],
                &mut current,
                slot,
            );
            let _ = run(Vec::new(), &mut current, slot);
            let hovered_direct = run(Vec::new(), &mut current, slot);
            let direct_texts = collect_text_rects(&hovered_direct);
            let mkv_now = direct_texts
                .iter()
                .filter(|(text, _)| text == ".mkv")
                .map(|(_, rect)| *rect)
                .min_by(|a, b| a.left().partial_cmp(&b.left()).unwrap())
                .expect("悬停帧应仍绘制顶层 .mkv");
            let direct_hover = collect_rect_shapes(&hovered_direct)
                .into_iter()
                .find(|shape| {
                    shape.fill == theme.control_surface_hover
                        && shape.rect.contains(mkv_now.center())
                })
                .unwrap_or_else(|| panic!("悬停常用容器直接项应绘制 hover 高亮框"));
            let direct_inset = mkv_now.left() - direct_hover.rect.left();
            assert!(
                (9.0..=11.5).contains(&direct_inset),
                "直接项文字左内边距应约 10px，实际 {direct_inset:.2}（text={mkv_now:?}, hover={:?}）",
                direct_hover.rect
            );
            assert!(
                (direct_hover.rect.height() - 28.0).abs() <= 1.0,
                "直接项高应为 28，实际 {:.2}",
                direct_hover.rect.height()
            );
            assert_eq!(direct_hover.corner_radius, egui::CornerRadius::same(5));
            assert!(
                (outer_inset - direct_inset).abs() <= 1.5,
                "当前值按钮文字与弹出菜单项文字应采用同一左内边距：outer={outer_inset:.2}, item={direct_inset:.2}"
            );
        }
    }

    /// 用户反馈：输出目录下拉弹层越过控件/窗口右边界。真实点击箭头展开弹层后量测：
    /// 弹层背景、候选项文字/悬浮背景都位于控件右缘与窗口安全区内；选择后关闭并清空值。
    #[test]
    fn output_location_popup_stays_inside_control_and_viewport() {
        let _guard = serial_guard();
        for (tag, base_theme, width, height) in [
            (
                "dark-1200x700",
                crate::theme::Theme::dark(),
                1200.0_f32,
                700.0_f32,
            ),
            (
                "light-1200x700",
                crate::theme::Theme::light(),
                1200.0,
                700.0,
            ),
            ("dark-narrow-420", crate::theme::Theme::dark(), 420.0, 700.0),
        ] {
            let mut theme = base_theme;
            theme.animations = false;
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            theme.apply(&ctx, 1.0);
            let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.label("预热");
            });
            warmup.textures_delta.clear();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
            let state_root =
                std::env::temp_dir().join("ffmpegfreeui-rs-output-popup-geometry-test");
            let mut state = AppState::new(
                ffmpegfreeui_rs_core::settings::DataPaths::from_root(state_root),
                ffmpegfreeui_rs_core::settings::Settings::default(),
            );
            state.theme = theme;
            state.preset.output_location = "D:\\已有输出目录".to_owned();
            state.preset.output_location_structure_root = "D:\\已有起始点".to_owned();
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
            let _probe = crate::layout_probe::enable();
            let frame =
                |events: Vec<egui::Event>,
                 state: &mut AppState|
                 -> (egui::FullOutput, Vec<crate::layout_probe::ControlRecord>) {
                    let input = egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..egui::RawInput::default()
                    };
                    let mut output = ctx.run_ui(input, |ui| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(20)))
                            .show(ui, |ui| render(state, ui, &cmd_tx));
                    });
                    output.textures_delta.clear();
                    let records = crate::layout_probe::take();
                    (output, records)
                };
            let press = |pos: egui::Pos2| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            };
            let release = |pos: egui::Pos2| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            };
            let _ = frame(Vec::new(), &mut state);
            let (_, records) = frame(Vec::new(), &mut state);
            let control = records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_EDITABLE_COMBO
                        && record.label.contains("output-location")
                })
                .map(|record| record.rect)
                .unwrap_or_else(|| panic!("{tag}: 应记录输出目录控件矩形"));
            let arrow = egui::pos2(control.right() - 14.0, control.center().y);
            let _ = frame(vec![egui::Event::PointerMoved(arrow)], &mut state);
            let _ = frame(vec![press(arrow)], &mut state);
            let _ = frame(vec![release(arrow)], &mut state);
            let _ = frame(Vec::new(), &mut state);
            let (opened, _) = frame(Vec::new(), &mut state);
            let popup_texts: Vec<(String, egui::Rect)> = collect_text_rects(&opened)
                .into_iter()
                .filter(|(_, rect)| rect.top() >= control.bottom() - 1.0)
                .collect();
            let option_rect = |needle: &str| {
                popup_texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| {
                        panic!(
                            "{tag}: 弹层应显示选项「{needle}」，control={control:?}，弹层文本={popup_texts:?}"
                        )
                    })
            };
            let first_option = option_rect("输出到原目录");
            let second_option = option_rect("浏览 ...");
            let rect_shapes = collect_rect_shapes(&opened);
            let popup_rect = rect_shapes
                .iter()
                .filter(|shape| {
                    shape.blur_width == 0.0
                        && shape.rect.top() >= control.bottom() - 1.0
                        && shape.rect.contains(first_option.center())
                        && shape.rect.contains(second_option.center())
                })
                .min_by(|a, b| {
                    a.rect
                        .area()
                        .partial_cmp(&b.rect.area())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|shape| shape.rect)
                .unwrap_or_else(|| {
                    panic!("{tag}: 应找到包含两个选项的弹层背景矩形，control={control:?}")
                });
            let layer_candidates: Vec<_> = rect_shapes
                .iter()
                .filter(|shape| {
                    shape.blur_width == 0.0 && shape.rect.top() >= control.bottom() - 1.0
                })
                .map(|shape| (shape.rect, shape.fill, shape.stroke, shape.corner_radius))
                .collect();
            // 菜单不越过控件右缘/窗口右安全区，也不越过左侧窗口边界。
            assert!(
                popup_rect.right() <= control.right() + 0.75,
                "{tag}: 弹层右缘 {:.2} 不得越过控件右缘 {:.2}（popup={popup_rect:?}, control={control:?}, options={:?}/{:?}, candidates={layer_candidates:?}）",
                popup_rect.right(),
                control.right(),
                first_option,
                second_option
            );
            assert!(
                popup_rect.right() <= screen.right() - 2.0 + 0.75,
                "{tag}: 弹层右缘 {:.2} 应止于滚动视口右缘内（直接 render 无外层页边距；screen={screen:?}）",
                popup_rect.right()
            );
            assert!(
                popup_rect.left() >= screen.left() + 8.0 - 0.75
                    && popup_rect.left() >= control.left() - 0.75,
                "{tag}: 弹层左缘 {:.2} 不得越过窗口左边/控件左缘 {:.2}（popup={popup_rect:?}）",
                popup_rect.left(),
                control.left()
            );
            for (label, text_rect) in [("输出到原目录", first_option), ("浏览 ...", second_option)]
            {
                assert!(
                    popup_rect.contains(text_rect.center())
                        && text_rect.left() >= popup_rect.left() + 4.0
                        && text_rect.right() <= popup_rect.right() - 4.0,
                    "{tag}: 选项「{label}」文字 {text_rect:?} 应位于弹层 {popup_rect:?} 内且不贴边"
                );
                assert!(
                    text_rect.right() <= control.right() - 4.0,
                    "{tag}: 选项「{label}」文字右缘 {:.2} 不得越过控件右缘",
                    text_rect.right()
                );
            }
            // 所有弹层内绘制的矩形（含 hover 项）也不得越过控件右缘。
            for shape in rect_shapes.iter().filter(|shape| {
                shape.blur_width == 0.0 && shape.rect.top() >= popup_rect.top() - 0.5
            }) {
                assert!(
                    shape.rect.right() <= popup_rect.right() + 0.75,
                    "{tag}: 弹层内矩形 {:?} 不得越过弹层右缘 {:.2}",
                    shape.rect,
                    popup_rect.right()
                );
            }
            // hover 第一项：高亮背景/文字仍在弹层与控件右缘内；随后点击应选择并关闭。
            let _ = frame(
                vec![egui::Event::PointerMoved(first_option.center())],
                &mut state,
            );
            let (hovered, _) = frame(Vec::new(), &mut state);
            let hover_shapes = collect_rect_shapes(&hovered);
            for shape in hover_shapes.iter().filter(|shape| {
                shape.blur_width == 0.0
                    && shape.fill == theme.control_surface_hover
                    && shape.rect.contains(first_option.center())
            }) {
                assert!(
                    shape.rect.right() <= control.right() + 0.75
                        && shape.rect.left() >= popup_rect.left() - 0.75,
                    "{tag}: 选项 hover 背景 {:?} 应约束在弹层/控件右缘内",
                    shape.rect
                );
            }
            let _ = frame(vec![press(first_option.center())], &mut state);
            let _ = frame(vec![release(first_option.center())], &mut state);
            let (closed, _) = frame(Vec::new(), &mut state);
            assert_eq!(
                state.preset.output_location, "",
                "{tag}: 选择「输出到原目录」应清空自定义输出目录"
            );
            assert_eq!(
                state.preset.output_location_structure_root, "",
                "{tag}: 回到原目录应清空子文件夹起始点"
            );
            let texts_after_close: Vec<String> = collect_text_rects(&closed)
                .into_iter()
                .filter(|(_, rect)| rect.top() >= control.bottom() - 1.0)
                .map(|(text, _)| text)
                .collect();
            assert!(
                !texts_after_close.iter().any(|text| text == "浏览 ..."),
                "{tag}: 选择后弹层应关闭，实际仍绘制：{texts_after_close:?}"
            );
        }
    }
}
