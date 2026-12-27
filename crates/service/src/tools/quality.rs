//! 质量评测：规划（VMAF 模型准备/媒体探测/命令构建）、后台执行（实时帧/stats 解析/
//! 硬解失败回退/失败隔离/取消）与「检查其他 VMAF 模型」后台运行。
//!
//! 运行状态通过 [`QualitySink`] 镜像给桌面 UI；service 侧同时更新运行注册表（Web 查询）。
//! VMAF 模型列表/HDR/CUDA 与模型验证全部经共享 [`FfmpegService`]。

use std::collections::VecDeque;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::tools::quality::{
    self, QualityCandidate, QualityCommand, QualityJob, QualityMetric, QualityResult,
    VMAF_MODEL_VALIDATE_TIMEOUT, VmafModel, VmafPool,
};
use ffmpegfreeui_rs_core::tools::{ToolCommand, ToolProgram};
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

use crate::api::tools::{QualityMetricDto, QualityRequest, VmafPoolDto};
use crate::events::{NoticeLevel, ServiceEvent, ServiceEventBus};
use crate::ffmpeg::FfmpegService;

use super::plan::PlanContext;
use super::runs::{
    ProcessSpec, ProcessStdio, QualityBegin, QualitySink, RunHandle, ToolProcess, VmafCheckSink,
};

/// 质量评测规划结果（不创建目录/不写文件/不入队）。
#[derive(Debug, Clone)]
pub struct QualityPlan {
    /// 任务（`stats_dir` 已分配路径但未创建）。
    pub job: QualityJob,
    /// 规划命令（含 VMAF 预失败项）。
    pub commands: Vec<QualityCommand>,
    /// AUTO/手动模型说明（UI 显示/记录）。
    pub note: String,
    /// 非阻断警告（模型说明/帧率差异/预失败项）。
    pub warnings: Vec<String>,
    /// 阻断错误。
    pub errors: Vec<String>,
}

impl Default for QualityPlan {
    fn default() -> Self {
        Self {
            job: QualityJob {
                reference: PathBuf::new(),
                reference_media: None,
                candidates: Vec::new(),
                metrics: Vec::new(),
                model: None,
                subsample: 1,
                pool: VmafPool::Mean,
                start: 0.0,
                duration: None,
                stats_dir: PathBuf::new(),
                threads: None,
                vmaf_cuda: false,
            },
            commands: Vec::new(),
            note: String::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
        }
    }
}

fn map_metric(dto: QualityMetricDto) -> QualityMetric {
    match dto {
        QualityMetricDto::Psnr => QualityMetric::Psnr,
        QualityMetricDto::Ssim => QualityMetric::Ssim,
        QualityMetricDto::Vmaf => QualityMetric::Vmaf,
        QualityMetricDto::Xpsnr => QualityMetric::Xpsnr,
    }
}

fn map_pool(dto: VmafPoolDto) -> VmafPool {
    match dto {
        VmafPoolDto::Mean => VmafPool::Mean,
        VmafPoolDto::HarmonicMean => VmafPool::HarmonicMean,
        VmafPoolDto::Min => VmafPool::Min,
    }
}

/// 模型标签是否本地 `.json` 模型（路径分隔符或 `.json` 扩展名）。
pub(super) fn is_local_model_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    lower.ends_with(".json") || label.contains('/') || label.contains('\\')
}

