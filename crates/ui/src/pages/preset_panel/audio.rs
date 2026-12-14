//! 音频参数（与 3FUI 6.6.8 `Form_v6_参数面板_音频参数` 对齐）：
//! 音频编码器、质量（比特率/两组质量参数名+值）、规格（采样率/位深度/声道布局）、响度标准化。
//!
//! - 编码器 / 支持说明 / 可用性只作为下拉项 tooltip(3FUI `.vb`:58-70)；
//! - 编码器为空、复制流或禁用时清空比特率/质量/规格并复位响度(3FUI `.vb`:33-56)；
//! - 响度滑条范围/默认值/刻度文字按 Designer:174-202、:249-283、:330-370；
//! - ：比特率与质量参数双向互斥清空，但**只在用户编辑时**触发；加载/初始化旧预设
//!   不产生编辑事件，因此保留双方原值（偏离上游“加载时清比特率”）
//! - ：质量/规格控件使用常驻短标签，不靠水印表达含义。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::encoder::{
    AudioEncoderData, AudioParam, audio_encoders, audio_quality_arg_candidates, find_audio_encoder,
};
use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::events::UiCommand;
use crate::pages::preset_panel::{
    audio_bit_depth_options, audio_channels_options, audio_encoder_available,
    audio_sample_rate_options, format_number, parse_f64,
};
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;

/// 3FUI 音频比特率候选（第一项为空，可自行输入）。
const AUDIO_BITRATE_OPTIONS: [&str; 11] = [
    "", "96k", "128k", "192k", "256k", "320k", "384k", "448k", "512k", "640k", "1411k",
];

/// 下拉框水印(3FUI Designer `WaterText`)。
const WATER_AUDIO_ENCODER: &str = "选择音频编码器";
const WATER_BITRATE: &str = "选择或填写比特率";
const WATER_QUALITY_NAME: &str = "选择质量参数名";
const WATER_QUALITY_NAME2: &str = "选择第二质量参数名";
const WATER_QUALITY_VALUE: &str = "质量值";
const WATER_SAMPLE_RATE: &str = "-ar";
const WATER_BIT_DEPTH: &str = "-sample_fmt";
const WATER_CHANNELS: &str = "-channel_layout";

/// 质量分组的常驻短标签（不靠水印表达含义）。
const LABEL_BITRATE: &str = "比特率";
const LABEL_QUALITY_NAME: &str = "质量参数名";
const LABEL_QUALITY_VALUE: &str = "质量值";
const LABEL_QUALITY_NAME2: &str = "第二质量参数名";
const LABEL_QUALITY_VALUE2: &str = "第二质量值";

///  互斥提示：上游没有额外提示，本实现按 补充常驻中性说明。
const NOTE_AUDIO_MUTEX: &str =
    "比特率与质量参数二选一：填写一侧会清空另一侧；加载旧预设时保留双方原值，保存前请自行取舍";

///  编辑来源：只有用户编辑才触发互斥清空（加载预设不产生编辑事件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioEdit {
    /// 用户编辑了比特率。
    Bitrate,
    /// 用户编辑了任一组质量参数名/值。
    Quality,
}

/// 3FUI 分组标题/说明原文（Designer:850、:798、:603、:404）。
const TITLE_AUDIO_ENCODER: &str = "音频编码器";
const TITLE_QUALITY: &str = "质量";
const NOTE_QUALITY: &str = "CBR 直接写比特率，VBR 通过对应参数名和值来实现";
const TITLE_SPEC: &str = "规格";
const TITLE_LOUDNESS: &str = "响度标准化";
const NOTE_LOUDNESS: &str = "歌曲细节少可适当拉响，电影细节多需要放静并提升动态；勾选上才有效";

/// 规格行说明（3FUI HCL_采样率/HCL_位深度/HCL_声道布局 原文）。
const NOTE_SAMPLE_RATE: &str = "采样并非越高越好，需要适配目标设备";
const NOTE_BIT_DEPTH: &str = "注意查询编码器所支持的位深；WAV 是通过编码器名称选择的";
const NOTE_CHANNELS: &str = "如果使用 CBR 则需要注意增加比特率";

/// 3FUI 音频页控件宽度（96 DPI 逻辑像素；`ModernComboBox`/`ModernTextBox` 的 `Size.Width`）。
///
/// 依据 inventory-3fui.json `Form_v6_参数面板_音频参数`：
/// `MCB_音频编码器` 250、`MCB_质量参数名`/`MCB_质量参数名2` 200、`MTB_质量值`/`MTB_质量值2` 80、
/// `MCB_采样率`/`MCB_位深度`/`MCB_声道布局` 160、`MCB_比特率` 200。
const AUDIO_ENCODER_WIDTH: f32 = 250.0;
const QUALITY_NAME_WIDTH: f32 = 200.0;
const QUALITY_VALUE_WIDTH: f32 = 80.0;
const SPEC_COMBO_WIDTH: f32 = 160.0;
const BITRATE_WIDTH: f32 = 200.0;

/// 两组质量参数并排所需的页面内容宽度。
///
/// 3FUI 用一行放下「参数名 200 + 10 + 值 80 + 80 + 参数名 200 + 10 + 值 80 = 660」；
/// 我方按 用常驻短标签，两组同排约需 870。内容宽度（最小窗口 1184 → 734）不足时
/// 按 6.6.8「窄窗口允许换行」回退为两组各一行，保证标签/输入不被裁切。
const QUALITY_TWO_COLUMN_MIN_WIDTH: f32 = 900.0;
/// 两组质量参数的列间距（3FUI 两组之间 80，减去常驻标签占用后取 16）。
const QUALITY_GROUP_GAP: f32 = 16.0;

/// 响度三列宽度：3FUI `Panel10` 250、`Panel11` 200、`Panel14` 200，列间隔 5。
const LOUDNESS_COLUMN_WIDTHS: [f32; 3] = [250.0, 200.0, 200.0];
/// 响度列间隔（3FUI `JustEmptyControl2`/`JustEmptyControl3` 宽 5）。
const LOUDNESS_COLUMN_GAP: f32 = 5.0;

