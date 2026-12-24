//! FFmpeg 功能模型与功能解析表测试。

use std::path::PathBuf;

use ffmpegfreeui_rs_core::ffmpeg::{
    ALL_FFMPEG_FEATURES, FeaturePrograms, FeatureProgramsTable, FfmpegComponent, FfmpegFeature,
};

#[test]
fn ffmpeg_feature_order_and_required_components() {
    // 8 个功能的顺序固定，与上游 `FFmpeg功能_v6` 一致。
    assert_eq!(
        ALL_FFMPEG_FEATURES,
        [
            FfmpegFeature::PrimaryEncode,
            FfmpegFeature::MediaInfo,
            FfmpegFeature::DebugPlayer,
            FfmpegFeature::Concat,
            FfmpegFeature::Mux,
            FfmpegFeature::Extract,
            FfmpegFeature::Quality,
            FfmpegFeature::Bitrate,
        ]
    );
    assert_eq!(FfmpegFeature::default(), FfmpegFeature::PrimaryEncode);

    for (index, feature) in ALL_FFMPEG_FEATURES.iter().copied().enumerate() {
        assert_eq!(feature as usize, index, "判别值应为 0..=7");
        assert_eq!(FfmpegFeature::from_id(feature.id()), Some(feature));
        assert_eq!(
            FfmpegFeature::from_3fui_name(feature.title()),
            Some(feature)
        );
        assert_eq!(
            FfmpegFeature::from_3fui_name(feature.to_3fui_name()),
            Some(feature)
        );
        assert_eq!(feature.to_3fui_name(), feature.title());
    }
    // 两种查找入口互不混用：id 只接受稳定英文键，from_3fui_name 只接受中文枚举名。
    assert_eq!(FfmpegFeature::from_id("unknown"), None);
    assert_eq!(FfmpegFeature::from_id("主要编码任务"), None);
    assert_eq!(FfmpegFeature::from_3fui_name("primary_encode"), None);
    assert_eq!(FfmpegFeature::from_3fui_name("未知功能"), None);

    let expected: [(FfmpegFeature, &str, &str, &[FfmpegComponent]); 8] = [
        (
            FfmpegFeature::PrimaryEncode,
            "primary_encode",
            "主要编码任务",
            &[FfmpegComponent::Ffmpeg],
        ),
        (
            FfmpegFeature::MediaInfo,
            "media_info",
            "媒体信息",
            &[FfmpegComponent::Ffprobe],
        ),
        (
            FfmpegFeature::DebugPlayer,
            "debug_player",
            "调试播放器",
            &[FfmpegComponent::Ffplay],
        ),
        (
            FfmpegFeature::Concat,
            "concat",
            "合并",
            &[FfmpegComponent::Ffmpeg],
        ),
        (
            FfmpegFeature::Mux,
            "mux",
            "混流",
            &[FfmpegComponent::Ffmpeg, FfmpegComponent::Ffprobe],
        ),
        (
            FfmpegFeature::Extract,
            "extract",
            "抽流",
            &[FfmpegComponent::Ffmpeg, FfmpegComponent::Ffprobe],
        ),
        (
            FfmpegFeature::Quality,
            "quality",
            "质量评测",
            &[FfmpegComponent::Ffmpeg, FfmpegComponent::Ffprobe],
        ),
        (
            FfmpegFeature::Bitrate,
            "bitrate",
            "比特率可视化",
            &[FfmpegComponent::Ffprobe],
        ),
    ];
    for (feature, id, title, components) in expected {
        assert_eq!(feature.id(), id);
        assert_eq!(feature.title(), title);
        assert_eq!(feature.to_3fui_name(), title);
        assert_eq!(feature.required_components(), components, "{id}");
        assert_eq!(FfmpegFeature::from_id(id), Some(feature));
        assert_eq!(FfmpegFeature::from_3fui_name(title), Some(feature));
    }

    assert_eq!(FfmpegComponent::Ffmpeg.base_name(), "ffmpeg");
    assert_eq!(FfmpegComponent::Ffprobe.base_name(), "ffprobe");
    assert_eq!(FfmpegComponent::Ffplay.base_name(), "ffplay");
    if cfg!(windows) {
        assert_eq!(FfmpegComponent::Ffmpeg.file_name(), "ffmpeg.exe");
        assert_eq!(FfmpegComponent::Ffprobe.file_name(), "ffprobe.exe");
        assert_eq!(FfmpegComponent::Ffplay.file_name(), "ffplay.exe");
    } else {
        assert_eq!(FfmpegComponent::Ffmpeg.file_name(), "ffmpeg");
        assert_eq!(FfmpegComponent::Ffprobe.file_name(), "ffprobe");
        assert_eq!(FfmpegComponent::Ffplay.file_name(), "ffplay");
    }
}

#[test]
fn feature_programs_table() {
    let mut table = FeatureProgramsTable::all_same(
        PathBuf::from("/opt/ffmpeg-8/ffmpeg"),
        "/opt/ffmpeg-8/ffprobe",
    );
    let common = FeaturePrograms {
        ffmpeg: PathBuf::from("/opt/ffmpeg-8/ffmpeg"),
        ffprobe: PathBuf::from("/opt/ffmpeg-8/ffprobe"),
    };
    for feature in ALL_FFMPEG_FEATURES {
        assert_eq!(table.get(feature), &common, "{feature:?}");
    }

    // 每个功能可独立替换，互不影响其它功能。
    let quality = FeaturePrograms {
        ffmpeg: PathBuf::from("/opt/vmaf/ffmpeg"),
        ffprobe: PathBuf::from("/opt/vmaf/ffprobe"),
    };
    table.set(FfmpegFeature::Quality, quality.clone());
    assert_eq!(table.get(FfmpegFeature::Quality), &quality);
    for feature in ALL_FFMPEG_FEATURES {
        if feature != FfmpegFeature::Quality {
            assert_eq!(table.get(feature), &common, "{feature:?} 不应被替换");
        }
    }

    let replaced = FeaturePrograms {
        ffmpeg: PathBuf::from("/opt/other/ffmpeg"),
        ffprobe: PathBuf::from("/opt/other/ffprobe"),
    };
    table.set(FfmpegFeature::Quality, replaced.clone());
    assert_eq!(table.get(FfmpegFeature::Quality), &replaced);

    // 索引与 FfmpegFeature 判别值一致：按顺序逐项设置后逐项读回。
    for (index, feature) in ALL_FFMPEG_FEATURES.iter().copied().enumerate() {
        let programs = FeaturePrograms {
            ffmpeg: PathBuf::from(format!("/opt/f{index}/ffmpeg")),
            ffprobe: PathBuf::from(format!("/opt/f{index}/ffprobe")),
        };
        table.set(feature, programs);
    }
    for (index, feature) in ALL_FFMPEG_FEATURES.iter().copied().enumerate() {
        assert_eq!(
            table.get(feature),
            &FeaturePrograms {
                ffmpeg: PathBuf::from(format!("/opt/f{index}/ffmpeg")),
                ffprobe: PathBuf::from(format!("/opt/f{index}/ffprobe")),
            }
        );
    }
}
