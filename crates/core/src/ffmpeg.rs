//! FFmpeg 多版本与按功能解析的纯逻辑模型。
//!
//! 对应 FFmpeg 版本管理与按功能分配的 core 层契约：
//! - [`FfmpegFeature`]：8 个功能，顺序与上游 `FFmpeg功能_v6` 一致；
//! - [`FfmpegComponent`]：组件基名与平台可执行文件名；
//! - [`FeaturePrograms`] / [`FeatureProgramsTable`]：按功能解析出的 ffmpeg/ffprobe 路径表。
//!
//! 这里只做纯逻辑（不读文件系统/环境变量）；目录扫描、存在性检查与路径拼接在平台层完成。

use std::path::PathBuf;

/// 一种 FFmpeg 功能（8 个功能顺序与上游 `FFmpeg功能_v6` 一致）。
///
/// 判别值固定为 `0..=7`，用于菜单顺序、配置发现顺序与 [`FeatureProgramsTable`] 索引。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum FfmpegFeature {
    /// 主要编码任务（默认功能；也是未显式分配功能的回退目录来源）。
    #[default]
    PrimaryEncode,
    /// 媒体信息。
    MediaInfo,
    /// 调试播放器。
    DebugPlayer,
    /// 合并。
    Concat,
    /// 混流。
    Mux,
    /// 抽流。
    Extract,
    /// 质量评测。
    Quality,
    /// 比特率可视化。
    Bitrate,
}

/// FFmpeg 组件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FfmpegComponent {
    /// ffmpeg。
    Ffmpeg,
    /// ffprobe。
    Ffprobe,
    /// ffplay。
    Ffplay,
}

/// 全部功能，顺序固定（同 [`FfmpegFeature`] 的判别值顺序）。
pub const ALL_FFMPEG_FEATURES: [FfmpegFeature; 8] = [
    FfmpegFeature::PrimaryEncode,
    FfmpegFeature::MediaInfo,
    FfmpegFeature::DebugPlayer,
    FfmpegFeature::Concat,
    FfmpegFeature::Mux,
    FfmpegFeature::Extract,
    FfmpegFeature::Quality,
    FfmpegFeature::Bitrate,
];

impl FfmpegFeature {
    /// 本项目 `Settings.json` 使用的稳定 id（仅用于设置键，不用于 3FUI 队列 wire）。
    pub fn id(self) -> &'static str {
        match self {
            Self::PrimaryEncode => "primary_encode",
            Self::MediaInfo => "media_info",
            Self::DebugPlayer => "debug_player",
            Self::Concat => "concat",
            Self::Mux => "mux",
            Self::Extract => "extract",
            Self::Quality => "quality",
            Self::Bitrate => "bitrate",
        }
    }

    /// 用户可见名称（与上游中文枚举名一致）。
    pub fn title(self) -> &'static str {
        match self {
            Self::PrimaryEncode => "主要编码任务",
            Self::MediaInfo => "媒体信息",
            Self::DebugPlayer => "调试播放器",
            Self::Concat => "合并",
            Self::Mux => "混流",
            Self::Extract => "抽流",
            Self::Quality => "质量评测",
            Self::Bitrate => "比特率可视化",
        }
    }

    /// 由本项目稳定 id 反查功能。
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "primary_encode" => Some(Self::PrimaryEncode),
            "media_info" => Some(Self::MediaInfo),
            "debug_player" => Some(Self::DebugPlayer),
            "concat" => Some(Self::Concat),
            "mux" => Some(Self::Mux),
            "extract" => Some(Self::Extract),
            "quality" => Some(Self::Quality),
            "bitrate" => Some(Self::Bitrate),
            _ => None,
        }
    }

    /// 由 3FUI 的中文功能名反查功能（仅用于 3FUI 设置导入）。
    pub fn from_3fui_name(name: &str) -> Option<Self> {
        match name {
            "主要编码任务" => Some(Self::PrimaryEncode),
            "媒体信息" => Some(Self::MediaInfo),
            "调试播放器" => Some(Self::DebugPlayer),
            "合并" => Some(Self::Concat),
            "混流" => Some(Self::Mux),
            "抽流" => Some(Self::Extract),
            "质量评测" => Some(Self::Quality),
            "比特率可视化" => Some(Self::Bitrate),
            _ => None,
        }
    }

    /// 队列 v3 wire 的 `FFmpeg功能` 字符串（上游中文枚举名，与 [`Self::title`] 相同）。
    pub fn to_3fui_name(self) -> &'static str {
        self.title()
    }

    /// 该功能所需的组件（与上游 `FFmpeg功能_v6` 一致）。
    pub fn required_components(self) -> &'static [FfmpegComponent] {
        match self {
            Self::PrimaryEncode | Self::Concat => &[FfmpegComponent::Ffmpeg],
            Self::MediaInfo | Self::Bitrate => &[FfmpegComponent::Ffprobe],
            Self::DebugPlayer => &[FfmpegComponent::Ffplay],
            Self::Mux | Self::Extract | Self::Quality => {
                &[FfmpegComponent::Ffmpeg, FfmpegComponent::Ffprobe]
            }
        }
    }
}

impl FfmpegComponent {
    /// 跨平台基础名（不含扩展名）。
    pub fn base_name(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
            Self::Ffplay => "ffplay",
        }
    }

    /// 当前平台的可执行文件名：Windows 为 `<name>.exe`，其它平台为 `<name>`。
    pub fn file_name(self) -> &'static str {
        match (cfg!(windows), self) {
            (true, Self::Ffmpeg) => "ffmpeg.exe",
            (true, Self::Ffprobe) => "ffprobe.exe",
            (true, Self::Ffplay) => "ffplay.exe",
            (false, _) => self.base_name(),
        }
    }
}

/// 队列/计划端口只需要 ffmpeg/ffprobe；ui/app 需要完整三者（见平台层路径解析）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeaturePrograms {
    /// ffmpeg 可执行文件路径。
    pub ffmpeg: PathBuf,
    /// ffprobe 可执行文件路径。
    pub ffprobe: PathBuf,
}

/// 8 个功能的一套解析结果；索引与 [`FfmpegFeature`] 的枚举判别值一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureProgramsTable([FeaturePrograms; 8]);

impl FeatureProgramsTable {
    /// 所有功能使用同一组 ffmpeg/ffprobe（测试、自检与兼容场景）。
    pub fn all_same(ffmpeg: impl Into<PathBuf>, ffprobe: impl Into<PathBuf>) -> Self {
        let ffmpeg = ffmpeg.into();
        let ffprobe = ffprobe.into();
        Self(std::array::from_fn(|_| FeaturePrograms {
            ffmpeg: ffmpeg.clone(),
            ffprobe: ffprobe.clone(),
        }))
    }

    /// 取某个功能的解析结果。
    pub fn get(&self, feature: FfmpegFeature) -> &FeaturePrograms {
        &self.0[feature as usize]
    }

    /// 设置某个功能的解析结果。
    pub fn set(&mut self, feature: FfmpegFeature, programs: FeaturePrograms) {
        self.0[feature as usize] = programs;
    }
}
