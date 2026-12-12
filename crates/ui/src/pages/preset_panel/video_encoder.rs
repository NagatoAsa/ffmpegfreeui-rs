//! 视频参数 | 编码器：媒体类型 → 编码标准 → 编码器三级联动 + 通用设置/特定选项/
//! 基准测试三组（C14），以及编码器基准测试卡片（C01）与 GPU/线程说明（C12/C13）。

use std::path::PathBuf;
use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::command::generate_benchmark_stage;
use ffmpegfreeui_rs_core::encoder::{
    find_video_encoder, video_categories_of, video_encoders_in_category, EncoderKind,
    ResolvedVideoEncoder, VideoEncoderData,
};
use ffmpegfreeui_rs_core::preset::VideoEncoderType;
use ffmpegfreeui_rs_platform::gpu::GpuVendor;

use crate::benchmark::{
    format_bytes, format_bytes_resource, format_frame_details, format_percent_resource,
    ConfigDisplay, RESOLUTIONS,
};
use crate::events::{ErrorDialog, UiCommand};
use crate::pages::preset_panel::video_encoder_available;
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;
use crate::widgets::RowLabel;

/// CPU 名称展示色（上游 MediumPurple 语义）。
const COLOR_CPU_NAME: egui::Color32 = egui::Color32::from_rgb(147, 112, 219);
/// NVIDIA 展示色（YellowGreen 语义）。
const COLOR_NVIDIA: egui::Color32 = egui::Color32::from_rgb(154, 205, 50);
/// AMD 展示色（IndianRed 语义）。
const COLOR_AMD: egui::Color32 = egui::Color32::from_rgb(205, 92, 92);
/// Intel 展示色（CornflowerBlue 语义）。
const COLOR_INTEL: egui::Color32 = egui::Color32::from_rgb(100, 149, 237);

/// 视频编码器类型对应的数据库大类。
fn kind_of(encoder_type: VideoEncoderType) -> Option<EncoderKind> {
    match encoder_type {
        VideoEncoderType::Video => Some(EncoderKind::Video),
        VideoEncoderType::Image => Some(EncoderKind::Image),
        VideoEncoderType::NotSelected | VideoEncoderType::Unknown(_) => None,
    }
}

