//! 比特率可视化：请求映射/规划与后台分析（探测流 → ffprobe 包读取 → 聚合，支持停止）。

use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::sync::Arc;

use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::bitrate::{self, BitratePrecision, BitrateView};
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

use crate::api::tools::{BitratePrecisionDto, BitrateRequest, BitrateViewDto};
use crate::events::{NoticeLevel, ServiceEvent, ServiceEventBus};

use super::probe_media_with;
use super::runs::{
    BitrateErrorKind, BitrateSink, ProcessSpec, ProcessStdio, RunHandle, ToolProcess,
};

/// 一个比特率分析输入（service 内部类型；由 UI/API 请求映射）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitrateInput {
    /// 文件路径。
    pub path: PathBuf,
    /// 选择符文本（空 = 默认第一条视频+音频）。
    pub selection: String,
}

/// 比特率规划结果（不写文件、不执行）。
#[derive(Debug, Clone)]
pub struct BitratePlan {
    /// 输入文件。
    pub files: Vec<BitrateInput>,
    /// 聚合精度。
    pub precision: BitratePrecision,
    /// 查看类型。
    pub view: BitrateView,
    /// 规划命令（每个文件一条 `ffprobe -show_packets` 采样命令）。
    pub commands: Vec<ToolCommand>,
    /// 非阻断警告。
    pub warnings: Vec<String>,
    /// 阻断错误。
    pub errors: Vec<String>,
}

impl Default for BitratePlan {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            precision: BitratePrecision::PerSecond,
            view: BitrateView::Both,
            commands: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
        }
    }
}

/// API 精度 DTO → core 精度。
pub fn map_precision(dto: BitratePrecisionDto) -> BitratePrecision {
    match dto {
        BitratePrecisionDto::PerSecond => BitratePrecision::PerSecond,
        BitratePrecisionDto::PerFrame => BitratePrecision::PerFrame,
        BitratePrecisionDto::PerKeyframe => BitratePrecision::PerKeyframe,
    }
}

/// API 查看类型 DTO → core 查看类型。
pub fn map_view(dto: BitrateViewDto) -> BitrateView {
    match dto {
        BitrateViewDto::Both => BitrateView::Both,
        BitrateViewDto::VideoOnly => BitrateView::VideoOnly,
        BitrateViewDto::AudioOnly => BitrateView::AudioOnly,
    }
}

/// 「仅音频」视图精度限制错误（与桌面工具页 `validate_view` 文案一致）。
pub const AUDIO_ONLY_PRECISION_ERROR: &str =
    "「仅音频」视图只能使用「每秒」精度（音频无帧/关键帧概念）";

/// 查看类型与精度兼容校验：仅音频视图必须按秒聚合（与桌面工具页一致）。
pub fn validate_view(precision: BitratePrecision, view: BitrateView) -> Result<(), String> {
    if view == BitrateView::AudioOnly && precision != BitratePrecision::PerSecond {
        return Err(AUDIO_ONLY_PRECISION_ERROR.to_owned());
    }
    Ok(())
}

/// 规划比特率请求（纯规划：不探测、不执行、不读盘）。
pub fn plan_bitrate(request: &BitrateRequest) -> BitratePlan {
    let files = inputs_from_request(request);
    let mut plan = BitratePlan {
        files: files.clone(),
        precision: map_precision(request.precision),
        view: map_view(request.view),
        ..BitratePlan::default()
    };
    if files.is_empty() {
        plan.errors.push("请先添加媒体文件".to_owned());
        return plan;
    }
    if let Err(error) = validate_view(plan.precision, plan.view) {
        plan.errors.push(error);
        return plan;
    }
    let mut commands = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        if file.path.as_os_str().is_empty() {
            plan.errors
                .push(format!("第 {} 个输入文件路径为空", index + 1));
            continue;
        }
        commands.push(bitrate::sample_packets_command(&file.path));
    }
    if plan.errors.is_empty() {
        plan.commands = commands;
    }
    plan
}

/// 从 API 请求提取 service 输入（保留顺序）。
pub fn inputs_from_request(request: &BitrateRequest) -> Vec<BitrateInput> {
    request
        .files
        .iter()
        .map(|file| BitrateInput {
            path: PathBuf::from(file.path.trim()),
            selection: file.selection.clone(),
        })
        .collect()
}

