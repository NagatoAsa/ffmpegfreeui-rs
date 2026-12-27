//! 集成工具核心（自 app `tool_host.rs` 迁移）。
//!
//! - [`ToolService`]：工具宿主核心，持有队列接线、共享 [`FfmpegService`]、事件总线与临时目录；
//!   能力/VMAF/HDR/CUDA 全部委托 [`FfmpegService`]（单一 owner，不另建探测/缓存）；
//! - [`plan`]：六工具（合并/混流/抽流/质量/比特率/Whisper）规划（纯规划、不写文件、不入队）；
//! - [`extract`]/[`bitrate`]/[`quality`]/[`whisper`]：各工具运行与规划细节；
//! - [`runs`]：后台运行注册表/运行状态与桌面状态镜像接口（service 不依赖 `ui`）。
//!
//! 后台运行（抽流/比特率/质量评测）通过 `std::process::Command` 启动 ffmpeg/ffprobe 并由
//! 可注入的「假脚本」测试（与旧宿主测试一致）；ffmpeg 路径按功能解析并在后台线程启动时
//! 快照（运行中设置变化不影响本次调用）。

pub mod bitrate;
pub mod extract;
pub mod host;
pub mod plan;
pub mod quality;
pub mod runs;
pub mod whisper;

use std::path::{Path, PathBuf};
use std::time::Instant;

use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

pub use host::{ToolQueueRequest, ToolService};
pub use plan::{PlannedTool, plan_dto};
pub use runs::{
    BitrateErrorKind, BitrateSink, ExtractSink, ProcessControl, ProcessRunner, ProcessSpec,
    ProcessStdio, QualityBegin, QualitySink, StreamProbeSink, StreamProbeSnapshot,
    StreamProbeState, SystemProcessControl, SystemProcessRunner, ToolProcess, ToolRunState,
    VmafCheckSink, VmafCheckSnapshot, VmafCheckState,
};

/// 工具入队前需要写入的辅助文件（如 concat 清单）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExtraFile {
    /// 文件路径。
    pub path: PathBuf,
    /// 文本内容（UTF-8）。
    pub contents: String,
}

/// 用指定 ffprobe 探测媒体信息（同步；工具页/规划/比特率共用）。
pub(crate) fn probe_media_with(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    path: &Path,
) -> Result<MediaInfo, String> {
    let args = ffmpegfreeui_rs_core::probe::commands::media_info_args(path);
    let output = process
        .output(&ProcessSpec::output(paths.ffprobe.clone(), args))
        .map_err(|error| format!("执行 ffprobe 失败：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe 读取媒体信息失败：{}",
            stderr.lines().last().unwrap_or("未知错误")
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    ffmpegfreeui_rs_core::probe::parse_media_info_json(&text)
        .map_err(|error| format!("解析 ffprobe JSON 失败：{error}"))
}

/// ffprobe 原始 stdout 输出上限（16 MiB；超出返回中性错误）。
const PROBE_RAW_MAX_BYTES: usize = 16 * 1024 * 1024;

/// `probe_raw_with` 的结果：原始 stdout 与 ffprobe 执行耗时。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeRawOutput {
    /// 原始 ffprobe stdout（不重排/不格式化）。
    pub raw: String,
    /// ffprobe 执行耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 用指定 ffprobe 运行与原生探针页相同的媒体信息命令并返回**原始 stdout**。
///
/// 退出码必须为 0 且 stdout 可解析为 `MediaInfo`；错误消息保持中性中文（无 Web 措辞）。
/// 非 0 退出/启动失败/解析失败/输出超过 16 MiB 均返回 `Err`。
pub(crate) fn probe_raw_with(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    path: &Path,
) -> Result<ProbeRawOutput, String> {
    let args = ffmpegfreeui_rs_core::probe::commands::media_info_args(path);
    let started = Instant::now();
    let output = process
        .output(&ProcessSpec::output(paths.ffprobe.clone(), args))
        .map_err(|error| format!("启动 ffprobe 失败：{error}"))?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe 读取媒体信息失败：{}",
            stderr.lines().last().unwrap_or("未知错误")
        ));
    }
    if output.stdout.len() > PROBE_RAW_MAX_BYTES {
        return Err("ffprobe 输出过大，无法显示".to_owned());
    }
    let raw = String::from_utf8_lossy(&output.stdout).into_owned();
    ffmpegfreeui_rs_core::probe::parse_media_info_json(&raw)
        .map_err(|error| format!("解析 ffprobe JSON 失败：{error}"))?;
    Ok(ProbeRawOutput { raw, elapsed_ms })
}

/// 取 stderr 最后一行有效错误（3FUI `提取错误信息`）。
pub(crate) fn last_stderr_error(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "FFmpeg 执行失败".to_owned())
}
