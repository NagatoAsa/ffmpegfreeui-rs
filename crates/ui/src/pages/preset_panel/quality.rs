//! 视频参数 | 质量（与 3FUI `Form_v6_参数面板_质量` 对齐）。
//!
//! - 全局质量控制方式：空 / CRF（CPU 首选）/ VBR（GPU 首选）/ CQP / CBR / TPE；
//! - 质量参数名：可编辑下拉框，候选为 3FUI 的 `["", "-crf", "-cq", "-global_quality", "-qp"]`
//!   （预设中视频侧保存不带前导 `-`，与 3FUI 存储一致）；也可直接输入自定义值；
//! - 比特率区与进阶质量控制区文案/预制条目均按 3FUI 原版。

use std::sync::mpsc::Sender;

use eframe::egui;

use freefui_core::encoder::find_video_encoder;
use freefui_core::preset::QualityControlMode;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;
use crate::widgets::RowLabel;

/// 3FUI 全局质量控制方式下拉项（索引顺序与 3FUI 一致，第一项为空）。
const QUALITY_MODE_LABELS: [&str; 6] = [
    "",
    "恒定质量 CRF - CPU 编码首选",
    "动态码率 VBR - GPU 编码首选",
    "恒定量化 CQP - 不常用 / 不推荐",
    "恒定速率 CBR - 仅旧场景",
    "二次编码 TPE - 使用基础码率",
];

/// 3FUI 视频质量参数名候选（界面显示保留前导 `-`）。
const VIDEO_QUALITY_PARAM_OPTIONS: [&str; 5] = ["", "-crf", "-cq", "-global_quality", "-qp"];

/// 3FUI 控件水印文本（Designer:523、:481、:440）。
const QUALITY_MODE_WATER: &str = "选择控制方式 -rc";
const QUALITY_PARAM_WATER: &str = "参数名";
const QUALITY_VALUE_WATER: &str = "质量值";

/// 3FUI `HCL_质量.ToolTipText`（Designer:540）。
const TOOLTIP_QUALITY: &str = "看到了你还选错？别不信，根据人工大数据统计，真的有大量的人看到这儿写的还依旧选错，MAN~ what can i say？但是话又说回来，vvenc 还真不支持 crf，那只能用通用的 qp 了。";

/// 3FUI `HCL_比特率.ToolTipText`（Designer:406）。
const TOOLTIP_BITRATE: &str = "追求质量又追求体积的压制只使用全局质量控制，如果你在设置比特率就说明质量不重要。单纯设置比特率是过时的思路，如果你要求质量那么就请走出历史包袱和惯性思维，不要让群友来给你强行传教。";

/// 3FUI `HCL_基础比特率.ToolTipText`（Designer:377）。
const TOOLTIP_BASE_BITRATE: &str = "与任何质量控制不兼容！目标比特率是过时的思维！不要把那啥工具箱的惯性思维带到这来，小心群友压力你。";

