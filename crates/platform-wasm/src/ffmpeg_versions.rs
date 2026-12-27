//! Browser FFmpeg version list types and path normalization.

use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::ffmpeg::{FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;

use crate::ffmpeg::FfmpegPaths;

/// Where a FFmpeg directory came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionGroup {
    /// Current directory / executable directory.
    CurrentDir,
    /// PATH.
    Environment,
    /// User configured.
    Custom,
}

impl VersionGroup {
    /// Group title.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::CurrentDir => "当前目录",
            Self::Environment => "环境变量",
            Self::Custom => "自定义",
        }
    }
}

/// One scanned FFmpeg directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegVersionEntry {
    /// Normalized folder.
    pub folder: String,
    /// Source group.
    pub group: VersionGroup,
    /// Version token.
    pub version: Option<String>,
    /// Components present.
    pub components: Vec<FfmpegComponent>,
    /// Shared build.
    pub shared: bool,
    /// Usable.
    pub available: bool,
}

impl FfmpegVersionEntry {
    /// Display text for the version column.
    #[must_use]
    pub fn version_text(&self) -> &str {
        if self.components.is_empty() {
            "未找到组件"
        } else {
            self.version.as_deref().unwrap_or("无法读取版本")
        }
    }
}

/// Normalize a folder path for display/comparison.
#[must_use]
pub fn normalize_folder_path(value: &str) -> String {
    let trimmed = value.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let absolute = std::path::absolute(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
    let text = absolute.to_string_lossy();
    if text == "/" {
        "/".to_owned()
    } else {
        text.trim_end_matches('/').to_owned()
    }
}

/// In the browser there is no local filesystem to validate against; directory
/// discovery is served by `GET /api/v1/ffmpeg` + `POST /api/v1/ffmpeg/scan`.
#[must_use]
pub fn identify_custom_dirs(paths: &[String]) -> Vec<String> {
    let _ = paths;
    Vec::new()
}

/// Resolve display paths for a feature from the configured assignment only.
///
/// The web build never spawns these paths locally and never probes the local
/// executable directory: without an explicit assignment (or primary fallback)
/// the result stays empty instead of fabricating a `./ffmpeg` path. The
/// authoritative paths for the browser UI come from `GET /api/v1/ffmpeg`
/// (`resolved`); `ffplay` is not resolved by the service and remains `None`.
#[must_use]
pub fn resolve_feature(
    settings: &FfmpegVersionSettings,
    _exe_dir: &Path,
    feature: FfmpegFeature,
) -> FfmpegPaths {
    let Some(dir) = settings
        .assigned_dir_with_fallback(feature)
        .filter(|dir| !dir.trim().is_empty())
        .map(PathBuf::from)
    else {
        return FfmpegPaths::empty();
    };
    FfmpegPaths {
        ffmpeg: dir.join(FfmpegComponent::Ffmpeg.base_name()),
        ffprobe: dir.join(FfmpegComponent::Ffprobe.base_name()),
        ffplay: None,
    }
}
