//! 关于页 API DTO（接口契约）。
//!
//! 产品名为 `core::PRODUCT_NAME`（`ffmpegfreeui-rs`），副标题使用 Web 专用
//! `service::api::PRODUCT_SUBTITLE_WEB`（`FFmpeg 图形界面（WebUI）`，不含 `egui`/原项目名），
//! 版本来自 `core::VERSION`（不硬编码）。

use serde::{Deserialize, Serialize};

/// 关于页展示的 FFmpeg 主版本信息（可选对象）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AboutFfmpegDto {
    /// FFmpeg 主版本号（如 8）。
    pub major: u32,
    /// 是否为低于 `MIN_SUPPORTED_MAJOR` 的旧版。
    pub legacy: bool,
}

/// `GET /about` 响应：`{product_name, subtitle, version, ffmpeg?: {major, legacy}}`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AboutDto {
    /// 产品名（`ffmpegfreeui-rs`）。
    pub product_name: String,
    /// Web 副标题（`FFmpeg 图形界面（WebUI）`）。
    pub subtitle: String,
    /// 版本号（`core::VERSION`）。
    pub version: String,
    /// FFmpeg 主版本/legacy（未探测到或缺失时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg: Option<AboutFfmpegDto>,
}