/// 3FUI 质量页「插入预制条目」菜单：说明项 / 分隔线 / 可插入条目。
enum AdvancedEntry {
    Description(&'static str),
    Separator,
    Item {
        label: &'static str,
        insert: &'static str,
    },
}

/// 3FUI `Form_v6_参数面板_质量.vb::初始化预制条目菜单` 原样迁移。
const ADVANCED_ENTRIES: &[AdvancedEntry] = &[
    AdvancedEntry::Description("前向参考帧"),
    AdvancedEntry::Item {
        label: "-rc-lookahead 前向参考帧数 适用于 Nvidia/libx264",
        insert: "-rc-lookahead ",
    },
    AdvancedEntry::Item {
        label: "-look_ahead_depth 前向参考帧数 适用于 Intel",
        insert: "-look_ahead_depth ",
    },
    AdvancedEntry::Item {
        label: "-la_depth 前向参考帧数 适用于 libsvtav1",
        insert: "-la_depth ",
    },
    AdvancedEntry::Separator,
    AdvancedEntry::Description("GOP 和帧类型"),
    AdvancedEntry::Item {
        label: "-g 关键帧 (i) 间隔",
        insert: "-g ",
    },
    AdvancedEntry::Item {
        label: "-bf 双向预测帧 (b) 数量",
        insert: "-bf ",
    },
    AdvancedEntry::Item {
        label: "-qp_i 关键帧质量",
        insert: "-qp_i ",
    },
    AdvancedEntry::Item {
        label: "-qp_p 前向参考帧质量",
        insert: "-qp_p ",
    },
    AdvancedEntry::Item {
        label: "-qp_b 双向参考帧质量",
        insert: "-qp_b ",
    },
    AdvancedEntry::Separator,
    AdvancedEntry::Description("量化控制"),
    AdvancedEntry::Item {
        label: "-qmin 量化最小值（最高画质）",
        insert: "-qmin ",
    },
    AdvancedEntry::Item {
        label: "-qpmin 量化最小值（最高画质）",
        insert: "-qpmin ",
    },
    AdvancedEntry::Item {
        label: "-qmax 量化最大值（最低画质）",
        insert: "-qmax ",
    },
    AdvancedEntry::Item {
        label: "-qpmax 量化最大值（最低画质）",
        insert: "-qpmax ",
    },
    AdvancedEntry::Item {
        label: "-qcomp 量化系数非线性压缩因子 0.0~1.0",
        insert: "-qcomp ",
    },
    AdvancedEntry::Item {
        label: "-qvbr_quality_level AMD QVBR 质量级别",
        insert: "-qvbr_quality_level ",
    },
    AdvancedEntry::Separator,
    AdvancedEntry::Description("编码器专项"),
    AdvancedEntry::Item {
        label: "-extbrc 1 启用激进比特率分配 适用于 Intel",
        insert: "-extbrc 1",
    },
    AdvancedEntry::Item {
        label: "-spatial-aq 1 启用 NVENC 空间 AQ",
        insert: "-spatial-aq 1",
    },
    AdvancedEntry::Item {
        label: "-temporal-aq 1 启用 NVENC 时间 AQ",
        insert: "-temporal-aq 1",
    },
    AdvancedEntry::Item {
        label: "-level 编码级别 较少使用",
        insert: "-level ",
    },
];

/// 质量控制方式 → 3FUI 下拉索引（0=空、1=CRF、2=VBR、3=CQP、4=CBR、5=TPE）。
fn mode_index(mode: QualityControlMode) -> usize {
    match mode.normalized() {
        QualityControlMode::NotSelected => 0,
        QualityControlMode::Crf => 1,
        QualityControlMode::Vbr => 2,
        QualityControlMode::Cqp => 3,
        QualityControlMode::Cbr => 4,
        QualityControlMode::Tpe => 5,
        _ => 0,
    }
}

/// 3FUI 下拉索引 → 质量控制方式。
fn mode_from_index(index: usize) -> QualityControlMode {
    match index {
        1 => QualityControlMode::Crf,
        2 => QualityControlMode::Vbr,
        3 => QualityControlMode::Cqp,
        4 => QualityControlMode::Cbr,
        5 => QualityControlMode::Tpe,
        _ => QualityControlMode::NotSelected,
    }
}

/// 当前视频编码器的（显示名, 命令行名）。
fn current_encoder(state: &AppState) -> (String, String) {
    let display = state.preset.video_encoder_codec.trim().to_owned();
    if display.is_empty() {
        return (String::new(), String::new());
    }
    let command = match find_video_encoder(&display) {
        freefui_core::encoder::ResolvedVideoEncoder::Builtin(data) => data.command_name.clone(),
        freefui_core::encoder::ResolvedVideoEncoder::Custom(data) => data.command_name.clone(),
    };
    (display, command)
}

/// 3FUI 视频质量参数名显示值：预设存不带前导 `-`，界面显示带 `-`。
fn video_param_display(stored: &str) -> String {
    let stored = stored.trim();
    if stored.is_empty() {
        String::new()
    } else if stored.starts_with('-') {
        stored.to_owned()
    } else {
        format!("-{stored}")
    }
}

/// 3FUI 视频质量参数名存储值：去掉前导 `-`。
fn video_param_store(display: &str) -> String {
    display.trim().trim_start_matches('-').to_owned()
}

/// 3FUI `MCB_全局质量控制方式_SelectedIndexChanged` 的等价行为：
/// 按索引设置质量参数名（预设存不带 `-`），CBR/TPE/空时同时清空质量值。
fn apply_quality_mode(state: &mut AppState, mode: QualityControlMode, amf: bool) {
    let param_name = match mode.normalized() {
        QualityControlMode::Crf => "crf".to_owned(),
        QualityControlMode::Vbr => "cq".to_owned(),
        QualityControlMode::Cqp => {
            if amf {
                // 3FUI：AMD AMF 的 CQP 用进阶 -qp_i / -qp_p，不写全局质量参数名。
                String::new()
            } else {
                "qp".to_owned()
            }
        }
        QualityControlMode::Cbr | QualityControlMode::Tpe => {
            state.preset.video_quality_value.clear();
            String::new()
        }
        QualityControlMode::NotSelected | QualityControlMode::Unknown(_) => {
            state.preset.video_quality_value.clear();
            String::new()
        }
    };
    state.preset.video_quality_param_name = param_name;
}

/// 质量控制方式下拉：首项空字符串显示为空白行（3FUI 不显示「（未选择）」），
/// 未选择时显示 3FUI 水印文本；返回新索引（未变化时为 `None`）。
fn quality_mode_combo(ui: &mut egui::Ui, current: usize) -> Option<usize> {
    let theme = crate::theme::current(ui.ctx());
    let mut selected_mode = current;
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = theme.control_height;
        let selected_text = if QUALITY_MODE_LABELS[current].is_empty() {
            egui::RichText::new(QUALITY_MODE_WATER).color(theme.text_weak)
        } else {
            egui::RichText::new(QUALITY_MODE_LABELS[current]).color(theme.text)
        };
        egui::ComboBox::from_id_salt("quality-mode")
            .width(300.0)
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                ui.set_min_width(300.0);
                for (index, label) in QUALITY_MODE_LABELS.iter().enumerate() {
                    if label.is_empty() {
                        // 3FUI 首项为空字符串：显示空白行，点击即清除选择。
                        let clicked = ui
                            .add_sized(
                                egui::vec2(ui.available_width().max(120.0), 20.0),
                                egui::Button::selectable(selected_mode == index, ""),
                            )
                            .clicked();
                        if clicked && selected_mode != index {
                            selected_mode = index;
                            changed = true;
                        }
                    } else if ui
                        .selectable_value(&mut selected_mode, index, *label)
                        .changed()
                    {
                        changed = true;
                    }
                }
            });
    });
    changed.then_some(selected_mode)
}

