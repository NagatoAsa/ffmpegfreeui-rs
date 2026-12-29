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

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
    let args = probe_media_args(path);
    let output = process
        .output(&ProcessSpec::output(paths.ffprobe.clone(), args))
        .map_err(|error| format!("执行 ffprobe 失败：{error}"))?;
    parse_probe_output(output.status, &output.stdout, &output.stderr)
}

fn probe_media_args(path: &Path) -> Vec<String> {
    ffmpegfreeui_rs_core::probe::commands::media_info_args(path)
}

/// 统一探测结果解析（与 `probe_media_with`/可取消探测共用文案）。
fn parse_probe_output(
    status: std::process::ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<MediaInfo, String> {
    if !status.success() {
        let stderr = String::from_utf8_lossy(stderr);
        return Err(format!(
            "ffprobe 读取媒体信息失败：{}",
            stderr.lines().last().unwrap_or("未知错误")
        ));
    }
    let text = String::from_utf8_lossy(stdout);
    ffmpegfreeui_rs_core::probe::parse_media_info_json(&text)
        .map_err(|error| format!("解析 ffprobe JSON 失败：{error}"))
}

/// 可取消媒体探测的结果。
pub(crate) enum ProbeOutcome {
    /// 探测成功。
    Media(Box<MediaInfo>),
    /// 用户取消（已终止进程树，不再等待被取消的探测输出）。
    Cancelled,
    /// 探测失败（与 [`probe_media_with`] 同文案）。
    Failed(String),
}

/// 用指定 ffprobe 探测媒体信息，并可及时取消（比特率后台运行使用）。
///
/// - 子进程以 `background=true` 启动（Unix 独立进程组 / Windows 隐藏控制台），
///   取消时经 [`ToolProcess::terminate_child`] 终止进程树后 join 读取线程；
/// - 轮询 `cancel`（约 20ms 一次）与子进程退出，避免等待慢 probe 自然结束；
/// - 保持与 [`probe_media_with`] 相同的参数、退出码/解析错误文案。
pub(crate) fn probe_media_with_cancel(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    path: &Path,
    cancel: &AtomicBool,
) -> ProbeOutcome {
    let spec = ProcessSpec::spawn(
        paths.ffprobe.clone(),
        probe_media_args(path),
        ProcessStdio::Null,
        ProcessStdio::Piped,
        ProcessStdio::Piped,
        true,
    );
    let mut child = match process.spawn(&spec) {
        Ok(child) => child,
        Err(error) => return ProbeOutcome::Failed(format!("执行 ffprobe 失败：{error}")),
    };
    let stdout_reader = match spawn_probe_reader(child.stdout.take()) {
        Ok(reader) => reader,
        Err(error) => {
            process.terminate_child(&mut child);
            return ProbeOutcome::Failed(format!("无法读取 ffprobe 输出：{error}"));
        }
    };
    let stderr_reader = match spawn_probe_reader(child.stderr.take()) {
        Ok(reader) => reader,
        Err(error) => {
            process.terminate_child(&mut child);
            return ProbeOutcome::Failed(format!("无法读取 ffprobe 输出：{error}"));
        }
    };
    let mut exit_status = None;
    let mut cancelled = false;
    loop {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            process.terminate_child(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                // 清理可能仍持有 stdout/stderr 的同组后代（包装脚本场景），
                // 避免 join 读取线程等待其自然退出而挂起。
                process.terminate_process_group(child.id());
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                process.terminate_child(&mut child);
                return ProbeOutcome::Failed(format!("等待 ffprobe 失败：{error}"));
            }
        }
    }
    let stdout = join_probe_reader(stdout_reader);
    let stderr = join_probe_reader(stderr_reader);
    if cancelled {
        return ProbeOutcome::Cancelled;
    }
    let (stdout, stderr) = match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => (stdout, stderr),
        (Err(error), _) | (_, Err(error)) => {
            return ProbeOutcome::Failed(format!("读取 ffprobe 输出失败：{error}"));
        }
    };
    let Some(status) = exit_status else {
        return ProbeOutcome::Failed("ffprobe 探测未正常结束".to_owned());
    };
    match parse_probe_output(status, &stdout, &stderr) {
        Ok(media) => ProbeOutcome::Media(Box::new(media)),
        Err(error) => ProbeOutcome::Failed(error),
    }
}

type ProbeReaderResult = (std::io::Result<usize>, Vec<u8>);
type ProbeReaderHandle = std::thread::JoinHandle<ProbeReaderResult>;

fn spawn_probe_reader<R: Read + Send + 'static>(
    stream: Option<R>,
) -> std::io::Result<Option<ProbeReaderHandle>> {
    let Some(mut stream) = stream else {
        return Ok(None);
    };
    std::thread::Builder::new()
        .name("ffmpegfreeui-rs-probe-reader".to_owned())
        .spawn(move || {
            let mut bytes = Vec::new();
            let result = stream.read_to_end(&mut bytes);
            (result, bytes)
        })
        .map(Some)
}

fn join_probe_reader(reader: Option<ProbeReaderHandle>) -> Result<Vec<u8>, String> {
    let Some(reader) = reader else {
        return Ok(Vec::new());
    };
    match reader.join() {
        Ok((Ok(_), bytes)) => Ok(bytes),
        Ok((Err(error), _)) => Err(error.to_string()),
        Err(_) => Err("读取线程异常终止".to_owned()),
    }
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
