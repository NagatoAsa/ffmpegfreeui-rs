//! 预设规范化：复刻 3FUI v6 的 `初始化空集合`。
//!
//! 3FUI 在**每次读取与保存前**都调用 `初始化空集合`，因此 round-trip 不是恒等变换。
//! Rust 侧顺序与 VB 一致：
//!
//! 1. 补 null 集合/对象 —— Rust 的 [`PresetV6`] 用具体类型表达这些字段，`null` 已在
//!    反序列化边界归一为空值（`deserialize_null_default`），此处补的是派生数据
//!    （排序项缺失的实例 ID），保证与 3FUI 读完 `初始化空集合` 后的状态一致；
//! 2. 迁移旧自定义滤镜字段：`自定义参数_视频滤镜`/`自定义参数_音频滤镜` 非空时
//!    追加为自定义排序项（同标识符 + 同内容去重），然后清空原字段；
//! 3. 同步内置滤镜排序数据：按各参数是否启用增删/刷新内置排序项；新增项按
//!    [`BUILTIN_FILTER_DEFAULT_ORDER`] 插入；保留用户已有排序位置；重写显示名/
//!    目标流类型/缓存内容；
//! 4. 视频项稳定排序排在音频项前。
//!
//! 内置排序项的 `自定义滤镜内容` 是派生缓存（3FUI `同步内置滤镜排序数据` 的
//! `获取滤镜片段`）：本模块直接调用 `command::filters` 的真实构造器生成，命令生成时仍按
//! `滤镜标识符` 重新构造，两者逐字符一致。

use super::{
    DebandMethod, DenoiseMethod, FilmGrainMethod, FilterIdentifier, FilterOrderItem,
    FilterStreamType, FlipMirror, FlipRotation, PresetV6, QualityControlMode, ScanMethod,
    SharpenMethod, SrPanel, new_instance_id,
};

/// 内置滤镜默认优先级（数值越小越靠前；视频 0..310，音频 1000..）。
///
/// 与 3FUI `内置滤镜默认顺序` 逐项一致；未登记的内置滤镜按 [`i32::MAX`] 处理。
pub const BUILTIN_FILTER_DEFAULT_ORDER: &[(FilterIdentifier, i32)] = &[
    (FilterIdentifier::PixelFormatPreconvert, 0),
    (FilterIdentifier::Crop, 100),
    (FilterIdentifier::Scale, 110),
    (FilterIdentifier::FrameDrop, 120),
    (FilterIdentifier::FrameInterp, 130),
    (FilterIdentifier::NvFruc, 132),
    (FilterIdentifier::MotionBlur, 140),
    (FilterIdentifier::SuperResolution, 150),
    (FilterIdentifier::Denoise, 160),
    (FilterIdentifier::Sharpen, 170),
    (FilterIdentifier::FilmGrain, 180),
    (FilterIdentifier::Deband, 190),
    (FilterIdentifier::Scan, 200),
    (FilterIdentifier::Flip, 210),
    (FilterIdentifier::SubtitleBurn, 220),
    (FilterIdentifier::ColorConvert, 300),
    (FilterIdentifier::ColorAdjust, 310),
    (FilterIdentifier::AudioLoudnorm, 1000),
    (FilterIdentifier::AudioFormatConvert, 1010),
    (FilterIdentifier::AudioResample, 1020),
];

/// 规范化预设（对应 3FUI `初始化空集合`）：读取/保存/命令生成前都必须调用。
pub fn normalize(preset: &mut PresetV6) {
    fill_derived_defaults(preset);
    migrate_legacy_custom_filters(preset);
    sync_builtin_filter_order(preset);
}

/// 步骤 1：补 null 集合/对象后应有的派生数据。
///
/// `null` 集合/对象/字符串在反序列化时已归一为空值（见 `PresetV6` 的
/// `deserialize_null_default`）；这里只为排序项补上 3FUI 的随机实例 ID 形态。
fn fill_derived_defaults(preset: &mut PresetV6) {
    for item in &mut preset.filter_order {
        if item.instance_id.trim().is_empty() {
            item.instance_id = new_instance_id();
        }
    }
}