/// 质量页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    let (_encoder_display, encoder_command) = current_encoder(state);
    let amf = encoder_command.to_ascii_lowercase().ends_with("_amf");
    // 3FUI `同步当前编码器质量参数名`：AMF + CQP 时不写全局 qp。
    if mode_index(state.preset.video_quality_control_mode) == 3
        && amf
        && state
            .preset
            .video_quality_param_name
            .eq_ignore_ascii_case("qp")
    {
        state.preset.video_quality_param_name.clear();
    }

    widgets::page_scroll(ui, "param-quality", |ui| {
        widgets::param_page_title(ui, "视频参数 | 质量", "");

        // ---- 全局质量控制 / 质量参数（3FUI HCL_全局质量控制 / HCL_质量 / Panel2）----
        widgets::param_flat_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                widgets::param_group_title(ui, "全局质量控制");
                widgets::wrapped_label(
                    ui,
                    "常规压制仅需在此设置全局质量即可满足需求",
                    theme.paused,
                    theme.font_small,
                );
            });
            ui.add_space(4.0);
            // 3FUI HCL_质量 提示（颜色近似原版：CRF/VBR 灰白、NVIDIA 黄绿、Intel 蓝、AMD 红）。
            let quality_note_top = ui
                .horizontal_wrapped(|ui| {
                    ui.label(label_small("CPU 编码首选 ", theme.text_secondary));
                    widgets::chip(ui, "CRF", theme.text);
                    ui.label(label_small(
                        " 对应 -crf；GPU 编码首选 ",
                        theme.text_secondary,
                    ));
                    widgets::chip(ui, "VBR", theme.text);
                })
                .response;
            quality_note_top.on_hover_text(TOOLTIP_QUALITY);
            let quality_note_bottom = ui
                .horizontal_wrapped(|ui| {
                    ui.label(label_small("NVIDIA", theme.running));
                    ui.label(label_small(" 使用专属 -cq；", theme.text_secondary));
                    ui.label(label_small("Intel", theme.completed));
                    ui.label(label_small(" 使用 -global_quality；", theme.text_secondary));
                    ui.label(label_small("AMD", theme.error));
                    ui.label(label_small(
                        " CQP 使用进阶 -qp_i / -qp_p",
                        theme.text_secondary,
                    ));
                })
                .response;
            quality_note_bottom.on_hover_text(TOOLTIP_QUALITY);
            ui.add_space(6.0);

            // 3FUI Panel2：一行内「质量控制方式 / 质量参数名 / 质量值」；
            // 原版无行标签，空值靠控件水印文本表达。
            let current_mode = mode_index(state.preset.video_quality_control_mode);
            ui.horizontal_wrapped(|ui| {
                if let Some(selected_mode) = quality_mode_combo(ui, current_mode) {
                    let mode = mode_from_index(selected_mode);
                    state.preset.video_quality_control_mode = mode;
                    apply_quality_mode(state, mode, amf);
                    state.preset_modified = true;
                    state.info(format!(
                        "质量控制方式：{}",
                        QUALITY_MODE_LABELS[selected_mode]
                    ));
                }
                ui.add_space(10.0);
                let mut display = video_param_display(&state.preset.video_quality_param_name);
                let options: Vec<String> = VIDEO_QUALITY_PARAM_OPTIONS
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect();
                if widgets::editable_combo(
                    ui,
                    "video-quality-param-name",
                    &mut display,
                    &options,
                    150.0,
                    QUALITY_PARAM_WATER,
                )
                .changed()
                {
                    state.preset.video_quality_param_name = video_param_store(&display);
                    state.preset_modified = true;
                }
                ui.add_space(10.0);
                widgets::text_field(
                    ui,
                    "video-quality-value",
                    &mut state.preset.video_quality_value,
                    QUALITY_VALUE_WATER,
                    100.0,
                );
            });
        });
        ui.add_space(10.0);

        // ---- 比特率（3FUI 原版文案）----
        widgets::param_flat_card(ui, |ui| {
            let bitrate_note = ui
                .horizontal_wrapped(|ui| {
                    widgets::param_group_title(ui, "比特率");
                    widgets::wrapped_label(
                        ui,
                        "传统的转码直接写比特率，范围和缓冲区可配合全局质量控制",
                        theme.text_secondary,
                        theme.font_small,
                    );
                })
                .response;
            bitrate_note.on_hover_text(TOOLTIP_BITRATE);
            widgets::wrapped_label(
                ui,
                "注意带上单位，推荐使用 k（kbps），例如 5000k，其他还有 M（mbps，可能要大写）",
                theme.text_weak,
                theme.font_small,
            );
            ui.add_space(4.0);
            for (label, param, field, water) in [
                (
                    "基础比特率",
                    "-b:v",
                    &mut state.preset.video_bitrate_base,
                    "-b:v",
                ),
                (
                    "最低比特率",
                    "-minrate",
                    &mut state.preset.video_bitrate_min,
                    "-minrate",
                ),
                (
                    "最高比特率",
                    "-maxrate",
                    &mut state.preset.video_bitrate_max,
                    "-maxrate",
                ),
                (
                    "缓冲区",
                    "-bufsize",
                    &mut state.preset.video_bitrate_buffer,
                    "-bufsize",
                ),
            ] {
                let mut row_label = RowLabel::new(label).param(param);
                if label == "基础比特率" {
                    row_label = row_label.tooltip(TOOLTIP_BASE_BITRATE);
                }
                widgets::labeled_row(ui, row_label, |ui| {
                    widgets::text_field(ui, ("bitrate-field", label), field, water, 240.0);
                });
            }
        });
        ui.add_space(10.0);

        // ---- 进阶质量控制（3FUI 原版文案与预制条目）----
        widgets::param_flat_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                widgets::param_group_title(ui, "进阶质量控制");
                widgets::wrapped_label(
                    ui,
                    "可以将编码器内部小参写在这里；不要在这里写滤镜！",
                    theme.text_secondary,
                    theme.font_small,
                );
            });
            ui.add_space(4.0);
            let editor_id = egui::Id::unique("video-quality-advanced-editor");
            let mut pending_insert: Option<&'static str> = None;
            ui.horizontal(|ui| {
                ui.menu_button("插入预制条目", |ui| {
                    ui.set_min_width(360.0);
                    for entry in ADVANCED_ENTRIES {
                        match entry {
                            AdvancedEntry::Description(text) => {
                                ui.add_enabled(
                                    false,
                                    egui::Label::new(
                                        egui::RichText::new(*text)
                                            .size(theme.font_small)
                                            .color(theme.text_weak),
                                    ),
                                );
                            }
                            AdvancedEntry::Separator => {
                                ui.separator();
                            }
                            AdvancedEntry::Item { label, insert } => {
                                if ui.button(*label).clicked() {
                                    pending_insert = Some(*insert);
                                    ui.close();
                                }
                            }
                        }
                    }
                });
                widgets::wrapped_label(
                    ui,
                    "可自由安排换行，注意 参数和值之间 以及 参数与参数之间 的空格即可",
                    theme.text_secondary,
                    theme.font_small,
                );
            });
            // 在光标处插入（3FUI 行为）；没有光标记录时追加到末尾。
            if let Some(insert) = pending_insert {
                insert_advanced_param(ui.ctx(), state, editor_id, insert);
            }
            ui.add_space(4.0);
            let before_text = state.preset.video_quality_advanced_params.clone();
            let mut text = before_text.clone();
            let output = egui::TextEdit::multiline(&mut text)
                .id(editor_id)
                .hint_text("如果要写滤镜，请用滤镜排序功能，现在强制使用滤镜图，单独写必报错")
                .desired_rows(9)
                .desired_width(f32::INFINITY)
                .margin(egui::Margin::symmetric(10, 8))
                .show(ui);
            if text != before_text {
                state.preset.video_quality_advanced_params = text;
                state.preset_modified = true;
            }
            if let Some(range) = output.cursor_range {
                ui.ctx().data_mut(|data| {
                    data.insert_temp(
                        egui::Id::unique("video-quality-advanced-cursor"),
                        range.primary.index,
                    );
                });
            }
            apply_pending_advanced_cursor(ui.ctx(), editor_id);
        });
    });
}