/// 响度滑条范围 / 默认值（Designer `ETB_目标响度`、`ETB_动态范围`、`ETB_峰值电平`）。
const TARGET_MIN: f64 = -36.0;
const TARGET_MAX: f64 = -8.0;
const TARGET_DEFAULT: f64 = -24.0;
const RANGE_MIN: f64 = 1.0;
const RANGE_MAX: f64 = 40.0;
const RANGE_DEFAULT: f64 = 1.0;
const PEAK_MIN: f64 = -5.0;
const PEAK_MAX: f64 = 0.0;
const PEAK_DEFAULT: f64 = -1.0;

/// 响度刻度（按滑条从上到下排列）。
const TARGET_TICKS: &[(&str, f64)] = &[
    ("最响允许", -8.0),
    ("最响建议 -12", -12.0),
    ("-16 综合推荐", -16.0),
    ("-23 国际标准", -23.0),
    ("我国标准 -24", -24.0),
    ("最静允许", -36.0),
];
const RANGE_TICKS: &[(&str, f64)] = &[
    ("允许最大", 40.0),
    ("20~30 星际穿越", 30.0),
    ("10~15 常规内容推荐", 10.0),
    ("允许最小", 1.0),
];
const PEAK_TICKS: &[(&str, f64)] = &[("理论最佳", 0.0), ("最常用 -1", -1.0), ("失真严重", -5.0)];

/// 3FUI `音频编码器数据.下拉提示文本` 的等价生成（描述 / 命令 / 默认附加 / 参数分组 / 支持 / ID）。
fn audio_encoder_tooltip(data: &AudioEncoderData) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !data.description.is_empty() {
        parts.push(data.description.clone());
    }
    if !data.command_name.is_empty() {
        parts.push(if data.is_disabled {
            "命令：-an".to_owned()
        } else {
            format!("命令：-c:a {}", data.command_name)
        });
    }
    if !data.extra_default_params.is_empty() {
        let text = data
            .extra_default_params
            .iter()
            .map(AudioParam::command_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !text.is_empty() {
            parts.push(format!("默认附加：{text}"));
        }
    }
    push_param_group(&mut parts, "质量/码率", &data.quality_params);
    push_param_group(&mut parts, "进阶参数", &data.special_params);
    if !data.support_note.is_empty() {
        parts.push(format!("支持：{}", data.support_note));
    }
    if !data.private_id.is_empty() {
        parts.push(format!("ID：{}", data.private_id));
    }
    parts.join("\n\n")
}

/// 参数分组文本（3FUI `添加参数分组`）。
fn push_param_group(parts: &mut Vec<String>, title: &str, params: &[AudioParam]) {
    if params.is_empty() {
        return;
    }
    let mut lines = vec![format!("{title}：")];
    for param in params {
        let text = param.help_text();
        if !text.is_empty() {
            lines.push(format!("  {text}"));
        }
    }
    if lines.len() > 1 {
        parts.push(lines.join("\n"));
    }
}

/// 编码器为空 / 复制流 / 禁用时，3FUI 会清空其他音频参数(`.vb`:33-38)。
fn encoder_requires_clear(encoder_id: &str) -> bool {
    let encoder_id = encoder_id.trim();
    if encoder_id.is_empty() {
        return true;
    }
    find_audio_encoder(encoder_id).is_some_and(|data| data.is_copy || data.is_disabled)
}

/// 清空其他音频参数并复位响度(3FUI `.vb`:40-56)；返回是否发生了修改。
fn clear_other_audio_params(preset: &mut PresetV6) -> bool {
    let mut changed = false;
    for field in [
        &mut preset.audio_bitrate,
        &mut preset.audio_quality_param_name,
        &mut preset.audio_quality_value,
        &mut preset.audio_quality_param_name2,
        &mut preset.audio_quality_value2,
        &mut preset.audio_channels,
        &mut preset.audio_bit_depth,
        &mut preset.audio_sample_rate,
    ] {
        if !field.is_empty() {
            field.clear();
            changed = true;
        }
    }
    for enabled in [
        &mut preset.loudnorm_target_enabled,
        &mut preset.loudnorm_range_enabled,
        &mut preset.loudnorm_peak_enabled,
    ] {
        if *enabled {
            *enabled = false;
            changed = true;
        }
    }
    for (field, value) in [
        (
            &mut preset.loudnorm_target,
            format_number(TARGET_DEFAULT, 0),
        ),
        (&mut preset.loudnorm_range, format_number(RANGE_DEFAULT, 0)),
        (&mut preset.loudnorm_peak, format_number(PEAK_DEFAULT, 1)),
    ] {
        if *field != value {
            *field = value;
            changed = true;
        }
    }
    changed
}

/// 两组质量参数（参数名/值）是否已有内容（3FUI“已设置音频质量参数”）。
fn quality_configured(preset: &PresetV6) -> bool {
    [
        preset.audio_quality_param_name.as_str(),
        preset.audio_quality_value.as_str(),
        preset.audio_quality_param_name2.as_str(),
        preset.audio_quality_value2.as_str(),
    ]
    .iter()
    .any(|text| !text.trim().is_empty())
}

/// 清空两组质量参数名/值，返回是否修改。
fn clear_quality_params(preset: &mut PresetV6) -> bool {
    let mut changed = false;
    for field in [
        &mut preset.audio_quality_param_name,
        &mut preset.audio_quality_value,
        &mut preset.audio_quality_param_name2,
        &mut preset.audio_quality_value2,
    ] {
        if !field.is_empty() {
            field.clear();
            changed = true;
        }
    }
    changed
}

/// 清空比特率，返回是否修改。
fn clear_bitrate(preset: &mut PresetV6) -> bool {
    if preset.audio_bitrate.is_empty() {
        false
    } else {
        preset.audio_bitrate.clear();
        true
    }
}

/// 按编辑来源执行互斥清空，返回是否修改。
///
/// - 用户把比特率改为非空 → 清空两组质量参数；
/// - 用户编辑质量参数且质量参数已设置 → 清空比特率。
///
/// 该函数只由控件 `.changed` 调用；加载/初始化预设不会经过这里，因而不清值。
fn apply_audio_exclusion(preset: &mut PresetV6, edit: AudioEdit) -> bool {
    match edit {
        AudioEdit::Bitrate => {
            if preset.audio_bitrate.trim().is_empty() {
                false
            } else {
                clear_quality_params(preset)
            }
        }
        AudioEdit::Quality => {
            if quality_configured(preset) {
                clear_bitrate(preset)
            } else {
                false
            }
        }
    }
}

