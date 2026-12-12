//! 视频参数 | 质量（与 3FUI `Form_v6_参数面板_质量` 对齐）。
//!
//! - 全局质量控制方式：空 / CRF（CPU 首选）/ VBR（GPU 首选）/ CQP / CBR / TPE；
//! - 质量参数名：可编辑下拉框，候选为 `["", "-crf", "-cq", "-global_quality", "-qp"]`
//!   （预设中视频侧保存不带前导 `-`）；也可直接输入自定义值；
//! - 本页按 6.6.8 规格实现 C11/C13/C15：常驻短标签（质量控制方式 / 质量参数名 /
//!   质量值）+ ⓘ 信息图标承载中性 tooltip；质量值固定在质量参数名右侧；
//! - 比特率区与进阶质量控制区的结构不变；旧版调侃式 tooltip 已改写为中性说明。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::encoder::find_video_encoder;
use ffmpegfreeui_rs_core::preset::QualityControlMode;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;
use crate::widgets::RowLabel;

/// 3FUI 内部使用的全局质量控制方式下拉项（索引顺序与上游一致，第一项为空；
/// 文本按语义重写，不照抄上游原文）。
const QUALITY_MODE_LABELS: [&str; 6] = [
    "",
    "恒定质量 CRF - CPU 编码首选",
    "动态码率 VBR - GPU 编码首选",
    "恒定量化 CQP - 不常用 / 不推荐",
    "恒定速率 CBR - 仅旧场景",
    "二次编码 TPE - 使用基础码率",
];

/// 视频质量参数名候选（界面显示保留前导 `-`）。
const VIDEO_QUALITY_PARAM_OPTIONS: [&str; 5] = ["", "-crf", "-cq", "-global_quality", "-qp"];

/// 常驻短标签（C13）：控件含义常驻显示，不依赖水印/占位符。
const LABEL_QUALITY_MODE: &str = "质量控制方式";
const LABEL_QUALITY_PARAM: &str = "质量参数名";
const LABEL_QUALITY_VALUE: &str = "质量值";

/// 控件水印：仅作输入提示，字段含义由常驻标签表达（决策 9：不复刻上游水印）。
const QUALITY_MODE_WATER: &str = "未选择";
const QUALITY_PARAM_WATER: &str = "选择或输入参数名";
const QUALITY_VALUE_WATER: &str = "输入数值";

/// 质量值 ⓘ 说明（C11 新语义）：编码器质量刻度差异、QP 语义与试值方法。
const TOOLTIP_QUALITY_VALUE: &str = "不同编码器（CRF / CQ / global_quality 一类）的质量刻度各不相同，没有通用最佳值；建议按内容类型从常用区间小步试值。部分 CPU 编码器不支持 CRF，只能用 QP；QP 在未做特殊优化的编码器之间大致可比。";

/// 控制方式 ⓘ 说明（C11 新语义）：编码器 rc 支持与二次编码限制。
const TOOLTIP_QUALITY_MODE: &str = "只有编码器支持对应的码率控制方式时，命令里才会出现相应质量参数。二次编码（TPE）仅支持 x264 / x265 / aom-av1，其他编码器请使用恒定质量类方式。";

/// 质量区说明标签的悬停说明（中性化改写：CPU→CRF、GPU→VBR 的对应关系）。
const TOOLTIP_QUALITY_NOTE: &str = "CPU 编码通常首选 CRF；GPU 编码首选 VBR：NVIDIA 用 -cq，Intel 用 -global_quality；AMD 的 CQP 用进阶 -qp_i / -qp_p。质量刻度因编码器而异，需要按内容试值。";

/// 比特率区悬停说明（中性化改写，不再使用上游嘲讽措辞）。
const TOOLTIP_BITRATE: &str = "比特率与全局质量控制通常二选一：需要限制码率波动时，可设置最低 / 最高比特率与缓冲区；追求稳定画质时优先使用全局质量控制。";

