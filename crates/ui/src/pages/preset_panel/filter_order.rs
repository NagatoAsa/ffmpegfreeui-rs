//! 滤镜排序：内置/自定义滤镜三列表格、删除（内置项删除时重置对应参数页字段）。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::enums::{FilterIdentifier, FilterStreamType};
use ffmpegfreeui_rs_core::preset::{FilterOrderItem, PresetV6, SubtitleColor, SubtitleFormat};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;

const HINT: &str =
    "滤镜排序和自定义   添加后双击内容来编辑；如果要一行里写多个滤镜，使用英文逗号隔开即可";

/// 表格内双击后进入编辑态的行。
#[derive(Clone, Default)]
struct EditState {
    instance_id: Option<String>,
}

fn edit_state_id() -> egui::Id {
    egui::Id::unique("filter-order-edit-state")
}

fn selection_id() -> egui::Id {
    egui::Id::unique("filter-order-selected")
}

fn edit_text_id(instance_id: &str) -> egui::Id {
    egui::Id::unique(("filter-order-edit-text", instance_id))
}

/// 标识符列显示文本：3FUI `显示名称`，空则回退枚举名。
fn item_label(item: &FilterOrderItem) -> &str {
    if item.display_name.is_empty() {
        item.filter_identifier.as_3fui_name()
    } else {
        &item.display_name
    }
}

/// 3FUI `可直接编辑滤镜内容`：自定义且允许在排序页直接编辑。
fn is_directly_editable(item: &FilterOrderItem) -> bool {
    item.is_custom && item.allow_edit
}

/// 删除选中项；内置项按 3FUI `重置滤镜对应预设字段` 重置对应参数页。
///
/// 返回被删除项（便于测试/调用方恢复选中）。
fn delete_selected(preset: &mut PresetV6, selected: Option<usize>) -> Option<FilterOrderItem> {
    let index = selected.filter(|index| *index < preset.filter_order.len())?;
    let item = preset.filter_order.remove(index);
    if !is_directly_editable(&item) {
        reset_filter_fields(preset, item.filter_identifier);
    }
    Some(item)
}