/// 音频编码器下拉：候选项使用 3FUI `下拉提示文本` 作为逐项 tooltip，未找到的 ID 原样显示。
fn audio_encoder_combo(ui: &mut egui::Ui, state: &AppState, current_id: &str) -> Option<String> {
    let theme = crate::theme::current(ui.ctx());
    let selected_display = find_audio_encoder(current_id)
        .map(|encoder| encoder.display_name.clone())
        .unwrap_or_else(|| current_id.to_owned());
    let mut chosen: Option<String> = None;
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = theme.control_height;
        let selected_text = if selected_display.trim().is_empty() {
            egui::RichText::new(WATER_AUDIO_ENCODER).color(theme.text_weak)
        } else {
            egui::RichText::new(selected_display.clone()).color(theme.text)
        };
        egui::ComboBox::from_id_salt("audio-encoder")
            .width(AUDIO_ENCODER_WIDTH)
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                ui.set_min_width(320.0);
                // 3FUI 首项为空字符串：显示空白行（点击即清除选择）。
                let clicked = ui
                    .add_sized(
                        egui::vec2(ui.available_width().max(120.0), 20.0),
                        egui::Button::selectable(current_id.trim().is_empty(), ""),
                    )
                    .clicked();
                if clicked && !current_id.trim().is_empty() {
                    chosen = Some(String::new());
                    ui.close();
                }
                for encoder in audio_encoders() {
                    let available = audio_encoder_available(
                        state,
                        &encoder.command_name,
                        encoder.is_copy || encoder.is_disabled,
                    );
                    let response = ui
                        .selectable_label(
                            selected_display == encoder.display_name,
                            encoder.display_name.clone(),
                        )
                        .on_hover_text(encoder_item_tooltip(encoder, available));
                    if response.clicked() {
                        chosen = Some(encoder.private_id.clone());
                        ui.close();
                    }
                }
            });
    });
    chosen
}

/// 下拉项 tooltip：3FUI 下拉提示文本 + 本机可用性（移植必需的能力提示）。
fn encoder_item_tooltip(encoder: &AudioEncoderData, available: bool) -> String {
    let mut tooltip = audio_encoder_tooltip(encoder);
    if !available {
        tooltip.push_str("\n\n本机 ffmpeg 不支持该编码器");
    }
    tooltip
}

