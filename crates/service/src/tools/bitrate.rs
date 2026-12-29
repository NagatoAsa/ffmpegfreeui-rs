//! 比特率可视化：请求映射/规划与后台分析（探测流 → ffprobe 包读取 → 聚合，支持停止）。

use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use ffmpegfreeui_rs_core::probe::parse_packets_compact;
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::ToolError;
use ffmpegfreeui_rs_core::tools::bitrate::{
    self, BitrateAccumulator, BitrateAnalysis, BitratePrecision, BitrateView,
};
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

use crate::api::tools::{BitratePrecisionDto, BitrateRequest, BitrateViewDto};
use crate::events::{NoticeLevel, ServiceEvent, ServiceEventBus};

use super::runs::{
    BitrateErrorKind, BitrateSink, ProcessSpec, ProcessStdio, RunHandle, ToolProcess,
};
use super::{ProbeOutcome, probe_media_with_cancel};

/// 把比特率逐文件事件同时写入运行记录（Web 无桌面 sink 时仍可返回结果），
/// 并在桌面安装了 sink 时原样转发，保持桌面行为不变。
struct RecordingBitrateSink {
    handle: RunHandle,
    inner: Option<Arc<dyn BitrateSink>>,
}

impl BitrateSink for RecordingBitrateSink {
    fn bitrate_begin(
        &self,
        files: Vec<(String, String)>,
        precision: BitratePrecision,
        view: BitrateView,
    ) {
        self.handle.bitrate_begin(files.len());
        if let Some(inner) = &self.inner {
            inner.bitrate_begin(files, precision, view);
        }
    }

    fn bitrate_begin_file(&self, index: usize) {
        if let Some(inner) = &self.inner {
            inner.bitrate_begin_file(index);
        }
    }

    fn bitrate_set_streams(
        &self,
        index: usize,
        selected: String,
        available: String,
        duration: f64,
    ) {
        self.handle
            .bitrate_set_streams(index, selected.clone(), available.clone(), duration);
        if let Some(inner) = &self.inner {
            inner.bitrate_set_streams(index, selected, available, duration);
        }
    }

    fn bitrate_set_result(&self, index: usize, analysis: BitrateAnalysis) {
        self.handle.bitrate_set_result(index, analysis.clone());
        if let Some(inner) = &self.inner {
            inner.bitrate_set_result(index, analysis);
        }
    }

    fn bitrate_set_error(&self, index: usize, status: BitrateErrorKind, error: String) {
        self.handle.bitrate_set_error(index, status, error.clone());
        if let Some(inner) = &self.inner {
            inner.bitrate_set_error(index, status, error);
        }
    }

    fn bitrate_finish(&self, cancelled: bool) {
        if let Some(inner) = &self.inner {
            inner.bitrate_finish(cancelled);
        }
    }

    fn bitrate_fail_all(&self, message: &str) {
        if let Some(inner) = &self.inner {
            inner.bitrate_fail_all(message);
        }
    }
}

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

/// 单文件 ffprobe 包输出字节上限（128 MiB；超限显式失败并终止其进程树）。
pub const MAX_FILE_PACKET_OUTPUT_BYTES: usize = 128 * 1024 * 1024;

/// 比特率后台运行的内部限额（默认常量；单测可注入小预算，不暴露 HTTP/env）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BitrateRunLimits {
    /// 单文件采样点数上限（默认 core `MAX_POINTS_PER_FILE`）。
    pub(crate) max_points_per_file: usize,
    /// 单次运行采样点数总预算（默认 core `MAX_POINTS_PER_RUN`）。
    pub(crate) max_points_per_run: usize,
    /// 单文件 ffprobe 包输出字节上限（默认 [`MAX_FILE_PACKET_OUTPUT_BYTES`]）。
    pub(crate) max_file_packet_bytes: usize,
}

impl Default for BitrateRunLimits {
    fn default() -> Self {
        Self {
            max_points_per_file: bitrate::MAX_POINTS_PER_FILE,
            max_points_per_run: bitrate::MAX_POINTS_PER_RUN,
            max_file_packet_bytes: MAX_FILE_PACKET_OUTPUT_BYTES,
        }
    }
}

/// 包读取 worker 与主线程共享的控制状态（字节上限/取消中止）。
struct PacketReadControl {
    max_bytes: usize,
    read_bytes: AtomicUsize,
    overflow: AtomicBool,
    aborted: AtomicBool,
}

impl PacketReadControl {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            read_bytes: AtomicUsize::new(0),
            overflow: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
        }
    }
}

/// 在逐行解析前约束 stdout 读取：统计原始输出字节、超限立即报错、取消时中止读取。
///
/// 读取错误经 `PacketIter::last_error` 严格上报（不把已读到的部分当作成功）。
struct AbortableLimitReader<R> {
    inner: R,
    control: Arc<PacketReadControl>,
}

impl<R: Read> Read for AbortableLimitReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let control = &self.control;
        if control.aborted.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("比特率包读取已中止"));
        }
        let read = control.read_bytes.load(Ordering::SeqCst);
        if read > control.max_bytes {
            control.overflow.store(true, Ordering::SeqCst);
            return Err(std::io::Error::other("ffprobe 包输出超过上限"));
        }
        // 多读 1 字节用于判定“恰好等于上限”与“超过上限”的边界。
        let allowed = control.max_bytes.saturating_sub(read).saturating_add(1);
        let take = buf.len().min(allowed);
        let count = self.inner.read(&mut buf[..take])?;
        let total = read.saturating_add(count);
        control.read_bytes.store(total, Ordering::SeqCst);
        if total > control.max_bytes {
            control.overflow.store(true, Ordering::SeqCst);
            return Err(std::io::Error::other("ffprobe 包输出超过上限"));
        }
        Ok(count)
    }
}

/// 包读取 worker 的最终结果。
enum PacketWorkerOutcome {
    /// 完整读取且聚合成功。
    Success(BitrateAnalysis),
    /// 被取消中止（未完整读取/聚合）。
    Cancelled,
    /// 包输出超过字节上限。
    Overflow { limit: usize },
    /// 解析/点数上限/读取错误。
    Failed(String),
}

