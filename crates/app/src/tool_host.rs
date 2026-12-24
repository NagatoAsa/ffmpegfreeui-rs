//! 集成工具页宿主实现（`ToolsHost` 的 app 侧接线）。
//!
//! UI 工具页只通过 `ffmpegfreeui_rs_ui::pages::tools::ToolsHost` 与后端交互：
//! - `probe_media` 同步调用本机 ffprobe（页面按下/双击时发生，耗时短）；
//! - 混流/合并/Whisper 的 `submit_queue` 用
//!   `QueueWiring::add_command_line_task_with_paths` 入队并携带 3FUI 的输入/输出路径与任务名；
//!   混流/合并不自动调度，Whisper 参与自动调度（再由全局自动开始设置取与）；
//! - 抽流 `start_extract`、比特率 `start_bitrate_run`、质量评测 `submit_quality_run`
//!   在后台线程用 `std::process::Command` 执行并更新共享状态，支持进度/取消。
//!
//! 说明：ffmpeg/ffprobe 路径按「FFmpeg 版本管理」的功能分配解析；宿主持有 8 功能路径表，
//! 每个工具调用按对应功能取路径并在后台线程开始时快照（运行中设置变化不影响本次调用）。
//! 队列命令走 `QueueWiring` 的公开方法。

use std::collections::VecDeque;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::probe::streams::{StreamParseError, parse_ffprobe_stream_output};
use ffmpegfreeui_rs_core::probe::{MediaInfo, parse_media_info_json};
use ffmpegfreeui_rs_core::tools::bitrate::{self, BitratePrecision, BitrateView};
use ffmpegfreeui_rs_core::tools::extract::{extract_percent, parse_progress_time};
use ffmpegfreeui_rs_core::tools::quality::{self, QualityCommand, QualityJob};
use ffmpegfreeui_rs_core::tools::{ToolCommand, ToolProgram};
use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths, probe};
use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeState;
use ffmpegfreeui_rs_ui::pages::tools::bitrate::{
    BitrateFileStatus, BitrateRequestFile, BitrateRunState,
};
use ffmpegfreeui_rs_ui::pages::tools::extract::ExtractRunState;
use ffmpegfreeui_rs_ui::pages::tools::quality::{QualityRunState, VmafModelCheckState};
use ffmpegfreeui_rs_ui::pages::tools::{ExtraFile, ToolNotifyLevel, ToolRunRequest, ToolsHost};

use crate::bus::{AppBus, NoticeLevel};
use crate::queue_wiring::QueueWiring;

/// VMAF 模型名缓存（扫描所用 ffmpeg 路径 + 模型名列表；共享给后台扫描线程）。
type VmafModelCache = Arc<Mutex<Option<(PathBuf, Vec<String>)>>>;

/// 工具页宿主（app 实现）。
pub struct AppToolsHost {
    /// 8 功能当前解析路径表（版本设置变化时由 UI `apply_feature_paths` 热更新）。
    programs: RwLock<FeatureProgramsTable>,
    app_bus: AppBus,
    queue: Option<QueueWiring>,
    /// Primary 能力缓存（ffmpeg 路径 + 探测结果）。
    capabilities: RwLock<Option<(PathBuf, Option<FfmpegCapabilities>)>>,
    /// 质量评测能力缓存（Quality 的 ffmpeg 路径 + 探测结果）。
    quality_capabilities: RwLock<Option<(PathBuf, Option<FfmpegCapabilities>)>>,
    /// libvmaf 滤镜帮助缓存（Quality 的 ffmpeg 路径 + 输出）。
    vmaf_help: RwLock<Option<(PathBuf, Option<String>)>>,
    /// 从 ffmpeg 二进制/运行库扫描到的 VMAF 模型名（后台线程扫描，可刷新）。
    vmaf_models: VmafModelCache,
    /// VMAF 扫描代次：Quality 路径切换后旧扫描结果不得覆盖新结果。
    vmaf_scan_generation: Arc<AtomicU64>,
    /// 质量评测共享状态（后台线程写，UI 轮询）。
    quality_run: Arc<QualityRunState>,
    /// 抽流共享状态（后台线程写，UI 轮询）。
    extract_run: Arc<ExtractRunState>,
    /// 比特率分析共享状态（后台线程写，UI 轮询）。
    bitrate_run: Arc<BitrateRunState>,
    /// libvmaf 是否支持 HDR 模型（延迟扫描）。
    vmaf_hdr_supported: Mutex<Option<(PathBuf, bool)>>,
    /// 后台任务日志（保留最近若干行，便于自检/排查）。
    background_log: Arc<Mutex<VecDeque<String>>>,
    /// 「检查其他 VMAF 模型」共享状态（后台线程写、UI 轮询）。
    vmaf_check: Arc<Mutex<Option<Arc<VmafModelCheckState>>>>,
    /// 最近一次 VMAF 模型扫描/滤镜查询错误（3FUI 查询失败提示用）。
    vmaf_scan_error: Arc<Mutex<Option<String>>>,
    /// 当前媒体流选择器探测（关闭/宿主退出时取消）。
    stream_probe: Arc<Mutex<Option<Arc<StreamProbeState>>>>,
}

impl AppToolsHost {
    /// 构造宿主；`programs` 为按功能解析出的 8 功能路径表；
    /// `queue` 用于「加入编码队列」模式（引擎未启动时为 `None`，此时以通知降级）。
    pub fn new(
        programs: FeatureProgramsTable,
        app_bus: AppBus,
        queue: Option<QueueWiring>,
    ) -> Self {
        let quality_ffmpeg = programs.get(FfmpegFeature::Quality).ffmpeg.clone();
        let host = Self {
            programs: RwLock::new(programs),
            app_bus,
            queue,
            capabilities: RwLock::new(None),
            quality_capabilities: RwLock::new(None),
            vmaf_help: RwLock::new(None),
            vmaf_models: Arc::new(Mutex::new(None)),
            vmaf_scan_generation: Arc::new(AtomicU64::new(0)),
            quality_run: QualityRunState::new(),
            extract_run: ExtractRunState::new(),
            bitrate_run: BitrateRunState::new(),
            vmaf_hdr_supported: Mutex::new(None),
            background_log: Arc::new(Mutex::new(VecDeque::new())),
            vmaf_check: Arc::new(Mutex::new(None)),
            vmaf_scan_error: Arc::new(Mutex::new(None)),
            stream_probe: Arc::new(Mutex::new(None)),
        };
        // VMAF 模型名需要扫描 ffmpeg 二进制/运行库（可能数百 MB），放到后台线程；
        // 扫描完成前 `vmaf_model_names()` 返回空，UI 会在后续帧自动刷新模型列表。
        start_vmaf_scan(
            quality_ffmpeg,
            Arc::clone(&host.vmaf_models),
            Arc::clone(&host.vmaf_scan_generation),
            Arc::clone(&host.vmaf_scan_error),
        );
        host
    }

    fn feature_paths(&self, feature: FfmpegFeature) -> FfmpegPaths {
        let programs = self
            .programs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let programs = programs.get(feature);
        FfmpegPaths {
            ffmpeg: programs.ffmpeg.clone(),
            ffprobe: programs.ffprobe.clone(),
            ffplay: None,
        }
    }

    fn quality_ffmpeg(&self) -> PathBuf {
        self.feature_paths(FfmpegFeature::Quality).ffmpeg
    }

    fn primary_capabilities(&self) -> Option<FfmpegCapabilities> {
        let paths = self.feature_paths(FfmpegFeature::PrimaryEncode);
        let key = paths.ffmpeg.clone();
        if let Some((cached_path, capabilities)) = self
            .capabilities
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            && *cached_path == key
        {
            return capabilities.clone();
        }
        let capabilities = probe(&paths).ok();
        *self
            .capabilities
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((key, capabilities.clone()));
        capabilities
    }

    fn quality_capabilities(&self) -> Option<FfmpegCapabilities> {
        let paths = self.feature_paths(FfmpegFeature::Quality);
        let key = paths.ffmpeg.clone();
        if let Some((cached_path, capabilities)) = self
            .quality_capabilities
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            && *cached_path == key
        {
            return capabilities.clone();
        }
        let capabilities = probe(&paths).ok();
        *self
            .quality_capabilities
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((key, capabilities.clone()));
        capabilities
    }

    fn notify(&self, level: ToolNotifyLevel, text: impl Into<String>) {
        let level = match level {
            ToolNotifyLevel::Info => NoticeLevel::Info,
            ToolNotifyLevel::Success => NoticeLevel::Info,
            ToolNotifyLevel::Warning => NoticeLevel::Warning,
            ToolNotifyLevel::Error => NoticeLevel::Error,
        };
        self.app_bus.notice(level, text);
    }

    /// 后台任务日志句柄（供 `submit(Run)` 等后台线程追加日志；保留最近若干行）。
    fn background_log_handle(&self) -> Arc<Mutex<VecDeque<String>>> {
        Arc::clone(&self.background_log)
    }

    fn write_extra_files(&self, extra_files: &[ExtraFile]) {
        for extra in extra_files {
            if let Some(parent) = extra.path.parent()
                && let Err(error) = std::fs::create_dir_all(parent)
            {
                self.notify(
                    ToolNotifyLevel::Warning,
                    format!("创建辅助目录失败 {}：{error}", parent.display()),
                );
                continue;
            }
            if let Err(error) = std::fs::write(&extra.path, extra.contents.as_bytes()) {
                self.notify(
                    ToolNotifyLevel::Warning,
                    format!("写入辅助文件失败 {}：{error}", extra.path.display()),
                );
            }
        }
    }
}

impl ToolsHost for AppToolsHost {
    fn apply_feature_paths(&self, table: FeatureProgramsTable) {
        let old = {
            let mut programs = self
                .programs
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *programs, table)
        };
        let new_primary = self.feature_paths(FfmpegFeature::PrimaryEncode);
        let old_primary = old.get(FfmpegFeature::PrimaryEncode);
        if old_primary.ffmpeg != new_primary.ffmpeg || old_primary.ffprobe != new_primary.ffprobe {
            *self
                .capabilities
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        let old_quality = old.get(FfmpegFeature::Quality).ffmpeg.clone();
        let new_quality = self.quality_ffmpeg();
        if old_quality != new_quality {
            *self
                .quality_capabilities
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            *self
                .vmaf_help
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            *self
                .vmaf_hdr_supported
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            if let Ok(mut cache) = self.vmaf_models.lock() {
                *cache = None;
            }
            if let Ok(mut error) = self.vmaf_scan_error.lock() {
                *error = None;
            }
            if let Some(state) = self.vmaf_model_check_state() {
                state.request_cancel();
            }
            start_vmaf_scan(
                new_quality,
                Arc::clone(&self.vmaf_models),
                Arc::clone(&self.vmaf_scan_generation),
                Arc::clone(&self.vmaf_scan_error),
            );
        }
    }

    fn ffmpeg_display(&self, feature: FfmpegFeature) -> String {
        self.feature_paths(feature).ffmpeg_display()
    }

    fn ffprobe_display(&self, feature: FfmpegFeature) -> String {
        self.feature_paths(feature).ffprobe_display()
    }

    fn capabilities(&self) -> Option<FfmpegCapabilities> {
        self.primary_capabilities()
    }

    fn vmaf_cuda_available(&self) -> bool {
        self.quality_capabilities()
            .is_some_and(|capabilities| capabilities.filters.contains("libvmaf_cuda"))
    }