/// 音频参数页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    // 3FUI `Form_Load` / `MCB_音频编码器_SelectedIndexChanged`：需要清空时先清空。
    if encoder_requires_clear(&state.preset.audio_encoder_id)
        && clear_other_audio_params(&mut state.preset)
    {
        state.preset_modified = true;
    }

    widgets::page_scroll(ui, "param-audio", |ui| {
        // ---- 音频编码器 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, TITLE_AUDIO_ENCODER, "");
            ui.add_space(2.0);
            let current_id = state.preset.audio_encoder_id.clone();
            if let Some(new_id) = audio_encoder_combo(ui, state, &current_id) {
                state.preset.audio_encoder_id = new_id;
                state.preset_modified = true;
                if encoder_requires_clear(&state.preset.audio_encoder_id) {
                    let _ = clear_other_audio_params(&mut state.preset);
                }
            }
        });
        ui.add_space(0.0);

        // ---- 质量（3FUI：比特率 + 两组质量参数名/值 常驻标签 + 互斥）----
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, TITLE_QUALITY, NOTE_QUALITY)
                .on_hover_text(NOTE_AUDIO_MUTEX);
            ui.add_space(0.0);
            let bitrate_options: Vec<String> = AUDIO_BITRATE_OPTIONS
                .iter()
                .map(|value| (*value).to_owned())
                .collect();
            let mut bitrate_changed = false;
            // 3FUI `Panel1`：`MCB_比特率` 在行首 200 宽（无水印标签列） 用紧凑常驻标签。
            let row_height = theme.row_height;
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    inline_label(
                        ui,
                        LABEL_BITRATE,
                        "填写比特率会清空两组质量参数（CBR 方式）；与质量参数二选一",
                    );
                    bitrate_changed = widgets::editable_combo(
                        ui,
                        "audio-bitrate",
                        &mut state.preset.audio_bitrate,
                        &bitrate_options,
                        BITRATE_WIDTH,
                        WATER_BITRATE,
                    )
                    .changed();
                },
            );
            if bitrate_changed {
                state.preset_modified = true;
                // 仅在用户编辑比特率且非空时清空质量参数。
                if apply_audio_exclusion(&mut state.preset, AudioEdit::Bitrate) {
                    state.preset_modified = true;
                }
            }
            ui.add_space(0.0);
            // 质量参数候选：来自音频编码器数据库并集（3FUI 行为）。
            let quality_options: Vec<String> = audio_quality_arg_candidates();
            let mut quality_changed = false;
            // 3FUI Panel3 把两组质量参数放在同一行（第一组在左、第二组在右）；
            //  的常驻短标签更宽，窄窗口（6.6.8「允许换行」）回退为两组各一行。
            let mut name1 = state.preset.audio_quality_param_name.clone();
            let mut name2 = state.preset.audio_quality_param_name2.clone();
            let mut value1 = state.preset.audio_quality_value.clone();
            let mut value2 = state.preset.audio_quality_value2.clone();
            let two_columns = ui.available_width() >= QUALITY_TWO_COLUMN_MIN_WIDTH;
            if two_columns {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), theme.row_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        quality_changed |= quality_group(
                            ui,
                            LABEL_QUALITY_NAME,
                            LABEL_QUALITY_VALUE,
                            "质量参数名：来自音频编码器数据库的合法参数名；与比特率互斥",
                            "质量值：该质量参数的取值；与比特率互斥",
                            "audio-quality-name-1",
                            "audio-quality-value-1",
                            WATER_QUALITY_NAME,
                            &mut name1,
                            &mut value1,
                            &quality_options,
                        );
                        ui.add_space(QUALITY_GROUP_GAP);
                        quality_changed |= quality_group(
                            ui,
                            LABEL_QUALITY_NAME2,
                            LABEL_QUALITY_VALUE2,
                            "第二质量参数名：可再指定一组质量参数；与比特率互斥",
                            "第二质量值：第二组质量参数的取值；与比特率互斥",
                            "audio-quality-name-2",
                            "audio-quality-value-2",
                            WATER_QUALITY_NAME2,
                            &mut name2,
                            &mut value2,
                            &quality_options,
                        );
                    },
                );
            } else {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), theme.row_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        quality_changed |= quality_group(
                            ui,
                            LABEL_QUALITY_NAME,
                            LABEL_QUALITY_VALUE,
                            "质量参数名：来自音频编码器数据库的合法参数名；与比特率互斥",
                            "质量值：该质量参数的取值；与比特率互斥",
                            "audio-quality-name-1",
                            "audio-quality-value-1",
                            WATER_QUALITY_NAME,
                            &mut name1,
                            &mut value1,
                            &quality_options,
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), theme.row_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        quality_changed |= quality_group(
                            ui,
                            LABEL_QUALITY_NAME2,
                            LABEL_QUALITY_VALUE2,
                            "第二质量参数名：可再指定一组质量参数；与比特率互斥",
                            "第二质量值：第二组质量参数的取值；与比特率互斥",
                            "audio-quality-name-2",
                            "audio-quality-value-2",
                            WATER_QUALITY_NAME2,
                            &mut name2,
                            &mut value2,
                            &quality_options,
                        );
                    },
                );
            }
            if quality_changed {
                state.preset.audio_quality_param_name = name1;
                state.preset.audio_quality_value = value1;
                state.preset.audio_quality_param_name2 = name2;
                state.preset.audio_quality_value2 = value2;
                state.preset_modified = true;
                // 仅在用户编辑质量参数且已设置时清空比特率。
                if apply_audio_exclusion(&mut state.preset, AudioEdit::Quality) {
                    state.preset_modified = true;
                }
            }
        });
        ui.add_space(0.0);

        // ---- 规格（3FUI：采样率 / 位深度 / 声道布局 + 行内说明）----
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, TITLE_SPEC, "");
            let mut changed = false;
            changed |= spec_row_editable(
                ui,
                theme,
                "采样率",
                "-ar",
                "audio-sample-rate",
                &mut state.preset.audio_sample_rate,
                audio_sample_rate_options(),
                WATER_SAMPLE_RATE,
                NOTE_SAMPLE_RATE,
            );
            changed |= spec_row_editable(
                ui,
                theme,
                "位深度",
                "-sample_fmt",
                "audio-bit-depth",
                &mut state.preset.audio_bit_depth,
                audio_bit_depth_options(),
                WATER_BIT_DEPTH,
                NOTE_BIT_DEPTH,
            );
            changed |= spec_row_editable(
                ui,
                theme,
                "声道布局",
                "-channel_layout",
                "audio-channel-layout",
                &mut state.preset.audio_channels,
                audio_channels_options(),
                WATER_CHANNELS,
                NOTE_CHANNELS,
            );
            if changed {
                state.preset_modified = true;
            }
        });
        ui.add_space(0.0);

        // ---- 响度标准化（3FUI：三条竖排滑条 + 勾选 + 刻度）----
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, TITLE_LOUDNESS, NOTE_LOUDNESS);
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                loudness_column(
                    ui,
                    theme,
                    LOUDNESS_COLUMN_WIDTHS[0],
                    "目标响度 LUFS",
                    &mut state.preset.loudnorm_target_enabled,
                    &mut state.preset.loudnorm_target,
                    TARGET_MIN..=TARGET_MAX,
                    TARGET_DEFAULT,
                    0,
                    TARGET_TICKS,
                    widgets::SliderTone::IndianRed,
                );
                ui.add_space(LOUDNESS_COLUMN_GAP);
                loudness_column(
                    ui,
                    theme,
                    LOUDNESS_COLUMN_WIDTHS[1],
                    "动态范围 LU",
                    &mut state.preset.loudnorm_range_enabled,
                    &mut state.preset.loudnorm_range,
                    RANGE_MIN..=RANGE_MAX,
                    RANGE_DEFAULT,
                    0,
                    RANGE_TICKS,
                    widgets::SliderTone::OliveDrab,
                );
                ui.add_space(LOUDNESS_COLUMN_GAP);
                loudness_column(
                    ui,
                    theme,
                    LOUDNESS_COLUMN_WIDTHS[2],
                    "峰值电平 dBTP",
                    &mut state.preset.loudnorm_peak_enabled,
                    &mut state.preset.loudnorm_peak,
                    PEAK_MIN..=PEAK_MAX,
                    PEAK_DEFAULT,
                    1,
                    PEAK_TICKS,
                    widgets::SliderTone::CornflowerBlue,
                );
            });
        });
    });
}

///  常驻短标签（带 tooltip）；不依赖水印表达含义。
///
/// 标签 → 控件的水平间距由 [`widgets::inline_label`] 统一给出（token
/// `widgets::FORM_LABEL_GAP`），调用方不再自己 `add_space`。
fn inline_label(ui: &mut egui::Ui, text: &'static str, tooltip: &'static str) {
    widgets::inline_label(ui, text, Some(tooltip));
}

/// 一组质量参数（常驻标签 + 参数名下拉 + 常驻值标签 + 值输入框）。
///
/// 3FUI `Panel3` 的一组 = `MCB_质量参数名`(200) + 10 + `MTB_质量值`(80) 的常驻
/// 短标签插在各自控件左侧，因此一组宽度随标签长度变化。
#[allow(clippy::too_many_arguments)]
fn quality_group(
    ui: &mut egui::Ui,
    label_name: &'static str,
    label_value: &'static str,
    name_tooltip: &'static str,
    value_tooltip: &'static str,
    name_id: &'static str,
    value_id: &'static str,
    water_name: &'static str,
    name: &mut String,
    value: &mut String,
    options: &[String],
) -> bool {
    let mut changed = false;
    inline_label(ui, label_name, name_tooltip);
    if widgets::editable_combo(ui, name_id, name, options, QUALITY_NAME_WIDTH, water_name).changed()
    {
        changed = true;
    }
    ui.add_space(widgets::FORM_LABEL_GAP);
    inline_label(ui, label_value, value_tooltip);
    if widgets::text_field(
        ui,
        value_id,
        value,
        WATER_QUALITY_VALUE,
        QUALITY_VALUE_WIDTH,
    )
    .changed()
    {
        changed = true;
    }
    changed
}

