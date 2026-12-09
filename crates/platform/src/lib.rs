//! FreeFUI 平台适配层：ffmpeg/ffprobe/ffplay 定位与能力探测、子进程控制、
//! 系统监控（/proc、/sys）、路径与临时文件清理。
//!
//! Unix 特定实现走 `#[cfg(unix)]`；Windows 分支后续补齐（接口先留出，不影响 Linux 优先目标）。

pub mod cleanup;
pub mod command;
#[cfg(windows)]
pub mod console;
pub mod engine_adapter;
pub mod ffmpeg;
pub mod gpu;
pub mod monitor;
pub mod paths;
pub mod process;
pub mod self_test;
pub mod sound;

pub use engine_adapter::{
    map_command_stage, platform_planner, platform_runner, AdapterChildHandle, CorePlanProvider,
};
pub use self_test::{run_self_test, SelfTestReport};
