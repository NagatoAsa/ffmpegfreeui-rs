//! `core::segment` 纯逻辑测试（预设字段、冲突矩阵、布局、扫描/校验、检查点键/目录/路径）。

use super::*;
use crate::preset::normalize::normalize;
use crate::preset::{
    DebandMethod, DenoiseMethod, EditMethod, FilmGrainMethod, FilterIdentifier, FilterOrderItem,
    FilterStreamType, FlipMirror, OutputFileParamUsage, PresetV6, QualityControlMode, ScanMethod,
    SharpenMethod, VideoEncoderType,
};

// ---------------------------------------------------------------------------
// 构造函数
// ---------------------------------------------------------------------------

fn valid_preset() -> PresetV6 {
    let mut preset = PresetV6::default();
    preset.output_container = ".mp4".to_owned();
    preset.video_encoder_type = VideoEncoderType::Video;
    preset.video_encoder_codec = "libx264".to_owned();
    preset.video_segment_minutes = 10;
    preset
}

fn custom_filter_item() -> FilterOrderItem {
    FilterOrderItem {
        display_name: "自定义视频滤镜".to_owned(),
        is_custom: true,
        filter_identifier: FilterIdentifier::CustomVideoFilter,
        target_stream_type: FilterStreamType::Video,
        custom_filter_content: "hflip".to_owned(),
        ..FilterOrderItem::default()
    }
}

type PresetMutation = fn(&mut PresetV6);

fn conflict_of(preset: &PresetV6) -> SegmentConflict {
    conflict(preset).expect("预设应命中分段冲突")
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "期望 {expected}，实际 {actual}"
    );
}

// ---------------------------------------------------------------------------
// enabled / is_short_input
// ---------------------------------------------------------------------------

#[test]
fn enabled_is_true_for_any_nonzero_minutes() {
    let mut preset = PresetV6::default();
    assert!(!enabled(&preset));
    preset.video_segment_minutes = 0;
    preset.video_segment_min_minutes = 15;
    assert!(!enabled(&preset), "最低分钟非法但时长为 0 时仍未启用");
    preset.video_segment_minutes = 1;
    assert!(enabled(&preset));
    preset.video_segment_minutes = -1;
    assert!(enabled(&preset));
}

#[test]
fn is_short_input_compares_strictly_against_minutes_in_seconds() {
    assert!(!is_short_input(0.0, 0));
    assert!(!is_short_input(-1.0, 0));
    assert!(!is_short_input(f64::NAN, 0));
    assert!(!is_short_input(0.0, -5));

    assert!(is_short_input(599.999, 10));
    assert!(!is_short_input(600.0, 10));
    assert!(!is_short_input(600.001, 10));
    assert!(is_short_input(0.0, 10));
    assert!(is_short_input(3599.999, 60));
    assert!(!is_short_input(3600.0, 60));
    assert!(!is_short_input(f64::NAN, 10), "NaN 不满足 < 门槛");
}

// ---------------------------------------------------------------------------
// 冲突矩阵
// ---------------------------------------------------------------------------

#[test]
fn disabled_preset_never_conflicts_even_with_invalid_values() {
    let mut preset = valid_preset();
    preset.video_segment_minutes = 0;
    preset.video_segment_min_minutes = 15;
    preset.clip_method = EditMethod::Rough;
    preset.clip_start = "1".to_owned();
    preset.custom_full_command = "-i x y".to_owned();
    preset.video_encoder_codec = String::new();
    assert!(conflict(&preset).is_none());
}

#[test]
fn valid_preset_has_no_conflict() {
    assert!(conflict(&valid_preset()).is_none());
}

#[test]
fn clip_method_or_boundary_conflicts_and_decode_seconds_does_not() {
    let mut preset = valid_preset();
    preset.clip_start = "1".to_owned();
    assert_eq!(conflict_of(&preset), SegmentConflict::ClipRange);
    preset.clip_start.clear();
    preset.clip_end = "2".to_owned();
    assert_eq!(conflict_of(&preset), SegmentConflict::ClipRange);
    preset.clip_end.clear();
    preset.clip_method = EditMethod::Rough;
    assert_eq!(
        conflict_of(&preset),
        SegmentConflict::ClipRange,
        "方法非未知但入/出点为空也冲突"
    );
    preset.clip_method = EditMethod::UnknownMethod;
    preset.clip_start = "   ".to_owned();
    preset.clip_end = "\t".to_owned();
    preset.clip_decode_seconds = "5".to_owned();
    assert!(conflict(&preset).is_none(), "空白入出点与向前解码秒不参与");

    let message = SegmentConflict::ClipRange.message();
    assert!(message.contains("剪辑"), "{message}");
    assert!(
        message.contains("关闭分段") || message.contains("清空"),
        "{message}"
    );
}

#[test]
fn invalid_segment_options_conflict() {
    for minutes in [-1, 4, 7, 11, 60 + 1] {
        let mut preset = valid_preset();
        preset.video_segment_minutes = minutes;
        assert_eq!(
            conflict_of(&preset),
            SegmentConflict::InvalidOptions,
            "分钟 {minutes} 应无效"
        );
    }
    for min_minutes in [-1, 1, 5, 15, 61] {
        let mut preset = valid_preset();
        preset.video_segment_min_minutes = min_minutes;
        assert_eq!(
            conflict_of(&preset),
            SegmentConflict::InvalidOptions,
            "最低分钟 {min_minutes} 应无效"
        );
    }
    for minutes in [1, 2, 3, 5, 10, 15, 20, 30, 60] {
        let mut preset = valid_preset();
        preset.video_segment_minutes = minutes;
        for min_minutes in [0, 10, 20, 30, 60] {
            preset.video_segment_min_minutes = min_minutes;
            assert!(
                conflict(&preset).is_none(),
                "合法组合 {minutes}/{min_minutes} 不应冲突"
            );
        }
    }
    let message = SegmentConflict::InvalidOptions.message();
    assert!(
        message.contains("分段时长") && message.contains("输入要求"),
        "{message}"
    );
}

#[test]
fn non_standard_encode_output_frameserver_tpe_conflict() {
    let mut preset = valid_preset();
    preset.output_file_param_usage = OutputFileParamUsage::NoAttach;
    assert_eq!(conflict_of(&preset), SegmentConflict::NonStandardEncode);
    preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
    assert_eq!(conflict_of(&preset), SegmentConflict::NonStandardEncode);
    preset.output_file_param_usage = OutputFileParamUsage::Normal;

    preset.frameserver_use_avisynth = true;
    assert_eq!(conflict_of(&preset), SegmentConflict::NonStandardEncode);
    preset.frameserver_use_avisynth = false;
    preset.frameserver_use_vapoursynth = true;
    assert_eq!(conflict_of(&preset), SegmentConflict::NonStandardEncode);
    preset.frameserver_use_vapoursynth = false;

    preset.video_quality_control_mode = QualityControlMode::Tpe;
    preset.video_bitrate_base = String::new();
    assert_eq!(
        conflict_of(&preset),
        SegmentConflict::NonStandardEncode,
        "TPE 基础码率为空也拒绝"
    );
    let message = SegmentConflict::NonStandardEncode.message();
    assert!(message.contains("帧服务器"), "{message}");
    assert!(
        message.contains("二次编码") || message.contains("TPE"),
        "{message}"
    );
    assert!(
        message.contains("特殊输出") || message.contains("不附加"),
        "{message}"
    );
}

#[test]
fn positional_custom_arguments_conflict() {
    let fields: [fn(&mut PresetV6); 5] = [
        |p| p.custom_full_command = "-i x y".to_owned(),
        |p| p.custom_leading_params = "-y".to_owned(),
        |p| p.custom_before_input_params = "-rw_timeout 5".to_owned(),
        |p| p.custom_after_params = "-map 0".to_owned(),
        |p| p.custom_trailing_params = "-shortest".to_owned(),
    ];
    for (index, set) in fields.iter().enumerate() {
        let mut preset = valid_preset();
        set(&mut preset);
        assert_eq!(
            conflict_of(&preset),
            SegmentConflict::PositionalArguments,
            "位置参数 #{index} 应冲突"
        );
    }
    let message = SegmentConflict::PositionalArguments.message();
    assert!(
        message.contains("完全自写") || message.contains("自写"),
        "{message}"
    );
    assert!(
        message.contains("质量") || message.contains("流参数"),
        "{message}"
    );
}