/// 纯规划质量评测请求：只使用请求内媒体信息与注入的 [`PlanContext`] 数据；不探测/不读盘。
///
/// - 媒体信息缺失/探测由 `ToolService::prepare_plan` 在 `run`/`plan_prepared` 中完成并回填；
/// - AUTO VMAF 模型：上下文含模型列表时按 `build_vmaf_model_items/select_auto_vmaf_model` 选型；
///   未注入时按 core 默认模型规划（运行时由 prepare/run 注入真实模型列表后自动选型）；
/// - 本地模型文件存在性由 prepare 校验并注入 `quality_model_error`（VMAF 预失败隔离）；
/// - 统计目录：上下文未注入时使用确定性占位路径（不创建目录）。
pub fn plan_quality(context: &PlanContext, request: &QualityRequest) -> QualityPlan {
    let mut plan = QualityPlan::default();
    let reference_text = request.reference.trim();
    if reference_text.is_empty() {
        plan.errors.push("请先选择原视频".to_owned());
        return plan;
    }
    if request.candidates.is_empty() {
        plan.errors.push("请先添加对比文件".to_owned());
        return plan;
    }
    if request.metrics.is_empty() {
        plan.errors.push("请至少选择一个评测项目".to_owned());
        return plan;
    }
    let reference = PathBuf::from(reference_text);
    let metrics: Vec<QualityMetric> = request.metrics.iter().copied().map(map_metric).collect();
    let reference_media = request.reference_media.clone();
    let reference_video = reference_media
        .as_ref()
        .and_then(|media| media.primary_video());
    let width = reference_video.and_then(|video| video.width).unwrap_or(0);
    let height = reference_video.and_then(|video| video.height).unwrap_or(0);
    let fps = reference_video
        .and_then(|video| video.frame_rate())
        .unwrap_or(0.0);
    let is_hdr = reference_video
        .is_some_and(|video| quality::is_hdr_transfer(video.color_transfer.as_deref()));
    let candidates: Vec<QualityCandidate> = request
        .candidates
        .iter()
        .map(|candidate| {
            QualityCandidate::new(
                PathBuf::from(candidate.path.trim()),
                candidate.media.clone(),
            )
        })
        .collect();

    // 3FUI 原版对两路各写自己的源帧率 -r；帧率不同时逐帧指标可能偏低（仅提示）。
    let mut frame_rate_note = None;
    for candidate in &candidates {
        let candidate_rate = candidate
            .media
            .as_ref()
            .and_then(|media| media.primary_video())
            .and_then(|video| video.frame_rate())
            .unwrap_or(0.0);
        if candidate_rate > 0.0 && fps > 0.0 && (candidate_rate - fps).abs() > 0.01 {
            frame_rate_note = Some(format!(
                "；两路帧率不同（候选 {candidate_rate:.2} / 参考 {fps:.2}），按两路各自帧率逐帧对比，PSNR/SSIM 可能偏低"
            ));
            break;
        }
    }

    // VMAF 模型准备：AUTO/模型准备失败只废 VMAF 项，其余指标继续（3FUI 失败隔离）。
    let mut note = String::new();
    let mut model = None;
    let mut vmaf_cuda = request.vmaf_cuda;
    let mut model_error = None;
    if metrics.contains(&QualityMetric::Vmaf) {
        match request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
        {
            None => {
                if let (Some(names), Some(_)) = (&context.vmaf_models, reference_video) {
                    let cuda = context.vmaf_cuda.unwrap_or(false);
                    let items = quality::build_vmaf_model_items(names, cuda);
                    match quality::select_auto_vmaf_model(&items, width, height, fps, is_hdr) {
                        Ok((item, auto_note)) => {
                            model = Some(item.model);
                            vmaf_cuda = item.use_cuda;
                            note = auto_note;
                        }
                        Err(error) => {
                            model_error = Some(format!("VMAF 模型准备失败：{error}"));
                        }
                    }
                } else {
                    // 纯规划无模型数据：按 core 默认模型规划（不探测）；运行时注入后自动选型。
                    note =
                        "AUTO（未注入 VMAF 模型数据，按默认模型规划；运行时自动选型）".to_owned();
                }
                if model_error.is_none() {
                    model_error = context.quality_model_error.clone();
                }
            }
            Some(label) => {
                if is_local_model_label(label) {
                    model = Some(VmafModel::file(Path::new(label)));
                    if let Some(error) = &context.quality_model_error {
                        model_error = Some(error.clone());
                    }
                } else {
                    model = Some(VmafModel::builtin(label));
                    let mut manual_note = format!("手动模型：{label}");
                    if vmaf_cuda {
                        manual_note.push_str(" · CUDA");
                    }
                    if fps > 60.0
                        && quality::parse_vmaf_model_item(label)
                            .is_some_and(|item| item.version_major == 1)
                    {
                        manual_note.push_str(
                            "；HFR 比普通版更合理，但已超出其明确的约 50/60 fps 校准区间，结果仅供参考。",
                        );
                    }
                    note = manual_note;
                }
            }
        }
        if let Some(error) = &model_error {
            note = error.clone();
        }
    }
    if let Some(extra) = frame_rate_note {
        note.push_str(&extra);
    }

    let stats_dir = context.quality_stats_dir.clone().unwrap_or_else(|| {
        // 确定性占位（不创建目录、不使用时钟/原子计数）。
        let mut hasher = sha2::Sha256::new();
        use sha2::Digest as _;
        hasher.update(serde_json::to_vec(request).unwrap_or_default());
        let digest = hasher.finalize();
        let mut id = String::with_capacity(32);
        for byte in &digest[..16] {
            use std::fmt::Write as _;
            let _ = write!(id, "{byte:02x}");
        }
        context.tmp_dir.join("quality").join(format!("plan-{id}"))
    });
    let job = QualityJob {
        reference,
        reference_media,
        candidates,
        metrics,
        model,
        subsample: request.subsample,
        pool: map_pool(request.pool),
        start: request.start,
        duration: request.duration,
        stats_dir,
        threads: request.threads,
        vmaf_cuda,
    };
    let commands = match quality::plan_jobs_with_vmaf_error(&job, model_error.as_deref()) {
        Ok(commands) => commands,
        Err(error) => {
            plan.errors.push(error.to_string());
            return plan;
        }
    };
    let mut warnings = Vec::new();
    if !note.is_empty() {
        warnings.push(note.clone());
    }
    for command in &commands {
        if let Some(error) = &command.prefailed {
            warnings.push(format!(
                "{}：{} 预失败：{error}",
                command.candidate.display(),
                command.metric.label()
            ));
        }
    }
    plan.job = job;
    plan.commands = commands;
    plan.note = note;
    plan.warnings = warnings;
    plan
}