/// 小号说明文字。
fn label_small(text: &str, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(text).size(12.0).color(color)
}

/// 把 3FUI 预制条目插入到进阶参数文本框的光标处（无光标时追加）。
fn insert_advanced_param(
    ctx: &egui::Context,
    state: &mut AppState,
    editor_id: egui::Id,
    insert: &str,
) {
    let current = state.preset.video_quality_advanced_params.clone();
    let cursor = ctx
        .data(|data| data.get_temp::<usize>(egui::Id::unique("video-quality-advanced-cursor")))
        .unwrap_or_else(|| current.chars().count())
        .min(current.chars().count());
    let needs_space = cursor > 0
        && !current
            .chars()
            .nth(cursor - 1)
            .is_some_and(char::is_whitespace)
        && !insert.starts_with(char::is_whitespace);
    let mut inserted = String::new();
    if needs_space {
        inserted.push(' ');
    }
    inserted.push_str(insert);
    let byte_index = current
        .char_indices()
        .nth(cursor)
        .map_or(current.len(), |(index, _)| index);
    let mut next = current;
    next.insert_str(byte_index, &inserted);
    let new_cursor = cursor + inserted.chars().count();
    ctx.data_mut(|data| {
        data.insert_temp(
            egui::Id::unique("video-quality-advanced-cursor"),
            new_cursor,
        );
        data.insert_temp(
            egui::Id::unique("video-quality-advanced-pending-cursor"),
            new_cursor,
        );
    });
    state.preset.video_quality_advanced_params = next;
    state.preset_modified = true;
    let _ = editor_id;
}

