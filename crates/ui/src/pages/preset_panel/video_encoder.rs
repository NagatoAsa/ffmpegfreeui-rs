//! 视频参数 | 编码器：媒体类型 → 编码标准 → 编码器三级联动 + 通用设置/特定选项/
//! 分段编码 & 断点续编/基准测试四组，以及编码器基准测试卡片与 GPU/线程说明。

#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use eframe::egui;

#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::command::generate_benchmark_stage;
use ffmpegfreeui_rs_core::encoder::{
    EncoderKind, ResolvedVideoEncoder, VideoEncoderData, find_video_encoder, video_categories_of,
    video_encoders_in_category,
};
use ffmpegfreeui_rs_core::preset::VideoEncoderType;
use ffmpegfreeui_rs_core::segment::{MIN_INPUT_OPTIONS, MINUTE_OPTIONS};
use ffmpegfreeui_rs_platform::gpu::GpuVendor;

use crate::benchmark::{
    ConfigDisplay, RESOLUTIONS, format_bytes, format_bytes_resource, format_frame_details,
    format_percent_resource,
};
use crate::events::{ErrorDialog, UiCommand};
use crate::pages::preset_panel::video_encoder_available;
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;
use crate::widgets::RowLabel;

use super::inline_text::{self, NamedAccent, Piece};
use super::prefixed_field;

/// 通用设置三行的右侧说明（3FUI `HCL_编码预设/配置文件/场景优化`）。
const PRESET_NOTE: &str = "控制压缩度和速度，往上越慢，往下越快";
const PROFILE_NOTE: &str = "控制要支持怎样的技术规格和功能，一般不用指定";
const TUNE_NOTE: &str = "例如 CPU 编码的颗粒保留或是 GPU 编码的特调模式";
/// 基准测试分组标题说明。
const BENCHMARK_NOTE: &str = "使用 testsrc2 合成画面并应用当前全部视频编码参数运行 10 秒；输出直接丢弃，不会写入文件。首个进度到达后开始计时。";

/// 编码器选择行：3FUI 6.6.8 `Panel2` 三个下拉同处一行（180 / 200 / 200，间距 10）。
const ENCODER_TYPE_WIDTH: f32 = 180.0;
/// 编码标准（分类）下拉宽度（3FUI `MCB_视频编码器分类` 200）。
const ENCODER_CATEGORY_WIDTH: f32 = 200.0;
/// 具体编码器下拉宽度（3FUI `MCB_具体编码器` 200）。
const ENCODER_CODEC_WIDTH: f32 = 200.0;
/// 通用设置三行下拉宽度（3FUI `MCB_编码预设/配置文件/场景优化` 180）。
const GENERAL_PARAM_WIDTH: f32 = 180.0;
/// 图片质量输入框宽度（3FUI `MTB_图片编码器质量值` 180）。
const PICTURE_QUALITY_WIDTH: f32 = 180.0;
/// `-gpu` 输入框宽度（3FUI `MTB_GPU编号` 100）。
const GPU_FIELD_WIDTH: f32 = 100.0;
/// `-threads` 输入框宽度（3FUI `MTB_编码线程数` 120）。
const THREADS_FIELD_WIDTH: f32 = 120.0;
/// 基准测试分辨率下拉宽度（3FUI `MCB_选择分辨率以开始测试` 180）。
const BENCHMARK_RESOLUTION_WIDTH: f32 = 180.0;
/// 分段编码分组标题（3FUI `Form_v6_参数面板_视频编码器`）。
const SEGMENT_GROUP_TITLE: &str = "分段编码 & 断点续编";
/// 分段编码分组说明。
const SEGMENT_GROUP_NOTE: &str = "仅支持标准编码任务 + 恒定帧率，不支持剪辑区间";
/// 分段两个前缀下拉宽度（3FUI Designer 220）。
const SEGMENT_OPTION_WIDTH: f32 = 220.0;
/// 分段两个下拉的 Designer 间距（`JustEmptyControl3` 10）。
const SEGMENT_OPTION_GAP: f32 = 10.0;
/// 分段时长下拉标签（与 `core::segment::MINUTE_OPTIONS` 同序）。
const SEGMENT_DURATION_LABELS: [&str; 10] = [
    "关闭",
    "每 1 分钟",
    "每 2 分钟",
    "每 3 分钟",
    "每 5 分钟",
    "每 10 分钟",
    "每 15 分钟",
    "每 20 分钟",
    "每 30 分钟",
    "每 1 小时",
];
/// 输入要求下拉标签（第 0 项空白；其余与 `core::segment::MIN_INPUT_OPTIONS` 同序）。
const SEGMENT_MIN_INPUT_LABELS: [&str; 6] = [
    "",
    "任何长度都使用",
    "原片 ≥ 10 分钟",
    "原片 ≥ 20 分钟",
    "原片 ≥ 30 分钟",
    "原片 ≥ 1 小时",
];

