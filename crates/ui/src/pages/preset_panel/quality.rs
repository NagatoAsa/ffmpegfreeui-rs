//! 视频参数 | 质量（与 3FUI `Form_v6_参数面板_质量` 对齐）。
//!
//! - 全局质量控制方式：空 / CRF（CPU 首选）/ VBR（GPU 首选）/ CQP / CBR / TPE；
//! - 质量参数名：可编辑下拉框，候选为 `["", "-crf", "-cq", "-global_quality", "-qp"]`
//!   （预设中视频侧保存不带前导 `-`）；也可直接输入自定义值；
//! - 本页按 6.6.8 规格实现 //：常驻短标签（质量控制方式 / 质量参数名
//!   质量值）+ ⓘ 信息图标承载中性 tooltip；质量值固定在质量参数名右侧；
//! - 比特率区与进阶质量控制区的结构不变；旧版调侃式 tooltip 已改写为中性说明。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::encoder::find_video_encoder;
use ffmpegfreeui_rs_core::preset::QualityControlMode;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;

use super::inline_text::{self, NamedAccent, Piece};
use super::prefixed_field;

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

/// 常驻短标签：控件含义常驻显示，不依赖水印/占位符。
const LABEL_QUALITY_MODE: &str = "质量控制方式";
const LABEL_QUALITY_PARAM: &str = "质量参数名";
const LABEL_QUALITY_VALUE: &str = "质量值";

/// 控件水印：仅作输入提示，字段含义由常驻标签表达（：不复刻上游水印）。
const QUALITY_MODE_WATER: &str = "未选择";
const QUALITY_PARAM_WATER: &str = "选择或输入参数名";
const QUALITY_VALUE_WATER: &str = "输入数值";

/// 全局质量控制说明（两行同一富文本流；英文关键词/命令按语义着色）。
#[cfg(test)]
const QUALITY_NOTE: &str = "CPU 编码首选 CRF 对应 -crf；GPU 编码首选 VBR\nNVIDIA 使用专属 -cq；Intel 使用 -global_quality；AMD CQP 使用进阶 -qp_i / -qp_p";
/// 全局质量控制标题的 Goldenrod 提示。
const QUALITY_HEADING_NOTE: &str = "常规压制仅需在此设置全局质量即可满足需求";
/// 比特率分组标题说明。
const BITRATE_HEADING_NOTE: &str = "传统的转码直接写比特率，范围和缓冲区可配合全局质量控制";
/// 比特率单位说明（k/M 为关键值）。
#[cfg(test)]
const BITRATE_UNIT_HINT: &str =
    "注意带上单位，推荐使用 k（kbps），例如 5000k，其他还有 M（mbps，可能要大写）";
/// 进阶参数分组标题说明。
const ADVANCED_HEADING_NOTE: &str = "可以将编码器内部小参写在这里；不要在这里写滤镜！";
/// 进阶参数空格提示（中英文混排保持自然单空格）。
#[cfg(test)]
const ADVANCED_SPACE_HINT: &str = "可自由安排换行，注意参数和值之间以及参数与参数之间的空格即可";

/// 质量值 ⓘ 说明（新语义）：编码器质量刻度差异、QP 语义与试值方法。
const TOOLTIP_QUALITY_VALUE: &str = "不同编码器（CRF / CQ / global_quality 一类）的质量刻度各不相同，没有通用最佳值；建议按内容类型从常用区间小步试值。部分 CPU 编码器不支持 CRF，只能用 QP；QP 在未做特殊优化的编码器之间大致可比。也可以把鼠标放到质量值输入框上滚动滚轮，按 ±1 快捷微调（仅整数值生效）。";

/// 3FUI 6.6.8 `Panel4` / `Panel1`：比特率标签与输入两行四列（列宽 130/130/130/120，
/// 输入框宽 120，列距 10）；标签在上、输入在下对齐。
const BITRATE_COLUMNS: [(&str, &str, f32); 4] = [
    ("基础比特率", "-b:v", 130.0),
    ("最低比特率", "-minrate", 130.0),
    ("最高比特率", "-maxrate", 130.0),
    ("缓冲区", "-bufsize", 120.0),
];
/// 比特率输入框宽度（3FUI `MTB_*` 宽 120）。
const BITRATE_INPUT_WIDTH: f32 = 120.0;
/// 质量值滚轮一格的滚动点数（egui 平滑滚动总量守恒，一格约 50 点）。
const QUALITY_WHEEL_STEP_POINTS: f32 = 50.0;
/// 平滑滚动在逐帧拆分时的截断误差容差（单位：步长；约 0.1 点）。
const QUALITY_WHEEL_STEP_EPSILON: f32 = 0.002;
/// 质量值微调上限（质量参数为非负整数刻度）。
const QUALITY_WHEEL_MAX: i64 = 10_000_000;
/// 质量页滚动内容到滚动条槽之间的安全留白（逻辑像素）。
const QUALITY_RIGHT_INSET: f32 = 16.0;
/// 极窄视口下保证仍有可读内容宽度的最小阈值；不足时自动收缩右留白。
const QUALITY_MIN_READABLE_WIDTH: f32 = 160.0;

