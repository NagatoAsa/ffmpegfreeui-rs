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
use ffmpegfreeui_rs_core::probe::{MediaInfo, StreamInfo};
use ffmpegfreeui_rs_core::tools::quality::{
    self, QualityCandidate, QualityCommand, QualityJob, QualityMetric, QualityResult,
    QualitySampling, QualityTrim, VMAF_MODEL_VALIDATE_TIMEOUT, VmafModel, VmafPool,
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
                sampling: QualitySampling::full(),
                trim: QualityTrim::default(),
                seed: None,
                unified: false,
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
    let sampling = if request.sampling {
        QualitySampling {
            psnr: request.thresholds.psnr,
            ssim: request.thresholds.ssim,
            vmaf: request.thresholds.vmaf,
            xpsnr: request.thresholds.xpsnr,
        }
    } else {
        QualitySampling::full()
    };
    let sampling = match quality::normalize_sampling(sampling) {
        Ok(sampling) => sampling,
        Err(error) => {
            plan.errors.push(error.to_string());
            return plan;
        }
    };
    for (label, value) in [("片头时间", request.head), ("片尾时间", request.tail)] {
        if let Some(value) = value
            && (!value.is_finite() || value < 0.0)
        {
            plan.errors.push(format!("{label}必须是非负有限值（秒）"));
            return plan;
        }
    }
    if let (Some(head), Some(tail)) = (request.head, request.tail)
        && tail <= head
    {
        plan.errors.push("片尾时间必须大于片头时间".to_owned());
        return plan;
    }
    let trim = QualityTrim {
        edges: request.trim,
        head_seconds: request.head,
        tail_seconds: request.tail,
        outliers: request.outliers,
    };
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
        sampling,
        trim,
        seed: request.seed,
        unified: true,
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

// ===========================================================================
// 统一质量引擎（Q-01/Q-02/Q-03/Q-04）：共享解码 + 自适应抽样 + 时间轴
// ===========================================================================

/// 统一引擎策略：一次运行内共享的能力降级与窗口预算。
struct EnginePolicy {
    branch_progress: bool,
    limit_buffered_frames: bool,
    graph_file: quality::engine::GraphFileMode,
    window_frames: u32,
    hardware: bool,
    cuda_model: bool,
}

impl EnginePolicy {
    fn new(job: &QualityJob) -> Self {
        Self {
            branch_progress: true,
            limit_buffered_frames: true,
            graph_file: quality::engine::GraphFileMode::Stream,
            window_frames: 1024,
            hardware: !quality::is_image_extension(&job.reference),
            cuda_model: job.vmaf_cuda && job.metrics.contains(&QualityMetric::Vmaf),
        }
    }
}

/// 一个候选 × 指标在统一引擎中的运行状态。
struct EngineMetricState {
    metric: QualityMetric,
    sampled: bool,
    threshold: f64,
    pool: VmafPool,
    frame_step: u32,
    depth: u32,
    full_issued: bool,
    rows: Vec<quality::FrameScore>,
    processed: u32,
    last_error: Option<f64>,
    finished: bool,
    error: Option<String>,
}

/// 一个候选的评测状态。
struct EnginePairState {
    candidate_path: PathBuf,
    candidate_text: String,
    reference_video: StreamInfo,
    candidate_video: StreamInfo,
    reference_timeline: quality::QualityTimeline,
    candidate_timeline: quality::QualityTimeline,
    reference_first: u32,
    candidate_first: u32,
    total_frames: u32,
    start_us: i64,
    end_us: i64,
    sync: bool,
    trim_outliers: bool,
    table: Option<quality::StratifiedFrameTable>,
    metrics: Vec<EngineMetricState>,
}

/// 窗口内的一个计分分支。
#[derive(Debug, Clone)]
struct WindowBranch {
    item_index: usize,
    metric: QualityMetric,
    continuous: bool,
    input_frames: Vec<i32>,
    targets: Vec<i32>,
    step: u32,
    pool: VmafPool,
    sampled: bool,
}

impl WindowBranch {
    fn continuous(
        item_index: usize,
        metric: QualityMetric,
        frame_step: u32,
        pool: VmafPool,
    ) -> Self {
        Self {
            item_index,
            metric,
            continuous: true,
            input_frames: Vec::new(),
            targets: Vec::new(),
            step: if metric == QualityMetric::Vmaf {
                frame_step.max(1)
            } else {
                1
            },
            pool,
            sampled: false,
        }
    }
}

/// 统一引擎运行上下文（不持有 pair，避免与候选状态的可变借用冲突）。
struct EngineIo<'a> {
    process: &'a ToolProcess,
    ffmpeg_path: &'a Path,
    ffprobe_path: &'a Path,
    sink: &'a dyn QualitySink,
    events: &'a ServiceEventBus,
    is_cancelled: &'a dyn Fn() -> bool,
    begin: &'a QualityBegin,
    job: &'a QualityJob,
    window_dir_root: &'a Path,
    window_seq: u32,
    policy: EnginePolicy,
    cancelled: bool,
}

/// 窗口尝试结果。
enum TryWindow {
    Ok,
    Cancelled,
    SpawnFailed(String),
    Unsupported(UnsupportedOption),
    Failed { pressure: bool, stderr: String },
}

enum UnsupportedOption {
    BranchProgress,
    BufferedFrames,
    GraphFile,
}

/// 后台运行统一质量引擎（共享解码/多轮抽样/2SE/时间轴/长片去极值/精度汇总）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_quality_engine(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    handle: RunHandle,
    sink: Option<Arc<dyn QualitySink>>,
    begin: QualityBegin,
    job: &QualityJob,
    commands: &[QualityCommand],
    events: &ServiceEventBus,
    background_log: &Arc<Mutex<VecDeque<String>>>,
) {
    let sink: Arc<dyn QualitySink> = sink.unwrap_or_else(|| Arc::new(NoopQualitySink));
    let is_cancelled = || handle.is_cancelled() || sink.quality_cancel_requested();
    sink.quality_begin(begin.clone());
    handle.set_running(None, Some(format!("质量评测：{}", begin.reference)));
    let cancelled = {
        let mut io = EngineIo {
            process,
            ffmpeg_path: &paths.ffmpeg,
            ffprobe_path: &paths.ffprobe,
            sink: &*sink,
            events,
            is_cancelled: &is_cancelled,
            begin: &begin,
            job,
            window_dir_root: &job.stats_dir,
            window_seq: 0,
            policy: EnginePolicy::new(job),
            cancelled: false,
        };
        io.execute(commands)
    };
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

/// 秒 → 微秒（向上取整；对恰好落在整数微秒上的值做吸附，与 core `start_pts_micros` 一致）。
fn ceil_micros(seconds: f64) -> i64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    let scaled = seconds * 1_000_000.0;
    let nearest = scaled.round();
    let tolerance = scaled.abs().max(1.0) * f64::EPSILON * 4.0;
    let micros = if (scaled - nearest).abs() <= tolerance {
        nearest
    } else {
        scaled.ceil()
    };
    micros.clamp(0.0, i64::MAX as f64) as i64
}

fn metadata_timeline(path: &Path, fps: f64, media: Option<&MediaInfo>) -> quality::QualityTimeline {
    let duration_us = media
        .and_then(MediaInfo::duration_seconds)
        .filter(|value| value.is_finite() && *value > 0.0)
        .map_or(i64::MAX, |seconds| (seconds * 1_000_000.0).round() as i64);
    quality::QualityTimeline::metadata_only(path, fps, duration_us)
}

fn prefailed_error(
    commands: &[QualityCommand],
    candidate: &Path,
    metric: QualityMetric,
) -> Option<String> {
    commands
        .iter()
        .find(|command| command.candidate == candidate && command.metric == metric)
        .and_then(|command| command.prefailed.clone())
}

/// 手动模型说明 → 实际模型名（AUTO 时为空，由 UI 依据说明推导）。
fn manual_model_from_note(note: &str) -> Option<String> {
    let rest = note.trim().strip_prefix("手动模型：")?;
    let end = rest
        .find('；')
        .into_iter()
        .chain(rest.find(" · "))
        .min()
        .unwrap_or(rest.len());
    let label = rest[..end].trim();
    (!label.is_empty()).then(|| label.to_owned())
}

fn random_seed() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ (u64::from(std::process::id()) << 32);
    let mut value = mixed;
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    (value & 0xffff_ffff) as u32
}

