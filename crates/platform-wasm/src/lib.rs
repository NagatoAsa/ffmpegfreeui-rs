//! wasm32 compile/data shim used by the browser WebUI (`crates/ui-web`).
//!
//! The native `ffmpegfreeui-rs-platform` crate assumes a desktop OS (process
//! spawning, `/proc`, XDG, winit, ...). This crate exposes the small data/API
//! surface the existing egui UI pages need so they can be compiled and rendered
//! in a browser. It is not a host implementation: every unsupported operation
//! (filesystem, process spawn, host GPU/CPU/disk telemetry, file manager,
//! native window integration) returns an explicit error or empty data; files,
//! processes and telemetry are expected to move behind the remote service
//! HTTP/SSE API.

#![forbid(unsafe_code)]

pub mod command;
pub mod ffmpeg;
pub mod ffmpeg_versions;
pub mod fs;
pub mod gpu;
pub mod input;
pub mod monitor;
pub mod paths;
pub mod process;
pub mod window_drag;
pub mod window_env;
