//! 视频参数 | 编码器：类型 → 分类 → 具体编码器三级联动 + 编码器高级参数与文档提示。

use std::sync::mpsc::Sender;

use eframe::egui;

use freefui_core::encoder::{
    find_video_encoder, video_categories_of, video_encoders_in_category, EncoderKind,
    ResolvedVideoEncoder, VideoEncoderData,
};
use freefui_core::preset::VideoEncoderType;

use crate::events::UiCommand;
use crate::pages::preset_panel::video_encoder_available;
use crate::state::AppState;
use crate::widgets;
use crate::widgets::RowLabel;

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
    widgets::page_scroll(ui, "param-video-encoder", |ui| {
        widgets::param_page_title(
            ui,
            "视频参数 | 编码器",
            "选择视频/图片编码器及其预设、配置文件、场景优化等高级参数；本机 ffmpeg 不支持的编码器会置灰提示。",
        );

        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "编码器选择");

            // ---- 类型 ----
            widgets::labeled_row(
                ui,
                RowLabel::new("编码器类型")
                    .param("-c:v")
                    .tooltip("视频编码或图片编码"),
                |ui| {
                    let options = [
                        (VideoEncoderType::NotSelected, "未选择"),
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

            // ---- 分类 ----
            let categories: Vec<String> = match kind_of(state.preset.video_encoder_type) {
                Some(kind) => video_categories_of(kind)
                    .into_iter()
                    .map(|category| category.name.clone())
                    .collect(),
                None => Vec::new(),
            };
            widgets::labeled_row(
                ui,
                RowLabel::new("编码器分类").tooltip("按编码器系列分组（如 H.264 / AV1 / ProRes）"),
                |ui| {
                    if categories.is_empty() {
                        ui.label(
                            egui::RichText::new("请先选择编码器类型")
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
            widgets::labeled_row(ui, RowLabel::new("具体编码器").param("-c:v"), |ui| {
                if encoder_names.is_empty() {
                    ui.label(
                        egui::RichText::new("当前分类没有可用编码器")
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
                // (命令行名, 是否 3FUI 哨兵项：复制流/禁用视频)。
                let encoder_of = |name: &str| match find_video_encoder(name) {
                    ResolvedVideoEncoder::Builtin(data) => {
                        (data.command_name.clone(), data.is_copy || data.is_disabled)
                    }
                    ResolvedVideoEncoder::Custom(data) => (data.command_name.clone(), false),
                };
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
                                    ui.add_enabled_ui(available, |ui| {
                                        let label = if available {
                                            name.clone()
                                        } else {
                                            format!("{name}（本机 ffmpeg 不支持）")
                                        };
                                        if ui
                                            .selectable_value(&mut selected, name.clone(), label)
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
            });

            // 可用性提示
            if !state.preset.video_encoder_codec.is_empty() {
                let (command_name, sentinel) =
                    match find_video_encoder(&state.preset.video_encoder_codec) {
                        ResolvedVideoEncoder::Builtin(data) => {
                            (data.command_name.clone(), data.is_copy || data.is_disabled)
                        }
                        ResolvedVideoEncoder::Custom(data) => (data.command_name.clone(), false),
                    };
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

        if let Some(data) = encoder_data {
            widgets::param_flat_card(ui, |ui| {
                widgets::param_group_title(ui, "编码器高级参数");
                // 图片质量
                if let Some(picture_quality) = &data.picture_quality {
                    widgets::labeled_row(
                        ui,
                        RowLabel::new("图片编码器质量值")
                            .param(&picture_quality.arg)
                            .tooltip(&picture_quality.range_help),
                        |ui| {
                            widgets::text_field(
                                ui,
                                "picture-quality",
                                &mut state.preset.video_encoder_image_quality,
                                &picture_quality.default,
                                220.0,
                            );
                        },
                    );
                }
                // 预设 / 配置文件 / 场景优化
                let mut modified = false;
                render_param_combo(
                    ui,
                    "编码预设",
                    &data.preset,
                    &mut state.preset.video_encoder_preset,
                    &mut modified,
                );
                render_param_combo(
                    ui,
                    "配置文件",
                    &data.profile,
                    &mut state.preset.video_encoder_profile,
                    &mut modified,
                );
                render_param_combo(
                    ui,
                    "场景优化",
                    &data.tune,
                    &mut state.preset.video_encoder_tune,
                    &mut modified,
                );
                if modified {
                    state.preset_modified = true;
                }
                widgets::labeled_row(ui, RowLabel::new("GPU 编号").param("-gpu"), |ui| {
                    widgets::text_field(
                        ui,
                        "encoder-gpu",
                        &mut state.preset.video_encoder_gpu,
                        "留空 = 默认 GPU",
                        160.0,
                    );
                });
                widgets::labeled_row(
                    ui,
                    RowLabel::new("编码线程数").param("-threads"),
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

            widgets::param_flat_card(ui, |ui| {
                widgets::param_group_title(ui, "编码器说明");
                ui.label(
                    egui::RichText::new(&data.description)
                        .size(theme.font_body)
                        .color(theme.text),
                );
                ui.add_space(4.0);
                for (label, note) in [
                    ("命令行编码器名", data.command_name.clone()),
                    ("视觉体积均衡点", data.doc.balance_note.clone()),
                    ("无损模式", data.doc.lossless_note.clone()),
                ] {
                    if note.trim().is_empty() {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{label}："))
                                .size(theme.font_small)
                                .color(theme.text_secondary),
                        );
                        widgets::wrapped_label(ui, note, theme.text, theme.font_small);
                    });
                }
                if !data.special.is_empty() {
                    widgets::param_group_title(ui, "特殊参数");
                    for param in &data.special {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(&param.name)
                                    .size(theme.font_small)
                                    .monospace()
                                    .color(theme.accent),
                            );
                            widgets::wrapped_label(
                                ui,
                                param.description.clone(),
                                theme.text_secondary,
                                theme.font_small,
                            );
                        });
                    }
                }
                if !data.required.is_empty() {
                    widgets::param_group_title(ui, "必要参数");
                    for param in &data.required {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(&param.name)
                                    .size(theme.font_small)
                                    .monospace()
                                    .color(theme.warning),
                            );
                            widgets::wrapped_label(
                                ui,
                                param.description.clone(),
                                theme.text_secondary,
                                theme.font_small,
                            );
                        });
                    }
                }
            });
        } else {
            widgets::param_flat_card(ui, |ui| {
                widgets::param_group_title(ui, "自定义编码器");
                widgets::wrapped_label(
                    ui,
                    "该编码器不在内置数据库中（或尚未选择）。自定义编码器请在「软件设置 → 高级」中维护；\
                     命令行名将直接作为 -c:v 使用。",
                    theme.text_secondary,
                    theme.font_body,
                );
                copy_line_hint(ui, state);
            });
        }
    });
}

fn copy_line_hint(ui: &mut egui::Ui, state: &AppState) {
    let theme = state.theme;
    if state.preset.video_encoder_codec.is_empty() {
        ui.label(
            egui::RichText::new("提示：先在「编码器选择」中选择类型与分类。")
                .size(theme.font_small)
                .color(theme.text_weak),
        );
    }
}

/// 渲染 `-preset` / `-profile` / `-tune` 一类下拉（含「空」选项）。
fn render_param_combo(
    ui: &mut egui::Ui,
    label: &str,
    params: &freefui_core::encoder::ParamList,
    value: &mut String,
    modified: &mut bool,
) {
    if params.arg.is_empty() || params.values.is_empty() {
        // 该编码器没有此类参数：不渲染空行，减少噪音。
        return;
    }
    let mut items: Vec<&str> = vec![""];
    items.extend(params.values.iter().map(String::as_str));
    widgets::labeled_row(
        ui,
        RowLabel::new(label)
            .param(&params.arg)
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