/// 3FUI `重置滤镜对应预设字段`：删除内置滤镜时把对应参数页恢复初始值。
fn reset_filter_fields(preset: &mut PresetV6, identifier: FilterIdentifier) {
    match identifier {
        FilterIdentifier::Crop => {
            preset.video_resolution_crop_params.clear();
        }
        FilterIdentifier::Scale => {
            preset.video_resolution.clear();
            preset.video_resolution_auto_width.clear();
            preset.video_resolution_auto_height.clear();
            preset.video_resolution_auto_scale_filter.clear();
            preset.video_resolution_auto_scale_algorithm.clear();
        }
        FilterIdentifier::FrameDrop => {
            preset.video_mpdecimate_max.clear();
            preset.video_mpdecimate_keep.clear();
            preset.video_mpdecimate_hi.clear();
            preset.video_mpdecimate_lo.clear();
            preset.video_mpdecimate_frac.clear();
        }
        FilterIdentifier::FrameInterp => {
            preset.video_interp_target_fps.clear();
            preset.video_interp_mode.clear();
            preset.video_interp_me_mode.clear();
            preset.video_interp_me_algorithm.clear();
            preset.video_interp_mc_mode.clear();
            preset.video_interp_variable_block = false;
            preset.video_interp_block_size.clear();
            preset.video_interp_search_range.clear();
            preset.video_interp_scene_change_strength.clear();
        }
        FilterIdentifier::NvFruc => {
            preset.video_nv_fruc_target_fps.clear();
            preset.video_nv_fruc_quality_speed.clear();
            preset.video_nv_fruc_grid_size.clear();
        }
        FilterIdentifier::MotionBlur => {
            preset.video_tmix_frames.clear();
            preset.video_tmix_weights.clear();
            preset.video_tmix_scale.clear();
            preset.video_tmix_planes.clear();
        }
        FilterIdentifier::SuperResolution => {
            preset.video_sr_direct_panel = ffmpegfreeui_rs_core::preset::SrPanel::default();
            preset.video_sr_strategy_group.clear();
        }
        FilterIdentifier::Denoise => {
            preset.video_denoise_method = ffmpegfreeui_rs_core::preset::DenoiseMethod::NotSelected;
            preset.video_denoise_param1 = "0".to_owned();
            preset.video_denoise_param2 = "0".to_owned();
            preset.video_denoise_param3 = "0".to_owned();
            preset.video_denoise_param4 = "0".to_owned();
        }
        FilterIdentifier::Sharpen => {
            preset.video_sharpen_method = ffmpegfreeui_rs_core::preset::SharpenMethod::NotSelected;
            preset.video_sharpen_param1 = "0".to_owned();
            preset.video_sharpen_param2 = "0".to_owned();
            preset.video_sharpen_param3 = "0".to_owned();
        }
        FilterIdentifier::FilmGrain => {
            preset.video_film_grain_method =
                ffmpegfreeui_rs_core::preset::FilmGrainMethod::NotSelected;
            preset.video_film_grain_param1 = "0".to_owned();
            preset.video_film_grain_param2 = "0".to_owned();
            preset.video_film_grain_param3 = "0".to_owned();
            preset.video_film_grain_param4 = "0".to_owned();
        }
        FilterIdentifier::Deband => {
            preset.video_deband_method = ffmpegfreeui_rs_core::preset::DebandMethod::NotSelected;
            preset.video_deband_param1 = "0".to_owned();
            preset.video_deband_param2 = "0".to_owned();
            preset.video_deband_param3 = "0".to_owned();
            preset.video_deband_param4 = "0".to_owned();
        }
        FilterIdentifier::Scan => {
            preset.video_scan_method = ffmpegfreeui_rs_core::preset::ScanMethod::NotSelected;
        }
        FilterIdentifier::Flip => {
            preset.video_flip_rotation = ffmpegfreeui_rs_core::preset::FlipRotation::NotSelected;
            preset.video_flip_mirror = ffmpegfreeui_rs_core::preset::FlipMirror::NotSelected;
        }
        FilterIdentifier::SubtitleBurn => {
            preset.subtitle_burn_filter =
                ffmpegfreeui_rs_core::preset::SubtitleBurnFilter::NotSelected;
            preset.subtitle_source = ffmpegfreeui_rs_core::preset::SubtitleSource::NotSelected;
            preset.subtitle_format_priority = vec![SubtitleFormat::NotSelected; 3];
            preset.subtitle_external_file_name.clear();
            preset.subtitle_external_folder.clear();
            preset.subtitle_embedded_stream.clear();
            preset.subtitle_style_name.clear();
            preset.subtitle_style_size = 0.0;
            preset.subtitle_style_bold = false;
            preset.subtitle_style_italic = false;
            preset.subtitle_style_underline = false;
            preset.subtitle_style_strikeout = false;
            preset.subtitle_border_style =
                ffmpegfreeui_rs_core::preset::SubtitleBorderStyle::NotSelected;
            preset.subtitle_outline_width.clear();
            preset.subtitle_shadow_distance.clear();
            preset.subtitle_primary_color = SubtitleColor::default();
            preset.subtitle_secondary_color = SubtitleColor::default();
            preset.subtitle_outline_color = SubtitleColor::default();
            preset.subtitle_background_color = SubtitleColor::default();
            preset.subtitle_fonts_dir.clear();
            preset.subtitle_alignment =
                ffmpegfreeui_rs_core::preset::SubtitleAlignment::NotSelected;
            preset.subtitle_margin_vertical.clear();
            preset.subtitle_margin_left.clear();
            preset.subtitle_margin_right.clear();
            preset.subtitle_spacing.clear();
            preset.subtitle_line_spacing.clear();
            preset.subtitle_extra_style.clear();
            preset.subtitle_custom_filter.clear();
        }
        FilterIdentifier::PixelFormatPreconvert => {
            preset.color_pixel_format_preconvert.clear();
        }
        FilterIdentifier::ColorConvert => {
            preset.color_filter_choice.clear();
            preset.color_matrix.clear();
            preset.color_primaries.clear();
            preset.color_transfer.clear();
            preset.color_range.clear();
            preset.color_tonemap_algorithm.clear();
            preset.color_process_mode.clear();
        }
        FilterIdentifier::ColorAdjust => {
            preset.color_adjust_brightness_enabled = false;
            preset.color_adjust_contrast_enabled = false;
            preset.color_adjust_saturation_enabled = false;
            preset.color_adjust_gamma_enabled = false;
            preset.color_brightness = "0".to_owned();
            preset.color_contrast = "1".to_owned();
            preset.color_saturation = "1".to_owned();
            preset.color_gamma = "1".to_owned();
        }
        FilterIdentifier::AudioLoudnorm => {
            preset.loudnorm_target_enabled = false;
            preset.loudnorm_range_enabled = false;
            preset.loudnorm_peak_enabled = false;
            preset.loudnorm_target = "-24".to_owned();
            preset.loudnorm_range = "1".to_owned();
            preset.loudnorm_peak = "-1".to_owned();
        }
        FilterIdentifier::AudioFormatConvert => {
            preset.audio_channels.clear();
        }
        FilterIdentifier::AudioResample => {
            preset.audio_sample_rate.clear();
        }
        FilterIdentifier::Unset
        | FilterIdentifier::CustomVideoFilter
        | FilterIdentifier::CustomAudioFilter
        | FilterIdentifier::Unknown(_) => {}
    }
}