#[test]
fn whitespace_only_positional_arguments_are_not_conflicts() {
    let mut preset = valid_preset();
    preset.custom_full_command = "  ".to_owned();
    preset.custom_leading_params = "\t".to_owned();
    preset.custom_before_input_params = " \n ".to_owned();
    preset.custom_after_params = " ".to_owned();
    preset.custom_trailing_params = " ".to_owned();
    assert!(conflict(&preset).is_none());
}

#[test]
fn every_blacklisted_override_flag_is_reported() {
    let blacklist = [
        "-i",
        "-ss",
        "-sseof",
        "-to",
        "-t",
        "-itsoffset",
        "-itsscale",
        "-copyts",
        "-r",
        "-fpsmax",
        "-fps_mode",
        "-vsync",
        "-frames",
        "-vframes",
        "-aframes",
        "-shortest",
        "-pass",
        "-passlogfile",
        "-map",
        "-filter",
        "-filter_complex",
        "-vf",
        "-af",
        "-lavfi",
        "-vn",
        "-an",
        "-c",
        "-codec",
        "-vcodec",
        "-acodec",
        "-f",
        "-enc_time_base",
        "-video_track_timescale",
        "-bsf",
        "-timestamp",
    ];
    for flag in blacklist {
        let mut preset = valid_preset();
        preset.custom_video_params = format!("-crf 18 {flag}=1");
        let conflict = conflict_of(&preset);
        let message = conflict.message();
        assert!(
            matches!(&conflict, SegmentConflict::OverrideFlag(found) if found == flag),
            "{flag} 应命中（实际 {conflict:?}）"
        );
        assert!(message.contains(flag), "{message}");
    }
}

#[test]
fn override_flag_candidates_cover_all_three_text_fields_and_boundaries() {
    let fields: [fn(&mut PresetV6); 3] = [
        |p| p.video_quality_advanced_params = "-t 1".to_owned(),
        |p| p.custom_video_params = "-t 1".to_owned(),
        |p| p.custom_audio_params = "-t 1".to_owned(),
    ];
    for set in fields {
        let mut preset = valid_preset();
        set(&mut preset);
        assert!(matches!(
            conflict_of(&preset),
            SegmentConflict::OverrideFlag(ref flag) if flag == "-t"
        ));
    }

    // 行首 / 空白前后 / 行尾（无值）。
    for text in ["-ss 1", "abc -ss 1", "abc\n-t 1", "-shortest"] {
        let mut preset = valid_preset();
        preset.custom_video_params = text.to_owned();
        assert!(
            conflict(&preset).is_some(),
            "文本 {text:?} 应命中黑名单开关"
        );
    }

    // 大小写不敏感，消息保留原大小写；`-c:v` 提取为 `-c`。
    let cases = [
        ("-SS 1", "-SS"),
        ("-Map 0", "-Map"),
        ("-FILTER_COMPLEX x", "-FILTER_COMPLEX"),
        ("-c:v libx264", "-c"),
        ("-c:a aac", "-c"),
    ];
    for (text, expected) in cases {
        let mut preset = valid_preset();
        preset.custom_audio_params = text.to_owned();
        let conflict = conflict_of(&preset);
        assert!(
            matches!(&conflict, SegmentConflict::OverrideFlag(found) if found == expected),
            "{text:?} 应报告 {expected}，实际 {conflict:?}"
        );
        assert!(conflict.message().contains(expected));
    }
}

#[test]
fn allowed_switches_and_embedded_text_do_not_trigger_override_conflict() {
    let mut preset = valid_preset();
    preset.video_quality_advanced_params =
        "-crf 18 -pix_fmt yuv420p -movflags +faststart -metadata title=x".to_owned();
    preset.custom_video_params = "-map_metadata 0 -preset slow".to_owned();
    preset.custom_audio_params = "-b:a 192k -metadata:s:a:0 language=chi".to_owned();
    assert!(
        conflict(&preset).is_none(),
        "允许开关与 -map_metadata 不得误报：{:?}",
        conflict(&preset)
    );

    let mut embedded = valid_preset();
    embedded.custom_video_params = "x-map=1 foo-t 1 title=-ss".to_owned();
    assert!(conflict(&embedded).is_none(), "非边界嵌入不得误报");
}

#[test]
fn first_conflicting_flag_wins_in_scan_order() {
    // 字段顺序：质量控制进阶参数集 → 自定义视频参数 → 自定义音频参数。
    let mut preset = valid_preset();
    preset.video_quality_advanced_params = "-crf 18 -t 2".to_owned();
    preset.custom_video_params = "-ss 3".to_owned();
    assert!(
        matches!(conflict_of(&preset), SegmentConflict::OverrideFlag(ref flag) if flag == "-t")
    );

    preset.video_quality_advanced_params = "-crf 18".to_owned();
    preset.custom_video_params = "-filter x -ss 3".to_owned();
    assert!(
        matches!(conflict_of(&preset), SegmentConflict::OverrideFlag(ref flag) if flag == "-filter")
    );
}

#[test]
fn custom_filter_fields_conflict_without_mutating_input() {
    for set in [
        (|p: &mut PresetV6| p.custom_video_filters = "hflip".to_owned()) as fn(&mut PresetV6),
        |p: &mut PresetV6| p.custom_audio_filters = "loudnorm=I=-16".to_owned(),
        |p: &mut PresetV6| p.subtitle_custom_filter = "subtitles=a.srt".to_owned(),
    ] {
        let mut preset = valid_preset();
        set(&mut preset);
        let before = preset.clone();
        assert_eq!(conflict_of(&preset), SegmentConflict::CustomFilter);
        assert_eq!(preset, before, "冲突检查不得修改调用方预设");
    }

    let mut whitespace = valid_preset();
    whitespace.custom_video_filters = "  ".to_owned();
    whitespace.custom_audio_filters = "\t".to_owned();
    whitespace.subtitle_custom_filter = "\n".to_owned();
    assert!(conflict(&whitespace).is_none());

    // 旧自定义滤镜移到排序系统后仍拒绝，且与原始字段路径返回同一冲突。
    let mut legacy = valid_preset();
    legacy.custom_video_filters = "hflip".to_owned();
    let before = legacy.clone();
    let raw_conflict = conflict_of(&legacy);
    assert_eq!(raw_conflict, SegmentConflict::CustomFilter);
    assert_eq!(legacy, before);
    let mut normalized = legacy.clone();
    normalize(&mut normalized);
    assert!(normalized.custom_video_filters.is_empty());
    assert!(!normalized.filter_order.is_empty());
    assert_eq!(conflict_of(&normalized), SegmentConflict::CustomFilter);
}

#[test]
fn filter_order_custom_entries_conflict() {
    let mut preset = valid_preset();
    preset.filter_order.push(custom_filter_item());
    assert_eq!(conflict_of(&preset), SegmentConflict::CustomFilter);

    let mut flagged = valid_preset();
    flagged.filter_order.push(FilterOrderItem {
        filter_identifier: FilterIdentifier::CustomAudioFilter,
        is_custom: false,
        target_stream_type: FilterStreamType::Audio,
        ..FilterOrderItem::default()
    });
    assert_eq!(
        conflict_of(&flagged),
        SegmentConflict::CustomFilter,
        "标识符为自定义滤镜（即使标志位为假）也拒绝"
    );

    let mut display = valid_preset();
    display.filter_order.push(FilterOrderItem {
        display_name: "任意显示名".to_owned(),
        is_custom: true,
        filter_identifier: FilterIdentifier::Scale,
        ..FilterOrderItem::default()
    });
    assert_eq!(conflict_of(&display), SegmentConflict::CustomFilter);
}

