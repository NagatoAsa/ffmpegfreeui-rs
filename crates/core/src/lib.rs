//! ffmpegfreeui-rs 核心域：纯逻辑，无 UI 与平台 API 依赖。
//!
//! 分层约定：`core` ← `platform` ← `app` → `ui`。
//! 本 crate 只允许纯 Rust 依赖（serde/serde_json/regex/thiserror/sha2），
//! 便于脱离 GUI 做单元测试与命令黄金用例。

// 默认禁止 unsafe；仅 Windows 本地时区 FFI 在 command::output 的独立模块内精确 allow。
#![deny(unsafe_code)]

pub mod command;
pub mod encoder;
pub mod ffmpeg;
pub mod ffmpeg_time;
pub mod portable_temp;
pub mod preset;
pub mod probe;
pub mod queue;
pub mod runtime;
pub mod segment;
pub mod settings;
pub mod time;
pub mod tools;

/// 产品名（窗口标题 / 关于页使用）。
pub const PRODUCT_NAME: &str = "ffmpegfreeui-rs";

/// 产品副标题。
pub const PRODUCT_SUBTITLE: &str = "FFmpeg 图形界面（Rust + egui）";

/// 当前版本号（来自 Cargo.toml）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::{PRODUCT_NAME, PRODUCT_SUBTITLE};

    /// 产品名/副标题是用户可见文案：本项目是 FFmpegFreeUI 的跨平台重实现（非官方），
    /// 副标题只描述产品形态（FFmpeg 图形界面 + Rust/egui），不冒充原项目名称。
    #[test]
    fn product_identity_does_not_impersonate_original() {
        assert_eq!(PRODUCT_NAME, "ffmpegfreeui-rs");
        assert_eq!(PRODUCT_SUBTITLE, "FFmpeg 图形界面（Rust + egui）");
        for legacy in ["3FUI", "FFmpegFreeUI", "LakeUI", "原版"] {
            assert!(
                !PRODUCT_SUBTITLE.contains(legacy),
                "副标题不应包含原项目/框架名称「{legacy}」：{PRODUCT_SUBTITLE}"
            );
        }
    }
}