/// 滤镜排序页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-filter-order", |ui| {
        widgets::param_page_title(ui, "滤镜排序", HINT);

        let mut selected: Option<usize> = ui
            .ctx()
            .data_mut(|data| *data.get_temp_mut_or_default::<Option<usize>>(selection_id()));
        if selected.is_some_and(|index| index >= state.preset.filter_order.len()) {
            selected = None;
        }

        widgets::param_flat_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if widgets::primary_button(ui, "添加自定义视频滤镜").clicked() {
                    add_custom_filter(&mut state.preset, FilterStreamType::Video);
                    state.preset_modified = true;
                }
                if widgets::secondary_button(ui, "添加自定义音频滤镜").clicked() {
                    add_custom_filter(&mut state.preset, FilterStreamType::Audio);
                    state.preset_modified = true;
                }
                let has_selection = selected.is_some();
                ui.add_enabled_ui(has_selection, |ui| {
                    if widgets::danger_button(ui, "删除滤镜").clicked()
                        && delete_selected(&mut state.preset, selected).is_some()
                    {
                        state.preset_modified = true;
                        selected = None;
                    }
                    if ui.button("上移").clicked() {
                        if let Some(index) = selected.filter(|index| *index > 0) {
                            state.preset.filter_order.swap(index - 1, index);
                            selected = Some(index - 1);
                            state.preset_modified = true;
                        }
                    }
                    if ui.button("下移").clicked() {
                        if let Some(index) =
                            selected.filter(|index| *index + 1 < state.preset.filter_order.len())
                        {
                            state.preset.filter_order.swap(index, index + 1);
                            selected = Some(index + 1);
                            state.preset_modified = true;
                        }
                    }
                });
            });
        });
        ui.add_space(10.0);

        // 本地副本：表格内编辑需要 &mut，渲染结束后写回预设。
        let mut items: Vec<FilterOrderItem> = state.preset.filter_order.clone();
        let mut edit: EditState = ui.ctx().data_mut(|data| {
            data.get_temp_mut_or_default::<EditState>(edit_state_id())
                .clone()
        });
        let mut changed = false;
        let mut outcome = widgets::TableOutcome::default();
        widgets::param_flat_card(ui, |ui| {
            let total_rows = items.len();
            if total_rows == 0 {
                return;
            }
            let columns = [
                widgets::TableColumn::remainder("标识符"),
                widgets::TableColumn::fixed("流类型", 90.0),
                widgets::TableColumn::remainder("滤镜内容"),
            ];
            let table_height = ((total_rows as f32 + 1.0) * 46.0).clamp(120.0, 420.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), table_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    outcome = widgets::dyn_table(
                        ui,
                        "filter-order-table",
                        &columns,
                        total_rows,
                        40.0,
                        selected,
                        |index, row| {
                            let Some(item) = items.get_mut(index) else {
                                return;
                            };
                            row.col(|ui| {
                                let color = if is_directly_editable(item) {
                                    theme.warning
                                } else {
                                    theme.text_secondary
                                };
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(item_label(item))
                                            .size(theme.font_body)
                                            .color(color),
                                    )
                                    .truncate(),
                                );
                            });
                            row.col(|ui| {
                                ui.label(
                                    egui::RichText::new(item.target_stream_type.as_3fui_name())
                                        .size(theme.font_small)
                                        .color(theme.text_secondary),
                                );
                            });
                            row.col(|ui| {
                                if is_directly_editable(item) {
                                    let editing = edit.instance_id.as_deref()
                                        == Some(item.instance_id.as_str());
                                    if editing {
                                        let response = ui.add_sized(
                                            egui::vec2(ui.available_width(), 28.0),
                                            egui::TextEdit::singleline(
                                                &mut item.custom_filter_content,
                                            )
                                            .id(edit_text_id(&item.instance_id))
                                            .margin(egui::Margin::symmetric(6, 2)),
                                        );
                                        if response.changed() {
                                            changed = true;
                                        }
                                        if response.lost_focus()
                                            || ui.input(|input| input.key_pressed(egui::Key::Enter))
                                        {
                                            edit.instance_id = None;
                                        }
                                    } else {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&item.custom_filter_content)
                                                    .size(theme.font_small)
                                                    .color(theme.text_secondary),
                                            )
                                            .truncate(),
                                        );
                                    }
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&item.custom_filter_content)
                                                .size(theme.font_small)
                                                .color(theme.text_secondary),
                                        )
                                        .truncate(),
                                    );
                                }
                            });
                        },
                    );
                },
            );
        });
        state.preset.filter_order = items;
        if changed {
            state.preset_modified = true;
        }
        if let Some(index) = outcome.clicked.or(outcome.double_clicked) {
            selected = Some(index);
        }
        if let Some(index) = outcome.double_clicked {
            if let Some(item) = state.preset.filter_order.get(index) {
                if is_directly_editable(item) {
                    edit.instance_id = Some(item.instance_id.clone());
                    let text_id = edit_text_id(&item.instance_id);
                    ui.ctx().memory_mut(|memory| memory.request_focus(text_id));
                }
            }
        }
        ui.ctx().data_mut(|data| {
            data.insert_temp(selection_id(), selected);
            data.insert_temp(edit_state_id(), edit.clone());
        });
    });
}