#[test]
fn encoder_data_empty_disabled_copy_image_and_video_stream_control_conflict() {
    for codec in ["", "   ", "\t\n"] {
        let mut preset = valid_preset();
        preset.video_encoder_codec = codec.to_owned();
        assert_eq!(
            conflict_of(&preset),
            SegmentConflict::UnsupportedVideoEncoder,
            "编码器名 {codec:?} 应冲突"
        );
    }

    for codec in ["copy", "-vn"] {
        let mut preset = valid_preset();
        preset.video_encoder_codec = codec.to_owned();
        assert_eq!(
            conflict_of(&preset),
            SegmentConflict::UnsupportedVideoEncoder,
            "编码器 {codec} 应冲突"
        );
    }

    let mut image = valid_preset();
    image.video_encoder_type = VideoEncoderType::Image;
    assert_eq!(
        conflict_of(&image),
        SegmentConflict::UnsupportedVideoEncoder
    );

    let mut keep_video = valid_preset();
    keep_video.stream_keep_other_video = true;
    assert_eq!(
        conflict_of(&keep_video),
        SegmentConflict::UnsupportedVideoEncoder
    );

    let mut map_video = valid_preset();
    map_video.stream_video_map = vec![String::new()];
    assert_eq!(
        conflict_of(&map_video),
        SegmentConflict::UnsupportedVideoEncoder,
        "非空数组（含空串）也应冲突"
    );

    let message = SegmentConflict::UnsupportedVideoEncoder.message();
    assert!(
        message.contains("第一路视频") || message.contains("重编码"),
        "{message}"
    );
    assert!(
        message.contains("复制") && message.contains("禁用"),
        "{message}"
    );
}

#[test]
fn non_empty_unknown_encoder_is_allowed_and_audio_stream_controls_are_ignored() {
    let mut custom = valid_preset();
    custom.video_encoder_type = VideoEncoderType::NotSelected;
    custom.video_encoder_codec = "my_custom_encoder".to_owned();
    assert!(conflict(&custom).is_none(), "非空未知编码器允许分段");

    let mut audio = valid_preset();
    audio.stream_keep_other_audio = true;
    audio.stream_audio_map = vec!["0:a:0".to_owned()];
    audio.stream_subtitle_map = vec!["0:s:0".to_owned()];
    assert!(conflict(&audio).is_none(), "只检查视频流控制");

    let mut custom_with_keep = valid_preset();
    custom_with_keep.video_encoder_codec = "my_custom_encoder".to_owned();
    custom_with_keep.stream_keep_other_video = true;
    assert_eq!(
        conflict_of(&custom_with_keep),
        SegmentConflict::UnsupportedVideoEncoder
    );
}

#[test]
fn frame_rate_or_mode_non_empty_conflicts_including_whitespace() {
    for preset in [
        {
            let mut p = valid_preset();
            p.video_frame_rate = "30".to_owned();
            p
        },
        {
            let mut p = valid_preset();
            p.video_frame_rate = " ".to_owned();
            p
        },
        {
            let mut p = valid_preset();
            p.video_frame_rate_mode = "CFR".to_owned();
            p
        },
        {
            let mut p = valid_preset();
            p.video_frame_rate_mode = "\t".to_owned();
            p
        },
    ] {
        assert_eq!(conflict_of(&preset), SegmentConflict::FixedFrameRate);
    }
    let message = SegmentConflict::FixedFrameRate.message();
    assert!(
        message.contains("帧率") && message.contains("时间轴"),
        "{message}"
    );

    let mut empty = valid_preset();
    empty.video_frame_rate.clear();
    empty.video_frame_rate_mode.clear();
    assert!(conflict(&empty).is_none());
}

fn video_filter_case(index: usize) -> PresetV6 {
    let mut preset = valid_preset();
    match index {
        0 => preset.video_resolution_crop_params = "iw:ih:0:0".to_owned(),
        1 => preset.video_resolution = "1280:720".to_owned(),
        2 => preset.video_sharpen_method = SharpenMethod::Cas,
        3 => preset.video_flip_mirror = FlipMirror::Horizontal,
        4 => {
            preset.color_filter_choice = "colorspace".to_owned();
            preset.color_matrix = "bt709".to_owned();
        }
        5 => preset.color_adjust_brightness_enabled = true,
        6 => preset.color_pixel_format_preconvert = "yuv420p".to_owned(),
        7 => {
            preset.loudnorm_target_enabled = true;
            preset.loudnorm_target = "-16".to_owned();
        }
        8 => preset.audio_channels = "stereo".to_owned(),
        _ => unreachable!(),
    }
    preset
}

#[test]
fn whitelisted_builtin_filters_are_allowed() {
    let expected = [
        FilterIdentifier::Crop,
        FilterIdentifier::Scale,
        FilterIdentifier::Sharpen,
        FilterIdentifier::Flip,
        FilterIdentifier::ColorConvert,
        FilterIdentifier::ColorAdjust,
        FilterIdentifier::PixelFormatPreconvert,
        FilterIdentifier::AudioLoudnorm,
        FilterIdentifier::AudioFormatConvert,
    ];
    for (index, identifier) in expected.iter().enumerate() {
        let mut preset = video_filter_case(index);
        normalize(&mut preset);
        assert!(
            preset
                .filter_order
                .iter()
                .any(|item| item.filter_identifier == *identifier),
            "测试构造应生成滤镜项 {identifier:?}：{:?}",
            preset.filter_order
        );
        assert!(
            conflict(&preset).is_none(),
            "白名单滤镜 {identifier:?} 应被允许：{:?}",
            conflict(&preset)
        );
    }
}

#[test]
fn unsupported_builtin_filters_conflict_with_display_name() {
    let cases: [(&str, PresetMutation, &str); 8] = [
        (
            "降噪",
            |p| p.video_denoise_method = DenoiseMethod::Hqdn3d,
            "降噪",
        ),
        ("抽帧", |p| p.video_mpdecimate_max = "10".to_owned(), "抽帧"),
        (
            "插帧",
            |p| p.video_interp_target_fps = "60".to_owned(),
            "插帧",
        ),
        (
            "动态模糊",
            |p| p.video_tmix_frames = "3".to_owned(),
            "动态模糊",
        ),
        (
            "胶片颗粒",
            |p| p.video_film_grain_method = FilmGrainMethod::NoiseAllPlanesDynamicUniform,
            "胶片颗粒",
        ),
        (
            "平滑断层",
            |p| p.video_deband_method = DebandMethod::DebandStandard,
            "平滑断层",
        ),
        (
            "扫描方式",
            |p| p.video_scan_method = ScanMethod::YadifFrameAutoSpatial,
            "扫描方式",
        ),
        (
            "NV_FRUC",
            |p| p.video_nv_fruc_target_fps = "60".to_owned(),
            "NVIDIA Vulkan FRUC",
        ),
    ];
    for (name, set, display_name) in cases {
        let mut preset = valid_preset();
        set(&mut preset);
        normalize(&mut preset);
        let conflict = conflict_of(&preset);
        assert_eq!(
            conflict,
            SegmentConflict::UnsupportedFilter(display_name.to_owned()),
            "{name} 应报告显示名 {display_name}"
        );
        let message = conflict.message();
        assert!(message.contains(display_name), "{message}");
        assert!(
            message.contains("移除") || message.contains("关闭分段"),
            "{message}"
        );
    }

    let mut unset = valid_preset();
    unset.filter_order.push(FilterOrderItem {
        filter_identifier: FilterIdentifier::Unset,
        ..FilterOrderItem::default()
    });
    assert_eq!(
        conflict_of(&unset),
        SegmentConflict::UnsupportedFilter("未设置".to_owned())
    );
}

#[test]
fn filter_whitelist_requires_matching_target_stream_type() {
    for identifier in [
        FilterIdentifier::Crop,
        FilterIdentifier::Scale,
        FilterIdentifier::Sharpen,
        FilterIdentifier::Flip,
        FilterIdentifier::ColorConvert,
        FilterIdentifier::ColorAdjust,
        FilterIdentifier::PixelFormatPreconvert,
    ] {
        assert!(filter_allowed(identifier, FilterStreamType::Video));
        assert!(!filter_allowed(identifier, FilterStreamType::Audio));
        assert!(!filter_allowed(identifier, FilterStreamType::Unset));
    }
    for identifier in [
        FilterIdentifier::AudioLoudnorm,
        FilterIdentifier::AudioFormatConvert,
        FilterIdentifier::AudioResample,
    ] {
        assert!(filter_allowed(identifier, FilterStreamType::Audio));
        assert!(!filter_allowed(identifier, FilterStreamType::Video));
        assert!(!filter_allowed(identifier, FilterStreamType::Unset));
    }
    for identifier in [
        FilterIdentifier::Unset,
        FilterIdentifier::FrameDrop,
        FilterIdentifier::FrameInterp,
        FilterIdentifier::MotionBlur,
        FilterIdentifier::SuperResolution,
        FilterIdentifier::Denoise,
        FilterIdentifier::FilmGrain,
        FilterIdentifier::Deband,
        FilterIdentifier::Scan,
        FilterIdentifier::SubtitleBurn,
        FilterIdentifier::NvFruc,
        FilterIdentifier::Unknown(999),
    ] {
        assert!(!filter_allowed(identifier, FilterStreamType::Video));
        assert!(!filter_allowed(identifier, FilterStreamType::Audio));
        assert!(!filter_allowed(identifier, FilterStreamType::Unset));
    }
}