/// 步骤 2：旧自定义滤镜字段迁移到排序系统（同标识符 + 同内容去重），并清空旧字段。
pub fn migrate_legacy_custom_filters(preset: &mut PresetV6) {
    let mut order: Vec<FilterOrderItem> = std::mem::take(&mut preset.filter_order);

    let video_content = preset.custom_video_filters.trim().to_owned();
    if !video_content.is_empty() {
        let exists = order.iter().any(|item| {
            item.filter_identifier == FilterIdentifier::CustomVideoFilter
                && item.custom_filter_content == video_content
        });
        if !exists {
            order.push(FilterOrderItem {
                display_name: "自定义视频滤镜".to_owned(),
                is_custom: true,
                allow_edit: false,
                filter_identifier: FilterIdentifier::CustomVideoFilter,
                target_stream_type: FilterStreamType::Video,
                custom_filter_content: video_content.clone(),
                ..FilterOrderItem::default()
            });
        }
        preset.custom_video_filters.clear();
    }

    let audio_content = preset.custom_audio_filters.trim().to_owned();
    if !audio_content.is_empty() {
        let exists = order.iter().any(|item| {
            item.filter_identifier == FilterIdentifier::CustomAudioFilter
                && item.custom_filter_content == audio_content
        });
        if !exists {
            order.push(FilterOrderItem {
                display_name: "自定义音频滤镜".to_owned(),
                is_custom: true,
                allow_edit: false,
                filter_identifier: FilterIdentifier::CustomAudioFilter,
                target_stream_type: FilterStreamType::Audio,
                custom_filter_content: audio_content.clone(),
                ..FilterOrderItem::default()
            });
        }
        preset.custom_audio_filters.clear();
    }

    preset.filter_order = order;
}

/// 步骤 3：按各参数字段是否启用增删/刷新内置滤镜排序项（复刻 `同步内置滤镜排序数据`）。
pub fn sync_builtin_filter_order(preset: &mut PresetV6) {
    let mut order: Vec<FilterOrderItem> = std::mem::take(&mut preset.filter_order);

    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::Crop,
        !preset.video_resolution_crop_params.trim().is_empty(),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::Scale,
        !preset.video_resolution.trim().is_empty()
            || !preset.video_resolution_auto_width.trim().is_empty()
            || !preset.video_resolution_auto_height.trim().is_empty(),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::FrameDrop,
        mpdecimate_configured(preset),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::FrameInterp,
        !preset.video_interp_target_fps.trim().is_empty(),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::NvFruc,
        !preset.video_nv_fruc_target_fps.trim().is_empty(),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::MotionBlur,
        !preset.video_tmix_frames.trim().is_empty(),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::SuperResolution,
        sr_panel_configured(&preset.video_sr_direct_panel)
            || !preset.video_sr_strategy_group.is_empty(),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::Denoise,
        preset.video_denoise_method != DenoiseMethod::NotSelected,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::Sharpen,
        preset.video_sharpen_method != SharpenMethod::NotSelected,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::FilmGrain,
        preset.video_film_grain_method != FilmGrainMethod::NotSelected,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::Deband,
        preset.video_deband_method != DebandMethod::NotSelected,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::Scan,
        preset.video_scan_method != ScanMethod::NotSelected,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::Flip,
        preset.video_flip_rotation != FlipRotation::NotSelected
            || preset.video_flip_mirror != FlipMirror::NotSelected,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::SubtitleBurn,
        subtitle_burn_configured(preset),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::PixelFormatPreconvert,
        !preset.color_pixel_format_preconvert.trim().is_empty(),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::ColorConvert,
        color_convert_configured(preset),
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::ColorAdjust,
        preset.color_adjust_brightness_enabled
            || preset.color_adjust_contrast_enabled
            || preset.color_adjust_saturation_enabled
            || preset.color_adjust_gamma_enabled,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::AudioLoudnorm,
        preset.loudnorm_target_enabled
            || preset.loudnorm_range_enabled
            || preset.loudnorm_peak_enabled,
    );
    update_builtin(
        &mut order,
        preset,
        FilterIdentifier::AudioFormatConvert,
        !preset.audio_channels.trim().is_empty(),
    );
    // 3FUI 中音频重采样项永远被移除（采样率由编码参数处理，不生成滤镜）
    update_builtin(&mut order, preset, FilterIdentifier::AudioResample, false);

    preset.filter_order = order;
    sort_filter_stream_types(&mut preset.filter_order);
}