/// 流式读取 ffprobe 包输出并喂给累加器（不保存全量 PacketInfo/raw 输出）。
fn read_packets_worker(
    stdout: std::process::ChildStdout,
    mut accumulator: BitrateAccumulator,
    control: Arc<PacketReadControl>,
) -> PacketWorkerOutcome {
    let reader = BufReader::new(AbortableLimitReader {
        inner: stdout,
        control: Arc::clone(&control),
    });
    let mut packets = parse_packets_compact(reader);
    for packet in packets.by_ref() {
        if control.aborted.load(Ordering::SeqCst) {
            return PacketWorkerOutcome::Cancelled;
        }
        if let Err(error) = accumulator.push(packet) {
            return PacketWorkerOutcome::Failed(error.to_string());
        }
        if control.aborted.load(Ordering::SeqCst) {
            return PacketWorkerOutcome::Cancelled;
        }
    }
    if control.aborted.load(Ordering::SeqCst) {
        return PacketWorkerOutcome::Cancelled;
    }
    if control.overflow.load(Ordering::SeqCst) {
        return PacketWorkerOutcome::Overflow {
            limit: control.max_bytes,
        };
    }
    // 与 core `analyze_selected_with_limit` 对齐：先 finish（点数/跨度上限等聚合错误优先），
    // 再上报读取错误；读取错误只在此前未判出聚合错误时返回，且任何路径都不返回部分成功。
    // 取消/字节超限是 service 独有分支，已在上面先行处理（无 core 对应语义）。
    let read_error = packets
        .last_error()
        .map(|error| ToolError::Parse(format!("读取 ffprobe 包数据失败：{error}")));
    // 读取已自然结束：即使取消在 finish 期间到达，完整读取且聚合成功的当前文件仍保留结果。
    match accumulator.finish() {
        Ok(analysis) => match read_error {
            Some(error) => PacketWorkerOutcome::Failed(error.to_string()),
            None => PacketWorkerOutcome::Success(analysis),
        },
        Err(error) => PacketWorkerOutcome::Failed(error.to_string()),
    }
}

fn format_byte_limit(limit: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if limit > 0 && limit.is_multiple_of(MIB) {
        format!("{} MiB", limit / MIB)
    } else {
        format!("{limit} 字节")
    }
}

/// 测试专用观察点：worker 结果被运行线程接收时通知测试（仅 `cfg(test)` 编译，
/// 不进入生产二进制，也不改变生产行为）。用于确定性覆盖“worker 已成功、child 尚未退出时
/// 取消”的竞态分支，避免用 sleep 猜测线程调度。
#[cfg(test)]
mod packet_outcome_observer {
    use std::cell::RefCell;
    use std::sync::mpsc::Sender;

    thread_local! {
        static WORKER_OUTCOME_SENDER: RefCell<Option<Sender<usize>>> = const { RefCell::new(None) };
    }

    pub(super) fn set_worker_outcome_sender(sender: Option<Sender<usize>>) {
        WORKER_OUTCOME_SENDER.with(|slot| {
            *slot.borrow_mut() = sender;
        });
    }

    pub(super) fn notify_worker_outcome(file_index: usize) {
        WORKER_OUTCOME_SENDER.with(|slot| {
            if let Some(sender) = slot.borrow().as_ref() {
                let _ = sender.send(file_index);
            }
        });
    }
}

/// 等待 worker 结果的兜底上限（正常路径应瞬时返回；超时用于避免取消/读取异常时挂起）。
const PACKET_WORKER_TIMEOUT: Duration = Duration::from_secs(3);

fn report_file_error(
    sink: &Option<Arc<dyn BitrateSink>>,
    processed: &mut [bool],
    index: usize,
    status: BitrateErrorKind,
    error: String,
) {
    if processed.get(index).copied().unwrap_or(true) {
        return;
    }
    if let Some(sink) = sink {
        sink.bitrate_set_error(index, status, error);
    }
    if let Some(slot) = processed.get_mut(index) {
        *slot = true;
    }
}

fn report_file_result(
    sink: &Option<Arc<dyn BitrateSink>>,
    processed: &mut [bool],
    index: usize,
    analysis: BitrateAnalysis,
) {
    if processed.get(index).copied().unwrap_or(true) {
        return;
    }
    if let Some(sink) = sink {
        sink.bitrate_set_result(index, analysis);
    }
    if let Some(slot) = processed.get_mut(index) {
        *slot = true;
    }
}

/// 后台逐文件分析比特率：探测流 → 流式读取 ffprobe 包 → 聚合，支持停止。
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
    run_bitrate_analysis_with_limits(
        process,
        paths,
        handle,
        sink,
        files,
        precision,
        view,
        events,
        BitrateRunLimits::default(),
    );
}