/// 测试用：编码器选择行三个控件的矩形（行对齐断言）。
#[cfg(test)]
pub(crate) static TEST_ENCODER_SELECTION_RECTS: std::sync::Mutex<Vec<(&'static str, egui::Rect)>> =
    std::sync::Mutex::new(Vec::new());

/// 视频编码器类型对应的数据库大类。
fn kind_of(encoder_type: VideoEncoderType) -> Option<EncoderKind> {
    match encoder_type {
        VideoEncoderType::Video => Some(EncoderKind::Video),
        VideoEncoderType::Image => Some(EncoderKind::Image),
        VideoEncoderType::NotSelected | VideoEncoderType::Unknown(_) => None,
    }
}

/// 分段时长值 → 显示索引（非法/未在选项内按关闭 0）。
pub(crate) fn duration_index(minutes: i32) -> usize {
    MINUTE_OPTIONS
        .iter()
        .position(|option| *option == minutes)
        .unwrap_or(0)
}

/// 分段时长显示索引 → 写回值（越界按 0）。
pub(crate) fn duration_value(index: usize) -> i32 {
    MINUTE_OPTIONS.get(index).copied().unwrap_or(0)
}

/// 输入要求值 + 当前分段时长 → 显示索引：关闭态恒为空白 0；启用态合法值
/// 位置 + 1（任何长度=0 → 1），非法值落回空白 0（不自动改写原值）。
pub(crate) fn min_index(min_minutes: i32, duration_minutes: i32) -> usize {
    if duration_minutes == 0 {
        return 0;
    }
    MIN_INPUT_OPTIONS
        .iter()
        .position(|option| *option == min_minutes)
        .map(|position| position + 1)
        .unwrap_or(0)
}

/// 输入要求显示索引 → 写回值（空白 0 与任何长度 1 均写 0；越界按 0）。
pub(crate) fn min_value(index: usize) -> i32 {
    if index == 0 {
        0
    } else {
        MIN_INPUT_OPTIONS.get(index - 1).copied().unwrap_or(0)
    }
}

/// 分段时长选项变化：关闭 → 输入要求强制空白；从关闭打开且输入要求当前为
/// 空白 → 自动切到「任何长度都使用」（索引 1）；启用态改时长保持原选择。
pub(crate) fn handle_duration_changed(old_index: usize, new_index: usize, min_index: &mut usize) {
    if new_index == 0 {
        *min_index = 0;
    } else if old_index == 0 && *min_index == 0 {
        *min_index = 1;
    }
}

/// 输入要求选项变化：仅启用态接受新选择；关闭态强制空白。
pub(crate) fn handle_min_changed(duration_index: usize, new_index: usize, min_index: &mut usize) {
    *min_index = if duration_index == 0 { 0 } else { new_index };
}

/// 视频编码器页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    #[cfg(test)]
    if crate::layout_probe::is_enabled()
        && let Ok(mut slot) = TEST_ENCODER_SELECTION_RECTS.lock()
    {
        slot.clear();
    }

    // 基准测试后台状态：异步配置加载（一次性）+ 每帧事件轮询 + 失败对话框。
    state.benchmark.ensure_config_loaded();
    state.benchmark.poll();
    if state.benchmark.is_running() {
        ui.ctx()
            .request_repaint_after(crate::time::Duration::from_millis(100));
    }
    if let Some(message) = state.benchmark.take_pending_dialog() {
        state.error_dialog = Some(ErrorDialog::new("基准测试失败", message));
    }

    widgets::page_scroll(ui, "param-video-encoder", |ui| {
        // 内容占满滚动区可用宽；与滚动条的间距由全局 `bar_inner_margin` 统一提供。
        let content_width = ui.available_width().max(1.0);
        ui.allocate_ui_with_layout(
            egui::vec2(content_width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
        // ---- 页头：标题 + 说明 + 编码器前缀图例 ----
        let title = widgets::inline_title_description(
            ui,
            "视频参数 | 编码器",
            "选择视频/图片编码器及其预设、配置文件、场景优化等参数；本机 ffmpeg 不支持的编码器会置灰提示。",
        );
        title.on_hover_text(
            "所谓「GPU 加速」实际是换用对应硬件编码器，并不是同一种编码器的加速模式；\
             每个编码器的速度、画质、体积与可用参数都不同，是否可用以本机 ffmpeg 为准。",
        );
        ui.add_space(2.0);
        render_encoder_legend(ui, &theme);

        // 3FUI 6.6.8 `Panel2`：媒体类型 → 编码标准 → 编码器三连下拉同处一行
        // （180 / 200 / 200，间距 10）；不再各自占据整行，也不自造「编码器选择」分组标题。
        let categories: Vec<String> = match kind_of(state.preset.video_encoder_type) {
            Some(kind) => video_categories_of(kind)
                .into_iter()
                .map(|category| category.name.clone())
                .collect(),
            None => Vec::new(),
        };
        let encoder_names: Vec<String> = if state.preset.video_encoder_category.is_empty() {
            Vec::new()
        } else {
            video_encoders_in_category(&state.preset.video_encoder_category)
                .into_iter()
                .filter(|encoder| {
                    kind_of(state.preset.video_encoder_type)
                        .is_some_and(|kind| encoder.kind == kind)
                })
                .map(|encoder| encoder.name.clone())
                .collect()
        };
        let selected_tooltip = encoder_doc_tooltip(&state.preset.video_encoder_codec);
        let mut missing_note: Option<&'static str> = None;
        widgets::param_flat_card(ui, |ui| {
            let mut render_selection_fields = |ui: &mut egui::Ui| {
                // ---- 媒体类型 ----
                // 6.6.8：媒体类型首项为空（3FUI 下拉不显示「未选择」）。
                let media_labels = ["", "视频", "图片"];
                let mut media_selected = match state.preset.video_encoder_type {
                    VideoEncoderType::Video => "视频",
                    VideoEncoderType::Image => "图片",
                    _ => "",
                }
                .to_owned();
                let field = prefixed_field::prefixed_select(
                    ui,
                    "encoder-type",
                    "媒体类型",
                    inline_text::named(&theme, NamedAccent::Orange),
                    &mut media_selected,
                    &media_labels,
                    ENCODER_TYPE_WIDTH,
                    None,
                );
                let response = widgets::FieldResponse {
                    response: field
                        .response
                        .on_hover_text("视频：常规编码；图片：单帧图片编码器"),
                    changed: field.changed,
                };
                #[cfg(test)]
                if crate::layout_probe::is_enabled()
                    && let Ok(mut slot) = TEST_ENCODER_SELECTION_RECTS.lock()
                {
                    slot.push(("媒体类型", response.response.rect));
                }
                if response.changed() {
                    state.preset.video_encoder_type = match media_selected.as_str() {
                        "视频" => VideoEncoderType::Video,
                        "图片" => VideoEncoderType::Image,
                        _ => VideoEncoderType::NotSelected,
                    };
                    state.preset_modified = true;
                    reset_category_and_codec(state);
                }

                // ---- 编码标准（编码器分类） ----
                if categories.is_empty() {
                    missing_note = Some("请先选择媒体类型");
                    ui.add_enabled_ui(false, |ui| {
                        let mut empty = String::new();
                        let _response = prefixed_field::prefixed_select(
                            ui,
                            "encoder-category",
                            "编码标准",
                            inline_text::named(&theme, NamedAccent::Orange),
                            &mut empty,
                            &[],
                            ENCODER_CATEGORY_WIDTH,
                            None,
                        );
                        #[cfg(test)]
                        if crate::layout_probe::is_enabled()
                            && let Ok(mut slot) = TEST_ENCODER_SELECTION_RECTS.lock()
                        {
                            slot.push(("编码标准", _response.response.rect));
                        }
                    });
                } else {
                    let items: Vec<&str> = categories.iter().map(String::as_str).collect();
                    let mut selected = state.preset.video_encoder_category.clone();
                    if !categories.contains(&selected) {
                        selected = categories[0].clone();
                        state.preset.video_encoder_category = selected.clone();
                    }
                    let field = prefixed_field::prefixed_select(
                        ui,
                        "encoder-category",
                        "编码标准",
                        inline_text::named(&theme, NamedAccent::Orange),
                        &mut selected,
                        &items,
                        ENCODER_CATEGORY_WIDTH,
                        None,
                    );
                    let response = widgets::FieldResponse {
                        response: field
                            .response
                            .on_hover_text("按编码器系列分组（如 H.264 / AV1 / ProRes）"),
                        changed: field.changed,
                    };
                    #[cfg(test)]
                    if crate::layout_probe::is_enabled()
                        && let Ok(mut slot) = TEST_ENCODER_SELECTION_RECTS.lock()
                    {
                        slot.push(("编码标准", response.response.rect));
                    }
                    if response.changed() {
                        state.preset.video_encoder_category = selected;
                        state.preset_modified = true;
                        reset_codec(state);
                    }
                }

                // ---- 具体编码器 ----
                if encoder_names.is_empty() && missing_note.is_none() {
                    missing_note = Some("当前编码标准没有可用编码器");
                }
                let mut codec_selected: Option<String> = None;
                let mut codec_rect: Option<egui::Rect> = None;
                let codec_response = ui
                    .add_enabled_ui(!encoder_names.is_empty(), |ui| {
                        let (selected, response) = encoder_codec_combo(
                            ui,
                            state,
                            &encoder_names,
                            ENCODER_CODEC_WIDTH,
                        );
                        codec_selected = selected;
                        codec_rect = Some(response.rect);
                        response
                    })
                    .inner;
                codec_response.on_hover_text(&selected_tooltip);
                #[cfg(test)]
                if crate::layout_probe::is_enabled()
                    && let (Ok(mut slot), Some(rect)) =
                        (TEST_ENCODER_SELECTION_RECTS.lock(), codec_rect)
                {
                    slot.push(("编码器", rect));
                }
                #[cfg(not(test))]
                let _ = codec_rect;
                if let Some(selected) = codec_selected {
                    state.preset.video_encoder_codec = selected;
                    state.preset_modified = true;
                }
            };
            if ui.available_width()
                >= ENCODER_TYPE_WIDTH
                    + widgets::FORM_LABEL_GAP
                    + ENCODER_CATEGORY_WIDTH
                    + widgets::FORM_LABEL_GAP
                    + ENCODER_CODEC_WIDTH
            {
                multi_column_row(ui, |ui| render_selection_fields(ui));
            } else {
                ui.vertical(|ui| render_selection_fields(ui));
            }
            if let Some(note) = missing_note {
                widgets::wrapped_label(ui, note, theme.text_secondary, theme.font_small);
            }

            // 可用性提示
            if !state.preset.video_encoder_codec.is_empty() {
                let (command_name, sentinel) = encoder_of(&state.preset.video_encoder_codec);
                let available = video_encoder_available(state, &command_name, sentinel);
                let (text, color) = if available && sentinel {
                    (
                        format!(
                            "该项为特殊命令（命令行名 {command_name}）：复制流/禁用输出不经过编码器，始终可用"
                        ),
                        theme.success,
                    )
                } else if available {
                    (
                        format!("本机 ffmpeg 支持该编码器（命令行名 {command_name}）"),
                        theme.success,
                    )
                } else {
                    (
                        format!(
                            "本机 ffmpeg 不支持该编码器「{command_name}」：任务启动前会校验并报错，请改用可用编码器"
                        ),
                        theme.error,
                    )
                };
                widgets::wrapped_label(ui, text, color, theme.font_small);
            }
        });
        ui.add_space(6.0);

        // 解析当前编码器数据（内置数据库）。
        let encoder_data: Option<&'static VideoEncoderData> =
            match find_video_encoder(&state.preset.video_encoder_codec) {
                ResolvedVideoEncoder::Builtin(data) => Some(data),
                ResolvedVideoEncoder::Custom(_) => None,
            };

        // ---- 图片质量（仅图片编码器，先于通用设置）+ 通用设置 ----
        widgets::param_flat_card(ui, |ui| {
            // 编码器类型 = 图片且数据库图片质量参数名非空时才显示本面板。
            if state.preset.video_encoder_type == VideoEncoderType::Image
                && let Some(data) = encoder_data
                && let Some(picture_quality) = &data.picture_quality
                && !picture_quality.arg.trim().is_empty()
            {
                widgets::param_group_title(ui, "图片质量");
                widgets::labeled_row(
                    ui,
                    RowLabel::new("图片编码器质量值")
                        .param(&picture_quality.arg)
                        .tooltip(&picture_quality.range_help),
                    |ui| {
                        // 水印 = 数据库默认值（空则参数名，3FUI `更新图片质量输入`）。
                        let water = if picture_quality.default.is_empty() {
                            picture_quality.arg.trim()
                        } else {
                            picture_quality.default.as_str()
                        };
                        widgets::text_field(
                            ui,
                            "picture-quality",
                            &mut state.preset.video_encoder_image_quality,
                            water,
                            PICTURE_QUALITY_WIDTH,
                        );
                        // 输入框右侧常驻说明「参数名：值范围说明」。
                        ui.add_space(8.0);
                        widgets::wrapped_label(
                            ui,
                            format!(
                                "{}：{}",
                                picture_quality.arg.trim(),
                                picture_quality.range_help
                            ),
                            theme.text_secondary,
                            theme.font_small,
                        );
                    },
                );
            }
            widgets::param_group_title(ui, "通用设置");
            if let Some(data) = encoder_data {
                let mut modified = false;
                render_param_combo(
                    ui,
                    "编码预设",
                    "-preset",
                    &data.preset,
                    &mut state.preset.video_encoder_preset,
                    &mut modified,
                );
                render_param_combo(
                    ui,
                    "配置文件",
                    "-profile",
                    &data.profile,
                    &mut state.preset.video_encoder_profile,
                    &mut modified,
                );
                render_param_combo(
                    ui,
                    "场景优化",
                    "-tune",
                    &data.tune,
                    &mut state.preset.video_encoder_tune,
                    &mut modified,
                );
                if modified {
                    state.preset_modified = true;
                }
            } else {
                widgets::wrapped_label(
                    ui,
                    "该编码器不在内置数据库中（或尚未选择）。自定义编码器请在「软件设置 → 高级」中维护；\
                     命令行名将直接作为 -c:v 使用。",
                    theme.text_secondary,
                    theme.font_body,
                );
                copy_line_hint(ui, state);
            }
        });
        ui.add_space(6.0);

        // ---- 特定选项：GPU 编号 + 编码线程数同处一行(3FUI `Panel5`) ----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "特定选项");
            multi_column_row(ui, |ui| {
                prefixed_field::prefixed_text_field(
                    ui,
                    "encoder-gpu",
                    "-gpu",
                    inline_text::named(&theme, NamedAccent::YellowGreen),
                    &mut state.preset.video_encoder_gpu,
                    "",
                    GPU_FIELD_WIDTH,
                );
                ui.label(
                    egui::RichText::new("NVIDIA GPU 索引")
                        .size(theme.font_small)
                        .color(theme.text),
                )
                .on_hover_text(
                    "NVIDIA GPU 索引；与任务管理器/NVIDIA 工具显示的编号可能不同。\
                     仅适用于「CPU 解码 + NVENC 编码」的组合；全 NVIDIA CUDA 链路不需要该参数，\
                     硬件在解码页指定。",
                );
                prefixed_field::prefixed_text_field(
                    ui,
                    "encoder-threads",
                    "-threads",
                    inline_text::named(&theme, NamedAccent::MediumPurple),
                    &mut state.preset.video_encoder_threads,
                    "",
                    THREADS_FIELD_WIDTH,
                );
                ui.label(
                    egui::RichText::new("CPU 编码线程数")
                        .size(theme.font_small)
                        .color(theme.text),
                )
                .on_hover_text(
                    "CPU 编码线程数；不保证生效：编码器有自己的线程策略，\
                     多数硬件编码器会忽略该参数。",
                );
            });
        });
        ui.add_space(6.0);

        // ---- 分段编码 & 断点续编：分段时长 + 输入要求（3FUI Designer 分组）----
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, SEGMENT_GROUP_TITLE, SEGMENT_GROUP_NOTE);
            ui.add_space(4.0);
            render_segment_options(ui, state);
        });
        ui.add_space(10.0);

        // ---- 基准测试 ----
        render_benchmark_card(state, ui);
            },
        );
    });

    render_benchmark_confirm(state, ui);
}

/// 3FUI 42px 参数行：行内并排多列（间距走共享 token；窄窗自动换行，不撑出视口）。
fn multi_column_row(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    multi_column_row_with_gap(ui, widgets::FORM_LABEL_GAP, add_contents);
}