/// 无桌面镜像时的空实现（Web/测试）。
struct NoopQualitySink;

impl QualitySink for NoopQualitySink {
    fn quality_begin(&self, _begin: QualityBegin) {}
    fn quality_begin_file(&self, _path: &str) {}
    fn quality_begin_metric(&self, _path: &str, _metric: QualityMetric) {}
    fn quality_reset_live_metric(&self, _path: &str, _metric: QualityMetric) {}
    fn quality_log(&self, _line: &str) {}
    fn quality_finish_metric(&self, _path: &str, _metric: QualityMetric, _result: &QualityResult) {}
    fn quality_fail_metric(&self, _path: &str, _metric: QualityMetric, _error: &str) {}
    fn quality_cancel_metric(&self, _path: &str, _metric: QualityMetric) {}
    fn quality_finish_file(&self, _path: &str) {}
    fn quality_set_processed_frames(&self, _path: &str, _metric: QualityMetric, _frames: u32) {}
    fn quality_append_live_frames(
        &self,
        _path: &str,
        _metric: QualityMetric,
        _frames: &[(u32, f64)],
    ) {
    }
    fn quality_replace_live_frames(
        &self,
        _path: &str,
        _metric: QualityMetric,
        _frames: &[(u32, f64)],
    ) {
    }
    fn quality_finish(&self, _cancelled: bool, _error: Option<&str>) {}
}