#[test]
fn conflict_priority_follows_spec_order() {
    // 1 剪辑 先于 2 非法选项。
    let mut p = valid_preset();
    p.clip_method = EditMethod::Rough;
    p.video_segment_minutes = 4;
    assert_eq!(conflict_of(&p), SegmentConflict::ClipRange);

    // 2 非法选项 先于 3 非标准编码。
    let mut p = valid_preset();
    p.video_segment_min_minutes = 15;
    p.output_file_param_usage = OutputFileParamUsage::NoAttach;
    assert_eq!(conflict_of(&p), SegmentConflict::InvalidOptions);

    // 3 非标准编码 先于 4 位置参数。
    let mut p = valid_preset();
    p.frameserver_use_avisynth = true;
    p.custom_full_command = "-i x y".to_owned();
    assert_eq!(conflict_of(&p), SegmentConflict::NonStandardEncode);

    // 4 位置参数 先于 5 黑名单开关。
    let mut p = valid_preset();
    p.custom_leading_params = "-y".to_owned();
    p.custom_video_params = "-ss 1".to_owned();
    assert_eq!(conflict_of(&p), SegmentConflict::PositionalArguments);

    // 5 黑名单开关 先于 6 自定义滤镜与 7 编码器。
    let mut p = valid_preset();
    p.custom_audio_params = "-t 1".to_owned();
    p.subtitle_custom_filter = "subtitles=a.srt".to_owned();
    p.video_encoder_codec.clear();
    assert!(matches!(
        conflict_of(&p),
        SegmentConflict::OverrideFlag(ref flag) if flag == "-t"
    ));

    // 6 自定义滤镜 先于 7 编码器。
    let mut p = valid_preset();
    p.subtitle_custom_filter = "subtitles=a.srt".to_owned();
    p.video_encoder_codec.clear();
    assert_eq!(conflict_of(&p), SegmentConflict::CustomFilter);

    // 7 编码器 先于 8 帧率。
    let mut p = valid_preset();
    p.video_encoder_codec.clear();
    p.video_frame_rate = "30".to_owned();
    assert_eq!(conflict_of(&p), SegmentConflict::UnsupportedVideoEncoder);

    // 8 帧率 先于 9 滤镜。
    let mut p = valid_preset();
    p.video_frame_rate = "30".to_owned();
    p.video_denoise_method = DenoiseMethod::Hqdn3d;
    normalize(&mut p);
    assert_eq!(conflict_of(&p), SegmentConflict::FixedFrameRate);
}

#[test]
fn conflict_never_mutates_normalized_queue_snapshot() {
    let mut snapshot = valid_preset();
    snapshot.filter_order.push(custom_filter_item());
    snapshot.video_encoder_codec = "libx264".to_owned();
    normalize(&mut snapshot);
    let before = snapshot.clone();
    assert_eq!(conflict_of(&snapshot), SegmentConflict::CustomFilter);
    assert_eq!(snapshot, before);

    let mut generated = valid_preset();
    generated.video_denoise_method = DenoiseMethod::Hqdn3d;
    normalize(&mut generated);
    let before = generated.clone();
    assert_eq!(
        conflict_of(&generated),
        SegmentConflict::UnsupportedFilter("降噪".to_owned())
    );
    assert_eq!(generated, before);
}

// ---------------------------------------------------------------------------
// 索引可复用
// ---------------------------------------------------------------------------

fn reusable_index() -> SegmentIndex {
    SegmentIndex {
        numerator: 30_000,
        denominator: 1001,
        total_frames: 300,
        duration_seconds: 10.0,
        codec_header: None,
        checksums: Vec::new(),
    }
}

#[test]
fn index_reusable_checks_every_condition() {
    let base = reusable_index();
    assert!(index_reusable(&base), "空校验 + 空编码头可复用");

    for mutate in [
        (|i: &mut SegmentIndex| i.total_frames = 0) as fn(&mut SegmentIndex),
        |i: &mut SegmentIndex| i.numerator = 0,
        |i: &mut SegmentIndex| i.denominator = 0,
    ] {
        let mut index = base.clone();
        mutate(&mut index);
        assert!(!index_reusable(&index));
    }

    for duration in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut index = base.clone();
        index.duration_seconds = duration;
        assert!(!index_reusable(&index), "时长 {duration} 不可复用");
    }
    let mut at_max = base.clone();
    at_max.duration_seconds = MAX_TIMESPAN_SECONDS;
    assert!(!index_reusable(&at_max), "时长 == TimeSpan 上限不可复用");
    let mut below_max = base.clone();
    below_max.duration_seconds = MAX_TIMESPAN_SECONDS / 2.0;
    assert!(index_reusable(&below_max), "上限内可复用");

    let mut too_many = base.clone();
    too_many.checksums = vec!["A".repeat(64); 301];
    assert!(!index_reusable(&too_many), "校验数 > 总帧不可复用");
    let mut equal_count = base.clone();
    equal_count.checksums = vec!["A".repeat(64); 300];
    equal_count.codec_header = Some("extradata_hash=SHA256:x".to_owned());
    assert!(index_reusable(&equal_count), "校验数 == 总帧可复用");

    let mut nonempty_without_header = base.clone();
    nonempty_without_header.checksums = vec!["A".repeat(64)];
    assert!(!index_reusable(&nonempty_without_header));
    for blank in ["", "   ", "\t\n"] {
        let mut index = nonempty_without_header.clone();
        index.codec_header = Some(blank.to_owned());
        assert!(!index_reusable(&index), "空白编码头 {blank:?} 不可复用");
    }
    nonempty_without_header.codec_header = Some("extradata_hash=SHA256:x".to_owned());
    assert!(index_reusable(&nonempty_without_header));

    let mut empty_checksums_with_header = base.clone();
    empty_checksums_with_header.codec_header = Some("extradata_hash=SHA256:x".to_owned());
    assert!(index_reusable(&empty_checksums_with_header));
}