/// 同 [`multi_column_row`]，但使用指定列间距（分段行按 Designer `JustEmptyControl3` 用 10）。
fn multi_column_row_with_gap(
    ui: &mut egui::Ui,
    gap: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let theme = crate::theme::current(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        // 行内「标签 → 控件」与「控件 → 标签」统一走 token（此前写死 10）。
        ui.spacing_mut().item_spacing.x = gap;
        ui.set_min_height(theme.row_height);
        add_contents(ui);
    });
}

/// 分段编码分组：分段时长与输入要求两个前缀下拉；常规宽度同一行
/// （220 + 10 + 220），窄窗换成上下两行，保留控件顺序与前缀。
fn render_segment_options(ui: &mut egui::Ui, state: &mut AppState) {
    if ui.available_width() >= SEGMENT_OPTION_WIDTH * 2.0 + SEGMENT_OPTION_GAP {
        multi_column_row_with_gap(ui, SEGMENT_OPTION_GAP, |ui| {
            render_segment_fields(ui, state);
        });
    } else {
        ui.vertical(|ui| {
            render_segment_fields(ui, state);
        });
    }
}

/// 分段编码两个下拉的联动/写回：仅「输入要求」随分段时长禁用；修改时写回
/// `state.preset` 两个分段字段并标记 `preset_modified`，不触碰其它预设字段。
fn render_segment_fields(ui: &mut egui::Ui, state: &mut AppState) {
    let theme = state.theme;
    let orange = inline_text::named(&theme, NamedAccent::Orange);
    let duration_idx = duration_index(state.preset.video_segment_minutes);
    let mut min_idx = min_index(
        state.preset.video_segment_min_minutes,
        duration_value(duration_idx),
    );
    let mut selected_duration = SEGMENT_DURATION_LABELS
        .get(duration_idx)
        .copied()
        .unwrap_or(SEGMENT_DURATION_LABELS[0])
        .to_owned();

    let duration_field = prefixed_field::prefixed_select(
        ui,
        "encoder-segment-minutes",
        "分段时长",
        orange,
        &mut selected_duration,
        &SEGMENT_DURATION_LABELS,
        SEGMENT_OPTION_WIDTH,
        None,
    );
    if duration_field.changed() {
        let new_idx = SEGMENT_DURATION_LABELS
            .iter()
            .position(|label| *label == selected_duration)
            .unwrap_or(0);
        handle_duration_changed(duration_idx, new_idx, &mut min_idx);
        state.preset.video_segment_minutes = duration_value(new_idx);
        state.preset.video_segment_min_minutes = min_value(min_idx);
        state.preset_modified = true;
    }

    let min_enabled = duration_index(state.preset.video_segment_minutes) != 0;
    let mut selected_min = SEGMENT_MIN_INPUT_LABELS
        .get(min_idx)
        .copied()
        .unwrap_or("")
        .to_owned();
    ui.add_enabled_ui(min_enabled, |ui| {
        let min_field = prefixed_field::prefixed_select(
            ui,
            "encoder-segment-min-minutes",
            "输入要求",
            orange,
            &mut selected_min,
            &SEGMENT_MIN_INPUT_LABELS,
            SEGMENT_OPTION_WIDTH,
            None,
        );
        if min_field.changed() {
            let new_idx = SEGMENT_MIN_INPUT_LABELS
                .iter()
                .position(|label| *label == selected_min)
                .unwrap_or(0);
            handle_min_changed(
                duration_index(state.preset.video_segment_minutes),
                new_idx,
                &mut min_idx,
            );
            state.preset.video_segment_min_minutes = min_value(min_idx);
            state.preset_modified = true;
        }
    });
}

/// 具体编码器下拉（不可用项置灰并带逐项 tooltip）；返回新选中的编码器名。
fn encoder_codec_combo(
    ui: &mut egui::Ui,
    state: &AppState,
    encoder_names: &[String],
    width: f32,
) -> (Option<String>, egui::Response) {
    let theme = crate::theme::current(ui.ctx());
    let width = width.min(ui.available_width()).max(80.0);
    let enabled = ui.is_enabled();
    let mut selected = state.preset.video_encoder_codec.clone();
    let mut changed = false;
    let response = ui
        .push_id("encoder-codec", |ui| {
            ui.scope(|ui| {
                prefixed_field::apply_combo_visuals(ui, &theme);
                let display = if selected.is_empty() {
                    "（空）".to_owned()
                } else {
                    selected.clone()
                };
                let prefix_color = if enabled {
                    inline_text::named(&theme, NamedAccent::Orange)
                } else {
                    theme.text_disabled
                };
                let selected_text = prefixed_field::prefixed_job(
                    &theme,
                    "编码器",
                    prefix_color,
                    display.as_str(),
                    if enabled {
                        theme.text
                    } else {
                        theme.text_disabled
                    },
                    None,
                    width,
                );
                egui::ComboBox::from_id_salt("codec")
                    .width(width)
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                        ui.set_min_width(width);
                        for name in encoder_names {
                            let (command, sentinel) = encoder_of(name);
                            let available = video_encoder_available(state, &command, sentinel);
                            let tooltip = encoder_item_tooltip(name);
                            ui.add_enabled_ui(available, |ui| {
                                let label = if available {
                                    name.clone()
                                } else {
                                    format!("{name}（本机 ffmpeg 不支持）")
                                };
                                if ui
                                    .selectable_value(&mut selected, name.clone(), label)
                                    .on_hover_text(tooltip)
                                    .changed()
                                {
                                    changed = true;
                                }
                            });
                        }
                    })
                    .response
            })
            .inner
        })
        .inner;
    (changed.then_some(selected), response)
}

/// 编码器前缀图例（lib=CPU、nvenc=NVIDIA、qsv=Intel、amf=AMD）。
fn render_encoder_legend(ui: &mut egui::Ui, theme: &Theme) {
    let size = theme.font_small;
    inline_text::rich_line(
        ui,
        vec![
            Piece::body("编码器前缀：lib = ", theme.text_secondary, theme).with_size(size),
            Piece::body(
                "CPU",
                inline_text::named(theme, NamedAccent::MediumPurple),
                theme,
            )
            .with_size(size),
            Piece::body("，nvenc = ", theme.text_secondary, theme).with_size(size),
            Piece::body(
                "NVIDIA",
                inline_text::named(theme, NamedAccent::YellowGreen),
                theme,
            )
            .with_size(size),
            Piece::body("，qsv = ", theme.text_secondary, theme).with_size(size),
            Piece::body(
                "Intel",
                inline_text::named(theme, NamedAccent::CornflowerBlue),
                theme,
            )
            .with_size(size),
            Piece::body("，amf = ", theme.text_secondary, theme).with_size(size),
            Piece::body(
                "AMD",
                inline_text::named(theme, NamedAccent::IndianRed),
                theme,
            )
            .with_size(size),
        ],
    );
    ui.add_space(4.0);
}

/// 编码器命令行名与是否为「复制流/禁用」哨兵项。
fn encoder_of(display_name: &str) -> (String, bool) {
    match find_video_encoder(display_name) {
        ResolvedVideoEncoder::Builtin(data) => {
            (data.command_name.clone(), data.is_copy || data.is_disabled)
        }
        ResolvedVideoEncoder::Custom(data) => (data.command_name.clone(), false),
    }
}

/// 编码器下拉项 tooltip（描述语义；不复制上游长文案）。
fn encoder_item_tooltip(display_name: &str) -> String {
    match find_video_encoder(display_name) {
        ResolvedVideoEncoder::Builtin(data) => data.description.clone(),
        ResolvedVideoEncoder::Custom(_) => "不在内置编码器数据库中".to_owned(),
    }
}

/// 当前编码器的文档 tooltip（描述 + 视觉体积均衡点 + 无损说明 + 特殊/必要参数）。
fn encoder_doc_tooltip(display_name: &str) -> String {
    let ResolvedVideoEncoder::Builtin(data) = find_video_encoder(display_name) else {
        return "该编码器不在内置数据库中（或尚未选择）。".to_owned();
    };
    let mut lines: Vec<String> = vec![data.description.clone()];
    if !data.doc.balance_note.trim().is_empty() {
        lines.push(format!("视觉体积均衡点：{}", data.doc.balance_note));
    }
    if !data.doc.lossless_note.trim().is_empty() {
        lines.push(format!("无损模式：{}", data.doc.lossless_note));
    }
    if !data.extra_default.is_empty() {
        let params = data
            .extra_default
            .iter()
            .map(|param| param.name.clone())
            .collect::<Vec<_>>()
            .join("、");
        lines.push(format!("默认附加参数：{params}"));
    }
    for (title, params) in [("特殊参数", &data.special), ("必要参数", &data.required)] {
        if params.is_empty() {
            continue;
        }
        let body = params
            .iter()
            .map(|param| format!("{}：{}", param.name, param.description))
            .collect::<Vec<_>>()
            .join("\n");
        lines.push(format!("{title}：\n{body}"));
    }
    lines.join("\n\n")
}