    fn vmaf_model_names(&self) -> Vec<String> {
        let current = self.quality_ffmpeg();
        self.vmaf_models
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .filter(|(path, _)| *path == current)
            .map(|(_, names)| names)
            .unwrap_or_default()
    }

    fn vmaf_hdr_available(&self) -> bool {
        let ffmpeg = self.quality_ffmpeg();
        {
            let guard = self
                .vmaf_hdr_supported
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((path, supported)) = guard.as_ref()
                && *path == ffmpeg
            {
                return *supported;
            }
        }
        let supported = ffmpegfreeui_rs_platform::ffmpeg::vmaf_hdr_models_supported(&ffmpeg);
        *self
            .vmaf_hdr_supported
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((ffmpeg, supported));
        supported
    }

    fn refresh_vmaf_models(&self) {
        start_vmaf_scan(
            self.quality_ffmpeg(),
            Arc::clone(&self.vmaf_models),
            Arc::clone(&self.vmaf_scan_generation),
            Arc::clone(&self.vmaf_scan_error),
        );
    }

    fn start_vmaf_model_check(&self) -> Option<Arc<VmafModelCheckState>> {
        let state = Arc::new(VmafModelCheckState::new());
        if let Ok(mut slot) = self.vmaf_check.lock() {
            *slot = Some(Arc::clone(&state));
        }
        let ffmpeg = self.quality_ffmpeg();
        let cache = Arc::clone(&self.vmaf_models);
        let scan_generation = Arc::clone(&self.vmaf_scan_generation);
        let generation_at_start = scan_generation.load(Ordering::SeqCst);
        let cuda = self.vmaf_cuda_available();
        let log = Arc::clone(&self.background_log);
        let thread_state = Arc::clone(&state);
        let spawn_result = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-vmaf-model-check".to_owned())
            .spawn(move || {
                // 3FUI `获取FFmpegVmaf模型列表Async`：先确认 ffmpeg 与 libvmaf 滤镜可用。
                if let Some(error) = vmaf_filters_query_error(&ffmpeg) {
                    thread_state.finish(Some(error));
                    return;
                }
                // 3FUI `刷新Vmaf模型列表Async(True)`：先重新扫描运行库，再逐个验证候选。
                let names = ffmpegfreeui_rs_platform::ffmpeg::vmaf_model_names(&ffmpeg);
                if let Ok(mut cache) = cache.lock() {
                    // Quality 路径切换后旧检查线程不再写入模型缓存。
                    if scan_generation.load(Ordering::SeqCst) == generation_at_start {
                        *cache = Some((ffmpeg.clone(), names.clone()));
                    }
                }
                if thread_state.cancel_requested() {
                    thread_state.finish(None);
                    return;
                }
                let items =
                    ffmpegfreeui_rs_core::tools::quality::build_vmaf_model_items(&names, cuda);
                let candidates =
                    ffmpegfreeui_rs_core::tools::quality::vmaf_other_candidates(&names, &items);
                thread_state.begin(candidates.len(), cuda);
                let mut checked = 0usize;
                for model in &candidates {
                    if thread_state.cancel_requested() {
                        thread_state.finish(None);
                        return;
                    }
                    let valid = validate_vmaf_model_process_cancellable(
                        &ffmpeg,
                        model,
                        ffmpegfreeui_rs_core::tools::quality::VMAF_MODEL_VALIDATE_TIMEOUT,
                        &thread_state,
                    );
                    checked += 1;
                    thread_state.progress(checked, model, valid);
                    if let Ok(mut log) = log.lock() {
                        log.push_back(format!(
                            "[vmaf-check] {model} → {}",
                            if valid { "可用" } else { "不可用" }
                        ));
                    }
                }
                thread_state.finish(None);
            });
        if spawn_result.is_err() {
            state.finish(Some("无法启动检查其他 VMAF 模型的后台线程".to_owned()));
        }
        Some(state)
    }

    fn vmaf_model_check_state(&self) -> Option<Arc<VmafModelCheckState>> {
        self.vmaf_check.lock().ok().and_then(|slot| slot.clone())
    }

    fn cancel_vmaf_model_check(&self) {
        if let Some(state) = self.vmaf_model_check_state() {
            state.request_cancel();
        }
    }