/// 添加一个自定义滤镜项（3FUI `添加自定义滤镜`）。
fn add_custom_filter(preset: &mut PresetV6, stream: FilterStreamType) {
    let (label, identifier) = match stream {
        FilterStreamType::Audio => ("自定义音频滤镜", FilterIdentifier::CustomAudioFilter),
        _ => ("自定义视频滤镜", FilterIdentifier::CustomVideoFilter),
    };
    preset.filter_order.push(FilterOrderItem {
        instance_id: ffmpegfreeui_rs_core::preset::new_instance_id(),
        display_name: label.to_owned(),
        is_custom: true,
        allow_edit: true,
        filter_identifier: identifier,
        target_stream_type: stream,
        custom_filter_content: String::new(),
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;
    use ffmpegfreeui_rs_core::preset::{
        DenoiseMethod, FilterIdentifier, FilterStreamType, FlipMirror, ScanMethod,
    };

    fn builtin(identifier: FilterIdentifier, stream: FilterStreamType) -> FilterOrderItem {
        FilterOrderItem {
            filter_identifier: identifier,
            target_stream_type: stream,
            display_name: identifier.as_3fui_name().to_owned(),
            ..FilterOrderItem::default()
        }
    }

    #[test]
    fn item_label_falls_back_to_identifier() {
        let mut item = builtin(FilterIdentifier::Denoise, FilterStreamType::Video);
        assert_eq!(item_label(&item), "降噪");
        item.display_name.clear();
        assert_eq!(item_label(&item), "降噪");
        item.display_name = "自定义视频滤镜".to_owned();
        assert_eq!(item_label(&item), "自定义视频滤镜");
    }

    #[test]
    fn custom_filter_allows_direct_edit_only_when_flag_set() {
        let mut item = builtin(FilterIdentifier::CustomVideoFilter, FilterStreamType::Video);
        item.is_custom = true;
        item.allow_edit = true;
        assert!(is_directly_editable(&item));
        item.allow_edit = false;
        assert!(!is_directly_editable(&item));
    }

    #[test]
    fn delete_builtin_resets_denoise_page_like_3fui() {
        // 3FUI `预设滤镜排序_v6.vb:292-297`：方式=未选择，参数 1-4 重置为 "0"。
        let mut preset = PresetV6::default();
        preset.video_denoise_method = DenoiseMethod::Nlmeans;
        preset.video_denoise_param1 = "4".to_owned();
        preset.filter_order = vec![
            builtin(FilterIdentifier::Denoise, FilterStreamType::Video),
            builtin(FilterIdentifier::Scan, FilterStreamType::Video),
        ];
        let removed = delete_selected(&mut preset, Some(0)).expect("删除内置降噪");
        assert_eq!(removed.filter_identifier, FilterIdentifier::Denoise);
        assert_eq!(preset.filter_order.len(), 1);
        assert_eq!(preset.video_denoise_method, DenoiseMethod::NotSelected);
        assert_eq!(preset.video_denoise_param1, "0");
        assert_eq!(preset.video_denoise_param4, "0");
        // 扫描方式未被误清。
        assert_eq!(preset.video_scan_method, ScanMethod::NotSelected);
    }

    #[test]
    fn delete_builtin_resets_scan_and_flip() {
        let mut preset = PresetV6::default();
        preset.video_scan_method = ScanMethod::PalStandardDeinterlace;
        preset.video_flip_mirror = FlipMirror::Vertical;
        preset.filter_order = vec![
            builtin(FilterIdentifier::Scan, FilterStreamType::Video),
            builtin(FilterIdentifier::Flip, FilterStreamType::Video),
        ];
        delete_selected(&mut preset, Some(0));
        assert_eq!(preset.video_scan_method, ScanMethod::NotSelected);
        assert_eq!(preset.video_flip_mirror, FlipMirror::Vertical);
        delete_selected(&mut preset, Some(0));
        assert_eq!(preset.video_flip_mirror, FlipMirror::NotSelected);
    }

    #[test]
    fn deleting_builtin_prevents_normalize_from_readding_it() {
        // 3FUI 删除内置项即重置对应参数页，之后同步不会再生成该项。
        let mut preset = PresetV6::default();
        preset.video_denoise_method = DenoiseMethod::Hqdn3d;
        ffmpegfreeui_rs_core::preset::normalize::normalize(&mut preset);
        assert!(preset
            .filter_order
            .iter()
            .any(|item| item.filter_identifier == FilterIdentifier::Denoise));
        let index = preset
            .filter_order
            .iter()
            .position(|item| item.filter_identifier == FilterIdentifier::Denoise)
            .expect("降噪项");
        delete_selected(&mut preset, Some(index));
        ffmpegfreeui_rs_core::preset::normalize::normalize(&mut preset);
        assert!(!preset
            .filter_order
            .iter()
            .any(|item| item.filter_identifier == FilterIdentifier::Denoise));
    }

    #[test]
    fn delete_custom_filter_keeps_parameter_pages() {
        let mut preset = PresetV6::default();
        preset.video_denoise_method = DenoiseMethod::Nlmeans;
        let mut item = builtin(FilterIdentifier::CustomVideoFilter, FilterStreamType::Video);
        item.is_custom = true;
        item.allow_edit = true;
        item.custom_filter_content = "scale=1280:-2".to_owned();
        preset.filter_order = vec![
            builtin(FilterIdentifier::Denoise, FilterStreamType::Video),
            item,
        ];
        delete_selected(&mut preset, Some(1));
        assert_eq!(preset.filter_order.len(), 1);
        assert_eq!(preset.video_denoise_method, DenoiseMethod::Nlmeans);
    }

    #[test]
    fn delete_selected_out_of_range_is_noop() {
        let mut preset = PresetV6::default();
        preset.filter_order = vec![builtin(FilterIdentifier::Denoise, FilterStreamType::Video)];
        assert!(delete_selected(&mut preset, None).is_none());
        assert!(delete_selected(&mut preset, Some(3)).is_none());
        assert_eq!(preset.filter_order.len(), 1);
    }

    #[test]
    fn add_custom_filter_matches_3fui_fields() {
        let mut preset = PresetV6::default();
        add_custom_filter(&mut preset, FilterStreamType::Video);
        add_custom_filter(&mut preset, FilterStreamType::Audio);
        assert_eq!(preset.filter_order.len(), 2);
        let video = &preset.filter_order[0];
        assert_eq!(video.display_name, "自定义视频滤镜");
        assert_eq!(video.filter_identifier, FilterIdentifier::CustomVideoFilter);
        assert!(video.is_custom && video.allow_edit);
        assert_eq!(video.target_stream_type, FilterStreamType::Video);
        let audio = &preset.filter_order[1];
        assert_eq!(audio.display_name, "自定义音频滤镜");
        assert_eq!(audio.filter_identifier, FilterIdentifier::CustomAudioFilter);
        assert_eq!(audio.target_stream_type, FilterStreamType::Audio);
    }
}