/// 同 [`run_bitrate_analysis`]，可注入内部限额（测试小预算；不暴露 HTTP/env）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_bitrate_analysis_with_limits(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    handle: RunHandle,
    sink: Option<Arc<dyn BitrateSink>>,
    files: &[BitrateInput],
    precision: BitratePrecision,
    view: BitrateView,
    events: &ServiceEventBus,
    limits: BitrateRunLimits,
) {
    // 无论桌面是否安装 sink，都通过包装层把逐文件事件写入运行记录；
    // 这样 Web 在无 sink 时也能从终态 `GET /tools/runs/{id}` 取得真实结果。
    let sink: Option<Arc<dyn BitrateSink>> = Some(Arc::new(RecordingBitrateSink {
        handle: handle.clone(),
        inner: sink,
    }));
    let total = files.len();
    // runner 入口即初始化逐文件槽位：取消终态也携带 bitrate 文件列表。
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
    let cancel_flag = handle.cancel_flag();
    let mut processed = vec![false; total];
    let mut recorded_points = 0usize;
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
        let media = match probe_media_with_cancel(process, paths, &file.path, &cancel_flag) {
            ProbeOutcome::Media(media) => *media,
            ProbeOutcome::Cancelled => {
                cancelled = true;
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Stopped,
                    "已停止".to_owned(),
                );
                break;
            }
            ProbeOutcome::Failed(error) => {
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Failed,
                    error,
                );
                continue;
            }
        };
        if handle.is_cancelled() {
            cancelled = true;
            report_file_error(
                &sink,
                &mut processed,
                index,
                BitrateErrorKind::Stopped,
                "已停止".to_owned(),
            );
            break;
        }
        let available = bitrate::available_selection_text(&media);
        let selected = if file.selection.trim().is_empty() {
            bitrate::default_selection(&media)
        } else {
            match bitrate::parse_stream_selector(&file.selection, &media) {
                Ok(selected) => selected,
                Err(error) => {
                    report_file_error(
                        &sink,
                        &mut processed,
                        index,
                        BitrateErrorKind::Failed,
                        error,
                    );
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
            report_file_error(
                &sink,
                &mut processed,
                index,
                BitrateErrorKind::Failed,
                "当前模式无可用流".to_owned(),
            );
            continue;
        }
        let accumulator = match BitrateAccumulator::new(
            &media,
            precision,
            view,
            &selected,
            limits.max_points_per_file,
        ) {
            Ok(accumulator) => accumulator,
            Err(error) => {
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Failed,
                    error.to_string(),
                );
                continue;
            }
        };
        // probe 后、启动包进程前再次检查取消。
        if handle.is_cancelled() {
            cancelled = true;
            report_file_error(
                &sink,
                &mut processed,
                index,
                BitrateErrorKind::Stopped,
                "已停止".to_owned(),
            );
            break;
        }
        let command = bitrate::sample_packets_command(&file.path);
        let spec = ProcessSpec::spawn(
            paths.ffprobe.clone(),
            command.argv.clone(),
            ProcessStdio::Null,
            ProcessStdio::Piped,
            ProcessStdio::Null,
            true,
        );
        let mut child = match process.spawn(&spec) {
            Ok(child) => child,
            Err(error) => {
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Failed,
                    format!("无法启动 ffprobe：{error}"),
                );
                continue;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            process.terminate_child(&mut child);
            report_file_error(
                &sink,
                &mut processed,
                index,
                BitrateErrorKind::Failed,
                "无法读取 ffprobe 输出".to_owned(),
            );
            continue;
        };
        let control = Arc::new(PacketReadControl::new(limits.max_file_packet_bytes));
        let (tx, rx) = mpsc::channel();
        let worker_control = Arc::clone(&control);
        let worker = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-bitrate-stdout".to_owned())
            .spawn(move || {
                let outcome = read_packets_worker(stdout, accumulator, worker_control);
                let _ = tx.send(outcome);
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                process.terminate_child(&mut child);
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Failed,
                    format!("无法启动比特率读取线程：{error}"),
                );
                continue;
            }
        };
        let mut outcome: Option<PacketWorkerOutcome> = None;
        let mut exit_status = None;
        let mut child_reaped = false;
        let mut wait_error: Option<String> = None;
        loop {
            if outcome.is_none() {
                match rx.try_recv() {
                    Ok(value) => {
                        outcome = Some(value);
                        #[cfg(test)]
                        packet_outcome_observer::notify_worker_outcome(index);
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => {
                        outcome = Some(PacketWorkerOutcome::Failed(
                            "比特率读取线程异常终止".to_owned(),
                        ));
                    }
                }
            }
            // worker 提前结束（取消/超限/点数上限/读取错误）时立即终止其 ffprobe 进程树。
            if let Some(current) = outcome.as_ref()
                && !matches!(current, PacketWorkerOutcome::Success(_))
            {
                if !child_reaped {
                    process.terminate_child(&mut child);
                }
                break;
            }
            if !child_reaped && exit_status.is_none() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_status = Some(status);
                        child_reaped = true;
                        // 清理可能仍持有 stdout 的同组后代，避免 worker 读取等待其自然退出。
                        process.terminate_process_group(child.id());
                    }
                    Ok(None) => {}
                    Err(error) => {
                        wait_error = Some(format!("等待 ffprobe 失败：{error}"));
                        process.terminate_child(&mut child);
                        break;
                    }
                }
            }
            if matches!(outcome, Some(PacketWorkerOutcome::Success(_))) && child_reaped {
                break;
            }
            if handle.is_cancelled() {
                if outcome.is_none() {
                    match rx.try_recv() {
                        Ok(value) => {
                            outcome = Some(value);
                            #[cfg(test)]
                            packet_outcome_observer::notify_worker_outcome(index);
                        }
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => {
                            outcome = Some(PacketWorkerOutcome::Failed(
                                "比特率读取线程异常终止".to_owned(),
                            ));
                        }
                    }
                }
                if matches!(outcome, Some(PacketWorkerOutcome::Success(_))) {
                    // 已完整读完且聚合成功：保留当前文件结果，仅终止可能仍存活的进程。
                    if !child_reaped {
                        process.terminate_child(&mut child);
                    }
                    cancelled = true;
                    break;
                }
                // 当前文件未完成：中止读取并终止进程树（含孙进程），不等待自然退出。
                control.aborted.store(true, Ordering::SeqCst);
                if !child_reaped {
                    process.terminate_child(&mut child);
                }
                cancelled = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let outcome = match outcome {
            Some(outcome) => {
                let _ = worker.join();
                outcome
            }
            None => match rx.recv_timeout(PACKET_WORKER_TIMEOUT) {
                Ok(outcome) => {
                    let _ = worker.join();
                    outcome
                }
                Err(RecvTimeoutError::Timeout) => {
                    PacketWorkerOutcome::Failed("等待比特率读取线程超时".to_owned())
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = worker.join();
                    PacketWorkerOutcome::Failed("比特率读取线程异常终止".to_owned())
                }
            },
        };
        match outcome {
            PacketWorkerOutcome::Success(analysis) => {
                if let Some(error) = wait_error {
                    report_file_error(
                        &sink,
                        &mut processed,
                        index,
                        BitrateErrorKind::Failed,
                        error,
                    );
                } else if exit_status.is_some_and(|status| !status.success()) {
                    report_file_error(
                        &sink,
                        &mut processed,
                        index,
                        BitrateErrorKind::Failed,
                        "ffprobe 读取包数据失败（请检查媒体文件）".to_owned(),
                    );
                } else {
                    let needed = recorded_points.saturating_add(analysis.points.len());
                    if needed > limits.max_points_per_run {
                        // 运行级预算在 set_result 前判定：超限文件不写入结果（不留下部分设置）。
                        let message = ToolError::BitratePointLimitExceeded {
                            scope: "本轮",
                            limit: limits.max_points_per_run,
                            points: needed,
                        }
                        .to_string();
                        report_file_error(
                            &sink,
                            &mut processed,
                            index,
                            BitrateErrorKind::Failed,
                            message,
                        );
                    } else {
                        recorded_points = needed;
                        report_file_result(&sink, &mut processed, index, analysis);
                    }
                }
                if cancelled {
                    break;
                }
            }
            PacketWorkerOutcome::Cancelled => {
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Stopped,
                    "已停止".to_owned(),
                );
                cancelled = true;
                break;
            }
            PacketWorkerOutcome::Overflow { limit } => {
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Failed,
                    format!(
                        "ffprobe 包输出超过单文件上限（{}）",
                        format_byte_limit(limit)
                    ),
                );
            }
            PacketWorkerOutcome::Failed(error) => {
                report_file_error(
                    &sink,
                    &mut processed,
                    index,
                    BitrateErrorKind::Failed,
                    error,
                );
            }
        }
        if cancelled {
            break;
        }
    }
    if cancelled {
        // 未处理文件（含循环顶取消后的剩余文件）统一标 Stopped；已成功/失败的文件不覆盖。
        for index in 0..total {
            report_file_error(
                &sink,
                &mut processed,
                index,
                BitrateErrorKind::Stopped,
                "已停止".to_owned(),
            );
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

    use crate::api::tools::{ToolKind, ToolRunState as ApiRunState};
    use crate::events::ServiceEventBus;
    use crate::tools::runs::{RunRegistry, cancel_run, run_status, start_run};

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("写假 ffprobe 脚本");
        let mut permissions = std::fs::metadata(&path).expect("脚本元数据").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("设置脚本可执行");
        std::thread::sleep(Duration::from_millis(20));
        path
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-bitrate-unit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        dir
    }

    fn media_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_bitrate_media.json")
    }

    fn media_info_fixture() -> ffmpegfreeui_rs_core::probe::MediaInfo {
        let text = std::fs::read_to_string(media_fixture()).expect("读取媒体 fixture");
        ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture")
    }

    fn ffprobe_script(sleep_before_packets: &str, fail_marker: &str) -> String {
        format!(
            r#"#!/bin/sh
mode=media
bad=0
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
    *{fail_marker}*) bad=1 ;;
  esac
done
if [ "$mode" = packets ]; then
  sleep {sleep_before_packets}
  if [ "$bad" = 1 ]; then
    exit 1
  fi
  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\n'
  printf 'stream_index=1|pts_time=0.000000|dts_time=0.000000|duration_time=0.023000|size=278|flags=K__\n'
else
  cat "{}"
fi
"#,
            media_fixture().display()
        )
    }

    fn paths_for(ffprobe: PathBuf) -> FfmpegPaths {
        FfmpegPaths {
            ffmpeg: ffprobe.clone(),
            ffprobe,
            ffplay: None,
        }
    }

    fn inputs(names: &[&str]) -> Vec<BitrateInput> {
        names
            .iter()
            .map(|name| BitrateInput {
                path: PathBuf::from(name),
                selection: String::new(),
            })
            .collect()
    }

    fn join_with_timeout<T: Send + 'static>(
        worker: std::thread::JoinHandle<T>,
        timeout: Duration,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(worker.join());
        });
        rx.recv_timeout(timeout)
            .unwrap_or_else(|_| panic!("后台运行在 {timeout:?} 内未结束"))
            .unwrap_or_else(|_| panic!("后台运行线程 panic"))
    }

    fn wait_for_path(path: &Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "等待文件出现超时：{}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_proc_gone(pid: u32, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Path::new(&format!("/proc/{pid}")).exists() {
            assert!(Instant::now() < deadline, "进程 {pid} 在取消后仍存活");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn script_with_packets(media: &Path, packets_body: &str) -> String {
        format!(
            r#"#!/bin/sh
mode=media
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
  esac
done
if [ "$mode" = packets ]; then
{}
else
  cat "{}"
fi
"#,
            packets_body,
            media.display()
        )
    }

    fn limits_with(
        max_points_per_file: usize,
        max_points_per_run: usize,
        max_file_packet_bytes: usize,
    ) -> BitrateRunLimits {
        BitrateRunLimits {
            max_points_per_file,
            max_points_per_run,
            max_file_packet_bytes,
        }
    }

    #[test]
    fn bitrate_limits_default_to_shared_constants() {
        let limits = BitrateRunLimits::default();
        assert_eq!(limits.max_points_per_file, 600_000);
        assert_eq!(limits.max_points_per_run, 1_200_000);
        assert_eq!(MAX_FILE_PACKET_OUTPUT_BYTES, 128 * 1024 * 1024);
        assert_eq!(limits.max_file_packet_bytes, MAX_FILE_PACKET_OUTPUT_BYTES);
        assert_eq!(format_byte_limit(MAX_FILE_PACKET_OUTPUT_BYTES), "128 MiB");
    }

    fn wait_for_running_file(
        registry: &Arc<Mutex<RunRegistry>>,
        id: &str,
        expected: &str,
        timeout: Duration,
    ) -> crate::api::tools::ToolRunDto {
        let deadline = Instant::now() + timeout;
        loop {
            let status = run_status(registry, id).expect("运行状态应存在");
            if status.state == ApiRunState::Running
                && status.progress.message.as_deref() == Some(expected)
            {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "等待进入文件分析阶段超时：{status:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn runner_records_numeric_results_without_sink_and_omits_them_while_running() {
        let dir = temp_dir("success");
        let ffprobe = write_script(&dir, "ffprobe", &ffprobe_script("0.4", "unused"));
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/sample.mkv"]);
        let worker = std::thread::spawn(move || {
            run_bitrate_analysis(
                &process,
                &paths,
                handle,
                None,
                &files,
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &events,
            );
        });
        let running =
            wait_for_running_file(&registry, &id, "/videos/sample.mkv", Duration::from_secs(5));
        assert!(
            running.bitrate.is_none(),
            "运行中不返回完整分析结果：{running:?}"
        );
        worker.join().expect("比特率运行线程");
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "{done:?}");
        assert!(done.error.is_none());
        let bitrate = done.bitrate.as_ref().expect("无 sink 也应有逐文件结果");
        assert_eq!(bitrate.files.len(), 1);
        let file = &bitrate.files[0];
        assert_eq!(file.index, 0);
        assert_eq!(file.selected, "v:0, a:0");
        assert!(!file.available.is_empty());
        assert!(file.duration > 0.0);
        assert!(file.error.is_none());
        let analysis = file.analysis.as_ref().expect("应记录真实分析结果");
        assert!(analysis.point_count > 0);
        assert!(analysis.avg_kbps > 0.0);
        // 终态 DTO 仅输出摘要（不含 points）。
        let value = serde_json::to_value(&done).expect("序列化终态运行");
        assert!(
            value["bitrate"]["files"][0]["analysis"]
                .get("points")
                .is_none(),
            "终态 DTO 不得包含 points：{value}"
        );
        assert_eq!(
            value["bitrate"]["files"][0]["analysis"]["point_count"],
            serde_json::json!(analysis.point_count)
        );
        // 分页访问器可读取完整分析点。
        let page = crate::tools::runs::bitrate_points_page(&registry, &id, 0, 0, 8_192)
            .expect("终态应可读取比特率点数页");
        assert_eq!(page.total, analysis.point_count);
        assert_eq!(page.points.len(), analysis.point_count);
        assert!(!page.points.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_records_probe_and_packet_failures_per_file() {
        let dir = temp_dir("failures");
        let fixture = media_fixture();
        let script = format!(
            r#"#!/bin/sh
mode=media
bad=0
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
    *bad.mkv*) bad=1 ;;
  esac
done
if [ "$mode" = packets ]; then
  if [ "$bad" = 1 ]; then
    exit 1
  fi
  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\n'
  printf 'stream_index=1|pts_time=0.000000|dts_time=0.000000|duration_time=0.023000|size=278|flags=K__\n'
else
  case "$*" in
    *missing.mkv*) exit 1 ;;
  esac
  cat "{}"
fi
"#,
            fixture.display()
        );
        let ffprobe = write_script(&dir, "ffprobe", &script);
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/good.mkv", "/videos/bad.mkv", "/videos/missing.mkv"]);
        run_bitrate_analysis(
            &process,
            &paths,
            handle,
            None,
            &files,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &events,
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "部分失败不改变整轮完成");
        assert!(done.error.is_none(), "整轮不应把单文件失败升级为运行失败");
        let bitrate = done.bitrate.as_ref().expect("应记录逐文件结果");
        assert_eq!(bitrate.files.len(), 3);
        assert!(
            bitrate.files[0]
                .analysis
                .as_ref()
                .is_some_and(|a| a.point_count > 0)
        );
        assert!(bitrate.files[0].error.is_none());
        for (index, expected) in [(1usize, "bad.mkv"), (2usize, "missing.mkv")] {
            let file = &bitrate.files[index];
            assert!(file.analysis.is_none(), "失败文件不得伪造分析：{file:?}");
            assert!(file.error.is_some(), "{expected} 应带错误：{file:?}");
            assert_eq!(
                file.error_kind,
                Some(crate::api::tools::ToolBitrateFileErrorKind::Failed)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_records_stopped_file_and_partial_results_on_cancel() {
        let dir = temp_dir("cancel");
        let ffprobe = write_script(&dir, "ffprobe", &ffprobe_script("2", "unused"));
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let sink = Arc::new(RecordingBitrateSink::default());
        let sink_for_run: Arc<dyn BitrateSink> = sink.clone();
        let files = inputs(&["/videos/sample.mkv"]);
        let worker = std::thread::spawn(move || {
            run_bitrate_analysis(
                &process,
                &paths,
                handle,
                Some(sink_for_run),
                &files,
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &events,
            );
        });
        let _ = wait_for_running_file(&registry, &id, "/videos/sample.mkv", Duration::from_secs(5));
        // 新实现 probe 可取消；等待 stream 选择已写入（进入包读取阶段）再取消，
        // 保持原有“包读取期间取消且 selected 已确定”的断言不弱化。
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if sink
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.starts_with("streams:0:"))
            {
                break;
            }
            assert!(Instant::now() < deadline, "等待流选择事件超时");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(cancel_run(&registry, &id), "运行中应可取消");
        join_with_timeout(worker, Duration::from_secs(5));
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Cancelled, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("取消终态应返回已记录结果");
        assert_eq!(bitrate.files.len(), 1);
        assert_eq!(bitrate.files[0].selected, "v:0, a:0");
        assert!(bitrate.files[0].analysis.is_none());
        assert_eq!(
            bitrate.files[0].error_kind,
            Some(crate::api::tools::ToolBitrateFileErrorKind::Stopped)
        );
        assert_eq!(bitrate.files[0].error.as_deref(), Some("已停止"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct RecordingBitrateSink {
        events: Mutex<Vec<String>>,
    }

    impl BitrateSink for RecordingBitrateSink {
        fn bitrate_begin(
            &self,
            files: Vec<(String, String)>,
            _precision: BitratePrecision,
            _view: BitrateView,
        ) {
            self.events
                .lock()
                .unwrap()
                .push(format!("begin:{}", files.len()));
        }
        fn bitrate_begin_file(&self, index: usize) {
            self.events
                .lock()
                .unwrap()
                .push(format!("begin_file:{index}"));
        }
        fn bitrate_set_streams(
            &self,
            index: usize,
            selected: String,
            available: String,
            duration: f64,
        ) {
            self.events
                .lock()
                .unwrap()
                .push(format!("streams:{index}:{selected}:{available}:{duration}"));
        }
        fn bitrate_set_result(&self, index: usize, analysis: BitrateAnalysis) {
            self.events
                .lock()
                .unwrap()
                .push(format!("result:{index}:{}", analysis.points.len()));
        }
        fn bitrate_set_error(&self, index: usize, status: BitrateErrorKind, error: String) {
            self.events
                .lock()
                .unwrap()
                .push(format!("error:{index}:{status:?}:{error}"));
        }
        fn bitrate_finish(&self, cancelled: bool) {
            self.events
                .lock()
                .unwrap()
                .push(format!("finish:{cancelled}"));
        }
        fn bitrate_fail_all(&self, message: &str) {
            self.events
                .lock()
                .unwrap()
                .push(format!("fail_all:{message}"));
        }
    }

    #[test]
    fn runner_forwards_events_to_desktop_sink_unchanged() {
        let dir = temp_dir("sink");
        let ffprobe = write_script(&dir, "ffprobe", &ffprobe_script("0", "unused"));
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let sink = Arc::new(RecordingBitrateSink::default());
        let files = inputs(&["/videos/sample.mkv"]);
        run_bitrate_analysis(
            &process,
            &paths,
            handle,
            Some(sink.clone()),
            &files,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &events,
        );
        let recorded = sink.events.lock().unwrap().clone();
        assert_eq!(recorded[0], "begin:1");
        assert_eq!(recorded[1], "begin_file:0");
        assert!(recorded[2].starts_with("streams:0:v:0, a:0:"));
        assert!(recorded[3].starts_with("result:0:"));
        assert_eq!(recorded[4], "finish:false");
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed);
        assert!(done.bitrate.is_some(), "桌面 sink 存在时也记录结果");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_enforces_per_file_point_limit_and_keeps_other_files() {
        let dir = temp_dir("file-limit");
        let packets_body = r#"case "$*" in
  *big.mkv*)
    printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n'
    printf 'stream_index=0|pts_time=1.000000|dts_time=1.000000|duration_time=0.040000|size=1000|flags=___\n'
    printf 'stream_index=0|pts_time=2.000000|dts_time=2.000000|duration_time=0.040000|size=1000|flags=___\n'
    ;;
  *)
    printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n'
    ;;
esac"#;
        let ffprobe = write_script(
            &dir,
            "ffprobe",
            &script_with_packets(&media_fixture(), packets_body),
        );
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/good.mkv", "/videos/big.mkv"]);
        run_bitrate_analysis_with_limits(
            &process,
            &paths,
            handle,
            None,
            &files,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &events,
            limits_with(2, 100, MAX_FILE_PACKET_OUTPUT_BYTES),
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("逐文件结果");
        assert_eq!(bitrate.files.len(), 2);
        assert_eq!(
            bitrate.files[0]
                .analysis
                .as_ref()
                .expect("小文件应成功")
                .point_count,
            1
        );
        let big = &bitrate.files[1];
        assert!(big.analysis.is_none(), "超限文件不得伪造分析：{big:?}");
        assert_eq!(
            big.error_kind,
            Some(crate::api::tools::ToolBitrateFileErrorKind::Failed)
        );
        let error = big.error.as_deref().expect("超限错误");
        assert!(error.contains("单文件上限 2"), "错误应含上限：{error}");
        let error = crate::tools::runs::bitrate_points_page(&registry, &id, 1, 0, 8_192)
            .expect_err("失败文件无可用点数");
        assert_eq!(error.code, crate::api::error::ErrorCode::Conflict);
        let page = crate::tools::runs::bitrate_points_page(&registry, &id, 0, 0, 8_192)
            .expect("成功文件可读点数");
        assert_eq!(page.total, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_enforces_run_point_budget_before_setting_results() {
        let dir = temp_dir("run-limit");
        let packets_body = r#"case "$*" in
  *first.mkv*|*second.mkv*)
    printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n'
    printf 'stream_index=0|pts_time=1.000000|dts_time=1.000000|duration_time=0.040000|size=1000|flags=___\n'
    ;;
  *)
    printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n'
    ;;
esac"#;
        let ffprobe = write_script(
            &dir,
            "ffprobe",
            &script_with_packets(&media_fixture(), packets_body),
        );
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let sink = Arc::new(RecordingBitrateSink::default());
        let sink_for_run: Arc<dyn BitrateSink> = sink.clone();
        let files = inputs(&[
            "/videos/first.mkv",
            "/videos/second.mkv",
            "/videos/third.mkv",
        ]);
        run_bitrate_analysis_with_limits(
            &process,
            &paths,
            handle,
            Some(sink_for_run),
            &files,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &events,
            limits_with(10, 3, MAX_FILE_PACKET_OUTPUT_BYTES),
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("逐文件结果");
        assert_eq!(bitrate.files.len(), 3);
        assert_eq!(
            bitrate.files[0]
                .analysis
                .as_ref()
                .expect("第一文件应成功")
                .point_count,
            2
        );
        let second = &bitrate.files[1];
        assert!(
            second.analysis.is_none(),
            "运行预算超限不得写入结果：{second:?}"
        );
        assert_eq!(
            second.error_kind,
            Some(crate::api::tools::ToolBitrateFileErrorKind::Failed)
        );
        let error = second.error.as_deref().expect("预算错误");
        assert!(error.contains("本轮上限 3"), "错误应含本轮上限：{error}");
        assert_eq!(
            bitrate.files[2]
                .analysis
                .as_ref()
                .expect("剩余预算内的第三文件应成功")
                .point_count,
            1,
            "超限文件不占用预算，后续文件仍可保存"
        );
        let first_page = crate::tools::runs::bitrate_points_page(&registry, &id, 0, 0, 8_192)
            .expect("第一文件点数");
        assert_eq!(first_page.total, 2);
        let third_page = crate::tools::runs::bitrate_points_page(&registry, &id, 2, 0, 8_192)
            .expect("第三文件点数");
        assert_eq!(third_page.total, 1);
        let error = crate::tools::runs::bitrate_points_page(&registry, &id, 1, 0, 8_192)
            .expect_err("超限文件无可用点数");
        assert_eq!(error.code, crate::api::error::ErrorCode::Conflict);
        // 桌面 sink 同样只看到失败（预算判定先于任何 set_result）。
        let recorded = sink.events.lock().unwrap().clone();
        assert!(recorded.contains(&"result:0:2".to_owned()), "{recorded:?}");
        assert!(
            recorded
                .iter()
                .any(|event| event.starts_with("error:1:Failed:") && event.contains("本轮上限 3")),
            "桌面 sink 应收到预算超限错误：{recorded:?}"
        );
        assert!(!recorded.contains(&"result:1:2".to_owned()), "{recorded:?}");
        assert!(recorded.contains(&"result:2:1".to_owned()), "{recorded:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_stops_child_and_fails_file_when_packet_output_exceeds_byte_limit() {
        let dir = temp_dir("byte-limit");
        let pid_file = dir.join("ffprobe.pid");
        let packets_body = format!(
            r#"echo $$ > '{}'
i=0
while [ "$i" -lt 80 ]; do
  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\n'
  i=$((i + 1))
done
sleep 10"#,
            pid_file.display()
        );
        let ffprobe = write_script(
            &dir,
            "ffprobe",
            &script_with_packets(&media_fixture(), &packets_body),
        );
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/sample.mkv"]);
        let started = Instant::now();
        run_bitrate_analysis_with_limits(
            &process,
            &paths,
            handle,
            None,
            &files,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &events,
            limits_with(600_000, 1_200_000, 256),
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "包输出超限后应终止进程树而非等待其自然结束（实际 {:?}）",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file)
            .expect("ffprobe pid 文件")
            .trim()
            .parse::<u32>()
            .expect("pid");
        wait_proc_gone(pid, Duration::from_secs(2));
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("逐文件结果");
        let file = &bitrate.files[0];
        assert!(file.analysis.is_none(), "超限文件不得伪造分析：{file:?}");
        assert_eq!(
            file.error_kind,
            Some(crate::api::tools::ToolBitrateFileErrorKind::Failed)
        );
        let error = file.error.as_deref().expect("包输出超限错误");
        assert!(error.contains("包输出"), "错误应说明包输出：{error}");
        assert!(error.contains("上限"), "错误应说明上限：{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_cancels_slow_probe_and_marks_current_and_unprocessed_files_stopped() {
        let dir = temp_dir("probe-cancel");
        let pid_file = dir.join("probe.pid");
        let script = format!("#!/bin/sh\necho $$ > '{}'\nsleep 30\n", pid_file.display());
        let ffprobe = write_script(&dir, "ffprobe", &script);
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/a.mkv", "/videos/b.mkv", "/videos/c.mkv"]);
        let worker = std::thread::spawn(move || {
            run_bitrate_analysis(
                &process,
                &paths,
                handle,
                None,
                &files,
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &events,
            );
        });
        let _ = wait_for_running_file(&registry, &id, "/videos/a.mkv", Duration::from_secs(5));
        wait_for_path(&pid_file, Duration::from_secs(5));
        let pid = std::fs::read_to_string(&pid_file)
            .expect("probe pid 文件")
            .trim()
            .parse::<u32>()
            .expect("pid");
        let cancel_at = Instant::now();
        assert!(cancel_run(&registry, &id), "运行中应可取消");
        join_with_timeout(worker, Duration::from_secs(5));
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "慢 probe 取消应及时结束（实际 {:?}）",
            cancel_at.elapsed()
        );
        wait_proc_gone(pid, Duration::from_secs(2));
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Cancelled, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("取消终态应带文件槽位");
        assert_eq!(bitrate.files.len(), 3);
        for file in &bitrate.files {
            assert!(file.analysis.is_none(), "取消不得伪造分析：{file:?}");
            assert_eq!(
                file.error_kind,
                Some(crate::api::tools::ToolBitrateFileErrorKind::Stopped)
            );
            assert_eq!(file.error.as_deref(), Some("已停止"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_probe_does_not_wait_for_lingering_descendant_after_natural_exit() {
        let dir = temp_dir("probe-lingering");
        let pid_file = dir.join("probe-child.pid");
        let script = format!(
            r#"#!/bin/sh
mode=media
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
  esac
done
if [ "$mode" = packets ]; then
  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n'
else
  sleep 30 &
  echo $! > '{}'
  cat "{}"
  exit 0
fi
"#,
            pid_file.display(),
            media_fixture().display()
        );
        let ffprobe = write_script(&dir, "ffprobe", &script);
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/sample.mkv"]);
        let worker = std::thread::spawn(move || {
            run_bitrate_analysis(
                &process,
                &paths,
                handle,
                None,
                &files,
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &events,
            );
        });
        let _ = wait_for_running_file(&registry, &id, "/videos/sample.mkv", Duration::from_secs(5));
        wait_for_path(&pid_file, Duration::from_secs(5));
        let pid = std::fs::read_to_string(&pid_file)
            .expect("probe 后代 pid 文件")
            .trim()
            .parse::<u32>()
            .expect("pid");
        join_with_timeout(worker, Duration::from_secs(5));
        wait_proc_gone(pid, Duration::from_secs(2));
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("逐文件摘要");
        let summary = bitrate.files[0]
            .analysis
            .as_ref()
            .expect("probe 应成功并得到摘要");
        assert_eq!(summary.point_count, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_cancels_slow_packets_with_grandchild_holding_stdout() {
        let dir = temp_dir("packet-cancel-grandchild");
        let pid_file = dir.join("grandchild.pid");
        let script = format!(
            r#"#!/bin/sh
mode=media
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
  esac
done
if [ "$mode" = packets ]; then
  sleep 30 &
  echo $! > '{}'
  wait
else
  cat "{}"
fi
"#,
            pid_file.display(),
            media_fixture().display()
        );
        let ffprobe = write_script(&dir, "ffprobe", &script);
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/sample.mkv"]);
        let worker = std::thread::spawn(move || {
            run_bitrate_analysis(
                &process,
                &paths,
                handle,
                None,
                &files,
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &events,
            );
        });
        let _ = wait_for_running_file(&registry, &id, "/videos/sample.mkv", Duration::from_secs(5));
        wait_for_path(&pid_file, Duration::from_secs(5));
        let pid = std::fs::read_to_string(&pid_file)
            .expect("孙进程 pid 文件")
            .trim()
            .parse::<u32>()
            .expect("pid");
        let cancel_at = Instant::now();
        assert!(cancel_run(&registry, &id), "运行中应可取消");
        join_with_timeout(worker, Duration::from_secs(5));
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "带孙进程的包读取取消不应等待孙进程自然退出（实际 {:?}）",
            cancel_at.elapsed()
        );
        wait_proc_gone(pid, Duration::from_secs(2));
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Cancelled, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("取消终态应带文件槽位");
        assert_eq!(bitrate.files.len(), 1);
        assert_eq!(
            bitrate.files[0].error_kind,
            Some(crate::api::tools::ToolBitrateFileErrorKind::Stopped)
        );
        assert_eq!(bitrate.files[0].error.as_deref(), Some("已停止"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_keeps_completed_file_and_marks_unprocessed_stopped_for_record_and_sink() {
        let dir = temp_dir("cancel-partial-sink");
        let packets_body = r#"case "$*" in
  *slow.mkv*) sleep 30 ;;
  *)
    printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n'
    printf 'stream_index=0|pts_time=1.000000|dts_time=1.000000|duration_time=0.040000|size=1000|flags=___\n'
    ;;
esac"#;
        let ffprobe = write_script(
            &dir,
            "ffprobe",
            &script_with_packets(&media_fixture(), packets_body),
        );
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let sink = Arc::new(RecordingBitrateSink::default());
        let sink_for_run: Arc<dyn BitrateSink> = sink.clone();
        let files = inputs(&["/videos/first.mkv", "/videos/slow.mkv", "/videos/third.mkv"]);
        let worker = std::thread::spawn(move || {
            run_bitrate_analysis(
                &process,
                &paths,
                handle,
                Some(sink_for_run),
                &files,
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &events,
            );
        });
        let _ = wait_for_running_file(&registry, &id, "/videos/slow.mkv", Duration::from_secs(5));
        let cancel_at = Instant::now();
        assert!(cancel_run(&registry, &id), "运行中应可取消");
        join_with_timeout(worker, Duration::from_secs(5));
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "取消应及时结束（实际 {:?}）",
            cancel_at.elapsed()
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Cancelled, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("取消终态应带文件槽位");
        assert_eq!(bitrate.files.len(), 3);
        let first = &bitrate.files[0];
        assert_eq!(
            first
                .analysis
                .as_ref()
                .expect("已完成文件应保留结果")
                .point_count,
            2
        );
        assert_eq!(first.selected, "v:0, a:0");
        for (index, expected) in [(1usize, "slow.mkv"), (2usize, "third.mkv")] {
            let file = &bitrate.files[index];
            assert!(file.analysis.is_none(), "{expected} 不得伪造分析：{file:?}");
            assert_eq!(
                file.error_kind,
                Some(crate::api::tools::ToolBitrateFileErrorKind::Stopped)
            );
            assert_eq!(file.error.as_deref(), Some("已停止"));
        }
        let recorded = sink.events.lock().unwrap().clone();
        assert!(
            recorded.contains(&"result:0:2".to_owned()),
            "桌面 sink 应收到已完成文件结果：{recorded:?}"
        );
        assert!(
            recorded.contains(&"error:1:Stopped:已停止".to_owned()),
            "桌面 sink 应收到当前文件停止：{recorded:?}"
        );
        assert!(
            recorded.contains(&"error:2:Stopped:已停止".to_owned()),
            "桌面 sink 应收到未处理文件停止：{recorded:?}"
        );
        assert!(
            recorded.contains(&"finish:true".to_owned()),
            "桌面 sink 应收到 finish(true)：{recorded:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_run_at_entry_still_carries_file_slots() {
        let paths = paths_for(PathBuf::from("/nonexistent/ffprobe"));
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = inputs(&["/videos/a.mkv", "/videos/b.mkv"]);
        assert!(cancel_run(&registry, &id), "启动后应立即接受取消");
        run_bitrate_analysis(
            &process,
            &paths,
            handle,
            None,
            &files,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &events,
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Cancelled, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("取消终态应带文件槽位");
        assert_eq!(bitrate.files.len(), 2);
        for file in &bitrate.files {
            assert!(file.analysis.is_none());
            assert_eq!(
                file.error_kind,
                Some(crate::api::tools::ToolBitrateFileErrorKind::Stopped)
            );
            assert_eq!(file.error.as_deref(), Some("已停止"));
        }
    }

    #[test]
    fn runner_reports_packet_read_errors_without_partial_success() {
        let dir = temp_dir("read-error");
        let packets_file = dir.join("packets.bin");
        let packets_bytes: &[u8] = b"stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n\xff\xfe\n";
        std::fs::write(&packets_file, packets_bytes).expect("写包输出 fixture");
        let packets_body = format!("cat '{}'", packets_file.display());
        let ffprobe = write_script(
            &dir,
            "ffprobe",
            &script_with_packets(&media_fixture(), &packets_body),
        );
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = vec![BitrateInput {
            path: PathBuf::from("/videos/sample.mkv"),
            selection: "v:0".to_owned(),
        }];
        run_bitrate_analysis(
            &process,
            &paths,
            handle,
            None,
            &files,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &events,
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("逐文件结果");
        let file = &bitrate.files[0];
        assert!(
            file.analysis.is_none(),
            "读取错误不得保留部分成功结果：{file:?}"
        );
        assert_eq!(
            file.error_kind,
            Some(crate::api::tools::ToolBitrateFileErrorKind::Failed)
        );
        let error = file.error.as_deref().expect("读取错误");
        assert!(
            error.contains("读取 ffprobe 包数据失败"),
            "错误应明确：{error}"
        );
        // 与 core 读取路径一致：finish 成功时报读取错误，不返回部分成功。
        let core_error = bitrate::analyze_selected_with_limit(
            std::io::Cursor::new(packets_bytes),
            &media_info_fixture(),
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[0],
            bitrate::MAX_POINTS_PER_FILE,
        )
        .expect_err("core 应报读取错误");
        assert_eq!(
            error,
            core_error.to_string(),
            "service worker 与 core 读取错误文案应对齐"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_and_core_align_on_read_error_and_per_keyframe_limit_precedence() {
        let dir = temp_dir("read-error-limit-precedence");
        let packets_file = dir.join("packets.bin");
        let packets_bytes: &[u8] = b"stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\nstream_index=0|pts_time=1.000000|dts_time=1.000000|duration_time=0.040000|size=1000|flags=K__\n\xff\xfe\n";
        std::fs::write(&packets_file, packets_bytes).expect("写包输出 fixture");
        let packets_body = format!("cat '{}'", packets_file.display());
        let ffprobe = write_script(
            &dir,
            "ffprobe",
            &script_with_packets(&media_fixture(), &packets_body),
        );
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let files = vec![BitrateInput {
            path: PathBuf::from("/videos/sample.mkv"),
            selection: "v:0".to_owned(),
        }];
        run_bitrate_analysis_with_limits(
            &process,
            &paths,
            handle,
            None,
            &files,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &events,
            limits_with(1, 100, MAX_FILE_PACKET_OUTPUT_BYTES),
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Completed, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("逐文件结果");
        let file = &bitrate.files[0];
        assert!(file.analysis.is_none(), "失败不得保留部分结果：{file:?}");
        let error = file.error.as_deref().expect("上限错误");
        let core_error = bitrate::analyze_selected_with_limit(
            std::io::Cursor::new(packets_bytes),
            &media_info_fixture(),
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[0],
            1,
        )
        .expect_err("core PerKeyframe 上限错误应优先");
        assert!(
            core_error.to_string().contains("单文件上限 1"),
            "core 错误：{core_error}"
        );
        assert_eq!(
            error,
            core_error.to_string(),
            "worker 与 core 的错误优先级/文案应对齐"
        );
        assert!(
            !error.contains("读取 ffprobe 包数据失败"),
            "点数上限应优先于读取错误：{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runner_retains_current_file_when_cancel_arrives_after_worker_success() {
        let dir = temp_dir("cancel-after-worker-success");
        let packets_body = r#"printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n'
exec 1>&-
sleep 30"#;
        let ffprobe = write_script(
            &dir,
            "ffprobe",
            &script_with_packets(&media_fixture(), packets_body),
        );
        let paths = paths_for(ffprobe);
        let process = ToolProcess::platform();
        let registry = Arc::new(Mutex::new(RunRegistry::default()));
        let (handle, id) = start_run(&registry, ToolKind::Bitrate);
        let events = ServiceEventBus::new();
        let (outcome_tx, outcome_rx) = mpsc::channel();
        let files = inputs(&["/videos/sample.mkv", "/videos/next.mkv"]);
        let worker = std::thread::spawn(move || {
            // 测试专用观察点：主线程已接收 worker 的 Success（child 仍 sleep）。
            super::packet_outcome_observer::set_worker_outcome_sender(Some(outcome_tx));
            run_bitrate_analysis(
                &process,
                &paths,
                handle,
                None,
                &files,
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &events,
            );
        });
        let _ = wait_for_running_file(&registry, &id, "/videos/sample.mkv", Duration::from_secs(5));
        let observed = outcome_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("等待主线程接收 worker 成功结果");
        assert_eq!(observed, 0, "应为当前文件（index 0）的 worker 结果");
        // 此刻 stdout 已 EOF、worker 已聚合成功并发送结果，但 ffprobe 仍在 sleep。
        let cancel_at = Instant::now();
        assert!(cancel_run(&registry, &id), "worker 成功后仍可取消");
        join_with_timeout(worker, Duration::from_secs(5));
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "取消不应等待 child 自然退出（实际 {:?}）",
            cancel_at.elapsed()
        );
        let done = run_status(&registry, &id).expect("终态状态");
        assert_eq!(done.state, ApiRunState::Cancelled, "{done:?}");
        let bitrate = done.bitrate.as_ref().expect("取消终态应带文件槽位");
        assert_eq!(bitrate.files.len(), 2);
        let current = &bitrate.files[0];
        let summary = current
            .analysis
            .as_ref()
            .expect("已完整读取且聚合成功的当前文件应保留结果");
        assert_eq!(summary.point_count, 1);
        assert!(
            current.error.is_none(),
            "保留文件不得被取消覆盖：{current:?}"
        );
        assert_eq!(current.error_kind, None);
        let unprocessed = &bitrate.files[1];
        assert!(unprocessed.analysis.is_none());
        assert_eq!(
            unprocessed.error_kind,
            Some(crate::api::tools::ToolBitrateFileErrorKind::Stopped)
        );
        assert_eq!(unprocessed.error.as_deref(), Some("已停止"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