/// 视频编码器页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;

    // 基准测试后台状态：异步配置加载（一次性）+ 每帧事件轮询 + 失败对话框。
    state.benchmark.ensure_config_loaded();
    state.benchmark.poll();
    if state.benchmark.is_running() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
    }
    if let Some(message) = state.benchmark.take_pending_dialog() {
        state.error_dialog = Some(ErrorDialog::new("基准测试失败", message));
    }

    widgets::page_scroll(ui, "param-video-encoder", |ui| {
        // ---- 页头：标题 + 说明 + 编码器前缀图例 ----
        let title = widgets::param_group_title(ui, "视频参数 | 编码器");
        title.on_hover_text(
            "所谓「GPU 加速」实际是换用对应硬件编码器，并不是同一种编码器的加速模式；\
             每个编码器的速度、画质、体积与可用参数都不同，是否可用以本机 ffmpeg 为准。",
        );
        widgets::wrapped_label(
            ui,
            "选择视频/图片编码器及其预设、配置文件、场景优化等参数；本机 ffmpeg 不支持的编码器会置灰提示。",
            theme.text_secondary,
            theme.font_small,
        );
        render_encoder_legend(ui, &theme);

        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "编码器选择");

            // ---- 媒体类型 ----
            widgets::labeled_row(
                ui,
                RowLabel::new("媒体类型").tooltip("视频：常规编码；图片：单帧图片编码器"),
                |ui| {
                    // B-27 / 6.6.8 C14：媒体类型首项为空（3FUI 下拉不显示「未选择」）。
                    let options = [
                        (VideoEncoderType::NotSelected, ""),
                        (VideoEncoderType::Video, "视频"),
                        (VideoEncoderType::Image, "图片"),
                    ];
                    let response = widgets::combo_enum_field(
                        ui,
                        "encoder-type",
                        &mut state.preset.video_encoder_type,
                        &options,
                        220.0,
                        Some("视频：常规编码；图片：单帧图片编码器"),
                    );
                    if response.changed() {
                        state.preset_modified = true;
                        reset_category_and_codec(state);
                    }
                },
            );

            // ---- 编码标准（编码器分类） ----
            let categories: Vec<String> = match kind_of(state.preset.video_encoder_type) {
                Some(kind) => video_categories_of(kind)
                    .into_iter()
                    .map(|category| category.name.clone())
                    .collect(),
                None => Vec::new(),
            };
            widgets::labeled_row(
                ui,
                RowLabel::new("编码标准").tooltip("按编码器系列分组（如 H.264 / AV1 / ProRes）"),
                |ui| {
                    if categories.is_empty() {
                        ui.label(
                            egui::RichText::new("请先选择媒体类型")
                                .size(theme.font_body)
                                .color(theme.text_secondary),
                        );
                        return;
                    }
                    let items: Vec<&str> = categories.iter().map(String::as_str).collect();
                    let mut selected = state.preset.video_encoder_category.clone();
                    if !categories.contains(&selected) {
                        selected = categories[0].clone();
                        state.preset.video_encoder_category = selected.clone();
                    }
                    let response = widgets::combo_field(
                        ui,
                        "encoder-category",
                        &mut selected,
                        &items,
                        260.0,
                        Some("选择编码器分类"),
                    );
                    if response.changed() {
                        state.preset.video_encoder_category = selected;
                        state.preset_modified = true;
                        reset_codec(state);
                    }
                },
            );

            // ---- 具体编码器 ----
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
            widgets::labeled_row(
                ui,
                RowLabel::new("编码器")
                    .param("-c:v")
                    .tooltip(&selected_tooltip),
                |ui| {
                    if encoder_names.is_empty() {
                        ui.label(
                            egui::RichText::new("当前编码标准没有可用编码器")
                                .size(theme.font_body)
                                .color(theme.text_secondary),
                        );
                        return;
                    }
                    let mut selected = state.preset.video_encoder_codec.clone();
                    if !encoder_names.contains(&selected) {
                        selected = encoder_names[0].clone();
                        state.preset.video_encoder_codec = selected.clone();
                        state.preset_modified = true;
                    }
                    let mut changed = false;
                    ui.push_id("encoder-codec", |ui| {
                        ui.scope(|ui| {
                            ui.spacing_mut().interact_size.y = theme.control_height;
                            egui::ComboBox::from_id_salt("codec")
                                .width(300.0)
                                .selected_text(if selected.is_empty() {
                                    "（空）".to_owned()
                                } else {
                                    selected.clone()
                                })
                                .show_ui(ui, |ui| {
                                    widgets::apply_popup_item_visuals(
                                        ui,
                                        &crate::theme::current(ui.ctx()),
                                    );
                                    ui.set_min_width(300.0);
                                    for name in &encoder_names {
                                        let (command, sentinel) = encoder_of(name);
                                        let available =
                                            video_encoder_available(state, &command, sentinel);
                                        let tooltip = encoder_item_tooltip(name);
                                        ui.add_enabled_ui(available, |ui| {
                                            let label = if available {
                                                name.clone()
                                            } else {
                                                format!("{name}（本机 ffmpeg 不支持）")
                                            };
                                            if ui
                                                .selectable_value(
                                                    &mut selected,
                                                    name.clone(),
                                                    label,
                                                )
                                                .on_hover_text(tooltip)
                                                .changed()
                                            {
                                                changed = true;
                                            }
                                        });
                                    }
                                });
                        });
                    });
                    if changed {
                        state.preset.video_encoder_codec = selected;
                        state.preset_modified = true;
                    }
                },
            );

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
        ui.add_space(10.0);

        // 解析当前编码器数据（内置数据库）。
        let encoder_data: Option<&'static VideoEncoderData> =
            match find_video_encoder(&state.preset.video_encoder_codec) {
                ResolvedVideoEncoder::Builtin(data) => Some(data),
                ResolvedVideoEncoder::Custom(_) => None,
            };

        // ---- 图片质量（仅图片编码器，先于通用设置）+ 通用设置（C14） ----
        widgets::param_flat_card(ui, |ui| {
            // C17：编码器类型 = 图片且数据库图片质量参数名非空时才显示本面板。
            if state.preset.video_encoder_type == VideoEncoderType::Image {
                if let Some(data) = encoder_data {
                    if let Some(picture_quality) = &data.picture_quality {
                        if !picture_quality.arg.trim().is_empty() {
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
                                        220.0,
                                    );
                                    // B-28 / C17：输入框右侧常驻说明「参数名：值范围说明」。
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
                    }
                }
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
        ui.add_space(10.0);

        // ---- 特定选项（C14/C12）：GPU 编号 + 编码线程数 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "特定选项");
            widgets::labeled_row(
                ui,
                RowLabel::new("GPU 编号（NVIDIA）").param("-gpu").tooltip(
                    "NVIDIA GPU 索引；与任务管理器/NVIDIA 工具显示的编号可能不同。\
                         仅适用于「CPU 解码 + NVENC 编码」的组合；全 NVIDIA CUDA 链路不需要该参数，\
                         硬件在解码页指定。",
                ),
                |ui| {
                    widgets::text_field(
                        ui,
                        "encoder-gpu",
                        &mut state.preset.video_encoder_gpu,
                        "留空 = 默认 GPU",
                        160.0,
                    );
                },
            );
            widgets::labeled_row(
                ui,
                RowLabel::new("编码线程数").param("-threads").tooltip(
                    "CPU 编码线程数；不保证生效：编码器有自己的线程策略，\
                         多数硬件编码器会忽略该参数。",
                ),
                |ui| {
                    widgets::text_field(
                        ui,
                        "encoder-threads",
                        &mut state.preset.video_encoder_threads,
                        "留空 = ffmpeg 默认",
                        160.0,
                    );
                },
            );
        });
        ui.add_space(10.0);

        // ---- 基准测试（C01/C03/C04/C06） ----
        render_benchmark_card(state, ui);
    });

    render_benchmark_confirm(state, ui);
}