/// 后台逐文件分析比特率：探测流 → 运行 ffprobe 包读取 → 聚合，支持停止。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_bitrate_analysis(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    handle: RunHandle,
    sink: Option<Arc<dyn BitrateSink>>,
    files: &[BitrateInput],
    precision: BitratePrecision,
    view: BitrateView,
    events: &ServiceEventBus,
) {
    let total = files.len();
    if let Some(sink) = &sink {
        sink.bitrate_begin(
            files
                .iter()
                .map(|file| {
                    (
                        file.path.to_string_lossy().into_owned(),
                        file.selection.clone(),
                    )
                })
                .collect(),
            precision,
            view,
        );
    }
    handle.set_running(
        Some(0.0),
        Some(format!("比特率分析：{} 个文件", files.len())),
    );
    let mut cancelled = false;
    for (index, file) in files.iter().enumerate() {
        if handle.is_cancelled() {
            cancelled = true;
            break;
        }
        let file_percent = if total == 0 {
            0.0
        } else {
            (index as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
        };
        handle.set_running(
            Some(file_percent),
            Some(file.path.to_string_lossy().into_owned()),
        );
        if let Some(sink) = &sink {
            sink.bitrate_begin_file(index);
        }
        let media = match probe_media_with(process, paths, &file.path) {
            Ok(media) => media,
            Err(error) => {
                if let Some(sink) = &sink {
                    sink.bitrate_set_error(index, BitrateErrorKind::Failed, error);
                }
                continue;
            }
        };
        let available = bitrate::available_selection_text(&media);
        let selected = if file.selection.trim().is_empty() {
            bitrate::default_selection(&media)
        } else {
            match bitrate::parse_stream_selector(&file.selection, &media) {
                Ok(selected) => selected,
                Err(error) => {
                    if let Some(sink) = &sink {
                        sink.bitrate_set_error(index, BitrateErrorKind::Failed, error);
                    }
                    continue;
                }
            }
        };
        let selected_text = bitrate::stream_selection_text(&media, &selected);
        if let Some(sink) = &sink {
            sink.bitrate_set_streams(
                index,
                selected_text,
                available,
                media.duration_seconds().unwrap_or(0.0),
            );
        }
        if selected.is_empty() {
            if let Some(sink) = &sink {
                sink.bitrate_set_error(
                    index,
                    BitrateErrorKind::Failed,
                    "当前模式无可用流".to_owned(),
                );
            }
            continue;
        }
        let command = bitrate::sample_packets_command(&file.path);
        let spec = ProcessSpec::spawn(
            paths.ffprobe.clone(),
            command.argv.clone(),
            ProcessStdio::Null,
            ProcessStdio::Piped,
            ProcessStdio::Null,
            false,
        );
        let mut child = match process.spawn(&spec) {
            Ok(child) => child,
            Err(error) => {
                if let Some(sink) = &sink {
                    sink.bitrate_set_error(
                        index,
                        BitrateErrorKind::Failed,
                        format!("无法启动 ffprobe：{error}"),
                    );
                }
                continue;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            if let Some(sink) = &sink {
                sink.bitrate_set_error(
                    index,
                    BitrateErrorKind::Failed,
                    "无法读取 ffprobe 输出".to_owned(),
                );
            }
            continue;
        };
        let reader = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-bitrate-stdout".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut bytes = Vec::new();
                let _ = reader.read_to_end(&mut bytes);
                bytes
            });
        let mut exit_status = None;
        loop {
            if handle.is_cancelled() {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                exit_status = Some(status);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        let bytes = reader
            .ok()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let _ = child.wait();
        if cancelled {
            if let Some(sink) = &sink {
                sink.bitrate_set_error(index, BitrateErrorKind::Stopped, "已停止".to_owned());
            }
            break;
        }
        if !exit_status.map(|status| status.success()).unwrap_or(false) {
            if let Some(sink) = &sink {
                sink.bitrate_set_error(
                    index,
                    BitrateErrorKind::Failed,
                    "ffprobe 读取包数据失败（请检查媒体文件）".to_owned(),
                );
            }
            continue;
        }
        match bitrate::analyze_selected(
            std::io::Cursor::new(bytes),
            &media,
            precision,
            view,
            &selected,
        ) {
            Ok(analysis) => {
                if let Some(sink) = &sink {
                    sink.bitrate_set_result(index, analysis);
                }
            }
            Err(error) => {
                if let Some(sink) = &sink {
                    sink.bitrate_set_error(index, BitrateErrorKind::Failed, error.to_string());
                }
            }
        }
    }
    if let Some(sink) = &sink {
        sink.bitrate_finish(cancelled);
    }
    if cancelled {
        handle.mark_cancelled();
        events.publish(ServiceEvent::Notice {
            level: NoticeLevel::Info,
            text: "比特率分析已停止".to_owned(),
            key: None,
        });
    } else {
        handle.set_running(Some(100.0), None);
        handle.complete(Vec::new());
    }
}