#[test]
fn index_json_uses_chinese_keys_and_rejects_missing_or_null_lists() {
    let mut index = reusable_index();
    index.checksums = vec!["AB".repeat(32)];
    index.codec_header = Some("extradata_hash=SHA256:x".to_owned());
    let value = serde_json::to_value(&index).expect("序列化索引");
    let object = value.as_object().expect("索引应为 JSON 对象");
    for key in ["分子", "分母", "总帧", "时长", "编码头", "校验"] {
        assert!(object.contains_key(key), "缺少索引键 {key}");
    }
    let back: SegmentIndex = serde_json::from_value(value).expect("反序列化索引");
    assert_eq!(back, index);

    // 缺失编码头允许（空索引），校验缺失/null 非法。
    let missing_header: SegmentIndex =
        serde_json::from_str(r#"{"分子":10,"分母":1,"总帧":1,"时长":1.0,"校验":[]}"#)
            .expect("缺失编码头可解析");
    assert_eq!(missing_header.codec_header, None);
    assert!(index_reusable(&missing_header));

    for bad in [
        r#"{"分子":10,"分母":1,"总帧":1,"时长":1.0,"编码头":null}"#,
        r#"{"分子":10,"分母":1,"总帧":1,"时长":1.0,"校验":null}"#,
        r#"{"分子":-10,"分母":1,"总帧":1,"时长":1.0,"编码头":null,"校验":[]}"#,
        r#"{"分子":10,"分母":1,"总帧":1,"编码头":null,"校验":[]}"#,
        r#"{"分子":10,"分母":1,"总帧":1,"时长":"x","编码头":null,"校验":[]}"#,
    ] {
        assert!(
            serde_json::from_str::<SegmentIndex>(bad).is_err(),
            "非法索引应解析失败：{bad}"
        );
    }
}

// ---------------------------------------------------------------------------
// 布局
// ---------------------------------------------------------------------------

fn layout_index(numerator: u32, denominator: u32, total_frames: u64) -> SegmentIndex {
    SegmentIndex {
        numerator,
        denominator,
        total_frames,
        duration_seconds: total_frames as f64 * f64::from(denominator) / f64::from(numerator),
        codec_header: None,
        checksums: Vec::new(),
    }
}

#[test]
fn layout_single_segment_10fps() {
    let index = layout_index(10, 1, 100);
    let spans = layout(&index, 1).expect("布局");
    assert_eq!(spans.len(), 1);
    let span = &spans[0];
    assert_eq!(span.index, 0);
    assert_eq!(span.first_frame, 0);
    assert_eq!(span.last_frame, 100);
    assert_close(span.begin_seconds, 0.0);
    assert_close(span.end_seconds, 10.0);
    assert_close(span.seek_seconds, 0.0);
}

#[test]
fn layout_multiple_segments_10fps_computes_absolute_frames_and_half_frame_seek() {
    let index = layout_index(10, 1, 1300);
    let spans = layout(&index, 1).expect("布局");
    assert_eq!(spans.len(), 3);
    assert_eq!(
        spans
            .iter()
            .map(|s| (s.index, s.first_frame, s.last_frame))
            .collect::<Vec<_>>(),
        vec![(0, 0, 600), (1, 600, 1200), (2, 1200, 1300)]
    );
    assert_close(spans[1].begin_seconds, 60.0);
    assert_close(spans[1].end_seconds, 120.0);
    assert_close(spans[1].seek_seconds, 59.95);
    assert_close(spans[2].begin_seconds, 120.0);
    assert_close(spans[2].end_seconds, 130.0);
    assert_close(spans[2].seek_seconds, 119.95);

    let text = manifest_text(&index, &spans);
    assert_eq!(
        text,
        "ffconcat version 1.0\n\
         file 000000.mp4\n\
         duration 60.000000\n\
         file 000001.mp4\n\
         duration 60.000000\n\
         file 000002.mp4\n\
         duration 10.000000\n"
    );
}

#[test]
fn layout_2997_uses_absolute_frame_numbers_not_accumulated_lengths() {
    let index = layout_index(30_000, 1001, 100_000);
    let spans = layout(&index, 1).expect("布局");
    let frames = |span: &SegmentSpan| (span.first_frame, span.last_frame);
    assert_eq!(frames(&spans[0]), (0, 1798));
    assert_eq!(frames(&spans[1]), (1798, 3596));
    assert_eq!(frames(&spans[2]), (3596, 5395));
    assert_eq!(frames(&spans[3]), (5395, 7193));

    let frames_per_part = 60.0 * 30_000.0 / 1001.0;
    let mut expected_first = 0u64;
    for (k, span) in spans.iter().enumerate() {
        assert_eq!(span.index, k);
        assert_eq!(span.first_frame, expected_first);
        let expected_last = ((k + 1) as f64 * frames_per_part)
            .round_ties_even()
            .min(100_000.0) as u64;
        assert_eq!(span.last_frame, expected_last, "第 {k} 段绝对帧号");
        assert_eq!(
            span.last_frame - span.first_frame,
            expected_last - expected_first
        );
        expected_first = expected_last;
    }
    assert_eq!(spans.last().unwrap().last_frame, 100_000);
    let expected_total: u64 = spans.iter().map(|s| s.last_frame - s.first_frame).sum();
    assert_eq!(expected_total, 100_000, "所有段必须覆盖 [0, F)");
    // 累加取整会在某些段产生偏差（反例检查）。
    let mut accumulated = 0u64;
    let mut differs = false;
    for k in 0..spans.len() {
        accumulated += (frames_per_part.round_ties_even()) as u64;
        if spans
            .get(k)
            .is_some_and(|s| s.last_frame != accumulated.min(100_000))
        {
            differs = true;
            break;
        }
    }
    assert!(differs, "29.97 应能暴露累加取整误差");
}

#[test]
fn layout_rounds_ties_to_even() {
    // 1/24 fps：每段 2.5 帧；2.5→2、7.5→8（ties-even），远离零会得到 3/8。
    let index = layout_index(1, 24, 8);
    let spans = layout(&index, 1).expect("布局");
    assert_eq!(
        spans
            .iter()
            .map(|s| (s.first_frame, s.last_frame))
            .collect::<Vec<_>>(),
        vec![(0, 2), (2, 5), (5, 8)]
    );

    // 1/48 fps：每段 1.25 帧；2.5→2、3.75→4、5.0→5。
    let index = layout_index(1, 48, 6);
    let spans = layout(&index, 1).expect("布局");
    assert_eq!(
        spans
            .iter()
            .map(|s| (s.first_frame, s.last_frame))
            .collect::<Vec<_>>(),
        vec![(0, 1), (1, 2), (2, 4), (4, 5), (5, 6)]
    );
}

#[test]
fn layout_24fps_ten_minutes_segments() {
    let index = layout_index(24, 1, 3000);
    let spans = layout(&index, 1).expect("布局");
    assert_eq!(
        spans
            .iter()
            .map(|s| (s.first_frame, s.last_frame))
            .collect::<Vec<_>>(),
        vec![(0, 1440), (1440, 2880), (2880, 3000)]
    );
    assert_close(spans[1].begin_seconds, 60.0);
    assert_close(spans[1].end_seconds, 120.0);
    assert_close(spans[1].seek_seconds, 59.979166666666664);
}

#[test]
fn layout_exact_multiple_and_frame_counts_beyond_32_bits() {
    // 整段：2880 帧 24fps = 恰好 2 段。
    let exact = layout_index(24, 1, 2880);
    let spans = layout(&exact, 1).expect("整段布局");
    assert_eq!(
        spans
            .iter()
            .map(|s| (s.first_frame, s.last_frame))
            .collect::<Vec<_>>(),
        vec![(0, 1440), (1440, 2880)]
    );

    // 超过 i32::MAX 的总帧（64 位计数；24000fps × 60 分钟 = 86,400,000 帧/段）。
    let total = i64::from(i32::MAX) as u64 + 100;
    let large = layout_index(24_000, 1, total);
    let spans = layout(&large, 60).expect("极大帧数布局");
    assert_eq!(spans.len(), 25);
    assert_eq!(spans[0].last_frame, 86_400_000);
    assert_eq!(spans.last().unwrap().last_frame, total);
    let sum: u64 = spans
        .iter()
        .map(|span| span.last_frame - span.first_frame)
        .sum();
    assert_eq!(sum, total, "64 位计数必须完整覆盖 [0, F)");
    for pair in spans.windows(2) {
        assert_eq!(pair[0].last_frame, pair[1].first_frame, "段必须首尾相接");
    }
}

#[test]
fn layout_single_frame_total_is_one_non_empty_segment() {
    let index = layout_index(10, 1, 1);
    let spans = layout(&index, 1).expect("布局");
    assert_eq!(spans.len(), 1);
    assert_eq!((spans[0].first_frame, spans[0].last_frame), (0, 1));
    assert_close(spans[0].end_seconds, 0.1);
    assert_close(spans[0].seek_seconds, 0.0);
}

#[test]
fn layout_errors_for_short_segment_invalid_minutes_fps_and_empty_index() {
    // 1/120 fps：首段 round(0.5) = 0 → 不足一帧。
    let index = layout_index(1, 120, 10);
    assert_eq!(layout(&index, 1), Err(SegmentError::SegmentTooShort));

    for minutes in [0, 4, -1, 61] {
        let index = layout_index(10, 1, 10);
        assert_eq!(
            layout(&index, minutes),
            Err(SegmentError::InvalidSegmentMinutes(minutes))
        );
    }
    for (num, den) in [(0, 1), (10, 0)] {
        let index = layout_index(num, den, 10);
        assert_eq!(layout(&index, 1), Err(SegmentError::InvalidFrameRate));
    }
    let empty = layout_index(10, 1, 0);
    assert_eq!(layout(&empty, 1), Err(SegmentError::InvalidIndex));
}

#[test]
fn format_f6_is_fixed_invariant_six_decimals() {
    assert_eq!(format_f6(0.0), "0.000000");
    assert_eq!(format_f6(0.5), "0.500000");
    assert_eq!(format_f6(59.95), "59.950000");
    assert_eq!(format_f6(1.0 / 3.0), "0.333333");
    assert_eq!(format_f6(2.0 / 3.0), "0.666667");
}

#[test]
fn manifest_rounds_begin_and_end_before_subtracting() {
    // round6(1.0000004)=1.000000，round6(1.0000006)=1.000001 → 差值 0.000001；
    // 若先相减再取整会得到 0.000000。
    let index = layout_index(10, 1, 1);
    let spans = vec![SegmentSpan {
        index: 7,
        first_frame: 0,
        last_frame: 1,
        begin_seconds: 1.0000004,
        end_seconds: 1.0000006,
        seek_seconds: 0.0,
    }];
    let text = manifest_text(&index, &spans);
    assert_eq!(
        text,
        "ffconcat version 1.0\nfile 000007.mp4\nduration 0.000001\n"
    );
    assert_eq!(manifest_text(&index, &[]), "ffconcat version 1.0\n");
}

// ---------------------------------------------------------------------------
// 扫描解析
// ---------------------------------------------------------------------------

fn scan_lines_with(mut pts: Vec<String>, extra: &[&str]) -> Vec<String> {
    let mut lines = Vec::new();
    for point in pts.drain(..) {
        lines.push(format!("pts_time={point}"));
    }
    for line in extra {
        lines.push((*line).to_owned());
    }
    lines
}

fn feed_scan_owned(lines: &[String]) -> ScanAccumulator {
    let mut accumulator = ScanAccumulator::default();
    for line in lines {
        accumulator.feed(line);
    }
    accumulator
}

const SCAN_FIELDS_10FPS: [&str; 3] = [
    "r_frame_rate=10/1",
    "start_time=0.000000",
    "duration=1.000000",
];

#[test]
fn scan_accepts_10fps_out_of_order_and_sorting_restores_display_order() {
    let lines = feed_scan_owned(&scan_lines_with(
        vec![
            "0.000000".to_owned(),
            "0.300000".to_owned(),
            "0.100000".to_owned(),
            "0.200000".to_owned(),
            "0.700000".to_owned(),
            "0.500000".to_owned(),
            "0.400000".to_owned(),
            "0.600000".to_owned(),
            "0.900000".to_owned(),
            "0.800000".to_owned(),
        ],
        &SCAN_FIELDS_10FPS,
    ));
    let index = lines.finish().expect("合法扫描");
    assert_eq!(index.numerator, 10);
    assert_eq!(index.denominator, 1);
    assert_eq!(index.total_frames, 10);
    assert_eq!(index.duration_seconds, 1.0);
    assert_eq!(index.codec_header, None);
    assert!(index.checksums.is_empty());
}

#[test]
fn scan_accepts_2997_with_millisecond_quantization() {
    let pts: Vec<String> = (0..30)
        .map(|i| format!("{:.6}", i as f64 * 1001.0 / 30_000.0))
        .collect();
    let mut lines: Vec<String> = pts.into_iter().map(|p| format!("pts_time={p}")).collect();
    lines.extend(
        [
            "r_frame_rate=30000/1001",
            "start_time=0.000000",
            "duration=1.001000",
        ]
        .iter()
        .map(|s| (*s).to_owned()),
    );
    let index = feed_scan_owned(&lines).finish().expect("29.97 扫描");
    assert_eq!(index.numerator, 30_000);
    assert_eq!(index.denominator, 1001);
    assert_eq!(index.total_frames, 30);
    assert_eq!(index.duration_seconds, 1.001);
}

#[test]
fn scan_tolerance_is_min_of_1_001ms_and_frame_duration_over_eight() {
    // 10fps：容差 0.001001；+0.0011 拒绝，+0.0009 通过。
    let pass = feed_scan_owned(&scan_lines_with(
        vec!["0.000000".to_owned(), "0.100900".to_owned()],
        &["r_frame_rate=10/1", "start_time=0", "duration=1"],
    ));
    assert!(pass.finish().is_ok());
    let fail = feed_scan_owned(&scan_lines_with(
        vec!["0.000000".to_owned(), "0.101100".to_owned()],
        &["r_frame_rate=10/1", "start_time=0", "duration=1"],
    ));
    assert_eq!(
        fail.finish(),
        Err(SegmentError::FrameDeviation { frame_index: 1 })
    );

    // 1000fps：容差 = (1/1000)/8 = 0.000125；+0.000126 拒绝。
    let high_fps_fail = feed_scan_owned(&scan_lines_with(
        vec!["0.000000".to_owned(), "0.001126".to_owned()],
        &["r_frame_rate=1000/1", "start_time=0", "duration=1"],
    ));
    assert_eq!(
        high_fps_fail.finish(),
        Err(SegmentError::FrameDeviation { frame_index: 1 })
    );
    let high_fps_pass = feed_scan_owned(&scan_lines_with(
        vec!["0.000000".to_owned(), "0.001120".to_owned()],
        &["r_frame_rate=1000/1", "start_time=0", "duration=1"],
    ));
    assert!(high_fps_pass.finish().is_ok());
}

#[test]
fn scan_rejects_missing_duplicate_nan_and_drifting_pts() {
    // 缺帧：0.0, 0.2 在 10fps 上第 2 帧偏离。
    let missing = feed_scan_owned(&scan_lines_with(
        vec!["0.000000".to_owned(), "0.200000".to_owned()],
        &SCAN_FIELDS_10FPS,
    ));
    let error = missing.finish().expect_err("缺帧应失败");
    assert_eq!(error, SegmentError::FrameDeviation { frame_index: 1 });
    assert!(error.to_string().contains("第 2 帧"), "{error}");

    // 重复帧。
    let duplicate = feed_scan_owned(&scan_lines_with(
        vec![
            "0.000000".to_owned(),
            "0.000000".to_owned(),
            "0.100000".to_owned(),
        ],
        &SCAN_FIELDS_10FPS,
    ));
    assert_eq!(
        duplicate.finish(),
        Err(SegmentError::FrameDeviation { frame_index: 1 })
    );

    // 非数 PTS：NaN 排在首位（与上游 Double 排序一致），第 1 帧报错。
    let nan = feed_scan_owned(&scan_lines_with(
        vec![
            "0.000000".to_owned(),
            "not-a-number".to_owned(),
            "0.100000".to_owned(),
        ],
        &SCAN_FIELDS_10FPS,
    ));
    let error = nan.finish().expect_err("NaN 应失败");
    assert_eq!(error, SegmentError::FrameDeviation { frame_index: 0 });
    assert!(error.to_string().contains("第 1 帧"), "{error}");
    assert!(error.to_string().contains("请改用普通编码"), "{error}");

    // 漂移超过容差。
    let drift = feed_scan_owned(&scan_lines_with(
        vec!["0.000000".to_owned(), "0.101200".to_owned()],
        &SCAN_FIELDS_10FPS,
    ));
    assert_eq!(
        drift.finish(),
        Err(SegmentError::FrameDeviation { frame_index: 1 })
    );
}

#[test]
fn scan_rejects_bad_frame_rate_start_time_duration_and_empty_pts() {
    let valid_pts = || vec!["0.000000".to_owned(), "0.100000".to_owned()];

    for rate in [
        "r_frame_rate=",
        "r_frame_rate=10",
        "r_frame_rate=0/1",
        "r_frame_rate=-10/1",
        "r_frame_rate=10/0",
        "r_frame_rate=10/-1",
        "r_frame_rate=10/1/2",
        "r_frame_rate=a/1",
        "r_frame_rate=10/b",
    ] {
        let lines = scan_lines_with(valid_pts(), &[rate, "start_time=0", "duration=1"]);
        assert_eq!(
            feed_scan_owned(&lines).finish(),
            Err(SegmentError::ScanPrecondition),
            "帧率 {rate} 应拒绝"
        );
    }

    for start in [
        "start_time=",
        "start_time=0.001",
        "start_time=-0.000001",
        "start_time=abc",
        "start_time=NaN",
        "start_time=Infinity",
    ] {
        let lines = scan_lines_with(valid_pts(), &["r_frame_rate=10/1", start, "duration=1"]);
        assert_eq!(
            feed_scan_owned(&lines).finish(),
            Err(SegmentError::ScanPrecondition),
            "起始时间 {start} 应拒绝"
        );
    }
    // 缺失 start_time。
    let lines = scan_lines_with(valid_pts(), &["r_frame_rate=10/1", "duration=1"]);
    assert_eq!(
        feed_scan_owned(&lines).finish(),
        Err(SegmentError::ScanPrecondition)
    );

    for duration in [
        "duration=",
        "duration=0",
        "duration=-1",
        "duration=abc",
        "duration=NaN",
        "duration=Infinity",
        "duration=1e12",
    ] {
        let lines = scan_lines_with(
            valid_pts(),
            &["r_frame_rate=10/1", "start_time=0", duration],
        );
        assert_eq!(
            feed_scan_owned(&lines).finish(),
            Err(SegmentError::ScanPrecondition),
            "时长 {duration} 应拒绝"
        );
    }

    // 无 PTS。
    let lines = scan_lines_with(Vec::new(), &SCAN_FIELDS_10FPS);
    assert_eq!(
        feed_scan_owned(&lines).finish(),
        Err(SegmentError::ScanPrecondition)
    );

    // -0.0 视为 0；缺失字段行与非 key=value 行忽略。
    let lines = scan_lines_with(
        valid_pts(),
        &[
            "noise line without equals",
            "r_frame_rate= 10 / 1 ",
            "start_time=-0.000000",
            "duration=1",
            "duration=1.0",
        ],
    );
    assert!(feed_scan_owned(&lines).finish().is_ok());

    // 后者覆盖前者：duration 被覆盖为 0 后拒绝。
    let lines = scan_lines_with(
        valid_pts(),
        &[
            "r_frame_rate=10/1",
            "start_time=0",
            "duration=1",
            "duration=0",
        ],
    );
    assert_eq!(
        feed_scan_owned(&lines).finish(),
        Err(SegmentError::ScanPrecondition)
    );

    let message = SegmentError::ScanPrecondition.to_string();
    assert!(
        message.contains("时长") && message.contains("帧率"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// 校验解析
// ---------------------------------------------------------------------------

fn validate_index() -> SegmentIndex {
    SegmentIndex {
        numerator: 10,
        denominator: 1,
        total_frames: 5,
        duration_seconds: 0.5,
        codec_header: None,
        checksums: Vec::new(),
    }
}

fn feed_validate(lines: &[&str]) -> ValidateAccumulator {
    let mut accumulator = ValidateAccumulator::default();
    for line in lines {
        accumulator.feed(line);
    }
    accumulator
}

const VALIDATE_10FPS_LINES: [&str; 7] = [
    "pts=0",
    "pts=3",
    "pts=1",
    "pts=2",
    "pts=4",
    "time_base=1/10",
    "extradata_hash=SHA256:aaa",
];

#[test]
fn validate_accepts_unique_ticks_in_any_order_and_records_first_header() {
    let index = validate_index();
    let header = feed_validate(&VALIDATE_10FPS_LINES)
        .finish(5, &index)
        .expect("合法分段校验");
    assert_eq!(header, "extradata_hash=SHA256:aaa");

    let mut with_header = index.clone();
    with_header.codec_header = Some("extradata_hash=SHA256:aaa".to_owned());
    assert_eq!(
        feed_validate(&VALIDATE_10FPS_LINES)
            .finish(5, &with_header)
            .expect("相同编码头"),
        "extradata_hash=SHA256:aaa"
    );

    let mut different = index.clone();
    different.codec_header = Some("extradata_hash=SHA256:bbb".to_owned());
    assert_eq!(
        feed_validate(&VALIDATE_10FPS_LINES).finish(5, &different),
        Err(SegmentError::CodecHeader)
    );
    let mut empty_existing = index.clone();
    empty_existing.codec_header = Some(String::new());
    assert_eq!(
        feed_validate(&VALIDATE_10FPS_LINES).finish(5, &empty_existing),
        Err(SegmentError::CodecHeader)
    );
}

#[test]
fn validate_requires_non_empty_extradata_header() {
    let index = validate_index();
    let without_header: Vec<&str> = VALIDATE_10FPS_LINES[..5]
        .iter()
        .copied()
        .chain(["time_base=1/10"])
        .collect();
    assert_eq!(
        feed_validate(&without_header).finish(5, &index),
        Err(SegmentError::CodecHeader)
    );
    assert!(
        SegmentError::CodecHeader
            .to_string()
            .contains("编码头缺失或不一致")
    );
}

#[test]
fn validate_rejects_bad_ticks_count_timebase_and_reports_count() {
    let index = validate_index();

    for bad_tick in ["pts=abc", "pts=-1", "pts="] {
        let mut lines = vec![bad_tick, "pts=1", "pts=2", "pts=3", "pts=4"];
        lines.extend(["time_base=1/10", "extradata_hash=SHA256:aaa"]);
        let error = feed_validate(&lines).finish(5, &index).expect_err(bad_tick);
        assert_eq!(
            error,
            SegmentError::TimelineMismatch {
                count: 4,
                expected: 5
            },
            "{bad_tick}"
        );
        assert!(error.to_string().contains("4/5"), "{error}");
    }

    // 不可被分母整除的 tick。
    let base_2997 = SegmentIndex {
        numerator: 30_000,
        denominator: 1001,
        total_frames: 1,
        duration_seconds: 0.1,
        codec_header: None,
        checksums: Vec::new(),
    };
    let not_divisible =
        feed_validate(&["pts=1000", "time_base=1/30000", "extradata_hash=SHA256:aaa"]);
    let error = not_divisible.finish(1, &base_2997).expect_err("不整除");
    assert_eq!(
        error,
        SegmentError::TimelineMismatch {
            count: 0,
            expected: 1
        }
    );

    // tick 越界。
    let out_of_range = feed_validate(&[
        "pts=0",
        "pts=1",
        "pts=2",
        "time_base=1/10",
        "extradata_hash=SHA256:aaa",
    ]);
    let error = out_of_range.finish(2, &index).expect_err("越界");
    assert_eq!(
        error,
        SegmentError::TimelineMismatch {
            count: 2,
            expected: 2
        }
    );

    // 重复 tick。
    let duplicate = feed_validate(&[
        "pts=0",
        "pts=1",
        "pts=1",
        "pts=2",
        "time_base=1/10",
        "extradata_hash=SHA256:aaa",
    ]);
    assert_eq!(
        duplicate.finish(3, &index),
        Err(SegmentError::TimelineMismatch {
            count: 3,
            expected: 3
        })
    );

    // 数量不足。
    let missing = feed_validate(&[
        "pts=0",
        "pts=1",
        "pts=2",
        "pts=3",
        "time_base=1/10",
        "extradata_hash=SHA256:aaa",
    ]);
    let error = missing.finish(5, &index).expect_err("数量不足");
    assert_eq!(
        error,
        SegmentError::TimelineMismatch {
            count: 4,
            expected: 5
        }
    );
    assert!(error.to_string().contains("4/5"), "{error}");
    assert!(error.to_string().contains("拒绝合并"), "{error}");

    // 时基不匹配 / 缺失。
    for timebase in ["time_base=1/100", "time_base=1/10 ", ""] {
        let mut lines = vec!["pts=0", "pts=1", "pts=2", "pts=3", "pts=4"];
        if !timebase.is_empty() {
            lines.push(timebase);
        }
        lines.push("extradata_hash=SHA256:aaa");
        let error = feed_validate(&lines).finish(5, &index).expect_err(timebase);
        assert_eq!(
            error,
            SegmentError::TimelineMismatch {
                count: 5,
                expected: 5
            },
            "时基 {timebase:?}"
        );
    }
}

#[test]
fn validate_checks_timeline_before_header_and_rejects_zero_denominator() {
    let index = validate_index();
    // 缺编码头但时间轴也错 → 时间轴错误优先。
    let error = feed_validate(&["pts=0", "pts=1", "pts=2", "pts=3", "pts=4"])
        .finish(5, &index)
        .expect_err("缺时基与编码头");
    assert!(matches!(error, SegmentError::TimelineMismatch { .. }));

    let mut zero_denominator = validate_index();
    zero_denominator.denominator = 0;
    assert_eq!(
        feed_validate(&VALIDATE_10FPS_LINES).finish(5, &zero_denominator),
        Err(SegmentError::InvalidIndex)
    );

    // pts 允许前导空白与正号（与整数解析一致）。
    let with_spaces = feed_validate(&[
        "pts= 0",
        "pts= +1",
        "pts=2",
        "pts=3",
        "pts=4",
        "time_base=1/10",
        "extradata_hash=SHA256:aaa",
    ]);
    assert!(with_spaces.finish(5, &index).is_ok());
}

// ---------------------------------------------------------------------------
// 检查点键 / 目录
// ---------------------------------------------------------------------------

fn key_preset() -> PresetV6 {
    let mut preset = PresetV6::default();
    preset.output_container = ".mp4".to_owned();
    preset.video_encoder_codec = "libx264".to_owned();
    preset.video_segment_minutes = 10;
    preset.output_dir = "/output".to_owned();
    preset
}

fn base_inputs(preset: &PresetV6) -> CheckpointKeyInputs<'_> {
    CheckpointKeyInputs {
        version: 1,
        task_id: "0123456789abcdef0123456789abcdef",
        input_path: "/media/输入 文件.mp4",
        input_size: 1_234_567,
        input_mtime_utc_ns: 1_700_000_000_000_000_000,
        preset,
        ffmpeg_path: "/usr/bin/ffmpeg",
        ffmpeg_mtime_utc_ns: 1_700_000_000_000_000_001,
    }
}

#[test]
fn checkpoint_key_changes_for_every_key_input() {
    let preset = key_preset();
    let base = checkpoint_key(&base_inputs(&preset));

    let mut version = base_inputs(&preset);
    version.version = 2;
    assert_ne!(checkpoint_key(&version), base, "版本变化");

    let mut task = base_inputs(&preset);
    task.task_id = "ffffffffffffffffffffffffffffffff";
    assert_ne!(checkpoint_key(&task), base, "任务 ID 变化");

    let mut input = base_inputs(&preset);
    input.input_path = "/media/另一个.mp4";
    assert_ne!(checkpoint_key(&input), base, "输入路径变化");

    let mut size = base_inputs(&preset);
    size.input_size += 1;
    assert_ne!(checkpoint_key(&size), base, "输入大小变化");

    let mut mtime = base_inputs(&preset);
    mtime.input_mtime_utc_ns += 1;
    assert_ne!(checkpoint_key(&mtime), base, "输入 mtime 变化");

    let mut ffmpeg = base_inputs(&preset);
    ffmpeg.ffmpeg_path = "/opt/ffmpeg/bin/ffmpeg";
    assert_ne!(checkpoint_key(&ffmpeg), base, "FFmpeg 路径变化");

    let mut ffmpeg_mtime = base_inputs(&preset);
    ffmpeg_mtime.ffmpeg_mtime_utc_ns -= 1;
    assert_ne!(checkpoint_key(&ffmpeg_mtime), base, "FFmpeg mtime 变化");
}

#[test]
fn checkpoint_key_changes_for_persisted_preset_fields() {
    let preset = key_preset();
    let base = checkpoint_key(&base_inputs(&preset));

    let mutations: [fn(&mut PresetV6); 7] = [
        |p| p.output_container = ".mkv".to_owned(),
        |p| p.video_encoder_codec = "libx265".to_owned(),
        |p| p.video_segment_minutes = 20,
        |p| p.video_segment_min_minutes = 10,
        |p| p.audio_bitrate = "192k".to_owned(),
        |p| p.output_dir = "/另一个输出".to_owned(),
        |p| p.preset_note = "改备注".to_owned(),
    ];
    for (index, mutate) in mutations.iter().enumerate() {
        let mut changed = preset.clone();
        mutate(&mut changed);
        assert_ne!(
            checkpoint_key(&base_inputs(&changed)),
            base,
            "持久化字段 #{index} 变化应改变键"
        );
    }
}

#[test]
fn checkpoint_key_ignores_extra_runtime_fields_and_filter_instance_ids() {
    let preset = key_preset();
    let base = checkpoint_key(&base_inputs(&preset));

    let mut with_extra = preset.clone();
    with_extra
        .extra
        .insert("未来未知字段".to_owned(), serde_json::json!({"x": 1}));
    with_extra.extra_save_output_location = true;
    with_extra.runtime_use_output_location = true;
    assert_eq!(
        checkpoint_key(&base_inputs(&with_extra)),
        base,
        "extra 与运行时字段不参与键"
    );

    let mut first = preset.clone();
    first.filter_order.push(custom_filter_item());
    let second = {
        let mut second = preset.clone();
        second.filter_order.push(custom_filter_item());
        second
    };
    let first_key = checkpoint_key(&base_inputs(&first));
    let second_key = checkpoint_key(&base_inputs(&second));
    assert_eq!(first_key, second_key, "随机实例 ID 不参与键");

    let mut changed_instance = first.clone();
    changed_instance.filter_order[0].instance_id = "ffffffffffffffffffffffffffffffff".to_owned();
    assert_eq!(
        checkpoint_key(&base_inputs(&changed_instance)),
        first_key,
        "显式修改实例 ID 不改变键"
    );

    let mut changed_content = first.clone();
    changed_content.filter_order[0].custom_filter_content = "vflip".to_owned();
    assert_ne!(
        checkpoint_key(&base_inputs(&changed_content)),
        first_key,
        "滤镜内容属于持久化字段，应改变键"
    );
}

#[test]
fn checkpoint_key_is_stable_for_fixed_inputs() {
    let preset = key_preset();
    let first = checkpoint_key(&base_inputs(&preset));
    let second = checkpoint_key(&base_inputs(&preset));
    assert_eq!(first, second);
    let hex: String = first.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        hex, "72a40ee617c77d741ecfa97e022841332271fa146dc1810d84c447285c29c0b5",
        "固定输入的检查点键必须跨平台/跨运行稳定；格式变化需升级键版本号"
    );
}

#[test]
fn checkpoint_dir_uses_parent_and_32_uppercase_hex_chars() {
    let key = [0xABu8; 32];
    let output = std::env::temp_dir().join("out").join("out.mp4");
    let dir = checkpoint_dir(&output, &key);
    assert_eq!(
        dir,
        std::env::temp_dir()
            .join("out")
            .join(".3fui-ABABABABABABABABABABABABABABABAB")
    );
    let name = dir.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with(".3fui-"));
    let suffix = &name[".3fui-".len()..];
    assert_eq!(suffix.len(), 32);
    assert!(
        suffix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    );

    // 目录只取决于父目录与键，与输出文件名无关。
    let other_name = output.with_file_name("另一个输出.mkv");
    assert_eq!(checkpoint_dir(&other_name, &key), dir);
    let other_dir = checkpoint_dir(&std::env::temp_dir().join("other").join("out.mp4"), &key);
    assert_ne!(other_dir, dir);

    let zeros = [0u8; 32];
    let zeros_dir = checkpoint_dir(&output, &zeros);
    assert!(
        zeros_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".3fui-00000000000000000000000000000000")
    );
}