/// 编码器前缀图例（lib=CPU、nvenc=NVIDIA、qsv=Intel、amf=AMD）。
fn render_encoder_legend(ui: &mut egui::Ui, theme: &Theme) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new("编码器前缀：")
                .size(theme.font_small)
                .color(theme.text_secondary),
        );
        for (prefix, vendor, color) in [
            ("lib=", "CPU", theme.text_secondary),
            ("nvenc=", "NVIDIA", COLOR_NVIDIA),
            ("qsv=", "Intel", COLOR_INTEL),
            ("amf=", "AMD", COLOR_AMD),
        ] {
            ui.label(
                egui::RichText::new(format!("{prefix}{vendor}"))
                    .size(theme.font_small)
                    .monospace()
                    .color(color),
            );
            ui.add_space(6.0);
        }
    });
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

/// 基准测试卡片（C01；控件顺序：当前配置 → 测试分辨率 → 开始/停止 → 运行状态 → 结果）。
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
        widgets::param_group_title(ui, "基准测试");
        widgets::wrapped_label(
            ui,
            "使用 testsrc2 合成画面并应用当前全部视频编码参数运行 10 秒；输出直接丢弃，不会写入文件。\
             首个进度到达后开始计时。",
            theme.text_secondary,
            theme.font_small,
        );
        ui.add_space(4.0);

        // 当前配置显示（CPU → 内存 → 各 GPU；异步加载，失败保持“无”）。
        render_current_config(ui, &theme, config.as_ref());
        ui.add_space(2.0);

        // 测试分辨率。
        widgets::labeled_row(
            ui,
            RowLabel::new("测试分辨率").tooltip("合成源 testsrc2 的尺寸；默认 1080P"),
            |ui| {
                let labels: Vec<&str> = RESOLUTIONS.iter().map(|item| item.label).collect();
                let mut selected = resolution.label.to_owned();
                let response = widgets::combo_field(
                    ui,
                    "benchmark-resolution",
                    &mut selected,
                    &labels,
                    160.0,
                    None,
                );
                if response.changed() {
                    if let Some(index) = RESOLUTIONS.iter().position(|item| item.label == selected)
                    {
                        state.benchmark.set_resolution_index(index);
                    }
                }
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(format!("{}×{}", resolution.width, resolution.height))
                        .size(theme.font_small)
                        .monospace()
                        .color(theme.text_weak),
                );
            },
        );

        // 开始 / 停止 + 运行状态。
        ui.horizontal(|ui| {
            let can_start = block_reason.is_none() && !running && !confirm_pending;
            let start = ui.add_enabled(can_start, egui::Button::new("开始测试"));
            let start = match &block_reason {
                Some(reason) if !running => start.on_disabled_hover_text(reason),
                _ => start,
            };
            if start.clicked() {
                state.benchmark.request_start();
            }
            let stop = ui.add_enabled(running, egui::Button::new("停止"));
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
        if let Some(reason) = &block_reason {
            if !running {
                widgets::wrapped_label(
                    ui,
                    format!("无法开始：{reason}"),
                    theme.text_weak,
                    theme.font_small,
                );
            }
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
            parts.push((cpu.clone(), COLOR_CPU_NAME));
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
        GpuVendor::Nvidia => COLOR_NVIDIA,
        GpuVendor::Amd => COLOR_AMD,
        GpuVendor::Intel => COLOR_INTEL,
        GpuVendor::Other => theme.text,
    }
}

/// 开始测试的禁用原因（None = 可以开始）。
fn benchmark_start_block(state: &AppState) -> Option<String> {
    if state.ffmpeg_paths.is_none() {
        return Some(
            "尚未检测到可用的 ffmpeg：请等待能力探测完成，或在「设置 → 功能设定」指定 ffmpeg 路径。"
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
            if ui.button("开始测试").clicked() {
                action = Some(true);
            }
            if ui.button("取消").clicked() {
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
fn start_benchmark(state: &mut AppState) {
    let Some(paths) = state.ffmpeg_paths.as_ref() else {
        state.benchmark.cancel_confirm();
        return;
    };
    let program: PathBuf = paths.ffmpeg.clone();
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
            egui::RichText::new("提示：先在「编码器选择」中选择媒体类型与编码标准。")
                .size(theme.font_small)
                .color(theme.text_weak),
        );
    }
}

/// 渲染 `-preset` / `-profile` / `-tune` 一类下拉（含「空」选项）。
///
/// B-29：3FUI 的「通用设置」三行常驻（`清空编码器参数` 把 `PrefixText` 固定为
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
    widgets::labeled_row(
        ui,
        RowLabel::new(label)
            .param(param)
            .tooltip(&params.range_help),
        |ui| {
            let mut selected = value.clone();
            let response = widgets::combo_field(
                ui,
                ("encoder-param", label),
                &mut selected,
                &items,
                240.0,
                Some(&params.range_help),
            );
            if response.changed() {
                *value = selected;
                *modified = true;
            }
        },
    );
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
    fn video_encoder_page_renders_three_groups_and_benchmark_card() {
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
            "基准测试",
            "当前配置：无",
            "测试分辨率",
            "开始测试",
            "停止",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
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
        // B-28 / C17：图片质量输入框右侧常驻「参数名：值范围说明」；水印为数据库默认值。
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
        // B-29：PNG 没有预设/配置文件/场景优化候选时，3FUI 仍保留三行空下拉，
        // 行标签前缀固定 -preset/-profile/-tune；不再整行隐藏。
        let texts = render_image_encoder_texts();
        for label in ["编码预设", "配置文件", "场景优化"] {
            assert!(
                texts.iter().any(|text| text == label),
                "通用设置应保留「{label}」行：{texts:#?}"
            );
        }
        for param in ["-preset", "-profile", "-tune"] {
            assert!(
                texts.iter().any(|text| text == param),
                "行标签应显示前缀「{param}」：{texts:#?}"
            );
        }
    }

    #[test]
    fn media_type_first_option_is_blank() {
        // B-27 / C14：媒体类型首项为空，不再显示「未选择」。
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
}