/// 后台执行一轮质量评测：逐命令更新运行状态与桌面镜像，支持取消与实时帧数。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_quality_commands(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    handle: RunHandle,
    sink: Option<Arc<dyn QualitySink>>,
    begin: QualityBegin,
    commands: &[QualityCommand],
    events: &ServiceEventBus,
    background_log: &Arc<Mutex<VecDeque<String>>>,
) {
    let sink: Arc<dyn QualitySink> = sink.unwrap_or_else(|| Arc::new(NoopQualitySink));
    let is_cancelled = || handle.is_cancelled() || sink.quality_cancel_requested();
    sink.quality_begin(begin.clone());
    handle.set_running(None, Some(format!("质量评测：{}", begin.reference)));
    let mut cancelled = false;
    for command in commands {
        if is_cancelled() {
            cancelled = true;
            break;
        }
        let path = command.candidate.to_string_lossy().into_owned();
        sink.quality_begin_file(&path);
        sink.quality_begin_metric(&path, command.metric);
        handle.set_running(None, Some(format!("{}：{path}", command.metric.label())));
        // 3FUI 失败隔离：运行前已判定失败的 VMAF 项不启动 FFmpeg，只记录原因并继续其他指标。
        if let Some(error) = &command.prefailed {
            sink.quality_reset_live_metric(&path, command.metric);
            sink.quality_log(&format!(
                "文件：{path}\n项目：{}\n本项结果：{}，{error}",
                command.metric.label(),
                quality::metric_failure_text(command.metric, error, true)
            ));
            sink.quality_fail_metric(&path, command.metric, error);
            sink.quality_finish_file(&path);
            continue;
        }
        let mut attempt_command: &ToolCommand = &command.command;
        let mut using_fallback = false;
        loop {
            let program = match attempt_command.program {
                ToolProgram::Ffmpeg => paths.ffmpeg.clone(),
                ToolProgram::Ffprobe => paths.ffprobe.clone(),
            };
            sink.quality_log(&format!(
                "文件：{path}\n项目：{}\n命令行：{} {}",
                command.metric.label(),
                program.display(),
                attempt_command.argv.join(" ")
            ));
            match run_quality_attempt(
                process,
                &program,
                attempt_command,
                &*sink,
                &is_cancelled,
                &path,
                command,
            ) {
                QualityAttemptOutcome::SpawnFailed(error) => {
                    sink.quality_fail_metric(&path, command.metric, &error);
                    break;
                }
                QualityAttemptOutcome::Cancelled => {
                    cancelled = true;
                    sink.quality_cancel_metric(&path, command.metric);
                    sink.quality_finish_file(&path);
                    break;
                }
                QualityAttemptOutcome::Finished { success, stderr } => {
                    if success {
                        let stats_text = quality_stats_text(command);
                        let result =
                            quality::parse_stats(command.metric, &stats_text, &stderr, begin.pool);
                        if result.summary.is_some() {
                            sink.quality_finish_metric(&path, command.metric, &result);
                            sink.quality_log(&format!("本项结果：{}", result.summary_text()));
                            events.publish(ServiceEvent::Notice {
                                level: NoticeLevel::Info,
                                text: format!(
                                    "质量评测完成（{}，候选 {}）：{}",
                                    command.metric.label(),
                                    command.candidate.display(),
                                    result.summary_text()
                                ),
                                key: None,
                            });
                        } else {
                            let error = "未能解析评测结果".to_owned();
                            sink.quality_fail_metric(&path, command.metric, &error);
                            sink.quality_log(&format!(
                                "本项结果：{}，{error}",
                                quality::metric_failure_text(command.metric, &error, true)
                            ));
                        }
                        break;
                    }
                    // exit != 0：硬解命令失败后自动用软件解码重试一次；
                    // 回退也失败才把该项判失败。
                    if !using_fallback && let Some(fallback) = &command.fallback {
                        sink.quality_log("硬解失败，回退软件解码");
                        sink.quality_reset_live_metric(&path, command.metric);
                        // 清掉失败尝试可能留下的部分 stats/JSON，避免回退解析到旧数据。
                        remove_quality_artifacts(command);
                        attempt_command = fallback;
                        using_fallback = true;
                        continue;
                    }
                    let error = super::last_stderr_error(&stderr);
                    sink.quality_fail_metric(&path, command.metric, &error);
                    sink.quality_log(&format!(
                        "本项结果：{}，{error}",
                        quality::metric_failure_text(command.metric, &error, true)
                    ));
                    break;
                }
            }
        }
        if cancelled {
            break;
        }
        sink.quality_finish_file(&path);
        // 清理本命令产物（3FUI 也在结束后删除临时文件）。
        remove_quality_artifacts(command);
    }
    if cancelled {
        sink.quality_finish(true, None);
        handle.mark_cancelled();
    } else {
        sink.quality_finish(false, None);
        handle.set_running(Some(100.0), None);
        handle.complete(Vec::new());
    }
    if let Ok(mut log) = background_log.lock() {
        log.push_back(format!("质量评测任务结束：{}", begin.reference));
    }
}

