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
//! 浏览动作仍调用系统文件夹选择器（见报告「可接受移植差异」第 3 条）。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::{AutoNamingOption, OutputFileParamUsage};

use crate::events::UiCommand;
use crate::pages::preset_panel::combo_labeled_field;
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

/// 起始点输入框水印（说明这是输入文件路径的一部分）。
const STRUCTURE_ROOT_WATER: &str = "这是输入文件路径的一部分";

/// 起始点说明（用途、适用条件与右键清空）。
const STRUCTURE_ROOT_TOOLTIP: &str = "这是输入文件路径的一部分：从输入文件所在目录开始截取，保留其下的子文件夹结构。仅在输出目录选择自定义目录时有效；切回「输出到原目录」会清空。右键点击输入框可直接清空。";

/// 3FUI 6.6.8 `Panel1`：选择后缀按钮 100 + 后缀输入框 100 + 输出模式下拉填满剩余。
const SUFFIX_BUTTON_WIDTH: f32 = 100.0;
const SUFFIX_FIELD_WIDTH: f32 = 100.0;
/// 3FUI `MCB_自动命名方式` 与三个文本输入框宽 350。
const NAMING_CONTROL_WIDTH: f32 = 350.0;

/// 测试用：后缀行（选择后缀/后缀/输出模式）与 MP4 复选框矩形。
#[cfg(test)]
pub(crate) static TEST_SUFFIX_ROW_RECTS: std::sync::Mutex<Vec<(&'static str, egui::Rect)>> =
    std::sync::Mutex::new(Vec::new());
#[cfg(test)]
pub(crate) static TEST_MP4_CHECKBOX_RECT: std::sync::Mutex<Option<egui::Rect>> =
    std::sync::Mutex::new(None);

/// 3FUI 行内常驻短标签（`PrefixText` 语义，小号弱化色）。
fn inline_label(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let theme = crate::theme::current(ui.ctx());
    ui.label(
        egui::RichText::new(text)
            .size(theme.font_small)
            .color(theme.text_secondary),
    )
}

/// 当前行剩余可见宽度：以滚动视口右边界裁剪，避免把滚动内容撑宽导致水平越界。
fn remaining_visible_width(ui: &egui::Ui) -> f32 {
    (ui.clip_rect().right() - ui.cursor().left() - 2.0).max(200.0)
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
    let _menu_response = ui.menu_button("选择后缀", |ui| {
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
    if crate::layout_probe::is_enabled() {
        if let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock() {
            slot.push(("选择后缀", _menu_response.response.rect));
        }
    }
    changed
}

/// 输出文件设置页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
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
        widgets::param_page_title(ui, "输出文件设置", "");

        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "后缀和位置");
            widgets::wrapped_label(
                ui,
                "输出目录默认不会保存到预设中，需要额外打开保存开关",
                theme.text_secondary,
                theme.font_small,
            );
            ui.add_space(4.0);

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
                #[cfg(test)]
                if crate::layout_probe::is_enabled() {
                    if let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock() {
                        slot.push(("后缀", response.rect));
                    }
                }
                if response.changed() {
                    changed = true;
                }
                if changed {
                    state.preset.output_container = container;
                    state.preset_modified = true;
                }
                inline_label(ui, "输出模式");
                let mut selected = state.preset.output_file_param_usage.as_i32().to_string();
                let options = output_usage_options();
                let width = remaining_visible_width(ui);
                let response = combo_labeled_field(
                    ui,
                    "output-param-usage",
                    &mut selected,
                    &options,
                    width,
                    None,
                );
                #[cfg(test)]
                if crate::layout_probe::is_enabled() {
                    if let Ok(mut slot) = TEST_SUFFIX_ROW_RECTS.lock() {
                        slot.push(("输出模式", response.response.rect));
                    }
                }
                if response.changed {
                    if let Ok(value) = selected.parse::<i32>() {
                        state.preset.output_file_param_usage =
                            OutputFileParamUsage::from_i32(value);
                        state.preset_modified = true;
                    }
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
                    if crate::layout_probe::is_enabled() {
                        if let Ok(mut slot) = TEST_MP4_CHECKBOX_RECT.lock() {
                            *slot = Some(response.rect);
                        }
                    }
                    if response.changed() {
                        state.preset_modified = true;
                    }
                });
            });

            widgets::labeled_row(ui, RowLabel::new("输出目录"), |ui| {
                let mut location = state.preset.output_location.clone();
                let options = ["输出到原目录".to_owned(), "浏览 ...".to_owned()];
                let response = widgets::editable_combo(
                    ui,
                    "output-location",
                    &mut location,
                    &options,
                    remaining_visible_width(ui),
                    "输出到原目录",
                );
                if response.changed {
                    if location == "输出到原目录" {
                        state.preset.output_location.clear();
                        // 3FUI `.vb:170-171`：选「输出到原目录」时清空子文件夹起始点。
                        state.preset.output_location_structure_root.clear();
                        state.preset_modified = true;
                    } else if location == "浏览 ..." {
                        if let Some(path) = rfd::FileDialog::new()
                            .set_title("选择输出位置")
                            .pick_folder()
                        {
                            state.preset.output_location = path.to_string_lossy().into_owned();
                            state.preset_modified = true;
                        }
                    } else {
                        state.preset.output_location = location;
                        state.preset_modified = true;
                    }
                }
            });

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
            widgets::labeled_row(
                ui,
                RowLabel::new(STRUCTURE_ROOT_LABEL).tooltip(STRUCTURE_ROOT_TOOLTIP),
                |ui| {
                    let mut root = state.preset.output_location_structure_root.clone();
                    let options = ["浏览 ...".to_owned()];
                    let response = widgets::editable_combo(
                        ui,
                        "output-location-root",
                        &mut root,
                        &options,
                        (remaining_visible_width(ui) - INFO_ICON_RESERVE).max(200.0),
                        STRUCTURE_ROOT_WATER,
                    );
                    widgets::info_icon(ui, STRUCTURE_ROOT_TOOLTIP);
                    if response.changed {
                        if root == "浏览 ..." {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_title("选择保留子文件夹结构的起始目录")
                                .pick_folder()
                            {
                                state.preset.output_location_structure_root =
                                    path.to_string_lossy().into_owned();
                                state.preset_modified = true;
                            }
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
                },
            );
        });
        ui.add_space(10.0);

        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "命名方式");
            widgets::wrapped_label(
                ui,
                "新手请保持附加时间戳的自动命名以避免重大损失！",
                theme.error,
                theme.font_small,
            );
            ui.add_space(4.0);

            widgets::labeled_row(ui, RowLabel::new("自动命名方式"), |ui| {
                let mut selected = state.preset.auto_naming_option.as_i32().to_string();
                let options = auto_naming_options();
                let response = combo_labeled_field(
                    ui,
                    "auto-naming",
                    &mut selected,
                    &options,
                    NAMING_CONTROL_WIDTH,
                    None,
                );
                if response.changed {
                    if let Ok(value) = selected.parse::<i32>() {
                        state.preset.auto_naming_option = AutoNamingOption::from_i32(value);
                        state.preset_modified = true;
                    }
                }
            });
            widgets::labeled_row(ui, RowLabel::new("开头文本"), |ui| {
                let response = widgets::text_field(
                    ui,
                    "naming-prefix",
                    &mut state.preset.naming_prefix_text,
                    "输出文件以什么开头",
                    NAMING_CONTROL_WIDTH,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
            widgets::labeled_row(ui, RowLabel::new("替代文件名"), |ui| {
                let response = widgets::text_field(
                    ui,
                    "naming-replacement",
                    &mut state.preset.naming_replacement_text,
                    "不使用输入文件的名称，而是使用这里的",
                    NAMING_CONTROL_WIDTH,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
            widgets::labeled_row(ui, RowLabel::new("结尾文本"), |ui| {
                let response = widgets::text_field(
                    ui,
                    "naming-suffix",
                    &mut state.preset.naming_suffix_text,
                    "输出文件以什么结尾",
                    NAMING_CONTROL_WIDTH,
                );
                if response.changed() {
                    state.preset_modified = true;
                }
            });
        });
        ui.add_space(10.0);

        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "文件时间");
            widgets::wrapped_label(
                ui,
                "这些功能在任务结束时由本程序处理，与 ffmpeg 无关",
                theme.text_secondary,
                theme.font_small,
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
            [".png", ".jpg", ".jpeg", ".jxl", ".webp", ".avif", ".bmp", ".gif", ".ico"]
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

    /// 串行化共享静态槽位的布局用例（cargo 测试默认并行，多个 render 会互相覆盖）。
    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 一帧的输出侧探针：文本位置 + 控件记录(kind, rect)。
    struct OutputProbe {
        rects: Vec<(String, egui::Rect)>,
        records: Vec<(String, egui::Rect)>,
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
        };
        let _guard = crate::layout_probe::enable();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| render(&mut state, ui, &cmd_tx));
            probe.rects = collect_text_rects(&output);
            probe.records = crate::layout_probe::take()
                .iter()
                .map(|record| (record.kind.to_owned(), record.rect))
                .collect();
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
        let rects = TEST_SUFFIX_ROW_RECTS
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or_default();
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
        let pos = |needle: &str| {
            texts
                .iter()
                .position(|text| text.as_str() == needle)
                .unwrap()
        };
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
        let _probe = render_output_probe(".mp4");
        let checkbox = TEST_MP4_CHECKBOX_RECT
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .expect("应记录 MP4 复选框");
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
}