/// 基准测试卡片（控件顺序：当前配置 → 测试分辨率 → 开始/停止 → 运行状态 → 结果）。
fn render_benchmark_card(state: &mut AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    // 先取快照，避免渲染过程中对 `state.benchmark` 的借用冲突。
    let running = state.benchmark.is_running();
    let status_text = state.benchmark.status_text();
    let result = state.benchmark.result().cloned();
    let error = state.benchmark.error().map(str::to_owned);
    let cancelled = state.benchmark.last_cancelled();
    let config = state.benchmark.config().cloned();
    let block_reason = benchmark_start_block(state);
    let resolution = state.benchmark.resolution();
    let confirm_pending = state.benchmark.pending_confirm();

    widgets::param_flat_card(ui, |ui| {
        inline_text::heading_toned(ui, "基准测试", BENCHMARK_NOTE, theme.text_description);
        ui.add_space(4.0);

        // 当前配置显示（CPU → 内存 → 各 GPU；异步加载，失败保持“无”）。
        render_current_config(ui, &theme, config.as_ref());
        ui.add_space(2.0);

        // 测试分辨率。
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
            let labels: Vec<&str> = RESOLUTIONS.iter().map(|item| item.label).collect();
            let mut selected = resolution.label.to_owned();
            let field = prefixed_field::prefixed_select(
                ui,
                "benchmark-resolution",
                "测试分辨率",
                inline_text::named(&theme, NamedAccent::Violet),
                &mut selected,
                &labels,
                BENCHMARK_RESOLUTION_WIDTH,
                None,
            );
            let response = widgets::FieldResponse {
                response: field
                    .response
                    .on_hover_text("合成源 testsrc2 的尺寸；默认 1080P"),
                changed: field.changed,
            };
            if response.changed()
                && let Some(index) = RESOLUTIONS.iter().position(|item| item.label == selected)
            {
                state.benchmark.set_resolution_index(index);
            }
            ui.label(
                egui::RichText::new(format!("{}×{}", resolution.width, resolution.height))
                    .size(theme.font_small)
                    .monospace()
                    .color(theme.text_weak),
            );
        });

        // 开始 / 停止 + 运行状态。
        ui.horizontal(|ui| {
            let can_start = block_reason.is_none() && !running && !confirm_pending;
            let start = widgets::plain_button_enabled(ui, "开始测试", can_start);
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("benchmark.start", start.rect);
            let start = match &block_reason {
                Some(reason) if !running => start.on_disabled_hover_text(reason),
                _ => start,
            };
            if start.clicked() {
                state.benchmark.request_start();
            }
            let stop = widgets::plain_button_enabled(ui, "停止", running);
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("benchmark.cancel", stop.rect);
            if stop.clicked() {
                state.benchmark.stop();
            }
            ui.add_space(8.0);
            if running {
                ui.label(
                    egui::RichText::new(&status_text)
                        .size(theme.font_body)
                        .color(theme.accent),
                );
            }
        });
        if let Some(reason) = &block_reason
            && !running
        {
            widgets::wrapped_label(
                ui,
                format!("无法开始：{reason}"),
                theme.text_weak,
                theme.font_small,
            );
        }

        // 结果 / 评价 / 失败。
        if let Some(result) = &result {
            let rating = result.rating();
            widgets::wrapped_label(
                ui,
                format!("评价：{}", rating.label()),
                rating.color(&theme),
                theme.font_body,
            );
            ui.label(
                egui::RichText::new(format_frame_details(result))
                    .size(theme.font_body)
                    .color(theme.text),
            );
            ui.label(
                egui::RichText::new(format_percent_resource("CPU（全核合计）", &result.cpu))
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            ui.label(
                egui::RichText::new(format_bytes_resource("RAM", &result.ram))
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            ui.label(
                egui::RichText::new(format_percent_resource("GPU", &result.gpu))
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            if cancelled {
                widgets::wrapped_label(
                    ui,
                    "已取消：以上为已采集样本的部分结果。",
                    theme.warning,
                    theme.font_small,
                );
            }
        } else if let Some(error) = &error {
            widgets::wrapped_label(ui, "评价：基准测试失败", theme.error, theme.font_body);
            widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
        } else if cancelled && !running {
            widgets::wrapped_label(
                ui,
                "已取消：未采集到有效样本。",
                theme.text_secondary,
                theme.font_body,
            );
        }
    });
}

/// 当前配置行（“当前配置：无” → “CPU | 内存 | GPU…”）。CPU/GPU 名按厂商着色。
fn render_current_config(ui: &mut egui::Ui, theme: &Theme, config: Option<&ConfigDisplay>) {
    let Some(config) = config.filter(|config| !config.is_empty()) else {
        ui.label(
            egui::RichText::new("当前配置：无")
                .size(theme.font_small)
                .color(theme.text_weak),
        );
        return;
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new("当前配置：")
                .size(theme.font_small)
                .color(theme.text_secondary),
        );
        let mut parts: Vec<(String, egui::Color32)> = Vec::new();
        if let Some(cpu) = &config.cpu {
            parts.push((
                cpu.clone(),
                inline_text::named(theme, NamedAccent::MediumPurple),
            ));
        }
        if config.memory_bytes > 0 {
            parts.push((format_bytes(config.memory_bytes), theme.text));
        }
        for gpu in &config.gpus {
            parts.push((gpu.name.clone(), gpu_vendor_color(gpu.vendor, theme)));
        }
        for (index, (text, color)) in parts.iter().enumerate() {
            if index > 0 {
                ui.label(
                    egui::RichText::new("|")
                        .size(theme.font_small)
                        .color(theme.text_weak),
                );
            }
            ui.label(
                egui::RichText::new(text)
                    .size(theme.font_small)
                    .color(*color),
            );
        }
    });
}

/// GPU 厂商展示色。
fn gpu_vendor_color(vendor: GpuVendor, theme: &Theme) -> egui::Color32 {
    match vendor {
        GpuVendor::Nvidia => inline_text::named(theme, NamedAccent::YellowGreen),
        GpuVendor::Amd => inline_text::named(theme, NamedAccent::IndianRed),
        GpuVendor::Intel => inline_text::named(theme, NamedAccent::CornflowerBlue),
        GpuVendor::Other => theme.text,
    }
}

/// 开始测试的禁用原因（None = 可以开始）。
fn benchmark_start_block(state: &AppState) -> Option<String> {
    if state.ffmpeg_paths.is_none() {
        return Some(
            "尚未检测到可用的 ffmpeg：请等待能力探测完成，或在「设置 → FFmpeg 版本管理」中为主要编码任务指定 ffmpeg 路径。"
                .to_owned(),
        );
    }
    let resolved = find_video_encoder(&state.preset.video_encoder_codec);
    let encoder = resolved.data();
    if state.preset.video_encoder_codec.trim().is_empty() || encoder.command_name.trim().is_empty()
    {
        return Some("请先选择可编码的视频或图片编码器（复制流/禁用视频不能测试）。".to_owned());
    }
    if encoder.is_copy {
        return Some("当前编码器是「复制流」，不进行编码，无法基准测试。".to_owned());
    }
    if encoder.is_disabled {
        return Some("当前编码器是「禁用视频」，无法基准测试。".to_owned());
    }
    if !video_encoder_available(state, &encoder.command_name, false) {
        return Some(format!(
            "本机 ffmpeg 不支持编码器「{}」，无法基准测试。",
            encoder.command_name
        ));
    }
    None
}

/// 确认对话框（本地 egui Window；确认后才真正启动，取消则不下发进程）。
fn render_benchmark_confirm(state: &mut AppState, ui: &egui::Ui) {
    if !state.benchmark.pending_confirm() {
        return;
    }
    let resolution = state.benchmark.resolution();
    let theme = state.theme;
    let mut action: Option<bool> = None;
    widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-benchmark-confirm-window"),
        "确认基准测试",
    )
    .resizable(false)
    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
    .show(ui.ctx(), |ui| {
        widgets::wrapped_label(
            ui,
            format!(
                "确认使用当前视频参数测试 {}（{}×{}）？测试约 10 秒，输出直接丢弃不写入文件。",
                resolution.label, resolution.width, resolution.height
            ),
            theme.text,
            theme.font_body,
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let confirm = ui.button("开始测试");
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("benchmark.confirm.start", confirm.rect);
            if confirm.clicked() {
                action = Some(true);
            }
            let cancel = ui.button("取消");
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("benchmark.confirm.cancel", cancel.rect);
            if cancel.clicked() {
                action = Some(false);
            }
        });
    });
    match action {
        Some(true) => start_benchmark(state),
        Some(false) => state.benchmark.cancel_confirm(),
        None => {}
    }
}

/// 生成基准测试命令并启动（预设快照；之后的参数改动不影响本次测试）。
#[cfg(target_arch = "wasm32")]
fn start_benchmark(state: &mut AppState) {
    // 浏览器不生成/执行本地命令：把当前预设快照与分辨率下标交给服务端基准运行。
    let resolution_index = state.benchmark.resolution_index();
    let preset = state.preset.clone();
    if let Err(error) = state.benchmark.start_remote(preset, resolution_index) {
        state.benchmark.report_failure(error);
    }
}

/// 生成基准测试命令并启动（预设快照；之后的参数改动不影响本次测试）。
#[cfg(not(target_arch = "wasm32"))]
fn start_benchmark(state: &mut AppState) {
    // 基准测试使用「主要编码任务」功能解析的 ffmpeg。
    let program: PathBuf = state
        .feature_paths(ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature::PrimaryEncode)
        .ffmpeg;
    let resolution = state.benchmark.resolution();
    let preset = state.preset.clone();
    match generate_benchmark_stage(&preset, resolution.width, resolution.height) {
        Ok(stage) => {
            if let Err(error) = state.benchmark.start(program, stage.argv) {
                state.benchmark.report_failure(error);
            }
        }
        Err(error) => state.benchmark.report_failure(error),
    }
}

fn copy_line_hint(ui: &mut egui::Ui, state: &AppState) {
    let theme = state.theme;
    if state.preset.video_encoder_codec.is_empty() {
        ui.label(
            egui::RichText::new("提示：先选择媒体类型与编码标准。")
                .size(theme.font_small)
                .color(theme.text_weak),
        );
    }
}

/// 渲染 `-preset` / `-profile` / `-tune` 一类下拉（含「空」选项）。
///
/// 3FUI 的「通用设置」三行常驻（`清空编码器参数` 把 `PrefixText` 固定为
/// `-preset/-profile/-tune`）；编码器没有对应候选时保留空下拉，不隐藏整行。
/// `fallback_param` 是数据库参数名为空时行标签显示的前缀。
fn render_param_combo(
    ui: &mut egui::Ui,
    label: &str,
    fallback_param: &str,
    params: &ffmpegfreeui_rs_core::encoder::ParamList,
    value: &mut String,
    modified: &mut bool,
) {
    let param = if params.arg.trim().is_empty() {
        fallback_param
    } else {
        params.arg.as_str()
    };
    let mut items: Vec<&str> = vec![""];
    items.extend(params.values.iter().map(String::as_str));
    let theme = crate::theme::current(ui.ctx());
    let note = match label {
        "编码预设" => PRESET_NOTE,
        "配置文件" => PROFILE_NOTE,
        "场景优化" => TUNE_NOTE,
        _ => "",
    };
    let mut selected = value.clone();
    let mut pieces = vec![Piece::body(label, theme.text, &theme).with_size(theme.font_small)];
    if !note.is_empty() {
        pieces.push(
            Piece::body(note, theme.text_secondary, &theme)
                .with_size(theme.font_small)
                .with_gap(10.0),
        );
    }
    let available = ui.available_width();
    if available >= GENERAL_PARAM_WIDTH + widgets::FORM_LABEL_GAP + 140.0 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
            ui.set_min_height(theme.row_height);
            let field = prefixed_field::prefixed_select(
                ui,
                ("encoder-param", label),
                param,
                inline_text::named(&theme, NamedAccent::Orange),
                &mut selected,
                &items,
                GENERAL_PARAM_WIDTH,
                None,
            );
            let response = widgets::FieldResponse {
                response: field.response.on_hover_text(params.range_help.as_str()),
                changed: field.changed,
            };
            if response.changed() {
                *value = selected.clone();
                *modified = true;
            }
            let hint = inline_text::rich_line(ui, pieces);
            hint.on_hover_text(params.range_help.as_str());
        });
    } else {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
            let field = prefixed_field::prefixed_select(
                ui,
                ("encoder-param", label),
                param,
                inline_text::named(&theme, NamedAccent::Orange),
                &mut selected,
                &items,
                GENERAL_PARAM_WIDTH,
                None,
            );
            let response = widgets::FieldResponse {
                response: field.response.on_hover_text(params.range_help.as_str()),
                changed: field.changed,
            };
            if response.changed() {
                *value = selected;
                *modified = true;
            }
        });
        let hint = inline_text::rich_line(ui, pieces);
        hint.on_hover_text(params.range_help.as_str());
    }
}

