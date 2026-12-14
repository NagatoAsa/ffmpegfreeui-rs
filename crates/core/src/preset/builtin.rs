//! 12 个开发者内置预设（x264 于 3FUI 6.6.x 拆分为 8bit/10bit）。
//!
//! 数据逐字段取自 3FUI `开发者内置预设_v6.vb`（6.6.6），名称/备注/关键参数逐字符一致。
//! 3FUI 在构造 `预设项` 时对每个内置预设执行 `初始化空集合`，因此这里同样在构造后调用
//! [`normalize`]，返回的预设可直接用于命令生成或复制到用户预设。
//!
//! 内置预设只读：UI 复制到用户预设时用 `preset.clone()` 即可（[`PresetV6`] 实现了 `Clone`）。

use super::normalize::normalize;
use super::{MetadataOption, PresetV6, QualityControlMode, VideoEncoderType};

/// 返回全部 12 个内置预设（顺序与 3FUI 预设管理页一致）。
pub fn builtin_presets() -> Vec<(&'static str, PresetV6)> {
    vec![
        ("RTX50 AV1", preset_rtx50_av1()),
        ("RTX50 AV1 UHQ 超压 V2", preset_rtx50_av1_uhq_ex()),
        (
            "NV SDK 13.1 AV1 层次化B帧树",
            preset_nv_sdk131_av1_hierarchical_bframes(),
        ),
        ("RTX50 HEVC UHQ", preset_rtx50_hevc_uhq()),
        ("SVT-AV1-HDR 适用平衡点", preset_svt_av1_hdr_crf36()),
        ("x265 默认推荐最终压制方案", preset_x265_slow()),
        ("x264 最终压制 8bit 兼容", preset_x264_slower_8bit()),
        ("x264 最终压制 10bit", preset_x264_slower_10bit()),
        ("FDK AAC 压制音频到 M4A", preset_m4a_hd_audio()),
        ("AVIF 高压缩图片 AOM AV1", preset_avif_aom_av1()),
        ("JPEG XL 高压缩图片", preset_jxl_jpeg_xl()),
        ("Windows 标准多尺寸 ICO 图标", preset_windows_ico()),
    ]
}

/// 3FUI 内置预设「RTX50 AV1」。
fn preset_rtx50_av1() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "老黄 AV1 常规模式标准答案，最推荐 RTX50 全系使用。此预设仅包含视频参数！"
            .to_owned(),
        decode_decoder: "cuda".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "AV1".to_owned(),
        video_encoder_codec: "av1_nvenc".to_owned(),
        video_encoder_preset: "p7".to_owned(),
        video_quality_control_mode: QualityControlMode::Vbr,
        video_quality_param_name: "cq".to_owned(),
        video_quality_value: "36".to_owned(),
        color_pixel_format: "p010le".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「RTX50 AV1 UHQ 超压 V2」。
fn preset_rtx50_av1_uhq_ex() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "老黄 AV1 UHQ + 复杂度全开，个人存储用显卡压片最优解，50系戈门御用参数，最推荐 RTX50 全系使用。注意对于画面细节巨量的场景请自行按照需求缩小质量值。此预设仅包含视频参数！".to_owned(),
        decode_decoder: "cuda".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "AV1".to_owned(),
        video_encoder_codec: "av1_nvenc".to_owned(),
        video_encoder_preset: "p7".to_owned(),
        video_encoder_tune: "uhq".to_owned(),
        video_quality_control_mode: QualityControlMode::Vbr,
        video_quality_param_name: "cq".to_owned(),
        video_quality_value: "38".to_owned(),
        video_quality_advanced_params:
            "-multipass fullres -lookahead_level 15 -rc-lookahead 51 -spatial-aq 1 -temporal-aq 1 -aq-strength 15 -tf_level -1".to_owned(),
        color_pixel_format: "p010le".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「NV SDK 13.1 AV1 层次化B帧树」。