fn extract_engine_error(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .last()
        .map_or_else(|| "FFmpeg 执行失败".to_owned(), |line| (*line).to_owned())
}

/// 解析 showinfo 行：`...showinfo@check<id>... n: <n> pts: <pts> ...`。
fn parse_showinfo_line(line: &str) -> Option<(usize, u32, i64)> {
    let marker = "showinfo@check";
    let marker_at = line.find(marker)?;
    let after_marker = &line[marker_at + marker.len()..];
    let digits: String = after_marker
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let id: usize = digits.parse().ok()?;
    let tokens: Vec<&str> = after_marker.split_whitespace().collect();
    let mut n: Option<i64> = None;
    let mut pts: Option<i64> = None;
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index];
        if let Some(rest) = token.strip_prefix("n:") {
            let value = if rest.is_empty() {
                tokens.get(index + 1).copied().unwrap_or("")
            } else {
                rest
            };
            if let Ok(parsed) = value.parse::<i64>() {
                n = Some(parsed);
            }
        } else if let Some(rest) = token.strip_prefix("pts:") {
            let value = if rest.is_empty() {
                tokens.get(index + 1).copied().unwrap_or("")
            } else {
                rest
            };
            if let Ok(parsed) = value.parse::<i64>() {
                pts = Some(parsed);
            }
        }
        index += 1;
    }
    Some((id, u32::try_from(n?).ok()?, pts?))
}

/// 输入帧位置对齐校验状态。
struct AlignmentState {
    routes: Vec<RouteAlignment>,
    any_sampled: bool,
    abnormal: bool,
}

struct RouteAlignment {
    expected_pts: Vec<i64>,
    read: u32,
}

impl AlignmentState {
    fn new(
        reference_timeline: &quality::QualityTimeline,
        candidate_timeline: &quality::QualityTimeline,
        reference_route: &quality::engine::SharedInputRoute,
        candidate_route: &quality::engine::SharedInputRoute,
        branches: &[WindowBranch],
    ) -> Self {
        let any_sampled = branches.iter().any(|branch| branch.sampled);
        if !any_sampled {
            return Self {
                routes: Vec::new(),
                any_sampled: false,
                abnormal: false,
            };
        }
        let build = |route: &quality::engine::SharedInputRoute,
                     timeline: &quality::QualityTimeline|
         -> RouteAlignment {
            let mut expected_pts = Vec::new();
            if route.last_frame >= route.first_frame && route.first_frame >= 0 {
                for frame in route.first_frame..=route.last_frame {
                    expected_pts.push(route.origin_us + timeline.relative_time(frame as usize));
                }
            }
            RouteAlignment {
                expected_pts,
                read: 0,
            }
        };
        Self {
            routes: vec![
                build(reference_route, reference_timeline),
                build(candidate_route, candidate_timeline),
            ],
            any_sampled,
            abnormal: false,
        }
    }

    fn feed(&mut self, line: &str) {
        if !self.any_sampled {
            return;
        }
        let Some((id, n, pts)) = parse_showinfo_line(line) else {
            return;
        };
        let Some(route) = self.routes.get_mut(id) else {
            return;
        };
        let index = n as usize;
        let expected = route.expected_pts.get(index).copied();
        if n != route.read
            || expected.is_none()
            || (expected.is_some_and(|expected| (pts - expected).abs() > 2))
        {
            self.abnormal = true;
        }
        route.read = route.read.saturating_add(1);
    }

    fn problem(&self) -> Option<String> {
        if !self.any_sampled {
            return None;
        }
        let mismatch = self.abnormal
            || self
                .routes
                .iter()
                .any(|route| route.read as usize != route.expected_pts.len());
        mismatch.then(|| "抽样帧无法可靠对齐，请检查时间戳，或将 2SE 上限设为 0".to_owned())
    }
}

/// 运行中实时读取各分支日志（PSNR 元数据/SSIM/XPSNR stats/VMAF JSON 前缀）。
struct WindowLive {
    log_paths: Vec<PathBuf>,
    branches: Vec<WindowBranch>,
    published: Vec<usize>,
}

impl WindowLive {
    fn new(log_paths: Vec<PathBuf>, branches: &[WindowBranch]) -> Self {
        Self {
            log_paths,
            branches: branches.to_vec(),
            published: vec![0; branches.len()],
        }
    }

    fn poll(&mut self, sink: &dyn QualitySink, path: &str) {
        for index in 0..self.log_paths.len() {
            let Ok(text) = std::fs::read_to_string(&self.log_paths[index]) else {
                continue;
            };
            let metric = self.branches[index].metric;
            let rows: Vec<quality::engine::LogRow> = match metric {
                QualityMetric::Psnr => live_psnr_rows(&text),
                QualityMetric::Ssim | QualityMetric::Xpsnr => {
                    let complete = if text.ends_with('\n') {
                        text.as_str()
                    } else if let Some(position) = text.rfind('\n') {
                        &text[..position]
                    } else {
                        ""
                    };
                    if complete.is_empty() {
                        Vec::new()
                    } else {
                        quality::engine::parse_branch_log(metric, complete).unwrap_or_default()
                    }
                }
                QualityMetric::Vmaf => quality::engine::parse_vmaf_json_prefix(&text)
                    .into_iter()
                    .map(|(sequence, value)| quality::engine::LogRow {
                        sequence,
                        score: quality::FrameScore {
                            value,
                            ..quality::FrameScore::default()
                        },
                    })
                    .collect(),
            };
            if rows.is_empty() {
                continue;
            }
            let accepted = map_rows_lenient(&self.branches[index], &rows);
            if accepted.len() <= self.published[index] {
                continue;
            }
            let fresh: Vec<(u32, f64)> = accepted[self.published[index]..].to_vec();
            self.published[index] = accepted.len();
            if !fresh.is_empty() {
                sink.quality_append_live_frames(path, metric, &fresh);
            }
        }
    }
}

fn live_psnr_rows(text: &str) -> Vec<quality::engine::LogRow> {
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if !text.ends_with('\n') && !lines.is_empty() {
        lines.pop();
    }
    if lines.len() % 2 == 1 {
        lines.pop();
    }
    if lines.is_empty() {
        return Vec::new();
    }
    let complete = format!("{}\n", lines.join("\n"));
    quality::engine::parse_branch_log(QualityMetric::Psnr, &complete).unwrap_or_default()
}

/// 运行中宽松映射：只取可确定的帧（不校验总数）。
fn map_rows_lenient(branch: &WindowBranch, rows: &[quality::engine::LogRow]) -> Vec<(u32, f64)> {
    let mut result = Vec::new();
    for row in rows {
        let current = i64::from(row.sequence) * i64::from(branch.step.max(1));
        if branch.continuous {
            if current >= 0 && current <= i64::from(u32::MAX) {
                result.push((current as u32, row.score.score()));
            }
        } else if let Some(&frame) = branch.input_frames.get(current as usize)
            && frame >= 0
            && branch.targets.binary_search(&frame).is_ok()
        {
            result.push((frame as u32, row.score.score()));
        }
    }
    result
}

/// 完整日志映射：按分支输入帧/目标帧映射真实帧号，并校验顺序与数量。
fn map_final_rows(
    branch: &WindowBranch,
    rows: &[quality::engine::LogRow],
) -> Result<Vec<quality::FrameScore>, String> {
    let mut result = Vec::new();
    let mut cursor = 0usize;
    for (index, row) in rows.iter().enumerate() {
        if row.sequence != index as u32 {
            return Err("统计日志帧号不连续".to_owned());
        }
        let current = i64::from(row.sequence) * i64::from(branch.step.max(1));
        if branch.continuous {
            if current < 0 || current > i64::from(u32::MAX) {
                return Err("计分帧数或邻帧映射不符".to_owned());
            }
            let mut score = row.score;
            score.frame = current as u32;
            result.push(score);
        } else {
            let Some(&frame) = branch.input_frames.get(current as usize) else {
                return Err("返回帧数超过预期".to_owned());
            };
            if cursor < branch.targets.len() && frame == branch.targets[cursor] {
                let mut score = row.score;
                score.frame = frame as u32;
                result.push(score);
                cursor += 1;
            }
        }
    }
    if branch.continuous {
        if result.is_empty() {
            return Err("计分帧数或邻帧映射不符".to_owned());
        }
    } else {
        let consumed = rows.len() as i64 * i64::from(branch.step.max(1));
        if cursor != branch.targets.len() || consumed < branch.input_frames.len() as i64 {
            return Err("计分帧数或邻帧映射不符".to_owned());
        }
    }
    Ok(result)
}