/// 单次质量评测命令（主命令或软件回退命令）的执行结果。
enum QualityAttemptOutcome {
    /// 无法启动/读取 stderr（不触发回退，直接判该项失败）。
    SpawnFailed(String),
    /// 用户取消；已终止子进程。
    Cancelled,
    /// 进程结束（`success` 为 exit 0）。
    Finished { success: bool, stderr: String },
}

/// 运行中实时数据轮询间隔（stderr 仍按 100ms 读取帧进度；stats 文件避免每 100ms 重读）。
const QUALITY_LIVE_POLL_INTERVAL: Duration = Duration::from_millis(300);
const QUALITY_LIVE_READ_CHUNK: usize = 1024 * 1024;

/// 运行中增量读取当前命令的 stats/JSON；只保留尚未成行的尾部字节，避免重复解析整份文件。
struct LiveMetricReader {
    metric: QualityMetric,
    stats_path: Option<PathBuf>,
    vmaf_log_path: Option<PathBuf>,
    offset: u64,
    pending: Vec<u8>,
    vmaf_log_len: u64,
}

impl LiveMetricReader {
    fn new(command: &QualityCommand) -> Self {
        Self {
            metric: command.metric,
            stats_path: command.stats_path.clone(),
            vmaf_log_path: command.vmaf_log_path.clone(),
            offset: 0,
            pending: Vec::new(),
            vmaf_log_len: 0,
        }
    }

    fn poll(&mut self, sink: &dyn QualitySink, path: &str) {
        if self.metric == QualityMetric::Vmaf {
            self.poll_vmaf_prefix(sink, path);
        } else {
            self.poll_stats_lines(sink, path);
        }
    }

    /// PSNR/SSIM/XPSNR stats 按行追加：每次只读新增字节，半行留在 `pending` 等下次补齐。
    fn poll_stats_lines(&mut self, sink: &dyn QualitySink, path: &str) {
        let Some(file_path) = self.stats_path.as_ref() else {
            return;
        };
        let Ok(mut file) = std::fs::File::open(file_path) else {
            return;
        };
        let Ok(metadata) = file.metadata() else {
            return;
        };
        let len = metadata.len();
        if len < self.offset {
            self.offset = 0;
            self.pending.clear();
        }
        if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut chunk = Vec::new();
        let Ok(count) = file
            .take(QUALITY_LIVE_READ_CHUNK as u64)
            .read_to_end(&mut chunk)
        else {
            return;
        };
        if count == 0 {
            return;
        }
        self.offset += count as u64;
        self.pending.extend_from_slice(&chunk);
        let Some(last_newline) = self.pending.iter().rposition(|byte| *byte == b'\n') else {
            return;
        };
        let complete: Vec<u8> = self.pending.drain(..=last_newline).collect();
        let text = String::from_utf8_lossy(&complete);
        let points: Vec<(u32, f64)> = text
            .lines()
            .filter_map(|line| quality::parse_stats_frame_line(self.metric, line))
            .collect();
        if !points.is_empty() {
            sink.quality_append_live_frames(path, self.metric, &points);
        }
    }