/// 类型变化后：分类无效时重置分类与编码器。
fn reset_category_and_codec(state: &mut AppState) {
    let categories: Vec<String> = match kind_of(state.preset.video_encoder_type) {
        Some(kind) => video_categories_of(kind)
            .into_iter()
            .map(|category| category.name.clone())
            .collect(),
        None => Vec::new(),
    };
    if !categories.contains(&state.preset.video_encoder_category) {
        state.preset.video_encoder_category = categories.first().cloned().unwrap_or_default();
        reset_codec(state);
    }
}

/// 分类变化后：编码器无效时重置为分类第一项。
fn reset_codec(state: &mut AppState) {
    let names: Vec<String> = video_encoders_in_category(&state.preset.video_encoder_category)
        .into_iter()
        .map(|encoder| encoder.name.clone())
        .collect();
    if !names.contains(&state.preset.video_encoder_codec) {
        state.preset.video_encoder_codec = names.first().cloned().unwrap_or_default();
        state.preset_modified = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, Sender};

    /// 收集一帧里所有文字标签（用于无头渲染结构断言）。
    fn rendered_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, texts);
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

    #[test]
    fn video_encoder_page_renders_four_groups_and_benchmark_card() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-video-encoder-render-{}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset.video_encoder_type = VideoEncoderType::Video;
        state.preset.video_encoder_category = "H.264/AVC".to_owned();
        state.preset.video_encoder_codec = "libx264".to_owned();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| render(&mut state, ui, &cmd_tx));
        output.textures_delta.clear();
        let texts = rendered_texts(&output);
        for expected in [
            "视频参数 | 编码器",
            "媒体类型",
            "编码标准",
            "通用设置",
            "特定选项",
            "分段编码 & 断点续编",
            "仅支持标准编码任务 + 恒定帧率，不支持剪辑区间",
            "分段时长  关闭",
            "输入要求",
            "基准测试",
            "当前配置：无",
            "测试分辨率",
            "开始测试",
            "停止",
        ] {
            assert!(
                texts
                    .iter()
                    .any(|text| text == expected || text.starts_with(expected)),
                "页面缺少关键文本「{expected}」：{texts:?}"
            );
        }

        // 点击「开始测试」后先弹确认对话框（不直接启动进程）。
        // 新建的 egui Window 在第一帧只建立 Area，下一帧才产出文本 Shape。
        state.benchmark.request_start();
        let run_frame = |ctx: &egui::Context, state: &mut AppState| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 1200.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| render(state, ui, &cmd_tx));
            output.textures_delta.clear();
            rendered_texts(&output)
        };
        let _ = run_frame(&ctx, &mut state);
        let texts = run_frame(&ctx, &mut state);
        for expected in ["确认基准测试", "取消"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "确认对话框缺少「{expected}」：{texts:?}"
            );
        }
        assert!(state.benchmark.pending_confirm(), "确认前应保持待确认状态");
        assert!(!state.benchmark.is_running(), "确认前不应启动进程");
    }

    /// 串行化共享静态槽位的布局用例（cargo 测试默认并行，多个 render 会互相覆盖）。
    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn encoder_page_state(kind: VideoEncoderType, category: &str, codec: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-video-encoder-layout-{}-{}",
            std::process::id(),
            line!()
        ));
        let mut state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(&root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        state.preset.video_encoder_type = kind;
        state.preset.video_encoder_category = category.to_owned();
        state.preset.video_encoder_codec = codec.to_owned();
        state
    }

    #[test]
    fn encoder_selection_row_matches_3fui_columns() {
        let _guard = serial_guard();
        // 3FUI 6.6.8 `Panel2`：三个下拉同一行，宽 180 / 200 / 200。
        assert_eq!(
            (
                ENCODER_TYPE_WIDTH,
                ENCODER_CATEGORY_WIDTH,
                ENCODER_CODEC_WIDTH
            ),
            (180.0, 200.0, 200.0)
        );
        let _probe = crate::layout_probe::enable();
        let mut state = encoder_page_state(VideoEncoderType::Video, "H.264/AVC", "libx264");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1600.0),
            )),
            ..egui::RawInput::default()
        };
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| render(&mut state, ui, &cmd_tx));
            output.textures_delta.clear();
        }
        let rects = TEST_ENCODER_SELECTION_RECTS
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or_default();
        let find = |needle: &str| -> egui::Rect {
            rects
                .iter()
                .find(|(name, _)| *name == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少编码器选择控件「{needle}」：{rects:?}"))
        };
        let media = find("媒体类型");
        let category = find("编码标准");
        let encoder = find("编码器");
        for (name, rect, expected) in [
            ("媒体类型", media, ENCODER_TYPE_WIDTH),
            ("编码标准", category, ENCODER_CATEGORY_WIDTH),
            ("编码器", encoder, ENCODER_CODEC_WIDTH),
        ] {
            assert!(
                (rect.width() - expected).abs() < 2.5,
                "{name} 下拉宽应为 {expected}，实际 {}",
                rect.width()
            );
        }
        for (left, right) in [(media, category), (category, encoder)] {
            assert!(
                (left.center().y - right.center().y).abs() < 8.0,
                "三个下拉应同处一行（y {} vs {}）",
                left.center().y,
                right.center().y
            );
            assert!(left.left() < right.left(), "列顺序应为左→右");
        }
    }

    #[test]
    fn encoder_field_widths_match_3fui_designer() {
        let _guard = serial_guard();
        // 3FUI 6.6.8：`-gpu` 100、`-threads` 120 同一行；图片质量输入框 180。
        let _probe = crate::layout_probe::enable();
        let mut state = encoder_page_state(VideoEncoderType::Video, "H.264/AVC", "libx264");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut records = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| render(&mut state, ui, &cmd_tx));
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let field = |records: &[crate::layout_probe::ControlRecord], needle: &str| -> egui::Rect {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_TEXT_FIELD
                        && record.label.contains(needle)
                })
                .map(|record| record.rect)
                .unwrap_or_else(|| {
                    panic!(
                        "缺少输入框「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        let gpu = field(&records, "encoder-gpu");
        let threads = field(&records, "encoder-threads");
        assert!((gpu.width() - GPU_FIELD_WIDTH).abs() < 1.0);
        assert!((threads.width() - THREADS_FIELD_WIDTH).abs() < 1.0);
        assert!(
            (gpu.top() - threads.top()).abs() < 1.0,
            "GPU/线程数应同一行"
        );
        assert!(gpu.left() < threads.left());

        // 图片质量：输入框 180。
        let mut state = encoder_page_state(VideoEncoderType::Image, "PNG", "png");
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| render(&mut state, ui, &cmd_tx));
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let picture = field(&records, "picture-quality");
        assert!(
            (picture.width() - PICTURE_QUALITY_WIDTH).abs() < 1.0,
            "图片质量输入框应为 180，实际 {}",
            picture.width()
        );
    }

    #[test]
    fn encoder_legend_and_tooltip_texts_are_non_empty() {
        let tooltip = encoder_doc_tooltip("libx264");
        assert!(!tooltip.is_empty());
        assert!(tooltip.contains("特殊参数"), "{tooltip}");
        assert_eq!(
            encoder_item_tooltip("不存在的编码器"),
            "不在内置编码器数据库中"
        );
        assert!(encoder_doc_tooltip("不存在的编码器").contains("不在内置数据库中"));
    }

    #[test]
    fn encoder_command_lookup_marks_sentinels() {
        assert_eq!(encoder_of("libx264").0, "libx264");
        assert!(!encoder_of("libx264").1);
        assert!(encoder_of("copy").1);
        assert!(encoder_of("-vn").1);
    }

    #[test]
    fn resolution_table_matches_upstream_order() {
        let labels: Vec<&str> = RESOLUTIONS.iter().map(|item| item.label).collect();
        assert_eq!(
            labels,
            vec!["720P", "900P", "1080P", "1440P", "2160P", "4320P"]
        );
        assert_eq!((RESOLUTIONS[0].width, RESOLUTIONS[0].height), (1280, 720));
        assert_eq!((RESOLUTIONS[3].width, RESOLUTIONS[3].height), (2560, 1440));
        assert_eq!((RESOLUTIONS[5].width, RESOLUTIONS[5].height), (7680, 4320));
    }

    fn render_image_encoder_texts() -> Vec<String> {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-image-encoder-render-{}-{}",
            std::process::id(),
            line!()
        ));
        let mut state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(&root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        state.preset.video_encoder_type = VideoEncoderType::Image;
        state.preset.video_encoder_category = "PNG".to_owned();
        state.preset.video_encoder_codec = "png".to_owned();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 1400.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| render(&mut state, ui, &cmd_tx));
            texts = rendered_texts(&output);
            output.textures_delta.clear();
        }
        texts
    }

    #[test]
    fn image_quality_panel_shows_param_and_range_label() {
        // 图片质量输入框右侧常驻「参数名：值范围说明」；水印为数据库默认值。
        let texts = render_image_encoder_texts();
        assert!(
            texts
                .iter()
                .any(|text| text == "-compression_level：压缩强度：0=最快，9=体积最小"),
            "图片质量行应显示参数名：值范围说明：{texts:#?}"
        );
        assert!(
            texts.iter().any(|text| text == "图片质量"),
            "应显示图片质量分组：{texts:#?}"
        );
        assert!(
            texts.iter().any(|text| text == "6"),
            "水印/值应为数据库默认值 6：{texts:#?}"
        );
    }

    #[test]
    fn empty_encoder_param_lists_keep_empty_dropdowns() {
        // PNG 没有预设/配置文件/场景优化候选时，3FUI 仍保留三行空下拉，
        // 行标签前缀固定 -preset/-profile/-tune；不再整行隐藏。
        let texts = render_image_encoder_texts();
        for label in ["编码预设", "配置文件", "场景优化"] {
            assert!(
                texts
                    .iter()
                    .any(|text| text == label || text.starts_with(label)),
                "通用设置应保留「{label}」行：{texts:#?}"
            );
        }
        for param in ["-preset", "-profile", "-tune"] {
            assert!(
                texts
                    .iter()
                    .any(|text| text.trim() == param || text.starts_with(param)),
                "行标签应显示前缀「{param}」：{texts:#?}"
            );
        }
    }

    #[test]
    fn media_type_first_option_is_blank() {
        // 媒体类型首项为空，不再显示「未选择」。
        let texts = render_image_encoder_texts();
        assert!(
            !texts.iter().any(|text| text == "未选择"),
            "媒体类型下拉不应再有「未选择」占位：{texts:#?}"
        );
    }

    #[test]
    fn start_block_reason_for_missing_ffmpeg() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-ui-video-encoder-test-{}-{}",
            std::process::id(),
            line!()
        ));
        let mut state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(&root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        state.preset.video_encoder_codec = "libx264".to_owned();
        // ffmpeg 路径未探测到 → 禁用并提示。
        let reason = benchmark_start_block(&state).expect("应给出原因");
        assert!(reason.contains("ffmpeg"), "{reason}");
        // 复制流 → 给出复制流原因（先伪造 ffmpeg 路径）。
        state.ffmpeg_paths = Some(ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: "/usr/bin/ffmpeg".into(),
            ffprobe: "/usr/bin/ffprobe".into(),
            ffplay: None,
        });
        state.preset.video_encoder_codec = "copy".to_owned();
        let reason = benchmark_start_block(&state).expect("应给出原因");
        assert!(reason.contains("复制流"), "{reason}");
        state.preset.video_encoder_codec = "libx264".to_owned();
        assert!(benchmark_start_block(&state).is_none());
    }

    fn render_video_encoder_extent(content_width: f32) -> (f32, Vec<(String, egui::Rect)>) {
        let mut state = encoder_page_state(VideoEncoderType::Video, "H.264/AVC", "libx264");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut max_right = 0.0_f32;
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 1800.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 1800.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            fn visit(
                shape: &egui::Shape,
                max_right: &mut f32,
                texts: &mut Vec<(String, egui::Rect)>,
            ) {
                match shape {
                    egui::Shape::Text(text) => {
                        let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                        *max_right = max_right.max(rect.right());
                        texts.push((text.galley.text().to_owned(), rect));
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            visit(shape, max_right, texts);
                        }
                    }
                    _ => {}
                }
            }
            max_right = 0.0;
            texts.clear();
            for clipped in &output.shapes {
                visit(&clipped.shape, &mut max_right, &mut texts);
            }
            output.textures_delta.clear();
        }
        (max_right, texts)
    }

    /// 回归（用户反馈 + 统一滚动条间距）：视频编码器页不再额外加本页右留白，
    /// 内容使用滚动区可用宽（与滚动条的间距由全局 `bar_inner_margin` 提供）；
    /// 中等/宽/极窄宽度都不得横向溢出。
    #[test]
    fn video_encoder_uses_full_width_without_horizontal_overflow() {
        for width in [944.0_f32, 734.0] {
            let (max_right, texts) = render_video_encoder_extent(width);
            assert!(
                max_right <= width + 0.75,
                "内容右缘 {max_right} 不应越出视口（内容宽 {width}）"
            );
            assert!(
                texts.iter().any(|(text, _)| text.contains("基准测试")),
                "缩进后仍应完整渲染基准测试说明"
            );
            let duration = texts
                .iter()
                .find(|(text, _)| text.starts_with("分段时长"))
                .unwrap_or_else(|| panic!("缺少分段时长前缀：{texts:?}"));
            let min = texts
                .iter()
                .find(|(text, _)| text.starts_with("输入要求"))
                .unwrap_or_else(|| panic!("缺少输入要求前缀：{texts:?}"));
            assert!(
                (duration.1.top() - min.1.top()).abs() < 8.0,
                "常规宽度两个分段下拉应同一行：{duration:?} {min:?}"
            );
            assert!(duration.1.left() < min.1.left(), "分段下拉顺序应为左→右");
        }
        let narrow_width = 300.0;
        let (max_right, texts) = render_video_encoder_extent(narrow_width);
        let offenders: Vec<_> = texts
            .iter()
            .filter(|(_, rect)| rect.right() > narrow_width + 0.75)
            .collect();
        assert!(
            max_right <= narrow_width + 0.75,
            "极窄视口不应因额外留白而溢出：max_right={max_right} width={narrow_width} offenders={offenders:?}"
        );
        assert!(
            texts.iter().any(|(text, _)| text.contains("媒体类型")),
            "窄窗仍应保留核心控件标签"
        );
        let duration = texts
            .iter()
            .find(|(text, _)| text.starts_with("分段时长"))
            .unwrap_or_else(|| panic!("窄窗缺少分段时长前缀：{texts:?}"));
        let min = texts
            .iter()
            .find(|(text, _)| text.starts_with("输入要求"))
            .unwrap_or_else(|| panic!("窄窗缺少输入要求前缀：{texts:?}"));
        assert!(
            min.1.top() > duration.1.top() + 20.0,
            "极窄窗口输入要求应换行且不丢控件顺序：{duration:?} {min:?}"
        );
        assert!(
            (duration.1.left() - min.1.left()).abs() < 1.0,
            "换行后的两个分段下拉应左对齐：{duration:?} {min:?}"
        );
    }

    // ---- 分段编码 & 断点续编页面测试辅助 ----

    const SEGMENT_DURATION_ID: &str = "encoder-segment-minutes";
    const SEGMENT_MIN_ID: &str = "encoder-segment-min-minutes";
    const SEGMENT_DURATION_OPTIONS: [&str; 10] = [
        "关闭",
        "每 1 分钟",
        "每 2 分钟",
        "每 3 分钟",
        "每 5 分钟",
        "每 10 分钟",
        "每 15 分钟",
        "每 20 分钟",
        "每 30 分钟",
        "每 1 小时",
    ];
    const SEGMENT_MIN_OPTIONS: [&str; 6] = [
        "（空）",
        "任何长度都使用",
        "原片 ≥ 10 分钟",
        "原片 ≥ 20 分钟",
        "原片 ≥ 30 分钟",
        "原片 ≥ 1 小时",
    ];

    fn segment_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-video-encoder-segment-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(&root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        state.preset.video_encoder_type = VideoEncoderType::Video;
        state.preset.video_encoder_category = "H.264/AVC".to_owned();
        state.preset.video_encoder_codec = "libx264".to_owned();
        state
    }

    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    out.push((text.galley.text().to_owned(), rect));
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

    fn text_rect(texts: &[(String, egui::Rect)], needle: &str) -> egui::Rect {
        texts
            .iter()
            .find(|(text, _)| text == needle)
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| {
                panic!(
                    "页面缺少文本「{needle}」：{:?}",
                    texts
                        .iter()
                        .map(|(text, _)| text.as_str())
                        .collect::<Vec<_>>()
                )
            })
    }

    struct SegmentHarness {
        ctx: egui::Context,
        cmd_tx: Sender<UiCommand>,
        _cmd_rx: Receiver<UiCommand>,
        screen: egui::Rect,
        time: f64,
    }

    impl SegmentHarness {
        fn new(width: f32, height: f32) -> Self {
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            crate::theme::Theme::dark().apply(&ctx, 1.0);
            let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
            Self {
                ctx,
                cmd_tx,
                _cmd_rx: cmd_rx,
                screen: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height)),
                time: 0.0,
            }
        }

        fn frame(
            &mut self,
            state: &mut AppState,
            events: Vec<egui::Event>,
        ) -> (egui::FullOutput, Vec<crate::layout_probe::ControlRecord>) {
            self.time += 0.1;
            crate::layout_probe::reset();
            let mut output = self.ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(self.screen),
                    time: Some(self.time),
                    events,
                    ..egui::RawInput::default()
                },
                |ui| render(state, ui, &self.cmd_tx),
            );
            output.textures_delta.clear();
            let records = crate::layout_probe::take();
            (output, records)
        }

        fn texts(&mut self, state: &mut AppState) -> Vec<(String, egui::Rect)> {
            let (output, _) = self.frame(state, Vec::new());
            collect_text_rects(&output)
        }
    }

    fn combo_rect(records: &[crate::layout_probe::ControlRecord], id: &str) -> egui::Rect {
        records
            .iter()
            .find(|record| {
                record.kind == crate::layout_probe::KIND_EDITABLE_COMBO && record.label.contains(id)
            })
            .map(|record| record.rect)
            .unwrap_or_else(|| {
                panic!(
                    "缺少分段下拉「{id}」：{:?}",
                    records
                        .iter()
                        .map(|record| &record.label)
                        .collect::<Vec<_>>()
                )
            })
    }

    fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn open_combo(
        harness: &mut SegmentHarness,
        state: &mut AppState,
        id: &str,
        popup_marker: &str,
    ) -> (egui::Rect, Vec<(String, egui::Rect)>) {
        let (_, records) = harness.frame(state, Vec::new());
        let control = combo_rect(&records, id);
        let center = control.center();
        let _ = harness.frame(state, vec![egui::Event::PointerMoved(center)]);
        let _ = harness.frame(state, vec![pointer_button(center, true)]);
        let _ = harness.frame(state, vec![pointer_button(center, false)]);
        let mut last_texts = Vec::new();
        for _ in 0..6 {
            let (output, _) = harness.frame(state, Vec::new());
            last_texts = collect_text_rects(&output);
            if last_texts
                .iter()
                .any(|(text, rect)| text == popup_marker && rect.top() >= control.bottom() - 1.0)
            {
                return (control, last_texts);
            }
        }
        panic!(
            "下拉「{id}」未打开或弹层缺少「{popup_marker}」；控制={control:?} 文本={last_texts:?}"
        );
    }

    fn click_popup_option(
        harness: &mut SegmentHarness,
        state: &mut AppState,
        control: egui::Rect,
        texts: &[(String, egui::Rect)],
        option_text: &str,
    ) {
        let option = texts
            .iter()
            .find(|(text, rect)| text == option_text && rect.top() >= control.bottom() - 1.0)
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| {
                panic!(
                    "下拉弹层缺少选项「{option_text}」：{:?}",
                    texts
                        .iter()
                        .filter(|(_, rect)| rect.top() >= control.bottom() - 1.0)
                        .map(|(text, _)| text.as_str())
                        .collect::<Vec<_>>()
                )
            });
        let pos = option.center();
        let _ = harness.frame(state, vec![egui::Event::PointerMoved(pos)]);
        let _ = harness.frame(state, vec![pointer_button(pos, true)]);
        let _ = harness.frame(state, vec![pointer_button(pos, false)]);
        let _ = harness.frame(state, Vec::new());
        let _ = harness.frame(state, Vec::new());
    }

    fn select_combo_option(
        harness: &mut SegmentHarness,
        state: &mut AppState,
        id: &str,
        popup_marker: &str,
        option_text: &str,
    ) {
        let (control, texts) = open_combo(harness, state, id, popup_marker);
        click_popup_option(harness, state, control, &texts, option_text);
    }

    /// 下拉弹层受共享 `ComboBox` 的 `combo_height` 限制需要滚动；按可见顺序收集全部候选。
    fn popup_options(
        harness: &mut SegmentHarness,
        state: &mut AppState,
        control: egui::Rect,
        opened_texts: Vec<(String, egui::Rect)>,
        expected: &[&str],
    ) -> Vec<String> {
        fn collect(
            texts: &[(String, egui::Rect)],
            control: egui::Rect,
            expected: &[&str],
            collected: &mut Vec<String>,
        ) {
            let mut visible: Vec<(&str, f32)> = texts
                .iter()
                .filter(|(text, rect)| {
                    rect.top() >= control.bottom() - 1.0 && expected.contains(&text.as_str())
                })
                .map(|(text, rect)| (text.as_str(), rect.top()))
                .collect();
            visible.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
            for (label, _) in visible {
                if !collected.iter().any(|existing| existing == label) {
                    collected.push(label.to_owned());
                }
            }
        }
        let mut collected = Vec::new();
        collect(&opened_texts, control, expected, &mut collected);
        let pointer = egui::pos2(control.center().x, control.bottom() + 40.0);
        for _ in 0..10 {
            if collected.len() == expected.len() {
                break;
            }
            let _ = harness.frame(
                state,
                vec![
                    egui::Event::PointerMoved(pointer),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -120.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
            );
            for _ in 0..2 {
                let (output, _) = harness.frame(state, vec![egui::Event::PointerMoved(pointer)]);
                collect(
                    &collect_text_rects(&output),
                    control,
                    expected,
                    &mut collected,
                );
            }
        }
        collected
    }

    #[test]
    fn segment_group_sits_between_specific_options_and_benchmark_with_disabled_defaults() {
        let mut state = segment_state("group-default");
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let _ = harness.frame(&mut state, Vec::new());
        let texts = harness.texts(&mut state);
        let specific = text_rect(&texts, "特定选项");
        let group = text_rect(&texts, "分段编码 & 断点续编");
        let benchmark = texts
            .iter()
            .find(|(text, _)| text.starts_with("基准测试"))
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("缺少基准测试标题：{texts:?}"));
        assert!(
            specific.top() < group.top(),
            "分段分组应在特定选项之后：{specific:?} {group:?}"
        );
        assert!(
            group.top() < benchmark.top(),
            "分段分组应在基准测试之前：{group:?} {benchmark:?}"
        );
        let note = text_rect(&texts, "仅支持标准编码任务 + 恒定帧率，不支持剪辑区间");
        assert!(
            (note.top() - group.top()).abs() < 24.0,
            "说明应与标题同行/紧随：{note:?} {group:?}"
        );
        let duration = texts
            .iter()
            .find(|(text, _)| text.starts_with("分段时长"))
            .unwrap_or_else(|| panic!("缺少分段时长前缀：{texts:?}"));
        let min = texts
            .iter()
            .find(|(text, _)| text.trim() == "输入要求")
            .unwrap_or_else(|| panic!("缺少输入要求前缀：{texts:?}"));
        assert_eq!(duration.0, "分段时长  关闭");
        assert_eq!(min.0, "输入要求  ");
        assert!(duration.1.top() > group.top() && min.1.top() > group.top());
        assert!(
            min.1.left() > duration.1.left(),
            "常规宽度两个下拉应同一行且左→右"
        );
        assert!(
            (duration.1.top() - min.1.top()).abs() < 8.0,
            "常规宽度两个分段下拉应同一行：{duration:?} {min:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|(text, _)| text.contains("任何长度都使用") || text.contains("原片 ≥")),
            "关闭态不应显示输入要求选项值：{texts:?}"
        );
        assert_eq!(state.preset.video_segment_minutes, 0);
        assert_eq!(state.preset.video_segment_min_minutes, 0);
        assert!(!state.preset_modified, "默认渲染不应标记预设已修改");
    }

    #[test]
    fn segment_duration_options_render_in_spec_order() {
        let _probe = crate::layout_probe::enable();
        let mut state = segment_state("option-order");
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let (control, texts) =
            open_combo(&mut harness, &mut state, SEGMENT_DURATION_ID, "每 5 分钟");
        let labels = popup_options(
            &mut harness,
            &mut state,
            control,
            texts,
            &SEGMENT_DURATION_OPTIONS,
        );
        assert_eq!(
            labels,
            SEGMENT_DURATION_OPTIONS.to_vec(),
            "分段时长选项顺序应与规格一致"
        );
    }

    #[test]
    fn segment_min_options_render_in_spec_order() {
        let _probe = crate::layout_probe::enable();
        let mut state = segment_state("min-option-order");
        state.preset.video_segment_minutes = 5;
        assert_eq!(state.preset.video_segment_minutes, 5);
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let (control, texts) =
            open_combo(&mut harness, &mut state, SEGMENT_MIN_ID, "任何长度都使用");
        let labels = popup_options(
            &mut harness,
            &mut state,
            control,
            texts,
            &SEGMENT_MIN_OPTIONS,
        );
        assert_eq!(
            labels,
            SEGMENT_MIN_OPTIONS.to_vec(),
            "输入要求选项顺序应与规格一致"
        );
    }

    #[test]
    fn segment_duration_selection_enables_min_and_writes_back() {
        let _probe = crate::layout_probe::enable();
        let mut state = segment_state("duration-writeback");
        let before = state.preset.clone();
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let _ = harness.frame(&mut state, Vec::new());

        // 重新选择当前项不写回、不标记修改。
        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_DURATION_ID,
            "每 5 分钟",
            "关闭",
        );
        assert_eq!(state.preset, before);
        assert!(!state.preset_modified, "重新选择当前项不应标记预设已修改");

        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_DURATION_ID,
            "每 5 分钟",
            "每 5 分钟",
        );
        let mut expected = before.clone();
        expected.video_segment_minutes = 5;
        expected.video_segment_min_minutes = 0;
        assert_eq!(
            state.preset, expected,
            "选择分段时长只应写回两个分段字段，不改变其它预设字段"
        );
        assert!(state.preset_modified);
        let texts = harness.texts(&mut state);
        assert!(
            texts.iter().any(|(text, _)| text == "分段时长  每 5 分钟"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "输入要求  任何长度都使用"),
            "启用后输入要求应自动切到任何长度：{texts:?}"
        );

        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_MIN_ID,
            "任何长度都使用",
            "原片 ≥ 20 分钟",
        );
        expected.video_segment_min_minutes = 20;
        assert_eq!(state.preset, expected, "选择输入要求只应写回最低分钟");
        assert!(state.preset_modified);
        let texts = harness.texts(&mut state);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "输入要求  原片 ≥ 20 分钟"),
            "{texts:?}"
        );

        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_DURATION_ID,
            "每 5 分钟",
            "关闭",
        );
        assert_eq!(
            state.preset, before,
            "切回关闭应丢弃输入要求并把两个分段字段写回 0"
        );
        assert!(state.preset_modified);
        let texts = harness.texts(&mut state);
        assert!(
            texts.iter().any(|(text, _)| text == "分段时长  关闭"),
            "{texts:?}"
        );
        let min_texts: Vec<&String> = texts
            .iter()
            .filter(|(text, _)| text.contains("输入要求"))
            .map(|(text, _)| text)
            .collect();
        assert_eq!(min_texts.len(), 1, "{texts:?}");
        assert_eq!(
            min_texts[0].trim(),
            "输入要求",
            "关闭态输入要求应显示空白：{texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|(text, _)| text.contains("任何长度都使用") || text.contains("原片 ≥")),
            "关闭后不应保留输入要求值：{texts:?}"
        );
    }

    #[test]
    fn segment_min_is_disabled_while_duration_off_and_resets_on_disable() {
        let _probe = crate::layout_probe::enable();
        let mut state = segment_state("min-disabled");
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let (_, records) = harness.frame(&mut state, Vec::new());
        let min_control = combo_rect(&records, SEGMENT_MIN_ID);
        let center = min_control.center();
        let _ = harness.frame(&mut state, vec![egui::Event::PointerMoved(center)]);
        let _ = harness.frame(&mut state, vec![pointer_button(center, true)]);
        let _ = harness.frame(&mut state, vec![pointer_button(center, false)]);
        for _ in 0..4 {
            let texts = harness.texts(&mut state);
            let popup: Vec<&String> = texts
                .iter()
                .filter(|(text, rect)| {
                    rect.top() >= min_control.bottom() - 1.0
                        && (text == "任何长度都使用"
                            || text == "（空）"
                            || text.starts_with("原片 ≥"))
                })
                .map(|(text, _)| text)
                .collect();
            assert!(
                popup.is_empty(),
                "关闭态输入要求禁用，不应打开弹层：{popup:?}"
            );
        }
        assert!(!state.preset_modified);
        assert_eq!(state.preset.video_segment_minutes, 0);
        assert_eq!(state.preset.video_segment_min_minutes, 0);

        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_DURATION_ID,
            "每 5 分钟",
            "每 5 分钟",
        );
        assert_eq!(state.preset.video_segment_minutes, 5);
        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_MIN_ID,
            "任何长度都使用",
            "原片 ≥ 10 分钟",
        );
        assert_eq!(state.preset.video_segment_min_minutes, 10);
        let texts = harness.texts(&mut state);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "输入要求  原片 ≥ 10 分钟"),
            "{texts:?}"
        );

        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_DURATION_ID,
            "每 5 分钟",
            "关闭",
        );
        assert_eq!(state.preset.video_segment_minutes, 0);
        assert_eq!(state.preset.video_segment_min_minutes, 0);
        let texts = harness.texts(&mut state);
        assert!(
            !texts
                .iter()
                .any(|(text, _)| text.contains("原片 ≥ 10 分钟") || text.contains("任何长度都使用")),
            "{texts:?}"
        );
        let (_, records) = harness.frame(&mut state, Vec::new());
        let min_control = combo_rect(&records, SEGMENT_MIN_ID);
        let center = min_control.center();
        let _ = harness.frame(&mut state, vec![egui::Event::PointerMoved(center)]);
        let _ = harness.frame(&mut state, vec![pointer_button(center, true)]);
        let _ = harness.frame(&mut state, vec![pointer_button(center, false)]);
        for _ in 0..3 {
            let texts = harness.texts(&mut state);
            let popup: Vec<&String> = texts
                .iter()
                .filter(|(text, rect)| {
                    rect.top() >= min_control.bottom() - 1.0
                        && (text == "任何长度都使用"
                            || text == "（空）"
                            || text.starts_with("原片 ≥"))
                })
                .map(|(text, _)| text)
                .collect();
            assert!(popup.is_empty(), "切回关闭后输入要求应再次禁用：{popup:?}");
        }
        assert_eq!(state.preset.video_segment_minutes, 0);
        assert_eq!(state.preset.video_segment_min_minutes, 0);
    }

    #[test]
    fn segment_blank_min_option_saves_zero_like_any_length() {
        let _probe = crate::layout_probe::enable();
        let mut state = segment_state("blank-min");
        state.preset.video_segment_minutes = 5;
        state.preset.video_segment_min_minutes = 0;
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let texts = harness.texts(&mut state);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "输入要求  任何长度都使用"),
            "{texts:?}"
        );
        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_MIN_ID,
            "任何长度都使用",
            "（空）",
        );
        assert_eq!(state.preset.video_segment_minutes, 5);
        assert_eq!(
            state.preset.video_segment_min_minutes, 0,
            "空白项与任何长度都应保存为 0"
        );
        assert!(state.preset_modified, "从任何长度切到空白项应视为修改");
        let texts = harness.texts(&mut state);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "输入要求  任何长度都使用"),
            "显示映射应优先任何长度都使用：{texts:?}"
        );
        assert!(
            !texts.iter().any(|(text, _)| text.trim() == "输入要求"),
            "启用态不应显示空白项：{texts:?}"
        );
    }

    #[test]
    fn segment_preset_load_maps_valid_and_invalid_values() {
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let mut check = |tag: &str,
                         minutes: i32,
                         min_minutes: i32,
                         duration_text: &str,
                         min_text: &str|
         -> (i32, i32) {
            let mut state = segment_state(tag);
            state.preset.video_segment_minutes = minutes;
            state.preset.video_segment_min_minutes = min_minutes;
            let expected_preset = state.preset.clone();
            let _ = harness.frame(&mut state, Vec::new());
            let texts = harness.texts(&mut state);
            assert!(
                texts.iter().any(|(text, _)| text == duration_text),
                "tag={tag} 期望时长显示「{duration_text}」：{texts:?}"
            );
            let min_texts: Vec<&String> = texts
                .iter()
                .filter(|(text, _)| text.contains("输入要求"))
                .map(|(text, _)| text)
                .collect();
            assert_eq!(min_texts.len(), 1, "tag={tag} 输入要求文本数量：{texts:?}");
            assert_eq!(
                min_texts[0].trim(),
                min_text.trim(),
                "tag={tag} 输入要求显示不匹配：{texts:?}"
            );
            if min_text.trim() == "输入要求" {
                assert!(
                    !texts.iter().any(|(text, _)| text.contains("任何长度都使用")
                        || text.contains("原片 ≥")),
                    "tag={tag} 空白项不应显示任何要求值：{texts:?}"
                );
            }
            assert_eq!(
                state.preset, expected_preset,
                "tag={tag} 加载渲染不应改写预设"
            );
            assert!(!state.preset_modified, "tag={tag} 加载渲染不应标记已修改");
            (
                state.preset.video_segment_minutes,
                state.preset.video_segment_min_minutes,
            )
        };
        assert_eq!(
            check("load-off", 0, 0, "分段时长  关闭", "输入要求"),
            (0, 0)
        );
        assert_eq!(
            check("load-off-stale-min", 0, 20, "分段时长  关闭", "输入要求"),
            (0, 20),
            "关闭态加载旧最低分钟不应被自动改写"
        );
        assert_eq!(
            check(
                "load-1",
                1,
                0,
                "分段时长  每 1 分钟",
                "输入要求  任何长度都使用"
            ),
            (1, 0)
        );
        assert_eq!(
            check(
                "load-10-20",
                10,
                20,
                "分段时长  每 10 分钟",
                "输入要求  原片 ≥ 20 分钟"
            ),
            (10, 20)
        );
        assert_eq!(
            check(
                "load-30-30",
                30,
                30,
                "分段时长  每 30 分钟",
                "输入要求  原片 ≥ 30 分钟"
            ),
            (30, 30)
        );
        assert_eq!(
            check(
                "load-60-60",
                60,
                60,
                "分段时长  每 1 小时",
                "输入要求  原片 ≥ 1 小时"
            ),
            (60, 60)
        );
        assert_eq!(
            check("load-invalid-min", 5, 15, "分段时长  每 5 分钟", "输入要求"),
            (5, 15),
            "非法最低分钟应显示空白并保留原值，不自动改为合法值"
        );
        assert_eq!(
            check("load-invalid-duration", 4, 15, "分段时长  关闭", "输入要求"),
            (4, 15),
            "非法分段时长应按关闭显示并保留原值"
        );
    }

    #[test]
    fn segment_invalid_loaded_min_saves_as_zero_when_requirement_changes() {
        let _probe = crate::layout_probe::enable();
        let mut state = segment_state("invalid-min-save");
        state.preset.video_segment_minutes = 5;
        state.preset.video_segment_min_minutes = 15;
        let mut harness = SegmentHarness::new(1400.0, 1800.0);
        let texts = harness.texts(&mut state);
        assert!(
            texts.iter().any(|(text, _)| text.trim() == "输入要求"),
            "非法最低分钟启用态应显示空白：{texts:?}"
        );
        assert_eq!(state.preset.video_segment_min_minutes, 15);
        assert!(!state.preset_modified);
        select_combo_option(
            &mut harness,
            &mut state,
            SEGMENT_MIN_ID,
            "任何长度都使用",
            "任何长度都使用",
        );
        assert_eq!(state.preset.video_segment_minutes, 5);
        assert_eq!(
            state.preset.video_segment_min_minutes, 0,
            "非法最低分钟保存时应按映射写回 0"
        );
        assert!(state.preset_modified);
        let texts = harness.texts(&mut state);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "输入要求  任何长度都使用"),
            "{texts:?}"
        );
    }

    #[test]
    fn segment_row_matches_3fui_columns_and_wraps_in_narrow_windows() {
        let _probe = crate::layout_probe::enable();
        let reserve =
            crate::theme::Theme::dark().scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
        for width in [944.0_f32, 734.0] {
            let mut state = segment_state(&format!("row-{width}"));
            let mut harness = SegmentHarness::new(width, 1800.0);
            let _ = harness.frame(&mut state, Vec::new());
            let (_, records) = harness.frame(&mut state, Vec::new());
            let duration = combo_rect(&records, SEGMENT_DURATION_ID);
            let min = combo_rect(&records, SEGMENT_MIN_ID);
            for (name, rect) in [("分段时长", duration), ("输入要求", min)] {
                assert!(
                    (rect.width() - 220.0).abs() < 2.5,
                    "{name} 宽应为 220，实际 {}",
                    rect.width()
                );
                assert!(
                    (rect.height() - 32.0).abs() < 1.0,
                    "{name} 高应为 32，实际 {}",
                    rect.height()
                );
                assert!(
                    rect.right() <= width - reserve + 0.75,
                    "{name} 右缘 {} 不应越过滚动槽总宽 {reserve}（宽 {width}）",
                    rect.right()
                );
            }
            assert!(duration.left() < min.left(), "列顺序应为左→右");
            assert!(
                (duration.top() - min.top()).abs() < 1.0,
                "常规宽度应同一行：{duration:?} {min:?}"
            );
            assert!(
                ((min.left() - duration.right()) - 10.0).abs() < 1.5,
                "两个下拉间距应为 10，实际 {}",
                min.left() - duration.right()
            );
        }

        let width = 300.0_f32;
        let mut state = segment_state("row-narrow");
        let mut harness = SegmentHarness::new(width, 1800.0);
        let _ = harness.frame(&mut state, Vec::new());
        let (_, records) = harness.frame(&mut state, Vec::new());
        let duration = combo_rect(&records, SEGMENT_DURATION_ID);
        let min = combo_rect(&records, SEGMENT_MIN_ID);
        assert!(
            (duration.width() - 220.0).abs() < 2.5,
            "窄窗分段时长仍应 220"
        );
        assert!((min.width() - 220.0).abs() < 2.5, "窄窗输入要求仍应 220");
        assert!(
            (duration.left() - min.left()).abs() < 1.0,
            "换行后的两个分段下拉应左对齐：{duration:?} {min:?}"
        );
        assert!(
            min.top() > duration.bottom() + 1.0,
            "窄窗应换行且不重叠：{duration:?} {min:?}"
        );
        for (name, rect) in [("分段时长", duration), ("输入要求", min)] {
            assert!(
                rect.left() >= -0.75 && rect.right() <= width + 0.75,
                "{name} 不应溢出窄视口：{rect:?}"
            );
        }
    }

    #[test]
    fn segment_option_mapping_and_linkage_helpers() {
        for (index, minutes) in [0, 1, 2, 3, 5, 10, 15, 20, 30, 60].into_iter().enumerate() {
            assert_eq!(duration_index(minutes), index);
            assert_eq!(duration_value(index), minutes);
        }
        for invalid in [-1, 4, 7, 16, 61, i32::MIN, i32::MAX] {
            assert_eq!(
                duration_index(invalid),
                0,
                "非法分段时长 {invalid} 应按关闭显示"
            );
        }
        assert_eq!(duration_value(10), 0);
        assert_eq!(duration_value(usize::MAX), 0);

        assert_eq!(min_value(0), 0);
        assert_eq!(min_value(1), 0);
        assert_eq!(min_value(2), 10);
        assert_eq!(min_value(3), 20);
        assert_eq!(min_value(4), 30);
        assert_eq!(min_value(5), 60);
        assert_eq!(min_value(6), 0);
        assert_eq!(min_value(usize::MAX), 0);

        assert_eq!(min_index(0, 0), 0);
        assert_eq!(min_index(20, 0), 0);
        assert_eq!(min_index(15, 0), 0);
        assert_eq!(min_index(0, 5), 1);
        assert_eq!(min_index(10, 5), 2);
        assert_eq!(min_index(20, 5), 3);
        assert_eq!(min_index(30, 5), 4);
        assert_eq!(min_index(60, 5), 5);
        assert_eq!(min_index(15, 5), 0);
        assert_eq!(min_index(-10, 5), 0);
        assert_eq!(min_index(50, 60), 0);

        let mut min = 0;
        handle_duration_changed(0, 4, &mut min);
        assert_eq!(min, 1, "从关闭打开时空白输入要求应自动切到任何长度");
        let mut min = 3;
        handle_duration_changed(0, 4, &mut min);
        assert_eq!(min, 3, "从关闭打开时已有的输入要求不应被覆盖");
        let mut min = 3;
        handle_duration_changed(4, 5, &mut min);
        assert_eq!(min, 3, "启用态改时长不应改变输入要求");
        let mut min = 4;
        handle_duration_changed(4, 0, &mut min);
        assert_eq!(min, 0, "切回关闭应重置输入要求为空白");
        let mut min = 2;
        handle_duration_changed(0, 0, &mut min);
        assert_eq!(min, 0);

        let mut min = 2;
        handle_min_changed(4, 3, &mut min);
        assert_eq!(min, 3);
        let mut min = 3;
        handle_min_changed(0, 2, &mut min);
        assert_eq!(min, 0, "关闭态输入要求不能离开空白");
    }
}