impl<'a> EngineIo<'a> {
    fn is_cancelled(&self) -> bool {
        (self.is_cancelled)()
    }

    fn log(&self, line: &str) {
        if !line.is_empty() {
            self.sink.quality_log(line);
        }
    }

    /// 统一引擎主流程：时间轴 → 公共区间/抽样表 → 逐候选共享窗口执行。返回是否取消。
    fn execute(&mut self, commands: &[QualityCommand]) -> bool {
        let metrics = self.job.metrics.clone();
        let candidates = self.job.candidates.clone();
        let Some(reference_media) = self.job.reference_media.as_ref() else {
            self.fail_everything(&candidates, &metrics, "无法读取原视频媒体信息");
            return self.cancelled;
        };
        let Some(reference_video) = reference_media.primary_video().cloned() else {
            self.fail_everything(&candidates, &metrics, "原视频没有视频流");
            return self.cancelled;
        };
        let reference_fps = reference_video.frame_rate().unwrap_or(0.0);
        let scan = quality::is_image_extension(&self.job.reference)
            || self.job.sampling.any_sampling(&metrics)
            || self.job.trim.edges
            || self.job.trim.head_seconds.is_some()
            || self.job.trim.tail_seconds.is_some();
        let reference_timeline = if scan {
            match self.probe_timeline(&self.job.reference, reference_fps) {
                Ok(timeline) => timeline,
                Err(error) => {
                    if self.cancelled {
                        self.cancel_everything(&candidates, &metrics);
                    } else {
                        self.fail_everything(&candidates, &metrics, &error);
                    }
                    return self.cancelled;
                }
            }
        } else {
            metadata_timeline(&self.job.reference, reference_fps, Some(reference_media))
        };
        let mut pairs: Vec<EnginePairState> = Vec::new();
        for candidate in &candidates {
            if self.is_cancelled() {
                self.cancelled = true;
                break;
            }
            let candidate_text = candidate.path.to_string_lossy().into_owned();
            let Some(candidate_media) = candidate.media.as_ref() else {
                self.fail_candidate_metrics(
                    &candidate_text,
                    &metrics,
                    commands,
                    "无法读取对比文件媒体信息",
                );
                continue;
            };
            let Some(candidate_video) = candidate_media.primary_video().cloned() else {
                self.fail_candidate_metrics(
                    &candidate_text,
                    &metrics,
                    commands,
                    "对比文件没有视频流",
                );
                continue;
            };
            let candidate_fps = candidate_video.frame_rate().unwrap_or(reference_fps);
            let candidate_timeline = if scan {
                match self.probe_timeline(&candidate.path, candidate_fps) {
                    Ok(timeline) => timeline,
                    Err(error) => {
                        if self.cancelled {
                            self.cancel_candidate_metrics(&candidate_text, &metrics);
                        } else {
                            self.fail_candidate_metrics(
                                &candidate_text,
                                &metrics,
                                commands,
                                &error,
                            );
                        }
                        if self.cancelled {
                            break;
                        }
                        continue;
                    }
                }
            } else {
                metadata_timeline(&candidate.path, candidate_fps, Some(candidate_media))
            };
            pairs.push(EnginePairState {
                candidate_path: candidate.path.clone(),
                candidate_text,
                reference_video: reference_video.clone(),
                candidate_video,
                reference_timeline: reference_timeline.clone(),
                candidate_timeline,
                reference_first: 0,
                candidate_first: 0,
                total_frames: 0,
                start_us: 0,
                end_us: 0,
                sync: false,
                trim_outliers: false,
                table: None,
                metrics: Vec::new(),
            });
        }
        if self.cancelled {
            self.cancel_everything(&candidates, &metrics);
            return true;
        }
        if pairs.is_empty() {
            return false;
        }
        // 既有 start/duration 与新增片头/片尾共用同一有效区间：取更晚的起点与更早的终点。
        let start_seconds = if self.job.start.is_finite() && self.job.start > 0.0 {
            self.job.start
        } else {
            0.0
        };
        let mut head_seconds = self.job.trim.head_seconds;
        if start_seconds > 0.0 {
            head_seconds = Some(head_seconds.map_or(start_seconds, |head| head.max(start_seconds)));
        }
        let mut tail_seconds = self.job.trim.tail_seconds;
        if let Some(duration) = self
            .job
            .duration
            .filter(|value| value.is_finite() && *value > 0.0)
        {
            let end = start_seconds + duration;
            tail_seconds = Some(tail_seconds.map_or(end, |tail| tail.min(end)));
        }
        let head_us = head_seconds.map(ceil_micros);
        let tail_us = tail_seconds.map(ceil_micros);
        let bounds = {
            let mut axes: Vec<&quality::QualityTimeline> = vec![&reference_timeline];
            for pair in &pairs {
                axes.push(&pair.candidate_timeline);
            }
            quality::QualityTimeline::common_range(&axes, head_us, tail_us, self.job.trim.edges)
        };
        let (start_us, end_us) = match bounds {
            Ok(bounds) => bounds,
            Err(error) => {
                self.fail_everything(&candidates, &metrics, &error.to_string());
                return false;
            }
        };
        let reference_first = if scan {
            reference_timeline.lower_bound(start_us) as u32
        } else {
            reference_timeline.estimated_frame(start_us)
        };
        let total_frames = if scan {
            reference_timeline
                .lower_bound(end_us)
                .saturating_sub(reference_first as usize) as u32
        } else {
            reference_timeline
                .estimated_frame(end_us)
                .saturating_sub(reference_first)
        };
        let seed = self.job.seed.unwrap_or_else(random_seed);
        let vmaf_goal = if self.job.metrics.contains(&QualityMetric::Vmaf) {
            let threshold = self.job.sampling.vmaf;
            if threshold > 0.0 { threshold } else { 0.1 }
        } else {
            0.1
        };
        let trim_outliers = self.job.trim.outliers
            && !reference_timeline.is_image
            && reference_timeline.duration_us >= 600_000_000;
        let end_text = if end_us == i64::MAX {
            "EOF".to_owned()
        } else {
            format!("{:.6}", end_us as f64 / 1_000_000.0)
        };
        self.log(&format!(
            "有效区间 [{:.6}, {end_text}) 秒，剔除极值：{}",
            start_us as f64 / 1_000_000.0,
            if trim_outliers { "是" } else { "否" }
        ));
        if scan {
            self.log(&format!("{total_frames} 帧，随机种子={seed}"));
        }
        self.log(&format!(
            "评测设置：自适应抽样={}，2SE 上限 PSNR={} / SSIM={} / VMAF={} / XPSNR={}，掐头去尾={}，去极值={}",
            if self.job.sampling.any_sampling(&metrics) { "是" } else { "否" },
            quality::format_threshold(self.job.sampling.psnr),
            quality::format_threshold(self.job.sampling.ssim),
            quality::format_threshold(self.job.sampling.vmaf),
            quality::format_threshold(self.job.sampling.xpsnr),
            if self.job.trim.edges { "是" } else { "否" },
            if trim_outliers { "是" } else { "否" }
        ));
        for pair in &mut pairs {
            if self.is_cancelled() {
                self.cancelled = true;
                break;
            }
            let candidate_first = if scan {
                pair.candidate_timeline.lower_bound(start_us) as u32
            } else {
                pair.candidate_timeline.estimated_frame(start_us)
            };
            pair.reference_first = reference_first;
            pair.candidate_first = candidate_first;
            pair.total_frames = total_frames;
            pair.start_us = start_us;
            pair.end_us = end_us;
            pair.sync = scan
                && quality::QualityTimeline::can_pair_frames(
                    &reference_timeline,
                    &pair.candidate_timeline,
                    reference_first as usize,
                    candidate_first as usize,
                    total_frames,
                    end_us,
                );
            pair.trim_outliers = trim_outliers;
            let any_sampled = self
                .job
                .metrics
                .iter()
                .any(|metric| self.job.sampling.threshold(*metric) > 0.0);
            pair.table = (scan && any_sampled && total_frames > 0).then(|| {
                quality::StratifiedFrameTable::new(quality::StratifiedTableParams {
                    count: total_frames,
                    fps: reference_timeline.fps,
                    vmaf_goal,
                    seed,
                })
            });
            pair.metrics = metrics
                .iter()
                .map(|metric| {
                    let threshold = self.job.sampling.threshold(*metric);
                    let sampled = threshold > 0.0;
                    let (pool, frame_step) = if *metric == QualityMetric::Vmaf {
                        if sampled {
                            (VmafPool::Mean, 1)
                        } else {
                            (self.job.pool, self.job.subsample.max(1))
                        }
                    } else {
                        (VmafPool::Mean, 1)
                    };
                    let mut error = prefailed_error(commands, &pair.candidate_path, *metric);
                    if sampled && error.is_none() && !pair.sync {
                        error = Some(
                            "无法对齐抽样帧，请检查帧率和时间戳，或将 2SE 上限设为 0".to_owned(),
                        );
                    }
                    EngineMetricState {
                        metric: *metric,
                        sampled,
                        threshold,
                        pool,
                        frame_step,
                        depth: 0,
                        full_issued: false,
                        rows: Vec::new(),
                        processed: 0,
                        last_error: None,
                        finished: false,
                        error,
                    }
                })
                .collect();
        }
        for pair in &mut pairs {
            if self.is_cancelled() {
                self.cancelled = true;
                break;
            }
            self.process_pair(pair, &reference_timeline, commands);
        }
        if self.cancelled {
            for pair in &pairs {
                if pair.metrics.iter().all(|item| item.finished) {
                    continue;
                }
                self.sink.quality_begin_file(&pair.candidate_text);
                for item in &pair.metrics {
                    if !item.finished {
                        self.sink
                            .quality_cancel_metric(&pair.candidate_text, item.metric);
                    }
                }
                self.sink.quality_finish_file(&pair.candidate_text);
            }
        }
        self.cancelled
    }