/// 应用待恢复的光标位置（插入后把编辑光标移动到插入文本末尾）。
fn apply_pending_advanced_cursor(ctx: &egui::Context, editor_id: egui::Id) {
    let pending = ctx.data(|data| {
        data.get_temp::<usize>(egui::Id::unique("video-quality-advanced-pending-cursor"))
    });
    let Some(index) = pending else {
        return;
    };
    if let Some(mut edit_state) = egui::text_edit::TextEditState::load(ctx, editor_id) {
        edit_state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(index),
            )));
        edit_state.store(ctx, editor_id);
    }
    ctx.memory_mut(|memory| memory.request_focus(editor_id));
    ctx.data_mut(|data| {
        data.remove::<usize>(egui::Id::unique("video-quality-advanced-pending-cursor"));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_index_matches_3fui_order() {
        assert_eq!(mode_index(QualityControlMode::NotSelected), 0);
        assert_eq!(mode_index(QualityControlMode::Crf), 1);
        assert_eq!(mode_index(QualityControlMode::Vbr), 2);
        assert_eq!(mode_index(QualityControlMode::Cqp), 3);
        assert_eq!(mode_index(QualityControlMode::Cbr), 4);
        assert_eq!(mode_index(QualityControlMode::Tpe), 5);
        assert_eq!(mode_from_index(2), QualityControlMode::Vbr);
    }

    #[test]
    fn video_quality_param_display_strips_like_3fui() {
        assert_eq!(video_param_display(""), "");
        assert_eq!(video_param_display("crf"), "-crf");
        assert_eq!(video_param_display("-crf"), "-crf");
        assert_eq!(video_param_store("-crf"), "crf");
        assert_eq!(video_param_store("cq"), "cq");
        assert_eq!(video_param_store(""), "");
    }

    #[test]
    fn advanced_entries_match_3fui_menu() {
        let items = ADVANCED_ENTRIES
            .iter()
            .filter(|entry| matches!(entry, AdvancedEntry::Item { .. }))
            .count();
        assert_eq!(items, 18, "3FUI 预制条目数量（3+5+6+4）");
        assert!(ADVANCED_ENTRIES
            .iter()
            .any(|entry| matches!(entry, AdvancedEntry::Description("GOP 和帧类型"))));
        assert!(ADVANCED_ENTRIES.iter().any(|entry| matches!(
            entry,
            AdvancedEntry::Item {
                insert: "-qp_i ",
                ..
            }
        )));
    }

    #[test]
    fn quality_mode_and_param_options_match_3fui_designer() {
        assert_eq!(
            QUALITY_MODE_LABELS,
            [
                "",
                "恒定质量 CRF - CPU 编码首选",
                "动态码率 VBR - GPU 编码首选",
                "恒定量化 CQP - 不常用 / 不推荐",
                "恒定速率 CBR - 仅旧场景",
                "二次编码 TPE - 使用基础码率",
            ]
        );
        // B-41：3FUI 首项为空字符串，下拉中不显示「（未选择）」。
        assert!(QUALITY_MODE_LABELS[0].is_empty());
        assert_eq!(
            VIDEO_QUALITY_PARAM_OPTIONS,
            ["", "-crf", "-cq", "-global_quality", "-qp"]
        );
    }

    #[test]
    fn water_texts_and_tooltips_match_3fui_designer() {
        assert_eq!(QUALITY_MODE_WATER, "选择控制方式 -rc");
        assert_eq!(QUALITY_PARAM_WATER, "参数名");
        assert_eq!(QUALITY_VALUE_WATER, "质量值");
        assert_eq!(
            TOOLTIP_QUALITY,
            "看到了你还选错？别不信，根据人工大数据统计，真的有大量的人看到这儿写的还依旧选错，MAN~ what can i say？但是话又说回来，vvenc 还真不支持 crf，那只能用通用的 qp 了。"
        );
        assert_eq!(
            TOOLTIP_BITRATE,
            "追求质量又追求体积的压制只使用全局质量控制，如果你在设置比特率就说明质量不重要。单纯设置比特率是过时的思路，如果你要求质量那么就请走出历史包袱和惯性思维，不要让群友来给你强行传教。"
        );
        assert_eq!(
            TOOLTIP_BASE_BITRATE,
            "与任何质量控制不兼容！目标比特率是过时的思维！不要把那啥工具箱的惯性思维带到这来，小心群友压力你。"
        );
    }

    #[test]
    fn renders_quality_page_without_panic() {
        use freefui_core::settings::{DataPaths, Settings};
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("freefui-quality-page-ui-test")),
            Settings::default(),
        );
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