// ---------------------------------------------------------------------------
// path_abs_lexical
// ---------------------------------------------------------------------------

#[test]
fn path_abs_lexical_resolves_dots_and_parents_without_touching_filesystem() {
    let base = std::env::temp_dir();

    let mixed = base.join("a").join(".").join("b").join("..").join("c");
    assert_eq!(
        path_abs_lexical(&mixed).expect("绝对路径规范化"),
        base.join("a").join("c")
    );

    let missing = base.join("不存在目录").join("..").join("目标");
    assert_eq!(
        path_abs_lexical(&missing).expect("不存在的路径也可规范化"),
        base.join("目标")
    );

    let current = std::env::current_dir().expect("当前目录");
    let relative = std::path::Path::new("a")
        .join(".")
        .join("b")
        .join("..")
        .join("c");
    assert_eq!(
        path_abs_lexical(&relative).expect("相对路径规范化"),
        current.join("a").join("c")
    );
    assert_eq!(
        path_abs_lexical(std::path::Path::new(".")).expect("当前目录"),
        path_abs_lexical(&current).expect("当前目录规范化")
    );

    // 越出根后保持在根。
    let mut root = base.clone();
    while let Some(parent) = root.parent() {
        root = parent.to_path_buf();
    }
    let above_root = root.join("..").join("..");
    let resolved = path_abs_lexical(&above_root).expect("越过根");
    assert!(resolved.is_absolute());
    assert_eq!(path_abs_lexical(&resolved).expect("幂等"), resolved);
    assert_eq!(resolved, root);
}

#[cfg(unix)]
#[test]
fn path_abs_lexical_does_not_resolve_symlinks() {
    use std::os::unix::fs::symlink;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("时间")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-seg-path-{}-{nanos}",
        std::process::id()
    ));
    let real = root.join("real");
    std::fs::create_dir_all(&real).expect("创建临时目录");
    symlink(&real, root.join("link")).expect("创建符号链接");

    let through_link = root.join("link").join("file.mp4");
    let resolved = path_abs_lexical(&through_link).expect("符号链接路径");
    assert_eq!(resolved, through_link, "不得解析符号链接");
    assert!(
        resolved.to_string_lossy().contains("link"),
        "应保留 link 分量：{resolved:?}"
    );
    assert!(!resolved.to_string_lossy().contains("real"));

    std::fs::remove_dir_all(&root).ok();
}