/// 步骤 4：视频项稳定排序排在音频项前（`OrderBy(权重)` 是稳定排序）。
pub fn sort_filter_stream_types(order: &mut [FilterOrderItem]) {
    order.sort_by_key(|item| match item.target_stream_type {
        FilterStreamType::Audio => 1,
        _ => 0,
    });
}

/// 更新单个内置滤镜排序项（复刻 `更新内置滤镜排序项` + `获取内置滤镜插入位置`）。
fn update_builtin(
    order: &mut Vec<FilterOrderItem>,
    preset: &PresetV6,
    identifier: FilterIdentifier,
    enabled: bool,
) {
    let existing = order
        .iter()
        .position(|item| !item.is_custom && item.filter_identifier == identifier);

    if !enabled {
        if let Some(index) = existing {
            order.remove(index);
        }
        return;
    }

    let index = match existing {
        Some(index) => index,
        None => {
            let position = insertion_position(order, identifier, identifier.stream_type());
            order.insert(
                position,
                FilterOrderItem {
                    filter_identifier: identifier,
                    ..FilterOrderItem::default()
                },
            );
            position
        }
    };

    let item = &mut order[index];
    item.filter_identifier = identifier;
    item.target_stream_type = identifier.stream_type();
    item.display_name = identifier.display_name().to_owned();
    // 3FUI `预设滤镜排序_v6.vb:117-123`：缓存内容 = `获取滤镜片段`（真实构造器，占位符输入）。
    item.custom_filter_content = crate::command::filters::build_builtin_filter(
        preset,
        identifier,
        crate::command::filters::INPUT_PLACEHOLDER,
        crate::command::filters::OUTPUT_PLACEHOLDER,
        true,
    )
    .unwrap_or_default();
    item.is_custom = false;
    item.allow_edit = false;
}

/// 计算内置滤镜插入位置：跳过其他流类型的项，插入到第一个默认优先级更靠后的
/// 同类型内置项之前；否则插到最后一个同类型项之后。
fn insertion_position(
    order: &[FilterOrderItem],
    identifier: FilterIdentifier,
    target: FilterStreamType,
) -> usize {
    let new_priority = default_priority(identifier);
    let mut last_same_type_index: Option<usize> = None;
    for (index, current) in order.iter().enumerate() {
        if current.target_stream_type != target {
            continue;
        }
        last_same_type_index = Some(index);
        if current.is_custom {
            continue;
        }
        if default_priority(current.filter_identifier) > new_priority {
            return index;
        }
    }
    match last_same_type_index {
        Some(index) => index + 1,
        None => order.len(),
    }
}

/// 查询内置滤镜默认优先级；未登记返回 [`i32::MAX`]（与 3FUI 一致）。
fn default_priority(identifier: FilterIdentifier) -> i32 {
    BUILTIN_FILTER_DEFAULT_ORDER
        .iter()
        .find(|(known, _)| *known == identifier)
        .map(|(_, priority)| *priority)
        .unwrap_or(i32::MAX)
}

/// `抽帧参数已设置`：5 个 mpdecimate 参数任一非空。
fn mpdecimate_configured(preset: &PresetV6) -> bool {
    [
        &preset.video_mpdecimate_max,
        &preset.video_mpdecimate_keep,
        &preset.video_mpdecimate_hi,
        &preset.video_mpdecimate_lo,
        &preset.video_mpdecimate_frac,
    ]
    .iter()
    .any(|value| !value.trim().is_empty())
}

/// `超分单片有设置`：单片 6 个字段任一非空。
fn sr_panel_configured(panel: &SrPanel) -> bool {
    [
        &panel.target_width,
        &panel.target_height,
        &panel.upscale_algorithm,
        &panel.downscale_algorithm,
        &panel.antiringing_strength,
        &panel.shader_path,
    ]
    .iter()
    .any(|value| !value.trim().is_empty())
}