    /// libvmaf 的 JSON 通常只在进程 uninit 时写出；若日志增长，则容忍半 JSON 尾部并更新已有帧。
    fn poll_vmaf_prefix(&mut self, sink: &dyn QualitySink, path: &str) {
        let Some(file_path) = self.vmaf_log_path.as_ref() else {
            return;
        };
        let Ok(metadata) = std::fs::metadata(file_path) else {
            return;
        };
        let len = metadata.len();
        if len == 0 {
            self.vmaf_log_len = 0;
            return;
        }
        if len == self.vmaf_log_len {
            return;
        }
        let Ok(text) = std::fs::read_to_string(file_path) else {
            return;
        };
        self.vmaf_log_len = len;
        let partial = quality::parse_partial_stats(QualityMetric::Vmaf, &text);
        if !partial.frames.is_empty() {
            sink.quality_replace_live_frames(path, self.metric, &partial.frames);
        }
    }
}

/// 执行一次质量评测命令并收集 stderr/进度；主命令与软件回退共用。
fn run_quality_attempt(
    process: &ToolProcess,
    program: &Path,
    attempt_command: &ToolCommand,
    sink: &dyn QualitySink,
    is_cancelled: &dyn Fn() -> bool,
    path: &str,
    command: &QualityCommand,
) -> QualityAttemptOutcome {
    let metric = command.metric;
    // 每次新尝试（含硬解失败后的软件回退）都从空帧集开始，避免混入旧尝试数据。
    sink.quality_reset_live_metric(path, metric);
    let spec = ProcessSpec::spawn(
        program.to_path_buf(),
        attempt_command.argv.clone(),
        ProcessStdio::Null,
        ProcessStdio::Null,
        ProcessStdio::Piped,
        false,
    );
    let mut child = match process.spawn(&spec) {
        Ok(child) => child,
        Err(error) => {
            return QualityAttemptOutcome::SpawnFailed(format!("无法启动 ffmpeg：{error}"));
        }
    };
    let Some(stderr) = child.stderr.take() else {
        return QualityAttemptOutcome::SpawnFailed("无法读取 ffmpeg 输出".to_owned());
    };
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let reader = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-quality-stderr".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut buffer = [0u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if tx.send(buffer[..count].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    let mut stderr_text = String::new();
    let mut exit_status = None;
    let mut cancelled = false;
    let mut live_reader = LiveMetricReader::new(command);
    let mut next_live_poll = Instant::now();
    loop {
        if is_cancelled() {
            cancelled = true;
            let _ = child.kill();
            break;
        }
        if let Ok(Some(status)) = child.try_wait() {
            exit_status = Some(status);
            break;
        }
        while let Ok(chunk) = rx.try_recv() {
            let text = String::from_utf8_lossy(&chunk).into_owned();
            stderr_text.push_str(&text);
            for frames in parse_progress_frames(&text) {
                sink.quality_set_processed_frames(path, metric, frames);
            }
        }
        if Instant::now() >= next_live_poll {
            live_reader.poll(sink, path);
            next_live_poll = Instant::now() + QUALITY_LIVE_POLL_INTERVAL;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if let Ok(handle) = reader {
        let _ = handle.join();
    }
    let _ = child.wait();
    // 进程结束后把剩余 stderr 全部取回（取消时也保留已输出内容）。
    while let Ok(chunk) = rx.try_recv() {
        let text = String::from_utf8_lossy(&chunk).into_owned();
        stderr_text.push_str(&text);
        for frames in parse_progress_frames(&text) {
            sink.quality_set_processed_frames(path, metric, frames);
        }
    }
    // 取消/失败/正常退出前再吸一次已经完整写出的内容；成功路径随后仍以完整 stats/JSON 为准。
    live_reader.poll(sink, path);
    if cancelled {
        return QualityAttemptOutcome::Cancelled;
    }
    QualityAttemptOutcome::Finished {
        success: exit_status.map(|status| status.success()).unwrap_or(false),
        stderr: stderr_text,
    }
}

/// 读取当前命令的 stats/JSON 文本（主命令与回退命令共用路径）。
fn quality_stats_text(command: &QualityCommand) -> String {
    command
        .stats_path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .or_else(|| {
            command
                .vmaf_log_path
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
        })
        .unwrap_or_default()
}

/// 删除本命令的临时 stats/JSON 产物（失败重试前也用于清理部分结果）。
fn remove_quality_artifacts(command: &QualityCommand) {
    if let Some(path) = &command.stats_path {
        let _ = std::fs::remove_file(path);
    }
    if let Some(path) = &command.vmaf_log_path {
        let _ = std::fs::remove_file(path);
    }
}

/// 从 ffmpeg stderr 片段中提取 `frame= 123` 的帧数。
fn parse_progress_frames(text: &str) -> Vec<u32> {
    let mut frames = Vec::new();
    for part in text.split(['\r', '\n']) {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("frame=") {
            let digits: String = rest
                .trim()
                .chars()
                .take_while(|ch| ch.is_ascii_digit())
                .collect();
            if let Ok(frame) = digits.parse::<u32>() {
                frames.push(frame);
            }
        } else if part.starts_with("frame=") {
            continue;
        } else if let Some(position) = part.find("frame=") {
            let rest = &part[position + "frame=".len()..];
            let digits: String = rest
                .trim()
                .chars()
                .take_while(|ch| ch.is_ascii_digit())
                .collect();
            if let Ok(frame) = digits.parse::<u32>() {
                frames.push(frame);
            }
        }
    }
    frames
}

/// 「检查其他 VMAF 模型」后台运行：刷新扫描 → 逐候选验证（10s/个、串行、可取消）。
pub(crate) fn run_vmaf_model_check(
    process: ToolProcess,
    ffmpeg: Arc<Mutex<FfmpegService>>,
    sink: Arc<dyn VmafCheckSink>,
    cancel: Arc<AtomicBool>,
    child_pid: Arc<AtomicU32>,
    background_log: Arc<Mutex<VecDeque<String>>>,
) {
    let cancel_requested = || cancel.load(Ordering::SeqCst) || sink.vmaf_check_cancel_requested();
    // 先刷新扫描（等价 3FUI `刷新Vmaf模型列表Async(True)`：先重新扫描运行库，再逐个验证候选）。
    let job = {
        let mut guard = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.begin_vmaf_scan(FfmpegFeature::Quality)
    };
    let Some(job) = job else {
        sink.vmaf_check_finish(Some("无法解析 Quality 功能的 FFmpeg 路径"));
        return;
    };
    let (models, error) = crate::ffmpeg::scan_vmaf_models(&process, &job.ffmpeg);
    {
        let mut guard = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.complete_vmaf_scan(
            FfmpegFeature::Quality,
            job.clone(),
            models.clone(),
            error.clone(),
        );
    }
    if let Some(error) = error {
        sink.vmaf_check_finish(Some(&error));
        return;
    }
    if cancel_requested() {
        sink.vmaf_check_finish(None);
        return;
    }
    let cuda = {
        let mut guard = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.vmaf_cuda_available(FfmpegFeature::Quality)
    };
    let items = quality::build_vmaf_model_items(&models, cuda);
    let candidates = quality::vmaf_other_candidates(&models, &items);
    sink.vmaf_check_begin(candidates.len(), cuda);
    let mut checked = 0usize;
    for model in &candidates {
        if cancel_requested() {
            sink.vmaf_check_finish(None);
            return;
        }
        let valid = crate::ffmpeg::validate_vmaf_model_process_cancellable_tracked(
            &process,
            &job.ffmpeg,
            model,
            VMAF_MODEL_VALIDATE_TIMEOUT,
            &cancel_requested,
            Some(&child_pid),
        );
        checked += 1;
        sink.vmaf_check_progress(checked, model, valid);
        if let Ok(mut log) = background_log.lock() {
            log.push_back(format!(
                "[vmaf-check] {model} → {}",
                if valid { "可用" } else { "不可用" }
            ));
        }
        if cancel_requested() {
            sink.vmaf_check_finish(None);
            return;
        }
    }
    sink.vmaf_check_finish(None);
}
