//! Browser-side FFmpeg data types.
//!
//! The native platform probes local executables. In the browser all probing and
//! execution must be done by the remote service; this module only keeps the
//! existing UI types/formatting compilable.

use std::collections::HashSet;
use std::path::PathBuf;

pub use crate::ffmpeg_versions::resolve_feature;

/// Resolved executable paths (display only in the browser shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegPaths {
    /// ffmpeg executable.
    pub ffmpeg: PathBuf,
    /// ffprobe executable.
    pub ffprobe: PathBuf,
    /// ffplay executable.
    pub ffplay: Option<PathBuf>,
}

impl FfmpegPaths {
    /// Empty paths (nothing resolved by the server yet).
    ///
    /// Used by the browser state when no resolved table is available: the UI
    /// must show "unavailable" instead of fabricating a local `./ffmpeg` path.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            ffmpeg: PathBuf::new(),
            ffprobe: PathBuf::new(),
            ffplay: None,
        }
    }

    /// Display text for ffmpeg.
    #[must_use]
    pub fn ffmpeg_display(&self) -> String {
        self.ffmpeg.to_string_lossy().into_owned()
    }

    /// Display text for ffprobe.
    #[must_use]
    pub fn ffprobe_display(&self) -> String {
        self.ffprobe.to_string_lossy().into_owned()
    }
}

/// FFmpeg version (including nightly tokens).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FfmpegVersion {
    /// Major.
    pub major: u32,
    /// Minor.
    pub minor: u32,
    /// Patch.
    pub patch: u32,
    /// Nightly marker.
    pub git: Option<String>,
}

impl FfmpegVersion {
    /// Formal release version.
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
            git: None,
        }
    }

    /// Nightly version.
    #[must_use]
    pub fn nightly(raw: impl Into<String>) -> Self {
        Self {
            major: 0,
            minor: 0,
            patch: 0,
            git: Some(raw.into()),
        }
    }

    /// Whether this is a nightly build.
    #[must_use]
    pub fn is_nightly(&self) -> bool {
        self.git.is_some()
    }

    /// Whether this is older than the supported minimum (8.x).
    #[must_use]
    pub fn is_legacy(&self) -> bool {
        !self.is_nightly() && self.major < 8
    }
}

impl std::fmt::Display for FfmpegVersion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(git) = &self.git {
            return write!(formatter, "{git}");
        }
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// FFmpeg capability snapshot served by the remote service.
#[derive(Debug, Clone, PartialEq)]
pub struct FfmpegCapabilities {
    /// Version.
    pub version: FfmpegVersion,
    /// Raw `-version` line.
    pub raw_version: String,
    /// Encoders.
    pub encoders: HashSet<String>,
    /// Filters.
    pub filters: HashSet<String>,
    /// HW accels.
    pub hwaccels: HashSet<String>,
    /// Formats.
    pub formats: HashSet<String>,
    /// Probe timestamp.
    pub probed_at: u64,
    /// Executable path.
    pub executable: PathBuf,
}

impl FfmpegCapabilities {
    /// Legacy version?
    #[must_use]
    pub fn is_legacy(&self) -> bool {
        self.version.is_legacy()
    }

    /// Legacy notice text.
    #[must_use]
    pub fn legacy_notice(&self) -> Option<String> {
        self.is_legacy().then(|| {
            format!(
                "检测到 ffmpeg {}（低于 8.0）：部分 8.x/9.x 参数与滤镜不可用，\
                 建议升级到 ffmpeg 8 或更新版本；界面中不支持的项会置灰并标注。",
                self.version
            )
        })
    }

    /// Has encoder.
    #[must_use]
    pub fn has_encoder(&self, name: &str) -> bool {
        self.encoders.contains(name)
    }

    /// Has filter.
    #[must_use]
    pub fn has_filter(&self, name: &str) -> bool {
        self.filters.contains(name)
    }

    /// Has hwaccel.
    #[must_use]
    pub fn has_hwaccel(&self, name: &str) -> bool {
        self.hwaccels.contains(name)
    }

    /// Has format.
    #[must_use]
    pub fn has_format(&self, name: &str) -> bool {
        self.formats.contains(name)
    }
}