/// 基础比特率悬停说明（中性化改写）。
const TOOLTIP_BASE_BITRATE: &str = "基础比特率与质量控制参数通常不兼容，请按用途二选一。";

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
        ffmpegfreeui_rs_core::encoder::ResolvedVideoEncoder::Builtin(data) => {
            data.command_name.clone()
        }
        ffmpegfreeui_rs_core::encoder::ResolvedVideoEncoder::Custom(data) => {
            data.command_name.clone()
        }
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
/// 未选择时显示弱化水印；返回新索引（未变化时为 `None`）。
fn quality_mode_combo(ui: &mut egui::Ui, current: usize, width: f32) -> Option<usize> {
    let theme = crate::theme::current(ui.ctx());
    let mut selected_mode = current;
    let mut changed = false;
    let width = width.min(ui.available_width()).max(160.0);
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = theme.control_height;
        let selected_text = if QUALITY_MODE_LABELS[current].is_empty() {
            egui::RichText::new(QUALITY_MODE_WATER).color(theme.text_weak)
        } else {
            egui::RichText::new(QUALITY_MODE_LABELS[current]).color(theme.text)
        };
        egui::ComboBox::from_id_salt("quality-mode")
            .width(width)
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                ui.set_min_width(width);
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
            // 质量说明（C11：CPU→CRF、GPU→VBR 的对应关系；末端 ⓘ 提供完整说明）。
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
            quality_note_top.on_hover_text(TOOLTIP_QUALITY_NOTE);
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
                    widgets::info_icon(ui, TOOLTIP_QUALITY_NOTE);
                })
                .response;
            quality_note_bottom.on_hover_text(TOOLTIP_QUALITY_NOTE);
            ui.add_space(6.0);

            // C13/C15：常驻短标签 + 控件；控制方式占一行，参数名→质量值→ⓘ 占一行。
            let current_mode = mode_index(state.preset.video_quality_control_mode);
            widgets::labeled_row(ui, RowLabel::new(LABEL_QUALITY_MODE), |ui| {
                if let Some(selected_mode) = quality_mode_combo(ui, current_mode, 350.0) {
                    let mode = mode_from_index(selected_mode);
                    state.preset.video_quality_control_mode = mode;
                    apply_quality_mode(state, mode, amf);
                    state.preset_modified = true;
                    state.info(format!(
                        "质量控制方式：{}",
                        QUALITY_MODE_LABELS[selected_mode]
                    ));
                }
                widgets::info_icon(ui, TOOLTIP_QUALITY_MODE);
            });

            widgets::labeled_row(ui, RowLabel::new(LABEL_QUALITY_PARAM), |ui| {
                // 质量参数名（≤240）→ 质量值（100）→ ⓘ 同一行；窄窗口按可用宽度
                // 收缩参数名/质量值，避免卡片内容溢出（C15）。
                let available = ui.available_width();
                let value_label_width = 44.0;
                let icon_width = 22.0;
                let spacing = 10.0;
                let value_width = 100.0_f32
                    .min((available - value_label_width - icon_width - spacing * 2.0).max(60.0));
                let param_width = 240.0_f32.min(
                    (available - value_label_width - value_width - icon_width - spacing * 2.0)
                        .max(120.0),
                );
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
                    param_width,
                    QUALITY_PARAM_WATER,
                )
                .changed()
                {
                    state.preset.video_quality_param_name = video_param_store(&display);
                    state.preset_modified = true;
                }
                ui.add_space(spacing);
                ui.label(
                    egui::RichText::new(LABEL_QUALITY_VALUE)
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                widgets::text_field(
                    ui,
                    "video-quality-value",
                    &mut state.preset.video_quality_value,
                    QUALITY_VALUE_WATER,
                    value_width,
                );
                widgets::info_icon(ui, TOOLTIP_QUALITY_VALUE);
            });
        });
        ui.add_space(10.0);

        // ---- 比特率（结构不变；说明文案中性化）----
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

        // ---- 进阶质量控制（结构不变；预制条目按参数语义保留）----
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
    fn permanent_labels_cover_quality_controls() {
        // C13：常驻短标签补齐上游只有水印的三个字段。
        assert_eq!(LABEL_QUALITY_MODE, "质量控制方式");
        assert_eq!(LABEL_QUALITY_PARAM, "质量参数名");
        assert_eq!(LABEL_QUALITY_VALUE, "质量值");
        // 决策 9：水印只提示输入方式，不再复刻上游水印。
        assert_eq!(QUALITY_MODE_WATER, "未选择");
        assert_eq!(QUALITY_PARAM_WATER, "选择或输入参数名");
        assert_eq!(QUALITY_VALUE_WATER, "输入数值");
    }

    #[test]
    fn tooltips_are_neutral_and_cover_encoder_and_two_pass_rules() {
        // C11：质量值 tooltip 覆盖编码器差异 + QP 语义；控制方式 tooltip 覆盖 rc 与二压限制。
        assert!(TOOLTIP_QUALITY_VALUE.contains("编码器"));
        assert!(TOOLTIP_QUALITY_VALUE.contains("QP"));
        assert!(TOOLTIP_QUALITY_VALUE.contains("CRF"));
        assert!(TOOLTIP_QUALITY_MODE.contains("二次编码"));
        assert!(TOOLTIP_QUALITY_MODE.contains("x264"));
        assert!(TOOLTIP_QUALITY_MODE.contains("x265"));
        assert!(TOOLTIP_QUALITY_MODE.contains("aom-av1"));
        assert!(TOOLTIP_QUALITY_NOTE.contains("-cq"));
        assert!(TOOLTIP_QUALITY_NOTE.contains("-global_quality"));
        // 中性化：不再使用上游的嘲讽/调侃措辞（决策 9）。
        for text in [
            TOOLTIP_QUALITY_VALUE,
            TOOLTIP_QUALITY_MODE,
            TOOLTIP_QUALITY_NOTE,
            TOOLTIP_BITRATE,
            TOOLTIP_BASE_BITRATE,
        ] {
            for banned in ["群友", "MAN", "传教", "你还选错", "压力你", "历史包袱"] {
                assert!(
                    !text.contains(banned),
                    "tooltip 不应包含上游调侃措辞「{banned}」：{text}"
                );
            }
        }
        // 注意：我方输入框未实现鼠标滚轮微调，因此 tooltip 不宣称该能力。
        assert!(!TOOLTIP_QUALITY_VALUE.contains("滚轮"));
    }

    /// 收集一帧中所有文本形状的文本（结构断言用）。
    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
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

    /// 收集信息图标圆环数量（F2：图标改为图元绘制，不再产生 `ⓘ` 文本字形）。
    fn count_info_icon_rings(output: &egui::FullOutput) -> usize {
        fn walk(shape: &egui::Shape, count: &mut usize) {
            match shape {
                egui::Shape::Circle(circle)
                    if (4.0..=widgets::INFO_ICON_SIZE * 0.5).contains(&circle.radius) =>
                {
                    *count += 1;
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, count);
                    }
                }
                _ => {}
            }
        }
        let mut count = 0;
        for shape in &output.shapes {
            walk(&shape.shape, &mut count);
        }
        count
    }

    #[test]
    fn renders_quality_labels_and_info_icons() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-quality-labels-test")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        let mut info_icons = 0;
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            texts = collect_texts(&output);
            info_icons = count_info_icon_rings(&output);
            output.textures_delta.clear();
        }
        // C13/C15：质量页三个控件都有常驻短标签（不再只靠水印）。
        for expected in [
            "全局质量控制",
            "质量控制方式",
            "质量参数名",
            "质量值",
            "比特率",
            "进阶质量控制",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "质量页缺少常驻文本「{expected}」：{texts:#?}"
            );
        }
        // C11/F2：说明/控制方式/质量值各有信息图标入口；图标为图元绘制（圆环），
        // 不再依赖 `ⓘ`（U+24D8）字形。
        assert!(
            info_icons >= 3,
            "质量页应渲染 3 个图元信息图标，实际 {info_icons} 个圆形图元"
        );
        assert!(
            !texts.iter().any(|text| text == "ⓘ"),
            "信息图标不应再依赖 U+24D8 文本字形：{texts:#?}"
        );
    }

    #[test]
    fn renders_quality_page_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-quality-page-ui-test")),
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