    fn fail_everything(
        &mut self,
        candidates: &[QualityCandidate],
        metrics: &[QualityMetric],
        error: &str,
    ) {
        for candidate in candidates {
            let path = candidate.path.to_string_lossy().into_owned();
            self.fail_candidate_metrics(&path, metrics, &[], error);
        }
    }

    fn cancel_everything(&mut self, candidates: &[QualityCandidate], metrics: &[QualityMetric]) {
        for candidate in candidates {
            let path = candidate.path.to_string_lossy().into_owned();
            self.cancel_candidate_metrics(&path, metrics);
        }
    }

    fn fail_candidate_metrics(
        &mut self,
        path: &str,
        metrics: &[QualityMetric],
        commands: &[QualityCommand],
        error: &str,
    ) {
        self.sink.quality_begin_file(path);
        for metric in metrics {
            self.sink.quality_begin_metric(path, *metric);
            self.sink.quality_reset_live_metric(path, *metric);
            let message = prefailed_error(commands, Path::new(path), *metric)
                .unwrap_or_else(|| error.to_owned());
            self.sink.quality_log(&format!(
                "文件：{path}\n项目：{}\n本项结果：{}，{message}",
                metric.label(),
                quality::metric_failure_text(*metric, &message, true)
            ));
            self.sink.quality_fail_metric(path, *metric, &message);
        }
        self.sink.quality_finish_file(path);
    }

    fn cancel_candidate_metrics(&mut self, path: &str, metrics: &[QualityMetric]) {
        self.sink.quality_begin_file(path);
        for metric in metrics {
            self.sink.quality_begin_metric(path, *metric);
            self.sink.quality_cancel_metric(path, *metric);
        }
        self.sink.quality_finish_file(path);
    }

