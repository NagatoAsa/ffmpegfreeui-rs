//! ffmpegfreeui-rs 的 egui 界面层(eframe 0.37 + wgpu)。
//!
//! 说明：eframe 0.37 的 `App` trait 使用 `fn ui(&mut self, ui, frame)`（没有 `update`）；
//! 界面截图走 `egui::Context::request_screenshot`（wgpu 后端可用，
//! `EFRAME_SCREENSHOT_TO` 只支持 glow，不采用）。

#![forbid(unsafe_code)]

/// 界面层使用的产品副标题（窗口标题 / 关于页；只描述产品形态，不冒充原项目）。
pub const PRODUCT_SUBTITLE: &str = "FFmpeg 图形界面（Rust + egui）";

pub mod app;
pub mod background;
pub mod benchmark;
pub mod events;
pub mod file_picker;
#[cfg(test)]
mod layout_probe;
pub mod native_picker;
pub mod pages;
pub mod screenshot;
pub mod state;
pub mod table_layout;
pub mod theme;
pub mod ui_layout;
pub mod widgets;

pub use app::{
    run_app, run_app_with_options, run_app_with_page, run_app_with_prepared_session_options,
    run_app_with_session_options,
};
pub use state::{
    FfmpegPathOverrides, clear_runtime_ffmpeg_paths, install_runtime_ffmpeg_paths,
    runtime_ffmpeg_executable, runtime_ffmpeg_paths,
};