/// 规格行：可编辑下拉框（160，3FUI 原宽）+ 常驻短标签 + 右侧灰色说明。
///
/// 3FUI `Panel4/5/6`：`MCB_采样率/位深度/声道布局` 在行首 160 宽，`HCL_*` 紧随其后
/// 显示「采样率/位深度/声道布局」+ 说明；这里保持同一行的「下拉 → 标签 → 说明」顺序。
#[allow(clippy::too_many_arguments)]
fn spec_row_editable(
    ui: &mut egui::Ui,
    theme: Theme,
    label: &'static str,
    param: &'static str,
    id_salt: &'static str,
    value: &mut String,
    options: &[&str],
    water_text: &'static str,
    hint: &'static str,
) -> bool {
    let mut current = value.clone();
    let options: Vec<String> = options.iter().map(|value| (*value).to_owned()).collect();
    let changed = ui
        .allocate_ui_with_layout(
            egui::vec2(ui.available_width(), theme.row_height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let mut changed = false;
                if widgets::editable_combo(
                    ui,
                    id_salt,
                    &mut current,
                    &options,
                    SPEC_COMBO_WIDTH,
                    water_text,
                )
                .changed()
                {
                    changed = true;
                }
                ui.add_space(widgets::FORM_LABEL_GAP);
                ui.label(
                    egui::RichText::new(label)
                        .size(theme.font_body)
                        .color(theme.text),
                )
                .on_hover_text(format!("{label}（{param}）"));
                ui.add_space(widgets::FORM_LABEL_GAP);
                widgets::wrapped_label(ui, hint, theme.text_secondary, theme.font_small);
                changed
            },
        )
        .inner;
    if changed {
        *value = current;
    }
    changed
}

/// 一列「竖排滑条 + 刻度 + 数值 + 底部启用勾选」的响度参数。
///
/// 3FUI `Panel10/Panel11/Panel14`：`ExcellentTrackBar` Dock=Fill 在上，
/// `ModernCheckBox` Dock=Bottom 在滑条下方；列宽 250/200/200、间隔 5。
#[allow(clippy::too_many_arguments)]
fn loudness_column(
    ui: &mut egui::Ui,
    theme: Theme,
    width: f32,
    label: &str,
    enabled: &mut bool,
    value_text: &mut String,
    range: std::ops::RangeInclusive<f64>,
    default: f64,
    decimals: usize,
    ticks: &[(&str, f64)],
    tone: widgets::SliderTone,
) {
    const BODY_HEIGHT: f32 = 146.0;
    const FOOTER_HEIGHT: f32 = 38.0;
    const SLIDER_HEIGHT: f32 = BODY_HEIGHT - 20.0;
    let body_fill = if theme.is_light() {
        theme.card_elevated
    } else {
        egui::Color32::from_rgb(39, 39, 39)
    };
    ui.allocate_ui_with_layout(
        egui::vec2(width, BODY_HEIGHT + FOOTER_HEIGHT),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut value = parse_f64(value_text, default).clamp(*range.start(), *range.end());
            egui::Frame::NONE
                .fill(body_fill)
                .corner_radius(egui::CornerRadius::same(6))
                .show(ui, |ui| {
                    ui.set_min_width(width);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, BODY_HEIGHT),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.add_space(10.0);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                let content_width = 42.0 + 4.0 + 110.0;
                                ui.add_space(((width - content_width) * 0.5).max(4.0));
                                let options = widgets::ParamSliderOptions::audio_loudness(
                                    tone,
                                    SLIDER_HEIGHT,
                                )
                                .with_decimals(decimals)
                                .with_step(if decimals == 0 { 1.0 } else { 0.1 });
                                let response = widgets::param_slider(
                                    ui,
                                    ("audio-loudness", label),
                                    &mut value,
                                    range.clone(),
                                    options,
                                );
                                if response.changed() {
                                    *value_text = format_number(value, decimals);
                                }
                                ui.add_space(4.0);
                                tick_labels(ui, &theme, ticks, SLIDER_HEIGHT);
                            });
                        },
                    );
                });
            egui::Frame::NONE
                .fill(theme.list_surface)
                .corner_radius(egui::CornerRadius::same(6))
                .show(ui, |ui| {
                    ui.set_min_width(width);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, FOOTER_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(10.0);
                            super::tone_checkbox(ui, label, enabled, tone.color(&theme));
                        },
                    );
                });
            if *enabled && value_text.trim().is_empty() {
                *value_text = format_number(default, decimals);
            }
        },
    );
}