    /// 通过 ffprobe 逐包索引视频时间轴（可按取消终止）。
    fn probe_timeline(
        &mut self,
        path: &Path,
        fps: f64,
    ) -> Result<quality::QualityTimeline, String> {
        let args = quality::video_packets_args(path);
        let spec = ProcessSpec::spawn(
            self.ffprobe_path.to_path_buf(),
            args,
            ProcessStdio::Null,
            ProcessStdio::Piped,
            ProcessStdio::Piped,
            false,
        );
        let mut child = self
            .process
            .spawn(&spec)
            .map_err(|error| format!("无法启动 ffprobe：{error}"))?;
        let Some(stdout) = child.stdout.take() else {
            return Err("无法读取 ffprobe 输出".to_owned());
        };
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let reader = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-quality-timeline".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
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
        let mut output = Vec::new();
        let mut cancelled = false;
        loop {
            if self.is_cancelled() {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            while let Ok(chunk) = rx.try_recv() {
                output.extend_from_slice(&chunk);
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if let Ok(handle) = reader {
            let _ = handle.join();
        }
        let _ = child.wait();
        while let Ok(chunk) = rx.try_recv() {
            output.extend_from_slice(&chunk);
        }
        if cancelled {
            self.cancelled = true;
            return Err("已取消".to_owned());
        }
        let text = String::from_utf8_lossy(&output);
        let packets: Vec<ffmpegfreeui_rs_core::probe::PacketInfo> =
            ffmpegfreeui_rs_core::probe::parse_packets_compact(std::io::Cursor::new(
                text.as_bytes(),
            ))
            .collect();
        let timeline = quality::QualityTimeline::from_packets(path, fps, packets)
            .map_err(|error| error.to_string())?;
        self.log(&format!(
            "扫描时间轴：{}，{} 个视频包",
            path.display(),
            timeline.packet_count()
        ));
        Ok(timeline)
    }

    fn process_pair(
        &mut self,
        pair: &mut EnginePairState,
        reference_timeline: &quality::QualityTimeline,
        commands: &[QualityCommand],
    ) {
        self.sink.quality_begin_file(&pair.candidate_text);
        for index in 0..pair.metrics.len() {
            let metric = pair.metrics[index].metric;
            self.sink.quality_begin_metric(&pair.candidate_text, metric);
        }
        // 预失败 / 初始错误（VMAF 预检、无法对齐抽样帧等）先隔离并记录。
        for index in 0..pair.metrics.len() {
            if pair.metrics[index].finished {
                continue;
            }
            let metric = pair.metrics[index].metric;
            let error = prefailed_error(commands, &pair.candidate_path, metric)
                .or_else(|| pair.metrics[index].error.clone());
            if let Some(error) = error {
                pair.metrics[index].error = Some(error.clone());
                self.fail_item(pair, index);
            }
        }
        if !pair.sync {
            // 常规连续评测：不扫描时间轴、不选帧；每个候选一个整段共享窗口。
            let branches: Vec<WindowBranch> = (0..pair.metrics.len())
                .filter(|index| {
                    !pair.metrics[*index].finished && pair.metrics[*index].error.is_none()
                })
                .map(|index| {
                    WindowBranch::continuous(
                        index,
                        pair.metrics[index].metric,
                        pair.metrics[index].frame_step,
                        pair.metrics[index].pool,
                    )
                })
                .collect();
            if !branches.is_empty() {
                self.run_branches(pair, reference_timeline, branches);
            }
            for index in 0..pair.metrics.len() {
                if pair.metrics[index].finished {
                    continue;
                }
                self.finalize_item(pair, index);
            }
        } else {
            self.run_sampling_rounds(pair, reference_timeline);
        }
        self.sink.quality_finish_file(&pair.candidate_text);
    }

    /// 分层抽样多轮执行：每轮取目标 → 分窗共享执行 → 轮末汇总/2SE 停止判定。
    fn run_sampling_rounds(
        &mut self,
        pair: &mut EnginePairState,
        reference_timeline: &quality::QualityTimeline,
    ) {
        let mut round = 0u32;
        loop {
            if self.is_cancelled() {
                self.cancelled = true;
                return;
            }
            let pending: Vec<usize> = (0..pair.metrics.len())
                .filter(|index| {
                    !pair.metrics[*index].finished && pair.metrics[*index].error.is_none()
                })
                .collect();
            if pending.is_empty() {
                return;
            }
            round += 1;
            let mut remaining: Vec<(usize, Vec<i32>)> = Vec::new();
            let mut log_parts = Vec::new();
            for index in pending {
                let total_frames = pair.total_frames;
                let previous_error = pair.metrics[index].last_error;
                let threshold = pair.metrics[index].threshold;
                let sampled = pair.metrics[index].sampled;
                let table_snapshot = pair.table.clone();
                let item = &mut pair.metrics[index];
                let targets: Vec<i32> = if sampled {
                    let previous = item.depth;
                    let depth = if previous == 0 {
                        2
                    } else {
                        table_snapshot.as_ref().map_or(previous, |table| {
                            table.next_depth(previous, previous_error, threshold)
                        })
                    };
                    item.depth = depth;
                    table_snapshot
                        .as_ref()
                        .map(|table| table.new_targets(previous, depth))
                        .unwrap_or_default()
                        .into_iter()
                        .map(|frame| frame as i32)
                        .collect()
                } else if !item.full_issued {
                    item.full_issued = true;
                    (0..total_frames)
                        .step_by(item.frame_step.max(1) as usize)
                        .map(|frame| frame as i32)
                        .collect()
                } else {
                    Vec::new()
                };
                if targets.is_empty() {
                    // 没有新目标：直接进入轮末汇总（普查/满深度）。
                    self.log(&format!(
                        "{} / {} +0",
                        pair.candidate_path.file_name().map_or_else(
                            || pair.candidate_text.clone(),
                            |name| name.to_string_lossy().into_owned()
                        ),
                        item.metric.label()
                    ));
                    continue;
                }
                log_parts.push(format!(
                    "{} / {} +{}",
                    pair.candidate_path.file_name().map_or_else(
                        || pair.candidate_text.clone(),
                        |name| name.to_string_lossy().into_owned()
                    ),
                    item.metric.label(),
                    targets.len()
                ));
                remaining.push((index, targets));
            }
            if !log_parts.is_empty() {
                self.log(&format!("第 {round} 轮：{}", log_parts.join("，")));
            }
            // 本轮目标分窗执行。
            loop {
                if self.is_cancelled() {
                    self.cancelled = true;
                    return;
                }
                for (index, targets) in &mut remaining {
                    if pair.metrics[*index].error.is_some() || pair.metrics[*index].finished {
                        targets.clear();
                    }
                }
                let Some(start) = remaining
                    .iter()
                    .filter(|(_, targets)| !targets.is_empty())
                    .map(|(_, targets)| targets[0])
                    .min()
                else {
                    break;
                };
                let finish = start
                    .saturating_add(self.policy.window_frames as i32)
                    .min(pair.total_frames as i32);
                let mut branches: Vec<WindowBranch> = Vec::new();
                let reference_count = reference_timeline.packet_count() as u32;
                let candidate_count = pair.candidate_timeline.packet_count() as u32;
                for (index, targets) in remaining.iter_mut() {
                    if targets.is_empty() {
                        continue;
                    }
                    let split = targets.partition_point(|frame| *frame < finish);
                    if split == 0 {
                        continue;
                    }
                    let window_targets: Vec<i32> = targets.drain(..split).collect();
                    let item = &pair.metrics[*index];
                    let params = quality::engine::BranchInputParams {
                        metric: item.metric,
                        reference_first: pair.reference_first,
                        candidate_first: pair.candidate_first,
                        reference_count,
                        candidate_count,
                        reference_fps: reference_timeline.fps,
                        targets: &window_targets,
                        sampled: item.sampled,
                        frame_step: item.frame_step,
                    };
                    let (input_frames, step) = quality::engine::branch_input_frames(&params);
                    if input_frames.is_empty() {
                        continue;
                    }
                    branches.push(WindowBranch {
                        item_index: *index,
                        metric: item.metric,
                        continuous: false,
                        input_frames,
                        targets: window_targets,
                        step,
                        pool: item.pool,
                        sampled: item.sampled,
                    });
                }
                if !branches.is_empty() {
                    self.run_branches(pair, reference_timeline, branches);
                }
                // 避免窗口内全部分支因错误被清空后死循环：下一轮循环会重新计算 start。
                if self.cancelled {
                    return;
                }
            }
            // 轮末统计与停止判定。
            for index in 0..pair.metrics.len() {
                if pair.metrics[index].finished {
                    continue;
                }
                if pair.metrics[index].error.is_some() {
                    self.fail_item(pair, index);
                    continue;
                }
                self.finalize_item(pair, index);
            }
            let _ = round;
        }
    }

    /// 执行一个窗口（含能力降级/硬解回退/内存压力拆分/失败隔离）。
    fn run_branches(
        &mut self,
        pair: &mut EnginePairState,
        reference_timeline: &quality::QualityTimeline,
        branches: Vec<WindowBranch>,
    ) {
        if branches.is_empty() || self.is_cancelled() {
            if self.is_cancelled() {
                self.cancelled = true;
            }
            return;
        }
        let outcome = self.try_window_outer(pair, reference_timeline, &branches, false);
        match outcome {
            TryWindow::Ok => {}
            TryWindow::Cancelled => {
                self.cancelled = true;
            }
            TryWindow::SpawnFailed(error) => {
                for branch in &branches {
                    self.set_item_error(pair, branch.item_index, &error);
                }
            }
            TryWindow::Unsupported(option) => {
                match option {
                    UnsupportedOption::BranchProgress => self.policy.branch_progress = false,
                    UnsupportedOption::BufferedFrames => self.policy.limit_buffered_frames = false,
                    UnsupportedOption::GraphFile => {
                        self.policy.graph_file = quality::engine::GraphFileMode::LegacyScript;
                    }
                }
                self.run_branches(pair, reference_timeline, branches);
            }
            TryWindow::Failed { pressure, stderr } => {
                if pressure {
                    self.policy.window_frames = (self.policy.window_frames / 2).max(64);
                }
                if self.policy.hardware && !pressure {
                    self.policy.hardware = false;
                    self.policy.cuda_model = false;
                    self.log("硬件优先执行失败，改用软件解码，保留原评分模型。");
                    self.run_branches_retry(pair, reference_timeline, branches, true);
                    return;
                }
                if branches.len() > 1 {
                    let count = branches
                        .iter()
                        .take_while(|branch| branch.item_index == branches[0].item_index)
                        .count();
                    let count = if count == branches.len() {
                        branches.len() / 2
                    } else {
                        count
                    };
                    self.policy.hardware = false;
                    self.policy.cuda_model = false;
                    let first = branches[..count].to_vec();
                    let second = branches[count..].to_vec();
                    self.run_branches_retry(pair, reference_timeline, first, true);
                    if self.is_cancelled() {
                        self.cancelled = true;
                        return;
                    }
                    self.run_branches_retry(pair, reference_timeline, second, true);
                    return;
                }
                if pressure && self.policy.hardware {
                    self.policy.hardware = false;
                    self.policy.cuda_model = false;
                    self.run_branches_retry(pair, reference_timeline, branches, true);
                    return;
                }
                let error = extract_engine_error(&stderr);
                for branch in &branches {
                    self.set_item_error(pair, branch.item_index, &error);
                }
                self.log(&format!("{}：{stderr}", branches[0].metric.label()));
            }
        }
    }

    fn run_branches_retry(
        &mut self,
        pair: &mut EnginePairState,
        reference_timeline: &quality::QualityTimeline,
        branches: Vec<WindowBranch>,
        reset_live: bool,
    ) {
        if branches.is_empty() || self.is_cancelled() {
            if self.is_cancelled() {
                self.cancelled = true;
            }
            return;
        }
        let outcome = self.try_window_outer(pair, reference_timeline, &branches, reset_live);
        match outcome {
            TryWindow::Ok => {}
            TryWindow::Cancelled => self.cancelled = true,
            TryWindow::SpawnFailed(error) => {
                for branch in &branches {
                    self.set_item_error(pair, branch.item_index, &error);
                }
            }
            TryWindow::Unsupported(option) => {
                match option {
                    UnsupportedOption::BranchProgress => self.policy.branch_progress = false,
                    UnsupportedOption::BufferedFrames => self.policy.limit_buffered_frames = false,
                    UnsupportedOption::GraphFile => {
                        self.policy.graph_file = quality::engine::GraphFileMode::LegacyScript;
                    }
                }
                self.run_branches_retry(pair, reference_timeline, branches, reset_live);
            }
            TryWindow::Failed { pressure, stderr } => {
                if pressure {
                    self.policy.window_frames = (self.policy.window_frames / 2).max(64);
                }
                if branches.len() > 1 {
                    let count = branches.len() / 2;
                    self.policy.hardware = false;
                    self.policy.cuda_model = false;
                    let first = branches[..count].to_vec();
                    let second = branches[count..].to_vec();
                    self.run_branches_retry(pair, reference_timeline, first, true);
                    if self.is_cancelled() {
                        self.cancelled = true;
                        return;
                    }
                    self.run_branches_retry(pair, reference_timeline, second, true);
                    return;
                }
                let error = extract_engine_error(&stderr);
                for branch in &branches {
                    self.set_item_error(pair, branch.item_index, &error);
                }
                self.log(&format!("{}：{stderr}", branches[0].metric.label()));
            }
        }
    }

    fn set_item_error(&mut self, pair: &mut EnginePairState, item_index: usize, error: &str) {
        let item = &mut pair.metrics[item_index];
        if item.finished {
            return;
        }
        if item.error.is_none() {
            item.error = Some(error.to_owned());
        }
    }

    /// 汇总并对已满足停止条件的项提交结果；未满足时保留供下一轮补样。
    fn finalize_item(&mut self, pair: &mut EnginePairState, item_index: usize) {
        if self.is_cancelled() {
            self.cancelled = true;
            return;
        }
        if pair.metrics[item_index].finished {
            return;
        }
        if let Some(error) = pair.metrics[item_index].error.clone() {
            self.fail_item(pair, item_index);
            let _ = error;
            return;
        }
        let threshold = pair.metrics[item_index].threshold;
        let sampled = pair.metrics[item_index].sampled;
        match self.summarize_item(pair, item_index) {
            Err(error) => self.fail_item_with(pair, item_index, &error),
            Ok((stats, result)) => {
                pair.metrics[item_index].last_error = stats.error;
                if !stats.can_stop(threshold) {
                    if !sampled {
                        // 全量项已完成全部目标却不是普查：数据不足，判失败避免死循环。
                        self.fail_item_with(pair, item_index, "无法汇总计分帧");
                    }
                    return;
                }
                if stats.score.is_nan() {
                    self.fail_item_with(pair, item_index, "无法汇总计分帧");
                    return;
                }
                self.commit_item(pair, item_index, &result);
            }
        }
    }

    fn summarize_item(
        &self,
        pair: &mut EnginePairState,
        item_index: usize,
    ) -> Result<(quality::SummaryResult, QualityResult), String> {
        let item = &mut pair.metrics[item_index];
        item.rows.sort_by_key(|row| row.frame);
        if item
            .rows
            .windows(2)
            .any(|window| window[1].frame <= window[0].frame)
        {
            return Err("帧号重复".to_owned());
        }
        let rows_len = item.rows.len() as u32;
        if rows_len == 0 {
            return Err("计分帧数异常".to_owned());
        }
        let (population, width, depth) = if item.sampled {
            let width = pair
                .table
                .as_ref()
                .map_or(pair.total_frames, |table| table.width);
            (pair.total_frames, width, item.depth)
        } else {
            (rows_len, rows_len, 0)
        };
        let stats = quality::summarize_scores(
            &item.rows,
            quality::StatsMetric::from(item.metric),
            population,
            width,
            depth,
            pair.trim_outliers,
            item.pool,
        )
        .map_err(|error| error.to_string())?;
        let frames: Vec<(u32, f64)> = item
            .rows
            .iter()
            .map(|row| {
                (
                    row.frame,
                    quality::normalize_ffmetrics_value(item.metric, row.score()),
                )
            })
            .collect();
        let use_reference = item.metric == QualityMetric::Xpsnr;
        let primary_first = if use_reference {
            pair.reference_first
        } else {
            pair.candidate_first
        };
        let primary_metadata = if use_reference {
            pair.reference_timeline.is_metadata_only()
        } else {
            pair.candidate_timeline.is_metadata_only()
        };
        let start_seconds = if primary_metadata {
            pair.start_us as f64 / 1_000_000.0
        } else {
            let timeline = if use_reference {
                &pair.reference_timeline
            } else {
                &pair.candidate_timeline
            };
            timeline.relative_time(primary_first as usize) as f64 / 1_000_000.0
        };
        let total_frames = if !pair.sync && item.frame_step == 1 {
            rows_len
        } else {
            pair.total_frames
        };
        let actual_model = if item.metric == QualityMetric::Vmaf {
            manual_model_from_note(&self.begin.note)
        } else {
            None
        };
        let model_note = if item.metric == QualityMetric::Vmaf && !self.begin.note.trim().is_empty()
        {
            Some(self.begin.note.clone())
        } else {
            None
        };
        let result = QualityResult {
            summary: Some(stats.score),
            frames,
            model_note,
            error: stats.error,
            sampled: !stats.full,
            processed_frames: rows_len,
            total_frames,
            frame_step: item.frame_step,
            first_frame: primary_first,
            start_seconds,
            actual_model,
        };
        Ok((stats, result))
    }

    fn commit_item(
        &mut self,
        pair: &mut EnginePairState,
        item_index: usize,
        result: &QualityResult,
    ) {
        let metric = pair.metrics[item_index].metric;
        pair.metrics[item_index].finished = true;
        pair.metrics[item_index].processed = result.processed_frames;
        let Some(summary) = result.summary.filter(|value| !value.is_nan()) else {
            self.fail_item_with(pair, item_index, "无法汇总计分帧");
            return;
        };
        let mut text = result.summary_text();
        if result.sampled {
            text.push_str(&format!(
                "（抽样 {}/{} 帧）",
                result.processed_frames, result.total_frames
            ));
        } else if result.frame_step > 1 {
            text.push_str(&format!(
                "（SubSample {}，{} 帧）",
                result.frame_step, result.processed_frames
            ));
        }
        self.sink.quality_log(&format!(
            "文件：{}\n项目：{}\n本项结果：{text}",
            pair.candidate_text,
            metric.label()
        ));
        self.sink
            .quality_finish_metric(&pair.candidate_text, metric, result);
        self.sink.quality_set_processed_frames(
            &pair.candidate_text,
            metric,
            result.processed_frames,
        );
        self.publish_notices(metric, &pair.candidate_text, summary, result);
    }

    fn publish_notices(
        &self,
        metric: QualityMetric,
        candidate_text: &str,
        summary: f64,
        result: &QualityResult,
    ) {
        // 结构化通知先发（新客户端据此填充 ±2SE/抽样/帧数），旧通知保持原格式兼容外部消费者。
        // ±∞ 不是合法 JSON 数字：以字符串 "Infinity"/"-Infinity" 传递（与持久化/上游语义一致）。
        let summary_json = if summary.is_finite() {
            serde_json::json!(summary)
        } else if summary == f64::INFINITY {
            serde_json::json!("Infinity")
        } else {
            serde_json::json!("-Infinity")
        };
        let payload = serde_json::json!({
            "metric": metric.as_str(),
            "candidate": candidate_text,
            "summary": summary_json,
            "error": result.error,
            "sampled": result.sampled,
            "processed_frames": result.processed_frames,
            "total_frames": result.total_frames,
            "frame_step": result.frame_step,
            "first_frame": result.first_frame,
            "start_seconds": result.start_seconds,
            "actual_model": result.actual_model,
        });
        self.events.publish(ServiceEvent::Notice {
            level: NoticeLevel::Info,
            text: format!(
                "质量评测结果（{}，候选 {}）：{payload}",
                metric.label(),
                candidate_text
            ),
            key: None,
        });
        self.events.publish(ServiceEvent::Notice {
            level: NoticeLevel::Info,
            text: format!(
                "质量评测完成（{}，候选 {}）：{summary:.4}",
                metric.label(),
                candidate_text
            ),
            key: None,
        });
    }

    fn fail_item(&mut self, pair: &mut EnginePairState, item_index: usize) {
        if let Some(error) = pair.metrics[item_index].error.clone() {
            self.fail_item_with(pair, item_index, &error);
        }
    }

    fn fail_item_with(&mut self, pair: &mut EnginePairState, item_index: usize, error: &str) {
        if pair.metrics[item_index].finished {
            return;
        }
        let metric = pair.metrics[item_index].metric;
        pair.metrics[item_index].error = Some(error.to_owned());
        pair.metrics[item_index].finished = true;
        self.sink
            .quality_fail_metric(&pair.candidate_text, metric, error);
        self.sink.quality_log(&format!(
            "文件：{}\n项目：{}\n本项结果：{}，{error}",
            pair.candidate_text,
            metric.label(),
            quality::metric_failure_text(metric, error, true)
        ));
    }

    /// 构建参考/候选输入路（共享输入、按关键帧 seek、PTS trim）。
    fn build_routes(
        &self,
        pair: &EnginePairState,
        reference_timeline: &quality::QualityTimeline,
        branches: &[WindowBranch],
    ) -> (
        quality::engine::SharedInputRoute,
        quality::engine::SharedInputRoute,
    ) {
        let continuous = branches.iter().all(|branch| branch.continuous);
        let mut reference_route = quality::engine::SharedInputRoute {
            path: self.job.reference.clone(),
            is_reference: true,
            fps: reference_timeline.fps,
            is_image: reference_timeline.is_image,
            metadata_only: reference_timeline.is_metadata_only(),
            first_frame: 0,
            last_frame: 0,
            first_frame_us: 0,
            end_frame_us: 0,
            origin_us: reference_timeline.origin_us,
            seek_us: 0,
            interval_start_us: pair.start_us,
            interval_end_us: pair.end_us,
            check_frames: false,
        };
        let mut candidate_route = quality::engine::SharedInputRoute {
            path: pair.candidate_path.clone(),
            is_reference: false,
            fps: pair.candidate_timeline.fps,
            is_image: pair.candidate_timeline.is_image,
            metadata_only: pair.candidate_timeline.is_metadata_only(),
            first_frame: 0,
            last_frame: 0,
            first_frame_us: 0,
            end_frame_us: 0,
            origin_us: pair.candidate_timeline.origin_us,
            seek_us: 0,
            interval_start_us: pair.start_us,
            interval_end_us: pair.end_us,
            check_frames: false,
        };
        if continuous {
            reference_route.first_frame = i64::from(pair.reference_first);
            reference_route.last_frame = reference_route.first_frame;
            candidate_route.first_frame = i64::from(pair.candidate_first);
            candidate_route.last_frame = candidate_route.first_frame;
            if !reference_timeline.is_metadata_only() {
                let start_frame = i64::from(pair.reference_first);
                let end_frame = reference_timeline
                    .lower_bound(pair.end_us)
                    .saturating_sub(1) as i64;
                reference_route.first_frame = start_frame;
                reference_route.last_frame = end_frame.max(start_frame);
                reference_route.first_frame_us =
                    reference_timeline.relative_time(start_frame as usize);
                reference_route.end_frame_us =
                    reference_timeline.relative_time(reference_route.last_frame as usize + 1);
                if reference_route.first_frame_us > 0 && !reference_timeline.is_image {
                    reference_route.seek_us = reference_timeline
                        .previous_keyframe((reference_route.first_frame_us - 1).max(0));
                }
                let cand_start = i64::from(pair.candidate_first);
                let cand_end = pair
                    .candidate_timeline
                    .lower_bound(pair.end_us)
                    .saturating_sub(1) as i64;
                candidate_route.first_frame = cand_start;
                candidate_route.last_frame = cand_end.max(cand_start);
                candidate_route.first_frame_us =
                    pair.candidate_timeline.relative_time(cand_start as usize);
                candidate_route.end_frame_us = pair
                    .candidate_timeline
                    .relative_time(candidate_route.last_frame as usize + 1);
                if candidate_route.first_frame_us > 0 && !pair.candidate_timeline.is_image {
                    candidate_route.seek_us = pair
                        .candidate_timeline
                        .previous_keyframe((candidate_route.first_frame_us - 1).max(0));
                }
            }
            return (reference_route, candidate_route);
        }
        let min_input = branches
            .iter()
            .filter_map(|branch| branch.input_frames.first().copied())
            .min()
            .unwrap_or(0);
        let max_input = branches
            .iter()
            .filter_map(|branch| branch.input_frames.last().copied())
            .max()
            .unwrap_or(0);
        reference_route.first_frame = i64::from(pair.reference_first) + i64::from(min_input);
        reference_route.last_frame = i64::from(pair.reference_first) + i64::from(max_input);
        candidate_route.first_frame = i64::from(pair.candidate_first) + i64::from(min_input);
        candidate_route.last_frame = i64::from(pair.candidate_first) + i64::from(max_input);
        reference_route.check_frames = branches.iter().any(|branch| branch.sampled);
        candidate_route.check_frames = reference_route.check_frames;
        reference_route.first_frame_us =
            reference_timeline.relative_time(reference_route.first_frame.max(0) as usize);
        reference_route.end_frame_us =
            reference_timeline.relative_time(reference_route.last_frame.max(0) as usize + 1);
        if reference_route.first_frame_us > 0 && !reference_timeline.is_image {
            reference_route.seek_us =
                reference_timeline.previous_keyframe((reference_route.first_frame_us - 1).max(0));
        }
        candidate_route.first_frame_us = pair
            .candidate_timeline
            .relative_time(candidate_route.first_frame.max(0) as usize);
        candidate_route.end_frame_us = pair
            .candidate_timeline
            .relative_time(candidate_route.last_frame.max(0) as usize + 1);
        if candidate_route.first_frame_us > 0 && !pair.candidate_timeline.is_image {
            candidate_route.seek_us = pair
                .candidate_timeline
                .previous_keyframe((candidate_route.first_frame_us - 1).max(0));
        }
        (reference_route, candidate_route)
    }

    fn try_window_outer(
        &mut self,
        pair: &mut EnginePairState,
        reference_timeline: &quality::QualityTimeline,
        branches: &[WindowBranch],
        reset_live: bool,
    ) -> TryWindow {
        if self.is_cancelled() {
            return TryWindow::Cancelled;
        }
        let folder = self
            .window_dir_root
            .join(format!("window-{}", self.window_seq));
        self.window_seq += 1;
        if let Err(error) = std::fs::create_dir_all(&folder) {
            return TryWindow::SpawnFailed(format!("无法创建质量评测临时目录：{error}"));
        }
        let outcome = self.try_window(pair, reference_timeline, branches, reset_live, &folder);
        let _ = std::fs::remove_dir_all(&folder);
        outcome
    }

    #[allow(clippy::too_many_lines)]
    fn try_window(
        &mut self,
        pair: &mut EnginePairState,
        reference_timeline: &quality::QualityTimeline,
        branches: &[WindowBranch],
        reset_live: bool,
        folder: &Path,
    ) -> TryWindow {
        let (reference_route, candidate_route) =
            self.build_routes(pair, reference_timeline, branches);
        let cuda_model = self.policy.cuda_model && self.job.vmaf_cuda;
        let specs: Vec<quality::engine::SharedBranchSpec> = branches
            .iter()
            .enumerate()
            .map(|(index, branch)| quality::engine::SharedBranchSpec {
                metric: branch.metric,
                continuous: branch.continuous,
                input_frames: branch.input_frames.clone(),
                target_frames: branch.targets.clone(),
                step: branch.step,
                pool: branch.pool,
                log_name: format!("metric{index}.log"),
            })
            .collect();
        let window_spec = quality::engine::SharedWindowSpec {
            reference: reference_route.clone(),
            candidate: candidate_route.clone(),
            reference_first: pair.reference_first,
            candidate_first: pair.candidate_first,
            reference_video: pair.reference_video.clone(),
            candidate_video: pair.candidate_video.clone(),
            model: self
                .job
                .model
                .clone()
                .unwrap_or_else(|| VmafModel::builtin(quality::DEFAULT_VMAF_MODEL)),
            cuda_model,
            branches: specs,
            folder: folder.to_path_buf(),
            hardware: self.policy.hardware,
            graph_file: self.policy.graph_file,
            branch_progress: self.policy.branch_progress,
            limit_buffered_frames: self.policy.limit_buffered_frames,
            threads_budget: self
                .job
                .threads
                .unwrap_or_else(quality::default_vmaf_threads)
                .max(1),
        };
        let plan = match quality::engine::build_shared_window(&window_spec) {
            Ok(plan) => plan,
            Err(error) => {
                return TryWindow::Failed {
                    pressure: false,
                    stderr: error.to_string(),
                };
            }
        };
        if let Err(error) = std::fs::write(&plan.graph_path, &plan.graph_text) {
            return TryWindow::SpawnFailed(format!("无法写入滤镜图文件：{error}"));
        }
        if reset_live {
            for branch in branches {
                self.sink
                    .quality_reset_live_metric(&pair.candidate_text, branch.metric);
            }
        }
        self.log(&format!(
            "文件：{}\n共享解码：2 路输入，{} 个分支，硬解优先={}，线程预算={}\n命令行：{} {}",
            pair.candidate_text,
            branches.len(),
            self.policy.hardware,
            window_spec.threads_budget,
            self.ffmpeg_path.display(),
            plan.command.argv.join(" ")
        ));
        let spec = ProcessSpec::spawn(
            self.ffmpeg_path.to_path_buf(),
            plan.command.argv.clone(),
            ProcessStdio::Null,
            ProcessStdio::Piped,
            ProcessStdio::Piped,
            false,
        );
        let mut child = match self.process.spawn(&spec) {
            Ok(child) => child,
            Err(error) => return TryWindow::SpawnFailed(format!("无法启动 ffmpeg：{error}")),
        };
        let Some(stdout) = child.stdout.take() else {
            return TryWindow::SpawnFailed("无法读取 ffmpeg 输出".to_owned());
        };
        let Some(stderr) = child.stderr.take() else {
            return TryWindow::SpawnFailed("无法读取 ffmpeg 输出".to_owned());
        };
        let (stdout_tx, stdout_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let (stderr_tx, stderr_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let stdout_reader = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-quality-stdout".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut buffer = [0u8; 4096];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if stdout_tx.send(buffer[..count].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        let stderr_reader = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-quality-stderr".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut buffer = [0u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if stderr_tx.send(buffer[..count].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        let mut alignment = AlignmentState::new(
            reference_timeline,
            &pair.candidate_timeline,
            &reference_route,
            &candidate_route,
            branches,
        );
        let mut live = WindowLive::new(plan.log_paths.clone(), branches);
        let baselines: Vec<u32> = branches
            .iter()
            .map(|branch| pair.metrics[branch.item_index].rows.len() as u32)
            .collect();
        let mut stdout_pending = String::new();
        let mut stderr_text = String::new();
        let mut stderr_pending = String::new();
        let mut exit_status = None;
        let mut cancelled = false;
        let mut last_poll = Instant::now();
        loop {
            if self.is_cancelled() {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                exit_status = Some(status);
                break;
            }
            while let Ok(chunk) = stdout_rx.try_recv() {
                stdout_pending.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(position) = stdout_pending.find('\n') {
                    let line: String = stdout_pending.drain(..=position).collect();
                    handle_progress_line(
                        line.trim(),
                        branches,
                        &baselines,
                        self.sink,
                        &pair.candidate_text,
                    );
                }
            }
            while let Ok(chunk) = stderr_rx.try_recv() {
                let text = String::from_utf8_lossy(&chunk).into_owned();
                stderr_text.push_str(&text);
                stderr_pending.push_str(&text);
                while let Some(position) = stderr_pending.find('\n') {
                    let line: String = stderr_pending.drain(..=position).collect();
                    if line.contains("showinfo@check") {
                        alignment.feed(line.trim_end());
                    }
                }
            }
            if last_poll.elapsed() >= Duration::from_millis(250) {
                live.poll(self.sink, &pair.candidate_text);
                last_poll = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        if let Ok(handle) = stdout_reader {
            let _ = handle.join();
        }
        if let Ok(handle) = stderr_reader {
            let _ = handle.join();
        }
        let _ = child.wait();
        while let Ok(chunk) = stdout_rx.try_recv() {
            stdout_pending.push_str(&String::from_utf8_lossy(&chunk));
        }
        for line in stdout_pending.lines() {
            handle_progress_line(
                line.trim(),
                branches,
                &baselines,
                self.sink,
                &pair.candidate_text,
            );
        }
        while let Ok(chunk) = stderr_rx.try_recv() {
            let text = String::from_utf8_lossy(&chunk).into_owned();
            stderr_text.push_str(&text);
            stderr_pending.push_str(&text);
        }
        if !stderr_pending.is_empty() {
            for line in stderr_pending.lines() {
                if line.contains("showinfo@check") {
                    alignment.feed(line.trim_end());
                }
            }
        }
        live.poll(self.sink, &pair.candidate_text);
        if cancelled {
            return TryWindow::Cancelled;
        }
        let success = exit_status.is_some_and(|status| status.success());
        if !success {
            let lower = stderr_text.to_ascii_lowercase();
            let unrecognized =
                lower.contains("unrecognized option") || lower.contains("option not found");
            if unrecognized {
                if self.policy.branch_progress && stderr_text.contains("stats_mux_pre") {
                    return TryWindow::Unsupported(UnsupportedOption::BranchProgress);
                }
                if self.policy.limit_buffered_frames
                    && stderr_text.contains("filter_buffered_frames")
                {
                    return TryWindow::Unsupported(UnsupportedOption::BufferedFrames);
                }
                if self.policy.graph_file == quality::engine::GraphFileMode::Stream
                    && stderr_text.contains("/filter_complex")
                {
                    return TryWindow::Unsupported(UnsupportedOption::GraphFile);
                }
            }
            // 旧版 FFmpeg 对 `-/filter_complex` 的报错措辞不固定：只要失败输出提到该选项，
            // 就回退 `-filter_complex_script` 再试一次（后续若仍失败按普通失败处理）。
            if self.policy.graph_file == quality::engine::GraphFileMode::Stream
                && stderr_text.contains("/filter_complex")
            {
                return TryWindow::Unsupported(UnsupportedOption::GraphFile);
            }
            let pressure = lower.contains("out of memory")
                || lower.contains("cannot allocate memory")
                || lower.contains("cuda_error_out_of_memory")
                || lower.contains("insufficient memory")
                || lower.contains("buffered frames")
                || (lower.contains("buffered") && lower.contains("limit"))
                || lower.contains("内存余量不足");
            return TryWindow::Failed {
                pressure,
                stderr: stderr_text,
            };
        }
        let alignment_problem = alignment.problem();
        let mut branch_errors: Vec<(usize, String)> = Vec::new();
        for (index, branch) in branches.iter().enumerate() {
            let log_path = &plan.log_paths[index];
            let parsed: Result<Vec<quality::FrameScore>, String> = (|| {
                if !log_path.is_file() {
                    let hint = if branch.metric == QualityMetric::Vmaf {
                        "，请检查模型是否适用于当前分辨率，或尝试其他模型"
                    } else {
                        ""
                    };
                    return Err(format!(
                        "FFmpeg 未生成 {} 逐帧成绩{hint}。详见评测记录。",
                        branch.metric.label()
                    ));
                }
                let text = std::fs::read_to_string(log_path).map_err(|error| {
                    format!("读取 {} 逐帧成绩失败：{error}", branch.metric.label())
                })?;
                let rows = quality::engine::parse_branch_log(branch.metric, &text)?;
                map_final_rows(branch, &rows).map_err(|error| {
                    if branch.sampled && error.contains("帧号") {
                        format!("抽样帧无法可靠对齐，{error}")
                    } else {
                        error
                    }
                })
            })();
            match parsed {
                Ok(rows) => {
                    if branch.sampled
                        && let Some(problem) = &alignment_problem
                    {
                        branch_errors.push((index, problem.clone()));
                        continue;
                    }
                    let item = &mut pair.metrics[branch.item_index];
                    item.rows.extend(rows);
                    item.processed = item.rows.len() as u32;
                    self.sink.quality_set_processed_frames(
                        &pair.candidate_text,
                        branch.metric,
                        item.processed,
                    );
                }
                Err(error) => branch_errors.push((index, error)),
            }
        }
        for (index, error) in &branch_errors {
            let branch = &branches[*index];
            self.set_item_error(pair, branch.item_index, error);
            self.log(&format!("{}：{error}", branch.metric.label()));
        }
        TryWindow::Ok
    }
}

fn handle_progress_line(
    line: &str,
    branches: &[WindowBranch],
    baselines: &[u32],
    sink: &dyn QualitySink,
    path: &str,
) {
    if line.is_empty() {
        return;
    }
    let Some((index_text, count_text)) = line.split_once(':') else {
        return;
    };
    let (Ok(index), Ok(count)) = (
        index_text.trim().parse::<usize>(),
        count_text.trim().parse::<u32>(),
    ) else {
        return;
    };
    let Some(branch) = branches.get(index) else {
        return;
    };
    let count = if branch.continuous {
        count / branch.step.max(1) + 1
    } else {
        let Some(&frame) = branch.input_frames.get(count as usize) else {
            return;
        };
        branch.targets.partition_point(|target| *target <= frame) as u32
    };
    let processed = baselines
        .get(index)
        .copied()
        .unwrap_or(0)
        .saturating_add(count);
    sink.quality_set_processed_frames(path, branch.metric, processed);
}