fn preset_nv_sdk131_av1_hierarchical_bframes() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note:
            "从 FFmpeg 9.0 开始支持，需要更新到带 SDK 13.1 的驱动，也就是 610 及之后的版本，当然每代显卡收益不一样，老卡可能无法使用。这个 AV1 hierarchical B-frame 的压缩度实际上打不赢 UHQ，还与 UHQ、前瞻帧、内部多遍分析 不兼容，如果你追求画质就不要用这个模式去压制，UHQ 依旧是版本答案。但它有一个更好的用途，比如只在手机这种小屏幕便携设备上观看，层次化B帧树开cq36 相较于 UHQ开cq38 能够将体积进一步降低约 30%，对于这类场景来说是非常高的收益。同时由于B帧增多，解码开销更大，强烈推荐带有AV1解码支持的芯片的设备。此预设仅包含视频参数！".to_owned(),
        decode_decoder: "cuda".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "AV1".to_owned(),
        video_encoder_codec: "av1_nvenc".to_owned(),
        video_encoder_preset: "p7".to_owned(),
        video_encoder_tune: "hq".to_owned(),
        video_quality_control_mode: QualityControlMode::Vbr,
        video_quality_param_name: "cq".to_owned(),
        video_quality_value: "36".to_owned(),
        video_quality_advanced_params: "-rc-lookahead 0 -multipass disabled -bf 31 -b_ref_mode hierarchical".to_owned(),
        color_pixel_format: "p010le".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「RTX50 HEVC UHQ」。
fn preset_rtx50_hevc_uhq() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "老黄 HEVC UHQ 满分答案，最推荐 RTX50 全系使用，压缩度大概能摸到 x265 medium 水平。此预设仅包含视频参数！".to_owned(),
        decode_decoder: "cuda".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "H.265/HEVC".to_owned(),
        video_encoder_codec: "hevc_nvenc".to_owned(),
        video_encoder_preset: "p7".to_owned(),
        video_encoder_tune: "uhq".to_owned(),
        video_quality_control_mode: QualityControlMode::Vbr,
        video_quality_param_name: "cq".to_owned(),
        video_quality_value: "28".to_owned(),
        color_pixel_format: "p010le".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「SVT-AV1-HDR 适用平衡点」。
fn preset_svt_av1_hdr_crf36() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "CPU 压制 AV1 推荐策略，注意在编码高分辨率视频时会占用大量内存，4K 通常建议 32GB 及以上内存条。此预设仅包含视频参数！".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "AV1".to_owned(),
        video_encoder_codec: "libsvtav1".to_owned(),
        video_encoder_preset: "6".to_owned(),
        video_quality_control_mode: QualityControlMode::Crf,
        video_quality_param_name: "crf".to_owned(),
        video_quality_value: "38".to_owned(),
        video_quality_advanced_params:
            "-svtav1-params tune=0:keyint=321:enable-variance-boost=1:variance-boost-strength=1:film-grain=5:sharpness=1:ac-bias=1:lp=4".to_owned(),
        color_pixel_format: "yuv420p10le".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「x265 默认推荐最终压制方案」。
fn preset_x265_slow() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "x265 默认推荐质量，选用 slow 预设可直接作为普通人的最终压制方案。注意对于画面细节巨量的场景请自行按照需求缩小质量值。此预设仅包含视频参数！".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "H.265/HEVC".to_owned(),
        video_encoder_codec: "libx265".to_owned(),
        video_encoder_preset: "slow".to_owned(),
        video_quality_control_mode: QualityControlMode::Crf,
        video_quality_param_name: "crf".to_owned(),
        video_quality_value: "24".to_owned(),
        color_pixel_format: "yuv420p10le".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「x264 最终压制 8bit 兼容」。
fn preset_x264_slower_8bit() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "x264 默认推荐质量，考虑到 264 较为过时，所以选用 slower 预设。注意对于画面细节巨量的场景请自行按照需求缩小质量值。此预设仅包含视频参数！".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "H.264/AVC".to_owned(),
        video_encoder_codec: "libx264".to_owned(),
        video_encoder_preset: "slower".to_owned(),
        video_quality_control_mode: QualityControlMode::Crf,
        video_quality_param_name: "crf".to_owned(),
        video_quality_value: "23".to_owned(),
        color_pixel_format: "yuv420p".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「x264 最终压制 10bit」。
fn preset_x264_slower_10bit() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "264 的 10bit 在 PC 以外的设备上几乎不支持，如果要在非常规电脑上播放则不要选择此 10bit。此预设仅包含视频参数！".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "H.264/AVC".to_owned(),
        video_encoder_codec: "libx264".to_owned(),
        video_encoder_preset: "slower".to_owned(),
        video_quality_control_mode: QualityControlMode::Crf,
        video_quality_param_name: "crf".to_owned(),
        video_quality_value: "23".to_owned(),
        color_pixel_format: "yuv420p10le".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「FDK AAC 压制音频到 M4A」。