/// 沿滑条高度均匀排布的刻度文字（对应 3FUI `ExcellentTrackBar.Labels`）。
fn tick_labels(ui: &mut egui::Ui, theme: &Theme, ticks: &[(&str, f64)], height: f32) {
    let item_height = theme.font_small + 4.0;
    let gaps = (ticks.len().saturating_sub(1)).max(1) as f32;
    let gap = ((height - item_height * ticks.len() as f32) / gaps).max(1.0);
    ui.allocate_ui_with_layout(
        egui::vec2(110.0, height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (index, (tick, _)) in ticks.iter().enumerate() {
                if index > 0 {
                    ui.add_space(gap);
                }
                ui.label(
                    egui::RichText::new(*tick)
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_preset() -> PresetV6 {
        PresetV6::default()
    }

    #[test]
    fn loudness_ranges_defaults_and_ticks_match_3fui_designer() {
        assert_eq!(
            (TARGET_MIN, TARGET_MAX, TARGET_DEFAULT),
            (-36.0, -8.0, -24.0)
        );
        assert_eq!((RANGE_MIN, RANGE_MAX, RANGE_DEFAULT), (1.0, 40.0, 1.0));
        assert_eq!((PEAK_MIN, PEAK_MAX, PEAK_DEFAULT), (-5.0, 0.0, -1.0));
        // 刻度文字按滑条从上到下（位置降序）排列。
        let target_texts: Vec<&str> = TARGET_TICKS.iter().map(|(text, _)| *text).collect();
        assert_eq!(
            target_texts,
            [
                "最响允许",
                "最响建议 -12",
                "-16 综合推荐",
                "-23 国际标准",
                "我国标准 -24",
                "最静允许",
            ]
        );
        let range_texts: Vec<&str> = RANGE_TICKS.iter().map(|(text, _)| *text).collect();
        assert_eq!(
            range_texts,
            [
                "允许最大",
                "20~30 星际穿越",
                "10~15 常规内容推荐",
                "允许最小",
            ]
        );
        let peak_texts: Vec<&str> = PEAK_TICKS.iter().map(|(text, _)| *text).collect();
        assert_eq!(peak_texts, ["理论最佳", "最常用 -1", "失真严重"]);
        for ticks in [TARGET_TICKS, RANGE_TICKS, PEAK_TICKS] {
            let positions: Vec<f64> = ticks.iter().map(|(_, position)| *position).collect();
            let mut sorted = positions.clone();
            sorted.sort_by(|a, b| b.partial_cmp(a).expect("刻度位置应为有限数"));
            assert_eq!(positions, sorted, "刻度需按位置降序（上→下）排列");
        }
    }

    #[test]
    fn encoder_requires_clear_matches_3fui_logic() {
        assert!(encoder_requires_clear(""));
        let copy = audio_encoders()
            .iter()
            .find(|data| data.is_copy)
            .expect("音频编码器数据库应有复制流项");
        assert!(encoder_requires_clear(&copy.private_id));
        let disabled = audio_encoders()
            .iter()
            .find(|data| data.is_disabled)
            .expect("音频编码器数据库应有禁用项");
        assert!(encoder_requires_clear(&disabled.private_id));
        let normal = audio_encoders()
            .iter()
            .find(|data| !data.is_copy && !data.is_disabled)
            .expect("音频编码器数据库应有普通编码器");
        assert!(!encoder_requires_clear(&normal.private_id));
        assert!(!encoder_requires_clear("unknown-custom-id"));
    }

    #[test]
    fn clear_other_audio_params_resets_every_field_like_3fui() {
        let mut preset = test_preset();
        preset.audio_bitrate = "320k".to_owned();
        preset.audio_quality_param_name = "-q:a".to_owned();
        preset.audio_quality_value = "2".to_owned();
        preset.audio_quality_param_name2 = "-aac_at_quality".to_owned();
        preset.audio_quality_value2 = "1".to_owned();
        preset.audio_channels = "stereo".to_owned();
        preset.audio_bit_depth = "s16".to_owned();
        preset.audio_sample_rate = "48000".to_owned();
        preset.loudnorm_target_enabled = true;
        preset.loudnorm_range_enabled = true;
        preset.loudnorm_peak_enabled = true;
        preset.loudnorm_target = "-16".to_owned();
        preset.loudnorm_range = "20".to_owned();
        preset.loudnorm_peak = "-3".to_owned();

        assert!(clear_other_audio_params(&mut preset));
        assert!(preset.audio_bitrate.is_empty());
        assert!(preset.audio_quality_param_name.is_empty());
        assert!(preset.audio_quality_value.is_empty());
        assert!(preset.audio_quality_param_name2.is_empty());
        assert!(preset.audio_quality_value2.is_empty());
        assert!(preset.audio_channels.is_empty());
        assert!(preset.audio_bit_depth.is_empty());
        assert!(preset.audio_sample_rate.is_empty());
        assert!(!preset.loudnorm_target_enabled);
        assert!(!preset.loudnorm_range_enabled);
        assert!(!preset.loudnorm_peak_enabled);
        assert_eq!(preset.loudnorm_target, "-24");
        assert_eq!(preset.loudnorm_range, "1");
        assert_eq!(preset.loudnorm_peak, "-1");
        // 已经清空/复位后不再报告修改，避免渲染期间反复置脏。
        assert!(!clear_other_audio_params(&mut preset));
    }

    #[test]
    fn encoder_tooltip_matches_3fui_dropdown_text_composition() {
        let mut data = audio_encoders()[0].clone();
        data.description = "描述".to_owned();
        data.command_name = "aac".to_owned();
        data.is_copy = false;
        data.is_disabled = false;
        data.extra_default_params = vec![AudioParam::with_default("-aac_coder", "", "", "nmr")];
        data.quality_params = vec![AudioParam::new("-q:a", "0~2")];
        data.special_params = vec![AudioParam::new("-aac_at_mode", "auto/cbr/abr/cvbr/vbr")];
        data.support_note = "支持说明".to_owned();
        data.private_id = "aac.test".to_owned();
        assert_eq!(
            audio_encoder_tooltip(&data),
            "描述\n\n命令：-c:a aac\n\n默认附加：-aac_coder nmr\n\n质量/码率：\n  -q:a 0~2\n\n进阶参数：\n  -aac_at_mode auto/cbr/abr/cvbr/vbr\n\n支持：支持说明\n\nID：aac.test"
        );
        // 禁用项命令显示为 -an（3FUI `下拉提示文本`）。
        data.is_disabled = true;
        data.description.clear();
        data.extra_default_params.clear();
        data.quality_params.clear();
        data.special_params.clear();
        data.support_note.clear();
        data.private_id.clear();
        assert_eq!(audio_encoder_tooltip(&data), "命令：-an");
    }

    #[test]
    fn watermarks_match_3fui_designer() {
        assert_eq!(WATER_AUDIO_ENCODER, "选择音频编码器");
        assert_eq!(WATER_BITRATE, "选择或填写比特率");
        assert_eq!(WATER_QUALITY_NAME, "选择质量参数名");
        assert_eq!(WATER_QUALITY_NAME2, "选择第二质量参数名");
        assert_eq!(WATER_QUALITY_VALUE, "质量值");
        assert_eq!(WATER_SAMPLE_RATE, "-ar");
        assert_eq!(WATER_BIT_DEPTH, "-sample_fmt");
        assert_eq!(WATER_CHANNELS, "-channel_layout");
        assert_eq!(AUDIO_BITRATE_OPTIONS.len(), 11);
        assert_eq!(AUDIO_BITRATE_OPTIONS[0], "");
        assert_eq!(
            NOTE_QUALITY,
            "CBR 直接写比特率，VBR 通过对应参数名和值来实现"
        );
        assert_eq!(
            NOTE_LOUDNESS,
            "歌曲细节少可适当拉响，电影细节多需要放静并提升动态；勾选上才有效"
        );
    }

    #[test]
    fn mutual_exclusion_clears_other_side_only_on_user_edit() {
        // 用户把比特率改为非空 → 清空两组质量参数名/值。
        let mut preset = test_preset();
        preset.audio_quality_param_name = "-q:a".to_owned();
        preset.audio_quality_value = "2".to_owned();
        preset.audio_quality_param_name2 = "-aac_at_quality".to_owned();
        preset.audio_quality_value2 = "1".to_owned();
        assert!(quality_configured(&preset));
        preset.audio_bitrate = "320k".to_owned();
        assert!(apply_audio_exclusion(&mut preset, AudioEdit::Bitrate));
        assert!(preset.audio_bitrate == "320k", "比特率本身保留");
        assert!(!quality_configured(&preset), "质量参数应被清空");
        assert!(preset.audio_quality_value.is_empty());
        assert!(preset.audio_quality_value2.is_empty());

        // 用户编辑质量参数且已设置 → 清空比特率。
        let mut preset = test_preset();
        preset.audio_bitrate = "320k".to_owned();
        preset.audio_quality_value = "4".to_owned();
        assert!(apply_audio_exclusion(&mut preset, AudioEdit::Quality));
        assert!(preset.audio_bitrate.is_empty(), "比特率应被清空");
        assert_eq!(preset.audio_quality_value, "4", "质量值本身保留");

        // 空比特率不触发清空；质量参数全空时不触发清空（上游边界语义）。
        let mut preset = test_preset();
        preset.audio_quality_param_name = "-q:a".to_owned();
        assert!(!apply_audio_exclusion(&mut preset, AudioEdit::Bitrate));
        assert!(!preset.audio_quality_param_name.is_empty());

        let mut preset = test_preset();
        preset.audio_bitrate = "128k".to_owned();
        assert!(!apply_audio_exclusion(&mut preset, AudioEdit::Quality));
        assert_eq!(preset.audio_bitrate, "128k");
    }

    ///  加载抑制：加载的旧预设同时含比特率与质量参数时，渲染期间不得清值。
    #[test]
    fn renders_audio_page_preserves_loaded_bitrate_and_quality() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-audio-load-test")),
            Settings::default(),
        );
        // 使用普通编码器，避免“编码器为空 → 清空其他音频参数”路径干扰断言。
        let normal = audio_encoders()
            .iter()
            .find(|data| !data.is_copy && !data.is_disabled && !data.private_id.is_empty())
            .expect("音频编码器数据库应有普通编码器")
            .private_id
            .clone();
        state.preset.audio_encoder_id = normal;
        state.preset.audio_bitrate = "320k".to_owned();
        state.preset.audio_quality_param_name = "-q:a".to_owned();
        state.preset.audio_quality_value = "2".to_owned();
        state.preset.audio_quality_param_name2 = "-aac_at_quality".to_owned();
        state.preset.audio_quality_value2 = "1".to_owned();

        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 1000.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
        assert_eq!(state.preset.audio_bitrate, "320k", "加载的比特率不得被清空");
        assert_eq!(state.preset.audio_quality_param_name, "-q:a");
        assert_eq!(state.preset.audio_quality_value, "2");
        assert_eq!(state.preset.audio_quality_param_name2, "-aac_at_quality");
        assert_eq!(state.preset.audio_quality_value2, "1");
    }

    /// 质量控件使用常驻短标签（不靠水印），互斥提示常驻可读。
    #[test]
    fn persistent_labels_describe_quality_controls() {
        assert_eq!(LABEL_BITRATE, "比特率");
        assert_eq!(LABEL_QUALITY_NAME, "质量参数名");
        assert_eq!(LABEL_QUALITY_VALUE, "质量值");
        assert_eq!(LABEL_QUALITY_NAME2, "第二质量参数名");
        assert_eq!(LABEL_QUALITY_VALUE2, "第二质量值");
        assert!(NOTE_AUDIO_MUTEX.contains("二选一"));
        assert!(NOTE_AUDIO_MUTEX.contains("加载旧预设时保留"));
    }

    #[test]
    fn renders_audio_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-audio-ui-test")),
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

    /// 在给定内容宽度下渲染音频页，返回最后一帧的文本几何。
    fn render_audio_texts(content_width: f32) -> Vec<(String, egui::Rect)> {
        let mut state = AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-audio-layout-{content_width}")),
            ),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 1200.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 1200.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        texts
    }

    fn find_rect(texts: &[(String, egui::Rect)], needle: &str) -> egui::Rect {
        texts
            .iter()
            .find(|(text, _)| text == needle)
            .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
            .1
    }

    /// 回归：1184/1280 窗口（内容宽 734/830）两组质量参数各占一行且不被裁切；
    /// 3FUI `Panel3` 的并排行在内容宽 ≥ 900（1440 窗口起）出现：第一组在左、第二组在右。
    #[test]
    fn quality_rows_fit_supported_widths() {
        for content_width in [734.0_f32, 830.0, 990.0] {
            let texts = render_audio_texts(content_width);
            for label in ["质量参数名", "质量值", "第二质量参数名", "第二质量值"]
            {
                let rect = find_rect(&texts, label);
                assert!(
                    rect.right() <= content_width + 0.5,
                    "宽度 {content_width} 下「{label}」被裁切：{rect:?}"
                );
            }
            for (text, rect) in &texts {
                if text == WATER_QUALITY_VALUE {
                    assert!(
                        rect.right() <= content_width + 0.5,
                        "宽度 {content_width} 下质量值输入框水印被裁切：{rect:?}"
                    );
                }
            }
            let name1 = find_rect(&texts, "质量参数名");
            let value1 = find_rect(&texts, "质量值");
            let name2 = find_rect(&texts, "第二质量参数名");
            let value2 = find_rect(&texts, "第二质量值");
            assert!(
                (name1.center().y - value1.center().y).abs() <= 2.0,
                "宽度 {content_width} 下第一组参数名/质量值不在同一行：{name1:?} vs {value1:?}"
            );
            assert!(
                (name2.center().y - value2.center().y).abs() <= 2.0,
                "宽度 {content_width} 下第二组参数名/质量值不在同一行：{name2:?} vs {value2:?}"
            );
            if content_width >= 900.0 {
                // 3FUI Panel3：两组并排（第一组在左，第二组在右）。
                assert!(
                    (name1.center().y - name2.center().y).abs() <= 2.0,
                    "宽度 {content_width} 下两组质量参数应并排：{name1:?} vs {name2:?}"
                );
                assert!(
                    name1.left() < name2.left(),
                    "宽度 {content_width} 下第一组应在左侧：{name1:?} vs {name2:?}"
                );
            } else {
                assert!(
                    name2.center().y > name1.center().y + 10.0,
                    "窄窗下第二组质量参数应独立成行：{name1:?} vs {name2:?}"
                );
            }
        }
    }

    /// 响度标准化：3FUI 三列并排（250 / 200 / 200，间隔 5），勾选在滑条下方。
    #[test]
    fn loudness_columns_follow_3fui_row_alignment() {
        // 最小窗口内容宽 734：250 + 5 + 200 + 5 + 200 = 660，必须同行不换行。
        let texts = render_audio_texts(734.0);
        let target = find_rect(&texts, "目标响度 LUFS");
        let range = find_rect(&texts, "动态范围 LU");
        let peak = find_rect(&texts, "峰值电平 dBTP");
        assert!(
            (target.center().y - range.center().y).abs() <= 2.0
                && (range.center().y - peak.center().y).abs() <= 2.0,
            "三列响度参数应同行：{target:?} / {range:?} / {peak:?}"
        );
        assert!(
            target.left() < range.left() && range.left() < peak.left(),
            "响度列顺序应为 目标响度→动态范围→峰值电平：{target:?} / {range:?} / {peak:?}"
        );
        assert!(
            peak.right() <= 734.0 + 0.5,
            "最小窗口下峰值列被裁切：{peak:?}"
        );
        assert_eq!(LOUDNESS_COLUMN_WIDTHS, [250.0, 200.0, 200.0]);
        assert_eq!(LOUDNESS_COLUMN_GAP, 5.0);
    }

    /// 关键控件顺序/宽度：用 layout_probe 断言 3FUI Designer 的 200/80/160 宽度，
    /// 以及「比特率 → 质量 → 规格 → 响度」的纵向顺序；宽窗(1920)两组质量并排。
    #[test]
    fn audio_control_widths_and_order_match_designer() {
        use crate::layout_probe::{KIND_EDITABLE_COMBO, KIND_TEXT_FIELD, ProbeSession};
        use crate::state::{Page, ParamPage};

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-audio-probe-{}",
            std::process::id()
        ));
        let session = ProbeSession::new(1.0);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Audio;
        let records = session.render(&mut state, 1920.0, 1080.0);
        let find = |kind: &str, needle: &str| -> &crate::layout_probe::ControlRecord {
            records
                .iter()
                .find(|record| record.kind == kind && record.label.contains(needle))
                .unwrap_or_else(|| panic!("缺少控件 {kind}/{needle}：{records:#?}"))
        };
        // `editable_combo` 的响应矩形含 1px 内margin×2(+2)，文本输入框为精确宽。
        let assert_width = |kind: &str, needle: &str, expected: f32| {
            let rect = find(kind, needle).rect;
            let tolerance = if kind == KIND_EDITABLE_COMBO {
                3.0
            } else {
                1.5
            };
            assert!(
                (rect.width() - expected).abs() <= tolerance,
                "{needle} 宽度应为 {expected}，实际 {}（{rect:?}）",
                rect.width()
            );
        };
        assert_width(KIND_EDITABLE_COMBO, "audio-bitrate", 200.0);
        assert_width(KIND_EDITABLE_COMBO, "audio-quality-name-1", 200.0);
        assert_width(KIND_EDITABLE_COMBO, "audio-quality-name-2", 200.0);
        assert_width(KIND_TEXT_FIELD, "audio-quality-value-1", 80.0);
        assert_width(KIND_TEXT_FIELD, "audio-quality-value-2", 80.0);
        assert_width(KIND_EDITABLE_COMBO, "audio-sample-rate", 160.0);
        assert_width(KIND_EDITABLE_COMBO, "audio-bit-depth", 160.0);
        assert_width(KIND_EDITABLE_COMBO, "audio-channel-layout", 160.0);

        // 纵向顺序：比特率 → 质量 → 规格；宽窗两组质量同排。
        let bitrate = find(KIND_EDITABLE_COMBO, "audio-bitrate").rect;
        let quality1 = find(KIND_EDITABLE_COMBO, "audio-quality-name-1").rect;
        let quality2 = find(KIND_EDITABLE_COMBO, "audio-quality-name-2").rect;
        let sample = find(KIND_EDITABLE_COMBO, "audio-sample-rate").rect;
        assert!(bitrate.top() < quality1.top(), "比特率应在质量之前");
        assert!(
            (quality1.center().y - quality2.center().y).abs() <= 2.0,
            "宽窗两组质量参数应并排：{quality1:?} vs {quality2:?}"
        );
        assert!(quality1.left() < quality2.left(), "第一组质量参数应靠左");
        assert!(
            quality1.bottom() <= sample.top() + 0.5,
            "质量应在规格之前（允许同一行边界）"
        );

        // 最小窗口：两组回退为上下两行。
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-audio-probe-min-{}",
                std::process::id()
            ))),
            Settings::default(),
        );
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Audio;
        let records = session.render(&mut state, 1184.0, 661.0);
        let quality1 = records
            .iter()
            .find(|record| record.label.contains("audio-quality-name-1"))
            .expect("最小窗口应记录质量参数名 1");
        let quality2 = records
            .iter()
            .find(|record| record.label.contains("audio-quality-name-2"))
            .expect("最小窗口应记录质量参数名 2");
        assert!(
            quality2.rect.top() > quality1.rect.bottom(),
            "最小窗口两组质量参数应上下排列：{quality1:?} vs {quality2:?}"
        );
    }
}
