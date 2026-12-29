//! ffmpegfreeui-rs 平台适配层：ffmpeg/ffprobe/ffplay 定位与能力探测、子进程控制、
//! 系统监控、系统休眠抑制、路径与临时文件清理。
//!
//! 跨平台：Linux 为主要开发验证平台，Windows 已实现平台集成，macOS 为实验性支持；
//! 平台差异用 `#[cfg]` 隔离。

pub mod cleanup;
pub mod command;
#[cfg(windows)]
pub mod console;
pub mod data_dir_lock;
pub mod engine_adapter;
pub mod ffmpeg;
pub mod ffmpeg_versions;
pub mod gpu;
pub mod input;
pub mod monitor;
pub mod paths;
pub mod player;
pub mod power;
pub mod process;
pub mod resources;
pub mod self_test;
pub mod sound;
pub mod window_area;
#[cfg(windows)]
pub mod window_drag;
pub mod window_env;

pub use engine_adapter::{
    AdapterChildHandle, CorePlanProvider, map_command_stage, platform_feature_planner,
    platform_planner, platform_runner,
};
pub use self_test::{SelfTestReport, run_self_test};