fn preset_m4a_hd_audio() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note:
            "在找全能音乐压制方案？别看了就这个！三个愿望一次满足：接近无损的质量 + 小体积 + 元数据支持（歌曲信息以及专辑图等）。代价是你需要去找个自编译带 FDK AAC 的 ffmpeg，而且好像只支持 16 位深，反正听歌是足够了。".to_owned(),
        output_container: ".m4a".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "复制流".to_owned(),
        video_encoder_codec: "copy".to_owned(),
        audio_encoder_id: "aac.fdk".to_owned(),
        audio_quality_param_name: "-vbr".to_owned(),
        audio_quality_value: "5".to_owned(),
        metadata_option: MetadataOption::Keep,
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「AVIF 高压缩图片 AOM AV1」。
fn preset_avif_aom_av1() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note:
            "AVIF 是将 AV1 用于图片的超高压缩图，非常适合用它来压制你那巨量不再需要后期的图片，crf18 基本上能稳定卡 VMAF ≈ 96，如果实在追求质量可以自己改 crf12。其他几个 AV1 编码器也可以输出到 AVIF 图片，如有需要可以自行研究，这里只收录 AOM 预设，都压图片了也不差那点时间了。如果压出来色彩错误，例如变红变蓝变绿，去色彩管理里设置一下像素格式。".to_owned(),
        output_container: ".avif".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "AV1".to_owned(),
        video_encoder_codec: "libaom-av1".to_owned(),
        video_encoder_preset: "1".to_owned(),
        video_quality_control_mode: QualityControlMode::Crf,
        video_quality_param_name: "crf".to_owned(),
        video_quality_value: "18".to_owned(),
        video_quality_advanced_params: "-still-picture 1 -row-mt 1".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「JPEG XL 高压缩图片」。
fn preset_jxl_jpeg_xl() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note: "JPEG-XL 简称 JXL 是新一代超高压缩图，非常适合用它来达到视觉无损的超小体积压制，也支持 无损模式 和 HDR，虽然在体积上比 AVIF 稍大，但 JXL 的细节保留更出色，有损压缩能真正做到视觉无损。".to_owned(),
        output_container: ".jxl".to_owned(),
        video_encoder_type: VideoEncoderType::Image,
        video_encoder_category: "JPEG XL".to_owned(),
        video_encoder_codec: "libjxl".to_owned(),
        video_encoder_image_quality: "1".to_owned(),
        video_encoder_preset: "9".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 3FUI 内置预设「Windows 标准多尺寸 ICO 图标」。