/// `烧字幕滤镜已设置`（3FUI `烧字幕滤镜已设置`）：用真实烧字幕构造器（预览占位符输入）
/// 判断构造结果是否非空。外部字幕来源即使文件名/目录为空也视为已配置（3FUI
/// `预设区段_画面效果字幕_v6.vb:149-152,173-175`：占位符输入直接返回预览字符）。
fn subtitle_burn_configured(preset: &PresetV6) -> bool {
    crate::command::filters::build_builtin_filter(
        preset,
        FilterIdentifier::SubtitleBurn,
        crate::command::filters::INPUT_PLACEHOLDER,
        crate::command::filters::OUTPUT_PLACEHOLDER,
        true,
    )
    .is_some()
}

/// `色彩转换滤镜已设置`（3FUI `色彩转换滤镜已设置`）：真实构造器结果非空。
fn color_convert_configured(preset: &PresetV6) -> bool {
    crate::command::filters::build_builtin_filter(
        preset,
        FilterIdentifier::ColorConvert,
        crate::command::filters::INPUT_PLACEHOLDER,
        crate::command::filters::OUTPUT_PLACEHOLDER,
        true,
    )
    .is_some()
}

/// 3FUI 的 `标准化视频全局质量控制方式`：数值 3 归一 VBR、其他未知值归一未选择。
#[allow(dead_code)]
fn normalized_quality_control_mode(preset: &PresetV6) -> QualityControlMode {
    preset.video_quality_control_mode.normalized()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use super::*;
    use crate::preset::{SubtitleBurnFilter, SubtitleSource};

    fn video_item(identifier: FilterIdentifier) -> FilterOrderItem {
        FilterOrderItem {
            filter_identifier: identifier,
            target_stream_type: identifier.stream_type(),
            display_name: identifier.display_name().to_owned(),
            ..FilterOrderItem::default()
        }
    }

    fn identifiers(preset: &PresetV6) -> Vec<FilterIdentifier> {
        preset
            .filter_order
            .iter()
            .map(|item| item.filter_identifier)
            .collect()
    }

    #[test]
    fn normalize_migrates_legacy_custom_filters() {
        let mut preset = PresetV6::default();
        preset.custom_video_filters = "  hqdn3d=4:3:6:4.5  ".to_owned();
        preset.custom_audio_filters = "loudnorm=I=-16".to_owned();

        normalize(&mut preset);
        assert!(preset.custom_video_filters.is_empty());
        assert!(preset.custom_audio_filters.is_empty());
        assert_eq!(preset.filter_order.len(), 2);
        let video = preset
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::CustomVideoFilter)
            .expect("视频自定义滤镜项");
        assert_eq!(video.custom_filter_content, "hqdn3d=4:3:6:4.5");
        assert!(video.is_custom);
        assert_eq!(video.display_name, "自定义视频滤镜");
        assert_eq!(video.target_stream_type, FilterStreamType::Video);
        assert_eq!(video.custom_filter_content, "hqdn3d=4:3:6:4.5");
        let audio = preset
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::CustomAudioFilter)
            .expect("音频自定义滤镜项");
        assert_eq!(audio.custom_filter_content, "loudnorm=I=-16");
        assert_eq!(audio.target_stream_type, FilterStreamType::Audio);

        // 已存在同标识符 + 同内容时不重复追加
        preset.custom_video_filters = "hqdn3d=4:3:6:4.5".to_owned();
        normalize(&mut preset);
        assert_eq!(
            preset
                .filter_order
                .iter()
                .filter(|item| item.filter_identifier == FilterIdentifier::CustomVideoFilter)
                .count(),
            1
        );
        assert!(preset.custom_video_filters.is_empty());
    }

    #[test]
    fn normalize_syncs_builtin_filter_order() {
        let mut preset = PresetV6::default();
        preset.video_resolution = "1920:1080".to_owned();
        preset.video_mpdecimate_max = "8".to_owned();

        normalize(&mut preset);
        assert_eq!(
            identifiers(&preset),
            vec![FilterIdentifier::Scale, FilterIdentifier::FrameDrop]
        );
        let scale = &preset.filter_order[0];
        assert_eq!(scale.display_name, "缩放");
        assert_eq!(scale.target_stream_type, FilterStreamType::Video);
        assert!(!scale.is_custom);
        assert!(scale.custom_filter_content.contains("1920:1080"));

        // 用户拖动顺序保留：已存在项不被重排（即使与默认优先级不同）
        preset.filter_order = vec![
            video_item(FilterIdentifier::FrameDrop),
            video_item(FilterIdentifier::Scale),
        ];
        normalize(&mut preset);
        assert_eq!(
            identifiers(&preset),
            vec![FilterIdentifier::FrameDrop, FilterIdentifier::Scale]
        );

        // 禁用后移除；刷新显示名（用户改坏后恢复）
        preset.video_resolution.clear();
        preset.filter_order[1].display_name = "被改坏的名称".to_owned();
        normalize(&mut preset);
        assert_eq!(identifiers(&preset), vec![FilterIdentifier::FrameDrop]);
        assert_eq!(preset.filter_order[0].display_name, "抽帧");

        // 重新启用按默认优先级插入（缩放 110 在 抽帧 120 之前）
        preset.video_resolution = "1280:720".to_owned();
        normalize(&mut preset);
        assert_eq!(
            identifiers(&preset),
            vec![FilterIdentifier::Scale, FilterIdentifier::FrameDrop]
        );

        // 音频重采样永远移除
        preset
            .filter_order
            .push(video_item(FilterIdentifier::AudioResample));
        preset.audio_sample_rate = "48000".to_owned();
        normalize(&mut preset);
        assert!(
            !preset
                .filter_order
                .iter()
                .any(|item| item.filter_identifier == FilterIdentifier::AudioResample)
        );

        // 降噪等枚举开关启用后出现，预览片段非空
        preset.video_denoise_method = DenoiseMethod::Hqdn3d;
        preset.video_denoise_param1 = "4".to_owned();
        normalize(&mut preset);
        let denoise = preset
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::Denoise)
            .expect("降噪排序项");
        assert!(denoise.custom_filter_content.starts_with("hqdn3d="));
    }

    #[test]
    fn normalize_puts_video_before_audio() {
        let mut preset = PresetV6::default();
        preset.video_resolution = "1920:1080".to_owned();
        preset.loudnorm_target_enabled = true;
        preset.loudnorm_target = "-24".to_owned();
        preset.audio_channels = "stereo".to_owned();
        // 故意把音频项放在视频项之前
        preset.filter_order = vec![
            video_item(FilterIdentifier::AudioLoudnorm),
            video_item(FilterIdentifier::AudioFormatConvert),
            video_item(FilterIdentifier::Scale),
        ];
        normalize(&mut preset);
        let ids = identifiers(&preset);
        assert_eq!(
            ids,
            vec![
                FilterIdentifier::Scale,
                FilterIdentifier::AudioLoudnorm,
                FilterIdentifier::AudioFormatConvert
            ]
        );
        // 同类项之间保持稳定相对顺序
        assert_eq!(
            preset.filter_order[1].custom_filter_content,
            "loudnorm=I=-24"
        );
        assert_eq!(
            preset.filter_order[2].custom_filter_content,
            "aformat=channel_layouts=stereo"
        );
    }

    #[test]
    fn normalize_is_idempotent_and_fills_instance_ids() {
        let mut preset = PresetV6::default();
        preset.video_resolution_auto_width = "1920".to_owned();
        preset.color_adjust_brightness_enabled = true;
        preset.color_brightness = "0.1".to_owned();
        preset.filter_order = vec![FilterOrderItem {
            instance_id: String::new(),
            filter_identifier: FilterIdentifier::Scale,
            target_stream_type: FilterStreamType::Video,
            ..FilterOrderItem::default()
        }];
        normalize(&mut preset);
        assert!(
            preset
                .filter_order
                .iter()
                .all(|item| item.instance_id.len() == 32)
        );
        let once = preset.clone();
        normalize(&mut preset);
        assert_eq!(preset, once, "normalize 应保持幂等");

        // 未知内置标识符（3FUI 未来版本）原样保留，不清除
        preset
            .filter_order
            .push(video_item(FilterIdentifier::Unknown(77)));
        normalize(&mut preset);
        assert!(
            preset
                .filter_order
                .iter()
                .any(|item| item.filter_identifier == FilterIdentifier::Unknown(77))
        );
    }

    #[test]
    fn builtin_filter_default_order_matches_3fui() {
        assert_eq!(BUILTIN_FILTER_DEFAULT_ORDER.len(), 20);
        let expected = [
            (FilterIdentifier::PixelFormatPreconvert, 0),
            (FilterIdentifier::Crop, 100),
            (FilterIdentifier::Scale, 110),
            (FilterIdentifier::FrameDrop, 120),
            (FilterIdentifier::FrameInterp, 130),
            (FilterIdentifier::NvFruc, 132),
            (FilterIdentifier::MotionBlur, 140),
            (FilterIdentifier::SuperResolution, 150),
            (FilterIdentifier::Denoise, 160),
            (FilterIdentifier::Sharpen, 170),
            (FilterIdentifier::FilmGrain, 180),
            (FilterIdentifier::Deband, 190),
            (FilterIdentifier::Scan, 200),
            (FilterIdentifier::Flip, 210),
            (FilterIdentifier::SubtitleBurn, 220),
            (FilterIdentifier::ColorConvert, 300),
            (FilterIdentifier::ColorAdjust, 310),
            (FilterIdentifier::AudioLoudnorm, 1000),
            (FilterIdentifier::AudioFormatConvert, 1010),
            (FilterIdentifier::AudioResample, 1020),
        ];
        assert_eq!(BUILTIN_FILTER_DEFAULT_ORDER, &expected);
    }

    #[test]
    fn color_convert_and_subtitle_enabled_rules() {
        let mut preset = PresetV6::default();
        preset.color_process_mode = "仅写入元数据".to_owned();
        preset.color_primaries = "bt2020".to_owned();
        normalize(&mut preset);
        assert!(
            !preset
                .filter_order
                .iter()
                .any(|item| item.filter_identifier == FilterIdentifier::ColorConvert)
        );

        preset.color_process_mode = "转换并写入元数据".to_owned();
        normalize(&mut preset);
        let color = preset
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::ColorConvert)
            .expect("色彩转换项");
        assert!(color.custom_filter_content.starts_with("libplacebo="));
        assert!(
            color
                .custom_filter_content
                .contains("color_primaries=bt2020")
        );

        // auto 视为空：不启用色彩转换
        let mut auto_only = PresetV6::default();
        auto_only.color_primaries = "auto".to_owned();
        normalize(&mut auto_only);
        assert!(auto_only.filter_order.is_empty());

        // 烧录字幕：外部文件按真实构造器（预览占位符）启用，内容与 3FUI 一致。
        let mut subtitle = PresetV6::default();
        subtitle.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        subtitle.subtitle_source = SubtitleSource::ExternalFile;
        subtitle.subtitle_external_file_name = "sub".to_owned();
        normalize(&mut subtitle);
        let burn = subtitle
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::SubtitleBurn)
            .expect("烧录字幕项");
        assert_eq!(
            burn.custom_filter_content,
            "subtitles=filename='<字幕文件 | 预览模式专用字符>'"
        );

        // 外部字幕来源即使文件名/目录为空也视为已配置（不得删除内置烧字幕项）。
        let mut empty_source = PresetV6::default();
        empty_source.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        empty_source.subtitle_source = SubtitleSource::ExternalFile;
        normalize(&mut empty_source);
        let burn = empty_source
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::SubtitleBurn)
            .expect("空外部字幕来源仍保留烧录字幕项");
        assert_eq!(
            burn.custom_filter_content,
            "subtitles=filename='<字幕文件 | 预览模式专用字符>'"
        );
    }

    #[test]
    fn builtin_filter_cache_uses_real_constructors() {
        // 缓存内容来自真实构造器（nlmeans 含 pc 参数），不是简化的自造预览。
        let mut preset = PresetV6::default();
        preset.video_denoise_method = DenoiseMethod::Nlmeans;
        preset.video_denoise_param1 = "1.5".to_owned();
        preset.video_denoise_param2 = "2".to_owned();
        preset.video_denoise_param3 = "3".to_owned();
        preset.video_denoise_param4 = "5".to_owned();
        preset.video_resolution = "1920X1080".to_owned();
        normalize(&mut preset);
        let denoise = preset
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::Denoise)
            .expect("降噪排序项");
        assert_eq!(denoise.custom_filter_content, "nlmeans=s=1.5:p=2:pc=3:r=5");
        let scale = preset
            .filter_order
            .iter()
            .find(|item| item.filter_identifier == FilterIdentifier::Scale)
            .expect("缩放排序项");
        assert_eq!(scale.custom_filter_content, "scale=1920:1080");
    }
}