    fn vmaf_model_scan_error(&self) -> Option<String> {
        self.vmaf_scan_error
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    fn quality_run_state(&self) -> Option<Arc<QualityRunState>> {
        Some(Arc::clone(&self.quality_run))
    }

    fn vmaf_filter_help(&self) -> Option<String> {
        let ffmpeg = self.quality_ffmpeg();
        {
            let guard = self
                .vmaf_help
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((path, help)) = guard.as_ref()
                && *path == ffmpeg
            {
                return help.clone();
            }
        }
        let help = ffmpegfreeui_rs_platform::command::new(&ffmpeg)
            .args(["-hide_banner", "-h", "filter=libvmaf"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
        *self
            .vmaf_help
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((ffmpeg, help.clone()));
        help
    }

    fn probe_media(&self, feature: FfmpegFeature, path: &Path) -> Result<MediaInfo, String> {
        probe_media_with(&self.feature_paths(feature), path)
    }

    fn start_stream_probe(
        &self,
        feature: FfmpegFeature,
        path: PathBuf,
    ) -> Option<Arc<StreamProbeState>> {
        let state = StreamProbeState::new();
        state.begin();
        if let Ok(mut slot) = self.stream_probe.lock() {
            *slot = Some(Arc::clone(&state));
        }
        let ffprobe = self.feature_paths(feature).ffprobe;
        let thread_state = Arc::clone(&state);
        if let Err(error) =
            spawn_stream_probe_task(ffprobe, path, thread_state, STREAM_PROBE_TIMEOUT)
        {
            state.error(format!("读取媒体流失败：{error}"));
        }
        Some(state)
    }

    fn cancel_stream_probe(&self) {
        let state = self.stream_probe.lock().ok().and_then(|slot| slot.clone());
        if let Some(state) = state {
            state.cancel();
            // 3FUI `取消读取()` 会同步 `Kill(True)`：宿主取消/窗口关闭/退出不等待线程轮询。
            let pid = state.child_pid();
            if pid != 0 {
                kill_process_group_id(pid);
            }
        }
    }

    fn submit_queue(&self, request: ToolRunRequest) {
        self.write_extra_files(&request.extra_files);
        let Some(queue) = self.queue.clone() else {
            self.notify(
                ToolNotifyLevel::Warning,
                "队列引擎未启动，无法把工具命令加入队列",
            );
            return;
        };
        let command_count = request.commands.len();
        for (index, command) in request.commands.iter().enumerate() {
            let name = if command_count > 1 {
                format!("{}（{}）", request.task_name, command.program.executable())
            } else {
                request.task_name.clone()
            };
            let input = if index == 0 {
                request.input.clone().unwrap_or_default()
            } else {
                PathBuf::new()
            };
            let output = command.output.clone().unwrap_or_default();
            // 3FUI：混流/合并 `参与自动调度:=False`；Whisper 使用默认 True，
            // 引擎再与全局自动开始设置取与。
            queue.add_command_line_task_with_paths_for_feature(
                request.feature,
                name,
                input,
                output,
                command.argv.clone(),
                request.allow_auto_start,
            );
        }
        self.notify(
            ToolNotifyLevel::Success,
            format!(
                "已加入编码队列：{}（{} 条命令）",
                request.task_name, command_count
            ),
        );
    }

    fn extract_run_state(&self) -> Option<Arc<ExtractRunState>> {
        Some(Arc::clone(&self.extract_run))
    }

    fn start_extract(
        &self,
        source: PathBuf,
        commands: Vec<ToolCommand>,
        duration: f64,
    ) -> Result<(), String> {
        if commands.is_empty() {
            return Err("没有可执行的抽流命令".to_owned());
        }
        if self.extract_run.snapshot().running {
            return Err("已有抽流任务正在运行".to_owned());
        }
        self.extract_run.begin(commands.len());
        // 抽流固定使用「抽流」功能；线程启动时快照，运行中设置变化不影响本次执行。
        let paths = self.feature_paths(FfmpegFeature::Extract);
        let state = Arc::clone(&self.extract_run);
        let app_bus = self.app_bus.clone();
        std::thread::Builder::new()
            .name("ffmpegfreeui-rs-extract-run".to_owned())
            .spawn(move || {
                run_extract_commands(&paths, &state, &source, &commands, duration, &app_bus);
            })
            .map(|_| ())
            .map_err(|error| {
                self.extract_run.fail(format!("无法启动抽流线程：{error}"));
                format!("无法启动抽流线程：{error}")
            })
    }

    fn cancel_extract(&self) -> bool {
        if !self.extract_run.snapshot().running {
            return false;
        }
        self.extract_run.request_cancel();
        true
    }

    fn bitrate_run_state(&self) -> Option<Arc<BitrateRunState>> {
        Some(Arc::clone(&self.bitrate_run))
    }

    fn start_bitrate_run(
        &self,
        requests: Vec<BitrateRequestFile>,
        precision: BitratePrecision,
        view: BitrateView,
    ) -> Result<(), String> {
        if requests.is_empty() {
            return Err("请先添加媒体文件".to_owned());
        }
        if self.bitrate_run.snapshot().running {
            return Err("已有比特率分析正在运行".to_owned());
        }
        self.bitrate_run.begin(&requests, precision, view);
        // 比特率分析固定使用「比特率可视化」功能；线程启动时快照。
        let paths = self.feature_paths(FfmpegFeature::Bitrate);
        let state = Arc::clone(&self.bitrate_run);
        let failure_state = Arc::clone(&self.bitrate_run);
        let app_bus = self.app_bus.clone();
        std::thread::Builder::new()
            .name("ffmpegfreeui-rs-bitrate-run".to_owned())
            .spawn(move || {
                run_bitrate_analysis(&paths, &state, &requests, precision, view, &app_bus);
            })
            .map(|_| ())
            .map_err(|error| {
                let message = format!("无法启动比特率分析线程：{error}");
                failure_state.fail_all(&message);
                message
            })
    }

    fn cancel_bitrate_run(&self) -> bool {
        if !self.bitrate_run.snapshot().running {
            return false;
        }
        self.bitrate_run.request_cancel();
        true
    }

    fn notify(&self, level: ToolNotifyLevel, text: String) {
        let level = match level {
            ToolNotifyLevel::Info => NoticeLevel::Info,
            ToolNotifyLevel::Success => NoticeLevel::Info,
            ToolNotifyLevel::Warning => NoticeLevel::Warning,
            ToolNotifyLevel::Error => NoticeLevel::Error,
        };
        self.app_bus.notice(level, text);
    }

    fn submit_quality_run(
        &self,
        job: QualityJob,
        commands: Vec<QualityCommand>,
        note: String,
        preserve_existing: bool,
    ) -> Result<(), String> {
        if commands.is_empty() {
            return Err("没有可执行的质量评测命令".to_owned());
        }
        // 质量评测固定使用「质量评测」功能；线程启动时快照。
        let paths = self.feature_paths(FfmpegFeature::Quality);
        let state = Arc::clone(&self.quality_run);
        let app_bus = self.app_bus.clone();
        let host_log = self.background_log_handle();
        let candidates: Vec<String> = job
            .candidates
            .iter()
            .map(|candidate| candidate.path.to_string_lossy().into_owned())
            .collect();
        let reference = job.reference.to_string_lossy().into_owned();
        let metrics = job.metrics.clone();
        let candidate_fps: Vec<f64> = job
            .candidates
            .iter()
            .map(|candidate| {
                candidate
                    .media
                    .as_ref()
                    .and_then(|media| media.primary_video())
                    .and_then(|video| video.frame_rate())
                    .unwrap_or(0.0)
            })
            .collect();
        let start_seconds = job.start;
        let pool = job.pool;
        std::thread::Builder::new()
            .name("ffmpegfreeui-rs-quality-run".to_owned())
            .spawn(move || {
                run_quality_commands(
                    &paths,
                    &state,
                    &reference,
                    &candidates,
                    &candidate_fps,
                    start_seconds,
                    &metrics,
                    pool,
                    &note,
                    &commands,
                    preserve_existing,
                    &app_bus,
                );
                if let Ok(mut log) = host_log.lock() {
                    log.push_back(format!("质量评测任务结束：{reference}"));
                }
            })
            .map(|_| ())
            .map_err(|error| format!("无法启动质量评测线程：{error}"))
    }

    fn cancel_quality_run(&self) -> bool {
        let snapshot = self.quality_run.snapshot();
        if !snapshot.running {
            return false;
        }
        self.quality_run.request_cancel();
        true
    }
}

/// 3FUI `Form_v6_媒体流选择器` 读取超时（`CancellationTokenSource(30s)`）。
pub const STREAM_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// 3FUI `读取探测输出Async` 单路输出最多保留 1 MiB（超出继续排空管道但不保留）。
const STREAM_PROBE_OUTPUT_LIMIT: usize = 1024 * 1024;

/// 启动媒体流选择器的后台探测线程（不等待；状态由线程写入）。
fn spawn_stream_probe_task(
    ffprobe: PathBuf,
    media: PathBuf,
    state: Arc<StreamProbeState>,
    timeout: Duration,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("ffmpegfreeui-rs-stream-probe".to_owned())
        .spawn(move || run_stream_probe(&ffprobe, &media, &state, timeout))
        .map(|_| ())
}

/// 3FUI `读取媒体Async`：`ffprobe -hide_banner <file>`，stderr/stdout 同时读取，
/// 30s 超时/取消时 kill 整个进程组（`process_group(0)` + SIGKILL）。
fn run_stream_probe(
    ffprobe: &Path,
    media: &Path,
    state: &Arc<StreamProbeState>,
    timeout: Duration,
) {
    use std::process::Stdio;

    let mut command = ffmpegfreeui_rs_platform::command::new(ffprobe);
    command
        .args(["-hide_banner"])
        .arg(media)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_background_command(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            state.error(format!("读取媒体流失败：{error}"));
            return;
        }
    };

    state.set_child_pid(child.id());
    let stderr_reader = child.stderr.take().and_then(spawn_stream_probe_reader);
    let stdout_reader = child.stdout.take().and_then(spawn_stream_probe_reader);

    let deadline = Instant::now() + timeout;
    let mut exit_status = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut wait_error = None;
    loop {
        if state.cancel_requested() {
            cancelled = true;
            kill_process_group(&mut child);
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            kill_process_group(&mut child);
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                wait_error = Some(error);
                kill_process_group(&mut child);
                break;
            }
        }
    }

    state.clear_child_pid();
    let stderr_text = stderr_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    let stdout_text = stdout_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();

    if cancelled {
        state.cancel();
        return;
    }
    if timed_out {
        state.error("读取媒体流超时");
        return;
    }
    if let Some(error) = wait_error {
        state.error(format!("读取媒体流失败：{error}"));
        return;
    }
    let Some(status) = exit_status else {
        state.error("读取媒体流失败：ffprobe 未返回退出状态");
        return;
    };
    if !status.success() {
        // 3FUI：`"读取媒体流失败：" & LimitText(stderr.Trim(), 300)`。
        let stderr = stderr_text.trim();
        state.error(format!("读取媒体流失败：{}", limit_agent_text(stderr, 300)));
        return;
    }

    // 3FUI：`(stderr & vbLf & stdout)` 后按行拆空行；顺序固定 stderr 在前。
    let combined = format!("{stderr_text}\n{stdout_text}");
    match parse_ffprobe_stream_output(&combined) {
        Err(StreamParseError::EmptyOutput) => state.empty_output(),
        Ok(data) => state.ready(data),
    }
}

/// 启动一路输出读取线程（保留前 1 MiB，其余继续排空避免子进程阻塞）。
fn spawn_stream_probe_reader<R>(reader: R) -> Option<std::thread::JoinHandle<String>>
where
    R: Read + Send + 'static,
{
    std::thread::Builder::new()
        .name("ffmpegfreeui-rs-stream-probe-io".to_owned())
        .spawn(move || read_stream_probe_output(reader))
        .ok()
}

fn read_stream_probe_output<R: Read>(mut reader: R) -> String {
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let remaining = STREAM_PROBE_OUTPUT_LIMIT.saturating_sub(output.len());
                if remaining > 0 {
                    let take = count.min(remaining);
                    output.extend_from_slice(&buffer[..take]);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// 3FUI `Agent通用工具_v6.LimitText`（默认后缀 `...[已截断]`，按 UTF-16 长度近似为字符数）。
fn limit_agent_text(text: &str, max_length: usize) -> String {
    const SUFFIX: &str = "...[已截断]";
    let length = text.chars().count();
    if length <= max_length {
        return text.to_owned();
    }
    if max_length == 0 {
        return String::new();
    }
    let suffix_length = SUFFIX.chars().count();
    if suffix_length >= max_length {
        return SUFFIX.chars().take(max_length).collect();
    }
    let keep = max_length - suffix_length;
    let mut result: String = text.chars().take(keep).collect();
    result.push_str(SUFFIX);
    result
}

/// 用指定 ffprobe 探测媒体信息。
fn probe_media_with(paths: &FfmpegPaths, path: &Path) -> Result<MediaInfo, String> {
    let args = ffmpegfreeui_rs_core::probe::commands::media_info_args(path);
    let output = ffmpegfreeui_rs_platform::command::new(&paths.ffprobe)
        .args(&args)
        .output()
        .map_err(|error| format!("执行 ffprobe 失败：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe 读取媒体信息失败：{}",
            stderr.lines().last().unwrap_or("未知错误")
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_media_info_json(&text).map_err(|error| format!("解析 ffprobe JSON 失败：{error}"))
}

/// 后台逐条执行抽流命令，更新进度并支持取消（3FUI `运行提取Async`）。
fn run_extract_commands(
    paths: &FfmpegPaths,
    state: &Arc<ExtractRunState>,
    source: &Path,
    commands: &[ToolCommand],
    duration: f64,
    app_bus: &AppBus,
) {
    let total = commands.len();
    for (index, command) in commands.iter().enumerate() {
        if state.cancel_requested() {
            state.finish(true);
            app_bus.notice(NoticeLevel::Info, "抽流已取消");
            return;
        }
        let output_name = command
            .output
            .as_ref()
            .and_then(|output| output.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| command.description().to_owned());
        state.begin_stream(
            index,
            output_name,
            extract_percent(index, total, None, duration),
        );
        let program = match command.program {
            ToolProgram::Ffmpeg => paths.ffmpeg.clone(),
            ToolProgram::Ffprobe => paths.ffprobe.clone(),
        };
        let mut child = match ffmpegfreeui_rs_platform::command::new(&program)
            .args(&command.argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                let message = format!("无法执行 {}：{error}", program.display());
                state.fail(message.clone());
                app_bus.notice(NoticeLevel::Error, message);
                return;
            }
        };
        let Some(stderr) = child.stderr.take() else {
            state.fail("无法读取 ffmpeg 输出");
            return;
        };
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let reader = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-extract-stderr".to_owned())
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
        loop {
            if state.cancel_requested() {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                exit_status = Some(status);
                break;
            }
            while let Ok(chunk) = rx.try_recv() {
                stderr_text.push_str(&String::from_utf8_lossy(&chunk));
                if let Some(seconds) = parse_progress_time(&stderr_text) {
                    state.set_percent(extract_percent(index, total, Some(seconds), duration));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        if let Ok(handle) = reader {
            let _ = handle.join();
        }
        let _ = child.wait();
        while let Ok(chunk) = rx.try_recv() {
            stderr_text.push_str(&String::from_utf8_lossy(&chunk));
        }
        if cancelled {
            state.finish(true);
            app_bus.notice(NoticeLevel::Info, "抽流已取消");
            return;
        }
        if exit_status.map(|status| status.success()).unwrap_or(false) {
            state.finish_stream(index + 1);
        } else {
            let message = last_stderr_error(&stderr_text);
            state.fail(message.clone());
            app_bus.notice(
                NoticeLevel::Error,
                format!("抽流失败（{}）：{message}", source.display()),
            );
            return;
        }
    }
    state.finish(false);
    app_bus.notice(
        NoticeLevel::Info,
        format!("抽流完成：{} 个流", commands.len()),
    );
}

/// 后台逐文件分析比特率：探测流 → 运行 ffprobe 包读取 → 聚合，支持停止。
fn run_bitrate_analysis(
    paths: &FfmpegPaths,
    state: &Arc<BitrateRunState>,
    requests: &[BitrateRequestFile],
    precision: BitratePrecision,
    view: BitrateView,
    app_bus: &AppBus,
) {
    let mut cancelled = false;
    for (index, request) in requests.iter().enumerate() {
        if state.cancel_requested() {
            cancelled = true;
            break;
        }
        state.begin_file(index);
        let media = match probe_media_with(paths, &request.path) {
            Ok(media) => media,
            Err(error) => {
                state.set_error(index, BitrateFileStatus::Failed, error);
                continue;
            }
        };
        let available = bitrate::available_selection_text(&media);
        let selected = if request.selection.trim().is_empty() {
            bitrate::default_selection(&media)
        } else {
            match bitrate::parse_stream_selector(&request.selection, &media) {
                Ok(selected) => selected,
                Err(error) => {
                    state.set_error(index, BitrateFileStatus::Failed, error);
                    continue;
                }
            }
        };
        let selected_text = bitrate::stream_selection_text(&media, &selected);
        state.set_streams(
            index,
            selected_text,
            available,
            media.duration_seconds().unwrap_or(0.0),
        );
        if selected.is_empty() {
            state.set_error(index, BitrateFileStatus::Failed, "当前模式无可用流");
            continue;
        }
        let command = bitrate::sample_packets_command(&request.path);
        let mut child = match ffmpegfreeui_rs_platform::command::new(&paths.ffprobe)
            .args(&command.argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                state.set_error(
                    index,
                    BitrateFileStatus::Failed,
                    format!("无法启动 ffprobe：{error}"),
                );
                continue;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            state.set_error(index, BitrateFileStatus::Failed, "无法读取 ffprobe 输出");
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
            if state.cancel_requested() {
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
            state.set_error(index, BitrateFileStatus::Stopped, "已停止");
            break;
        }
        if !exit_status.map(|status| status.success()).unwrap_or(false) {
            state.set_error(
                index,
                BitrateFileStatus::Failed,
                "ffprobe 读取包数据失败（请检查媒体文件）",
            );
            continue;
        }
        match bitrate::analyze_selected(
            std::io::Cursor::new(bytes),
            &media,
            precision,
            view,
            &selected,
        ) {
            Ok(analysis) => state.set_result(index, analysis),
            Err(error) => state.set_error(index, BitrateFileStatus::Failed, error.to_string()),
        }
    }
    state.finish(cancelled);
    if cancelled {
        app_bus.notice(NoticeLevel::Info, "比特率分析已停止");
    }
}

/// 用 3FUI 原命令验证单个其他 VMAF 模型（默认 10s 超时；超时/错误都视为不可用）。
///
/// 仅 Unix 测试模块使用（`mod tests` 是 `cfg(all(test, unix))`），按需门控。
#[cfg(all(test, unix))]
fn validate_vmaf_model_process(ffmpeg: &Path, model: &str) -> bool {
    validate_vmaf_model_process_cancellable(
        ffmpeg,
        model,
        ffmpegfreeui_rs_core::tools::quality::VMAF_MODEL_VALIDATE_TIMEOUT,
        &VmafModelCheckState::new(),
    )
}

/// 可注入超时的验证实现（单测用假 ffmpeg 脚本；取消令牌用于 kill 子进程）。
#[cfg(all(test, unix))]
fn validate_vmaf_model_process_with_timeout(ffmpeg: &Path, model: &str, timeout: Duration) -> bool {
    validate_vmaf_model_process_cancellable(ffmpeg, model, timeout, &VmafModelCheckState::new())
}

/// 验证实现：等待期间轮询取消令牌与超时；取消/超时 kill 整个进程组（Unix `process_group(0)`）。
fn validate_vmaf_model_process_cancellable(
    ffmpeg: &Path,
    model: &str,
    timeout: Duration,
    state: &VmafModelCheckState,
) -> bool {
    use std::process::Stdio;

    let args = ffmpegfreeui_rs_core::tools::quality::validate_vmaf_model_args(model);
    let mut command = ffmpegfreeui_rs_platform::command::new(ffmpeg);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_background_command(&mut command);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if state.cancel_requested() || Instant::now() >= deadline {
                    kill_process_group(&mut child);
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                kill_process_group(&mut child);
                return false;
            }
        }
    }
}

/// 后台子进程（ffprobe / 模型验证）统一配置：Unix 独立进程组；Windows 隐藏控制台。
fn configure_background_command(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    // Windows：CREATE_NO_WINDOW（GUI 进程启动后台控制台程序时不闪窗）。
    ffmpegfreeui_rs_platform::command::configure(command);
}

/// 杀掉子进程及其进程组（Unix `kill -KILL -<pgid>`；Windows 原生终止进程树）。
fn kill_process_group(child: &mut std::process::Child) {
    kill_process_group_id(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// 只向进程组/进程树发终止信号（不持有 `Child` 时用于同步取消；由轮询线程负责收尸）。
fn kill_process_group_id(pid: u32) {
    #[cfg(windows)]
    {
        // 原生 Toolhelp + TerminateProcess：不启动 taskkill 控制台子进程。
        ffmpegfreeui_rs_platform::process::terminate_process_tree(pid);
    }
    #[cfg(unix)]
    {
        use std::process::Stdio;

        let _ = std::process::Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// 3FUI `获取FFmpegVmaf模型列表Async` 前置校验：ffmpeg `-filters` 可运行且包含 libvmaf。
fn vmaf_filters_query_error(ffmpeg: &Path) -> Option<String> {
    use std::process::Stdio;

    match ffmpegfreeui_rs_platform::command::new(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        Err(_) => Some("无法运行 FFmpeg 滤镜查询（ffmpeg 不可执行）".to_owned()),
        Ok(output) if !output.status.success() => Some(format!(
            "FFmpeg 滤镜查询失败（退出码 {}）",
            output.status.code().unwrap_or(-1)
        )),
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            let has_libvmaf = text.lines().any(|line| {
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|name| name.eq_ignore_ascii_case("libvmaf"))
            });
            if has_libvmaf {
                None
            } else {
                Some("当前 FFmpeg 不支持 libvmaf 滤镜".to_owned())
            }
        }
    }
}

impl Drop for AppToolsHost {
    fn drop(&mut self) {
        // 应用退出/宿主销毁：中止仍在跑的其他模型验证（等待循环会 kill 子进程组）。
        if let Some(state) = self.vmaf_model_check_state() {
            state.request_cancel();
        }
        // 媒体流选择器探测：请求取消（后台轮询线程 kill 进程组并退出）。
        self.cancel_stream_probe();
    }
}

/// 启动 VMAF 模型扫描线程（已在扫描时跳过；完成后覆盖缓存）。
fn start_vmaf_scan(
    ffmpeg: std::path::PathBuf,
    cache: VmafModelCache,
    generation: Arc<AtomicU64>,
    scan_error: Arc<Mutex<Option<String>>>,
) {
    let token = generation.fetch_add(1, Ordering::SeqCst) + 1;
    let thread_generation = Arc::clone(&generation);
    let thread_error = Arc::clone(&scan_error);
    let spawned = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-vmaf-model-scan".to_owned())
        .spawn(move || {
            let error = vmaf_filters_query_error(&ffmpeg);
            let models = ffmpegfreeui_rs_platform::ffmpeg::vmaf_model_names(&ffmpeg);
            // Quality 路径切换后的旧扫描结果不得覆盖新结果。
            if thread_generation.load(Ordering::SeqCst) != token {
                return;
            }
            if let Ok(mut slot) = thread_error.lock() {
                *slot = error;
            }
            if let Ok(mut cache) = cache.lock() {
                *cache = Some((ffmpeg, models));
            }
        });
    if let Err(error) = spawned
        && generation.load(Ordering::SeqCst) == token
        && let Ok(mut slot) = scan_error.lock()
    {
        *slot = Some(format!("无法启动 VMAF 模型扫描线程：{error}"));
    }
}

/// 后台执行一轮质量评测：逐命令更新共享状态，支持取消与实时帧数。
#[allow(clippy::too_many_arguments)]
fn run_quality_commands(
    paths: &FfmpegPaths,
    state: &Arc<QualityRunState>,
    reference: &str,
    candidates: &[String],
    candidate_fps: &[f64],
    start_seconds: f64,
    metrics: &[ffmpegfreeui_rs_core::tools::quality::QualityMetric],
    pool: ffmpegfreeui_rs_core::tools::quality::VmafPool,
    note: &str,
    commands: &[QualityCommand],
    preserve_existing: bool,
    app_bus: &AppBus,
) {
    state.begin_with_timing(
        reference,
        candidates,
        candidate_fps,
        start_seconds,
        metrics,
        note,
        preserve_existing,
    );
    let mut cancelled = false;
    for command in commands {
        if state.cancel_requested() {
            cancelled = true;
            break;
        }
        let path = command.candidate.to_string_lossy().into_owned();
        state.begin_file(&path);
        state.begin_metric(&path, command.metric);
        // 3FUI 失败隔离：运行前已判定失败的 VMAF 项不启动 FFmpeg，只记录原因并继续其他指标。
        if let Some(error) = &command.prefailed {
            state.reset_live_metric(&path, command.metric);
            state.log(format!(
                "文件：{path}\n项目：{}\n本项结果：{}，{error}",
                command.metric.label(),
                quality::metric_failure_text(command.metric, error, true)
            ));
            state.fail_metric(&path, command.metric, error);
            state.finish_file(&path);
            continue;
        }
        let mut attempt_command: &ToolCommand = &command.command;
        let mut using_fallback = false;
        loop {
            let program = match attempt_command.program {
                ToolProgram::Ffmpeg => paths.ffmpeg.clone(),
                ToolProgram::Ffprobe => paths.ffprobe.clone(),
            };
            state.log(format!(
                "文件：{path}\n项目：{}\n命令行：{} {}",
                command.metric.label(),
                program.display(),
                attempt_command.argv.join(" ")
            ));
            match run_quality_attempt(&program, attempt_command, state, &path, command) {
                QualityAttemptOutcome::SpawnFailed(error) => {
                    state.fail_metric(&path, command.metric, &error);
                    break;
                }
                QualityAttemptOutcome::Cancelled => {
                    cancelled = true;
                    state.cancel_metric(&path, command.metric);
                    state.finish_file(&path);
                    break;
                }
                QualityAttemptOutcome::Finished { success, stderr } => {
                    if success {
                        let stats_text = quality_stats_text(command);
                        let result =
                            quality::parse_stats(command.metric, &stats_text, &stderr, pool);
                        if result.summary.is_some() {
                            state.finish_metric(&path, command.metric, &result);
                            state.log(format!("本项结果：{}", result.summary_text()));
                            app_bus.notice(
                                NoticeLevel::Info,
                                format!(
                                    "质量评测完成（{}，候选 {}）：{}",
                                    command.metric.label(),
                                    command.candidate.display(),
                                    result.summary_text()
                                ),
                            );
                        } else {
                            let error = "未能解析评测结果".to_owned();
                            state.fail_metric(&path, command.metric, &error);
                            state.log(format!(
                                "本项结果：{}，{error}",
                                quality::metric_failure_text(command.metric, &error, true)
                            ));
                        }
                        break;
                    }
                    // exit != 0：硬解命令失败后自动用软件解码重试一次；
                    // 回退也失败才把该项判失败。
                    if !using_fallback && let Some(fallback) = &command.fallback {
                        state.log("硬解失败，回退软件解码");
                        state.reset_live_metric(&path, command.metric);
                        // 清掉失败尝试可能留下的部分 stats/JSON，避免回退解析到旧数据。
                        remove_quality_artifacts(command);
                        attempt_command = fallback;
                        using_fallback = true;
                        continue;
                    }
                    let error = last_stderr_error(&stderr);
                    state.fail_metric(&path, command.metric, &error);
                    state.log(format!(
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
        state.finish_file(&path);
        // 清理本命令产物（3FUI 也在结束后删除临时文件）。
        remove_quality_artifacts(command);
    }
    if cancelled {
        state.finish(true, None);
    } else {
        state.finish(false, None);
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
    metric: quality::QualityMetric,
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

    fn poll(&mut self, state: &QualityRunState, path: &str) {
        if self.metric == quality::QualityMetric::Vmaf {
            self.poll_vmaf_prefix(state, path);
        } else {
            self.poll_stats_lines(state, path);
        }
    }

    /// PSNR/SSIM/XPSNR stats 按行追加：每次只读新增字节，半行留在 `pending` 等下次补齐。
    fn poll_stats_lines(&mut self, state: &QualityRunState, path: &str) {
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
            state.append_live_frames(path, self.metric, &points);
        }
    }

    /// libvmaf 的 JSON 通常只在进程 uninit 时写出；若日志增长，则容忍半 JSON 尾部并更新已有帧。
    fn poll_vmaf_prefix(&mut self, state: &QualityRunState, path: &str) {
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
        let partial = quality::parse_partial_stats(quality::QualityMetric::Vmaf, &text);
        if !partial.frames.is_empty() {
            state.replace_live_frames(path, self.metric, &partial.frames);
        }
    }
}

/// 执行一次质量评测命令并收集 stderr/进度；主命令与软件回退共用。
fn run_quality_attempt(
    program: &Path,
    attempt_command: &ToolCommand,
    state: &QualityRunState,
    path: &str,
    command: &QualityCommand,
) -> QualityAttemptOutcome {
    let metric = command.metric;
    // 每次新尝试（含硬解失败后的软件回退）都从空帧集开始，避免混入旧尝试数据。
    state.reset_live_metric(path, metric);
    let mut child = match ffmpegfreeui_rs_platform::command::new(program)
        .args(&attempt_command.argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return QualityAttemptOutcome::SpawnFailed(format!("无法启动 ffmpeg：{error}"));
        }
    };
    let Some(stderr) = child.stderr.take() else {
        return QualityAttemptOutcome::SpawnFailed("无法读取 ffmpeg 输出".to_owned());
    };
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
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
        if state.cancel_requested() {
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
                state.set_processed_frames(path, metric, frames);
            }
        }
        if Instant::now() >= next_live_poll {
            live_reader.poll(state, path);
            next_live_poll = Instant::now() + QUALITY_LIVE_POLL_INTERVAL;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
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
            state.set_processed_frames(path, metric, frames);
        }
    }
    // 取消/失败/正常退出前再吸一次已经完整写出的内容；成功路径随后仍以完整 stats/JSON 为准。
    live_reader.poll(state, path);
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

/// 取 stderr 最后一行有效错误（3FUI `提取错误信息`）。
fn last_stderr_error(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "FFmpeg 执行失败".to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::tools::quality::QualityCandidate;
    use ffmpegfreeui_rs_ui::pages::tools::ToolsHost;
    use ffmpegfreeui_rs_ui::pages::tools::quality::QualityCellState;
    use std::path::PathBuf;

    /// 测试用：所有功能使用同一对 ffmpeg/ffprobe（按功能解析的专项用例另行建表）。
    fn host_with_paths(paths: FfmpegPaths) -> AppToolsHost {
        AppToolsHost::new(
            FeatureProgramsTable::all_same(paths.ffmpeg, paths.ffprobe),
            AppBus::new(),
            None,
        )
    }

    fn write_executable(path: &Path, contents: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建测试目录");
        }
        std::fs::write(path, contents).expect("写测试可执行文件");
        let mut permissions = std::fs::metadata(path).expect("元数据").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).expect("设置执行权限");
    }

    /// 写一个能通过能力探测的假 ffmpeg（`-version` 输出指定版本）。
    fn write_probe_ffmpeg(dir: &Path, version: &str) -> PathBuf {
        let script = format!(
            r#"#!/bin/sh
case "$*" in
  *-version*) echo "ffmpeg version {version} Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... libvmaf VV->V VMAF\n ... libvmaf_cuda VV->V CUDA VMAF\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\nvaapi\n' ;;
  *-formats*) printf 'Formats:\n DE matroska\n' ;;
  *) echo "ffmpeg version {version}" ;;
esac
"#
        );
        let path = dir.join("ffmpeg");
        write_executable(&path, script.as_bytes());
        path
    }

    #[test]
    fn tool_host_resolves_feature_programs() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-toolhost-features-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let primary = dir.join("primary");
        let mux = dir.join("mux");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_bitrate_media.json");
        let used_primary = dir.join("used-primary");
        let used_mux = dir.join("used-mux");
        let probe_script = |marker: &Path| {
            format!(
                "#!/bin/sh\necho used > '{}'\ncat '{}'\n",
                marker.display(),
                fixture.display()
            )
        };
        write_executable(&primary.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
        write_executable(
            &primary.join("ffprobe"),
            probe_script(&used_primary).as_bytes(),
        );
        write_executable(&mux.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
        write_executable(&mux.join("ffprobe"), probe_script(&used_mux).as_bytes());

        let primary_paths = FfmpegPaths {
            ffmpeg: primary.join("ffmpeg"),
            ffprobe: primary.join("ffprobe"),
            ffplay: None,
        };
        let mut table =
            FeatureProgramsTable::all_same(primary_paths.ffmpeg.clone(), primary_paths.ffprobe);
        table.set(
            FfmpegFeature::Mux,
            ffmpegfreeui_rs_core::ffmpeg::FeaturePrograms {
                ffmpeg: mux.join("ffmpeg"),
                ffprobe: mux.join("ffprobe"),
            },
        );
        let host = AppToolsHost::new(table, AppBus::new(), None);
        assert_eq!(
            host.ffmpeg_display(FfmpegFeature::Mux),
            mux.join("ffmpeg").to_string_lossy()
        );
        assert_eq!(
            host.ffprobe_display(FfmpegFeature::Mux),
            mux.join("ffprobe").to_string_lossy()
        );
        assert_eq!(
            host.ffprobe_display(FfmpegFeature::PrimaryEncode),
            primary.join("ffprobe").to_string_lossy()
        );

        host.probe_media(FfmpegFeature::Mux, Path::new("/videos/sample.mkv"))
            .expect("混流功能应使用混流的 ffprobe 探测成功");
        assert!(used_mux.is_file(), "混流探测应调用混流功能的 ffprobe");
        assert!(
            !used_primary.is_file(),
            "混流探测不得调用主要编码任务的 ffprobe"
        );
        host.probe_media(
            FfmpegFeature::PrimaryEncode,
            Path::new("/videos/sample.mkv"),
        )
        .expect("主要编码任务探测成功");
        assert!(used_primary.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_change_invalidates_tool_capabilities() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-toolhost-invalidate-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let old_dir = dir.join("old");
        let new_dir = dir.join("new");
        let quality_dir = dir.join("quality");
        let old_ffmpeg = write_probe_ffmpeg(&old_dir, "8.1.0");
        let new_ffmpeg = write_probe_ffmpeg(&new_dir, "9.0.0");
        for dir in [&old_dir, &new_dir] {
            write_executable(&dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
        }
        let quality_ffmpeg = quality_dir.join("ffmpeg");
        write_executable(&quality_ffmpeg, b"\x00vmaf_v0.6.1\x00vmaf_v1.0.16_3d0h\x00");

        let mut table = FeatureProgramsTable::all_same(old_ffmpeg.clone(), old_dir.join("ffprobe"));
        let host = AppToolsHost::new(table.clone(), AppBus::new(), None);
        let caps = host.capabilities().expect("旧路径应探测成功");
        assert_eq!(
            caps.version,
            ffmpegfreeui_rs_platform::ffmpeg::FfmpegVersion::new(8, 1, 0)
        );
        assert_eq!(
            host.ffmpeg_display(FfmpegFeature::PrimaryEncode),
            old_ffmpeg.to_string_lossy()
        );

        // Primary 路径变化：能力缓存失效并重新探测，显示路径同步变化。
        table = FeatureProgramsTable::all_same(new_ffmpeg.clone(), new_dir.join("ffprobe"));
        host.apply_feature_paths(table.clone());
        let caps = host.capabilities().expect("新路径应重新探测成功");
        assert_eq!(
            caps.version,
            ffmpegfreeui_rs_platform::ffmpeg::FfmpegVersion::new(9, 0, 0)
        );
        assert_eq!(
            host.ffmpeg_display(FfmpegFeature::PrimaryEncode),
            new_ffmpeg.to_string_lossy()
        );

        // Quality 路径变化：重启 VMAF 扫描并只接受新路径的模型。
        let mut next = table;
        next.set(
            FfmpegFeature::Quality,
            ffmpegfreeui_rs_core::ffmpeg::FeaturePrograms {
                ffmpeg: quality_ffmpeg.clone(),
                ffprobe: quality_dir.join("ffprobe"),
            },
        );
        host.apply_feature_paths(next);
        let mut models = Vec::new();
        for _ in 0..100 {
            models = host.vmaf_model_names();
            if !models.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            models.iter().any(|model| model == "vmaf_v1.0.16_3d0h"),
            "Quality 路径变化后应扫描新 ffmpeg 的 VMAF 模型：{models:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_quality_e2e_when_env_configured() {
        let Ok(ffmpeg) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_FFMPEG") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_REAL_FFMPEG");
            return;
        };
        let Ok(reference) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_REF") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_REAL_REF");
            return;
        };
        let Ok(candidate) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_CAND") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_REAL_CAND");
            return;
        };
        let ffmpeg = PathBuf::from(ffmpeg);
        let ffprobe = ffmpeg.with_file_name("ffprobe");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg,
            ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        let reference_media = host
            .probe_media(FfmpegFeature::Quality, Path::new(&reference))
            .expect("探测参考视频");
        let candidate_media = host
            .probe_media(FfmpegFeature::Quality, Path::new(&candidate))
            .expect("探测对比视频");
        let mut names = host.vmaf_model_names();
        for _ in 0..200 {
            if !names.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            names = host.vmaf_model_names();
        }
        assert!(!names.is_empty(), "应扫描到 VMAF 模型");
        let items = ffmpegfreeui_rs_core::tools::quality::build_vmaf_model_items(
            &names,
            host.vmaf_cuda_available(),
        );
        let video = reference_media.primary_video().expect("参考视频流");
        let is_hdr =
            ffmpegfreeui_rs_core::tools::quality::is_hdr_transfer(video.color_transfer.as_deref());
        let hdr_available = host.vmaf_hdr_available();
        let (width, height) = video
            .display_size()
            .unwrap_or((video.width.unwrap_or(0), video.height.unwrap_or(0)));
        let (model_item, note) = ffmpegfreeui_rs_core::tools::quality::select_auto_vmaf_model(
            &items,
            width,
            height,
            video.frame_rate().unwrap_or(0.0),
            is_hdr && hdr_available,
        )
        .expect("AUTO 选型");
        eprintln!("AUTO → {}（{note}）", model_item.model.label);
        let stats_dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-real-quality-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from(&reference),
            reference_media: Some(reference_media),
            candidates: vec![QualityCandidate::new(&candidate, Some(candidate_media))],
            metrics: vec![
                quality::QualityMetric::Psnr,
                quality::QualityMetric::Ssim,
                quality::QualityMetric::Vmaf,
                quality::QualityMetric::Xpsnr,
            ],
            model: Some(model_item.model),
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(5.0),
            stats_dir,
            threads: Some(4),
            vmaf_cuda: model_item.use_cuda,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        host.submit_quality_run(job, commands, note, false)
            .expect("提交评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..1200 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        eprintln!("snapshot = {snapshot:?}");
        assert!(snapshot.finished, "真实评测未在 120 秒内结束");
        for file in &snapshot.files {
            for (index, cell) in file.cells.iter().enumerate() {
                eprintln!(
                    "metric {}: state={:?} summary={:?} error={}",
                    index, cell.state, cell.summary, cell.error
                );
            }
        }
        assert!(
            snapshot.files[0]
                .cells
                .iter()
                .all(|cell| cell.state == QualityCellState::Done),
            "四个指标应全部完成：{snapshot:?}"
        );
    }

    #[test]
    fn quality_runner_updates_shared_state_and_parses_stats() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-runner-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      printf 'n:1 psnr_avg:40.000000\nn:2 psnr_avg:42.000000\n' > "$file"
      ;;
  esac
done
printf 'average:41.000000\n' >&2
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = AppToolsHost::new(
            FeatureProgramsTable::all_same(paths.ffmpeg, paths.ffprobe),
            AppBus::new(),
            None,
        );
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(
            snapshot.files[0].cells[0].state,
            QualityCellState::Done,
            "PSNR 单元格应完成：{snapshot:?}"
        );
        assert_eq!(snapshot.files[0].cells[0].summary, Some(41.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_publishes_live_frames_before_finish_and_keeps_final_summary() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-live-psnr-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
file=
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      ;;
  esac
done
printf 'n:1 psnr_avg:40.000000\nn:2 psnr_avg:42.000000\n' > "$file"
sleep 1
printf 'n:3 psnr_avg:44.000000\n' >> "$file"
printf 'average:42.500000\n' >&2
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = AppToolsHost::new(
            FeatureProgramsTable::all_same(paths.ffmpeg, paths.ffprobe),
            AppBus::new(),
            None,
        );
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        let mut live_before_finish = None;
        for _ in 0..400 {
            snapshot = state.snapshot();
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.first())
                && snapshot.running
                && !snapshot.finished
                && cell.state == QualityCellState::Running
                && cell.frames.len() >= 2
                && cell.summary.is_none()
            {
                live_before_finish = Some(cell.frames.clone());
            }
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        let live = live_before_finish
            .unwrap_or_else(|| panic!("进程结束前应已发布至少两帧实时数据：{snapshot:?}"));
        assert_eq!(
            live,
            vec![(0, 40.0), (1, 42.0)],
            "首屏实时帧应来自已写完的 stats 行"
        );
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("完成后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Done);
        assert_eq!(cell.summary, Some(42.5), "最终汇总仍以完成后的 stderr 为准");
        assert_eq!(
            cell.frames,
            vec![(0, 40.0), (1, 42.0), (2, 44.0)],
            "最终逐帧数据应完整"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_cancel_preserves_live_frames_and_remains_summary_free() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-live-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
file=
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      ;;
  esac
done
printf 'n:1 psnr_avg:38.000000\nn:2 psnr_avg:39.500000\n' > "$file"
exec sleep 10
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..400 {
            snapshot = state.snapshot();
            if snapshot
                .files
                .first()
                .and_then(|file| file.cells.first())
                .is_some_and(|cell| cell.frames.len() >= 2)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        {
            let cell = snapshot
                .files
                .first()
                .and_then(|file| file.cells.first())
                .unwrap_or_else(|| panic!("取消前应已初始化 PSNR 单元格：{snapshot:?}"));
            assert_eq!(cell.frames, vec![(0, 38.0), (1, 39.5)]);
        }
        assert!(snapshot.running && !snapshot.finished);
        let cancel_at = Instant::now();
        state.request_cancel();
        for _ in 0..300 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "取消应及时结束（实际 {:?}）",
            cancel_at.elapsed()
        );
        assert!(snapshot.finished && snapshot.cancelled, "{snapshot:?}");
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("取消结束后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Cancelled);
        assert_eq!(cell.summary, None);
        assert_eq!(
            cell.frames,
            vec![(0, 38.0), (1, 39.5)],
            "取消应保留已读到的部分逐帧数据"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_failure_without_fallback_preserves_live_frames() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-live-failure-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
file=
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      ;;
  esac
done
printf 'n:1 psnr_avg:36.500000\nn:2 psnr_avg:37.500000\n' > "$file"
echo 'synthetic decode failure' >&2
exit 1
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let mut commands = quality::plan_jobs(&job).expect("规划命令");
        commands[0].fallback = None;
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..300 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(snapshot.finished && !snapshot.cancelled, "{snapshot:?}");
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("失败结束后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Failed);
        assert!(cell.error.contains("synthetic decode failure"), "{cell:?}");
        assert_eq!(cell.summary, None);
        assert_eq!(
            cell.frames,
            vec![(0, 36.5), (1, 37.5)],
            "失败项应保留已读到的部分逐帧数据供图表/导出使用"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_retries_software_decode_after_hwaccel_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{}"
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${{arg#*stats_file=}}"
      file="${{file%%:*}}"
      printf 'n:1 psnr_avg:40.000000\n' > "$file"
      ;;
  esac
done
case " $* " in
  *" -hwaccel auto "*)
    echo 'hardware decode failed' >&2
    exit 1
    ;;
esac
printf 'average:41.000000\n' >&2
exit 0
"#,
            invocations.display()
        );
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert_eq!(
            snapshot.files[0].cells[0].state,
            QualityCellState::Done,
            "软件回退成功后 PSNR 应完成：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[0].summary,
            Some(41.0),
            "应按软件回退命令的结果计分：{snapshot:?}"
        );
        assert!(
            snapshot
                .log
                .iter()
                .any(|line| line == "硬解失败，回退软件解码"),
            "日志应说明硬解失败回退：{:?}",
            snapshot.log
        );
        let invocations = std::fs::read_to_string(&invocations).expect("读取调用记录");
        // AppToolsHost 构造时可能用同一 ffmpeg 扫描 `-filters`，只统计质量评测调用。
        let calls: Vec<&str> = invocations
            .lines()
            .filter(|line| line.contains("-lavfi"))
            .collect();
        assert_eq!(calls.len(), 2, "应先硬解失败再软件重试一次：{invocations}");
        assert!(calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_cuda_vmaf_falls_back_to_software_decode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-cuda-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{}"
case " $* " in
  *" -hwaccel cuda "*)
    for arg in "$@"; do
      case "$arg" in
        *log_path=*)
          file="${{arg#*log_path=}}"
          file="${{file%%:*}}"
          printf '{{"version":"3.0.0","frames":[{{"frameNum":0,"metrics":{{"vmaf":12.5}}}}],"pooled_metrics":{{"vmaf":{{"mean":12.5}}}}}}' > "$file"
          ;;
      esac
    done
    sleep 0.8
    echo 'CUDA hardware decode failed' >&2
    exit 1
    ;;
esac
for arg in "$@"; do
  case "$arg" in
    *log_path=*)
      file="${{arg#*log_path=}}"
      file="${{file%%:*}}"
      printf '{{"frames":[{{"frameNum":0,"metrics":{{"vmaf":90.0}}}},{{"frameNum":1,"metrics":{{"vmaf":91.0}}}}],"pooled_metrics":{{"vmaf":{{"mean":90.5}}}}}}' > "$file"
      ;;
  esac
done
exit 0
"#,
            invocations.display()
        );
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Vmaf],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: true,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        let mut saw_old_live = false;
        for _ in 0..200 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.get(2))
                && snapshot.running
                && cell.state == QualityCellState::Running
                && cell
                    .frames
                    .iter()
                    .any(|(_, value)| (*value - 12.5).abs() < 1e-9)
            {
                saw_old_live = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert!(
            saw_old_live,
            "CUDA 失败尝试运行中应先发布过旧的逐帧数据：{snapshot:?}"
        );
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.get(2))
            .unwrap_or_else(|| panic!("完成后应有 VMAF 单元格：{snapshot:?}"));
        assert_eq!(
            cell.state,
            QualityCellState::Done,
            "CUDA 失败后软件回退应完成 VMAF：{snapshot:?}"
        );
        assert_eq!(
            cell.summary,
            Some(90.5),
            "应按软件回退的 JSON 计分：{snapshot:?}"
        );
        assert_eq!(
            cell.frames,
            vec![(0, 90.0), (1, 91.0)],
            "软件回退必须清掉 CUDA 尝试留下的 live frames，不得混数据"
        );
        assert!(
            snapshot
                .log
                .iter()
                .any(|line| line == "硬解失败，回退软件解码"),
            "日志应说明硬解失败回退：{:?}",
            snapshot.log
        );
        let invocations = std::fs::read_to_string(&invocations).expect("读取调用记录");
        // AppToolsHost 构造时可能用同一 ffmpeg 扫描 `-filters`，只统计质量评测调用。
        let calls: Vec<&str> = invocations
            .lines()
            .filter(|line| line.contains("-lavfi"))
            .collect();
        assert_eq!(
            calls.len(),
            2,
            "应先 CUDA 硬解失败再软件重试一次：{invocations}"
        );
        assert!(calls[0].contains("-hwaccel cuda"), "{}", calls[0]);
        assert!(calls[0].contains("libvmaf_cuda="), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        assert!(calls[1].contains("libvmaf="), "{}", calls[1]);
        assert!(!calls[1].contains("libvmaf_cuda"), "{}", calls[1]);
        assert!(!calls[1].contains("scale_cuda"), "{}", calls[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_script(name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-vmaf-check-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let path = dir.join("ffmpeg");
        std::fs::write(&path, body).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&path).expect("元数据").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("设置权限");
        path
    }

    #[test]
    fn validate_vmaf_model_process_handles_exit_zero_one_and_timeout() {
        let ok = temp_script("ok", "#!/bin/sh\nexit 0\n");
        assert!(validate_vmaf_model_process_with_timeout(
            &ok,
            "vmaf_v0.6.1",
            Duration::from_millis(500)
        ));
        let fail = temp_script("fail", "#!/bin/sh\nexit 1\n");
        assert!(!validate_vmaf_model_process_with_timeout(
            &fail,
            "vmaf_v0.6.1",
            Duration::from_millis(500)
        ));
        let hang = temp_script("hang", "#!/bin/sh\nsleep 5\nexit 0\n");
        let started = Instant::now();
        assert!(!validate_vmaf_model_process_with_timeout(
            &hang,
            "vmaf_v0.6.1",
            Duration::from_millis(300)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "超时应及时返回，不被 sleep 拖住"
        );
    }

    #[test]
    fn cancel_kills_running_ffmpeg_process_group_within_one_second() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-vmaf-cancel-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let pid_file = dir.join("child.pid");
        let script_path = dir.join("ffmpeg");
        let script = format!(
            "#!/bin/sh\necho $$ > {}\nexec sleep 5\n",
            pid_file.display()
        );
        std::fs::write(&script_path, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("设置权限");

        let state = Arc::new(VmafModelCheckState::new());
        let thread_state = Arc::clone(&state);
        let ffmpeg = script_path.clone();
        let handle = std::thread::spawn(move || {
            validate_vmaf_model_process_cancellable(
                &ffmpeg,
                "vmaf_v0.6.1",
                Duration::from_secs(10),
                &thread_state,
            )
        });
        // 等待子进程真正启动（最多 2s）。
        let mut pid = None;
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(value) = text.trim().parse::<u32>()
            {
                pid = Some(value);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid = pid.expect("子进程应已启动并写入 pid");
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "取消前子进程应存活"
        );
        let cancel_at = Instant::now();
        state.request_cancel();
        let valid = handle.join().expect("验证线程应正常结束");
        assert!(!valid, "取消后验证应返回不可用");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(1),
            "取消后应在 1s 内返回（实际 {:?}）",
            cancel_at.elapsed()
        );
        // /proc/<pid> 消失（进程组被杀，含 shell exec 后的 sleep）。
        let mut gone = false;
        for _ in 0..100 {
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "取消后子进程 {pid} 应在 1s 内从 /proc 消失");
    }

    #[test]
    fn vmaf_filters_query_error_matches_3fui_messages() {
        let no_libvmaf = temp_script(
            "filters-missing",
            "#!/bin/sh\necho ' T. scale V->V x'\nexit 0\n",
        );
        let error = vmaf_filters_query_error(&no_libvmaf).expect("缺 libvmaf 应报错");
        assert_eq!(error, "当前 FFmpeg 不支持 libvmaf 滤镜");
        let has_libvmaf = temp_script(
            "filters-ok",
            "#!/bin/sh\necho ' T. libvmaf VV->V Calculate VMAF'\nexit 0\n",
        );
        assert!(vmaf_filters_query_error(&has_libvmaf).is_none());
        let failing = temp_script("filters-fail", "#!/bin/sh\nexit 3\n");
        let error = vmaf_filters_query_error(&failing).expect("非零退出应报错");
        assert!(error.contains("退出码 3"), "实际：{error}");
    }

    #[test]
    fn validate_vmaf_model_process_real_libvmaf_gated() {
        if std::env::var("FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG")
            .ok()
            .as_deref()
            != Some("1")
        {
            return;
        }
        let ffmpeg = std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("ffmpeg"));
        if std::process::Command::new(&ffmpeg)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| !status.success())
            .unwrap_or(true)
        {
            eprintln!("跳过：找不到真实 ffmpeg {ffmpeg:?}");
            return;
        }
        // 开启门控时环境应具备 libvmaf：真实执行必须成功且在 12s 内返回。
        let started = Instant::now();
        let valid = validate_vmaf_model_process(&ffmpeg, "vmaf_v0.6.1neg");
        assert!(
            valid,
            "FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG=1 时真实 ffmpeg 应能加载 vmaf_v0.6.1neg"
        );
        assert!(
            started.elapsed() < Duration::from_secs(12),
            "真实验证超过 12s：{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn quality_runner_uses_selected_vmaf_pool_like_3fui() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-pool-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *log_path=*)
      file="${arg#*log_path=}"
      file="${file%%:*}"
      printf '{"frames":[],"pooled_metrics":{"vmaf":{"mean":90.5,"harmonic_mean":85.25,"min":70.0}}}' > "$file"
      ;;
  esac
done
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Vmaf],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Min,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert_eq!(
            snapshot.files[0].cells[2].state,
            QualityCellState::Done,
            "VMAF 单元格应完成：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[2].summary,
            Some(70.0),
            "汇总值应取所选 Min pool：{snapshot:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_isolates_prefailed_vmaf_and_keeps_other_metrics() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-prefail-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      printf 'n:1 psnr_avg:40.000000\nn:2 psnr_avg:42.000000\n' > "$file"
      ;;
  esac
done
printf 'average:41.000000\n' >&2
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr, quality::QualityMetric::Vmaf],
            // fixture 没有 color_transfer → 非 HDR 源；HDR 模型应预失败 VMAF。
            model: Some(quality::VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h")),
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        assert_eq!(commands.len(), 2);
        assert_eq!(
            commands
                .iter()
                .find(|command| command.metric == quality::QualityMetric::Vmaf)
                .and_then(|command| command.prefailed.clone())
                .as_deref(),
            Some(quality::VMAF_NON_HDR_ERROR)
        );
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert!(!snapshot.cancelled, "预失败不是取消：{snapshot:?}");
        assert_eq!(
            snapshot.files[0].cells[0].state,
            QualityCellState::Done,
            "PSNR 应照常完成：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[2].state,
            QualityCellState::Failed,
            "VMAF 应只标记该项失败：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[2].error,
            quality::VMAF_NON_HDR_ERROR
        );
        assert!(
            snapshot
                .log
                .iter()
                .any(|line| line.contains("非HDR，HDR模型但是是非HDR源")),
            "日志应使用统一失败文案：{:?}",
            snapshot.log
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bitrate_runner_probes_streams_and_sets_result() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-bitrate-run-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_bitrate_media.json");
        let fake_ffmpeg = dir.join("ffmpeg");
        std::fs::write(&fake_ffmpeg, b"\x00vmaf_v0.6.1\x00").expect("写假 ffmpeg");
        let fake_ffprobe = dir.join("ffprobe");
        let script = format!(
            r#"#!/bin/sh
mode=media
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
  esac
done
if [ "$mode" = packets ]; then
  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\n'
  printf 'stream_index=1|pts_time=0.000000|dts_time=0.000000|duration_time=0.023000|size=278|flags=K__\n'
else
  cat "{}"
fi
"#,
            fixture.display()
        );
        std::fs::write(&fake_ffprobe, script).expect("写假 ffprobe");
        let mut permissions = std::fs::metadata(&fake_ffprobe)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffprobe, permissions).expect("设置权限");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.start_bitrate_run(
            vec![BitrateRequestFile {
                path: PathBuf::from("/videos/sample.mkv"),
                selection: String::new(),
            }],
            BitratePrecision::PerSecond,
            BitrateView::Both,
        )
        .expect("应启动比特率分析");
        let state = host.bitrate_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "分析应在超时前结束：{snapshot:?}");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(
            snapshot.files[0].status,
            BitrateFileStatus::Done,
            "{snapshot:?}"
        );
        assert_eq!(snapshot.files[0].selected, "v:0, a:0");
        assert!(snapshot.files[0].analysis.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_runner_reports_progress_and_completion() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-extract-run-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
# 输出路径是最后一个参数（命令以前置 -hide_banner 等选项开头，不能取 $1）；
# VMAF 扫描等查询调用以 -filters 结尾，没有输出文件，不能创建。
for arg in "$@"; do out="$arg"; done
case "$out" in
  -*) exit 0 ;;
esac
printf 'frame= 10 time=00:00:01.00 bitrate=1.0kbits/s\r' >&2
: > "$out"
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ffmpegfreeui_rs_core::tools::ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output.clone()),
        );
        host.start_extract(dir.join("source.mkv"), vec![command], 2.0)
            .expect("应启动抽流");
        let state = host.extract_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "抽流应在超时前结束：{snapshot:?}");
        assert!(snapshot.error.is_empty(), "不应有错误：{snapshot:?}");
        assert_eq!(snapshot.completed, 1);
        assert_eq!(snapshot.percent, 100.0);
        assert!(output.is_file(), "假 ffmpeg 应创建输出文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vmaf_models_are_scanned_from_ffmpeg_binary_in_background() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-toolhost-vmaf-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let ffmpeg = dir.join("ffmpeg");
        let ffprobe = dir.join("ffprobe");
        std::fs::write(
            &ffmpeg,
            b"\x00vmaf_v0.6.1\x00vmaf_v1.0.16_3d0h\x00hdr_vmaf_v1.1.8_3d0h\x00",
        )
        .expect("写假 ffmpeg");
        std::fs::write(&ffprobe, b"#!/bin/sh\n").expect("写假 ffprobe");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg,
            ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        // 后台线程扫描；轮询等待完成（最多约 2s）。
        let mut models = Vec::new();
        for _ in 0..100 {
            models = host.vmaf_model_names();
            if !models.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            models.iter().any(|model| model == "vmaf_v1.0.16_3d0h"),
            "应从 ffmpeg 二进制扫描到 V1 模型：{models:?}"
        );
        assert!(
            models.iter().any(|model| model == "hdr_vmaf_v1.1.8_3d0h"),
            "应扫描到 HDR 模型：{models:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // 媒体流选择器探测（假 ffprobe）
    // ------------------------------------------------------------------

    use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot;

    fn write_executable_script(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script).expect("写假 ffprobe");
        let mut permissions = std::fs::metadata(path).expect("元数据").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).expect("设置权限");
        // 并行测试中其他 `Command::spawn` 的 fork 可能继承本线程刚写入脚本的 fd，
        // 子进程 exec 前会让本测试的 exec 短暂遇到 ETXTBSY；等这些 fork 完成 exec。
        std::thread::sleep(Duration::from_millis(20));
    }

    fn wait_stream_snapshot(
        state: &StreamProbeState,
        mut done: impl FnMut(&StreamProbeSnapshot) -> bool,
    ) -> StreamProbeSnapshot {
        let mut snapshot = state.snapshot();
        for _ in 0..500 {
            snapshot = state.snapshot();
            if done(&snapshot) {
                return snapshot;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        snapshot
    }

    fn wait_proc_gone(pid: u32) {
        let path = PathBuf::from(format!("/proc/{pid}"));
        for _ in 0..250 {
            if !path.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("子进程 {pid} 在 SIGKILL 后仍存在：{}", path.display());
    }

    /// 等待假 ffprobe 写出 pid 文件并读取数字 pid。
    fn wait_pid_file(path: &Path) -> u32 {
        for _ in 0..250 {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("未等到 pid 文件：{}", path.display());
    }

    fn stream_probe_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-stream-probe-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn agent_limit_text_matches_3fui_suffix_and_length() {
        assert_eq!(limit_agent_text("abc", 300), "abc");
        let long = "中".repeat(301);
        let limited = limit_agent_text(&long, 300);
        assert_eq!(limited.chars().count(), 300);
        assert!(limited.ends_with("...[已截断]"));
        assert_eq!(limit_agent_text("abcdef", 3), "...");
        assert_eq!(limit_agent_text("abcdef", 0), "");
    }

    #[test]
    fn stream_probe_success_parses_stderr_then_stdout() {
        let dir = stream_probe_dir("success");
        let ffprobe = dir.join("ffprobe");
        write_executable_script(
            &ffprobe,
            r#"#!/bin/sh
printf 'Stream #0:0(eng): Video: h264 (High), yuv420p, 1280x720, 30 fps, 1500 kb/s\n' >&2
printf '    Metadata:\n      title           : 测试标题\n      encoder         : fake-encoder\n' >&1
exit 0
"#,
        );
        let state = StreamProbeState::new();
        state.begin();
        spawn_stream_probe_task(
            ffprobe,
            dir.join("media.mkv"),
            Arc::clone(&state),
            Duration::from_secs(5),
        )
        .expect("启动探测线程");
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            !matches!(
                snapshot,
                StreamProbeSnapshot::Idle | StreamProbeSnapshot::Loading
            )
        });
        let StreamProbeSnapshot::Ready(data) = snapshot else {
            panic!("应成功解析：{snapshot:?}");
        };
        assert_eq!(data.video.len(), 1);
        assert_eq!(data.video[0].codec, "h264 (High)");
        assert_eq!(data.video[0].title, "测试标题");
        assert_eq!(data.video[0].encoder_library, "fake-encoder");
        assert_eq!(data.video[0].resolution, "1280x720");
        assert_eq!(data.video[0].fps, "30fps");
        assert_eq!(data.video[0].bitrate, "1500kbps");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_probe_failure_and_empty_output_are_reported_like_3fui() {
        let dir = stream_probe_dir("failure");
        let ffprobe = dir.join("ffprobe");
        write_executable_script(&ffprobe, "#!/bin/sh\nprintf '权限不足\n' >&2\nexit 9\n");
        let state = StreamProbeState::new();
        state.begin();
        spawn_stream_probe_task(
            ffprobe.clone(),
            dir.join("media.mkv"),
            Arc::clone(&state),
            Duration::from_secs(5),
        )
        .expect("启动探测线程");
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::Error(_))
        });
        assert_eq!(
            snapshot,
            StreamProbeSnapshot::Error("读取媒体流失败：权限不足".to_owned())
        );

        write_executable_script(&ffprobe, "#!/bin/sh\nexit 0\n");
        let state = StreamProbeState::new();
        state.begin();
        spawn_stream_probe_task(
            ffprobe,
            dir.join("media.mkv"),
            Arc::clone(&state),
            Duration::from_secs(5),
        )
        .expect("启动探测线程");
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::EmptyOutput)
        });
        assert_eq!(snapshot, StreamProbeSnapshot::EmptyOutput);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_probe_timeout_kills_process_group() {
        let dir = stream_probe_dir("timeout");
        let ffprobe = dir.join("ffprobe");
        let media = dir.join("media.mkv");
        write_executable_script(
            &ffprobe,
            r#"#!/bin/sh
echo $$ > "$2.pid"
sleep 60 &
echo $! > "$2.child.pid"
printf 'Stream #0:0: Video: h264, yuv420p, 1280x720, 30 fps\n' >&2
sleep 60
"#,
        );
        let state = StreamProbeState::new();
        state.begin();
        spawn_stream_probe_task(
            ffprobe,
            media.clone(),
            Arc::clone(&state),
            Duration::from_millis(250),
        )
        .expect("启动探测线程");
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::Error(_))
        });
        assert_eq!(
            snapshot,
            StreamProbeSnapshot::Error("读取媒体流超时".to_owned())
        );
        let pid = wait_pid_file(&media.with_extension("mkv.pid"));
        let child_pid = wait_pid_file(&media.with_extension("mkv.child.pid"));
        // 进程组内 leader（假 ffprobe shell）与 `sleep 60 &` 子进程都必须消失，证明无孤儿。
        wait_proc_gone(pid);
        wait_proc_gone(child_pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_probe_cancel_kills_process_group_and_host_drop_cancels() {
        let dir = stream_probe_dir("cancel");
        let ffprobe = dir.join("ffprobe");
        let media = dir.join("media.mkv");
        write_executable_script(
            &ffprobe,
            r#"#!/bin/sh
echo $$ > "$2.pid"
sleep 60 &
echo $! > "$2.child.pid"
sleep 60
"#,
        );
        let state = StreamProbeState::new();
        state.begin();
        spawn_stream_probe_task(
            ffprobe.clone(),
            media.clone(),
            Arc::clone(&state),
            Duration::from_secs(30),
        )
        .expect("启动探测线程");
        let pid_path = media.with_extension("mkv.pid");
        let child_pid_path = media.with_extension("mkv.child.pid");
        let pid = wait_pid_file(&pid_path);
        let child_pid = wait_pid_file(&child_pid_path);
        state.request_cancel();
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::Cancelled)
        });
        assert_eq!(snapshot, StreamProbeSnapshot::Cancelled);
        wait_proc_gone(pid);
        wait_proc_gone(child_pid);

        // 宿主 Drop（应用退出）也必须取消并杀掉进程组。
        let fake_ffmpeg = dir.join("ffmpeg");
        write_executable_script(&fake_ffmpeg, "#!/bin/sh\nexit 1\n");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: ffprobe.clone(),
            ffplay: None,
        };
        let host = host_with_paths(paths);
        let _ = std::fs::remove_file(&pid_path);
        let _ = std::fs::remove_file(&child_pid_path);
        let drop_state = host
            .start_stream_probe(FfmpegFeature::PrimaryEncode, media.clone())
            .expect("启动探测");
        let drop_pid = wait_pid_file(&pid_path);
        let drop_child_pid = wait_pid_file(&child_pid_path);
        drop(host);
        let snapshot = wait_stream_snapshot(&drop_state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::Cancelled)
        });
        assert_eq!(snapshot, StreamProbeSnapshot::Cancelled);
        wait_proc_gone(drop_pid);
        wait_proc_gone(drop_child_pid);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod live_quality_tests {
    use super::*;
    use ffmpegfreeui_rs_core::tools::quality::QualityMetric;
    use ffmpegfreeui_rs_ui::pages::tools::quality::{QualityCellState, QualityRunState};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static LIVE_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn live_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-live-{tag}-{}-{}",
            std::process::id(),
            LIVE_TEST_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建实时读取测试目录");
        dir
    }

    #[test]
    fn live_metric_reader_appends_complete_stats_lines_and_waits_for_partial_line() {
        let dir = live_test_dir("stats");
        let stats_path = dir.join("psnr.log");
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &[QualityMetric::Psnr],
            "AUTO",
        );
        state.begin_file("dist.mkv");
        state.begin_metric("dist.mkv", QualityMetric::Psnr);
        let mut command = QualityCommand::prefailed(QualityMetric::Psnr, "dist.mkv", "fixture");
        command.stats_path = Some(stats_path.clone());
        command.vmaf_log_path = None;
        let mut reader = LiveMetricReader::new(&command);

        std::fs::write(&stats_path, "n:1 psnr_avg:40.0\nn:2 psnr_avg:41.").expect("写半行 stats");
        reader.poll(&state, "dist.mkv");
        let snapshot = state.snapshot();
        let cell = &snapshot.files[0].cells[0];
        assert!(snapshot.running);
        assert_eq!(cell.state, QualityCellState::Running);
        assert_eq!(cell.summary, None);
        assert_eq!(cell.frames, vec![(0, 40.0)], "未换行的半行应先忽略");
        assert_eq!(cell.processed_frames, 1);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&stats_path)
            .expect("打开追加 stats");
        file.write_all(b"25\nn:3 psnr_avg:42.0\n")
            .expect("补齐 stats 行");
        drop(file);
        reader.poll(&state, "dist.mkv");
        let snapshot = state.snapshot();
        let cell = &snapshot.files[0].cells[0];
        assert!(snapshot.running);
        assert_eq!(cell.state, QualityCellState::Running);
        assert_eq!(cell.summary, None);
        assert_eq!(cell.frames, vec![(0, 40.0), (1, 41.25), (2, 42.0)]);
        assert_eq!(cell.processed_frames, 3);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&stats_path)
            .expect("再次打开追加 stats");
        file.write_all(b"n:4 psnr_avg:inf\n").expect("追加非有限帧");
        drop(file);
        reader.poll(&state, "dist.mkv");
        let snapshot = state.snapshot();
        assert_eq!(snapshot.files[0].cells[0].frames.len(), 3);
        assert!(snapshot.running);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_metric_reader_tolerates_incremental_vmaf_json_prefix() {
        let dir = live_test_dir("vmaf");
        let json_path = dir.join("vmaf.json");
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &[QualityMetric::Vmaf],
            "AUTO",
        );
        state.begin_file("dist.mkv");
        state.begin_metric("dist.mkv", QualityMetric::Vmaf);
        let mut command = QualityCommand::prefailed(QualityMetric::Vmaf, "dist.mkv", "fixture");
        command.stats_path = None;
        command.vmaf_log_path = Some(json_path.clone());
        let mut reader = LiveMetricReader::new(&command);

        let prefix = concat!(
            r#"{"version":"3.0.0","frames":["#,
            r#"{"frameNum":0,"metrics":{"vmaf":93.5}}"#,
            r#",{"frameNum":2,"metrics":{"vmaf":88.25}}"#,
            r#",{"frameNum":4,"metrics":{"vmaf":"#,
        );
        std::fs::write(&json_path, prefix).expect("写半段 VMAF JSON");
        reader.poll(&state, "dist.mkv");
        let snapshot = state.snapshot();
        let cell = &snapshot.files[0].cells[2];
        assert!(snapshot.running);
        assert_eq!(cell.state, QualityCellState::Running);
        assert_eq!(cell.summary, None);
        assert_eq!(cell.frames, vec![(0, 93.5), (2, 88.25)]);

        let tail = concat!(
            r#"87.0}},{"frameNum":6,"metrics":{"vmaf":91.0}}"#,
            r#"],"pooled_metrics":{"vmaf":{"mean":90.0}}}"#,
        );
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&json_path)
            .expect("打开追加 VMAF JSON");
        file.write_all(tail.as_bytes()).expect("补齐 VMAF JSON");
        drop(file);
        reader.poll(&state, "dist.mkv");
        let snapshot = state.snapshot();
        let cell = &snapshot.files[0].cells[2];
        assert!(snapshot.running);
        assert_eq!(cell.state, QualityCellState::Running);
        assert_eq!(cell.summary, None, "运行中解析 JSON 也不提前产生汇总");
        assert_eq!(
            cell.frames,
            vec![(0, 93.5), (2, 88.25), (4, 87.0), (6, 91.0)]
        );
        assert_eq!(cell.processed_frames, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefailed_vmaf_preserve_existing_clears_old_attempt_frames_and_keeps_done_results() {
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &[QualityMetric::Psnr, QualityMetric::Vmaf],
            "AUTO",
        );
        state.begin_file("dist.mkv");
        state.begin_metric("dist.mkv", QualityMetric::Psnr);
        state.finish_metric(
            "dist.mkv",
            QualityMetric::Psnr,
            &ffmpegfreeui_rs_core::tools::quality::QualityResult {
                summary: Some(42.0),
                frames: vec![(0, 42.0), (1, 43.0)],
                model_note: None,
            },
        );
        state.begin_metric("dist.mkv", QualityMetric::Vmaf);
        state.replace_live_frames("dist.mkv", QualityMetric::Vmaf, &[(0, 12.5), (1, 13.5)]);
        state.fail_metric("dist.mkv", QualityMetric::Vmaf, "旧尝试失败");
        state.finish(false, None);
        assert_eq!(state.snapshot().files[0].cells[2].frames.len(), 2);

        let commands = vec![QualityCommand::prefailed(
            QualityMetric::Vmaf,
            "dist.mkv",
            "VMAF 预失败原因",
        )];
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: PathBuf::from("/nonexistent/ffmpeg"),
            ffprobe: PathBuf::from("/nonexistent/ffprobe"),
            ffplay: None,
        };
        let bus = AppBus::new();
        run_quality_commands(
            &paths,
            &state,
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &[30.0],
            0.0,
            &[QualityMetric::Psnr, QualityMetric::Vmaf],
            quality::VmafPool::Mean,
            "AUTO",
            &commands,
            true,
            &bus,
        );
        let snapshot = state.snapshot();
        assert!(snapshot.finished && !snapshot.running, "{snapshot:?}");
        let psnr = &snapshot.files[0].cells[0];
        assert_eq!(psnr.state, QualityCellState::Done);
        assert_eq!(psnr.summary, Some(42.0));
        assert_eq!(psnr.frames, vec![(0, 42.0), (1, 43.0)]);
        let vmaf = &snapshot.files[0].cells[2];
        assert_eq!(vmaf.state, QualityCellState::Failed);
        assert_eq!(vmaf.summary, None);
        assert!(
            vmaf.frames.is_empty(),
            "预失败路径不得绕过清理而残留旧 VMAF 帧：{vmaf:?}"
        );
        assert_eq!(vmaf.processed_frames, 0);
        assert_eq!(vmaf.error, "VMAF 预失败原因");
    }

    #[cfg(windows)]
    #[test]
    fn windows_fake_ffmpeg_publishes_live_psnr_before_finish() {
        use ffmpegfreeui_rs_core::tools::quality::QualityCandidate;

        let dir = live_test_dir("win-runner");
        let fake_ffmpeg = dir.join("ffmpeg.cmd");
        let fake_ffprobe = dir.join("ffprobe.cmd");
        std::fs::write(&fake_ffprobe, "@exit /b 1\r\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let stats_path = commands[0]
            .stats_path
            .as_ref()
            .expect("PSNR 命令应有 stats_path")
            .to_string_lossy()
            .replace('%', "%%");
        let script = format!(
            concat!(
                "@echo off\r\n",
                "echo(%* | findstr /C:\"stats_file=\" >nul\r\n",
                "if errorlevel 1 exit /b 0\r\n",
                "(\r\n",
                "echo n:1 psnr_avg:40.000000\r\n",
                "echo n:2 psnr_avg:42.000000\r\n",
                ") > \"{stats}\"\r\n",
                "ping -n 2 127.0.0.1 >nul\r\n",
                ">> \"{stats}\" echo n:3 psnr_avg:44.000000\r\n",
                "echo average:42.500000 1>&2\r\n",
                "exit /b 0\r\n",
            ),
            stats = stats_path
        );
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg.cmd");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = AppToolsHost::new(
            FeatureProgramsTable::all_same(paths.ffmpeg, paths.ffprobe),
            AppBus::new(),
            None,
        );
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        let mut live_before_finish = None;
        for _ in 0..500 {
            snapshot = state.snapshot();
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.first())
                && snapshot.running
                && !snapshot.finished
                && cell.state == QualityCellState::Running
                && cell.frames.len() >= 2
                && cell.summary.is_none()
            {
                live_before_finish = Some(cell.frames.clone());
            }
            if snapshot.finished {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            live_before_finish,
            Some(vec![(0, 40.0), (1, 42.0)]),
            "Windows 假 ffmpeg 进程结束前应已发布前两帧：{snapshot:?}"
        );
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("完成后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Done);
        assert_eq!(cell.summary, Some(42.5), "最终仍以完整解析为准");
        assert_eq!(cell.frames, vec![(0, 40.0), (1, 42.0), (2, 44.0)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