fn preset_windows_ico() -> PresetV6 {
    let mut preset = PresetV6 {
        preset_note:
            "从一张图片生成符合 Windows 使用习惯的多尺寸 ICO，内含 16、24、32、48、64、128、256 七个尺寸。小尺寸使用 BMP + BGRA 保留透明通道，256 尺寸使用 PNG + RGBA 压缩体积；非正方形输入会等比缩放并透明补边。".to_owned(),
        output_container: ".ico".to_owned(),
        custom_full_command:
            "-hide_banner -y -i \"<InputFile>\" -filter_complex \"[0:v]split=7[s16][s24][s32][s48][s64][s128][s256];[s16]scale=w=16:h=16:force_original_aspect_ratio=decrease:flags=lanczos,pad=16:16:(ow-iw)/2:(oh-ih)/2:color=black@0,format=bgra[v16];[s24]scale=w=24:h=24:force_original_aspect_ratio=decrease:flags=lanczos,pad=24:24:(ow-iw)/2:(oh-ih)/2:color=black@0,format=bgra[v24];[s32]scale=w=32:h=32:force_original_aspect_ratio=decrease:flags=lanczos,pad=32:32:(ow-iw)/2:(oh-ih)/2:color=black@0,format=bgra[v32];[s48]scale=w=48:h=48:force_original_aspect_ratio=decrease:flags=lanczos,pad=48:48:(ow-iw)/2:(oh-ih)/2:color=black@0,format=bgra[v48];[s64]scale=w=64:h=64:force_original_aspect_ratio=decrease:flags=lanczos,pad=64:64:(ow-iw)/2:(oh-ih)/2:color=black@0,format=bgra[v64];[s128]scale=w=128:h=128:force_original_aspect_ratio=decrease:flags=lanczos,pad=128:128:(ow-iw)/2:(oh-ih)/2:color=black@0,format=bgra[v128];[s256]scale=w=256:h=256:force_original_aspect_ratio=decrease:flags=lanczos,pad=256:256:(ow-iw)/2:(oh-ih)/2:color=black@0,format=rgba[v256]\" -map \"[v16]\" -map \"[v24]\" -map \"[v32]\" -map \"[v48]\" -map \"[v64]\" -map \"[v128]\" -map \"[v256]\" -frames:v 1 -c:v:0 bmp -c:v:1 bmp -c:v:2 bmp -c:v:3 bmp -c:v:4 bmp -c:v:5 bmp -c:v:6 png -f ico \"<OutputFile>\"".to_owned(),
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::{
        AutoNamingOption, FilterIdentifier, MetadataOption, QualityControlMode, VideoEncoderType,
    };

    const EXPECTED_NAMES: [&str; 12] = [
        "RTX50 AV1",
        "RTX50 AV1 UHQ 超压 V2",
        "NV SDK 13.1 AV1 层次化B帧树",
        "RTX50 HEVC UHQ",
        "SVT-AV1-HDR 适用平衡点",
        "x265 默认推荐最终压制方案",
        "x264 最终压制 8bit 兼容",
        "x264 最终压制 10bit",
        "FDK AAC 压制音频到 M4A",
        "AVIF 高压缩图片 AOM AV1",
        "JPEG XL 高压缩图片",
        "Windows 标准多尺寸 ICO 图标",
    ];

    fn find(name: &str) -> PresetV6 {
        builtin_presets()
            .into_iter()
            .find(|(preset_name, _)| *preset_name == name)
            .map(|(_, preset)| preset)
            .unwrap_or_else(|| panic!("缺少内置预设 {name}"))
    }

    #[test]
    fn builtin_presets_returns_twelve_presets() {
        let presets = builtin_presets();
        assert_eq!(presets.len(), 12);
        assert_eq!(
            presets.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            EXPECTED_NAMES.to_vec()
        );
        for (name, preset) in &presets {
            assert!(!preset.preset_note.trim().is_empty(), "{name} 缺少备注");
            // 与 VB 预设项构造一致：内置预设已执行 初始化空集合
            let mut again = preset.clone();
            normalize(&mut again);
            assert_eq!(&again, preset, "{name} 未处于规范化状态");
        }
    }

    #[test]
    fn builtin_video_presets_match_3fui() {
        let rtx50_av1 = find("RTX50 AV1");
        assert_eq!(rtx50_av1.decode_decoder, "cuda");
        assert_eq!(rtx50_av1.video_encoder_type, VideoEncoderType::Video);
        assert_eq!(rtx50_av1.video_encoder_category, "AV1");
        assert_eq!(rtx50_av1.video_encoder_codec, "av1_nvenc");
        assert_eq!(rtx50_av1.video_encoder_preset, "p7");
        assert_eq!(
            rtx50_av1.video_quality_control_mode,
            QualityControlMode::Vbr
        );
        assert_eq!(rtx50_av1.video_quality_param_name, "cq");
        assert_eq!(rtx50_av1.video_quality_value, "36");
        assert_eq!(rtx50_av1.color_pixel_format, "p010le");
        // 内置预设只设置视频参数：默认自动命名等仍是 VB 默认值
        assert_eq!(
            rtx50_av1.auto_naming_option,
            AutoNamingOption::AppendIncrementTimestamp
        );
        assert!(
            rtx50_av1.filter_order.is_empty(),
            "无滤镜配置时排序系统应为空"
        );

        let uhq = find("RTX50 AV1 UHQ 超压 V2");
        assert_eq!(uhq.video_encoder_tune, "uhq");
        assert_eq!(uhq.video_quality_value, "38");
        assert!(
            uhq.video_quality_advanced_params
                .contains("-multipass fullres -lookahead_level 15")
        );

        let hierarchical = find("NV SDK 13.1 AV1 层次化B帧树");
        assert_eq!(hierarchical.video_encoder_tune, "hq");
        assert_eq!(hierarchical.video_quality_value, "36");
        assert_eq!(
            hierarchical.video_quality_advanced_params,
            "-rc-lookahead 0 -multipass disabled -bf 31 -b_ref_mode hierarchical"
        );

        let hevc = find("RTX50 HEVC UHQ");
        assert_eq!(hevc.video_encoder_category, "H.265/HEVC");
        assert_eq!(hevc.video_encoder_codec, "hevc_nvenc");
        assert_eq!(hevc.video_encoder_tune, "uhq");
        assert_eq!(hevc.video_quality_value, "28");

        let svt = find("SVT-AV1-HDR 适用平衡点");
        assert_eq!(svt.video_encoder_codec, "libsvtav1");
        assert_eq!(svt.video_encoder_preset, "6");
        assert_eq!(svt.video_quality_control_mode, QualityControlMode::Crf);
        assert_eq!(svt.video_quality_value, "38");
        assert!(
            svt.video_quality_advanced_params
                .starts_with("-svtav1-params tune=0:keyint=321")
        );
        assert_eq!(svt.color_pixel_format, "yuv420p10le");

        let x265 = find("x265 默认推荐最终压制方案");
        assert_eq!(x265.video_encoder_codec, "libx265");
        assert_eq!(x265.video_encoder_preset, "slow");
        assert_eq!(x265.video_quality_value, "24");
        assert_eq!(x265.color_pixel_format, "yuv420p10le");

        let x264_8bit = find("x264 最终压制 8bit 兼容");
        assert_eq!(x264_8bit.video_encoder_codec, "libx264");
        assert_eq!(x264_8bit.video_encoder_preset, "slower");
        assert_eq!(
            x264_8bit.video_quality_control_mode,
            QualityControlMode::Crf
        );
        assert_eq!(x264_8bit.video_quality_param_name, "crf");
        assert_eq!(x264_8bit.video_quality_value, "23");
        assert_eq!(x264_8bit.color_pixel_format, "yuv420p");
        assert_eq!(
            x264_8bit.preset_note,
            "x264 默认推荐质量，考虑到 264 较为过时，所以选用 slower 预设。注意对于画面细节巨量的场景请自行按照需求缩小质量值。此预设仅包含视频参数！"
        );

        let x264_10bit = find("x264 最终压制 10bit");
        assert_eq!(x264_10bit.video_encoder_codec, "libx264");
        assert_eq!(x264_10bit.video_encoder_preset, "slower");
        assert_eq!(x264_10bit.video_quality_value, "23");
        assert_eq!(x264_10bit.color_pixel_format, "yuv420p10le");
        assert_eq!(
            x264_10bit.preset_note,
            "264 的 10bit 在 PC 以外的设备上几乎不支持，如果要在非常规电脑上播放则不要选择此 10bit。此预设仅包含视频参数！"
        );
    }

    #[test]
    fn builtin_audio_image_and_ico_presets_match_3fui() {
        let fdk = find("FDK AAC 压制音频到 M4A");
        assert_eq!(fdk.output_container, ".m4a");
        assert_eq!(fdk.video_encoder_codec, "copy");
        assert_eq!(fdk.video_encoder_category, "复制流");
        assert_eq!(fdk.audio_encoder_id, "aac.fdk");
        assert_eq!(fdk.audio_quality_param_name, "-vbr");
        assert_eq!(fdk.audio_quality_value, "5");
        assert_eq!(fdk.metadata_option, MetadataOption::Keep);

        let avif = find("AVIF 高压缩图片 AOM AV1");
        assert_eq!(avif.output_container, ".avif");
        assert_eq!(avif.video_encoder_codec, "libaom-av1");
        assert_eq!(avif.video_encoder_preset, "1");
        assert_eq!(avif.video_quality_value, "18");
        assert_eq!(
            avif.video_quality_advanced_params,
            "-still-picture 1 -row-mt 1"
        );

        let jxl = find("JPEG XL 高压缩图片");
        assert_eq!(jxl.output_container, ".jxl");
        assert_eq!(jxl.video_encoder_type, VideoEncoderType::Image);
        assert_eq!(jxl.video_encoder_category, "JPEG XL");
        assert_eq!(jxl.video_encoder_codec, "libjxl");
        assert_eq!(jxl.video_encoder_image_quality, "1");
        assert_eq!(jxl.video_encoder_preset, "9");

        let ico = find("Windows 标准多尺寸 ICO 图标");
        assert_eq!(ico.output_container, ".ico");
        assert!(
            ico.custom_full_command
                .starts_with("-hide_banner -y -i \"<InputFile>\"")
        );
        assert_eq!(ico.custom_full_command.matches("split=7").count(), 1);
        assert!(
            ico.custom_full_command
                .contains("[0:v]split=7[s16][s24][s32][s48][s64][s128][s256]")
        );
        assert!(ico.custom_full_command.contains("-c:v:6 png"));
        assert!(ico.custom_full_command.ends_with("\"<OutputFile>\""));
        // 「完全自己写」预设不参与滤镜排序规范化
        assert!(
            !ico.filter_order
                .iter()
                .any(|item| item.filter_identifier == FilterIdentifier::Unset)
        );
    }
}