fn quality_right_inset(available_width: f32) -> f32 {
    QUALITY_RIGHT_INSET.min((available_width - QUALITY_MIN_READABLE_WIDTH).max(0.0))
}

/// 控制方式 ⓘ 说明（新语义）：编码器 rc 支持与二次编码限制。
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

/// 按滚轮步数微调整数值文本；空值/非整数返回 `None`（不处理，保留页面滚动）。
fn stepped_quality_value(text: &str, steps: i64) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value = trimmed.parse::<i64>().ok()?;
    let next = value.saturating_add(steps).clamp(0, QUALITY_WHEEL_MAX);
    Some(next.to_string())
}

/// 把累计滚动量换算为微调步数（正负对称，带平滑滚动的截断误差容差）。
fn quality_wheel_steps(pending: f32) -> f32 {
    let raw = pending / QUALITY_WHEEL_STEP_POINTS;
    if raw >= 0.0 {
        (raw + QUALITY_WHEEL_STEP_EPSILON).trunc()
    } else {
        (raw - QUALITY_WHEEL_STEP_EPSILON).trunc()
    }
}

/// 质量值输入框滚轮微调（3FUI 6.6.8 质量值 tooltip 声明的交互）：
/// 指针悬停在输入框上时，每 50 点滚动微调 ±1；只对整数文本生效，其余情况保留页面滚动。
fn quality_value_wheel(
    ui: &mut egui::Ui,
    response: &egui::Response,
    value: &mut String,
    id_salt: &str,
) -> bool {
    if !response.hovered() {
        return false;
    }
    let delta = ui.input(|input| input.smooth_scroll_delta.y);
    // 平滑滚动会把一格拆成多帧（尾部可能远小于 1 点），必须逐点累计，不能丢尾。
    if delta == 0.0 || stepped_quality_value(value, 0).is_none() {
        return false;
    }
    let key = egui::Id::unique(("quality-wheel", id_salt));
    // 数字文本：吞掉本帧滚动，避免页面同时滚动；再累计到下一个整格。
    ui.input_mut(|input| input.smooth_scroll_delta.y = 0.0);
    let mut pending = ui.data(|data| data.get_temp::<f32>(key)).unwrap_or(0.0);
    pending += delta;
    let steps = quality_wheel_steps(pending);
    if steps.abs() < 1.0 {
        ui.data_mut(|data| data.insert_temp(key, pending));
        return false;
    }
    let Some(next) = stepped_quality_value(value, steps as i64) else {
        return false;
    };
    *value = next;
    pending -= steps * QUALITY_WHEEL_STEP_POINTS;
    ui.data_mut(|data| data.insert_temp(key, pending));
    true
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
        let viewport = ui.available_size();
        let inset = quality_right_inset(viewport.x);
        let content_width = (viewport.x - inset).max(1.0);
        ui.allocate_ui_with_layout(
            egui::vec2(content_width, viewport.y.max(1.0)),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(content_width);
                ui.set_max_width(content_width);
                // ---- 全局质量控制 / 质量参数（3FUI HCL_全局质量控制 / HCL_质量 / Panel2）----
                widgets::param_flat_card(ui, |ui| {
                    inline_text::heading_toned(
                        ui,
                        "全局质量控制",
                        QUALITY_HEADING_NOTE,
                        inline_text::named(&theme, NamedAccent::Goldenrod),
                    );
                    ui.add_space(4.0);
                    // 质量说明（CPU→CRF、GPU→VBR 的对应关系；末端 ⓘ 提供完整说明）。
                    let quality_note = inline_text::rich_line(
                        ui,
                        vec![
                            Piece::body("CPU 编码首选 ", theme.text_secondary, &theme),
                            Piece::body(
                                "CRF",
                                inline_text::named(&theme, NamedAccent::Gainsboro),
                                &theme,
                            ),
                            Piece::body(" 对应 ", theme.text_secondary, &theme),
                            Piece::code("-crf", theme.text_secondary, &theme),
                            Piece::body("；GPU 编码首选 ", theme.text_secondary, &theme),
                            Piece::body(
                                "VBR",
                                inline_text::named(&theme, NamedAccent::Gainsboro),
                                &theme,
                            ),
                            Piece::body("\n", theme.text_secondary, &theme),
                            Piece::body(
                                "NVIDIA",
                                inline_text::named(&theme, NamedAccent::YellowGreen),
                                &theme,
                            ),
                            Piece::body(" 使用专属 ", theme.text_secondary, &theme),
                            Piece::code("-cq", theme.text_secondary, &theme),
                            Piece::body("；", theme.text_secondary, &theme),
                            Piece::body(
                                "Intel",
                                inline_text::named(&theme, NamedAccent::CornflowerBlue),
                                &theme,
                            ),
                            Piece::body(" 使用 ", theme.text_secondary, &theme),
                            Piece::code("-global_quality", theme.text_secondary, &theme),
                            Piece::body("；", theme.text_secondary, &theme),
                            Piece::body(
                                "AMD",
                                inline_text::named(&theme, NamedAccent::IndianRed),
                                &theme,
                            ),
                            Piece::body(" CQP 使用进阶 ", theme.text_secondary, &theme),
                            Piece::code("-qp_i", theme.text_secondary, &theme),
                            Piece::body(" / ", theme.text_secondary, &theme),
                            Piece::code("-qp_p", theme.text_secondary, &theme),
                        ],
                    );
                    quality_note.on_hover_text(TOOLTIP_QUALITY_NOTE);
                    widgets::info_icon(ui, TOOLTIP_QUALITY_NOTE);
                    ui.add_space(6.0);

                    // 3FUI `ModernComboBox.PrefixText`：控制方式 / 质量参数名是控件内
                    // Orange 前缀，不再用外部灰色标签占用额外宽度。
                    let current_mode = mode_index(state.preset.video_quality_control_mode);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
                        let mut selected_label = QUALITY_MODE_LABELS[current_mode].to_owned();
                        if prefixed_field::prefixed_select(
                            ui,
                            "quality-mode",
                            LABEL_QUALITY_MODE,
                            inline_text::named(&theme, NamedAccent::Orange),
                            &mut selected_label,
                            &QUALITY_MODE_LABELS,
                            350.0,
                            Some(QUALITY_MODE_WATER),
                        )
                        .changed()
                            && let Some(selected_mode) = QUALITY_MODE_LABELS
                                .iter()
                                .position(|label| *label == selected_label)
                        {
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

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
                        // 质量参数名（≤240）→ 质量值(100)→ ⓘ 同一行；窄窗口按可用宽度
                        // 收缩参数名/质量值，避免卡片内容溢出。
                        let available = ui.available_width();
                        let value_label_width = 44.0;
                        let icon_width = 22.0;
                        let spacing = widgets::FORM_LABEL_GAP;
                        let gaps = spacing * 3.0;
                        let value_width = 100.0_f32
                            .min((available - value_label_width - icon_width - gaps).max(60.0));
                        let param_width = 240.0_f32.min(
                            (available - value_label_width - value_width - icon_width - gaps)
                                .max(120.0),
                        );
                        let mut display =
                            video_param_display(&state.preset.video_quality_param_name);
                        let options: Vec<String> = VIDEO_QUALITY_PARAM_OPTIONS
                            .iter()
                            .map(|value| (*value).to_owned())
                            .collect();
                        if prefixed_field::prefixed_editable(
                            ui,
                            "video-quality-param-name",
                            LABEL_QUALITY_PARAM,
                            inline_text::named(&theme, NamedAccent::Orange),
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
                        ui.label(
                            egui::RichText::new(LABEL_QUALITY_VALUE)
                                .size(theme.font_small)
                                .color(theme.text_secondary),
                        );
                        let value_response = widgets::text_field(
                            ui,
                            "video-quality-value",
                            &mut state.preset.video_quality_value,
                            QUALITY_VALUE_WATER,
                            value_width,
                        );
                        if quality_value_wheel(
                            ui,
                            &value_response,
                            &mut state.preset.video_quality_value,
                            "video-quality-value",
                        ) {
                            state.preset_modified = true;
                        }
                        widgets::info_icon(ui, TOOLTIP_QUALITY_VALUE);
                    });
                });
                ui.add_space(10.0);

                // ---- 比特率（结构不变；说明文案中性化）----
                widgets::param_flat_card(ui, |ui| {
                    let bitrate_note = inline_text::heading_toned(
                        ui,
                        "比特率",
                        BITRATE_HEADING_NOTE,
                        theme.text_description,
                    );
                    bitrate_note.on_hover_text(TOOLTIP_BITRATE);
                    inline_text::rich_line(
                        ui,
                        vec![
                            Piece::body("注意带上单位，推荐使用 ", theme.text_secondary, &theme),
                            Piece::body(
                                "k",
                                inline_text::named(&theme, NamedAccent::Gainsboro),
                                &theme,
                            ),
                            Piece::body(
                                "（kbps），例如 5000k，其他还有 ",
                                theme.text_secondary,
                                &theme,
                            ),
                            Piece::body(
                                "M",
                                inline_text::named(&theme, NamedAccent::Gainsboro),
                                &theme,
                            ),
                            Piece::body("（mbps，可能要大写）", theme.text_secondary, &theme),
                        ],
                    );
                    ui.add_space(4.0);
                    // 3FUI `Panel4`（标签行，列宽 130/130/130/120）与 `Panel1`（输入行，输入框 120，
                    // 列位 0/130/260/390）两行四列对齐；不用四个「标签左、输入右」的整行。
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.set_min_height(30.0);
                        for (label, _param, width) in BITRATE_COLUMNS {
                            ui.allocate_ui_with_layout(
                                egui::vec2(width, 30.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_min_width(width);
                                    let response = ui.add(egui::Label::new(label).truncate());
                                    if label == "基础比特率" {
                                        response.on_hover_text(TOOLTIP_BASE_BITRATE);
                                    }
                                },
                            );
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.set_min_height(theme.row_height);
                        for (label, param, width) in BITRATE_COLUMNS {
                            ui.allocate_ui_with_layout(
                                egui::vec2(width, theme.row_height),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_min_width(width);
                                    let field = match label {
                                        "基础比特率" => &mut state.preset.video_bitrate_base,
                                        "最低比特率" => &mut state.preset.video_bitrate_min,
                                        "最高比特率" => &mut state.preset.video_bitrate_max,
                                        _ => &mut state.preset.video_bitrate_buffer,
                                    };
                                    widgets::text_field(
                                        ui,
                                        ("bitrate-field", label),
                                        field,
                                        param,
                                        BITRATE_INPUT_WIDTH,
                                    );
                                },
                            );
                        }
                    });
                });
                ui.add_space(10.0);

                // ---- 进阶质量控制（结构不变；预制条目按参数语义保留）----
                widgets::param_flat_card(ui, |ui| {
                    inline_text::heading_toned(
                        ui,
                        "进阶质量控制",
                        ADVANCED_HEADING_NOTE,
                        theme.text_description,
                    );
                    ui.add_space(4.0);
                    let editor_id = egui::Id::unique("video-quality-advanced-editor");
                    let mut pending_insert: Option<&'static str> = None;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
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
                        inline_text::rich_line(
                            ui,
                            vec![
                                Piece::body("可自由安排换行，注意", theme.text_secondary, &theme),
                                Piece::body(
                                    "参数和值之间",
                                    inline_text::named(&theme, NamedAccent::MediumPurple),
                                    &theme,
                                ),
                                Piece::body("以及", theme.text_secondary, &theme),
                                Piece::body(
                                    "参数与参数之间",
                                    inline_text::named(&theme, NamedAccent::MediumPurple),
                                    &theme,
                                ),
                                Piece::body("的空格即可", theme.text_secondary, &theme),
                            ],
                        );
                    });
                    // 在光标处插入（3FUI 行为）；没有光标记录时追加到末尾。
                    if let Some(insert) = pending_insert {
                        insert_advanced_param(ui.ctx(), state, editor_id, insert);
                    }
                    ui.add_space(4.0);
                    let before_text = state.preset.video_quality_advanced_params.clone();
                    let mut text = before_text.clone();
                    let output = super::code_editor(
                        ui,
                        editor_id,
                        &mut text,
                        15,
                        "如果要写滤镜，请用滤镜排序功能，现在强制使用滤镜图，单独写必报错",
                        None,
                    );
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
                    apply_pending_advanced_cursor(ui.ctx(), output.response.id);
                });
            },
        );
    });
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
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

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
        assert!(
            ADVANCED_ENTRIES
                .iter()
                .any(|entry| matches!(entry, AdvancedEntry::Description("GOP 和帧类型")))
        );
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
        // 3FUI 首项为空字符串，下拉中不显示「（未选择）」。
        assert!(QUALITY_MODE_LABELS[0].is_empty());
        assert_eq!(
            VIDEO_QUALITY_PARAM_OPTIONS,
            ["", "-crf", "-cq", "-global_quality", "-qp"]
        );
    }

    #[test]
    fn permanent_labels_cover_quality_controls() {
        // 常驻短标签补齐上游只有水印的三个字段。
        assert_eq!(LABEL_QUALITY_MODE, "质量控制方式");
        assert_eq!(LABEL_QUALITY_PARAM, "质量参数名");
        assert_eq!(LABEL_QUALITY_VALUE, "质量值");
        // 水印只提示输入方式，不再复刻上游水印。
        assert_eq!(QUALITY_MODE_WATER, "未选择");
        assert_eq!(QUALITY_PARAM_WATER, "选择或输入参数名");
        assert_eq!(QUALITY_VALUE_WATER, "输入数值");
    }

    #[test]
    fn tooltips_are_neutral_and_cover_encoder_and_two_pass_rules() {
        // 质量值 tooltip 覆盖编码器差异 + QP 语义；控制方式 tooltip 覆盖 rc 与二压限制。
        assert!(TOOLTIP_QUALITY_VALUE.contains("编码器"));
        assert!(TOOLTIP_QUALITY_VALUE.contains("QP"));
        assert!(TOOLTIP_QUALITY_VALUE.contains("CRF"));
        assert!(TOOLTIP_QUALITY_MODE.contains("二次编码"));
        assert!(TOOLTIP_QUALITY_MODE.contains("x264"));
        assert!(TOOLTIP_QUALITY_MODE.contains("x265"));
        assert!(TOOLTIP_QUALITY_MODE.contains("aom-av1"));
        assert!(TOOLTIP_QUALITY_NOTE.contains("-cq"));
        assert!(TOOLTIP_QUALITY_NOTE.contains("-global_quality"));
        // 中性化：不再使用上游的嘲讽/调侃措辞。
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
        // 3FUI 6.6.8 质量值 tooltip 声明「可以在文本框里使用鼠标滚轮来快捷微调」：
        // 我方已实现等价的滚轮 ±1 微调，因此 tooltip 与测试同步宣称该能力。
        assert!(TOOLTIP_QUALITY_VALUE.contains("滚轮"));
        assert!(TOOLTIP_QUALITY_VALUE.contains("微调"));
    }

    #[test]
    fn quality_wheel_steps_tolerates_smoothing_rounding() {
        assert_eq!(quality_wheel_steps(50.0), 1.0);
        assert_eq!(quality_wheel_steps(49.999), 1.0);
        assert_eq!(quality_wheel_steps(30.0), 0.0);
        assert_eq!(quality_wheel_steps(-49.999), -1.0);
        assert_eq!(quality_wheel_steps(120.0), 2.0);
        assert_eq!(quality_wheel_steps(-120.0), -2.0);
    }

    #[test]
    fn stepped_quality_value_only_handles_integers() {
        assert_eq!(stepped_quality_value("23", 1).as_deref(), Some("24"));
        assert_eq!(stepped_quality_value("23", -1).as_deref(), Some("22"));
        assert_eq!(stepped_quality_value(" 28 ", 1).as_deref(), Some("29"));
        assert_eq!(stepped_quality_value("0", -1).as_deref(), Some("0"));
        assert_eq!(stepped_quality_value("", 1), None);
        assert_eq!(stepped_quality_value("abc", 1), None);
        assert_eq!(stepped_quality_value("23.5", 1), None);
        assert_eq!(
            stepped_quality_value("9999999", 10).as_deref(),
            Some("10000000")
        );
    }

    #[test]
    fn bitrate_fields_align_in_four_column_rows() {
        // 3FUI 6.6.8：标签行 + 输入行两行四列，输入框 120、列距 130。
        let _probe = crate::layout_probe::enable();
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-quality-grid-test")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut records = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let field = |needle: &str| -> egui::Rect {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_TEXT_FIELD
                        && record.label.contains(needle)
                })
                .map(|record| record.rect)
                .unwrap_or_else(|| {
                    panic!(
                        "未记录比特率输入框「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        let base = field("-b:v");
        let min = field("-minrate");
        let max = field("-maxrate");
        let buffer = field("-bufsize");
        for (label, rect) in [
            ("-b:v", base),
            ("-minrate", min),
            ("-maxrate", max),
            ("-bufsize", buffer),
        ] {
            assert!(
                (rect.width() - BITRATE_INPUT_WIDTH).abs() < 1.0,
                "{label} 输入框宽度应为 120，实际 {}",
                rect.width()
            );
            assert!(
                (rect.top() - base.top()).abs() < 1.0,
                "{label} 应与其它比特率输入同处一行（top {} vs {}）",
                rect.top(),
                base.top()
            );
        }
        for (label, previous, current) in [
            ("-b:v→-minrate", base, min),
            ("-minrate→-maxrate", min, max),
            ("-maxrate→-bufsize", max, buffer),
        ] {
            let pitch = current.left() - previous.left();
            assert!(
                (pitch - 130.0).abs() < 1.0,
                "{label} 列距应为 130，实际 {pitch}（left {} → {}）",
                previous.left(),
                current.left()
            );
        }
    }

    #[test]
    fn quality_value_wheel_fine_tunes_with_hover() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-quality-wheel-test")),
            Settings::default(),
        );
        state.preset.video_quality_value = "23".to_owned();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        // 第一帧：记录质量值输入框矩形。
        let _probe = crate::layout_probe::enable();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 1200.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| render(&mut state, ui, &cmd_tx),
        );
        output.textures_delta.clear();
        let rect = crate::layout_probe::take()
            .into_iter()
            .find(|record| {
                record.kind == crate::layout_probe::KIND_TEXT_FIELD
                    && record.label.contains("video-quality-value")
            })
            .map(|record| record.rect)
            .expect("应记录质量值输入框");
        // 指针移到输入框上并滚轮向上（+50 点 ≈ 一格）：值应 +1。
        // 注意：无头输入每帧都要送 PointerMoved，否则指针位置丢失、hover 不成立。
        let pointer = || vec![egui::Event::PointerMoved(rect.center())];
        let wheel = |delta: f32| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            events: {
                let mut events = pointer();
                events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, delta),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::default(),
                });
                events
            },
            ..egui::RawInput::default()
        };
        let idle = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            events: pointer(),
            ..egui::RawInput::default()
        };
        let mut raw = wheel(50.0);
        for _ in 0..20 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&mut state, ui, &cmd_tx));
            output.textures_delta.clear();
            raw = idle();
            if state.preset.video_quality_value != "23" {
                break;
            }
        }
        assert_eq!(
            state.preset.video_quality_value, "24",
            "悬停质量值输入框滚轮向上应 +1 微调"
        );
        assert!(state.preset_modified);
        // 非整数内容不参与微调（保留页面滚动，输入值不变）。
        state.preset.video_quality_value = "auto".to_owned();
        let mut raw = wheel(-50.0);
        for _ in 0..12 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&mut state, ui, &cmd_tx));
            output.textures_delta.clear();
            raw = idle();
        }
        assert_eq!(state.preset.video_quality_value, "auto");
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

    /// 收集信息图标圆环数量（图标改为图元绘制，不再产生 `ⓘ` 文本字形）。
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
        // 质量页三个控件都有常驻短标签（不再只靠水印）。
        for expected in [
            "全局质量控制",
            "质量控制方式",
            "质量参数名",
            "质量值",
            "比特率",
            "进阶质量控制",
        ] {
            assert!(
                texts
                    .iter()
                    .any(|text| text == expected || text.starts_with(expected)),
                "质量页缺少常驻文本「{expected}」：{texts:#?}"
            );
        }
        // 说明/控制方式/质量值各有信息图标入口；图标为图元绘制（圆环），
        // 不再依赖 `ⓘ`(U+24D8)字形。
        assert!(
            info_icons >= 3,
            "质量页应渲染 3 个图元信息图标，实际 {info_icons} 个圆形图元"
        );
        assert!(
            !texts.iter().any(|text| text == "ⓘ"),
            "信息图标不应再依赖 U+24D8 文本字形：{texts:#?}"
        );
    }

    /// 默认预设的长进阶参数是单行文本：有限编辑宽内必须软换行，首行开头完整处于行号槽右侧。
    #[test]
    fn advanced_quality_editor_wraps_long_default_and_keeps_prefix_visible() {
        let mut state = AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join("ffmpegfreeui-rs-quality-editor-wrap-test"),
            ),
            Settings::default(),
        );
        // 与默认预设/截图一致的长单行进阶参数（不依赖 AppState 的测试默认空串）。
        let expected = "-svtav1-params tune=0:keyint=321:enable-variance-boost=1:variance-boost-strength=1:film-grain=5:sharpness=1:ac-bias=1:lp=4".to_owned();
        state.preset.video_quality_advanced_params = expected.clone();
        assert!(
            expected.starts_with("-svtav1-params"),
            "默认进阶参数应保留 -svtav1-params 开头：{expected:?}"
        );
        assert!(!expected.contains('\n'), "默认长参数应是单行软换行测试样本");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let mut found: Option<(egui::Pos2, egui::Vec2, usize, String)> = None;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(760.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(760.0, 900.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            found = None;
            fn walk(
                shape: &egui::Shape,
                found: &mut Option<(egui::Pos2, egui::Vec2, usize, String)>,
            ) {
                match shape {
                    egui::Shape::Text(text) if text.galley.text().starts_with("-svtav1-params") => {
                        *found = Some((
                            text.pos,
                            text.galley.size(),
                            text.galley.rows.len(),
                            text.galley.text().to_owned(),
                        ));
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, found);
                        }
                    }
                    _ => {}
                }
            }
            for shape in &output.shapes {
                walk(&shape.shape, &mut found);
            }
            output.textures_delta.clear();
        }
        let (pos, size, rows, text) = found.expect("质量页应渲染默认长进阶参数文本");
        assert_eq!(
            text, expected,
            "编辑器只能软换行，不能改写/清空默认预设长参数"
        );
        assert!(
            rows >= 2,
            "长参数应在有限编辑宽内软换行（实际 {rows} 行，文本宽 {}）",
            size.x
        );
        assert!(
            pos.x >= 28.0 - 0.5,
            "正文应位于 18px 行号槽 + 10px 间距之后，实际文本起点 x={}",
            pos.x
        );
        assert!(
            pos.x + size.x <= 760.0 - 10.0 + 0.5,
            "换行后的文本不应溢出有限编辑宽：x={} width={}",
            pos.x,
            size.x
        );
        assert!(
            text.starts_with("-svtav1-params"),
            "默认长参数开头不得被横向滚动裁掉：{text:?}"
        );
    }

    #[test]
    fn renders_quality_page_without_panic() {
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

    #[derive(Debug)]
    struct QualityTextGeometry {
        text: String,
        rect: egui::Rect,
        rows: usize,
        row_lefts: Vec<f32>,
        colors: Vec<egui::Color32>,
        first_row_baselines: Vec<(char, f32)>,
    }

    fn collect_quality_text_geometry(output: &egui::FullOutput) -> Vec<QualityTextGeometry> {
        fn walk(shape: &egui::Shape, out: &mut Vec<QualityTextGeometry>) {
            match shape {
                egui::Shape::Text(text) => {
                    let mut colors = Vec::new();
                    for section in &text.galley.job.sections {
                        if !colors.contains(&section.format.color) {
                            colors.push(section.format.color);
                        }
                    }
                    let first_row_baselines = text
                        .galley
                        .rows
                        .first()
                        .map(|placed| {
                            placed
                                .row
                                .glyphs
                                .iter()
                                .map(|glyph| (glyph.chr, text.pos.y + placed.pos.y + glyph.pos.y))
                                .collect()
                        })
                        .unwrap_or_default();
                    out.push(QualityTextGeometry {
                        text: text.galley.text().to_owned(),
                        rect: egui::Rect::from_min_size(text.pos, text.galley.size()),
                        rows: text.galley.rows.len(),
                        row_lefts: text.galley.rows.iter().map(|row| row.pos.x).collect(),
                        colors,
                        first_row_baselines,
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

    fn render_quality_geometry(content_width: f32) -> Vec<QualityTextGeometry> {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-quality-geometry-{content_width}-{}",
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
                    egui::vec2(content_width, 1400.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 1400.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            geometry = collect_quality_text_geometry(&output);
            output.textures_delta.clear();
        }
        geometry
    }

    fn quality_text_starting_with<'a>(
        texts: &'a [QualityTextGeometry],
        prefix: &str,
    ) -> &'a QualityTextGeometry {
        texts
            .iter()
            .find(|text| text.text.starts_with(prefix))
            .unwrap_or_else(|| panic!("缺少以「{prefix}」开头的文本：{texts:#?}"))
    }

    impl QualityTextGeometry {
        fn first_row_baseline_of(&self, ch: char) -> f32 {
            self.first_row_baselines
                .iter()
                .find(|(glyph, _)| *glyph == ch)
                .map(|(_, baseline)| *baseline)
                .unwrap_or_else(|| panic!("首行缺少字形「{ch}」：{:?}", self.first_row_baselines))
        }
    }

    /// 回归（用户反馈）：标题与说明是同一富文本流，标题轴与内容轴一致；
    /// 说明中的关键字按语义着色且片段间不产生额外空隙；窄窗可换行且不溢出。
    #[test]
    fn quality_headings_notes_and_advanced_hint_align_without_gap_artifacts() {
        let theme = crate::theme::Theme::dark();
        let wide = render_quality_geometry(1200.0);
        let heading = quality_text_starting_with(&wide, "全局质量控制");
        let body_label = quality_text_starting_with(&wide, "质量控制方式");
        assert_eq!(
            heading.text, "全局质量控制常规压制仅需在此设置全局质量即可满足需求",
            "标题与提示应同属一个富文本布局，无重复/误插空格"
        );
        assert_eq!(heading.rows, 1, "宽窗标题与小号提示应同处一行");
        let title_baseline = heading.first_row_baseline_of('全');
        let note_baseline = heading.first_row_baseline_of('常');
        assert!(
            (title_baseline - note_baseline).abs() <= 1.0,
            "同一 galley 中全局质量标题与 Goldenrod 提示首行字形基线应 <=1px：{title_baseline} vs {note_baseline}"
        );
        assert!(
            (heading.rect.left() - body_label.rect.left()).abs() < 0.5
                || body_label.rect.left() > heading.rect.left()
                    && body_label.rect.left() <= heading.rect.left() + 14.0,
            "标题应位于内容左轴，控件内前缀应从同一控件的左内边距起笔：{} vs {}",
            heading.rect.left(),
            body_label.rect.left()
        );
        assert!(
            body_label
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::Orange)),
            "质量控制方式前缀应保留 Orange 高亮：{:?}",
            body_label.colors
        );

        let note = quality_text_starting_with(&wide, "CPU 编码首选");
        assert_eq!(note.text, QUALITY_NOTE);
        assert_eq!(note.rows, 2, "说明两行应属于同一文字流并统一按可用宽度排版");
        assert!(
            (note.rect.left() - heading.rect.left()).abs() <= 0.5,
            "说明左缘应回到内容轴：{} vs {}",
            note.rect.left(),
            heading.rect.left()
        );
        for color in [
            inline_text::named(&theme, NamedAccent::Gainsboro),
            inline_text::named(&theme, NamedAccent::YellowGreen),
            inline_text::named(&theme, NamedAccent::CornflowerBlue),
            inline_text::named(&theme, NamedAccent::IndianRed),
        ] {
            assert!(
                note.colors.contains(&color),
                "质量说明缺少语义高亮 {color:?}：{:?}",
                note.colors
            );
        }
        for row_left in &note.row_lefts {
            assert!(
                row_left.abs() <= 0.5,
                "说明各行应共用左缘，实际相对行左缘 {row_left}"
            );
        }

        for prefix in ["比特率", "进阶质量控制"] {
            let section = quality_text_starting_with(&wide, prefix);
            assert!(
                (section.rect.left() - heading.rect.left()).abs() <= 0.5,
                "分组标题「{prefix}」左缘应一致：{:?}",
                section.rect
            );
        }
        let unit_hint = quality_text_starting_with(&wide, "注意带上单位");
        assert_eq!(unit_hint.text, BITRATE_UNIT_HINT);
        assert!(
            unit_hint
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::Gainsboro)),
            "比特率单位 k/M 应作为关键值高亮：{:?}",
            unit_hint.colors
        );
        let advanced_hint = quality_text_starting_with(&wide, "可自由安排换行");
        assert_eq!(advanced_hint.text, ADVANCED_SPACE_HINT);
        assert!(
            advanced_hint
                .colors
                .contains(&inline_text::named(&theme, NamedAccent::MediumPurple)),
            "进阶参数的空格关键词应保留 MediumPurple 高亮：{:?}",
            advanced_hint.colors
        );

        let narrow_width = 280.0;
        let narrow = render_quality_geometry(narrow_width);
        let narrow_heading = quality_text_starting_with(&narrow, "全局质量控制");
        assert_eq!(
            narrow_heading.text,
            "全局质量控制常规压制仅需在此设置全局质量即可满足需求"
        );
        assert!(narrow_heading.rows >= 2, "窄窗时标题与提示应自然换行");
        assert!(
            narrow_heading.rect.right() <= narrow_width + 0.5,
            "窄窗标题不得溢出：{:?}",
            narrow_heading.rect
        );
        for row_left in &narrow_heading.row_lefts {
            assert!(
                row_left.abs() <= 0.5,
                "换行后各行应保持左轴对齐，实际 {row_left}"
            );
        }
    }

    fn render_quality_shell(
        theme: crate::theme::Theme,
        width: f32,
        height: f32,
    ) -> egui::FullOutput {
        use crate::state::{Page, ParamPage};
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-quality-shell-{}-{width}-{height}-{}",
                std::process::id(),
                theme.is_light()
            ))),
            Settings::default(),
        );
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Quality;
        state.theme = theme;
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        let mut output = None;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..egui::RawInput::default()
            };
            let mut frame = ctx.run_ui(input, |ui| {
                egui::Panel::top("quality-test-titlebar")
                    .exact_size(42.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::Panel::left("quality-test-sidebar")
                    .exact_size(200.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::ZERO))
                    .show(ui, |ui| {
                        crate::pages::render_page(state.page, &mut state, ui, &cmd_tx);
                    });
            });
            frame.textures_delta.clear();
            output = Some(frame);
        }
        output.expect("quality shell should render two frames")
    }

    #[derive(Default)]
    struct QualityRightGeometry {
        /// 内容（文本 + 非滚动条矩形）最右边缘。
        content_right: f32,
        /// 主滚动条槽内检测到的轨道/滑块矩形。
        scrollbar_rects: Vec<egui::Rect>,
    }

    fn quality_right_geometry(
        output: &egui::FullOutput,
        theme: &crate::theme::Theme,
        window_width: f32,
    ) -> QualityRightGeometry {
        fn walk(
            shape: &egui::Shape,
            theme: &crate::theme::Theme,
            window_width: f32,
            out: &mut QualityRightGeometry,
        ) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    if rect.left() >= 410.0 && rect.top() >= 42.0 {
                        out.content_right = out.content_right.max(rect.right());
                    }
                }
                egui::Shape::Rect(rect_shape) => {
                    let rect = rect_shape.rect;
                    if rect_shape.fill.a() == 0 {
                        return;
                    }
                    let in_slot = rect.left() >= window_width - 20.0 - theme.scrollbar_width - 5.0
                        && rect.width() <= theme.scrollbar_width + 1.0
                        && rect.height() >= 20.0;
                    if in_slot {
                        out.scrollbar_rects.push(rect);
                    } else if rect.left() >= 410.0 && rect.top() >= 42.0 {
                        out.content_right = out.content_right.max(rect.right());
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, theme, window_width, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = QualityRightGeometry::default();
        for clipped in &output.shapes {
            walk(&clipped.shape, theme, window_width, &mut out);
        }
        out
    }

    /// 回归（用户追加）：质量页滚动内容与右侧滚动条槽之间保留稳定的 16px 安全区；
    /// 最小窗口及更窄窗口不得横向越界/裁切，长参数编辑器随可用宽度收缩。
    #[test]
    fn quality_content_keeps_right_gutter_before_scrollbar_slot() {
        for theme in [crate::theme::Theme::dark(), crate::theme::Theme::light()] {
            for (width, height) in [(1200.0_f32, 700.0_f32), (1184.0, 661.0), (850.0, 600.0)] {
                let output = render_quality_shell(theme, width, height);
                let geometry = quality_right_geometry(&output, &theme, width);
                let scrollbar_left = geometry
                    .scrollbar_rects
                    .iter()
                    .map(|rect| rect.left())
                    .fold(f32::INFINITY, f32::min);
                assert!(
                    scrollbar_left.is_finite(),
                    "质量页长内容应出现主滚动条槽（{width}×{height} light={}）：{:?}",
                    theme.is_light(),
                    geometry.scrollbar_rects
                );
                let gap = scrollbar_left - geometry.content_right;
                assert!(
                    gap >= QUALITY_RIGHT_INSET - 1.0,
                    "质量页内容右缘 {} 应与滚动条槽左缘 {} 保持约 {QUALITY_RIGHT_INSET}px 间距（{width}×{height} light={}，实际 {gap:.2}）",
                    geometry.content_right,
                    scrollbar_left,
                    theme.is_light()
                );
                // 内容还必须留在实际面板右界减安全区内（20px 外框；滚动条槽由
                // egui 的可用视口宽另行扣除）。
                assert!(
                    geometry.content_right <= width - 20.0 - QUALITY_RIGHT_INSET + 1.0,
                    "质量页内容越出右安全区（{width}×{height} light={}）：{}",
                    theme.is_light(),
                    geometry.content_right
                );
                assert_eq!(
                    quality_right_inset(160.0),
                    0.0,
                    "极窄视口应回退 0 右留白，避免挤坏控件"
                );
                assert_eq!(quality_right_inset(400.0), QUALITY_RIGHT_INSET);
            }
        }
    }
}
