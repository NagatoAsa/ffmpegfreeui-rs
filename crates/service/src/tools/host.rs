//! 工具宿主核心服务（`ToolService`）：探测/能力代理、六工具规划/入队、后台运行与取消、
//! VMAF 模型检查、媒体流选择器探测。
//!
//! 依赖方向：只依赖 `core`/`platform` 与 service 自身模块（`api`/`ffmpeg`/`events`/`queue`），
//! 不依赖 `ui`。能力、VMAF 模型/HDR/CUDA 探测与缓存全部委托共享 [`FfmpegService`]。

use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::probe::streams::{StreamParseError, parse_ffprobe_stream_output};
use ffmpegfreeui_rs_core::queue::QueueCommand;
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::bitrate::{BitratePrecision, BitrateView};
use ffmpegfreeui_rs_core::tools::concat::validate_concat_request;
use ffmpegfreeui_rs_core::tools::mux::validate_mux_inputs;
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCommand, QualityJob, QualityMetric, QualityResult,
};
use ffmpegfreeui_rs_core::tools::whisper::validate_whisper_options;
use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths};
use ffmpegfreeui_rs_platform::resources::{QualityResourceFactory, SystemQualityResources};

use crate::api::error::ApiError;
use crate::api::tools::{
    BitrateRequest, ExtractRequest, QualityMetricDto, QualityRequest, ToolBitratePointsPageDto,
    ToolKind, ToolPlanDto, ToolRequestDto, ToolRunDto, ToolRunId, ToolRunResponse,
};
use crate::events::{NoticeLevel, ServiceEvent, ServiceEventBus};
use crate::ffmpeg::FfmpegService;
use crate::quality_page::QualityPageStore;
use crate::queue::wiring::QueueWiring;

use super::ToolExtraFile;
use super::bitrate::{self, BitrateInput, run_bitrate_analysis};
use super::extract::run_extract_commands;
use super::plan::{
    PlanContext, PlannedTool, check_tool_match, mux_inputs_from_request, plan_dto,
    plan_tool as plan_tool_pure, trim_invalid_argument,
};
use super::quality::{
    QUALITY_BUDGET_REFRESH, QUALITY_RESOURCE_POLL, QualityEngineRuntime, run_quality_commands,
    run_quality_engine, run_vmaf_model_check,
};
use super::runs::{
    BitrateSink, ExtractSink, ProcessSpec, ProcessStdio, QualityBegin, QualitySink, RunRegistry,
    StreamProbeSink, StreamProbeState, ToolProcess, VmafCheckSink, VmafCheckState,
    bitrate_points_page as query_bitrate_points_page, cancel_active_run, cancel_run, fail_run,
    run_status, start_run,
};

/// 3FUI `Form_v6_媒体流选择器` 读取超时（`CancellationTokenSource(30s)`）。
pub const STREAM_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// 3FUI `读取探测输出Async` 单路输出最多保留 1 MiB（超出继续排空管道但不保留）。
const STREAM_PROBE_OUTPUT_LIMIT: usize = 1024 * 1024;

/// 关闭/销毁时等待 VMAF 模型检查后台线程退出的上限。
///
/// 正常取消后校验子进程与线程约 20ms 内结束；上限只用于扫描/子进程异常时避免无限阻塞关闭。
const VMAF_CHECK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// 一次「加入编码队列」请求（service 类型；app 由 UI `ToolRunRequest` 映射而来）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolQueueRequest {
    /// 队列任务使用的 FFmpeg 功能（合并=Concat、混流=Mux、Whisper=Primary）。
    pub feature: FfmpegFeature,
    /// 队列任务名（3FUI 如 `混流任务 HHmmss`）。
    pub task_name: String,
    /// 队列任务输入文件（混流/合并为第一个输入，Whisper 为输入媒体）。
    pub input: Option<PathBuf>,
    /// 待执行命令（3FUI 每个工具入队一条）。
    pub commands: Vec<ToolCommand>,
    /// 入队前需要写入的辅助文件（concat 清单）。
    pub extra_files: Vec<ToolExtraFile>,
    /// 是否允许参与自动调度（3FUI：混流/合并 False，Whisper 默认 True；
    /// 引擎仍会再与全局自动开始设置取与）。
    pub allow_auto_start: bool,
    /// 完成后是否触发自动调度（`None` = 与 `allow_auto_start` 相同，旧 `AddCommandLine` 语义）。
    pub schedule_after_completion: Option<bool>,
}

impl Default for ToolQueueRequest {
    fn default() -> Self {
        Self {
            feature: FfmpegFeature::PrimaryEncode,
            task_name: String::new(),
            input: None,
            commands: Vec::new(),
            extra_files: Vec::new(),
            allow_auto_start: false,
            schedule_after_completion: None,
        }
    }
}

/// 当前「检查其他 VMAF 模型」活动运行。
struct ActiveVmafCheck {
    cancel: Arc<AtomicBool>,
    sink: Arc<dyn VmafCheckSink>,
    state: Option<Arc<VmafCheckState>>,
    /// 当前校验子进程 PID（无校验子进程时为 0）；关闭时用于同步终止进程组。
    child_pid: Arc<AtomicU32>,
    /// 后台检查线程句柄；`shutdown`/销毁时取出并有界等待。
    handle: Option<std::thread::JoinHandle<()>>,
}

/// 当前媒体流选择器探测句柄（取消/宿主销毁时同步杀进程组）。
struct StreamProbeHandle {
    cancel: Arc<AtomicBool>,
    child_pid: Arc<AtomicU32>,
    sink: Arc<dyn StreamProbeSink>,
}

/// 非纯准备结果（探测/校验后的请求 + 注入上下文 + 校验错误）。
struct PreparedPlan {
    request: ToolRequestDto,
    context: PlanContext,
    errors: Vec<String>,
}

/// 质量评测每轮唯一统计目录（`<data>/tmp/tools/quality/run-<millis>-<seq>`；仅准备阶段创建路径）。
fn unique_quality_stats_dir(tmp_dir: &Path) -> PathBuf {
    static QUALITY_RUN_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let seq = QUALITY_RUN_SEQ.fetch_add(1, Ordering::SeqCst);
    tmp_dir.join("quality").join(format!("run-{millis}-{seq}"))
}

/// 集成工具宿主核心（service 实现；桌面/Web 共用）。
pub struct ToolService {
    /// 队列接线（引擎未启动时为 `None`，入队以通知降级并返回错误）。
    queue: Option<QueueWiring>,
    /// 共享 FFmpeg 版本/功能/能力/VMAF 服务（唯一 owner；app/Web 与 ToolService 共用同一实例）。
    ffmpeg: Arc<Mutex<FfmpegService>>,
    /// 事件总线（运行通知走 `ServiceEvent::Notice`；桌面经 app 适配线程进入 UI sink）。
    events: Arc<ServiceEventBus>,
    /// 工具运行时临时目录根（`<data>/tmp/tools`；concat 清单/质量 stats 等）。
    tmp_dir: PathBuf,
    /// 后台运行注册表（`run_status`/`cancel_run`）。
    runs: Arc<Mutex<RunRegistry>>,
    /// 「检查其他 VMAF 模型」活动运行。
    vmaf_check: Arc<Mutex<Option<ActiveVmafCheck>>>,
    /// 媒体流选择器探测活动运行。
    stream_probe: Arc<Mutex<Option<Arc<StreamProbeHandle>>>>,
    /// 后台任务日志（保留最近若干行，便于自检/排查）。
    background_log: Arc<Mutex<VecDeque<String>>>,
    /// 入队 + 等待任务 id 的互斥锁（保证并发工具入队时任务匹配不交叉）。
    submit_lock: Mutex<()>,
    /// 子进程启动/控制注入端口（生产 `ToolProcess::platform()`；测试注入 fake/脚本）。
    process: ToolProcess,
    /// 质量引擎资源探针工厂（默认系统探针；测试注入假探针）。
    quality_resources: Arc<dyn QualityResourceFactory>,
    /// 质量引擎预算重算间隔（测试可缩短）。
    quality_budget_refresh: Duration,
    /// 质量引擎运行中资源采样间隔（测试可缩短）。
    quality_resource_poll: Duration,
    /// 质量评测页持久化存储（Web 装配注入；桌面不注入，UI sink 路径不变）。
    quality_page: OnceLock<Arc<QualityPageStore>>,
    /// 工具启动互斥锁：把 `active_running` 检查与 `start_run` 注册合并为原子操作
    /// （避免并发 start 的 check-then-act 竞态；覆盖 extract/bitrate/quality）。
    run_start_lock: Mutex<()>,
}

impl ToolService {
    /// 构造服务并启动后台 VMAF 模型扫描（Quality 功能路径）。
    ///
    /// `ffmpeg` 由 app/Web 与其它调用方共享（同一实例；能力/VMAF 不另建缓存）；
    /// `tmp_dir` 为 `<data>/tmp/tools`；`queue` 为 `None` 时入队返回错误并通知；
    /// `process` 为子进程启动/控制端口（生产 `ToolProcess::platform()`；测试注入 fake/脚本）。
    #[must_use]
    pub fn new(
        queue: Option<QueueWiring>,
        ffmpeg: Arc<Mutex<FfmpegService>>,
        programs: FeatureProgramsTable,
        events: Arc<ServiceEventBus>,
        tmp_dir: PathBuf,
        process: ToolProcess,
    ) -> Arc<Self> {
        Self::new_with_quality_runtime(
            queue,
            ffmpeg,
            programs,
            events,
            tmp_dir,
            process,
            Arc::new(SystemQualityResources),
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        )
    }

    /// 内部构造：注入质量资源工厂与预算/资源采样间隔（不改变 app/Web 公共构造）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_quality_runtime(
        queue: Option<QueueWiring>,
        ffmpeg: Arc<Mutex<FfmpegService>>,
        programs: FeatureProgramsTable,
        events: Arc<ServiceEventBus>,
        tmp_dir: PathBuf,
        process: ToolProcess,
        quality_resources: Arc<dyn QualityResourceFactory>,
        quality_budget_refresh: Duration,
        quality_resource_poll: Duration,
    ) -> Arc<Self> {
        // 功能路径表由调用方下发（与 FfmpegService 共享同一实例；不另建缓存）。
        {
            let mut guard = ffmpeg
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.apply_feature_programs(programs);
        }
        let service = Arc::new(Self {
            queue,
            ffmpeg,
            events,
            tmp_dir,
            runs: Arc::new(Mutex::new(RunRegistry::default())),
            vmaf_check: Arc::new(Mutex::new(None)),
            stream_probe: Arc::new(Mutex::new(None)),
            background_log: Arc::new(Mutex::new(VecDeque::new())),
            submit_lock: Mutex::new(()),
            process,
            quality_resources,
            quality_budget_refresh,
            quality_resource_poll,
            quality_page: OnceLock::new(),
            run_start_lock: Mutex::new(()),
        });
        // VMAF 模型名需要扫描 ffmpeg 二进制/运行库（可能数百 MB），放到后台线程；
        // 扫描完成前 `vmaf_model_names()` 返回空，UI 会在后续帧自动刷新模型列表。
        service.spawn_vmaf_scan();
        service
    }

    fn lock_ffmpeg(&self) -> std::sync::MutexGuard<'_, FfmpegService> {
        self.ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn feature_paths(&self, feature: FfmpegFeature) -> FfmpegPaths {
        self.lock_ffmpeg().resolve(feature)
    }

    fn notify(&self, level: NoticeLevel, text: impl Into<String>) {
        self.events.publish(ServiceEvent::Notice {
            level,
            text: text.into(),
            key: None,
        });
    }

    /// 启动一次后台 VMAF 模型扫描（Quality 功能；旧扫描结果按代次/路径丢弃）。
    fn spawn_vmaf_scan(&self) {
        let job = {
            let mut guard = self.lock_ffmpeg();
            guard.begin_vmaf_scan(FfmpegFeature::Quality)
        };
        let Some(job) = job else {
            return;
        };
        let ffmpeg = Arc::clone(&self.ffmpeg);
        let process = self.process.clone();
        let job_for_thread = job.clone();
        let spawned = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-vmaf-model-scan".to_owned())
            .spawn(move || {
                let (models, error) =
                    crate::ffmpeg::scan_vmaf_models(&process, &job_for_thread.ffmpeg);
                if let Ok(mut guard) = ffmpeg.lock() {
                    guard.complete_vmaf_scan(FfmpegFeature::Quality, job_for_thread, models, error);
                }
            });
        if let Err(error) = spawned
            && let Ok(mut guard) = self.ffmpeg.lock()
        {
            guard.fail_vmaf_scan(
                FfmpegFeature::Quality,
                job,
                format!("无法启动 VMAF 模型扫描线程：{error}"),
            );
        }
    }

    /// 下发 8 功能当前解析路径表（UI `apply_feature_paths`）：更新共享 FfmpegService；
    /// Quality 路径变化时取消模型检查并重启 VMAF 扫描（Primary 等路径由缓存键自动失效）。
    pub fn apply_feature_paths(&self, table: FeatureProgramsTable) {
        let old_quality = {
            let mut guard = self.lock_ffmpeg();
            let old = guard.resolve(FfmpegFeature::Quality).ffmpeg;
            guard.apply_feature_programs(table);
            old
        };
        let new_quality = self.lock_ffmpeg().resolve(FfmpegFeature::Quality).ffmpeg;
        if old_quality != new_quality {
            self.cancel_vmaf_model_check();
            self.spawn_vmaf_scan();
        }
    }

    /// 显示用 ffmpeg 路径（按功能）。
    #[must_use]
    pub fn ffmpeg_display(&self, feature: FfmpegFeature) -> String {
        self.feature_paths(feature).ffmpeg_display()
    }

    /// 显示用 ffprobe 路径（按功能）。
    #[must_use]
    pub fn ffprobe_display(&self, feature: FfmpegFeature) -> String {
        self.feature_paths(feature).ffprobe_display()
    }

    /// 本机 ffmpeg 能力（Primary；未探测/失败时 `None`）。委托 `FfmpegService` 缓存。
    #[must_use]
    pub fn capabilities(&self) -> Option<FfmpegCapabilities> {
        self.lock_ffmpeg()
            .raw_capabilities(FfmpegFeature::PrimaryEncode)
            .ok()
    }

    /// `ffmpeg -h filter=libvmaf` 输出（VMAF 默认模型探测用；不可用时 `None`）。
    #[must_use]
    pub fn vmaf_filter_help(&self) -> Option<String> {
        self.lock_ffmpeg().vmaf_filter_help(FfmpegFeature::Quality)
    }

    /// 从 ffmpeg 二进制/运行库扫描到的内置 VMAF 模型名（缓存；后台扫描）。
    #[must_use]
    pub fn vmaf_model_names(&self) -> Vec<String> {
        self.lock_ffmpeg()
            .vmaf_models_cached(FfmpegFeature::Quality)
    }

    /// libvmaf 是否支持 HDR 模型（zimg）。
    #[must_use]
    pub fn vmaf_hdr_available(&self) -> bool {
        self.lock_ffmpeg()
            .vmaf_hdr_available(FfmpegFeature::Quality)
    }

    /// 本机是否支持 `libvmaf_cuda`。
    #[must_use]
    pub fn vmaf_cuda_available(&self) -> bool {
        self.lock_ffmpeg()
            .vmaf_cuda_available(FfmpegFeature::Quality)
    }

    /// 重新扫描 VMAF 模型列表（后台）。
    pub fn refresh_vmaf_models(&self) {
        self.spawn_vmaf_scan();
    }

    /// 用对应功能的 ffprobe 探测媒体信息（同步）。
    pub fn probe_media(&self, feature: FfmpegFeature, path: &Path) -> Result<MediaInfo, String> {
        let paths = self.feature_paths(feature);
        super::probe_media_with(&self.process, &paths, path)
    }

    /// 用对应功能的 ffprobe 探测原始媒体信息输出（同步；additive raw）。
    pub fn probe_media_raw(
        &self,
        feature: FfmpegFeature,
        path: &Path,
    ) -> Result<super::ProbeRawOutput, String> {
        let paths = self.feature_paths(feature);
        super::probe_raw_with(&self.process, &paths, path)
    }

    /// 纯规划上下文（只含配置路径；不读取缓存/探测结果/文件）。
    fn pure_plan_context(&self) -> PlanContext {
        PlanContext {
            tmp_dir: self.tmp_dir.clone(),
            ..PlanContext::default()
        }
    }

    /// 规划六工具请求（**纯函数**：只依赖请求与 `tmp_dir` 配置路径；不读盘、不探测媒体/
    /// 可执行文件、不启动进程、不写文件、不入队）。
    ///
    /// 需要探测/校验的调用方（HTTP `/tools/{tool}/plan`、`run`）使用
    /// [`Self::plan_prepared`]：先注入媒体/滤镜/VMAF 等数据并做路径校验，再调用同一纯规划。
    pub fn plan(&self, tool: ToolKind, request: ToolRequestDto) -> Result<ToolPlanDto, String> {
        let planned = self.plan_tool(tool, request)?;
        Ok(plan_dto(&planned))
    }

    /// 内部纯规划结果（含 core 命令/辅助文件/运行参数）。
    pub fn plan_tool(
        &self,
        tool: ToolKind,
        request: ToolRequestDto,
    ) -> Result<PlannedTool, String> {
        check_tool_match(tool, &request)?;
        let context = self.pure_plan_context();
        plan_tool_pure(&context, tool, &request)
    }

    /// 规划并注入已探测数据/路径校验（非纯：`run` 与 Web plan 入口使用）。
    pub fn plan_prepared(
        &self,
        tool: ToolKind,
        request: ToolRequestDto,
    ) -> Result<ToolPlanDto, String> {
        let planned = self.plan_tool_prepared(tool, request)?;
        Ok(plan_dto(&planned))
    }

    /// 同 [`Self::plan_prepared`]，返回内部规划结果（core 命令/运行参数）。
    pub fn plan_tool_prepared(
        &self,
        tool: ToolKind,
        request: ToolRequestDto,
    ) -> Result<PlannedTool, String> {
        check_tool_match(tool, &request)?;
        let prepared = self.prepare_plan(tool, request);
        let mut planned = plan_tool_pure(&prepared.context, tool, &prepared.request)?;
        for error in prepared.errors {
            if !planned.errors.contains(&error) {
                planned.errors.push(error);
            }
        }
        if !planned.errors.is_empty() {
            planned.commands.clear();
            planned.extra_files.clear();
        }
        Ok(planned)
    }

    /// 运行/探测准备（非纯）：注入媒体信息、ffmpeg 滤镜、VMAF 模型数据、统计目录，并校验
    /// 文件存在性/输出目录（纯 [`Self::plan`] 不读盘/不探测，故探测移到这里）。
    fn prepare_plan(&self, tool: ToolKind, request: ToolRequestDto) -> PreparedPlan {
        let mut context = PlanContext {
            tmp_dir: self.tmp_dir.clone(),
            ..PlanContext::default()
        };
        let mut errors: Vec<String> = Vec::new();
        let mut request = request;
        match (tool, &mut request) {
            (ToolKind::Concat, ToolRequestDto::Concat(req)) => {
                let files: Vec<PathBuf> = req
                    .files
                    .iter()
                    .map(|path| path.trim())
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from)
                    .collect();
                let output = PathBuf::from(req.output.trim());
                if let Err(error) = validate_concat_request(&files, &output) {
                    errors.push(trim_invalid_argument(&error.to_string()));
                }
            }
            (ToolKind::Mux, ToolRequestDto::Mux(req)) => {
                if let Ok(inputs) = mux_inputs_from_request(req) {
                    let output = PathBuf::from(req.output.trim());
                    let validation =
                        validate_mux_inputs(&inputs, &output, req.chapters_from, req.metadata_from);
                    errors.extend(validation.errors);
                }
            }
            (ToolKind::Extract, ToolRequestDto::Extract(req)) => {
                let source = PathBuf::from(req.source.trim());
                if !source.as_os_str().is_empty() {
                    if !source.is_file() {
                        errors.push("请先打开存在的媒体文件".to_owned());
                    } else {
                        let output_dir =
                            super::extract::resolved_output_dir(&req.output_dir, &source);
                        if output_dir.as_os_str().is_empty() || !output_dir.is_dir() {
                            errors.push("输出目录不存在".to_owned());
                        }
                        if !req.targets.is_empty() {
                            // 旧工具页多选语义：已存在输出/批内重复追加 `_1`…（不覆盖已有文件）；
                            // 纯规划不读盘，故由 prepare 计算后注入。
                            context.extract_outputs =
                                Some(super::extract::prepare_output_paths(req));
                        }
                    }
                }
            }
            (ToolKind::Quality, ToolRequestDto::Quality(req)) => {
                if !req.reference.trim().is_empty()
                    && !req.candidates.is_empty()
                    && !req.metrics.is_empty()
                {
                    self.prepare_quality(req, &mut context, &mut errors);
                }
            }
            (ToolKind::Whisper, ToolRequestDto::Whisper(req)) => {
                let options = super::whisper::options_from_request(req);
                if let Err(error) = validate_whisper_options(&options) {
                    errors.push(trim_invalid_argument(&error.to_string()));
                }
                let filters = {
                    let mut guard = self.lock_ffmpeg();
                    guard
                        .raw_capabilities(FfmpegFeature::PrimaryEncode)
                        .map(|capabilities| capabilities.filters)
                };
                match filters {
                    Ok(filters) => context.filters = Some(filters),
                    Err(error) => errors.push(format!(
                        "尚未完成 ffmpeg 能力探测，无法校验 whisper 滤镜：{error}"
                    )),
                }
            }
            (ToolKind::Bitrate, ToolRequestDto::Bitrate(_)) => {}
            _ => {}
        }
        PreparedPlan {
            request,
            context,
            errors,
        }
    }

    /// 质量评测的非纯准备：探测缺失媒体、注入 VMAF 模型/CUDA、校验本地模型文件、
    /// 分配唯一统计目录（纯规划在 [`plan_quality`](super::quality::plan_quality) 中完成）。
    fn prepare_quality(
        &self,
        req: &mut QualityRequest,
        context: &mut PlanContext,
        errors: &mut Vec<String>,
    ) {
        let reference_path = PathBuf::from(req.reference.trim());
        if !reference_path.is_file() {
            errors.push("原视频文件不存在".to_owned());
        } else if req.reference_media.is_none() {
            match self.probe_media(FfmpegFeature::Quality, &reference_path) {
                Ok(media) => req.reference_media = Some(media),
                Err(error) => errors.push(format!("读取原视频媒体信息失败：{error}")),
            }
        }
        for candidate in &mut req.candidates {
            let path = PathBuf::from(candidate.path.trim());
            if candidate.media.is_none() {
                match self.probe_media(FfmpegFeature::Quality, &path) {
                    Ok(media) => candidate.media = Some(media),
                    Err(error) => errors.push(format!(
                        "读取对比文件媒体信息失败（{}）：{error}",
                        candidate.path
                    )),
                }
            } else if !path.is_file() {
                errors.push(format!(
                    "读取对比文件媒体信息失败（{}）：文件不存在",
                    candidate.path
                ));
            }
        }
        context.quality_stats_dir = Some(unique_quality_stats_dir(&self.tmp_dir));
        if !req.metrics.contains(&QualityMetricDto::Vmaf) {
            return;
        }
        match req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
        {
            None => {
                if req.reference_media.is_some() {
                    let (models, cuda) = {
                        let mut guard = self.lock_ffmpeg();
                        let models =
                            guard.ensure_vmaf_models(FfmpegFeature::Quality, &self.process);
                        let cuda = guard.vmaf_cuda_available(FfmpegFeature::Quality);
                        (models, cuda)
                    };
                    context.vmaf_models = Some(models);
                    context.vmaf_cuda = Some(cuda);
                }
            }
            Some(label) if super::quality::is_local_model_label(label) => {
                let path = Path::new(label);
                let valid = path.is_file()
                    && path
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
                if !valid {
                    context.quality_model_error = Some(
                        "VMAF 模型准备失败：本地 VMAF 模型文件不存在或不是 JSON 文件".to_owned(),
                    );
                }
            }
            Some(_) => {}
        }
    }

    /// 把工具命令加入编码队列（`AddCommandLineTask`，保留 feature/`schedule_after_completion`
    /// 语义）。写入辅助文件 → 下发命令 → 等待引擎创建任务并返回任务 id（按命令顺序）。
    pub fn submit_queue(&self, request: ToolQueueRequest) -> Result<Vec<String>, String> {
        for extra in &request.extra_files {
            if let Some(parent) = extra.path.parent()
                && let Err(error) = std::fs::create_dir_all(parent)
            {
                self.notify(
                    NoticeLevel::Warning,
                    format!("创建辅助目录失败 {}：{error}", parent.display()),
                );
                continue;
            }
            if let Err(error) = std::fs::write(&extra.path, extra.contents.as_bytes()) {
                self.notify(
                    NoticeLevel::Warning,
                    format!("写入辅助文件失败 {}：{error}", extra.path.display()),
                );
            }
        }
        let Some(queue) = self.queue.clone() else {
            let message = "队列引擎未启动，无法把工具命令加入队列".to_owned();
            self.notify(NoticeLevel::Warning, message.clone());
            return Err(message);
        };
        let _guard = self
            .submit_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let command_count = request.commands.len();
        let auto_start_enabled = queue.auto_start_enabled();
        let allow_auto_start = request.allow_auto_start && auto_start_enabled;
        let schedule_after_completion = request
            .schedule_after_completion
            .unwrap_or(request.allow_auto_start)
            && auto_start_enabled;
        let before: HashSet<String> = queue
            .snapshot_shared()
            .iter()
            .map(|task| task.id.as_str().to_owned())
            .collect();
        let mut expected: Vec<Vec<String>> = Vec::with_capacity(command_count);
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
            // 引擎再与全局自动开始设置取与；`AddCommandLineTask` 分离 allow/schedule 语义。
            queue.send(QueueCommand::AddCommandLineTask {
                name,
                input,
                output,
                argv: command.argv.clone(),
                feature: request.feature,
                allow_auto_start,
                schedule_after_completion,
            });
            expected.push(command.argv.clone());
        }
        // 引擎在独立线程创建任务（`TaskId` 由引擎生成）；等待快照出现对应 argv 的新任务，
        // 保证 `POST /tools/{tool}/run` 返回真实 task_id（提交互斥锁避免并发交叉匹配）。
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ids: Vec<Option<String>> = vec![None; expected.len()];
        let mut matched: HashSet<String> = HashSet::new();
        loop {
            for task in queue.snapshot_shared().iter() {
                let id = task.id.as_str().to_owned();
                if before.contains(&id) || matched.contains(&id) {
                    continue;
                }
                let Some(args) = task.command_line_args.as_ref() else {
                    continue;
                };
                for (slot, argv) in expected.iter().enumerate() {
                    if ids[slot].is_none() && args == argv {
                        ids[slot] = Some(id.clone());
                        matched.insert(id.clone());
                        break;
                    }
                }
            }
            if ids.iter().all(Option::is_some) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let found: Vec<String> = ids.into_iter().flatten().collect();
        if found.len() != expected.len() {
            let message = format!(
                "已提交工具命令，但等待队列任务创建超时（{}/{}）",
                found.len(),
                expected.len()
            );
            self.notify(NoticeLevel::Warning, message.clone());
            return Err(message);
        }
        self.notify(
            NoticeLevel::Info,
            format!(
                "已加入编码队列：{}（{} 条命令）",
                request.task_name, command_count
            ),
        );
        Ok(found)
    }

    /// 注入质量评测页持久化存储（Web 装配调用；桌面不注入）。
    ///
    /// 注入后：质量 `run` 安装页面 sink（状态迁移写盘、终态实时写入）；启动前 best-effort
    /// 写入请求的 `page_config`；`preserve_existing` 交由页面 sink 的 begin 保留已有成绩。
    /// 重复注入忽略（首次生效）；不改变桌面 UI sink 路径。
    pub fn install_quality_page_store(&self, store: Arc<QualityPageStore>) {
        if self.quality_page.set(store).is_err() {
            eprintln!("[ffmpegfreeui-rs] [警告] 质量评测页面存储已注入，忽略重复注入");
        }
    }

    /// 依据六工具请求执行：concat/mux/whisper 入队（`Task`），extract/bitrate/quality 后台运行
    /// （`Run`）。规划错误返回中文错误（调用方映射 400/422）。
    pub fn run(&self, tool: ToolKind, request: ToolRequestDto) -> Result<ToolRunResponse, String> {
        self.run_with_page_config(tool, request, None)
    }

    /// 同 [`Self::run`]，并携带质量 run 的 `page_config`（已由路由校验形状的页面配置对象）。
    ///
    /// `page_config` 仅用于质量 run：在质量单活动守卫原子 claim 成功后、运行开始前以
    /// best-effort 写入页面存储（失败/blocked/运行中均不阻断运行，也不会写坏文件）；
    /// 其它工具忽略该参数；不作为 `QualityRequest`/`QualityJob` 字段。
    pub fn run_with_page_config(
        &self,
        tool: ToolKind,
        request: ToolRequestDto,
        page_config: Option<serde_json::Value>,
    ) -> Result<ToolRunResponse, String> {
        let preserve_existing = match &request {
            ToolRequestDto::Quality(quality) => quality.preserve_existing,
            _ => false,
        };
        // 运行路径必须先经 prepare（探测媒体/能力/路径与输出存在性校验），再调用纯规划；
        // 不得直接调用纯 `plan_tool`（否则跳过启动前校验）。
        let planned = self.plan_tool_prepared(tool, request)?;
        if !planned.errors.is_empty() {
            return Err(planned.errors.join("；"));
        }
        match tool {
            ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper => {
                let queue_request = ToolQueueRequest {
                    feature: planned.feature.unwrap_or(FfmpegFeature::PrimaryEncode),
                    task_name: planned.name.clone(),
                    input: planned.input.clone(),
                    commands: planned.commands.clone(),
                    extra_files: planned.extra_files.clone(),
                    allow_auto_start: planned.allow_auto_start,
                    schedule_after_completion: None,
                };
                let ids = self.submit_queue(queue_request)?;
                ids.first()
                    .cloned()
                    .map(|task_id| ToolRunResponse::Task { task_id })
                    .ok_or_else(|| "工具未生成队列任务".to_owned())
            }
            ToolKind::Extract => {
                let extract = planned
                    .extract
                    .ok_or_else(|| "抽流规划缺少源信息".to_owned())?;
                let duration = self
                    .probe_media(FfmpegFeature::Extract, &extract.source)
                    .ok()
                    .and_then(|media| media.duration_seconds())
                    .unwrap_or(0.0);
                self.start_extract(extract.source, planned.commands, duration, None)
                    .map(|run_id| ToolRunResponse::Run { run_id })
            }
            ToolKind::Bitrate => {
                let bitrate = planned
                    .bitrate
                    .ok_or_else(|| "比特率规划缺少请求信息".to_owned())?;
                self.start_bitrate(bitrate.files, bitrate.precision, bitrate.view, None)
                    .map(|run_id| ToolRunResponse::Run { run_id })
            }
            ToolKind::Quality => {
                let quality = planned
                    .quality
                    .ok_or_else(|| "质量评测规划缺少计划".to_owned())?;
                self.start_quality_with_page_config(
                    quality.job,
                    quality.commands,
                    quality.note,
                    preserve_existing,
                    None,
                    page_config,
                )
                .map(|run_id| ToolRunResponse::Run { run_id })
            }
        }
    }

    /// 是否已有某工具的运行处于运行中。
    fn active_running(&self, tool: ToolKind) -> bool {
        self.runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_running(tool)
    }

    /// 启动抽流后台运行（桌面由 UI 传入已构建命令；Web 可经 [`Self::run_extract`]）。
    pub fn start_extract(
        &self,
        source: PathBuf,
        commands: Vec<ToolCommand>,
        duration: f64,
        sink: Option<Arc<dyn ExtractSink>>,
    ) -> Result<ToolRunId, String> {
        if commands.is_empty() {
            return Err("没有可执行的抽流命令".to_owned());
        }
        // 显式命令（桌面单目标经另存对话框确认覆盖）也不允许覆盖源文件本身。
        if commands
            .iter()
            .any(|command| command.output.as_deref() == Some(source.as_path()))
        {
            return Err("输出文件不能覆盖源文件".to_owned());
        }
        // 启动互斥：active 检查与运行注册必须原子（并发 start 不允许同时通过）。
        let _start_guard = self
            .run_start_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.active_running(ToolKind::Extract) {
            return Err("已有抽流任务正在运行".to_owned());
        }
        // 抽流固定使用「抽流」功能；线程启动时快照，运行中设置变化不影响本次执行。
        let paths = self.feature_paths(FfmpegFeature::Extract);
        let (handle, run_id) = start_run(&self.runs, ToolKind::Extract);
        let sink_for_error = sink.clone();
        let events = self.events.clone();
        let process = self.process.clone();
        let source_for_thread = source.clone();
        let commands_for_thread = commands.clone();
        let spawned = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-extract-run".to_owned())
            .spawn(move || {
                run_extract_commands(
                    &process,
                    &paths,
                    handle,
                    sink,
                    &source_for_thread,
                    &commands_for_thread,
                    duration,
                    &events,
                );
            });
        if let Err(error) = spawned {
            let message = format!("无法启动抽流线程：{error}");
            fail_run(&self.runs, &run_id, message.clone());
            if let Some(sink) = sink_for_error {
                sink.extract_fail(message.clone());
            }
            return Err(message);
        }
        Ok(run_id)
    }

    /// 按 API 请求启动抽流后台运行（自动命名输出到 `output_dir`/源目录）。
    pub fn run_extract(&self, request: &ExtractRequest) -> Result<ToolRunId, String> {
        match self.run(ToolKind::Extract, ToolRequestDto::Extract(request.clone()))? {
            ToolRunResponse::Run { run_id } => Ok(run_id),
            other => Err(format!("抽流应返回后台运行：{other:?}")),
        }
    }

    /// 启动比特率分析后台运行（桌面由 UI 传入文件列表/精度/查看类型）。
    pub fn start_bitrate(
        &self,
        files: Vec<BitrateInput>,
        precision: BitratePrecision,
        view: BitrateView,
        sink: Option<Arc<dyn BitrateSink>>,
    ) -> Result<ToolRunId, String> {
        if files.is_empty() {
            return Err("请先添加媒体文件".to_owned());
        }
        bitrate::validate_view(precision, view)?;
        // 启动互斥：active 检查与运行注册必须原子（并发 start 不允许同时通过）。
        let _start_guard = self
            .run_start_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.active_running(ToolKind::Bitrate) {
            return Err("已有比特率分析正在运行".to_owned());
        }
        // 比特率分析固定使用「比特率可视化」功能；线程启动时快照。
        let paths = self.feature_paths(FfmpegFeature::Bitrate);
        let (handle, run_id) = start_run(&self.runs, ToolKind::Bitrate);
        let sink_for_error = sink.clone();
        let events = self.events.clone();
        let process = self.process.clone();
        let files_for_thread = files.clone();
        let spawned = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-bitrate-run".to_owned())
            .spawn(move || {
                run_bitrate_analysis(
                    &process,
                    &paths,
                    handle,
                    sink,
                    &files_for_thread,
                    precision,
                    view,
                    &events,
                );
            });
        if let Err(error) = spawned {
            let message = format!("无法启动比特率分析线程：{error}");
            fail_run(&self.runs, &run_id, message.clone());
            if let Some(sink) = sink_for_error {
                sink.bitrate_fail_all(&message);
            }
            return Err(message);
        }
        Ok(run_id)
    }

    /// 按 API 请求启动比特率分析。
    pub fn run_bitrate(&self, request: &BitrateRequest) -> Result<ToolRunId, String> {
        match self.run(ToolKind::Bitrate, ToolRequestDto::Bitrate(request.clone()))? {
            ToolRunResponse::Run { run_id } => Ok(run_id),
            other => Err(format!("比特率分析应返回后台运行：{other:?}")),
        }
    }

    /// 启动质量评测后台运行（桌面已规划 `QualityJob`/命令；Web 可经 [`Self::run_quality`]）。
    ///
    /// 单活动质量运行守卫在启动互斥锁内原子完成「检查 + 运行注册」；注入页面存储时自动
    /// 安装页面 sink，并在线程启动前同步投递 `quality_begin`（配置冻结/运行中文档立即可见）；
    /// 线程启动失败时回滚页面状态。
    #[allow(clippy::too_many_arguments)]
    pub fn start_quality(
        &self,
        job: QualityJob,
        commands: Vec<QualityCommand>,
        note: String,
        preserve_existing: bool,
        sink: Option<Arc<dyn QualitySink>>,
    ) -> Result<ToolRunId, String> {
        self.start_quality_with_page_config(job, commands, note, preserve_existing, sink, None)
    }

    /// 启动质量评测（可携带已校验的 `page_config`；仅质量 run 路径使用）。
    #[allow(clippy::too_many_arguments)]
    fn start_quality_with_page_config(
        &self,
        job: QualityJob,
        commands: Vec<QualityCommand>,
        note: String,
        preserve_existing: bool,
        sink: Option<Arc<dyn QualitySink>>,
        page_config: Option<serde_json::Value>,
    ) -> Result<ToolRunId, String> {
        if commands.is_empty() {
            return Err("没有可执行的质量评测命令".to_owned());
        }
        // 启动互斥：单活动质量守卫（active 检查 + start_run 注册）必须原子，且运行前
        // page_config 写入与 begin 预置需与并发 start 串行化。
        let _start_guard = self
            .run_start_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.active_running(ToolKind::Quality) {
            return Err("已有质量评测正在运行".to_owned());
        }
        if let Err(error) = std::fs::create_dir_all(&job.stats_dir) {
            return Err(format!("无法创建质量评测临时目录：{error}"));
        }
        let page_store = self.quality_page.get().cloned();
        if let (Some(store), Some(config)) = (&page_store, &page_config)
            && let Err(error) = store.set_run_config(config)
        {
            // best-effort：blocked/IO 失败只记录，不阻断运行，也不会写坏原文件。
            eprintln!("[ffmpegfreeui-rs] [警告] 写入质量评测页面配置失败（继续运行）：{error}");
        }
        let paths = self.feature_paths(FfmpegFeature::Quality);
        let begin = QualityBegin {
            reference: job.reference.to_string_lossy().into_owned(),
            candidates: job
                .candidates
                .iter()
                .map(|candidate| candidate.path.to_string_lossy().into_owned())
                .collect(),
            candidate_fps: job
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
                .collect(),
            start_seconds: job.start,
            metrics: job.metrics.clone(),
            note,
            preserve_existing,
            pool: job.pool,
        };
        let background_log = Arc::clone(&self.background_log);
        let events = self.events.clone();
        let process = self.process.clone();
        let quality_resources = Arc::clone(&self.quality_resources);
        let quality_budget_refresh = self.quality_budget_refresh;
        let quality_resource_poll = self.quality_resource_poll;
        let (handle, run_id) = start_run(&self.runs, ToolKind::Quality);
        let page_sink: Option<Arc<dyn QualitySink>> =
            page_store.as_ref().map(|store| store.sink(run_id.clone()));
        // 启动前同步投递页面 sink 的 begin：active_run_id/配置冻结/运行中文档立即可见；
        // 引擎线程随后会再次投递 quality_begin（页面 sink 对同一 run 幂等跳过）。
        if let Some(page_sink) = &page_sink {
            page_sink.quality_begin(begin.clone());
        }
        let sink = match (sink, page_sink) {
            (Some(ui), Some(page)) => Some(Arc::new(CompositeQualitySink {
                sinks: vec![ui, page],
            }) as Arc<dyn QualitySink>),
            (Some(only), None) | (None, Some(only)) => Some(only),
            (None, None) => None,
        };
        let unified = job.unified;
        let spawned = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-quality-run".to_owned())
            .spawn(move || {
                if unified {
                    let mut runtime = QualityEngineRuntime::new(
                        quality_resources.create(),
                        quality_budget_refresh,
                        quality_resource_poll,
                    );
                    run_quality_engine(
                        &process,
                        &paths,
                        handle,
                        sink,
                        begin,
                        &job,
                        &commands,
                        &events,
                        &background_log,
                        &mut runtime,
                    );
                } else {
                    run_quality_commands(
                        &process,
                        &paths,
                        handle,
                        sink,
                        begin,
                        &commands,
                        &events,
                        &background_log,
                    );
                }
            });
        if let Err(error) = spawned {
            let message = format!("无法启动质量评测线程：{error}");
            fail_run(&self.runs, &run_id, message.clone());
            if let Some(store) = &page_store {
                store.abort_run(&run_id);
            }
            return Err(message);
        }
        Ok(run_id)
    }

    /// 按 API 请求规划并启动质量评测。
    pub fn run_quality(&self, request: &QualityRequest) -> Result<ToolRunId, String> {
        match self.run(ToolKind::Quality, ToolRequestDto::Quality(request.clone()))? {
            ToolRunResponse::Run { run_id } => Ok(run_id),
            other => Err(format!("质量评测应返回后台运行：{other:?}")),
        }
    }

    /// 查询后台运行状态。
    #[must_use]
    pub fn run_status(&self, run_id: &ToolRunId) -> Option<ToolRunDto> {
        run_status(&self.runs, run_id)
    }

    /// 取消后台运行（运行中 → 置取消并返回 `true`；已完成/已取消/不存在 → `false`）。
    pub fn cancel_run(&self, run_id: &ToolRunId) -> bool {
        cancel_run(&self.runs, run_id)
    }

    /// 读取终态比特率运行某文件的采样点分页（`offset`/`limit` 由调用方校验默认值；
    /// 错误码 404/409/422 见 [`crate::api::error::ErrorCode`]）。
    pub fn bitrate_points_page(
        &self,
        run_id: &ToolRunId,
        file_index: usize,
        offset: usize,
        limit: usize,
    ) -> Result<ToolBitratePointsPageDto, ApiError> {
        query_bitrate_points_page(&self.runs, run_id, file_index, offset, limit)
    }

    /// 取消某工具最新活动运行（桌面适配器取消入口）。
    pub fn cancel_active_run(&self, tool: ToolKind) -> bool {
        cancel_active_run(&self.runs, tool)
    }

    /// 启动一次「检查其他 VMAF 模型」后台运行（更新活动运行槽并启动线程）。
    fn spawn_vmaf_check(&self, sink: Arc<dyn VmafCheckSink>, state: Option<Arc<VmafCheckState>>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let child_pid = Arc::new(AtomicU32::new(0));
        let ffmpeg = Arc::clone(&self.ffmpeg);
        let background_log = Arc::clone(&self.background_log);
        let process = self.process.clone();
        let sink_for_error = Arc::clone(&sink);
        let sink_for_thread = Arc::clone(&sink);
        let cancel_for_thread = Arc::clone(&cancel);
        let child_pid_for_thread = Arc::clone(&child_pid);
        // 先写入活动槽再启动线程，且全流程在同一临界区内完成：
        // - 并发 `shutdown()` 只能在槽与线程句柄都可见后进入，不会落在「线程已启动、
        //   槽尚未写入」的窗口而漏取消/漏等待；
        // - 线程启动失败时回滚为启动前的槽，并通知原错误 sink。
        let mut slot = self
            .vmaf_check
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = slot.replace(ActiveVmafCheck {
            cancel,
            sink,
            state,
            child_pid,
            handle: None,
        });
        let spawned = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-vmaf-model-check".to_owned())
            .spawn(move || {
                run_vmaf_model_check(
                    process,
                    ffmpeg,
                    sink_for_thread,
                    cancel_for_thread,
                    child_pid_for_thread,
                    background_log,
                );
            });
        match spawned {
            Ok(handle) => {
                if let Some(active) = slot.as_mut() {
                    active.handle = Some(handle);
                }
            }
            Err(_) => {
                *slot = previous;
                drop(slot);
                sink_for_error.vmaf_check_finish(Some("无法启动检查其他 VMAF 模型的后台线程"));
            }
        }
    }

    /// 启动「检查其他 VMAF 模型」（service 原生状态；测试/非桌面调用方）。
    pub fn start_vmaf_model_check(&self) -> Option<Arc<VmafCheckState>> {
        let state = VmafCheckState::new();
        let sink: Arc<dyn VmafCheckSink> = state.clone();
        self.spawn_vmaf_check(sink, Some(Arc::clone(&state)));
        Some(state)
    }

    /// 启动「检查其他 VMAF 模型」并把状态镜像到桌面 UI 状态。
    pub fn start_vmaf_model_check_with_sink(&self, sink: Arc<dyn VmafCheckSink>) {
        self.spawn_vmaf_check(sink, None);
    }

    /// 当前「检查其他 VMAF 模型」状态（service 原生；未开始/已清理时为 `None`）。
    #[must_use]
    pub fn vmaf_model_check_state(&self) -> Option<Arc<VmafCheckState>> {
        self.vmaf_check
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(|active| active.state.clone()))
    }

    /// 请求取消「检查其他 VMAF 模型」。
    pub fn cancel_vmaf_model_check(&self) {
        let active = self.vmaf_check.lock().ok().and_then(|slot| {
            slot.as_ref()
                .map(|active| (Arc::clone(&active.cancel), Arc::clone(&active.sink)))
        });
        if let Some((cancel, sink)) = active {
            cancel.store(true, Ordering::SeqCst);
            sink.vmaf_check_cancel();
        }
    }

    /// 关闭/销毁路径：取消 VMAF 模型检查，同步终止活动校验子进程（进程组），并在 `timeout`
    /// 内等待后台检查线程退出。
    ///
    /// 返回 `true` 表示检查线程已结束（或无活动检查）；返回 `false` 表示等待超时，已记录告警
    /// （此时不无限阻塞关闭；线程脱离后可能稍后才自行结束）。
    fn stop_vmaf_model_check_bounded(&self, timeout: Duration) -> bool {
        let active = {
            let mut slot = self
                .vmaf_check
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.as_mut().map(|active| {
                (
                    Arc::clone(&active.cancel),
                    Arc::clone(&active.sink),
                    Arc::clone(&active.child_pid),
                    active.handle.take(),
                )
            })
        };
        let Some((cancel, sink, child_pid, handle)) = active else {
            return true;
        };
        // 先释放活动槽锁再调用 sink（sink 可能回调宿主/UI 状态，避免持锁调用）。
        cancel.store(true, Ordering::SeqCst);
        sink.vmaf_check_cancel();
        // 取消通知与校验线程的 20ms 轮询之间存在窗口：先同步终止当前校验子进程，避免
        // 线程尚未唤醒时关闭返回/进程退出导致 ffmpeg 校验子进程残留。
        let pid = child_pid.load(Ordering::SeqCst);
        if pid != 0 {
            self.process.terminate_process_group(pid);
        }
        let Some(handle) = handle else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                let pid = child_pid.load(Ordering::SeqCst);
                if pid != 0 {
                    self.process.terminate_process_group(pid);
                }
                let message =
                    format!("VMAF 模型检查线程未在 {timeout:?} 内结束（校验子进程 pid={pid}）");
                if let Ok(mut log) = self.background_log.lock() {
                    log.push_back(format!("[vmaf-check] 关闭告警：{message}"));
                }
                eprintln!("[ffmpegfreeui-rs] [警告] {message}");
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if handle.join().is_err() {
            eprintln!("[ffmpegfreeui-rs] [警告] VMAF 模型检查线程异常终止");
        }
        // 线程异常终止（panic）时可能未清理校验子进程 PID：再兜底终止一次。
        let pid = child_pid.load(Ordering::SeqCst);
        if pid != 0 {
            self.process.terminate_process_group(pid);
        }
        true
    }

    /// 最近一次 VMAF 模型扫描/滤镜查询错误（3FUI 查询失败提示；`None` = 正常/尚未扫描）。
    #[must_use]
    pub fn vmaf_model_scan_error(&self) -> Option<String> {
        self.lock_ffmpeg()
            .vmaf_scan_error_cached(FfmpegFeature::Quality)
    }

    /// 启动媒体流选择器探测（内部共用：写入活动句柄 + 后台线程）。
    fn start_stream_probe_inner(
        &self,
        feature: FfmpegFeature,
        path: PathBuf,
        timeout: Duration,
        sink: Arc<dyn StreamProbeSink>,
    ) {
        sink.stream_probe_begin();
        let ffprobe = self.feature_paths(feature).ffprobe;
        let cancel = Arc::new(AtomicBool::new(false));
        let child_pid = Arc::new(AtomicU32::new(0));
        let handle = Arc::new(StreamProbeHandle {
            cancel: Arc::clone(&cancel),
            child_pid: Arc::clone(&child_pid),
            sink: Arc::clone(&sink),
        });
        *self
            .stream_probe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&handle));
        let sink_for_error = Arc::clone(&sink);
        let process = self.process.clone();
        let spawned = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-stream-probe".to_owned())
            .spawn(move || {
                run_stream_probe(&process, &ffprobe, &path, sink, cancel, child_pid, timeout);
            });
        if let Err(error) = spawned {
            let message = format!("读取媒体流失败：{error}");
            sink_for_error.stream_probe_error(&message);
        }
    }

    /// 启动媒体流选择器探测（service 原生状态；测试/非桌面调用方）。
    pub fn start_stream_probe(
        &self,
        feature: FfmpegFeature,
        path: PathBuf,
    ) -> Option<Arc<StreamProbeState>> {
        self.start_stream_probe_with_timeout(feature, path, STREAM_PROBE_TIMEOUT)
    }

    /// 启动媒体流选择器探测（可注入超时；测试/内部用）。
    pub(crate) fn start_stream_probe_with_timeout(
        &self,
        feature: FfmpegFeature,
        path: PathBuf,
        timeout: Duration,
    ) -> Option<Arc<StreamProbeState>> {
        let state = StreamProbeState::new();
        let sink: Arc<dyn StreamProbeSink> = state.clone();
        self.start_stream_probe_inner(feature, path, timeout, sink);
        Some(state)
    }

    /// 启动媒体流选择器探测并镜像到桌面 UI 状态。
    pub fn start_stream_probe_with_sink(
        &self,
        feature: FfmpegFeature,
        path: PathBuf,
        sink: Arc<dyn StreamProbeSink>,
    ) {
        self.start_stream_probe_inner(feature, path, STREAM_PROBE_TIMEOUT, sink);
    }

    /// 请求取消当前媒体流选择器探测（关闭窗口/宿主退出）。
    pub fn cancel_stream_probe(&self) {
        let handle = self.stream_probe.lock().ok().and_then(|slot| slot.clone());
        if let Some(handle) = handle {
            handle.cancel.store(true, Ordering::SeqCst);
            // 3FUI `取消读取()` 会同步 `Kill(True)`：宿主取消/窗口关闭/退出不等待线程轮询。
            let pid = handle.child_pid.load(Ordering::SeqCst);
            if pid != 0 {
                self.process.terminate_process_group(pid);
            }
            handle.sink.stream_probe_cancel();
        }
    }

    /// 服务关闭：有界等待 VMAF 模型检查线程与校验子进程退出，并取消媒体流探测与活动后台运行。
    ///
    /// VMAF 检查最多等待 [`VMAF_CHECK_SHUTDOWN_TIMEOUT`]（正常取消后 < 100ms）；其余运行保持
    /// 旧语义（不阻塞等待）。
    pub fn shutdown(&self) {
        let _ = self.stop_vmaf_model_check_bounded(VMAF_CHECK_SHUTDOWN_TIMEOUT);
        self.cancel_stream_probe();
        for tool in [ToolKind::Extract, ToolKind::Bitrate, ToolKind::Quality] {
            let _ = self.cancel_active_run(tool);
        }
    }
}

/// 3FUI `Agent通用工具_v6.LimitText`（默认后缀 `...[已截断]`，按字符数近似 UTF-16 长度）。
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

/// 3FUI `读取媒体Async`：`ffprobe -hide_banner <file>`，stderr/stdout 同时读取，
/// 30s 超时/取消时 kill 整个进程组（`process_group(0)` + SIGKILL）。
fn run_stream_probe(
    process: &ToolProcess,
    ffprobe: &Path,
    media: &Path,
    sink: Arc<dyn StreamProbeSink>,
    cancel: Arc<AtomicBool>,
    child_pid: Arc<AtomicU32>,
    timeout: Duration,
) {
    let is_cancelled = || cancel.load(Ordering::SeqCst) || sink.stream_probe_cancel_requested();
    let spec = ProcessSpec::spawn(
        ffprobe.to_path_buf(),
        vec![
            "-hide_banner".to_owned(),
            media.to_string_lossy().into_owned(),
        ],
        ProcessStdio::Null,
        ProcessStdio::Piped,
        ProcessStdio::Piped,
        true,
    );
    let mut child = match process.spawn(&spec) {
        Ok(child) => child,
        Err(error) => {
            sink.stream_probe_error(&format!("读取媒体流失败：{error}"));
            return;
        }
    };

    child_pid.store(child.id(), Ordering::SeqCst);
    sink.stream_probe_set_child_pid(child.id());
    let stderr_reader = child.stderr.take().and_then(spawn_stream_probe_reader);
    let stdout_reader = child.stdout.take().and_then(spawn_stream_probe_reader);

    let deadline = Instant::now() + timeout;
    let mut exit_status = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut wait_error = None;
    loop {
        if is_cancelled() {
            cancelled = true;
            process.terminate_child(&mut child);
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            process.terminate_child(&mut child);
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
                process.terminate_child(&mut child);
                break;
            }
        }
    }

    child_pid.store(0, Ordering::SeqCst);
    sink.stream_probe_clear_child_pid();
    let stderr_text = stderr_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    let stdout_text = stdout_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();

    if cancelled {
        sink.stream_probe_cancel();
        return;
    }
    if timed_out {
        sink.stream_probe_error("读取媒体流超时");
        return;
    }
    if let Some(error) = wait_error {
        sink.stream_probe_error(&format!("读取媒体流失败：{error}"));
        return;
    }
    let Some(status) = exit_status else {
        sink.stream_probe_error("读取媒体流失败：ffprobe 未返回退出状态");
        return;
    };
    if !status.success() {
        // 3FUI：`"读取媒体流失败：" & LimitText(stderr.Trim(), 300)`。
        let stderr = stderr_text.trim();
        sink.stream_probe_error(&format!(
            "读取媒体流失败：{}",
            limit_agent_text(stderr, 300)
        ));
        return;
    }

    // 3FUI：`(stderr & vbLf & stdout)` 后按行拆空行；顺序固定 stderr 在前。
    let combined = format!("{stderr_text}\n{stdout_text}");
    match parse_ffprobe_stream_output(&combined) {
        Err(StreamParseError::EmptyOutput) => sink.stream_probe_empty_output(),
        Ok(data) => sink.stream_probe_ready(data),
    }
}

/// 组合多个质量状态镜像（桌面 UI sink 与页面持久化 sink 可同时安装；按顺序转发）。
struct CompositeQualitySink {
    sinks: Vec<Arc<dyn QualitySink>>,
}

impl QualitySink for CompositeQualitySink {
    fn quality_begin(&self, begin: QualityBegin) {
        for sink in &self.sinks {
            sink.quality_begin(begin.clone());
        }
    }

    fn quality_begin_file(&self, path: &str) {
        for sink in &self.sinks {
            sink.quality_begin_file(path);
        }
    }

    fn quality_begin_metric(&self, path: &str, metric: QualityMetric) {
        for sink in &self.sinks {
            sink.quality_begin_metric(path, metric);
        }
    }

    fn quality_reset_live_metric(&self, path: &str, metric: QualityMetric) {
        for sink in &self.sinks {
            sink.quality_reset_live_metric(path, metric);
        }
    }

    fn quality_log(&self, line: &str) {
        for sink in &self.sinks {
            sink.quality_log(line);
        }
    }

    fn quality_finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult) {
        for sink in &self.sinks {
            sink.quality_finish_metric(path, metric, result);
        }
    }

    fn quality_fail_metric(&self, path: &str, metric: QualityMetric, error: &str) {
        for sink in &self.sinks {
            sink.quality_fail_metric(path, metric, error);
        }
    }

    fn quality_cancel_metric(&self, path: &str, metric: QualityMetric) {
        for sink in &self.sinks {
            sink.quality_cancel_metric(path, metric);
        }
    }

    fn quality_finish_file(&self, path: &str) {
        for sink in &self.sinks {
            sink.quality_finish_file(path);
        }
    }

    fn quality_set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32) {
        for sink in &self.sinks {
            sink.quality_set_processed_frames(path, metric, frames);
        }
    }

    fn quality_append_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]) {
        for sink in &self.sinks {
            sink.quality_append_live_frames(path, metric, frames);
        }
    }

    fn quality_replace_live_frames(
        &self,
        path: &str,
        metric: QualityMetric,
        frames: &[(u32, f64)],
    ) {
        for sink in &self.sinks {
            sink.quality_replace_live_frames(path, metric, frames);
        }
    }

    fn quality_finish(&self, cancelled: bool, error: Option<&str>) {
        for sink in &self.sinks {
            sink.quality_finish(cancelled, error);
        }
    }

    fn quality_cancel_requested(&self) -> bool {
        self.sinks
            .iter()
            .any(|sink| sink.quality_cancel_requested())
    }
}

impl Drop for ToolService {
    fn drop(&mut self) {
        // 与旧 `AppToolsHost::drop` 一致：应用退出/宿主销毁时中止 VMAF 模型检查与媒体流探测
        // （抽流/比特率/质量评测后台运行保持旧语义，不因宿主销毁被取消）。
        // VMAF 检查有界等待线程/校验子进程退出，避免宿主销毁后残留 ffmpeg 校验进程。
        if let Some(state) = self.vmaf_model_check_state() {
            state.request_cancel();
        }
        let _ = self.stop_vmaf_model_check_bounded(VMAF_CHECK_SHUTDOWN_TIMEOUT);
        self.cancel_stream_probe();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    use ffmpegfreeui_rs_core::ffmpeg::{FeaturePrograms, FeatureProgramsTable};
    use ffmpegfreeui_rs_core::settings::{DataPaths, FfmpegVersionSettings, Settings};
    use ffmpegfreeui_rs_core::tools::bitrate::{BitrateAnalysis, BitratePrecision, BitrateView};
    use ffmpegfreeui_rs_core::tools::concat::{build_concat_command, build_concat_list};
    use ffmpegfreeui_rs_core::tools::extract::{
        ExtractTarget, build_extract_command, suggest_output_name,
    };
    use ffmpegfreeui_rs_core::tools::mux::{MuxDefaults, MuxInput, build_mux_command};
    use ffmpegfreeui_rs_core::tools::quality::{
        FrameScore, QualityCandidate, QualityJob, QualityMetric, QualityResult, QualitySampling,
        QualityTrim, StatsMetric, StratifiedFrameTable, StratifiedTableParams, VMAF_NON_HDR_ERROR,
        VmafPool,
    };
    use ffmpegfreeui_rs_core::tools::whisper::{WhisperFormat, WhisperLanguage, WhisperOptions};
    use ffmpegfreeui_rs_core::tools::{ToolProgram, quality};
    use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegPaths, FfmpegVersion};
    use ffmpegfreeui_rs_platform::resources::{QualityResourceFactory, QualityResourceProbe};

    use crate::api::tools::{
        BitratePrecisionDto, BitrateRequest, BitrateRequestFile, BitrateViewDto, ConcatRequest,
        ExtractRequest, ExtractTargetDto, MuxInputDto, MuxRequest, MuxStreamRefDto,
        QualityCandidateRequest, QualityMetricDto, QualityRequest, ToolProgramDto, ToolRequestDto,
        ToolRunResponse, ToolRunState as ApiRunState, WhisperFormatDto, WhisperGpuDto,
        WhisperLanguageDto, WhisperRequest,
    };
    use crate::runtime::{ServiceConfig, ServiceRuntime};
    use crate::tools::runs::{
        BitrateErrorKind, BitrateSink, ExtractSink, ProcessControl, ProcessRunner, QualityBegin,
        QualitySink, StreamProbeSnapshot,
    };
    use std::process::{Child, Command, Output};
    type LiveFrames = (String, QualityMetric, Vec<(u32, f64)>);
    type BitrateBegun = (Vec<(String, String)>, BitratePrecision, BitrateView);

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-service-tools-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        dir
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
        // 并行测试中其他 spawn 的 fork 可能继承刚写入脚本的 fd，等待其 exec。
        std::thread::sleep(Duration::from_millis(20));
    }

    fn write_probe_ffmpeg(dir: &Path, version: &str) -> PathBuf {
        let script = format!(
            r#"#!/bin/sh
# vmaf_v0.6.1 vmaf_v1.0.16_3d0h hdr_vmaf_v1.1.8_3d0h
case "$*" in
  *-version*) echo "ffmpeg version {version} Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... libvmaf VV->V VMAF\n ... libvmaf_cuda VV->V CUDA VMAF\n ... whisper VV->V Whisper\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\nvaapi\n' ;;
  *-formats*) printf 'Formats:\n DE matroska\n' ;;
  *) exit 0 ;;
esac
"#
        );
        let path = dir.join("ffmpeg");
        write_executable(&path, script.as_bytes());
        path
    }

    fn service_with_table(
        table: FeatureProgramsTable,
        queue: Option<QueueWiring>,
        tmp_dir: &Path,
    ) -> Arc<ToolService> {
        let ffmpeg = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            Path::new("/nonexistent-exe-dir"),
        );
        ToolService::new(
            queue,
            Arc::new(Mutex::new(ffmpeg)),
            table,
            Arc::new(ServiceEventBus::default()),
            tmp_dir.to_path_buf(),
            ToolProcess::platform(),
        )
    }

    struct FakeResourcesState {
        memory: Mutex<Option<u64>>,
        vram: Mutex<Option<u64>>,
        vram_cuda: Mutex<Option<u64>>,
        peak: Mutex<Option<u64>>,
        spawned: std::sync::atomic::AtomicBool,
        vram_calls_before_spawn: AtomicU64,
        vram_calls_after_spawn: AtomicU64,
    }

    #[derive(Clone)]
    struct FakeResources(Arc<FakeResourcesState>);

    impl FakeResources {
        fn ample() -> Self {
            let ample = 64 * 1024 * 1024 * 1024u64;
            Self(Arc::new(FakeResourcesState {
                memory: Mutex::new(Some(ample)),
                vram: Mutex::new(Some(ample)),
                vram_cuda: Mutex::new(Some(ample)),
                peak: Mutex::new(None),
                spawned: std::sync::atomic::AtomicBool::new(false),
                vram_calls_before_spawn: AtomicU64::new(0),
                vram_calls_after_spawn: AtomicU64::new(0),
            }))
        }

        fn set_memory(&self, value: Option<u64>) {
            *self
                .0
                .memory
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
        }

        fn set_vram(&self, value: Option<u64>) {
            *self
                .0
                .vram
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
        }

        fn set_vram_cuda(&self, value: Option<u64>) {
            *self
                .0
                .vram_cuda
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
        }

        fn set_peak(&self, value: Option<u64>) {
            *self
                .0
                .peak
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
        }

        fn mark_spawned(&self) {
            self.0
                .spawned
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn vram_calls_before_spawn(&self) -> u64 {
            self.0
                .vram_calls_before_spawn
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn vram_calls_after_spawn(&self) -> u64 {
            self.0
                .vram_calls_after_spawn
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    struct FakeResourceFactory(FakeResources);

    impl QualityResourceFactory for FakeResourceFactory {
        fn create(&self) -> Box<dyn QualityResourceProbe> {
            Box::new(FakeResourceProbe(self.0.clone()))
        }
    }

    struct FakeResourceProbe(FakeResources);

    impl QualityResourceProbe for FakeResourceProbe {
        fn memory_available(&mut self) -> Option<u64> {
            *self
                .0
                .0
                .memory
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn vram_available(&mut self, cuda_only: bool) -> Option<u64> {
            let field = if cuda_only {
                &self.0.0.vram_cuda
            } else {
                &self.0.0.vram
            };
            let value = *field
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.0.0.spawned.load(std::sync::atomic::Ordering::SeqCst) {
                self.0
                    .0
                    .vram_calls_after_spawn
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            } else {
                self.0
                    .0
                    .vram_calls_before_spawn
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            value
        }

        fn process_peak_memory(&mut self, _pid: u32) -> Option<u64> {
            *self
                .0
                .0
                .peak
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    struct SpawnFlagRunner {
        inner: crate::tools::runs::SystemProcessRunner,
        resources: FakeResources,
    }

    impl ProcessRunner for SpawnFlagRunner {
        fn spawn(
            &self,
            spec: &crate::tools::runs::ProcessSpec,
            control: &dyn ProcessControl,
        ) -> std::io::Result<Child> {
            if spec.args.iter().any(|arg| arg.contains("filter_complex")) {
                self.resources.mark_spawned();
            }
            self.inner.spawn(spec, control)
        }

        fn output(
            &self,
            spec: &crate::tools::runs::ProcessSpec,
            control: &dyn ProcessControl,
        ) -> std::io::Result<Output> {
            self.inner.output(spec, control)
        }
    }

    fn service_with_quality_resources(
        paths: &FfmpegPaths,
        tmp_dir: &Path,
        resources: FakeResources,
        budget_refresh: Duration,
        resource_poll: Duration,
    ) -> Arc<ToolService> {
        service_with_quality_resources_and_process(
            paths,
            tmp_dir,
            resources,
            ToolProcess::platform(),
            budget_refresh,
            resource_poll,
        )
    }

    fn service_with_quality_resources_and_process(
        paths: &FfmpegPaths,
        tmp_dir: &Path,
        resources: FakeResources,
        process: ToolProcess,
        budget_refresh: Duration,
        resource_poll: Duration,
    ) -> Arc<ToolService> {
        let ffmpeg = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            Path::new("/nonexistent-exe-dir"),
        );
        ToolService::new_with_quality_runtime(
            None,
            Arc::new(Mutex::new(ffmpeg)),
            FeatureProgramsTable::all_same(paths.ffmpeg.clone(), paths.ffprobe.clone()),
            Arc::new(ServiceEventBus::default()),
            tmp_dir.to_path_buf(),
            process,
            Arc::new(FakeResourceFactory(resources)),
            budget_refresh,
            resource_poll,
        )
    }

    fn service_with_paths(paths: &FfmpegPaths, tmp_dir: &Path) -> Arc<ToolService> {
        service_with_table(
            FeatureProgramsTable::all_same(paths.ffmpeg.clone(), paths.ffprobe.clone()),
            None,
            tmp_dir,
        )
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_run_done(service: &ToolService, run_id: &ToolRunId) -> ToolRunDto {
        let mut last = service.run_status(run_id).expect("运行状态应存在");
        let finished = wait_until(
            || {
                last = service.run_status(run_id).expect("运行状态应存在");
                last.state != ApiRunState::Running
            },
            Duration::from_secs(10),
        );
        assert!(finished, "运行应在超时前结束：{last:?}");
        last
    }

    fn load_media_fixture(name: &str) -> MediaInfo {
        let text = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../core/tests/fixtures")
                .join(name),
        )
        .expect("读取媒体 fixture");
        ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture")
    }

    #[derive(Default)]
    struct RecordingState {
        events: Mutex<Vec<String>>,
        cancel: AtomicBool,
        quality_begin: Mutex<Option<QualityBegin>>,
        quality_results: Mutex<Vec<(String, QualityMetric, QualityResult)>>,
        quality_failures: Mutex<Vec<(String, QualityMetric, String)>>,
        quality_logs: Mutex<Vec<String>>,
        quality_finish: Mutex<Option<(bool, Option<String>)>>,
        quality_resets: Mutex<Vec<(String, QualityMetric)>>,
        quality_cancelled_metrics: Mutex<Vec<(String, QualityMetric)>>,
        live_appends: Mutex<Vec<LiveFrames>>,
        live_replaces: Mutex<Vec<LiveFrames>>,
        processed_frames: Mutex<Vec<(String, QualityMetric, u32)>>,
        bitrate_streams: Mutex<Vec<(usize, String, String, f64)>>,
        bitrate_results: Mutex<Vec<(usize, BitrateAnalysis)>>,
        bitrate_errors: Mutex<Vec<(usize, BitrateErrorKind, String)>>,
        bitrate_finished: Mutex<Option<bool>>,
        bitrate_begun: Mutex<Vec<BitrateBegun>>,
    }

    #[derive(Clone, Default)]
    struct RecordingSink(Arc<RecordingState>);

    impl RecordingSink {
        fn push(&self, event: impl Into<String>) {
            self.0
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(event.into());
        }

        fn has_event(&self, prefix: &str) -> bool {
            self.0
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|event| event.starts_with(prefix))
        }
    }

    impl ExtractSink for RecordingSink {
        fn extract_begin(&self, total: usize) {
            self.push(format!("extract_begin:{total}"));
        }
        fn extract_begin_stream(&self, index: usize, current: String, percent: f64) {
            self.push(format!("extract_begin_stream:{index}:{current}:{percent}"));
        }
        fn extract_set_percent(&self, percent: f64) {
            self.push(format!("extract_set_percent:{percent}"));
        }
        fn extract_finish_stream(&self, completed: usize) {
            self.push(format!("extract_finish_stream:{completed}"));
        }
        fn extract_fail(&self, error: String) {
            self.push(format!("extract_fail:{error}"));
        }
        fn extract_finish(&self, cancelled: bool) {
            self.push(format!("extract_finish:{cancelled}"));
        }
    }

    impl BitrateSink for RecordingSink {
        fn bitrate_begin(
            &self,
            files: Vec<(String, String)>,
            precision: BitratePrecision,
            view: BitrateView,
        ) {
            self.push("bitrate_begin");
            self.0
                .bitrate_begun
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((files, precision, view));
        }
        fn bitrate_begin_file(&self, index: usize) {
            self.push(format!("bitrate_begin_file:{index}"));
        }
        fn bitrate_set_streams(
            &self,
            index: usize,
            selected: String,
            available: String,
            duration: f64,
        ) {
            self.push(format!("bitrate_set_streams:{index}:{selected}"));
            self.0
                .bitrate_streams
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((index, selected, available, duration));
        }
        fn bitrate_set_result(&self, index: usize, analysis: BitrateAnalysis) {
            self.push(format!("bitrate_set_result:{index}"));
            self.0
                .bitrate_results
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((index, analysis));
        }
        fn bitrate_set_error(&self, index: usize, status: BitrateErrorKind, error: String) {
            self.push(format!("bitrate_set_error:{index}:{status:?}"));
            self.0
                .bitrate_errors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((index, status, error));
        }
        fn bitrate_finish(&self, cancelled: bool) {
            self.push(format!("bitrate_finish:{cancelled}"));
            *self
                .0
                .bitrate_finished
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cancelled);
        }
        fn bitrate_fail_all(&self, message: &str) {
            self.push(format!("bitrate_fail_all:{message}"));
        }
    }

    impl QualitySink for RecordingSink {
        fn quality_begin(&self, begin: QualityBegin) {
            self.push("quality_begin");
            *self
                .0
                .quality_begin
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(begin);
        }
        fn quality_begin_file(&self, path: &str) {
            self.push(format!("quality_begin_file:{path}"));
        }
        fn quality_begin_metric(&self, path: &str, metric: QualityMetric) {
            self.push(format!("quality_begin_metric:{path}:{metric:?}"));
        }
        fn quality_reset_live_metric(&self, path: &str, metric: QualityMetric) {
            self.push("quality_reset_live_metric");
            self.0
                .quality_resets
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((path.to_owned(), metric));
        }
        fn quality_log(&self, line: &str) {
            self.0
                .quality_logs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(line.to_owned());
        }
        fn quality_finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult) {
            self.push(format!("quality_finish_metric:{path}:{metric:?}"));
            self.0
                .quality_results
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((path.to_owned(), metric, result.clone()));
        }
        fn quality_fail_metric(&self, path: &str, metric: QualityMetric, error: &str) {
            self.push(format!("quality_fail_metric:{path}:{metric:?}"));
            self.0
                .quality_failures
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((path.to_owned(), metric, error.to_owned()));
        }
        fn quality_cancel_metric(&self, path: &str, metric: QualityMetric) {
            self.push("quality_cancel_metric");
            self.0
                .quality_cancelled_metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((path.to_owned(), metric));
        }
        fn quality_finish_file(&self, path: &str) {
            self.push(format!("quality_finish_file:{path}"));
        }
        fn quality_set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32) {
            self.0
                .processed_frames
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((path.to_owned(), metric, frames));
        }
        fn quality_append_live_frames(
            &self,
            path: &str,
            metric: QualityMetric,
            frames: &[(u32, f64)],
        ) {
            self.0
                .live_appends
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((path.to_owned(), metric, frames.to_vec()));
        }
        fn quality_replace_live_frames(
            &self,
            path: &str,
            metric: QualityMetric,
            frames: &[(u32, f64)],
        ) {
            self.0
                .live_replaces
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((path.to_owned(), metric, frames.to_vec()));
        }
        fn quality_finish(&self, cancelled: bool, error: Option<&str>) {
            self.push(format!("quality_finish:{cancelled}:{error:?}"));
            *self
                .0
                .quality_finish
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some((cancelled, error.map(str::to_owned)));
        }
        fn quality_cancel_requested(&self) -> bool {
            self.0.cancel.load(Ordering::SeqCst)
        }
    }

    // ------------------------------------------------------------------
    // 探测 / 能力 / 共享 FfmpegService
    // ------------------------------------------------------------------

    #[test]
    fn tool_service_resolves_feature_programs() {
        let dir = test_dir("features");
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

        let mut table =
            FeatureProgramsTable::all_same(primary.join("ffmpeg"), primary.join("ffprobe"));
        table.set(
            FfmpegFeature::Mux,
            FeaturePrograms {
                ffmpeg: mux.join("ffmpeg"),
                ffprobe: mux.join("ffprobe"),
            },
        );
        let service = service_with_table(table, None, &dir.join("tmp"));
        assert_eq!(
            service.ffmpeg_display(FfmpegFeature::Mux),
            mux.join("ffmpeg").to_string_lossy()
        );
        assert_eq!(
            service.ffprobe_display(FfmpegFeature::Mux),
            mux.join("ffprobe").to_string_lossy()
        );
        assert_eq!(
            service.ffprobe_display(FfmpegFeature::PrimaryEncode),
            primary.join("ffprobe").to_string_lossy()
        );

        service
            .probe_media(FfmpegFeature::Mux, Path::new("/videos/sample.mkv"))
            .expect("混流功能应使用混流的 ffprobe 探测成功");
        assert!(used_mux.is_file(), "混流探测应调用混流功能的 ffprobe");
        assert!(
            !used_primary.is_file(),
            "混流探测不得调用主要编码任务的 ffprobe"
        );
        service
            .probe_media(
                FfmpegFeature::PrimaryEncode,
                Path::new("/videos/sample.mkv"),
            )
            .expect("主要编码任务探测成功");
        assert!(used_primary.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_media_raw_returns_exact_stdout_and_media_info_feature() {
        let dir = test_dir("probe-raw");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/probe_media_info.json");
        let expected_raw = std::fs::read_to_string(&fixture).expect("读取媒体 fixture");
        let media_dir = dir.join("media-info");
        let primary_dir = dir.join("primary");
        let args_file = dir.join("probe-args.txt");
        let media_script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat '{}'\n",
            args_file.display(),
            fixture.display()
        );
        write_executable(&media_dir.join("ffprobe"), media_script.as_bytes());
        write_executable(&media_dir.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
        write_executable(
            &primary_dir.join("ffprobe"),
            b"#!/bin/sh\necho wrong-feature >&2\nexit 1\n",
        );
        write_executable(&primary_dir.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
        let mut table =
            FeatureProgramsTable::all_same(primary_dir.join("ffmpeg"), primary_dir.join("ffprobe"));
        table.set(
            FfmpegFeature::MediaInfo,
            FeaturePrograms {
                ffmpeg: media_dir.join("ffmpeg"),
                ffprobe: media_dir.join("ffprobe"),
            },
        );
        let service = service_with_table(table, None, &dir.join("tmp"));

        let output = service
            .probe_media_raw(FfmpegFeature::MediaInfo, Path::new("/videos/sample.mkv"))
            .expect("raw 探测应成功");
        assert_eq!(
            output.raw, expected_raw,
            "raw 必须逐字等于 ffprobe stdout（不重排/不格式化）"
        );
        assert!(
            output.elapsed_ms <= 60_000,
            "elapsed_ms 应为毫秒耗时：{}",
            output.elapsed_ms
        );
        let args_text = std::fs::read_to_string(&args_file).expect("读取参数记录");
        let recorded: Vec<&str> = args_text.lines().collect();
        let expected_args =
            ffmpegfreeui_rs_core::probe::commands::media_info_args(Path::new("/videos/sample.mkv"));
        assert_eq!(
            recorded,
            expected_args.iter().map(String::as_str).collect::<Vec<_>>(),
            "probe raw 参数应与原生 media_info_args 一致"
        );
        assert_eq!(
            service.ffprobe_display(FfmpegFeature::MediaInfo),
            media_dir.join("ffprobe").to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_media_raw_maps_failures_and_oversize_neutrally() {
        let dir = test_dir("probe-raw-errors");
        let cases = [
            (
                "nonzero",
                "#!/bin/sh\necho 'raw probe failed' >&2\nexit 1\n",
                "ffprobe 读取媒体信息失败：raw probe failed",
            ),
            (
                "parse",
                "#!/bin/sh\necho 'not json'\n",
                "解析 ffprobe JSON 失败：",
            ),
            (
                "oversize",
                "#!/bin/sh\nhead -c 17000000 /dev/zero\n",
                "ffprobe 输出过大，无法显示",
            ),
        ];
        for (tag, script, expected) in cases {
            let tool_dir = dir.join(tag);
            write_executable(&tool_dir.join("ffprobe"), script.as_bytes());
            write_executable(&tool_dir.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
            let service = service_with_paths(
                &FfmpegPaths {
                    ffmpeg: tool_dir.join("ffmpeg"),
                    ffprobe: tool_dir.join("ffprobe"),
                    ffplay: None,
                },
                &dir.join("tmp").join(tag),
            );
            let error = service
                .probe_media_raw(FfmpegFeature::MediaInfo, Path::new("/videos/sample.mkv"))
                .expect_err("raw 探测应以错误返回");
            assert!(error.starts_with(expected), "{tag}: {error}");
            assert!(
                !error.contains("Web") && !error.contains("浏览器"),
                "{tag}: 错误消息应为中性文案：{error}"
            );
        }

        let missing = service_with_paths(
            &FfmpegPaths {
                ffmpeg: dir.join("missing/ffmpeg"),
                ffprobe: dir.join("missing/ffprobe"),
                ffplay: None,
            },
            &dir.join("tmp/missing"),
        );
        let error = missing
            .probe_media_raw(FfmpegFeature::MediaInfo, Path::new("/videos/sample.mkv"))
            .expect_err("缺失 ffprobe 应失败");
        assert!(error.starts_with("启动 ffprobe 失败："), "{error}");
        assert!(
            !error.contains("Web") && !error.contains("浏览器"),
            "缺失 ffprobe 错误应为中性文案：{error}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_change_invalidates_tool_capabilities() {
        let dir = test_dir("invalidate");
        let old_dir = dir.join("old");
        let new_dir = dir.join("new");
        let quality_dir = dir.join("quality");
        let old_ffmpeg = write_probe_ffmpeg(&old_dir, "8.1.0");
        let new_ffmpeg = write_probe_ffmpeg(&new_dir, "9.0.0");
        for item in [&old_dir, &new_dir] {
            write_executable(&item.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
        }
        let quality_ffmpeg = quality_dir.join("ffmpeg");
        write_executable(&quality_ffmpeg, b"\x00vmaf_v0.6.1\x00vmaf_v1.0.16_3d0h\x00");

        let table = FeatureProgramsTable::all_same(old_ffmpeg.clone(), old_dir.join("ffprobe"));
        let service = service_with_table(table.clone(), None, &dir.join("tmp"));
        let caps = service.capabilities().expect("旧路径应探测成功");
        assert_eq!(caps.version, FfmpegVersion::new(8, 1, 0));
        assert_eq!(
            service.ffmpeg_display(FfmpegFeature::PrimaryEncode),
            old_ffmpeg.to_string_lossy()
        );

        // Primary 路径变化：能力缓存失效并重新探测，显示路径同步变化。
        let mut next = FeatureProgramsTable::all_same(new_ffmpeg.clone(), new_dir.join("ffprobe"));
        service.apply_feature_paths(next.clone());
        let caps = service.capabilities().expect("新路径应重新探测成功");
        assert_eq!(caps.version, FfmpegVersion::new(9, 0, 0));
        assert_eq!(
            service.ffmpeg_display(FfmpegFeature::PrimaryEncode),
            new_ffmpeg.to_string_lossy()
        );

        // Quality 路径变化：重启 VMAF 扫描并只接受新路径的模型。
        next.set(
            FfmpegFeature::Quality,
            FeaturePrograms {
                ffmpeg: quality_ffmpeg.clone(),
                ffprobe: quality_dir.join("ffprobe"),
            },
        );
        service.apply_feature_paths(next);
        let mut models = Vec::new();
        let found = wait_until(
            || {
                models = service.vmaf_model_names();
                !models.is_empty()
            },
            Duration::from_secs(3),
        );
        assert!(
            found && models.iter().any(|model| model == "vmaf_v1.0.16_3d0h"),
            "Quality 路径变化后应扫描新 ffmpeg 的 VMAF 模型：{models:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_service_capabilities_and_vmaf_share_ffmpeg_service_cache() {
        let dir = test_dir("f09");
        let tool_dir = dir.join("tool");
        let counter = dir.join("calls.log");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{}'
# vmaf_v0.6.1 vmaf_v1.0.16_3d0h hdr_vmaf_v1.1.8_3d0h
case "$*" in
  *-version*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... libvmaf VV->V VMAF\n ... libvmaf_cuda VV->V CUDA VMAF\n ... whisper VV->V Whisper\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\nvaapi\n' ;;
  *-formats*) printf 'Formats:\n DE matroska\n' ;;
  *filter=libvmaf*) echo "libvmaf options" ;;
  *) exit 0 ;;
esac
"#,
            counter.display()
        );
        write_executable(&tool_dir.join("ffmpeg"), script.as_bytes());
        write_executable(&tool_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
        let table =
            FeatureProgramsTable::all_same(tool_dir.join("ffmpeg"), tool_dir.join("ffprobe"));
        let ffmpeg_service = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            Path::new("/nonexistent-exe-dir"),
        );
        let shared = Arc::new(Mutex::new(ffmpeg_service));
        let service = ToolService::new(
            None,
            Arc::clone(&shared),
            table,
            Arc::new(ServiceEventBus::default()),
            dir.join("tmp"),
            ToolProcess::platform(),
        );
        // 后台 VMAF 扫描先完成（一次 -filters 查询）。
        assert!(
            wait_until(
                || !service.vmaf_model_names().is_empty(),
                Duration::from_secs(3)
            ),
            "后台 VMAF 模型扫描应完成"
        );
        let calls = || {
            std::fs::read_to_string(&counter)
                .map(|text| text.lines().count())
                .unwrap_or(0)
        };
        let after_warm = calls();

        let _ = service.capabilities().expect("能力探测应成功");
        let after_caps = calls();
        assert!(after_caps > after_warm, "首次 capabilities 应触发一次探测");
        {
            let mut guard = shared.lock().unwrap();
            let raw = guard
                .raw_capabilities(FfmpegFeature::PrimaryEncode)
                .expect("共享 FfmpegService 应直接命中同一缓存");
            assert!(raw.has_encoder("libx264"));
        }
        assert_eq!(
            calls(),
            after_caps,
            "ToolService::capabilities 与 FfmpegService::raw_capabilities 必须共用同一缓存"
        );

        assert!(
            service.vmaf_cuda_available(),
            "filters 含 libvmaf_cuda 应为真"
        );
        let after_cuda = calls();
        assert!(
            after_cuda > after_caps,
            "首次 vmaf_cuda 探测应触发 Quality 能力探测"
        );
        {
            let mut guard = shared.lock().unwrap();
            assert!(guard.raw_capabilities(FfmpegFeature::Quality).is_ok());
        }
        assert_eq!(
            calls(),
            after_cuda,
            "ToolService::vmaf_cuda_available 与 FfmpegService 必须共用同一缓存"
        );

        // HDR 为二进制扫描（不调用 ffmpeg），两次读取都不增加调用次数。
        assert!(service.vmaf_hdr_available());
        assert!(service.vmaf_hdr_available());
        assert_eq!(calls(), after_cuda, "HDR 扫描不应重复调用 ffmpeg");

        // VMAF 滤镜帮助按 Quality 路径缓存一次。
        assert_eq!(
            service.vmaf_filter_help().as_deref(),
            Some("libvmaf options\n")
        );
        let after_help = calls();
        assert_eq!(
            after_help,
            after_cuda + 1,
            "首次滤镜帮助查询应运行一次 ffmpeg"
        );
        assert_eq!(
            service.vmaf_filter_help().as_deref(),
            Some("libvmaf options\n")
        );
        assert_eq!(calls(), after_help, "滤镜帮助应命中缓存");

        // 重新扫描 VMAF 模型也委托 FfmpegService 缓存（后台再执行一次滤镜查询）。
        service.refresh_vmaf_models();
        assert!(
            wait_until(|| calls() == after_help + 1, Duration::from_secs(3)),
            "refresh_vmaf_models 应后台重扫一次：{}",
            std::fs::read_to_string(&counter).unwrap_or_default()
        );
        assert!(!service.vmaf_model_names().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // 六工具规划
    // ------------------------------------------------------------------

    #[test]
    fn tool_plan_concat_equals_core_build_concat_command() {
        let dir = test_dir("plan-concat");
        let tmp = dir.join("tmp");
        let first = dir.join("a.mkv");
        let second = dir.join("b.mkv");
        std::fs::write(&first, b"a").expect("写测试输入");
        std::fs::write(&second, b"b").expect("写测试输入");
        let output = dir.join("out.mkv");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &tmp,
        );
        let request = ConcatRequest {
            files: vec![
                first.to_string_lossy().into_owned(),
                second.to_string_lossy().into_owned(),
            ],
            output: output.to_string_lossy().into_owned(),
        };
        let request_dto = ToolRequestDto::Concat(request.clone());
        let plan = service
            .plan(ToolKind::Concat, request_dto.clone())
            .expect("concat 规划应成功");
        assert!(plan.errors.is_empty(), "{plan:?}");
        assert!(plan.warnings.is_empty(), "{plan:?}");
        assert!(
            plan.name.starts_with("合并任务 "),
            "任务名应为 3FUI 风格：{}",
            plan.name
        );
        assert_eq!(plan.commands.len(), 1);
        let dto_command = &plan.commands[0];
        let manifest = {
            let position = dto_command
                .argv
                .iter()
                .position(|arg| arg == "-i")
                .expect("concat argv 应含 -i");
            PathBuf::from(&dto_command.argv[position + 1])
        };
        let core_command =
            build_concat_command(&[first.clone(), second.clone()], &output, &manifest)
                .expect("core 命令应可构建");
        assert_eq!(dto_command.program, ToolProgramDto::Ffmpeg);
        assert_eq!(
            dto_command.argv, core_command.argv,
            "argv 应与 core 完全一致"
        );
        assert_eq!(dto_command.display, core_command.display());
        assert_eq!(
            dto_command.output.as_deref(),
            Some(output.to_string_lossy().as_ref())
        );
        assert!(
            manifest.starts_with(&tmp),
            "concat 清单应位于工具临时目录：{}",
            manifest.display()
        );
        let manifest_name = manifest
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(
            manifest_name.starts_with("ffmpeg_concat_demuxer_v6_"),
            "清单命名应为 3FUI 风格：{manifest_name}"
        );
        assert!(!manifest.exists(), "规划不得写出 concat 清单文件");

        let planned = service
            .plan_tool(ToolKind::Concat, request_dto)
            .expect("内部规划应成功");
        assert!(planned.is_ok());
        assert_eq!(planned.extra_files.len(), 1, "{:?}", planned.extra_files);
        assert_eq!(
            planned.extra_files[0].contents,
            build_concat_list(&[first, second]),
            "清单内容应与 core build_concat_list 一致"
        );
        assert!(
            planned.extra_files[0].path.starts_with(&tmp)
                && planned.extra_files[0]
                    .path
                    .file_name()
                    .is_some_and(|name| name
                        .to_string_lossy()
                        .starts_with("ffmpeg_concat_demuxer_v6_")),
            "内部规划清单应位于工具临时目录：{:?}",
            planned.extra_files[0].path
        );
        assert_eq!(planned.commands.len(), 1, "内部规划应生成一条命令");
        assert!(
            planned.commands[0]
                .argv
                .iter()
                .any(|arg| arg == &planned.extra_files[0].path.to_string_lossy().into_owned()),
            "命令应引用本次规划的清单路径"
        );
        assert_eq!(planned.feature, Some(FfmpegFeature::Concat));
        assert_eq!(planned.input, Some(dir.join("a.mkv")));
        assert!(!planned.allow_auto_start, "混流/合并默认不参与自动调度");

        // 请求校验错误：只有一个输入时不应生成命令。
        let invalid = ConcatRequest {
            files: vec![dir.join("a.mkv").to_string_lossy().into_owned()],
            output: output.to_string_lossy().into_owned(),
        };
        let plan = service
            .plan(ToolKind::Concat, ToolRequestDto::Concat(invalid))
            .expect("校验失败也返回计划（errors 非空）");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("合并至少需要两个文件")),
            "应给出 core 校验错误：{plan:?}"
        );
        assert!(plan.commands.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_plan_mux_validates_inputs() {
        let dir = test_dir("plan-mux");
        let tmp = dir.join("tmp");
        let first = dir.join("a.mkv");
        let second = dir.join("b.mkv");
        std::fs::write(&first, b"a").expect("写测试输入");
        std::fs::write(&second, b"b").expect("写测试输入");
        let output = dir.join("out.mkv");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &tmp,
        );
        let request = MuxRequest {
            files: vec![MuxInputDto {
                path: first.to_string_lossy().into_owned(),
                media: None,
                video: vec![MuxStreamRefDto {
                    input: None,
                    index: 0,
                }],
                audio: vec![MuxStreamRefDto {
                    input: None,
                    index: 0,
                }],
                subtitle: Vec::new(),
            }],
            output: output.to_string_lossy().into_owned(),
            default_video: Some(0),
            default_audio: Some(0),
            default_subtitle: None,
            chapters_from: None,
            metadata_from: None,
        };
        let request_dto = ToolRequestDto::Mux(request.clone());
        let plan = service
            .plan(ToolKind::Mux, request_dto.clone())
            .expect("mux 规划应成功");
        assert!(plan.errors.is_empty(), "{plan:?}");
        assert_eq!(plan.commands.len(), 1);
        let core_input = MuxInput {
            path: first.clone(),
            media: None,
            video: vec![ffmpegfreeui_rs_core::tools::mux::MuxStreamRef {
                input: None,
                index: 0,
            }],
            audio: vec![ffmpegfreeui_rs_core::tools::mux::MuxStreamRef {
                input: None,
                index: 0,
            }],
            subtitle: Vec::new(),
        };
        let core_command = build_mux_command(
            &[core_input],
            &output,
            None,
            None,
            &MuxDefaults {
                video: Some(0),
                audio: Some(0),
                subtitle: None,
            },
        )
        .expect("core 混流命令应可构建");
        assert_eq!(plan.commands[0].argv, core_command.argv);
        assert_eq!(plan.commands[0].display, core_command.display());
        assert!(plan.name.starts_with("混流任务 "));
        let planned = service
            .plan_tool(ToolKind::Mux, request_dto)
            .expect("内部规划应成功");
        assert_eq!(planned.feature, Some(FfmpegFeature::Mux));
        assert_eq!(planned.input, Some(first.clone()));
        assert!(!planned.allow_auto_start);

        // 缺失文件：纯 plan 不读盘（仍生成命令）；prepare/run 校验存在性并阻断。
        let missing = MuxRequest {
            files: vec![MuxInputDto {
                path: dir.join("missing.mkv").to_string_lossy().into_owned(),
                video: vec![MuxStreamRefDto {
                    input: None,
                    index: 0,
                }],
                ..MuxInputDto::default()
            }],
            output: output.to_string_lossy().into_owned(),
            ..MuxRequest::default()
        };
        let pure = service
            .plan(ToolKind::Mux, ToolRequestDto::Mux(missing.clone()))
            .expect("纯规划不读盘");
        assert!(
            pure.errors.is_empty() && pure.commands.len() == 1,
            "纯规划不应检查文件存在性：{pure:?}"
        );
        let plan = service
            .plan_prepared(ToolKind::Mux, ToolRequestDto::Mux(missing))
            .expect("校验失败也返回计划");
        assert!(
            plan.errors.iter().any(|error| error.contains("文件不存在")),
            "{plan:?}"
        );
        assert!(plan.commands.is_empty());

        // 未映射任何流阻断。
        let no_streams = MuxRequest {
            files: vec![MuxInputDto {
                path: first.to_string_lossy().into_owned(),
                ..MuxInputDto::default()
            }],
            output: output.to_string_lossy().into_owned(),
            ..MuxRequest::default()
        };
        let plan = service
            .plan(ToolKind::Mux, ToolRequestDto::Mux(no_streams))
            .expect("校验失败也返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("请至少指定一个要混流的媒体流")),
            "{plan:?}"
        );

        // 媒体信息存在但流索引越界 → 非阻断警告。
        let media = load_media_fixture("tools_quality_media.json");
        let out_of_range = MuxRequest {
            files: vec![MuxInputDto {
                path: first.to_string_lossy().into_owned(),
                media: Some(media),
                video: vec![MuxStreamRefDto {
                    input: None,
                    index: 99,
                }],
                ..MuxInputDto::default()
            }],
            output: output.to_string_lossy().into_owned(),
            ..MuxRequest::default()
        };
        let plan = service
            .plan(ToolKind::Mux, ToolRequestDto::Mux(out_of_range))
            .expect("越界流索引仅警告");
        assert!(plan.errors.is_empty(), "{plan:?}");
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.contains("不存在")),
            "应给出缺失流警告：{plan:?}"
        );
        assert_eq!(plan.commands.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_plan_extract_and_validate() {
        let dir = test_dir("plan-extract");
        let tmp = dir.join("tmp");
        let media = load_media_fixture("probe_media_info.json");
        let target = ExtractTarget::from_media(&media, 0).expect("视频流 0 应存在");
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"source").expect("写源文件");
        let output_dir = dir.join("out");
        std::fs::create_dir_all(&output_dir).expect("创建输出目录");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &tmp,
        );
        let request = ExtractRequest {
            source: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            targets: vec![ExtractTargetDto {
                stream: target.stream.clone(),
                type_index: target.type_index,
            }],
        };
        let request_dto = ToolRequestDto::Extract(request.clone());
        let plan = service
            .plan(ToolKind::Extract, request_dto.clone())
            .expect("extract 规划应成功");
        assert!(plan.errors.is_empty(), "{plan:?}");
        let expected_output = output_dir.join(suggest_output_name(&source, &target));
        assert!(!expected_output.exists());
        let core_command = build_extract_command(&source, &target, &expected_output)
            .expect("core 抽流命令应可构建");
        assert_eq!(plan.commands.len(), 1);
        assert_eq!(plan.commands[0].argv, core_command.argv);
        assert_eq!(plan.commands[0].display, core_command.display());
        assert_eq!(
            plan.commands[0].output.as_deref(),
            Some(expected_output.to_string_lossy().as_ref())
        );
        let planned = service
            .plan_tool(ToolKind::Extract, request_dto)
            .expect("内部规划应成功");
        assert_eq!(planned.feature, Some(FfmpegFeature::Extract));
        assert_eq!(planned.input, Some(source.clone()));
        assert_eq!(
            planned
                .extract
                .as_ref()
                .map(|extract| extract.source.clone()),
            Some(source.clone())
        );

        // 空源/缺失源/空目标/不存在输出目录：均返回中文阻断错误且不生成命令。
        let baseline = ExtractRequest {
            source: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            targets: vec![ExtractTargetDto {
                stream: target.stream.clone(),
                type_index: target.type_index,
            }],
        };
        let pure_cases = [
            (
                ExtractRequest {
                    source: "   ".to_owned(),
                    ..baseline.clone()
                },
                "请先选择媒体文件",
            ),
            (
                ExtractRequest {
                    targets: Vec::new(),
                    ..baseline.clone()
                },
                "请先勾选要提取的流",
            ),
        ];
        for (request, expected_error) in pure_cases {
            let plan = service
                .plan(ToolKind::Extract, ToolRequestDto::Extract(request))
                .expect("校验失败也返回计划");
            assert!(
                plan.errors
                    .iter()
                    .any(|error| error.contains(expected_error)),
                "期望错误「{expected_error}」，实际 {plan:?}"
            );
            assert!(plan.commands.is_empty());
        }
        // 文件存在性/输出目录属 prepare/run 校验（纯 plan 不读盘）。
        let prepared_cases = [
            (
                ExtractRequest {
                    source: dir.join("missing.mkv").to_string_lossy().into_owned(),
                    ..baseline.clone()
                },
                "请先打开存在的媒体文件",
            ),
            (
                ExtractRequest {
                    output_dir: dir.join("missing-dir").to_string_lossy().into_owned(),
                    ..baseline.clone()
                },
                "输出目录不存在",
            ),
        ];
        for (request, expected_error) in prepared_cases {
            let plan = service
                .plan_prepared(ToolKind::Extract, ToolRequestDto::Extract(request))
                .expect("校验失败也返回计划");
            assert!(
                plan.errors
                    .iter()
                    .any(|error| error.contains(expected_error)),
                "期望错误「{expected_error}」，实际 {plan:?}"
            );
            assert!(plan.commands.is_empty());
        }
        // 纯 plan 对不存在源/输出目录仍给出命令（证明不读盘）。
        let pure_missing = service
            .plan(
                ToolKind::Extract,
                ToolRequestDto::Extract(ExtractRequest {
                    source: dir.join("missing.mkv").to_string_lossy().into_owned(),
                    output_dir: dir.join("missing-dir").to_string_lossy().into_owned(),
                    targets: vec![ExtractTargetDto {
                        stream: target.stream.clone(),
                        type_index: target.type_index,
                    }],
                }),
            )
            .expect("纯规划应成功");
        assert!(
            pure_missing.errors.is_empty() && pure_missing.commands.len() == 1,
            "{pure_missing:?}"
        );

        // 数据流目标给出非阻断警告。
        let mut data_stream = target.stream.clone();
        data_stream.codec_type = "data".to_owned();
        data_stream.index = 42;
        let data_target = ExtractTarget {
            stream: data_stream,
            type_index: 0,
        };
        let plan = service
            .plan(
                ToolKind::Extract,
                ToolRequestDto::Extract(ExtractRequest {
                    source: source.to_string_lossy().into_owned(),
                    output_dir: output_dir.to_string_lossy().into_owned(),
                    targets: vec![ExtractTargetDto {
                        stream: data_target.stream.clone(),
                        type_index: 0,
                    }],
                }),
            )
            .expect("数据流规划应成功");
        assert!(plan.errors.is_empty(), "{plan:?}");
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.contains("数据流")),
            "应给出数据流警告：{plan:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_plan_whisper_matches_core_builder() {
        let dir = test_dir("plan-whisper");
        let tmp = dir.join("tmp");
        let tool_dir = dir.join("tool");
        write_probe_ffmpeg(&tool_dir, "9.0.0");
        write_executable(&tool_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
        let table =
            FeatureProgramsTable::all_same(tool_dir.join("ffmpeg"), tool_dir.join("ffprobe"));
        let service = service_with_table(table, None, &tmp);
        let input = dir.join("input.mkv");
        let model = dir.join("ggml-base.bin");
        let destination = dir.join("out.srt");
        std::fs::write(&input, b"input").expect("写输入");
        std::fs::write(&model, b"model").expect("写模型");
        let request = WhisperRequest {
            input: input.to_string_lossy().into_owned(),
            model: model.to_string_lossy().into_owned(),
            destination: destination.to_string_lossy().into_owned(),
            language: WhisperLanguageDto::En,
            translate: true,
            queue: 8,
            gpu: WhisperGpuDto::Disabled,
            format: WhisperFormatDto::Text,
            max_len: 30,
            ..WhisperRequest::default()
        };
        let request_dto = ToolRequestDto::Whisper(request.clone());
        let plan = service
            .plan(ToolKind::Whisper, request_dto.clone())
            .expect("whisper 规划应成功");
        assert!(plan.errors.is_empty(), "{plan:?}");
        assert_eq!(plan.commands.len(), 1);
        let options = WhisperOptions {
            input: input.clone(),
            audio_stream: None,
            model: model.clone(),
            language: WhisperLanguage::En,
            translate: true,
            queue: 8,
            gpu: ffmpegfreeui_rs_core::tools::whisper::WhisperGpu::Disabled,
            destination: destination.clone(),
            format: WhisperFormat::Text,
            max_len: 30,
            vad_model: None,
            vad_threshold: Some(0.5),
            vad_min_speech_duration: Some(0.1),
            vad_min_silence_duration: Some(0.5),
        };
        let filters: HashSet<String> = ["whisper".to_owned()].into_iter().collect();
        let core_command =
            ffmpegfreeui_rs_core::tools::whisper::build_whisper_command(&options, &filters)
                .expect("core Whisper 命令应可构建");
        assert_eq!(plan.commands[0].argv, core_command.argv);
        assert_eq!(plan.commands[0].display, core_command.display());
        assert_eq!(
            plan.commands[0].output.as_deref(),
            Some(destination.to_string_lossy().as_ref())
        );
        assert_eq!(plan.name, "Whisper 生成字幕 out");
        let planned = service
            .plan_tool(ToolKind::Whisper, request_dto)
            .expect("内部规划应成功");
        assert!(planned.is_ok());
        assert_eq!(planned.feature, Some(FfmpegFeature::PrimaryEncode));
        assert_eq!(planned.input, Some(input.clone()));
        assert!(planned.allow_auto_start, "Whisper 默认参与自动调度");

        // 输入不存在：纯 plan 不读盘（仍生成命令）；prepare 校验并阻断。
        let missing = WhisperRequest {
            input: dir.join("missing.mkv").to_string_lossy().into_owned(),
            ..request.clone()
        };
        let pure = service
            .plan(ToolKind::Whisper, ToolRequestDto::Whisper(missing.clone()))
            .expect("纯规划不读盘");
        assert!(
            pure.errors.is_empty() && pure.commands.len() == 1,
            "纯规划不应检查输入文件存在性：{pure:?}"
        );
        let plan = service
            .plan_prepared(ToolKind::Whisper, ToolRequestDto::Whisper(missing))
            .expect("校验失败也返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("输入文件不存在")),
            "{plan:?}"
        );
        assert!(plan.commands.is_empty());

        // 当前 ffmpeg 缺 whisper 滤镜时阻断并给出中文原因。
        let no_whisper_dir = dir.join("no-whisper");
        let script = r#"#!/bin/sh
case "$*" in
  *-version*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... libvmaf VV->V VMAF\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\nvaapi\n' ;;
  *-formats*) printf 'Formats:\n DE matroska\n' ;;
  *) exit 0 ;;
esac
"#;
        write_executable(&no_whisper_dir.join("ffmpeg"), script.as_bytes());
        write_executable(&no_whisper_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
        let no_whisper = service_with_table(
            FeatureProgramsTable::all_same(
                no_whisper_dir.join("ffmpeg"),
                no_whisper_dir.join("ffprobe"),
            ),
            None,
            &tmp,
        );
        // 纯 plan 不探测能力（按具备 whisper 滤镜生成命令）；prepare/run 校验真实滤镜。
        let pure = no_whisper
            .plan(ToolKind::Whisper, ToolRequestDto::Whisper(request.clone()))
            .expect("纯规划不探测能力");
        assert!(
            pure.errors.is_empty() && pure.commands.len() == 1,
            "纯规划不应触发能力探测：{pure:?}"
        );
        let plan = no_whisper
            .plan_prepared(ToolKind::Whisper, ToolRequestDto::Whisper(request))
            .expect("缺滤镜也返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("缺少 whisper 滤镜")),
            "应给出缺滤镜错误：{plan:?}"
        );
        assert!(plan.commands.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_plan_quality_uses_injected_media_and_core_plan() {
        let dir = test_dir("plan-quality");
        let tmp = dir.join("tmp");
        let reference = dir.join("ref.mkv");
        let candidate = dir.join("dist.mkv");
        std::fs::write(&reference, b"ref").expect("写参考文件");
        std::fs::write(&candidate, b"dist").expect("写对比文件");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let ffprobe = dir.join("ffprobe");
        write_executable(
            &ffprobe,
            format!("#!/bin/sh\ncat '{}'\n", fixture.display()).as_bytes(),
        );
        let ffmpeg = dir.join("ffmpeg");
        write_executable(&ffmpeg, b"#!/bin/sh\nexit 0\n");
        let service = service_with_paths(
            &FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay: None,
            },
            &tmp,
        );
        let media = load_media_fixture("tools_quality_media.json");
        // 纯规划：媒体信息由请求注入（不探测）；参考/对比路径即使不存在也仅由 prepare 校验。
        let request = QualityRequest {
            reference: reference.to_string_lossy().into_owned(),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidateRequest {
                path: candidate.to_string_lossy().into_owned(),
                media: Some(media),
            }],
            metrics: vec![QualityMetricDto::Psnr],
            ..QualityRequest::default()
        };
        let request_dto = ToolRequestDto::Quality(request.clone());
        let plan = service
            .plan(ToolKind::Quality, request_dto.clone())
            .expect("quality 规划应成功");
        assert!(plan.errors.is_empty(), "{plan:?}");
        assert_eq!(plan.commands.len(), 1);
        assert_eq!(plan.commands[0].program, ToolProgramDto::Ffmpeg);
        let planned = service
            .plan_tool(ToolKind::Quality, request_dto.clone())
            .expect("内部规划应成功");
        let quality_plan = planned.quality.as_ref().expect("应含质量规划");
        assert_eq!(quality_plan.job.reference, reference);
        assert_eq!(quality_plan.job.candidates.len(), 1);
        assert!(
            quality_plan.job.reference_media.is_some(),
            "纯规划使用请求注入的参考媒体信息（不探测）"
        );
        assert!(
            quality_plan.job.candidates[0].media.is_some(),
            "纯规划使用请求注入的对比媒体信息（不探测）"
        );
        let core_commands = quality::plan_jobs(&quality_plan.job).expect("core 规划应成功");
        assert_eq!(
            quality_plan.commands[0].command.argv,
            core_commands[0].command.argv
        );
        assert_eq!(
            quality_plan.commands[0].command.display(),
            core_commands[0].command.display()
        );
        assert_eq!(planned.feature, Some(FfmpegFeature::Quality));
        assert_eq!(planned.input, Some(reference.clone()));

        // 纯规划不校验文件存在性（原视频不存在也生成命令）。
        let nonexistent_media = QualityRequest {
            reference: dir.join("missing.mkv").to_string_lossy().into_owned(),
            ..request.clone()
        };
        let pure = service
            .plan(
                ToolKind::Quality,
                ToolRequestDto::Quality(nonexistent_media),
            )
            .expect("纯规划不读盘");
        assert!(
            pure.errors.is_empty() && pure.commands.len() == 1,
            "纯规划不应检查原视频存在性：{pure:?}"
        );

        // prepare/run：缺失媒体信息经注入的 Quality ffprobe 探测并回填；媒体已提供但不存在的
        // 参考视频被阻断。
        let probe_request = QualityRequest {
            reference: reference.to_string_lossy().into_owned(),
            candidates: vec![QualityCandidateRequest {
                path: candidate.to_string_lossy().into_owned(),
                media: None,
            }],
            metrics: vec![QualityMetricDto::Psnr],
            ..QualityRequest::default()
        };
        let prepared = service
            .plan_tool_prepared(
                ToolKind::Quality,
                ToolRequestDto::Quality(probe_request.clone()),
            )
            .expect("prepare 规划应成功");
        assert!(prepared.errors.is_empty(), "{:?}", prepared.errors);
        let prepared_quality = prepared.quality.as_ref().expect("应含质量规划");
        assert!(
            prepared_quality.job.reference_media.is_some(),
            "prepare 应探测并回填参考媒体信息"
        );
        assert!(
            prepared_quality.job.candidates[0].media.is_some(),
            "prepare 应探测并回填对比媒体信息"
        );
        assert_eq!(prepared.commands.len(), 1);
        let prepared_dto = service
            .plan_prepared(
                ToolKind::Quality,
                ToolRequestDto::Quality(probe_request.clone()),
            )
            .expect("plan_prepared 应成功");
        assert!(prepared_dto.errors.is_empty(), "{prepared_dto:?}");
        assert_eq!(prepared_dto.commands.len(), 1);

        let pure_cases = [
            (
                QualityRequest {
                    reference: "   ".to_owned(),
                    ..request.clone()
                },
                "请先选择原视频",
            ),
            (
                QualityRequest {
                    candidates: Vec::new(),
                    ..request.clone()
                },
                "请先添加对比文件",
            ),
            (
                QualityRequest {
                    metrics: Vec::new(),
                    ..request.clone()
                },
                "请至少选择一个评测项目",
            ),
        ];
        for (request, expected_error) in pure_cases {
            let plan = service
                .plan(ToolKind::Quality, ToolRequestDto::Quality(request))
                .expect("校验失败也返回计划");
            assert!(
                plan.errors
                    .iter()
                    .any(|error| error.contains(expected_error)),
                "期望错误「{expected_error}」，实际 {plan:?}"
            );
            assert!(plan.commands.is_empty());
        }
        // 参考视频不存在：prepare 阻断（纯规划不检查）。
        let missing_reference = QualityRequest {
            reference: dir.join("missing.mkv").to_string_lossy().into_owned(),
            ..request.clone()
        };
        let plan = service
            .plan_prepared(
                ToolKind::Quality,
                ToolRequestDto::Quality(missing_reference),
            )
            .expect("校验失败也返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("原视频文件不存在")),
            "{plan:?}"
        );
        assert!(plan.commands.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    fn quality_job(
        stats_dir: &Path,
        metrics: Vec<QualityMetric>,
        model: Option<quality::VmafModel>,
        vmaf_cuda: bool,
        pool: VmafPool,
    ) -> QualityJob {
        let media = load_media_fixture("tools_quality_media.json");
        QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics,
            model,
            subsample: 1,
            pool,
            start: 0.0,
            duration: Some(1.0),
            stats_dir: stats_dir.to_path_buf(),
            threads: Some(1),
            vmaf_cuda,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        }
    }

    fn service_with_fake_ffmpeg(
        dir: &Path,
        ffmpeg_body: &str,
        ffprobe_body: &str,
    ) -> (Arc<ToolService>, RecordingSink) {
        service_with_fake_ffmpeg_and_resources(
            dir,
            ffmpeg_body,
            ffprobe_body,
            FakeResources::ample(),
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        )
    }

    fn service_with_fake_ffmpeg_and_resources(
        dir: &Path,
        ffmpeg_body: &str,
        ffprobe_body: &str,
        resources: FakeResources,
        budget_refresh: Duration,
        resource_poll: Duration,
    ) -> (Arc<ToolService>, RecordingSink) {
        let ffmpeg = dir.join("ffmpeg");
        let ffprobe = dir.join("ffprobe");
        write_executable(&ffmpeg, ffmpeg_body.as_bytes());
        write_executable(&ffprobe, ffprobe_body.as_bytes());
        let service = service_with_quality_resources(
            &FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay: None,
            },
            &dir.join("tmp"),
            resources,
            budget_refresh,
            resource_poll,
        );
        (service, RecordingSink::default())
    }

    #[test]
    fn extract_run_completes_and_reports_outputs_with_fake_runner() {
        let dir = test_dir("extract-run");
        let script = r#"#!/bin/sh
for arg in "$@"; do out="$arg"; done
case "$out" in
  -*) exit 0 ;;
esac
printf 'frame= 10 time=00:00:01.00 bitrate=1.0kbits/s\r' >&2
: > "$out"
exit 0
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, script, "#!/bin/sh\nexit 1\n");
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output.clone()),
        );
        let recorder_handle = recorder.clone();
        let sink: Arc<dyn ExtractSink> = Arc::new(recorder);
        let run_id = service
            .start_extract(dir.join("source.mkv"), vec![command], 2.0, Some(sink))
            .expect("应启动抽流");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(dto.tool, ToolKind::Extract);
        assert_eq!(
            dto.outputs,
            vec![output.to_string_lossy().into_owned()],
            "Completed 应报告输出文件"
        );
        assert!(dto.error.is_none());
        assert!(output.is_file(), "假 ffmpeg 应创建输出文件");
        assert!(recorder_handle.has_event("extract_begin:1"));
        assert!(recorder_handle.has_event("extract_begin_stream:0:"));
        assert!(recorder_handle.has_event("extract_finish_stream:1"));
        assert!(recorder_handle.has_event("extract_finish:false"));
        assert!(!recorder_handle.has_event("extract_fail:"));
        match service.run_status(&run_id).map(|dto| dto.state) {
            Some(ApiRunState::Completed) => {}
            other => panic!("运行状态应为 Completed：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_run_stops_child_and_marks_cancelled() {
        let dir = test_dir("extract-cancel");
        let pid_file = dir.join("child.pid");
        let script = format!(
            r#"#!/bin/sh
for arg in "$@"; do out="$arg"; done
case "$out" in
  -*) exit 0 ;;
esac
echo $$ > '{}'
exec sleep 10
"#,
            pid_file.display()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output.clone()),
        );
        let recorder_handle = recorder.clone();
        let sink: Arc<dyn ExtractSink> = Arc::new(recorder);
        let run_id = service
            .start_extract(dir.join("source.mkv"), vec![command], 2.0, Some(sink))
            .expect("应启动抽流");
        let pid = wait_pid_file(&pid_file);
        assert!(
            Path::new(&format!("/proc/{pid}")).exists(),
            "取消前子进程应存活"
        );
        let cancel_at = Instant::now();
        assert!(service.cancel_run(&run_id), "运行中取消应返回 true");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Cancelled, "{dto:?}");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "取消应及时结束（实际 {:?}）",
            cancel_at.elapsed()
        );
        assert!(
            recorder_handle.has_event("extract_finish:true"),
            "取消应通知镜像 finish(true)"
        );
        assert!(!recorder_handle.has_event("extract_fail:"));
        wait_proc_gone(pid);
        assert!(
            !service.cancel_run(&run_id),
            "已取消的运行再次取消应返回 false"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_cancel_after_completion_returns_false() {
        let dir = test_dir("extract-done-cancel");
        let script = r#"#!/bin/sh
for arg in "$@"; do out="$arg"; done
case "$out" in
  -*) exit 0 ;;
esac
: > "$out"
exit 0
"#;
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, script, "#!/bin/sh\nexit 1\n");
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output.clone()),
        );
        let run_id = service
            .start_extract(dir.join("source.mkv"), vec![command], 1.0, None)
            .expect("应启动抽流");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert!(!service.cancel_run(&run_id), "已完成运行取消应返回 false");
        assert_eq!(
            service.run_status(&run_id).map(|dto| dto.state),
            Some(ApiRunState::Completed)
        );
        assert!(
            service
                .run_status(&"run-does-not-exist".to_owned())
                .is_none()
        );
        assert!(!service.cancel_run(&"run-does-not-exist".to_owned()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bitrate_runner_probes_streams_and_sets_result() {
        let dir = test_dir("bitrate-run");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_bitrate_media.json");
        let ffprobe_script = format!(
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
        let (service, recorder) =
            service_with_fake_ffmpeg(&dir, "#!/bin/sh\nexit 0\n", &ffprobe_script);
        let recorder_handle = recorder.clone();
        let sink: Arc<dyn BitrateSink> = Arc::new(recorder);
        let run_id = service
            .start_bitrate(
                vec![BitrateInput {
                    path: PathBuf::from("/videos/sample.mkv"),
                    selection: String::new(),
                }],
                BitratePrecision::PerSecond,
                BitrateView::Both,
                Some(sink),
            )
            .expect("应启动比特率分析");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(dto.tool, ToolKind::Bitrate);
        assert!(dto.outputs.is_empty(), "比特率分析不产生输出文件");
        assert!(recorder_handle.has_event("bitrate_begin"));
        assert!(recorder_handle.has_event("bitrate_begin_file:0"));
        let streams = recorder_handle.0.bitrate_streams.lock().unwrap().clone();
        assert_eq!(streams.len(), 1, "{streams:?}");
        assert_eq!(streams[0].0, 0);
        assert_eq!(streams[0].1, "v:0, a:0");
        assert!(!streams[0].2.is_empty(), "应写入可用流");
        assert!(streams[0].3 > 0.0, "应写入时长");
        let results = recorder_handle.0.bitrate_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, 0);
        assert!(!results[0].1.points.is_empty());
        // 终态 DTO 仅摘要；完整点经 ToolService 分页接口读取（供 Web 路由接线）。
        let summary = dto.bitrate.as_ref().expect("终态应带逐文件摘要").files[0]
            .analysis
            .as_ref()
            .expect("成功文件应带分析摘要");
        assert!(summary.point_count > 0);
        let page = service
            .bitrate_points_page(&run_id, 0, 0, 8_192)
            .expect("终态点数分页");
        assert_eq!(page.total, summary.point_count);
        assert_eq!(page.points.len(), summary.point_count);
        assert_eq!(
            *recorder_handle.0.bitrate_finished.lock().unwrap(),
            Some(false)
        );
        assert!(recorder_handle.0.bitrate_errors.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn probe_skip_prelude() -> &'static str {
        r#"case " $* " in *" -filters "*|*" -version "*|*" -encoders "*|*" -hwaccels "*|*" -formats "*|*" -h "*) exit 0 ;; esac
"#
    }

    #[test]
    fn quality_runner_updates_shared_state_and_parses_stats() {
        let dir = test_dir("quality-psnr");
        let script = format!(
            "#!/bin/sh\n{}for arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*)\n      file=\"${{arg#*stats_file=}}\"\n      file=\"${{file%%:*}}\"\n      printf 'n:1 psnr_avg:40.000000\\nn:2 psnr_avg:42.000000\\n' > \"$file\"\n      ;;\n  esac\ndone\nprintf 'average:41.000000\\n' >&2\nexit 0\n",
            probe_skip_prelude()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Psnr],
            None,
            false,
            VmafPool::Mean,
        );
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].1, QualityMetric::Psnr);
        assert_eq!(results[0].2.summary, Some(41.0));
        assert_eq!(results[0].2.frames, vec![(0, 40.0), (1, 42.0)]);
        assert_eq!(
            *handle.0.quality_finish.lock().unwrap(),
            Some((false, None))
        );
        assert!(handle.0.quality_failures.lock().unwrap().is_empty());
        let begin = handle
            .0
            .quality_begin
            .lock()
            .unwrap()
            .clone()
            .expect("应收到 begin");
        assert_eq!(begin.reference, "/videos/ref.mkv");
        assert_eq!(begin.candidates, vec!["/videos/dist.mkv".to_owned()]);
        assert_eq!(begin.metrics, vec![QualityMetric::Psnr]);
        assert_eq!(begin.note, "test");
        assert!(!begin.preserve_existing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_publishes_live_frames_before_finish_and_keeps_final_summary() {
        let dir = test_dir("quality-live");
        let script = format!(
            "#!/bin/sh\n{}file=\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*) file=\"${{arg#*stats_file=}}\"; file=\"${{file%%:*}}\" ;;\n  esac\ndone\nprintf 'n:1 psnr_avg:40.000000\\nn:2 psnr_avg:42.000000\\n' > \"$file\"\nsleep 1\nprintf 'n:3 psnr_avg:44.000000\\n' >> \"$file\"\nprintf 'average:42.500000\\n' >&2\nexit 0\n",
            probe_skip_prelude()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Psnr],
            None,
            false,
            VmafPool::Mean,
        );
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let mut live_before_finish = None;
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let dto = service.run_status(&run_id).expect("运行状态应存在");
            if dto.state == ApiRunState::Running
                && handle.0.quality_results.lock().unwrap().is_empty()
                && let Some((_, _, frames)) = handle.0.live_appends.lock().unwrap().first().cloned()
                && frames.len() >= 2
            {
                live_before_finish = Some(frames);
            }
            if dto.state != ApiRunState::Running || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let live = live_before_finish
            .unwrap_or_else(|| panic!("进程结束前应已发布至少两帧实时数据：{dto:?}"));
        assert_eq!(
            live,
            vec![(0, 40.0), (1, 42.0)],
            "首屏实时帧应来自已写完的 stats 行"
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].2.summary,
            Some(42.5),
            "最终汇总以完成后的 stderr 为准"
        );
        assert_eq!(
            results[0].2.frames,
            vec![(0, 40.0), (1, 42.0), (2, 44.0)],
            "最终逐帧数据应完整"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_cancel_preserves_live_frames_and_remains_summary_free() {
        let dir = test_dir("quality-cancel");
        let script = format!(
            "#!/bin/sh\n{}file=\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*) file=\"${{arg#*stats_file=}}\"; file=\"${{file%%:*}}\" ;;\n  esac\ndone\nprintf 'n:1 psnr_avg:38.000000\\nn:2 psnr_avg:39.500000\\n' > \"$file\"\nexec sleep 10\n",
            probe_skip_prelude()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Psnr],
            None,
            false,
            VmafPool::Mean,
        );
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let got_live = wait_until(
            || {
                handle
                    .0
                    .live_appends
                    .lock()
                    .unwrap()
                    .first()
                    .is_some_and(|(_, _, frames)| frames.len() >= 2)
            },
            Duration::from_secs(3),
        );
        assert!(got_live, "取消前应已发布两帧实时数据");
        let frames_before = handle.0.live_appends.lock().unwrap().clone();
        assert_eq!(frames_before[0].2, vec![(0, 38.0), (1, 39.5)]);
        let cancel_at = Instant::now();
        assert!(service.cancel_run(&run_id), "运行中取消应返回 true");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Cancelled, "{dto:?}");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "取消应及时结束（实际 {:?}）",
            cancel_at.elapsed()
        );
        assert_eq!(*handle.0.quality_finish.lock().unwrap(), Some((true, None)));
        assert!(
            handle.0.quality_results.lock().unwrap().is_empty(),
            "取消不得产生汇总结果"
        );
        assert!(
            !handle
                .0
                .quality_cancelled_metrics
                .lock()
                .unwrap()
                .is_empty(),
            "取消应标记当前指标为已取消"
        );
        assert!(
            !handle.0.live_appends.lock().unwrap().is_empty(),
            "取消应保留已读到的部分逐帧数据"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_failure_without_fallback_preserves_live_frames() {
        let dir = test_dir("quality-failure");
        let script = format!(
            "#!/bin/sh\n{}file=\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*) file=\"${{arg#*stats_file=}}\"; file=\"${{file%%:*}}\" ;;\n  esac\ndone\nprintf 'n:1 psnr_avg:36.500000\\nn:2 psnr_avg:37.500000\\n' > \"$file\"\necho 'synthetic decode failure' >&2\nexit 1\n",
            probe_skip_prelude()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Psnr],
            None,
            false,
            VmafPool::Mean,
        );
        let mut commands = quality::plan_jobs(&job).expect("规划命令");
        commands[0].fallback = None;
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(
            *handle.0.quality_finish.lock().unwrap(),
            Some((false, None))
        );
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].1, QualityMetric::Psnr);
        assert!(
            failures[0].2.contains("synthetic decode failure"),
            "{failures:?}"
        );
        assert!(handle.0.quality_results.lock().unwrap().is_empty());
        assert!(
            handle
                .0
                .live_appends
                .lock()
                .unwrap()
                .iter()
                .any(|(_, _, frames)| { frames == &vec![(0, 36.5), (1, 37.5)] }),
            "失败项应保留已读到的部分逐帧数据供图表/导出使用"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_retries_software_decode_after_hwaccel_failure() {
        let dir = test_dir("quality-fallback");
        let invocations = dir.join("invocations.log");
        let script = format!(
            "#!/bin/sh\n{}printf '%s\\n' \"$*\" >> '{}'\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*)\n      file=\"${{arg#*stats_file=}}\"\n      file=\"${{file%%:*}}\"\n      printf 'n:1 psnr_avg:40.000000\\n' > \"$file\"\n      ;;\n  esac\ndone\ncase \" $* \" in\n  *\" -hwaccel auto \"*)\n    echo 'hardware decode failed' >&2\n    exit 1\n    ;;\nesac\nprintf 'average:41.000000\\n' >&2\nexit 0\n",
            probe_skip_prelude(),
            invocations.display()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Psnr],
            None,
            false,
            VmafPool::Mean,
        );
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].2.summary, Some(41.0));
        assert!(
            handle
                .0
                .quality_logs
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == "硬解失败，回退软件解码"),
            "日志应说明硬解失败回退：{:?}",
            handle.0.quality_logs.lock().unwrap()
        );
        let invocations_text = std::fs::read_to_string(&invocations).expect("读取调用记录");
        let calls: Vec<&str> = invocations_text
            .lines()
            .filter(|line| line.contains("-lavfi"))
            .collect();
        assert_eq!(
            calls.len(),
            2,
            "应先硬解失败再软件重试一次：{invocations_text}"
        );
        assert!(calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_cuda_vmaf_falls_back_to_software_decode() {
        let dir = test_dir("quality-cuda");
        let invocations = dir.join("invocations.log");
        let script = format!(
            "#!/bin/sh\n{}printf '%s\\n' \"$*\" >> '{}'\ncase \" $* \" in\n  *\" -hwaccel cuda \"*)\n    for arg in \"$@\"; do\n      case \"$arg\" in\n        *log_path=*)\n          file=\"${{arg#*log_path=}}\"\n          file=\"${{file%%:*}}\"\n          printf '{{\"version\":\"3.0.0\",\"frames\":[{{\"frameNum\":0,\"metrics\":{{\"vmaf\":12.5}}}}],\"pooled_metrics\":{{\"vmaf\":{{\"mean\":12.5}}}}}}' > \"$file\"\n          ;;\n      esac\n    done\n    sleep 0.8\n    echo 'CUDA hardware decode failed' >&2\n    exit 1\n    ;;\nesac\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *log_path=*)\n      file=\"${{arg#*log_path=}}\"\n      file=\"${{file%%:*}}\"\n      printf '{{\"frames\":[{{\"frameNum\":0,\"metrics\":{{\"vmaf\":90.0}}}},{{\"frameNum\":1,\"metrics\":{{\"vmaf\":91.0}}}}],\"pooled_metrics\":{{\"vmaf\":{{\"mean\":90.5}}}}}}' > \"$file\"\n      ;;\n  esac\ndone\nexit 0\n",
            probe_skip_prelude(),
            invocations.display()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Vmaf],
            None,
            true,
            VmafPool::Mean,
        );
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let mut saw_old_live = false;
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let dto = service.run_status(&run_id).expect("运行状态应存在");
            if dto.state == ApiRunState::Running
                && handle
                    .0
                    .live_replaces
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, _, frames)| {
                        frames.iter().any(|(_, value)| (*value - 12.5).abs() < 1e-9)
                    })
            {
                saw_old_live = true;
            }
            if dto.state != ApiRunState::Running || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert!(saw_old_live, "CUDA 失败尝试运行中应先发布过旧的逐帧数据");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].2.summary, Some(90.5));
        assert_eq!(results[0].2.frames, vec![(0, 90.0), (1, 91.0)]);
        assert!(
            !handle.0.quality_resets.lock().unwrap().is_empty(),
            "回退前应清空旧尝试的实时帧"
        );
        assert!(
            handle
                .0
                .quality_logs
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == "硬解失败，回退软件解码"),
            "日志应说明硬解失败回退：{:?}",
            handle.0.quality_logs.lock().unwrap()
        );
        let invocations_text = std::fs::read_to_string(&invocations).expect("读取调用记录");
        let calls: Vec<&str> = invocations_text
            .lines()
            .filter(|line| line.contains("-lavfi"))
            .collect();
        assert_eq!(
            calls.len(),
            2,
            "应先 CUDA 硬解失败再软件重试一次：{invocations_text}"
        );
        assert!(calls[0].contains("-hwaccel cuda"), "{}", calls[0]);
        assert!(calls[0].contains("libvmaf_cuda="), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        assert!(calls[1].contains("libvmaf="), "{}", calls[1]);
        assert!(!calls[1].contains("libvmaf_cuda"), "{}", calls[1]);
        assert!(!calls[1].contains("scale_cuda"), "{}", calls[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_uses_selected_vmaf_pool_like_3fui() {
        let dir = test_dir("quality-pool");
        let script = format!(
            "#!/bin/sh\n{}for arg in \"$@\"; do\n  case \"$arg\" in\n    *log_path=*)\n      file=\"${{arg#*log_path=}}\"\n      file=\"${{file%%:*}}\"\n      printf '{{\"frames\":[],\"pooled_metrics\":{{\"vmaf\":{{\"mean\":90.5,\"harmonic_mean\":85.25,\"min\":70.0}}}}}}' > \"$file\"\n      ;;\n  esac\ndone\nexit 0\n",
            probe_skip_prelude()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Vmaf],
            None,
            false,
            VmafPool::Min,
        );
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, QualityMetric::Vmaf);
        assert_eq!(results[0].2.summary, Some(70.0), "汇总值应取所选 Min pool");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_isolates_prefailed_vmaf_and_keeps_other_metrics() {
        let dir = test_dir("quality-prefail");
        let invocations = dir.join("invocations.log");
        let script = format!(
            "#!/bin/sh\n{}printf '%s\\n' \"$*\" >> '{}'\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*)\n      file=\"${{arg#*stats_file=}}\"\n      file=\"${{file%%:*}}\"\n      printf 'n:1 psnr_avg:40.000000\\nn:2 psnr_avg:42.000000\\n' > \"$file\"\n      ;;\n  esac\ndone\nprintf 'average:41.000000\\n' >&2\nexit 0\n",
            probe_skip_prelude(),
            invocations.display()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = quality_job(
            &stats_dir,
            vec![QualityMetric::Psnr, QualityMetric::Vmaf],
            Some(quality::VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h")),
            false,
            VmafPool::Mean,
        );
        let commands = quality::plan_jobs(&job).expect("规划命令");
        assert_eq!(commands.len(), 2);
        assert_eq!(
            commands
                .iter()
                .find(|command| command.metric == QualityMetric::Vmaf)
                .and_then(|command| command.prefailed.as_deref()),
            Some(VMAF_NON_HDR_ERROR)
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交质量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "PSNR 应照常完成：{results:?}");
        assert_eq!(results[0].1, QualityMetric::Psnr);
        assert_eq!(results[0].2.summary, Some(41.0));
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].1, QualityMetric::Vmaf);
        assert_eq!(failures[0].2, VMAF_NON_HDR_ERROR);
        assert!(
            handle
                .0
                .quality_logs
                .lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("非HDR，HDR模型但是是非HDR源")),
            "日志应使用统一失败文案：{:?}",
            handle.0.quality_logs.lock().unwrap()
        );
        let invocations_text = std::fs::read_to_string(&invocations).expect("读取调用记录");
        let calls: Vec<&str> = invocations_text
            .lines()
            .filter(|line| line.contains("-lavfi"))
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "预失败 VMAF 不得启动 FFmpeg：{invocations_text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // VMAF 模型扫描 / 模型检查 / 媒体流选择器探测
    // ------------------------------------------------------------------

    #[test]
    fn vmaf_models_are_scanned_from_ffmpeg_binary_in_background() {
        let dir = test_dir("vmaf-scan");
        let ffmpeg = dir.join("ffmpeg");
        let ffprobe = dir.join("ffprobe");
        std::fs::write(
            &ffmpeg,
            b"\x00vmaf_v0.6.1\x00vmaf_v1.0.16_3d0h\x00hdr_vmaf_v1.1.8_3d0h\x00",
        )
        .expect("写假 ffmpeg");
        std::fs::write(&ffprobe, b"#!/bin/sh\n").expect("写假 ffprobe");
        let service = service_with_paths(
            &FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay: None,
            },
            &dir.join("tmp"),
        );
        let mut models = Vec::new();
        let found = wait_until(
            || {
                models = service.vmaf_model_names();
                !models.is_empty()
            },
            Duration::from_secs(3),
        );
        assert!(
            found && models.iter().any(|model| model == "vmaf_v1.0.16_3d0h"),
            "应从 ffmpeg 二进制扫描到 V1 模型：{models:?}"
        );
        assert!(
            models.iter().any(|model| model == "hdr_vmaf_v1.1.8_3d0h"),
            "应扫描到 HDR 模型：{models:?}"
        );
        assert_eq!(
            service.vmaf_model_scan_error().as_deref(),
            Some("无法运行 FFmpeg 滤镜查询（ffmpeg 不可执行）"),
            "不可执行的 ffmpeg 应记录 3FUI 滤镜查询错误"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn vmaf_check_script(validation_body: &str) -> String {
        format!(
            r#"#!/bin/sh
# vmaf_v0.6.1
case " $* " in
  *" -filters "*) printf 'Filters:\n ... libvmaf VV->V VMAF\n'; exit 0 ;;
  *" -version "*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers"; exit 0 ;;
  *" -encoders "*) printf 'Encoders:\n V..... libx264 H.264\n'; exit 0 ;;
  *" -hwaccels "*) printf 'Hardware acceleration methods:\nvaapi\n'; exit 0 ;;
  *" -formats "*) printf 'Formats:\n DE matroska\n'; exit 0 ;;
  *" -filter_complex "*) {validation_body} ;;
esac
exit 0
"#
        )
    }

    #[test]
    fn vmaf_model_check_completes_and_reports_other_models() {
        let dir = test_dir("vmaf-check-ok");
        let script = vmaf_check_script("exit 0");
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let state = service.start_vmaf_model_check().expect("应启动模型检查");
        let finished = wait_until(|| state.snapshot().finished, Duration::from_secs(5));
        let snapshot = state.snapshot();
        assert!(finished, "模型检查应在超时前完成：{snapshot:?}");
        assert_eq!(snapshot.error, None, "{snapshot:?}");
        assert_eq!(snapshot.total, 1, "{snapshot:?}");
        assert_eq!(snapshot.checked, 1, "{snapshot:?}");
        assert_eq!(snapshot.other_models, vec!["vmaf_v0.6.1".to_owned()]);
        assert!(!snapshot.cancelled);
        assert!(
            service
                .vmaf_model_names()
                .iter()
                .any(|model| model == "vmaf_v0.6.1"),
            "模型检查完成后的扫描结果应写入共享 FfmpegService 缓存"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vmaf_model_check_reports_filter_query_error() {
        let dir = test_dir("vmaf-check-error");
        let script = r#"#!/bin/sh
case " $* " in
  *" -filters "*) printf 'Filters:\n T. scale V->V x\n'; exit 0 ;;
  *" -version "*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers"; exit 0 ;;
  *" -encoders "*) printf 'Encoders:\n V..... libx264 H.264\n'; exit 0 ;;
  *" -hwaccels "*) printf 'Hardware acceleration methods:\nvaapi\n'; exit 0 ;;
  *" -formats "*) printf 'Formats:\n DE matroska\n'; exit 0 ;;
esac
exit 0
"#;
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, script, "#!/bin/sh\nexit 1\n");
        let state = service.start_vmaf_model_check().expect("应启动模型检查");
        let finished = wait_until(|| state.snapshot().finished, Duration::from_secs(5));
        let snapshot = state.snapshot();
        assert!(finished, "模型检查应在超时前完成：{snapshot:?}");
        assert_eq!(
            snapshot.error.as_deref(),
            Some("当前 FFmpeg 不支持 libvmaf 滤镜")
        );
        assert!(snapshot.other_models.is_empty());
        assert_eq!(
            service.vmaf_model_scan_error().as_deref(),
            Some("当前 FFmpeg 不支持 libvmaf 滤镜"),
            "滤镜查询错误应写入共享 FfmpegService 缓存"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_vmaf_model_check_stops_validation_child() {
        let dir = test_dir("vmaf-check-cancel");
        let pid_file = dir.join("child.pid");
        let validation = format!("echo $$ > '{}'\nexec sleep 10", pid_file.display());
        let script = vmaf_check_script(&validation);
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let state = service.start_vmaf_model_check().expect("应启动模型检查");
        let pid = wait_pid_file(&pid_file);
        assert!(
            Path::new(&format!("/proc/{pid}")).exists(),
            "取消前验证子进程应存活"
        );
        let cancel_at = Instant::now();
        service.cancel_vmaf_model_check();
        let finished = wait_until(|| state.snapshot().finished, Duration::from_secs(3));
        let snapshot = state.snapshot();
        assert!(finished, "取消应及时结束：{snapshot:?}");
        assert!(snapshot.cancelled, "{snapshot:?}");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "取消应及时结束（实际 {:?}）",
            cancel_at.elapsed()
        );
        assert!(snapshot.other_models.is_empty(), "取消不得追加其他模型");
        wait_proc_gone(pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 关闭路径必须等 VMAF 校验子进程终止后才返回，避免 SIGTERM 后残留 ffmpeg。
    #[test]
    fn shutdown_waits_for_vmaf_model_check_child_and_thread() {
        struct KillOnDrop(u32);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if Path::new(&format!("/proc/{}", self.0)).exists() {
                    let _ = std::process::Command::new("kill")
                        .args(["-KILL", &format!("-{}", self.0)])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }

        let dir = test_dir("vmaf-check-shutdown");
        let pid_file = dir.join("child.pid");
        let validation = format!("echo $$ > '{}'\nexec sleep 30", pid_file.display());
        let script = vmaf_check_script(&validation);
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let state = service.start_vmaf_model_check().expect("应启动模型检查");
        let pid = wait_pid_file(&pid_file);
        let _killer = KillOnDrop(pid);
        assert!(
            Path::new(&format!("/proc/{pid}")).exists(),
            "关闭前验证子进程应存活"
        );

        let started = Instant::now();
        service.shutdown();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown 应有界完成（实际 {elapsed:?}）"
        );
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "shutdown 返回时 VMAF 校验子进程 {pid} 不应仍存活（耗时 {elapsed:?}）"
        );
        let snapshot = state.snapshot();
        assert!(snapshot.finished, "关闭后检查应已收敛为结束：{snapshot:?}");
        assert!(snapshot.cancelled, "关闭应保留取消标记：{snapshot:?}");

        // 关闭幂等且不阻塞。
        let second = Instant::now();
        service.shutdown();
        assert!(
            second.elapsed() < Duration::from_millis(500),
            "重复 shutdown 应快速返回（实际 {:?}）",
            second.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 并发 `shutdown()` 与 `start_vmaf_model_check()`：活动槽与线程句柄在同一临界区发布，
    /// 关闭不会落在「线程已启动、活动槽未写入」的窗口；任意交错下最终关闭后不得残留校验子进程。
    #[test]
    fn concurrent_start_and_shutdown_leave_no_vmaf_validation_child() {
        struct KillOnDrop(u32);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                if Path::new(&format!("/proc/{}", self.0)).exists() {
                    let _ = std::process::Command::new("kill")
                        .args(["-KILL", &format!("-{}", self.0)])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }

        let dir = test_dir("vmaf-check-concurrent-shutdown");
        let pid_file = dir.join("child.pid");
        let validation = format!("echo $$ > '{}'\nexec sleep 30", pid_file.display());
        let script = vmaf_check_script(&validation);
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");

        for iteration in 0..20 {
            let _ = std::fs::remove_file(&pid_file);
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let start_barrier = Arc::clone(&barrier);
            let starter = {
                let service = Arc::clone(&service);
                std::thread::spawn(move || {
                    start_barrier.wait();
                    service.start_vmaf_model_check()
                })
            };
            barrier.wait();
            service.shutdown();
            let state = starter
                .join()
                .unwrap_or_else(|_| panic!("第 {iteration} 轮启动线程不应 panic"))
                .expect("应启动模型检查");
            // 首次 shutdown 可能先于 start 取得活动槽锁（合法交错）；再关闭一次覆盖后启动的检查。
            service.shutdown();
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                let _killer = KillOnDrop(pid);
                assert!(
                    !Path::new(&format!("/proc/{pid}")).exists(),
                    "第 {iteration} 轮并发关闭后 VMAF 校验子进程 {pid} 不应仍存活"
                );
            }
            let snapshot = state.snapshot();
            assert!(
                snapshot.finished && snapshot.cancelled,
                "第 {iteration} 轮关闭后检查应收敛为已取消/结束：{snapshot:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn stream_probe_success_parses_stderr_then_stdout() {
        let dir = test_dir("stream-ok");
        let ffprobe = r#"#!/bin/sh
printf 'Stream #0:0(eng): Video: h264 (High), yuv420p, 1280x720, 30 fps, 1500 kb/s\n' >&2
printf '    Metadata:\n      title           : 测试标题\n      encoder         : fake-encoder\n' >&1
exit 0
"#;
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, "#!/bin/sh\nexit 0\n", ffprobe);
        let state = service
            .start_stream_probe(FfmpegFeature::PrimaryEncode, dir.join("media.mkv"))
            .expect("启动探测");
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
        let dir = test_dir("stream-fail");
        let ffprobe = dir.join("ffprobe");
        write_executable(
            &ffprobe,
            b"#!/bin/sh\nprintf '\xe6\x9d\x83\xe9\x99\x90\xe4\xb8\x8d\xe8\xb6\xb3\n' >&2\nexit 9\n",
        );
        let ffmpeg = dir.join("ffmpeg");
        write_executable(&ffmpeg, b"#!/bin/sh\nexit 0\n");
        let service = service_with_paths(
            &FfmpegPaths {
                ffmpeg,
                ffprobe: ffprobe.clone(),
                ffplay: None,
            },
            &dir.join("tmp"),
        );
        let state = service
            .start_stream_probe(FfmpegFeature::PrimaryEncode, dir.join("media.mkv"))
            .expect("启动探测");
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::Error(_))
        });
        assert_eq!(
            snapshot,
            StreamProbeSnapshot::Error("读取媒体流失败：权限不足".to_owned())
        );

        write_executable(&ffprobe, b"#!/bin/sh\nexit 0\n");
        let state = service
            .start_stream_probe(FfmpegFeature::PrimaryEncode, dir.join("media.mkv"))
            .expect("启动探测");
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::EmptyOutput)
        });
        assert_eq!(snapshot, StreamProbeSnapshot::EmptyOutput);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_probe_timeout_kills_process_group() {
        let dir = test_dir("stream-timeout");
        let ffprobe = dir.join("ffprobe");
        let media = dir.join("media.mkv");
        write_executable(
            &ffprobe,
            b"#!/bin/sh\necho $$ > \"$2.pid\"\nsleep 60 &\necho $! > \"$2.child.pid\"\nprintf 'Stream #0:0: Video: h264, yuv420p, 1280x720, 30 fps\\n' >&2\nsleep 60\n",
        );
        let ffmpeg = dir.join("ffmpeg");
        write_executable(&ffmpeg, b"#!/bin/sh\nexit 0\n");
        let service = service_with_paths(
            &FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay: None,
            },
            &dir.join("tmp"),
        );
        let state = service
            .start_stream_probe_with_timeout(
                FfmpegFeature::PrimaryEncode,
                media.clone(),
                Duration::from_millis(250),
            )
            .expect("启动探测");
        let snapshot = wait_stream_snapshot(&state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::Error(_))
        });
        assert_eq!(
            snapshot,
            StreamProbeSnapshot::Error("读取媒体流超时".to_owned())
        );
        let pid = wait_pid_file(&media.with_extension("mkv.pid"));
        let child_pid = wait_pid_file(&media.with_extension("mkv.child.pid"));
        // 进程组内 leader 与 `sleep 60 &` 子进程都必须消失，证明无孤儿。
        wait_proc_gone(pid);
        wait_proc_gone(child_pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stream_probe_cancel_kills_process_group_and_service_drop_cancels() {
        let dir = test_dir("stream-cancel");
        let ffprobe = dir.join("ffprobe");
        let media = dir.join("media.mkv");
        write_executable(
            &ffprobe,
            b"#!/bin/sh\necho $$ > \"$2.pid\"\nsleep 60 &\necho $! > \"$2.child.pid\"\nsleep 60\n",
        );
        let ffmpeg = dir.join("ffmpeg");
        write_executable(&ffmpeg, b"#!/bin/sh\nexit 0\n");
        let service = service_with_paths(
            &FfmpegPaths {
                ffmpeg: ffmpeg.clone(),
                ffprobe: ffprobe.clone(),
                ffplay: None,
            },
            &dir.join("tmp"),
        );
        let state = service
            .start_stream_probe(FfmpegFeature::PrimaryEncode, media.clone())
            .expect("启动探测");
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
        let _ = std::fs::remove_file(&pid_path);
        let _ = std::fs::remove_file(&child_pid_path);
        let drop_state = service
            .start_stream_probe(FfmpegFeature::PrimaryEncode, media.clone())
            .expect("启动探测");
        let drop_pid = wait_pid_file(&pid_path);
        let drop_child_pid = wait_pid_file(&child_pid_path);
        drop(service);
        let snapshot = wait_stream_snapshot(&drop_state, |snapshot| {
            matches!(snapshot, StreamProbeSnapshot::Cancelled)
        });
        assert_eq!(snapshot, StreamProbeSnapshot::Cancelled);
        wait_proc_gone(drop_pid);
        wait_proc_gone(drop_child_pid);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn run_concat_enqueues_task_with_feature_and_returns_task_id() {
        let dir = test_dir("queue-run");
        let exe_dir = dir.join("exe");
        write_executable(&exe_dir.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
        write_executable(&exe_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
        let data = DataPaths::from_root(dir.join("data"));
        data.ensure_dirs().expect("创建数据目录");
        let mut settings = Settings::default();
        settings.queue.auto_start = false;
        let runtime = ServiceRuntime::start(ServiceConfig {
            data,
            settings: settings.clone(),
            exe_dir: exe_dir.clone(),
            output_roots: None,
        })
        .expect("启动服务运行时");
        let mut ffmpeg_service = FfmpegService::new(&settings.ffmpeg_versions, &exe_dir);
        let table = ffmpeg_service.feature_programs();
        ffmpeg_service.apply_feature_programs(table.clone());
        let service = ToolService::new(
            Some(runtime.queue().clone()),
            Arc::new(Mutex::new(ffmpeg_service)),
            table,
            runtime.event_bus(),
            dir.join("tmp"),
            ToolProcess::platform(),
        );
        let first = dir.join("a.mkv");
        let second = dir.join("b.mkv");
        std::fs::write(&first, b"a").expect("写测试输入");
        std::fs::write(&second, b"b").expect("写测试输入");
        let output = dir.join("out.mkv");
        let request = ConcatRequest {
            files: vec![
                first.to_string_lossy().into_owned(),
                second.to_string_lossy().into_owned(),
            ],
            output: output.to_string_lossy().into_owned(),
        };
        let response = service
            .run(ToolKind::Concat, ToolRequestDto::Concat(request.clone()))
            .expect("合并应入队成功");
        let ToolRunResponse::Task { task_id } = response else {
            panic!("合并应返回 task：{response:?}");
        };
        let snapshot = runtime.queue().snapshot();
        let task = snapshot
            .iter()
            .find(|task| task.id.as_str() == task_id)
            .unwrap_or_else(|| panic!("队列快照应含新任务 {task_id}：{snapshot:?}"));
        assert_eq!(task.feature, FfmpegFeature::Concat, "应保留 feature 语义");
        assert!(!task.allow_auto_start, "混流/合并默认不参与自动调度");
        assert!(task.name.starts_with("合并任务 "), "{}", task.name);
        let argv = task.command_line_args.clone().expect("命令行任务应含 argv");
        let manifest = {
            let position = argv
                .iter()
                .position(|arg| arg == "-i")
                .expect("argv 应含 -i");
            PathBuf::from(&argv[position + 1])
        };
        let core_command =
            build_concat_command(&[first.clone(), second.clone()], &output, &manifest)
                .expect("core 命令应可构建");
        assert_eq!(task.command_line_args, Some(core_command.argv));
        assert!(
            manifest.is_file(),
            "入队应写出 concat 清单：{}",
            manifest.display()
        );
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("读取清单"),
            build_concat_list(&[first, second])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn submit_queue_without_engine_notifies_and_returns_error() {
        let dir = test_dir("queue-none");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &dir.join("tmp"),
        );
        let result = service.submit_queue(ToolQueueRequest {
            feature: FfmpegFeature::PrimaryEncode,
            task_name: "测试任务".to_owned(),
            input: None,
            commands: Vec::new(),
            extra_files: Vec::new(),
            allow_auto_start: false,
            schedule_after_completion: None,
        });
        assert!(result.is_err(), "无队列引擎时入队应返回错误");
        assert!(result.unwrap_err().contains("队列引擎未启动"));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn tool_plan_bitrate_returns_sample_commands() {
        let dir = test_dir("plan-bitrate");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &dir.join("tmp"),
        );
        let request = BitrateRequest {
            files: vec![BitrateRequestFile {
                path: "  /videos/a.mkv  ".to_owned(),
                selection: "v:0".to_owned(),
            }],
            precision: BitratePrecisionDto::PerFrame,
            view: BitrateViewDto::VideoOnly,
        };
        let plan = service
            .plan(ToolKind::Bitrate, ToolRequestDto::Bitrate(request.clone()))
            .expect("bitrate 规划应成功");
        assert!(plan.errors.is_empty(), "{plan:?}");
        assert_eq!(plan.commands.len(), 1);
        let core_command = ffmpegfreeui_rs_core::tools::bitrate::sample_packets_command(Path::new(
            "/videos/a.mkv",
        ));
        assert_eq!(plan.commands[0].program, ToolProgramDto::Ffprobe);
        assert_eq!(plan.commands[0].argv, core_command.argv);
        assert_eq!(plan.commands[0].display, core_command.display());
        assert!(plan.name.starts_with("比特率分析任务 "));
        let planned = service
            .plan_tool(ToolKind::Bitrate, ToolRequestDto::Bitrate(request))
            .expect("内部规划应成功");
        let bitrate = planned.bitrate.as_ref().expect("应含比特率规划");
        assert_eq!(bitrate.files.len(), 1);
        assert_eq!(bitrate.files[0].path, PathBuf::from("/videos/a.mkv"));
        assert_eq!(bitrate.precision, BitratePrecision::PerFrame);
        assert_eq!(bitrate.view, BitrateView::VideoOnly);
        let empty = service
            .plan(
                ToolKind::Bitrate,
                ToolRequestDto::Bitrate(BitrateRequest::default()),
            )
            .expect("校验失败也返回计划");
        assert!(
            empty
                .errors
                .iter()
                .any(|error| error.contains("请先添加媒体文件")),
            "{empty:?}"
        );
        assert!(empty.commands.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_extract_returns_run_and_completes_with_auto_named_output() {
        let dir = test_dir("run-extract");
        // 真实抽流命令以 `<输出> -y` 结尾：取倒数第二个参数作为输出文件创建。
        let script = r#"#!/bin/sh
prev2=
prev1=
for arg in "$@"; do
  prev2="$prev1"
  prev1="$arg"
done
if [ "$prev1" = "-y" ] && [ -n "$prev2" ]; then
  : > "$prev2"
fi
exit 0
"#;
        let media = load_media_fixture("probe_media_info.json");
        let target = ExtractTarget::from_media(&media, 0).expect("视频流 0 应存在");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/probe_media_info.json");
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"source").expect("写源文件");
        let output_dir = dir.join("out");
        std::fs::create_dir_all(&output_dir).expect("创建输出目录");
        let ffmpeg = dir.join("ffmpeg");
        let ffprobe = dir.join("ffprobe");
        write_executable(&ffmpeg, script.as_bytes());
        write_executable(
            &ffprobe,
            format!("#!/bin/sh\ncat '{}'\n", fixture.display()).as_bytes(),
        );
        let service = service_with_paths(
            &FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay: None,
            },
            &dir.join("tmp"),
        );
        let request = ExtractRequest {
            source: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            targets: vec![ExtractTargetDto {
                stream: target.stream.clone(),
                type_index: target.type_index,
            }],
        };
        let response = service
            .run(ToolKind::Extract, ToolRequestDto::Extract(request))
            .expect("抽流应启动后台运行");
        let ToolRunResponse::Run { run_id } = response else {
            panic!("抽流应返回 run：{response:?}");
        };
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(dto.tool, ToolKind::Extract);
        let expected_output = output_dir.join(suggest_output_name(&source, &target));
        assert_eq!(
            dto.outputs,
            vec![expected_output.to_string_lossy().into_owned()]
        );
        assert!(expected_output.is_file(), "应按自动命名输出文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_quality_returns_run_and_completes_with_core_plan() {
        let dir = test_dir("run-quality");
        let script = format!(
            "#!/bin/sh\n{}file=\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*) file=\"${{arg#*stats_file=}}\"; file=\"${{file%%:*}}\" ;;\n  esac\ndone\nprintf 'n:1 psnr_avg:40.000000\\n' > \"$file\"\nprintf 'average:41.000000\\n' >&2\nexit 0\n",
            probe_skip_prelude()
        );
        let (service, _recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let reference = dir.join("ref.mkv");
        let candidate = dir.join("dist.mkv");
        std::fs::write(&reference, b"ref").expect("写参考文件");
        std::fs::write(&candidate, b"dist").expect("写对比文件");
        let request = QualityRequest {
            reference: reference.to_string_lossy().into_owned(),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidateRequest {
                path: candidate.to_string_lossy().into_owned(),
                media: Some(media),
            }],
            metrics: vec![QualityMetricDto::Psnr],
            ..QualityRequest::default()
        };
        let response = service
            .run(ToolKind::Quality, ToolRequestDto::Quality(request))
            .expect("质量评测应启动后台运行");
        let ToolRunResponse::Run { run_id } = response else {
            panic!("质量评测应返回 run：{response:?}");
        };
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(dto.tool, ToolKind::Quality);
        assert!(dto.outputs.is_empty(), "质量评测不产生输出文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_bitrate_returns_run_and_completes_with_fake_runner() {
        let dir = test_dir("run-bitrate");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_bitrate_media.json");
        let ffprobe_script = format!(
            "#!/bin/sh\nmode=media\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    -show_packets) mode=packets ;;\n  esac\ndone\nif [ \"$mode\" = packets ]; then\n  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\\n'\n  printf 'stream_index=1|pts_time=0.000000|dts_time=0.000000|duration_time=0.023000|size=278|flags=K__\\n'\nelse\n  cat \"{}\"\nfi\n",
            fixture.display()
        );
        let (service, _recorder) =
            service_with_fake_ffmpeg(&dir, "#!/bin/sh\nexit 0\n", &ffprobe_script);
        let request = BitrateRequest {
            files: vec![BitrateRequestFile {
                path: "/videos/sample.mkv".to_owned(),
                selection: String::new(),
            }],
            precision: BitratePrecisionDto::PerSecond,
            view: BitrateViewDto::Both,
        };
        let response = service
            .run(ToolKind::Bitrate, ToolRequestDto::Bitrate(request))
            .expect("比特率分析应启动后台运行");
        let ToolRunResponse::Run { run_id } = response else {
            panic!("比特率分析应返回 run：{response:?}");
        };
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(dto.tool, ToolKind::Bitrate);
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ------------------------------------------------------------------
    // 注入进程端口 / 纯规划 / 失败状态 / 比特率视图校验
    // ------------------------------------------------------------------

    #[derive(Default)]
    struct ProcessJournal {
        spawns: Mutex<Vec<ProcessSpec>>,
        outputs: Mutex<Vec<ProcessSpec>>,
        configured: Mutex<usize>,
        terminated: Mutex<Vec<u32>>,
    }

    struct JournalRunner(Arc<ProcessJournal>);

    impl ProcessRunner for JournalRunner {
        fn spawn(
            &self,
            spec: &ProcessSpec,
            _control: &dyn ProcessControl,
        ) -> std::io::Result<Child> {
            self.0
                .spawns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(spec.clone());
            Err(std::io::Error::other(
                "purity test: spawn unexpectedly called",
            ))
        }

        fn output(
            &self,
            spec: &ProcessSpec,
            _control: &dyn ProcessControl,
        ) -> std::io::Result<Output> {
            self.0
                .outputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(spec.clone());
            Err(std::io::Error::other(
                "purity test: output unexpectedly called",
            ))
        }
    }

    struct JournalControl(Arc<ProcessJournal>);

    impl ProcessControl for JournalControl {
        fn configure_background(&self, _command: &mut Command) {
            *self
                .0
                .configured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
        }

        fn terminate_process_group(&self, pid: u32) {
            self.0
                .terminated
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(pid);
        }
    }

    fn journal_process() -> (ToolProcess, Arc<ProcessJournal>) {
        let journal = Arc::new(ProcessJournal::default());
        let process = ToolProcess::new(
            Arc::new(JournalRunner(Arc::clone(&journal))),
            Arc::new(JournalControl(Arc::clone(&journal))),
        );
        (process, journal)
    }

    fn stdio_for_test(kind: ProcessStdio) -> std::process::Stdio {
        match kind {
            ProcessStdio::Null => std::process::Stdio::null(),
            ProcessStdio::Piped => std::process::Stdio::piped(),
            ProcessStdio::Inherit => std::process::Stdio::inherit(),
        }
    }

    /// 注入 fake runner：spawn/output 分别执行测试脚本（参数透传），并按规格设置标准流。
    struct ScriptRunner {
        spawn_script: PathBuf,
        output_script: PathBuf,
        journal: Arc<ProcessJournal>,
    }

    impl ScriptRunner {
        fn command(
            &self,
            script: &Path,
            spec: &ProcessSpec,
            control: &dyn ProcessControl,
        ) -> std::process::Command {
            let mut command = std::process::Command::new("sh");
            command.arg(script).args(&spec.args);
            command
                .stdin(stdio_for_test(spec.stdin))
                .stdout(stdio_for_test(spec.stdout))
                .stderr(stdio_for_test(spec.stderr));
            if spec.background {
                control.configure_background(&mut command);
            }
            command
        }
    }

    impl ProcessRunner for ScriptRunner {
        fn spawn(
            &self,
            spec: &ProcessSpec,
            control: &dyn ProcessControl,
        ) -> std::io::Result<Child> {
            self.journal
                .spawns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(spec.clone());
            self.command(&self.spawn_script, spec, control).spawn()
        }

        fn output(
            &self,
            spec: &ProcessSpec,
            control: &dyn ProcessControl,
        ) -> std::io::Result<Output> {
            self.journal
                .outputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(spec.clone());
            self.command(&self.output_script, spec, control).output()
        }
    }

    #[test]
    fn plan_is_pure_and_does_not_touch_processes_or_filesystem() {
        let dir = test_dir("plan-pure");
        let tmp = dir.join("tmp");
        let (process, journal) = journal_process();
        let table = FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe");
        let ffmpeg = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            Path::new("/nonexistent-exe-dir"),
        );
        let service = ToolService::new(
            None,
            Arc::new(Mutex::new(ffmpeg)),
            table,
            Arc::new(ServiceEventBus::default()),
            tmp.clone(),
            process,
        );
        // 后台 VMAF 扫描会经注入端口执行一次 output（fake 立即失败）；以其为基线。
        assert!(
            wait_until(
                || !journal
                    .outputs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty(),
                Duration::from_secs(3)
            ),
            "后台 VMAF 扫描应使用注入的 ProcessRunner"
        );
        let baseline_outputs = journal
            .outputs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        let baseline_configured = *journal
            .configured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let media = load_media_fixture("tools_quality_media.json");
        let extract_target = ExtractTarget::from_media(&media, 0).expect("视频流 0 应存在");
        let requests = vec![
            (
                ToolKind::Concat,
                ToolRequestDto::Concat(ConcatRequest {
                    files: vec![
                        "/nonexistent/a.mkv".to_owned(),
                        "/nonexistent/b.mkv".to_owned(),
                    ],
                    output: "/nonexistent/out.mkv".to_owned(),
                }),
            ),
            (
                ToolKind::Mux,
                ToolRequestDto::Mux(MuxRequest {
                    files: vec![MuxInputDto {
                        path: "/nonexistent/a.mkv".to_owned(),
                        video: vec![MuxStreamRefDto {
                            input: None,
                            index: 0,
                        }],
                        ..MuxInputDto::default()
                    }],
                    output: "/nonexistent/out.mkv".to_owned(),
                    ..MuxRequest::default()
                }),
            ),
            (
                ToolKind::Extract,
                ToolRequestDto::Extract(ExtractRequest {
                    source: "/nonexistent/source.mkv".to_owned(),
                    output_dir: "/nonexistent/out".to_owned(),
                    targets: vec![ExtractTargetDto {
                        stream: extract_target.stream.clone(),
                        type_index: extract_target.type_index,
                    }],
                }),
            ),
            (
                ToolKind::Quality,
                ToolRequestDto::Quality(QualityRequest {
                    reference: "/nonexistent/ref.mkv".to_owned(),
                    reference_media: Some(media.clone()),
                    candidates: vec![QualityCandidateRequest {
                        path: "/nonexistent/dist.mkv".to_owned(),
                        media: Some(media.clone()),
                    }],
                    metrics: vec![QualityMetricDto::Psnr],
                    ..QualityRequest::default()
                }),
            ),
            (
                ToolKind::Bitrate,
                ToolRequestDto::Bitrate(BitrateRequest {
                    files: vec![BitrateRequestFile {
                        path: "/nonexistent/a.mkv".to_owned(),
                        selection: String::new(),
                    }],
                    precision: BitratePrecisionDto::PerSecond,
                    view: BitrateViewDto::Both,
                }),
            ),
            (
                ToolKind::Whisper,
                ToolRequestDto::Whisper(WhisperRequest {
                    input: "/nonexistent/in.mkv".to_owned(),
                    model: "/nonexistent/model.bin".to_owned(),
                    destination: "/nonexistent/out.srt".to_owned(),
                    ..WhisperRequest::default()
                }),
            ),
        ];
        for (tool, request) in requests {
            let plan = service
                .plan(tool, request.clone())
                .unwrap_or_else(|error| panic!("纯规划 {} 不应失败：{error}", tool.as_str()));
            assert!(
                plan.errors.is_empty(),
                "纯规划 {} 不应检查文件存在性/探测能力：{plan:?}",
                tool.as_str()
            );
            assert_eq!(plan.commands.len(), 1, "{}：{plan:?}", tool.as_str());
            if tool == ToolKind::Concat {
                let planned = service.plan_tool(tool, request).expect("内部纯规划应成功");
                assert_eq!(planned.extra_files.len(), 1);
                assert!(
                    planned.extra_files[0].path.starts_with(&tmp),
                    "清单路径应位于 tmp_dir：{}",
                    planned.extra_files[0].path.display()
                );
                assert!(
                    !planned.extra_files[0].path.exists(),
                    "纯规划不得写出 concat 清单"
                );
            }
        }
        assert!(
            journal
                .spawns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "纯规划不得启动任何子进程"
        );
        assert_eq!(
            journal
                .outputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            baseline_outputs,
            "纯规划不得探测媒体/可执行文件（output 调用数不增）"
        );
        assert_eq!(
            *journal
                .configured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            baseline_configured,
            "纯规划不得配置/启动后台进程"
        );
        assert!(
            journal
                .terminated
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "纯规划不得终止任何进程"
        );
        assert!(!tmp.exists(), "纯规划不得创建临时目录：{}", tmp.display());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn injected_process_runner_and_control_drive_extract_and_probe() {
        let dir = test_dir("process-inject");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let spawn_script = dir.join("spawn.sh");
        let output_script = dir.join("output.sh");
        write_executable(
            &spawn_script,
            b"#!/bin/sh\nfor arg in \"$@\"; do out=\"$arg\"; done\n: > \"$out\"\n",
        );
        write_executable(
            &output_script,
            format!("#!/bin/sh\ncat '{}'\n", fixture.display()).as_bytes(),
        );
        let journal = Arc::new(ProcessJournal::default());
        let process = ToolProcess::new(
            Arc::new(ScriptRunner {
                spawn_script,
                output_script,
                journal: Arc::clone(&journal),
            }),
            Arc::new(JournalControl(Arc::clone(&journal))),
        );
        // 路径故意指向不存在文件：若未走注入 runner，探测/抽流都会失败。
        let fake_ffmpeg = dir.join("not-a-real-ffmpeg");
        let fake_ffprobe = dir.join("not-a-real-ffprobe");
        let table = FeatureProgramsTable::all_same(fake_ffmpeg.clone(), fake_ffprobe.clone());
        let ffmpeg = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            Path::new("/nonexistent-exe-dir"),
        );
        let service = ToolService::new(
            None,
            Arc::new(Mutex::new(ffmpeg)),
            table,
            Arc::new(ServiceEventBus::default()),
            dir.join("tmp"),
            process,
        );
        assert!(
            wait_until(
                || !journal
                    .outputs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty(),
                Duration::from_secs(3)
            ),
            "后台 VMAF 扫描应经注入 runner 执行"
        );
        let only_probe = journal
            .outputs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last()
            .cloned()
            .expect("应记录 VMAF 滤镜查询");
        assert_eq!(
            only_probe.program, fake_ffmpeg,
            "output 规格应携带解析出的 ffmpeg 路径"
        );

        // 1) probe_media 经注入 runner.output 执行（脚本输出 fixture）。
        let media = service
            .probe_media(FfmpegFeature::Extract, Path::new("/videos/sample.mkv"))
            .expect("注入 fake 脚本应返回媒体信息");
        assert!(media.primary_video().is_some());
        let probe_spec = journal
            .outputs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last()
            .cloned()
            .expect("应记录 probe 调用");
        assert_eq!(probe_spec.program, fake_ffprobe);
        assert_eq!(
            probe_spec.args,
            ffmpegfreeui_rs_core::probe::commands::media_info_args(Path::new("/videos/sample.mkv")),
            "probe 参数应与 core 一致"
        );

        // 2) 抽流经注入 runner.spawn 执行（fake 脚本创建输出文件）。
        let recorder = RecordingSink::default();
        let handle = recorder.clone();
        let sink: Arc<dyn ExtractSink> = Arc::new(recorder);
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output.clone()),
        );
        let run_id = service
            .start_extract(
                dir.join("source.mkv"),
                vec![command.clone()],
                1.0,
                Some(sink),
            )
            .expect("应启动抽流");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert!(output.is_file(), "注入 fake spawn 脚本应创建输出");
        assert!(handle.has_event("extract_finish:false"));
        let spawn_spec = journal
            .spawns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last()
            .cloned()
            .expect("应记录抽流 spawn");
        assert_eq!(spawn_spec.program, fake_ffmpeg);
        assert_eq!(spawn_spec.args, command.argv);
        assert!(!spawn_spec.background, "抽流不要求独立进程组");
        assert!(
            journal
                .terminated
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty(),
            "正常完成不应触发进程树终止"
        );
        assert_eq!(
            *journal
                .configured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            0,
            "非后台调用不应 configure_background"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn injected_process_control_terminates_stream_probe_on_timeout() {
        let dir = test_dir("process-control");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let pid_file = dir.join("probe.pid");
        let spawn_script = dir.join("spawn.sh");
        let output_script = dir.join("output.sh");
        write_executable(
            &spawn_script,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 5\n",
                pid_file.display()
            )
            .as_bytes(),
        );
        write_executable(
            &output_script,
            format!("#!/bin/sh\ncat '{}'\n", fixture.display()).as_bytes(),
        );
        let journal = Arc::new(ProcessJournal::default());
        let process = ToolProcess::new(
            Arc::new(ScriptRunner {
                spawn_script,
                output_script,
                journal: Arc::clone(&journal),
            }),
            Arc::new(JournalControl(Arc::clone(&journal))),
        );
        let table = FeatureProgramsTable::all_same(
            dir.join("not-a-real-ffmpeg"),
            dir.join("not-a-real-ffprobe"),
        );
        let ffmpeg = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            Path::new("/nonexistent-exe-dir"),
        );
        let service = ToolService::new(
            None,
            Arc::new(Mutex::new(ffmpeg)),
            table,
            Arc::new(ServiceEventBus::default()),
            dir.join("tmp"),
            process,
        );
        let state = service
            .start_stream_probe_with_timeout(
                FfmpegFeature::PrimaryEncode,
                dir.join("media.mkv"),
                Duration::from_millis(200),
            )
            .expect("应启动流探测");
        let finished = wait_until(
            || matches!(state.snapshot(), StreamProbeSnapshot::Error(_)),
            Duration::from_secs(5),
        );
        let snapshot = state.snapshot();
        assert!(finished, "流探测应超时结束：{snapshot:?}");
        assert_eq!(
            snapshot,
            StreamProbeSnapshot::Error("读取媒体流超时".to_owned())
        );
        let pid = wait_pid_file(&pid_file);
        assert!(
            *journal
                .configured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                >= 1,
            "后台流探测应经 ProcessControl::configure_background 配置"
        );
        assert!(
            journal
                .terminated
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&pid),
            "超时应经 ProcessControl::terminate_process_group 终止进程组：{pid}"
        );
        wait_proc_gone(pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_failure_marks_run_failed_and_notifies_error() {
        let dir = test_dir("extract-failed");
        let script = r#"#!/bin/sh
for arg in "$@"; do out="$arg"; done
case "$out" in
  -*) exit 0 ;;
esac
echo 'boom failure' >&2
exit 1
"#;
        let ffmpeg = dir.join("ffmpeg");
        let ffprobe = dir.join("ffprobe");
        write_executable(&ffmpeg, script.as_bytes());
        write_executable(&ffprobe, b"#!/bin/sh\nexit 1\n");
        let table = FeatureProgramsTable::all_same(ffmpeg.clone(), ffprobe.clone());
        let ffmpeg_service = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            Path::new("/nonexistent-exe-dir"),
        );
        let events = Arc::new(ServiceEventBus::default());
        let rx = events.subscribe();
        let service = ToolService::new(
            None,
            Arc::new(Mutex::new(ffmpeg_service)),
            table,
            Arc::clone(&events),
            dir.join("tmp"),
            ToolProcess::platform(),
        );
        let recorder = RecordingSink::default();
        let handle = recorder.clone();
        let sink: Arc<dyn ExtractSink> = Arc::new(recorder);
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output),
        );
        let run_id = service
            .start_extract(dir.join("source.mkv"), vec![command], 1.0, Some(sink))
            .expect("应启动抽流");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Failed, "失败应映射 Failed：{dto:?}");
        assert!(
            dto.error
                .as_deref()
                .is_some_and(|error| error.contains("boom failure")),
            "{dto:?}"
        );
        assert!(dto.outputs.is_empty());
        assert!(
            handle.has_event("extract_fail:boom failure"),
            "镜像应收到 extract_fail"
        );
        let mut saw_error_notice = false;
        while let Ok(event) = rx.try_recv() {
            if let ServiceEvent::Notice {
                level: NoticeLevel::Error,
                text,
                ..
            } = event
                && text.contains("抽流失败")
                && text.contains("boom failure")
            {
                saw_error_notice = true;
            }
        }
        assert!(saw_error_notice, "失败应发布 Error 通知");
        assert!(!service.cancel_run(&run_id), "已失败运行取消应返回 false");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bitrate_runner_reports_failed_status_for_missing_media() {
        let dir = test_dir("bitrate-failed");
        let (service, recorder) =
            service_with_fake_ffmpeg(&dir, "#!/bin/sh\nexit 0\n", "#!/bin/sh\nexit 1\n");
        let handle = recorder.clone();
        let sink: Arc<dyn BitrateSink> = Arc::new(recorder);
        let run_id = service
            .start_bitrate(
                vec![BitrateInput {
                    path: PathBuf::from("/videos/missing.mkv"),
                    selection: String::new(),
                }],
                BitratePrecision::PerSecond,
                BitrateView::Both,
                Some(sink),
            )
            .expect("应启动比特率分析");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let errors = handle.0.bitrate_errors.lock().unwrap().clone();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].0, 0);
        assert_eq!(errors[0].1, BitrateErrorKind::Failed, "文件应标记 Failed");
        assert!(!errors[0].2.is_empty(), "应携带中文错误信息");
        assert_eq!(*handle.0.bitrate_finished.lock().unwrap(), Some(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_plan_bitrate_rejects_audio_only_with_non_second_precision() {
        let dir = test_dir("plan-bitrate-audio");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &dir.join("tmp"),
        );
        for (precision, view) in [
            (BitratePrecisionDto::PerFrame, BitrateViewDto::AudioOnly),
            (BitratePrecisionDto::PerKeyframe, BitrateViewDto::AudioOnly),
        ] {
            let plan = service
                .plan(
                    ToolKind::Bitrate,
                    ToolRequestDto::Bitrate(BitrateRequest {
                        files: vec![BitrateRequestFile {
                            path: "/videos/a.mkv".to_owned(),
                            selection: String::new(),
                        }],
                        precision,
                        view,
                    }),
                )
                .expect("校验失败也返回计划");
            assert!(
                plan.errors
                    .iter()
                    .any(|error| error.contains(crate::tools::bitrate::AUDIO_ONLY_PRECISION_ERROR)),
                "仅音频 + 非每秒应报错：{plan:?}"
            );
            assert!(plan.commands.is_empty());
        }
        // 仅音频 + 每秒 / 视频 + 非每秒仍可规划。
        for (precision, view) in [
            (BitratePrecisionDto::PerSecond, BitrateViewDto::AudioOnly),
            (BitratePrecisionDto::PerFrame, BitrateViewDto::VideoOnly),
            (BitratePrecisionDto::PerKeyframe, BitrateViewDto::Both),
        ] {
            let plan = service
                .plan(
                    ToolKind::Bitrate,
                    ToolRequestDto::Bitrate(BitrateRequest {
                        files: vec![BitrateRequestFile {
                            path: "/videos/a.mkv".to_owned(),
                            selection: String::new(),
                        }],
                        precision,
                        view,
                    }),
                )
                .expect("合法组合应可规划");
            assert!(plan.errors.is_empty(), "{plan:?}");
            assert_eq!(plan.commands.len(), 1);
        }
        // 直接 start_bitrate/run 同样校验该条件。
        let error = service
            .start_bitrate(
                vec![BitrateInput {
                    path: PathBuf::from("/videos/a.mkv"),
                    selection: String::new(),
                }],
                BitratePrecision::PerFrame,
                BitrateView::AudioOnly,
                None,
            )
            .expect_err("start_bitrate 应拒绝仅音频+非每秒");
        assert!(error.contains("仅音频"), "{error}");
        let run_error = service
            .run_bitrate(&BitrateRequest {
                files: vec![BitrateRequestFile {
                    path: "/videos/a.mkv".to_owned(),
                    selection: String::new(),
                }],
                precision: BitratePrecisionDto::PerFrame,
                view: BitrateViewDto::AudioOnly,
            })
            .expect_err("run_bitrate 应拒绝仅音频+非每秒");
        assert!(run_error.contains("仅音频"), "{run_error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_plan_validates_missing_paths_and_output_dirs() {
        let dir = test_dir("prepare-paths");
        let tmp = dir.join("tmp");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &tmp,
        );
        let media = load_media_fixture("tools_quality_media.json");

        // concat：输入不存在
        let plan = service
            .plan_prepared(
                ToolKind::Concat,
                ToolRequestDto::Concat(ConcatRequest {
                    files: vec![
                        dir.join("missing-a.mkv").to_string_lossy().into_owned(),
                        dir.join("missing-b.mkv").to_string_lossy().into_owned(),
                    ],
                    output: dir.join("out.mkv").to_string_lossy().into_owned(),
                }),
            )
            .expect("返回计划");
        assert!(
            plan.errors.iter().any(|error| error.contains("文件不存在")),
            "{plan:?}"
        );
        assert!(plan.commands.is_empty());

        // mux：输入不存在
        let plan = service
            .plan_prepared(
                ToolKind::Mux,
                ToolRequestDto::Mux(MuxRequest {
                    files: vec![MuxInputDto {
                        path: dir.join("missing.mkv").to_string_lossy().into_owned(),
                        video: vec![MuxStreamRefDto {
                            input: None,
                            index: 0,
                        }],
                        ..MuxInputDto::default()
                    }],
                    output: dir.join("out.mkv").to_string_lossy().into_owned(),
                    ..MuxRequest::default()
                }),
            )
            .expect("返回计划");
        assert!(
            plan.errors.iter().any(|error| error.contains("文件不存在")),
            "{plan:?}"
        );

        // extract：源不存在 / 输出目录不存在
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"source").expect("写源文件");
        let target = ExtractTarget::from_media(&media, 0).expect("视频流 0 应存在");
        let plan = service
            .plan_prepared(
                ToolKind::Extract,
                ToolRequestDto::Extract(ExtractRequest {
                    source: dir.join("missing.mkv").to_string_lossy().into_owned(),
                    output_dir: dir.to_string_lossy().into_owned(),
                    targets: vec![ExtractTargetDto {
                        stream: target.stream.clone(),
                        type_index: target.type_index,
                    }],
                }),
            )
            .expect("返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("请先打开存在的媒体文件")),
            "{plan:?}"
        );
        let plan = service
            .plan_prepared(
                ToolKind::Extract,
                ToolRequestDto::Extract(ExtractRequest {
                    source: source.to_string_lossy().into_owned(),
                    output_dir: dir.join("missing-dir").to_string_lossy().into_owned(),
                    targets: vec![ExtractTargetDto {
                        stream: target.stream.clone(),
                        type_index: target.type_index,
                    }],
                }),
            )
            .expect("返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("输出目录不存在")),
            "{plan:?}"
        );

        // whisper：输入不存在 / 模型不存在 / 输出目录不存在
        let model = dir.join("ggml.bin");
        std::fs::write(&model, b"model").expect("写模型");
        let base = WhisperRequest {
            input: source.to_string_lossy().into_owned(),
            model: model.to_string_lossy().into_owned(),
            destination: dir.join("out.srt").to_string_lossy().into_owned(),
            ..WhisperRequest::default()
        };
        let missing_input = WhisperRequest {
            input: dir.join("missing.mkv").to_string_lossy().into_owned(),
            ..base.clone()
        };
        let plan = service
            .plan_prepared(ToolKind::Whisper, ToolRequestDto::Whisper(missing_input))
            .expect("返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("输入文件不存在")),
            "{plan:?}"
        );
        let missing_model = WhisperRequest {
            model: dir.join("missing.bin").to_string_lossy().into_owned(),
            ..base.clone()
        };
        let plan = service
            .plan_prepared(ToolKind::Whisper, ToolRequestDto::Whisper(missing_model))
            .expect("返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("Whisper 模型文件不存在")),
            "{plan:?}"
        );
        let missing_out_dir = WhisperRequest {
            destination: dir
                .join("missing-dir")
                .join("out.srt")
                .to_string_lossy()
                .into_owned(),
            ..base
        };
        let plan = service
            .plan_prepared(ToolKind::Whisper, ToolRequestDto::Whisper(missing_out_dir))
            .expect("返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("输出目录不存在")),
            "{plan:?}"
        );

        // quality：参考文件不存在 / 已提供媒体但对比文件不存在
        let reference = dir.join("reference.mkv");
        let candidate = dir.join("candidate.mkv");
        std::fs::write(&reference, b"ref").expect("写参考文件");
        let plan = service
            .plan_prepared(
                ToolKind::Quality,
                ToolRequestDto::Quality(QualityRequest {
                    reference: dir.join("missing.mkv").to_string_lossy().into_owned(),
                    reference_media: Some(media.clone()),
                    candidates: vec![QualityCandidateRequest {
                        path: candidate.to_string_lossy().into_owned(),
                        media: Some(media.clone()),
                    }],
                    metrics: vec![QualityMetricDto::Psnr],
                    ..QualityRequest::default()
                }),
            )
            .expect("返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("原视频文件不存在")),
            "{plan:?}"
        );
        let plan = service
            .plan_prepared(
                ToolKind::Quality,
                ToolRequestDto::Quality(QualityRequest {
                    reference: reference.to_string_lossy().into_owned(),
                    reference_media: Some(media.clone()),
                    candidates: vec![QualityCandidateRequest {
                        path: dir
                            .join("missing-candidate.mkv")
                            .to_string_lossy()
                            .into_owned(),
                        media: Some(media),
                    }],
                    metrics: vec![QualityMetricDto::Psnr],
                    ..QualityRequest::default()
                }),
            )
            .expect("返回计划");
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("读取对比文件媒体信息失败")),
            "{plan:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn run_and_run_star_enforce_prepared_validation() {
        let dir = test_dir("run-validation");
        let tmp = dir.join("tmp");
        let service = service_with_table(
            FeatureProgramsTable::all_same("/nonexistent/ffmpeg", "/nonexistent/ffprobe"),
            None,
            &tmp,
        );
        let media = load_media_fixture("probe_media_info.json");
        let target = ExtractTarget::from_media(&media, 0).expect("视频流 0 应存在");
        let output_dir = dir.join("out");
        std::fs::create_dir_all(&output_dir).expect("创建输出目录");
        let source = dir.join("source.mkv");

        // 抽流：缺失源/输出目录必须由 run 路径的 prepare 拒绝（纯规划本身不读盘）。
        let missing_source = ExtractRequest {
            source: dir.join("missing.mkv").to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            targets: vec![ExtractTargetDto {
                stream: target.stream.clone(),
                type_index: target.type_index,
            }],
        };
        let err = service
            .run(
                ToolKind::Extract,
                ToolRequestDto::Extract(missing_source.clone()),
            )
            .expect_err("run 必须执行 prepare 校验");
        assert!(err.contains("请先打开存在的媒体文件"), "{err}");
        let err = service
            .run_extract(&missing_source)
            .expect_err("run_extract 必须执行 prepare 校验");
        assert!(err.contains("请先打开存在的媒体文件"), "{err}");

        std::fs::write(&source, b"source").expect("写源文件");
        let missing_dir = ExtractRequest {
            source: source.to_string_lossy().into_owned(),
            output_dir: dir.join("missing-dir").to_string_lossy().into_owned(),
            targets: vec![ExtractTargetDto {
                stream: target.stream.clone(),
                type_index: target.type_index,
            }],
        };
        let err = service
            .run(ToolKind::Extract, ToolRequestDto::Extract(missing_dir))
            .expect_err("run 应拒绝不存在输出目录");
        assert!(err.contains("输出目录不存在"), "{err}");

        // 合并：缺失输入文件（纯规划结构合法，但 prepare/run 必须校验存在性）。
        let concat = ConcatRequest {
            files: vec![
                dir.join("missing-a.mkv").to_string_lossy().into_owned(),
                dir.join("missing-b.mkv").to_string_lossy().into_owned(),
            ],
            output: dir.join("out.mkv").to_string_lossy().into_owned(),
        };
        let err = service
            .run(ToolKind::Concat, ToolRequestDto::Concat(concat))
            .expect_err("run 应校验合并输入存在性");
        assert!(err.contains("文件不存在"), "{err}");

        // 混流：缺失输入文件。
        let mux = MuxRequest {
            files: vec![MuxInputDto {
                path: dir.join("missing.mkv").to_string_lossy().into_owned(),
                video: vec![MuxStreamRefDto {
                    input: None,
                    index: 0,
                }],
                ..MuxInputDto::default()
            }],
            output: dir.join("out.mkv").to_string_lossy().into_owned(),
            ..MuxRequest::default()
        };
        let err = service
            .run(ToolKind::Mux, ToolRequestDto::Mux(mux))
            .expect_err("run 应校验混流输入存在性");
        assert!(err.contains("文件不存在"), "{err}");

        // Whisper：缺失输入文件。
        let model = dir.join("ggml.bin");
        std::fs::write(&model, b"model").expect("写模型");
        let whisper = WhisperRequest {
            input: dir.join("missing.mkv").to_string_lossy().into_owned(),
            model: model.to_string_lossy().into_owned(),
            destination: dir.join("out.srt").to_string_lossy().into_owned(),
            ..WhisperRequest::default()
        };
        let err = service
            .run(ToolKind::Whisper, ToolRequestDto::Whisper(whisper))
            .expect_err("run 应校验 Whisper 输入存在性");
        assert!(err.contains("输入文件不存在"), "{err}");

        // 质量评测：缺失原视频（媒体信息已提供时仍须校验文件存在）；run_quality 同样校验。
        let quality = QualityRequest {
            reference: dir.join("missing.mkv").to_string_lossy().into_owned(),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidateRequest {
                path: source.to_string_lossy().into_owned(),
                media: Some(media),
            }],
            metrics: vec![QualityMetricDto::Psnr],
            ..QualityRequest::default()
        };
        let err = service
            .run(ToolKind::Quality, ToolRequestDto::Quality(quality.clone()))
            .expect_err("run 应校验原视频存在性");
        assert!(err.contains("原视频文件不存在"), "{err}");
        let err = service
            .run_quality(&quality)
            .expect_err("run_quality 应校验原视频存在性");
        assert!(err.contains("原视频文件不存在"), "{err}");
        assert!(
            !tmp.exists(),
            "run 在 prepare 校验失败前不得创建临时目录：{}",
            tmp.display()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_extract_renames_existing_output_instead_of_overwriting() {
        let dir = test_dir("run-extract-existing");
        let media = load_media_fixture("probe_media_info.json");
        let target = ExtractTarget::from_media(&media, 0).expect("视频流 0 应存在");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/probe_media_info.json");
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"source").expect("写源文件");
        let output_dir = dir.join("out");
        std::fs::create_dir_all(&output_dir).expect("创建输出目录");
        let base = output_dir.join(suggest_output_name(&source, &target));
        std::fs::write(&base, b"old-content").expect("预置已存在输出");
        let ffmpeg = dir.join("ffmpeg");
        let ffprobe = dir.join("ffprobe");
        // 真实抽流命令以 `<输出> -y` 结尾：取倒数第二个参数作为输出创建。
        write_executable(
            &ffmpeg,
            b"#!/bin/sh\nprev2=\nprev1=\nfor arg in \"$@\"; do\n  prev2=\"$prev1\"\n  prev1=\"$arg\"\ndone\nif [ \"$prev1\" = \"-y\" ] && [ -n \"$prev2\" ]; then\n  : > \"$prev2\"\nfi\nexit 0\n",
        );
        write_executable(
            &ffprobe,
            format!("#!/bin/sh\ncat '{}'\n", fixture.display()).as_bytes(),
        );
        let service = service_with_paths(
            &FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay: None,
            },
            &dir.join("tmp"),
        );
        let request = ExtractRequest {
            source: source.to_string_lossy().into_owned(),
            output_dir: output_dir.to_string_lossy().into_owned(),
            targets: vec![ExtractTargetDto {
                stream: target.stream.clone(),
                type_index: target.type_index,
            }],
        };
        let expected_first = {
            let stem = base
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .expect("输出应有文件名");
            let extension = base
                .extension()
                .map(|extension| format!(".{}", extension.to_string_lossy()))
                .unwrap_or_default();
            output_dir.join(format!("{stem}_1{extension}"))
        };
        // 纯 plan 不读盘：仍给出基础名；prepare 注入旧工具页多选语义的唯一名（`_1`）。
        let pure = service
            .plan(ToolKind::Extract, ToolRequestDto::Extract(request.clone()))
            .expect("纯规划不读盘");
        assert!(pure.errors.is_empty(), "{pure:?}");
        assert_eq!(
            pure.commands[0].output.as_deref(),
            Some(base.to_string_lossy().as_ref()),
            "纯规划只做批内去重，不检查已存在文件"
        );
        let prepared = service
            .plan_tool_prepared(ToolKind::Extract, ToolRequestDto::Extract(request.clone()))
            .expect("prepare 规划");
        assert!(prepared.errors.is_empty(), "{:?}", prepared.errors);
        assert_eq!(
            prepared.commands[0].output.as_deref(),
            Some(expected_first.as_path()),
            "prepare 应为已存在输出生成 `_1` 新路径"
        );
        assert!(!expected_first.exists());

        // run_extract：不得覆盖已有输出；旧文件内容保持不变，新输出为 `_1`。
        let run_id = service.run_extract(&request).expect("run_extract 应启动");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(
            dto.outputs,
            vec![expected_first.to_string_lossy().into_owned()],
            "应报告 `_1` 输出"
        );
        assert_eq!(
            std::fs::read(&base).expect("读旧输出"),
            b"old-content",
            "已存在输出绝不能被覆盖"
        );
        assert!(expected_first.is_file());

        // 再次运行：`_1` 已存在 → 选择 `_2`；旧输出与 `_1` 都保留。
        let expected_second = {
            let stem = base
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .expect("输出应有文件名");
            let extension = base
                .extension()
                .map(|extension| format!(".{}", extension.to_string_lossy()))
                .unwrap_or_default();
            output_dir.join(format!("{stem}_2{extension}"))
        };
        let ToolRunResponse::Run { run_id } = service
            .run(ToolKind::Extract, ToolRequestDto::Extract(request.clone()))
            .expect("第二次 run 应启动")
        else {
            panic!("抽流应返回 run");
        };
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(
            dto.outputs,
            vec![expected_second.to_string_lossy().into_owned()],
            "run 路径同样应执行 prepare 的唯一命名（不覆盖）"
        );
        assert_eq!(std::fs::read(&base).expect("读旧输出"), b"old-content");
        assert!(expected_first.is_file());
        assert!(expected_second.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_extract_honors_confirmed_explicit_output_and_rejects_source_overwrite() {
        let dir = test_dir("start-extract-confirmed");
        let script = r#"#!/bin/sh
for arg in "$@"; do out="$arg"; done
case "$out" in
  -*) exit 0 ;;
esac
printf 'new-content' > "$out"
exit 0
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, script, "#!/bin/sh\nexit 1\n");
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"source").expect("写源文件");
        let output = dir.join("out.aac");
        std::fs::write(&output, b"old-content").expect("预置已存在输出");

        // 显式命令（桌面单目标经另存对话框确认覆盖）仍按确认语义覆盖已有输出。
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "确认覆盖抽流",
            Some(output.clone()),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn ExtractSink> = Arc::new(recorder);
        let run_id = service
            .start_extract(source.clone(), vec![command], 1.0, Some(sink))
            .expect("已确认的显式输出应允许启动");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(
            std::fs::read(&output).expect("读输出"),
            b"new-content",
            "显式确认输出的覆盖语义应保持（与旧桌面另存对话框一致）"
        );
        assert!(handle.has_event("extract_finish:false"));

        // 输出覆盖源文件：无论显式与否都必须拒绝。
        let err = service
            .start_extract(
                source.clone(),
                vec![ToolCommand::new(
                    ToolProgram::Ffmpeg,
                    vec![source.to_string_lossy().into_owned()],
                    "覆盖源文件抽流",
                    Some(source.clone()),
                )],
                1.0,
                None,
            )
            .expect_err("输出等于源文件必须被拒绝");
        assert!(err.contains("输出文件不能覆盖源文件"), "{err}");
        assert_eq!(
            std::fs::read(&source).expect("读源文件"),
            b"source",
            "拒绝后源文件不得被改动"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ---- 统一质量引擎（Q-01/Q-02/Q-03/Q-05） ---------------------------------

    /// 测试用 36 秒 / 900 帧（25fps）媒体信息。
    fn engine_media(duration_seconds: f64, rate: &str) -> MediaInfo {
        let mut media = load_media_fixture("tools_quality_media.json");
        media.format.duration = Some(duration_seconds);
        for stream in &mut media.streams {
            if stream.codec_type == "video" {
                stream.r_frame_rate = Some(rate.to_owned());
                stream.avg_frame_rate = Some(rate.to_owned());
                stream.fps = None;
                stream.duration = Some(duration_seconds);
            }
        }
        media
    }

    #[allow(clippy::too_many_arguments)]
    fn engine_job(
        dir: &Path,
        metrics: Vec<QualityMetric>,
        sampling: QualitySampling,
        media: &MediaInfo,
        candidate_media: &MediaInfo,
    ) -> (QualityJob, Vec<QualityCommand>) {
        engine_job_with(
            dir,
            "/videos/ref.mkv",
            media,
            metrics,
            sampling,
            &[("/videos/dist.mkv", candidate_media)],
            Some(1),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn engine_job_with(
        dir: &Path,
        reference: &str,
        reference_media: &MediaInfo,
        metrics: Vec<QualityMetric>,
        sampling: QualitySampling,
        candidates: &[(&str, &MediaInfo)],
        threads: Option<u32>,
    ) -> (QualityJob, Vec<QualityCommand>) {
        let job = QualityJob {
            reference: PathBuf::from(reference),
            reference_media: Some(reference_media.clone()),
            candidates: candidates
                .iter()
                .map(|(path, media)| QualityCandidate::new(*path, Some((*media).clone())))
                .collect(),
            metrics,
            model: None,
            subsample: 1,
            pool: VmafPool::Mean,
            start: 0.0,
            duration: None,
            stats_dir: dir.join("tmp").join("quality-stats"),
            threads,
            vmaf_cuda: false,
            sampling,
            trim: QualityTrim::default(),
            seed: Some(42),
            unified: true,
        };
        std::fs::create_dir_all(&job.stats_dir).expect("创建质量统计目录");
        let commands = quality::plan_jobs(&job).expect("规划兼容命令");
        (job, commands)
    }

    /// 从滤镜图的 `trim=start_pts/end_pts` 与 `showinfo@checkN` 生成对齐校验行。
    fn showinfo_from_graph_snippet(frame_us: i64) -> String {
        format!(
            r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | grep -oE 'showinfo@check[0-9]+' | grep -oE '[0-9]+' | head -n1)
  [ -n "$id" ] || continue
  range=$(printf '%s\n' "$line" | grep -oE 'trim=start_pts=[0-9]+:end_pts=[0-9]+' | head -n1)
  start=$(printf '%s\n' "$range" | sed -E 's/.*start_pts=([0-9]+).*/\1/')
  end=$(printf '%s\n' "$range" | sed -E 's/.*end_pts=([0-9]+).*/\1/')
  awk -v id="$id" -v start="$start" -v end="$end" -v step={frame_us} 'BEGIN{{n=int((end-start)/step); for(i=0;i<n;i++) printf "[Parsed_showinfo @ 0] showinfo@check%d n: %d pts: %d pts_time:0\n", id, i, start+i*step}}' >&2
done < "$graph"
"#
        )
    }

    fn shared_graph_extract_script() -> &'static str {
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  i=0
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    case "$i" in
      0) {metric0} ;;
      1) {metric1} ;;
    esac
    i=$((i+1))
  done
fi
{extra}
exit 0
"#
    }

    fn engine_invocations(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("filter_complex"))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn quality_engine_shares_decode_across_metrics_and_sums_in_error_domain() {
        let dir = test_dir("quality-engine-shared");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = shared_graph_extract_script()
            .replace("{inv}", &invocations.to_string_lossy())
            .replace("{graph}", &graph_copy.to_string_lossy())
            .replace(
                "{metric0}",
                r#"printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.123456\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=50.654321\nframe:2 pts:2 pts_time:0.08\nlavfi.psnr.psnr_avg=40.123456\nframe:3 pts:3 pts_time:0.12\nlavfi.psnr.psnr_avg=50.654321\n' > "$path""#,
            )
            .replace(
                "{metric1}",
                r#"printf 'n:1 Y:0.99 U:0.99 V:0.99 All:0.900000 (dB:0)\nn:2 Y:0.99 U:0.99 V:0.99 All:0.920000 (dB:0)\nn:3 Y:0.99 U:0.99 V:0.99 All:0.940000 (dB:0)\nn:4 Y:0.99 U:0.99 V:0.99 All:0.960000 (dB:0)\n' > "$path""#,
            )
            .replace("{extra}", "");
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let (job, commands) = engine_job(
            &dir,
            vec![QualityMetric::Psnr, QualityMetric::Ssim],
            QualitySampling::full(),
            &media,
            &media,
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交统一引擎质量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 2, "{results:?}");
        let psnr = results
            .iter()
            .find(|(_, metric, _)| *metric == QualityMetric::Psnr)
            .map(|(_, _, result)| result.clone())
            .expect("PSNR 结果");
        let ssim = results
            .iter()
            .find(|(_, metric, _)| *metric == QualityMetric::Ssim)
            .map(|(_, _, result)| result.clone())
            .expect("SSIM 结果");
        // Q-05：PSNR 在均方误差域汇总，帧值来自高精度 metadata（非两位小数 stats）。
        let expected_psnr = -10.0
            * ((10f64.powf(-40.123456 / 10.0) * 2.0 + 10f64.powf(-50.654321 / 10.0) * 2.0) / 4.0)
                .log10();
        assert!(
            (psnr.summary.expect("PSNR 汇总") - expected_psnr).abs() < 1e-9,
            "PSNR={:?} expected={expected_psnr}",
            psnr.summary
        );
        assert_eq!(
            psnr.frames,
            vec![
                (0, 40.123456),
                (1, 50.654321),
                (2, 40.123456),
                (3, 50.654321)
            ]
        );
        assert!(!psnr.sampled);
        assert_eq!(psnr.error, None);
        assert_eq!(psnr.processed_frames, 4);
        assert_eq!(psnr.total_frames, 4);
        assert_eq!(psnr.frame_step, 1);
        assert_eq!(psnr.first_frame, 0);
        assert!((psnr.start_seconds - 0.0).abs() < 1e-9);
        assert!((ssim.summary.expect("SSIM 汇总") - 0.93).abs() < 1e-9);
        assert_eq!(ssim.frames.len(), 4);
        assert_eq!(ssim.total_frames, 4);
        // Q-01：两个指标共享一次 FFmpeg 解码与同一滤镜图。
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 1, "多指标应共享一次 FFmpeg：{calls:?}");
        assert!(calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        assert!(calls[0].contains("-/filter_complex"), "{}", calls[0]);
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(graph.contains("psnr=eof_action=endall"), "{graph}");
        assert!(graph.contains("ssim=eof_action=endall"), "{graph}");
        assert_eq!(
            calls[0].matches("-i ").count(),
            2,
            "两路输入只登记一次：{graph}"
        );
        assert!(
            !handle
                .0
                .quality_failures
                .lock()
                .unwrap()
                .iter()
                .any(|_| true)
        );
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(
            logs.contains(&quality::format_score_text(expected_psnr, None)),
            "日志成绩应为 5 位有效数字：{logs}"
        );
        assert!(logs.contains("共享解码"), "{logs}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_full_vmaf_uses_selected_pool_and_shared_decode() {
        let dir = test_dir("quality-engine-vmaf-full");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = shared_graph_extract_script()
            .replace("{inv}", &invocations.to_string_lossy())
            .replace("{graph}", &graph_copy.to_string_lossy())
            .replace(
                "{metric0}",
                r#"printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=42.000000\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=42.000000\nframe:2 pts:2 pts_time:0.08\nlavfi.psnr.psnr_avg=42.000000\nframe:3 pts:3 pts_time:0.12\nlavfi.psnr.psnr_avg=42.000000\n' > "$path""#,
            )
            .replace(
                "{metric1}",
                r#"printf '{"version":"3.0.0","frames":[{"frameNum":0,"metrics":{"vmaf":90.0}},{"frameNum":1,"metrics":{"vmaf":85.0}},{"frameNum":2,"metrics":{"vmaf":95.0}},{"frameNum":3,"metrics":{"vmaf":80.0}}],"pooled_metrics":{"vmaf":{"mean":87.5,"min":80.0}}}' > "$path""#,
            )
            .replace("{extra}", "");
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let mut job = engine_job(
            &dir,
            vec![QualityMetric::Psnr, QualityMetric::Vmaf],
            QualitySampling::full(),
            &media,
            &media,
        )
        .0;
        job.pool = VmafPool::Min;
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交 VMAF 共享评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        let vmaf = results
            .iter()
            .find(|(_, metric, _)| *metric == QualityMetric::Vmaf)
            .map(|(_, _, result)| result.clone())
            .expect("VMAF 结果");
        assert_eq!(vmaf.summary, Some(80.0), "VMAF min 池化在误差域/最小值汇总");
        assert_eq!(vmaf.error, None);
        assert!(!vmaf.sampled);
        assert_eq!(vmaf.frames.len(), 4);
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(graph.contains("libvmaf="), "{graph}");
        assert!(graph.contains("pool=min"), "{graph}");
        assert_eq!(engine_invocations(&invocations).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_sampling_uses_stratified_targets_and_2se() {
        let dir = test_dir("quality-engine-sampling");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let table = StratifiedFrameTable::new(StratifiedTableParams {
            count: 900,
            fps: 25.0,
            vmaf_goal: 0.1,
            seed: 42,
        });
        assert_eq!(table.width, 3);
        let targets: Vec<u32> = table.new_targets(0, 2);
        assert_eq!(targets.len(), 600);
        let min_input = *targets.first().expect("目标首帧") as i64;
        let max_input = *targets.last().expect("目标末帧") as i64;
        let span = max_input - min_input;
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    awk -v rows=600 'BEGIN{{for(i=0;i<rows;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}}}' > "$path"
  done
fi
awk -v min={min_input} -v span={span} 'BEGIN{{for(n=0;n<=span;n++){{printf "[Parsed_showinfo_1 @ 0] showinfo@check0 n: %d pts: %d pts_time:0\n", n, (min+n)*40000; printf "[Parsed_showinfo_2 @ 0] showinfo@check1 n: %d pts: %d pts_time:0\n", n, (min+n)*40000}}}}' >&2
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let mut sampling = QualitySampling::full();
        sampling.ssim = 0.5;
        let (job, commands) = engine_job(&dir, vec![QualityMetric::Ssim], sampling, &media, &media);
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交抽样质量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        let result = &results[0].2;
        assert!(result.sampled, "应标记为抽样估计值");
        assert_eq!(result.processed_frames, 600);
        assert_eq!(result.total_frames, 900);
        assert_eq!(result.frame_step, 1);
        let error = result.error.expect("抽样应带 2SE");
        assert!(error > 0.0 && error < 0.5, "2SE={error}");
        // 与 core 统计模块对同一批抽样帧的汇总一致。
        let rows: Vec<FrameScore> = targets
            .iter()
            .enumerate()
            .map(|(index, frame)| FrameScore {
                frame: *frame,
                value: format!("{:.4}", 0.8 + 0.0001 * index as f64)
                    .parse::<f64>()
                    .expect("解析值"),
                ..FrameScore::default()
            })
            .collect();
        let expected = ffmpegfreeui_rs_core::tools::quality::summarize_scores(
            &rows,
            StatsMetric::Ssim,
            900,
            3,
            2,
            false,
            VmafPool::Mean,
        )
        .expect("核心汇总");
        assert!((result.summary.expect("汇总") - expected.score).abs() < 1e-9);
        assert!((error - expected.error.expect("2SE")).abs() < 1e-9);
        // 帧号是稀疏的分层目标帧（与分层帧表一致）。
        let frames: Vec<u32> = result.frames.iter().map(|(frame, _)| *frame).collect();
        assert_eq!(frames, targets);
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(graph.contains("select='"), "{graph}");
        assert!(graph.contains("showinfo@check0=checksum=0"), "{graph}");
        assert!(graph.contains("trim=start_pts="), "{graph}");
        assert_eq!(
            engine_invocations(&invocations).len(),
            1,
            "命中 2SE 后应停止"
        );
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(logs.contains("随机种子=42"), "{logs}");
        assert!(logs.contains("第 1 轮"), "{logs}");
        assert!(logs.contains("抽样 600/900 帧"), "{logs}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_sampled_vmaf_locks_pool_and_subsample() {
        let dir = test_dir("quality-engine-vmaf-sampled");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let table = StratifiedFrameTable::new(StratifiedTableParams {
            count: 900,
            fps: 25.0,
            vmaf_goal: 0.5,
            seed: 42,
        });
        assert_eq!(table.width, 6);
        let targets: Vec<u32> = table.new_targets(0, 2);
        let targets_i32: Vec<i32> = targets.iter().map(|frame| *frame as i32).collect();
        let params = quality::BranchInputParams {
            metric: QualityMetric::Vmaf,
            reference_first: 0,
            candidate_first: 0,
            reference_count: 900,
            candidate_count: 900,
            reference_fps: 25.0,
            targets: &targets_i32,
            sampled: true,
            frame_step: 5,
        };
        let (input_frames, step) = quality::branch_input_frames(&params);
        assert_eq!(step, 1, "抽样 VMAF 锁定 n_subsample=1");
        let rows_count = input_frames.len();
        let min_input = *input_frames.first().expect("输入首帧") as i64;
        let max_input = *input_frames.last().expect("输入末帧") as i64;
        let span = max_input - min_input;
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    awk -v rows={rows_count} 'BEGIN{{printf "{{\"version\":\"3.0.0\",\"frames\":["; for(r=0;r<rows;r++){{if(r>0)printf ","; printf "{{\"frameNum\":%d,\"metrics\":{{\"vmaf\":%.1f}}}}", r, 80.0+((r%13)*0.5)}} printf "]}}"}}' > "$path"
  done
fi
awk -v min={min_input} -v span={span} 'BEGIN{{for(n=0;n<=span;n++){{printf "[Parsed_showinfo_1 @ 0] showinfo@check0 n: %d pts: %d pts_time:0\n", n, (min+n)*40000; printf "[Parsed_showinfo_2 @ 0] showinfo@check1 n: %d pts: %d pts_time:0\n", n, (min+n)*40000}}}}' >&2
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let mut sampling = QualitySampling::full();
        sampling.vmaf = 0.5;
        let (mut job, _) = engine_job(&dir, vec![QualityMetric::Vmaf], sampling, &media, &media);
        job.pool = VmafPool::Min;
        job.subsample = 5;
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交抽样 VMAF 评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        let result = results
            .first()
            .map(|(_, _, result)| result.clone())
            .expect("VMAF 抽样结果");
        assert!(result.sampled);
        assert_eq!(result.processed_frames, targets.len() as u32);
        assert_eq!(result.total_frames, 900);
        assert_eq!(result.frame_step, 1, "抽样 VMAF 帧间隔固定 1");
        // 邻帧映射：目标帧的值来自其所在行（含时域邻帧）。
        let mut expected_rows = Vec::new();
        let mut cursor = 0usize;
        for (row, input) in input_frames.iter().enumerate() {
            if cursor < targets_i32.len() && *input == targets_i32[cursor] {
                let value = format!("{:.1}", 80.0 + (row % 13) as f64 * 0.5)
                    .parse::<f64>()
                    .expect("解析值");
                expected_rows.push(FrameScore {
                    frame: targets[cursor],
                    value,
                    ..FrameScore::default()
                });
                cursor += 1;
            }
        }
        assert_eq!(cursor, targets_i32.len());
        let expected = ffmpegfreeui_rs_core::tools::quality::summarize_scores(
            &expected_rows,
            StatsMetric::Vmaf,
            900,
            6,
            2,
            false,
            VmafPool::Mean,
        )
        .expect("核心汇总");
        assert!(
            (result.summary.expect("汇总") - expected.score).abs() < 1e-9,
            "VMAF 抽样应按 mean 汇总：{:?} vs {}",
            result.summary,
            expected.score
        );
        assert!((result.error.expect("2SE") - expected.error.expect("2SE")).abs() < 1e-9);
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(graph.contains("pool=mean"), "{graph}");
        assert!(graph.contains("n_subsample=1"), "{graph}");
        assert!(!graph.contains("pool=min"), "{graph}");
        assert!(!graph.contains("n_subsample=5"), "{graph}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_unpairable_sampling_reports_clear_error() {
        let dir = test_dir("quality-engine-unpairable");
        let invocations = dir.join("invocations.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            invocations.display()
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let reference_media = engine_media(36.0, "25/1");
        // 候选媒体帧率不同（24fps）→ 逐帧时间戳无法配对。
        let candidate_media = engine_media(36.0, "24/1");
        let mut sampling = QualitySampling::full();
        sampling.ssim = 0.5;
        let (job, commands) = engine_job(
            &dir,
            vec![QualityMetric::Ssim],
            sampling,
            &reference_media,
            &candidate_media,
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交不可配对抽样");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].1, QualityMetric::Ssim);
        assert_eq!(
            failures[0].2,
            "无法对齐抽样帧，请检查帧率和时间戳，或将 2SE 上限设为 0"
        );
        assert!(
            handle.0.quality_results.lock().unwrap().is_empty(),
            "不可配对时不得静默退回全量"
        );
        assert!(
            engine_invocations(&invocations).is_empty(),
            "抽样项在不可配对时不得启动 FFmpeg"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_isolates_prefailed_vmaf_without_ffmpeg_and_runs_other_metrics() {
        let dir = test_dir("quality-engine-prefail");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = shared_graph_extract_script()
            .replace("{inv}", &invocations.to_string_lossy())
            .replace("{graph}", &graph_copy.to_string_lossy())
            .replace(
                "{metric0}",
                r#"printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=41.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\nframe:2 pts:2 pts_time:0.08\nlavfi.psnr.psnr_avg=41.0\nframe:3 pts:3 pts_time:0.12\nlavfi.psnr.psnr_avg=41.0\n' > "$path""#,
            )
            .replace("{metric1}", ":")
            .replace("{extra}", "");
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let mut job = engine_job(
            &dir,
            vec![QualityMetric::Psnr, QualityMetric::Vmaf],
            QualitySampling::full(),
            &media,
            &media,
        )
        .0;
        job.model = Some(quality::VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h"));
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划命令");
        assert!(
            commands
                .iter()
                .any(|command| command.metric == QualityMetric::Vmaf
                    && command.prefailed.as_deref() == Some(VMAF_NON_HDR_ERROR))
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交预失败隔离评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "PSNR 应照常完成：{results:?}");
        assert_eq!(results[0].1, QualityMetric::Psnr);
        assert_eq!(results[0].2.summary, Some(41.0));
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].1, QualityMetric::Vmaf);
        assert_eq!(failures[0].2, VMAF_NON_HDR_ERROR);
        assert_eq!(engine_invocations(&invocations).len(), 1);
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(
            !graph.contains("libvmaf"),
            "预失败 VMAF 不得进入滤镜图：{graph}"
        );
        assert!(graph.contains("psnr="), "{graph}");
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(logs.contains("非HDR，HDR模型但是是非HDR源"), "{logs}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_applies_start_and_duration_bounds() {
        let dir = test_dir("quality-engine-bounds");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = shared_graph_extract_script()
            .replace("{inv}", &invocations.to_string_lossy())
            .replace("{graph}", &graph_copy.to_string_lossy())
            .replace(
                "{metric0}",
                r#"printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=44.0\n' > "$path""#,
            )
            .replace("{metric1}", ":")
            .replace("{extra}", "");
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let mut job = engine_job(
            &dir,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &media,
            &media,
        )
        .0;
        job.start = 1.0;
        job.duration = Some(1.0);
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交带起止区间的评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let invocations_text = std::fs::read_to_string(&invocations).expect("读取调用记录");
        assert!(
            invocations_text.contains("-ss 1.000000"),
            "{invocations_text}"
        );
        assert!(
            invocations_text.contains("-t 1.000000"),
            "{invocations_text}"
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1);
        let result = &results[0].2;
        assert!(
            (result.start_seconds - 1.0).abs() < 1e-9,
            "{:?}",
            result.start_seconds
        );
        assert_eq!(result.frames, vec![(0, 40.0), (1, 44.0)]);
        assert_eq!(result.first_frame, 25, "master 25fps 下 1 秒起点为第 25 帧");
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(logs.contains("有效区间 [1.000000, 2.000000) 秒"), "{logs}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn quality_engine_real_ffmpeg_shared_sampling_and_vmaf_if_configured() {
        let Ok(ffmpeg_env) = std::env::var("FFMPEGFREEUI_RS_TEST_QUALITY_FFMPEG") else {
            return;
        };
        let ffmpeg = PathBuf::from(&ffmpeg_env);
        let ffprobe = ffmpeg.with_file_name("ffprobe");
        if !ffmpeg.is_file() || !ffprobe.is_file() {
            return;
        }
        let dir = test_dir("quality-engine-real");
        let make_clip = |path: &Path, extra: &[&str]| {
            let out = Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x240:rate=30:duration=25",
                ])
                .args(extra)
                .args(["-c:v", "mpeg4", "-q:v", "3", "-pix_fmt", "yuv420p"])
                .arg(path)
                .output()
                .expect("运行真实 ffmpeg 生成测试素材");
            assert!(
                out.status.success(),
                "生成素材失败：{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let reference_path = dir.join("ref.mp4");
        let candidate_path = dir.join("dist.mp4");
        make_clip(&reference_path, &[]);
        make_clip(
            &candidate_path,
            &["-vf", "scale=320:240,eq=brightness=0.01"],
        );
        let service = service_with_quality_resources(
            &FfmpegPaths {
                ffmpeg: ffmpeg.clone(),
                ffprobe: ffprobe.clone(),
                ffplay: None,
            },
            &dir.join("tmp"),
            FakeResources::ample(),
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let reference_media = service
            .probe_media(FfmpegFeature::Quality, &reference_path)
            .expect("探测参考素材");
        let candidate_media = service
            .probe_media(FfmpegFeature::Quality, &candidate_path)
            .expect("探测对比素材");
        assert_eq!(
            reference_media
                .primary_video()
                .and_then(|video| video.frame_rate()),
            Some(30.0)
        );

        // 1) 三指标共享解码 + 默认自适应抽样（2SE 阈值/时间轴/showinfo 对齐/误差域汇总）。
        let handle = RecordingSink::default();
        let sink: Arc<dyn QualitySink> = Arc::new(handle.clone());
        let job = QualityJob {
            reference: reference_path.clone(),
            reference_media: Some(reference_media.clone()),
            candidates: vec![QualityCandidate::new(
                candidate_path.clone(),
                Some(candidate_media.clone()),
            )],
            metrics: vec![
                QualityMetric::Psnr,
                QualityMetric::Ssim,
                QualityMetric::Xpsnr,
            ],
            model: None,
            subsample: 1,
            pool: VmafPool::Mean,
            start: 0.0,
            duration: None,
            stats_dir: dir.join("stats-shared"),
            threads: Some(2),
            vmaf_cuda: false,
            sampling: QualitySampling::default(),
            trim: QualityTrim::default(),
            seed: Some(7),
            unified: true,
        };
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let run_id = service
            .start_quality(
                job,
                commands,
                "真实 ffmpeg 共享抽样".to_owned(),
                false,
                Some(sink),
            )
            .expect("提交共享抽样评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert!(
            failures.is_empty(),
            "真实 ffmpeg 共享抽样失败：{failures:?}"
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 3, "{results:?}");
        for (_, metric, result) in &results {
            let summary = result
                .summary
                .unwrap_or_else(|| panic!("{metric:?} 缺少汇总"));
            assert!(summary.is_finite(), "{metric:?} 汇总非有限");
            assert!(!result.frames.is_empty(), "{metric:?} 缺少逐帧数据");
            let frames: Vec<u32> = result.frames.iter().map(|(frame, _)| *frame).collect();
            assert!(
                frames.windows(2).all(|pair| pair[0] < pair[1]),
                "帧号应严格递增"
            );
            if result.sampled {
                assert!(result.error.is_some(), "{metric:?} 抽样应带 2SE");
                assert!(
                    result.processed_frames < result.total_frames,
                    "{metric:?} 抽样帧数应小于总帧数：{result:?}"
                );
            }
            assert!(
                result.total_frames >= 700,
                "{metric:?} 总帧数异常：{}",
                result.total_frames
            );
        }
        let psnr = results
            .iter()
            .find(|(_, metric, _)| *metric == QualityMetric::Psnr)
            .map(|(_, _, result)| result.clone())
            .expect("PSNR 结果");
        assert!(
            psnr.frames
                .iter()
                .all(|(_, value)| (25.0..60.0).contains(value) || *value == 100.0),
            "PSNR 帧值范围异常：{:?}",
            &psnr.frames[..psnr.frames.len().min(5)]
        );
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(logs.contains("共享解码"), "{logs}");

        // 2) 关闭抽样回全量 + VMAF 全量（真实 libvmaf JSON/模型）。
        let handle = RecordingSink::default();
        let sink: Arc<dyn QualitySink> = Arc::new(handle.clone());
        let job = QualityJob {
            reference: reference_path.clone(),
            reference_media: Some(reference_media),
            candidates: vec![QualityCandidate::new(candidate_path, Some(candidate_media))],
            metrics: vec![QualityMetric::Psnr, QualityMetric::Vmaf],
            model: Some(quality::VmafModel::builtin("vmaf_v0.6.1")),
            subsample: 1,
            pool: VmafPool::Mean,
            start: 0.0,
            duration: None,
            stats_dir: dir.join("stats-full"),
            threads: Some(2),
            vmaf_cuda: false,
            sampling: QualitySampling::full(),
            trim: QualityTrim::default(),
            seed: None,
            unified: true,
        };
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let run_id = service
            .start_quality(
                job,
                commands,
                "真实 ffmpeg 全量".to_owned(),
                false,
                Some(sink),
            )
            .expect("提交全量评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert!(failures.is_empty(), "真实 ffmpeg 全量失败：{failures:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        let vmaf = results
            .iter()
            .find(|(_, metric, _)| *metric == QualityMetric::Vmaf)
            .map(|(_, _, result)| result.clone())
            .expect("VMAF 结果");
        assert!(!vmaf.sampled);
        assert_eq!(vmaf.error, None);
        assert!(
            vmaf.summary
                .is_some_and(|value| value > 30.0 && value <= 100.0)
        );
        assert!(
            vmaf.frames.len() >= 700,
            "VMAF 应产出全部帧：{}",
            vmaf.frames.len()
        );
        let psnr = results
            .iter()
            .find(|(_, metric, _)| *metric == QualityMetric::Psnr)
            .map(|(_, _, result)| result.clone())
            .expect("PSNR 结果");
        assert!(!psnr.sampled);
        assert!(psnr.frames.len() >= 700);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_real_ffmpeg_multi_candidate_shared_if_configured() {
        let Ok(ffmpeg_env) = std::env::var("FFMPEGFREEUI_RS_TEST_QUALITY_FFMPEG") else {
            return;
        };
        let ffmpeg = PathBuf::from(&ffmpeg_env);
        let ffprobe = ffmpeg.with_file_name("ffprobe");
        if !ffmpeg.is_file() || !ffprobe.is_file() {
            return;
        }
        let dir = test_dir("quality-engine-real-multi");
        let make_clip = |path: &Path, extra: &[&str]| {
            let out = Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=320x240:rate=30:duration=8",
                ])
                .args(extra)
                .args(["-c:v", "mpeg4", "-q:v", "3", "-pix_fmt", "yuv420p"])
                .arg(path)
                .output()
                .expect("运行真实 ffmpeg 生成测试素材");
            assert!(
                out.status.success(),
                "生成素材失败：{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        let reference_path = dir.join("ref.mp4");
        let candidate_a = dir.join("cand-a.mp4");
        let candidate_b = dir.join("cand-b.mp4");
        make_clip(&reference_path, &[]);
        make_clip(&candidate_a, &["-vf", "scale=320:240,eq=brightness=0.01"]);
        make_clip(&candidate_b, &["-vf", "scale=320:240,eq=brightness=0.03"]);
        // 用真实 ffmpeg/ffprobe，资源探针仍为充足容量的假探针。
        let service = service_with_quality_resources(
            &FfmpegPaths {
                ffmpeg: ffmpeg.clone(),
                ffprobe: ffprobe.clone(),
                ffplay: None,
            },
            &dir.join("tmp"),
            FakeResources::ample(),
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let reference_media = service
            .probe_media(FfmpegFeature::Quality, &reference_path)
            .expect("探测参考素材");
        let media_a = service
            .probe_media(FfmpegFeature::Quality, &candidate_a)
            .expect("探测候选 A");
        let media_b = service
            .probe_media(FfmpegFeature::Quality, &candidate_b)
            .expect("探测候选 B");
        let reference_text = reference_path.to_string_lossy().into_owned();
        let candidate_a_text = candidate_a.to_string_lossy().into_owned();
        let candidate_b_text = candidate_b.to_string_lossy().into_owned();
        let sampling = QualitySampling {
            psnr: 1.0e9,
            ssim: 1.0e9,
            vmaf: 0.0,
            xpsnr: 0.0,
        };
        let run_job = |job: QualityJob, commands: Vec<QualityCommand>, label: &str| {
            let handle = RecordingSink::default();
            let sink: Arc<dyn QualitySink> = Arc::new(handle.clone());
            let run_id = service
                .start_quality(job, commands, label.to_owned(), false, Some(sink))
                .unwrap_or_else(|error| panic!("{label} 启动失败：{error}"));
            let dto = wait_run_done(&service, &run_id);
            assert_eq!(dto.state, ApiRunState::Completed, "{label}: {dto:?}");
            let failures = handle.0.quality_failures.lock().unwrap().clone();
            assert!(failures.is_empty(), "{label} 失败：{failures:?}");
            handle
        };
        let (job, commands) = engine_job_with(
            &dir.join("shared"),
            &reference_text,
            &reference_media,
            vec![QualityMetric::Psnr, QualityMetric::Ssim],
            sampling,
            &[(&candidate_a_text, &media_a), (&candidate_b_text, &media_b)],
            Some(16),
        );
        let shared = run_job(job, commands, "shared");
        let shared_logs = shared.0.quality_logs.lock().unwrap().join("\n");
        let window_lines: Vec<&str> = shared_logs
            .lines()
            .filter(|line| line.starts_with("共享解码："))
            .collect();
        assert_eq!(
            window_lines.len(),
            1,
            "两个同步候选应只执行一个共享窗口：{shared_logs}"
        );
        assert!(
            window_lines[0].contains("3 路输入"),
            "共享窗口应含参考 + 两候选：{shared_logs}"
        );
        assert!(
            window_lines[0].contains("4 个分支"),
            "共享窗口应含两候选各两个指标分支：{shared_logs}"
        );
        assert!(
            shared_logs.lines().any(|line| {
                line.starts_with("文件：")
                    && line.contains(&candidate_a_text)
                    && line.contains(&candidate_b_text)
            }),
            "窗口日志应列出两个候选：{shared_logs}"
        );
        let shared_results = shared.0.quality_results.lock().unwrap().clone();
        assert_eq!(shared_results.len(), 4, "{shared_results:?}");
        for (candidate_text, candidate_media) in
            [(&candidate_a_text, &media_a), (&candidate_b_text, &media_b)]
        {
            let (job, commands) = engine_job_with(
                &dir.join(format!(
                    "base-{}",
                    Path::new(candidate_text)
                        .file_stem()
                        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
                )),
                &reference_text,
                &reference_media,
                vec![QualityMetric::Psnr, QualityMetric::Ssim],
                sampling,
                &[(candidate_text, candidate_media)],
                Some(16),
            );
            let baseline = run_job(job, commands, "baseline");
            let baseline_results = baseline.0.quality_results.lock().unwrap().clone();
            assert_eq!(baseline_results.len(), 2, "{baseline_results:?}");
            for metric in [QualityMetric::Psnr, QualityMetric::Ssim] {
                let shared_result = shared_results
                    .iter()
                    .find(|(path, item, _)| path == candidate_text && *item == metric)
                    .map(|(_, _, result)| result)
                    .unwrap_or_else(|| panic!("缺少共享结果 {candidate_text} {metric:?}"));
                let baseline_result = baseline_results
                    .iter()
                    .find(|(_, item, _)| *item == metric)
                    .map(|(_, _, result)| result)
                    .unwrap_or_else(|| panic!("缺少单候选基线 {candidate_text} {metric:?}"));
                assert_eq!(
                    shared_result.frames, baseline_result.frames,
                    "{candidate_text} {metric:?} 逐帧结果应与单候选一致"
                );
                assert_eq!(
                    shared_result.processed_frames,
                    baseline_result.processed_frames
                );
                assert_eq!(shared_result.total_frames, baseline_result.total_frames);
                assert_eq!(shared_result.sampled, baseline_result.sampled);
                let shared_summary = shared_result.summary.expect("共享汇总");
                let baseline_summary = baseline_result.summary.expect("基线汇总");
                assert!(
                    (shared_summary - baseline_summary).abs() < 1e-9,
                    "{candidate_text} {metric:?} 汇总不一致：{shared_summary} vs {baseline_summary}"
                );
                if let (Some(shared_error), Some(baseline_error)) =
                    (shared_result.error, baseline_result.error)
                {
                    assert!(
                        (shared_error - baseline_error).abs() < 1e-9,
                        "{candidate_text} {metric:?} 2SE 不一致：{shared_error} vs {baseline_error}"
                    );
                } else {
                    assert_eq!(shared_result.error, baseline_result.error);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_sampling_continues_rounds_until_census() {
        let dir = test_dir("quality-engine-rounds");
        let invocations = dir.join("invocations.log");
        let counter = dir.join("round.txt");
        let table = StratifiedFrameTable::new(StratifiedTableParams {
            count: 900,
            fps: 25.0,
            vmaf_goal: 0.1,
            seed: 42,
        });
        assert_eq!(table.width, 3);
        let targets1: Vec<u32> = table.new_targets(0, 2);
        assert_eq!(targets1.len(), 600);
        let rows1: Vec<FrameScore> = targets1
            .iter()
            .enumerate()
            .map(|(index, frame)| FrameScore {
                frame: *frame,
                value: format!("{:.4}", 0.8 + 0.0001 * index as f64)
                    .parse::<f64>()
                    .expect("解析"),
                ..FrameScore::default()
            })
            .collect();
        let first = ffmpegfreeui_rs_core::tools::quality::summarize_scores(
            &rows1,
            StatsMetric::Ssim,
            900,
            3,
            2,
            false,
            VmafPool::Mean,
        )
        .expect("首轮汇总");
        let first_error = first.error.expect("首轮应有 2SE");
        assert!(!first.can_stop(0.000_001), "首轮 2SE 应大于极小阈值");
        let depth2 = table.next_depth(2, Some(first_error), 0.000_001);
        assert_eq!(depth2, 3, "补样深度应推进到层宽");
        let targets2: Vec<u32> = table.new_targets(2, depth2);
        assert_eq!(targets2.len(), 300);
        let min1 = *targets1.first().expect("首帧") as i64;
        let span1 = *targets1.last().expect("末帧") as i64 - min1;
        let min2 = *targets2.first().expect("首帧") as i64;
        let span2 = *targets2.last().expect("末帧") as i64 - min2;
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
counter='{counter}'
if [ -n "$graph" ]; then
  round=$(cat "$counter" 2>/dev/null || echo 0)
  round=$((round+1))
  echo "$round" > "$counter"
  rows=600
  if [ "$round" != "1" ]; then rows=300; fi
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    awk -v rows="$rows" 'BEGIN{{for(i=0;i<rows;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}}}' > "$path"
  done
  if [ "$round" = "1" ]; then
    min={min1}; span={span1}
  else
    min={min2}; span={span2}
  fi
  awk -v min="$min" -v span="$span" 'BEGIN{{for(n=0;n<=span;n++){{printf "[Parsed_showinfo_1 @ 0] showinfo@check0 n: %d pts: %d pts_time:0\n", n, (min+n)*40000; printf "[Parsed_showinfo_2 @ 0] showinfo@check1 n: %d pts: %d pts_time:0\n", n, (min+n)*40000}}}}' >&2
fi
exit 0
"##,
            inv = invocations.display(),
            counter = counter.display(),
            min1 = min1,
            span1 = span1,
            min2 = min2,
            span2 = span2,
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let mut sampling = QualitySampling::full();
        sampling.ssim = 0.000_001;
        let (job, commands) = engine_job(&dir, vec![QualityMetric::Ssim], sampling, &media, &media);
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交多轮抽样");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(
            results.len(),
            1,
            "results={results:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let result = &results[0].2;
        assert_eq!(result.processed_frames, 900, "两轮补样后应覆盖全部帧");
        assert_eq!(result.total_frames, 900);
        assert!(!result.sampled, "普查后不再标记为抽样");
        assert_eq!(result.error, None);
        assert_eq!(result.frames.len(), 900);
        let sum = |count: usize| -> f64 {
            (0..count)
                .map(|index| {
                    format!("{:.4}", 0.8 + 0.0001 * index as f64)
                        .parse::<f64>()
                        .expect("解析")
                })
                .sum::<f64>()
        };
        let expected = (sum(600) + sum(300)) / 900.0;
        assert!(
            (result.summary.expect("汇总") - expected).abs() < 1e-9,
            "普查均值应合并两轮帧值：{:?} vs {expected}",
            result.summary
        );
        assert_eq!(engine_invocations(&invocations).len(), 2, "首轮 + 补样一轮");
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(logs.contains("第 1 轮"), "{logs}");
        assert!(logs.contains("第 2 轮"), "{logs}");
        assert!(
            logs.contains("普查") || logs.contains("抽样 900/900 帧") || logs.contains("0."),
            "{logs}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_falls_back_when_ffmpeg_lacks_branch_progress() {
        let dir = test_dir("quality-engine-no-progress");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
case " $* " in
  *" -stats_mux_pre "*) echo "Unrecognized option 'stats_mux_pre'." >&2; exit 1 ;;
esac
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.000000\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=42.000000\n' > "$path"
  done
fi
exit 0
"#,
            inv = invocations.display()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let (job, commands) = engine_job(
            &dir,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &media,
            &media,
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交能力回退评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(results[0].2.summary.is_some());
        let calls = engine_invocations(&invocations);
        assert_eq!(
            calls.len(),
            2,
            "首次因 stats_mux_pre 失败后应去掉该能力重试：{calls:?}"
        );
        assert!(calls[0].contains("-stats_mux_pre"), "{}", calls[0]);
        assert!(!calls[1].contains("-stats_mux_pre"), "{}", calls[1]);
        assert!(calls[1].contains("-map"), "{}", calls[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_hardware_failure_retries_software_decode() {
        let dir = test_dir("quality-engine-hw-fallback");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
case " $* " in
  *" -hwaccel auto "*) echo "hardware decode failed" >&2; exit 1 ;;
esac
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=44.000000\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=44.000000\n' > "$path"
  done
fi
exit 0
"#,
            inv = invocations.display()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let (job, commands) = engine_job(
            &dir,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &media,
            &media,
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交硬解回退评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].2.summary, Some(44.0));
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(
            logs.contains("硬件优先执行失败，改用软件解码，保留原评分模型。"),
            "{logs}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_cancel_marks_cancelled_without_results() {
        let dir = test_dir("quality-engine-cancel");
        let script = r#"#!/bin/sh
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=38.000000\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=39.000000\n' > "$path"
  done
fi
exec sleep 10
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, script, "#!/bin/sh\nexit 1\n");
        let media = load_media_fixture("tools_quality_media.json");
        let (job, commands) = engine_job(
            &dir,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &media,
            &media,
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交可取消评测");
        let got_live = wait_until(
            || {
                handle
                    .0
                    .live_appends
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, _, frames)| frames.len() >= 2)
            },
            Duration::from_secs(4),
        );
        assert!(got_live, "取消前应已发布实时帧");
        assert!(service.cancel_run(&run_id), "运行中取消应返回 true");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Cancelled, "{dto:?}");
        assert_eq!(*handle.0.quality_finish.lock().unwrap(), Some((true, None)));
        assert!(
            handle.0.quality_results.lock().unwrap().is_empty(),
            "取消不得产生汇总结果"
        );
        assert!(
            !handle
                .0
                .quality_cancelled_metrics
                .lock()
                .unwrap()
                .is_empty(),
            "取消应标记未完成指标"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_shares_one_reference_across_sync_candidates() {
        let dir = test_dir("quality-engine-sync-candidates");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let table = StratifiedFrameTable::new(StratifiedTableParams {
            count: 900,
            fps: 25.0,
            vmaf_goal: 0.1,
            seed: 42,
        });
        let targets = table.new_targets(0, 2);
        assert_eq!(targets.len(), 600);
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    awk -v rows=600 'BEGIN{{for(i=0;i<rows;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}}}' > "$path"
  done
fi
{showinfo}
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
            showinfo = showinfo_from_graph_snippet(40_000),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let mut sampling = QualitySampling::full();
        sampling.ssim = 0.5;
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Ssim],
            sampling,
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交多候选共享评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} logs={:?}",
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 2, "{results:?}");
        for (_, metric, result) in &results {
            assert_eq!(*metric, QualityMetric::Ssim);
            let frames: Vec<u32> = result.frames.iter().map(|(frame, _)| *frame).collect();
            assert_eq!(frames, targets, "两候选应共用同一分层目标");
            assert_eq!(result.total_frames, 900);
            assert_eq!(result.processed_frames, 600);
        }
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 1, "两个同步候选应共享一次 FFmpeg：{calls:?}");
        assert_eq!(
            calls[0].matches("-i ").count(),
            3,
            "参考 + 两个候选：{}",
            calls[0]
        );
        assert_eq!(
            calls[0].matches("/videos/ref.mkv").count(),
            1,
            "参考输入只登记一次：{}",
            calls[0]
        );
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(graph.contains("split=2"), "{graph}");
        assert_eq!(
            graph.matches("ssim=eof_action=endall").count(),
            2,
            "{graph}"
        );
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(logs.contains("共享解码：3 路输入"), "{logs}");
        let round_line = logs
            .lines()
            .find(|line| line.starts_with("第 1 轮"))
            .expect("应有一轮日志");
        assert!(
            round_line.contains("a.mkv") && round_line.contains("b.mkv"),
            "轮日志应同时列出两个候选：{round_line}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_multi_candidate_multi_metric_branch_mapping() {
        let dir = test_dir("quality-engine-branch-map");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  i=0
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    case "$i" in
      0) printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=41.0\n' > "$path" ;;
      1) printf 'n:1 Y:0.99 U:0.99 V:0.99 All:0.81 (dB:0)\n' > "$path" ;;
      2) printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=42.0\n' > "$path" ;;
      3) printf 'n:1 Y:0.99 U:0.99 V:0.99 All:0.82 (dB:0)\n' > "$path" ;;
    esac
    i=$((i+1))
  done
fi
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
        );
        let ffprobe = r#"#!/bin/sh
printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=1.000000|size=1000|flags=K__\n'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(1.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr, QualityMetric::Ssim],
            QualitySampling::full(),
            &[("/videos/a.png", &media), ("/videos/b.png", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交多候选多分支评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 4, "{results:?}");
        let summary = |path: &str, metric: QualityMetric| {
            results
                .iter()
                .find(|(candidate, item, _)| candidate == path && *item == metric)
                .and_then(|(_, _, result)| result.summary)
                .unwrap_or_else(|| panic!("缺少结果 {path} {metric:?}"))
        };
        assert!((summary("/videos/a.png", QualityMetric::Psnr) - 41.0).abs() < 1e-9);
        assert!((summary("/videos/a.png", QualityMetric::Ssim) - 0.81).abs() < 1e-9);
        assert!((summary("/videos/b.png", QualityMetric::Psnr) - 42.0).abs() < 1e-9);
        assert!((summary("/videos/b.png", QualityMetric::Ssim) - 0.82).abs() < 1e-9);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].matches("-i ").count(), 3, "{}", calls[0]);
        assert_eq!(calls[0].matches("-map ").count(), 4, "{}", calls[0]);
        assert!(
            calls[0].contains("-hwaccel none"),
            "图片路由永不硬解：{}",
            calls[0]
        );
        assert!(!calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert_eq!(
            graph.matches("psnr=eof_action=endall").count(),
            2,
            "{graph}"
        );
        assert_eq!(
            graph.matches("ssim=eof_action=endall").count(),
            2,
            "{graph}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_second_round_continues_only_unmet_candidates() {
        let dir = test_dir("quality-engine-second-round");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let counter = dir.join("round.txt");
        let table = StratifiedFrameTable::new(StratifiedTableParams {
            count: 900,
            fps: 25.0,
            vmaf_goal: 0.1,
            seed: 42,
        });
        let targets = table.new_targets(0, 2);
        assert_eq!(targets.len(), 600);
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  round=$(cat '{counter}' 2>/dev/null || echo 0)
  round=$((round+1))
  echo "$round" > '{counter}'
  i=0
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    if [ "$round" = "1" ]; then
      if [ "$i" = "0" ]; then
        awk 'BEGIN{{for(i=0;i<600;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}}}' > "$path"
      else
        awk 'BEGIN{{for(i=0;i<600;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.4+(i%2)*0.5}}}}' > "$path"
      fi
    else
      awk 'BEGIN{{for(i=0;i<300;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.6+0.0001*i}}}}' > "$path"
    fi
    i=$((i+1))
  done
fi
{showinfo}
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
            counter = counter.display(),
            showinfo = showinfo_from_graph_snippet(40_000),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let rows = |values: &dyn Fn(usize) -> f64| -> Vec<FrameScore> {
            targets
                .iter()
                .enumerate()
                .map(|(index, frame)| FrameScore {
                    frame: *frame,
                    value: values(index),
                    ..FrameScore::default()
                })
                .collect()
        };
        let a_error = ffmpegfreeui_rs_core::tools::quality::summarize_scores(
            &rows(&|index| 0.8 + 0.0001 * index as f64),
            StatsMetric::Ssim,
            900,
            3,
            2,
            false,
            VmafPool::Mean,
        )
        .expect("a 汇总")
        .error
        .expect("a 2SE");
        let b_error = ffmpegfreeui_rs_core::tools::quality::summarize_scores(
            &rows(&|index| 0.4 + (index % 2) as f64 * 0.5),
            StatsMetric::Ssim,
            900,
            3,
            2,
            false,
            VmafPool::Mean,
        )
        .expect("b 汇总")
        .error
        .expect("b 2SE");
        assert!(a_error < b_error, "a={a_error} b={b_error}");
        let mut sampling = QualitySampling::full();
        sampling.ssim = (a_error + b_error) / 2.0;
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Ssim],
            sampling,
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交多轮抽样");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 2, "{results:?}");
        let a = results
            .iter()
            .find(|(path, _, _)| path == "/videos/a.mkv")
            .map(|(_, _, result)| result.clone())
            .expect("a 结果");
        let b = results
            .iter()
            .find(|(path, _, _)| path == "/videos/b.mkv")
            .map(|(_, _, result)| result.clone())
            .expect("b 结果");
        assert!(a.sampled, "a 首轮满足 2SE 应直接提交：{a:?}");
        assert_eq!(a.processed_frames, 600);
        assert_eq!(b.processed_frames, 900, "b 应继续第二轮补样：{b:?}");
        assert!(!b.sampled);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 2, "{calls:?}");
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        let round1 = logs
            .lines()
            .find(|line| line.starts_with("第 1 轮"))
            .expect("首轮日志");
        let round2 = logs
            .lines()
            .find(|line| line.starts_with("第 2 轮"))
            .expect("次轮日志");
        assert!(
            round1.contains("a.mkv") && round1.contains("b.mkv"),
            "{round1}"
        );
        assert!(
            round2.contains("b.mkv") && !round2.contains("a.mkv"),
            "已完成候选不应进入后续轮次：{round2}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_sync_group_capacity_ramps_across_candidates() {
        let dir = test_dir("quality-engine-ramp");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=43.0\n' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let ffprobe = r#"#!/bin/sh
printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=1.000000|size=1000|flags=K__\n'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(1.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[
                ("/videos/a.png", &media),
                ("/videos/b.png", &media),
                ("/videos/c.png", &media),
                ("/videos/d.png", &media),
                ("/videos/e.png", &media),
                ("/videos/f.png", &media),
                ("/videos/g.png", &media),
                ("/videos/h.png", &media),
                ("/videos/i.png", &media),
            ],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交容量爬坡评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 9);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 3, "{calls:?}");
        let inputs: Vec<usize> = calls
            .iter()
            .map(|call| call.matches("-i ").count())
            .collect();
        assert_eq!(
            inputs,
            vec![3, 4, 5],
            "同步组应按 2→3→4 爬坡并封顶 4：{calls:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_sync_candidates_precede_isolated_non_sync_candidate() {
        let dir = test_dir("quality-engine-sync-first");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cat "$graph" >> '{graph}'
  if grep -q "select='" "$graph"; then
    i=0
    for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
      case "$i" in
        0) awk 'BEGIN{{for(i=0;i<600;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}}}' > "$path" ;;
        1) awk 'BEGIN{{for(i=0;i<900;i++){{printf "frame:%d pts:%d pts_time:0\nlavfi.psnr.psnr_avg=40.0\n", i, i}}}}' > "$path" ;;
      esac
      i=$((i+1))
    done
  else
    for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
      printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=39.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\n' > "$path"
    done
  fi
fi
{showinfo}
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
            showinfo = showinfo_from_graph_snippet(40_000),
        );
        let ffprobe = r#"#!/bin/sh
case "$*" in
  *"/videos/b.mkv"*)
    awk 'BEGIN{for(i=0;i<864;i++){pts=i/24; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.041667|size=1000|flags=%s\n", pts, pts, (i%48==0?"K__":"___")}}'
    ;;
  *)
    awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
    ;;
esac
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let slow = engine_media(36.0, "24/1");
        let mut sampling = QualitySampling::full();
        sampling.ssim = 0.5;
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Ssim, QualityMetric::Psnr],
            sampling,
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &slow)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交同步/非同步混合评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 3, "{results:?}");
        assert!(
            results
                .iter()
                .any(|(path, metric, _)| path == "/videos/a.mkv" && *metric == QualityMetric::Ssim)
        );
        assert!(
            results
                .iter()
                .any(|(path, metric, _)| path == "/videos/a.mkv" && *metric == QualityMetric::Psnr)
        );
        assert!(
            results
                .iter()
                .any(|(path, metric, _)| path == "/videos/b.mkv" && *metric == QualityMetric::Psnr)
        );
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].0, "/videos/b.mkv");
        assert_eq!(failures[0].1, QualityMetric::Ssim);
        assert_eq!(
            failures[0].2,
            "无法对齐抽样帧，请检查帧率和时间戳，或将 2SE 上限设为 0"
        );
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls[0].contains("/videos/a.mkv") && !calls[0].contains("/videos/b.mkv"),
            "同步候选应先执行：{}",
            calls[0]
        );
        assert!(
            calls[1].contains("/videos/b.mkv") && !calls[1].contains("/videos/a.mkv"),
            "非同步候选应单独执行：{}",
            calls[1]
        );
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(graph.contains("select='"), "{graph}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_budget_excludes_vmaf_then_retries_cpu_metric() {
        use ffmpegfreeui_rs_core::tools::quality::{QualityBudgetEnv, QualityBudgetPair, budget};
        let dir = test_dir("quality-engine-vmaf-exclude");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\n' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let env = QualityBudgetEnv {
            cpu: 16,
            ram_available: Some(64 * 1024 * 1024 * 1024),
            vram_available: None,
            vram_available_cuda: None,
            measured_ram: 0,
            measured_vram: 0,
            cuda_model: false,
            shared_candidate_limit: 4,
            filter_frame_limit_supported: true,
        };
        let pair = |pending_jobs, pending_vmaf| QualityBudgetPair {
            pixels: 320 * 240,
            frames: 900,
            pending_jobs,
            pending_vmaf,
            high_bit_depth: false,
            reference_is_image: false,
        };
        let host_both = budget(&[pair(2, true)], &env).host_cost;
        let host_cpu = budget(&[pair(1, false)], &env).host_cost;
        assert!(host_both > host_cpu);
        let ram = 384 * 1024 * 1024 + host_cpu + 1;
        assert!(ram < 4 * 384 * 1024 * 1024);
        let resources = FakeResources::ample();
        resources.set_memory(Some(ram));
        resources.set_vram(None);
        resources.set_vram_cuda(None);
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources,
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr, QualityMetric::Vmaf],
            QualitySampling::full(),
            &[("/videos/dist.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交预算排除评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "VMAF 排除后 CPU 指标应继续：{results:?}");
        assert_eq!(results[0].1, QualityMetric::Psnr);
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].1, QualityMetric::Vmaf);
        assert_eq!(failures[0].2, "内存或显存可用量不足，无法启动该评测项");
        assert_eq!(engine_invocations(&invocations).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_zero_ram_excludes_all_without_ffmpeg() {
        let dir = test_dir("quality-engine-zero-ram");
        let invocations = dir.join("invocations.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            invocations.display()
        );
        let resources = FakeResources::ample();
        resources.set_memory(Some(0));
        resources.set_vram(None);
        resources.set_vram_cuda(None);
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources,
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交零内存评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert!(handle.0.quality_results.lock().unwrap().is_empty());
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(
            failures
                .iter()
                .all(|(_, _, error)| error == "内存或显存可用量不足，无法启动该评测项"),
            "{failures:?}"
        );
        assert!(
            engine_invocations(&invocations).is_empty(),
            "预算为 0 时不得启动 FFmpeg 质量窗口：{}",
            std::fs::read_to_string(&invocations).unwrap_or_default()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_missing_probe_falls_back_to_single_software_candidate() {
        let dir = test_dir("quality-engine-probe-missing");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\n' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let resources = FakeResources::ample();
        resources.set_memory(None);
        resources.set_vram(None);
        resources.set_vram_cuda(None);
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources,
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交探针缺失评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?}",
            handle.0.quality_failures.lock().unwrap()
        );
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 2);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 2, "回退容量为 1，应逐候选执行：{calls:?}");
        for call in &calls {
            assert!(call.contains("-hwaccel none"), "{call}");
            assert!(!call.contains("-hwaccel auto"), "{call}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_cuda_model_keeps_cuda_scoring_when_vram_probe_missing() {
        let dir = test_dir("quality-engine-cuda-no-vram");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf '{{"version":"3.0.0","frames":[{{"frameNum":0,"metrics":{{"vmaf":90.0}}}},{{"frameNum":1,"metrics":{{"vmaf":80.0}}}}],"pooled_metrics":{{"vmaf":{{"mean":85.0,"min":80.0}}}}}}' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
        );
        let resources = FakeResources::ample();
        resources.set_vram(None);
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources,
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let media = engine_media(36.0, "25/1");
        let (mut job, _) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Vmaf],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media)],
            Some(16),
        );
        job.vmaf_cuda = true;
        job.model = Some(quality::VmafModel::builtin("vmaf_v0.6.1"));
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划 CUDA VMAF 命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交 CUDA 模型评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?}",
            handle.0.quality_failures.lock().unwrap()
        );
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 1);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].contains("-hwaccel none"), "{}", calls[0]);
        assert!(!calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        assert!(calls[0].contains("-init_hw_device"), "{}", calls[0]);
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert!(graph.contains("libvmaf_cuda"), "{graph}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_runtime_low_memory_stops_window_and_cleans_up() {
        let dir = test_dir("quality-engine-low-memory");
        let invocations = dir.join("invocations.log");
        let pid_file = dir.join("ffmpeg.pid");
        let child_file = dir.join("child.pid");
        let marker = dir.join("started");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -z "$graph" ]; then exit 0; fi
echo $$ > '{pid}'
sleep 10 &
echo $! > '{child}'
touch '{marker}'
wait
"##,
            inv = invocations.display(),
            pid = pid_file.display(),
            child = child_file.display(),
            marker = marker.display(),
        );
        let resources = FakeResources::ample();
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources.clone(),
            QUALITY_BUDGET_REFRESH,
            Duration::from_millis(20),
        );
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media)],
            Some(16),
        );
        let stats_dir = job.stats_dir.clone();
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交低内存终止评测");
        assert!(
            wait_until(|| marker.is_file(), Duration::from_secs(5)),
            "窗口进程应已启动"
        );
        let pid = wait_pid_file(&pid_file);
        let child = wait_pid_file(&child_file);
        resources.set_memory(Some(64 * 1024 * 1024));
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].2, "可用内存不足，已停止该项");
        assert!(handle.0.quality_results.lock().unwrap().is_empty());
        wait_proc_gone(pid);
        wait_proc_gone(child);
        if let Ok(entries) = std::fs::read_dir(&stats_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.starts_with("window-"), "临时窗口目录未清理：{name}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_runtime_low_vram_stops_cuda_window() {
        let dir = test_dir("quality-engine-low-vram");
        let invocations = dir.join("invocations.log");
        let pid_file = dir.join("ffmpeg.pid");
        let child_file = dir.join("child.pid");
        let marker = dir.join("started");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -z "$graph" ]; then exit 0; fi
echo $$ > '{pid}'
sleep 10 &
echo $! > '{child}'
touch '{marker}'
wait
"##,
            inv = invocations.display(),
            pid = pid_file.display(),
            child = child_file.display(),
            marker = marker.display(),
        );
        let resources = FakeResources::ample();
        resources.set_vram(None);
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources.clone(),
            QUALITY_BUDGET_REFRESH,
            Duration::from_millis(20),
        );
        let media = engine_media(36.0, "25/1");
        let (mut job, _) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Vmaf],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media)],
            Some(16),
        );
        job.vmaf_cuda = true;
        job.model = Some(quality::VmafModel::builtin("vmaf_v0.6.1"));
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划 CUDA VMAF 命令");
        let stats_dir = job.stats_dir.clone();
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交低显存终止评测");
        assert!(
            wait_until(|| marker.is_file(), Duration::from_secs(5)),
            "窗口进程应已启动"
        );
        let pid = wait_pid_file(&pid_file);
        let child = wait_pid_file(&child_file);
        resources.set_vram_cuda(Some(64 * 1024 * 1024));
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].2, "可用显存不足，已停止该项");
        assert!(handle.0.quality_results.lock().unwrap().is_empty());
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(calls[0].contains("-init_hw_device"), "{}", calls[0]);
        assert!(calls[0].contains("-hwaccel none"), "{}", calls[0]);
        wait_proc_gone(pid);
        wait_proc_gone(child);
        if let Ok(entries) = std::fs::read_dir(&stats_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.starts_with("window-"), "临时窗口目录未清理：{name}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_hardware_failure_keeps_cuda_model_and_retries_auto_later() {
        let dir = test_dir("quality-engine-hw-cuda-retry");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cat "$graph" >> '{graph}'
  case " $* " in
    *" -hwaccel auto "*) echo "hardware decode failed" >&2; exit 1 ;;
  esac
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf '{{"version":"3.0.0","frames":[{{"frameNum":0,"metrics":{{"vmaf":90.0}}}},{{"frameNum":1,"metrics":{{"vmaf":80.0}}}}],"pooled_metrics":{{"vmaf":{{"mean":85.0,"min":80.0}}}}}}' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = engine_media(36.0, "25/1");
        let (mut job, _) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Vmaf],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        job.vmaf_cuda = true;
        job.model = Some(quality::VmafModel::builtin("vmaf_v0.6.1"));
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划 CUDA VMAF 命令");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交硬解失败保留 CUDA 评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 2);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert!(calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        assert!(calls[2].contains("-hwaccel auto"), "{}", calls[2]);
        assert!(calls[3].contains("-hwaccel none"), "{}", calls[3]);
        assert!(calls[1].contains("-init_hw_device"), "{}", calls[1]);
        assert!(calls[3].contains("-init_hw_device"), "{}", calls[3]);
        let logs = handle.0.quality_logs.lock().unwrap().join("\n");
        assert!(
            logs.contains("硬件优先执行失败，改用软件解码，保留原评分模型。"),
            "{logs}"
        );
        let graph = std::fs::read_to_string(&graph_copy).expect("读取滤镜图");
        assert_eq!(graph.matches("libvmaf_cuda").count(), 4, "{graph}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_candidate_failure_is_isolated() {
        let dir = test_dir("quality-engine-candidate-isolation");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  case " $* " in
    *"/videos/bad.png"*) echo "bad candidate failed" >&2; exit 1 ;;
  esac
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=44.0\n' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let ffprobe = r#"#!/bin/sh
printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=1.000000|size=1000|flags=K__\n'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(1.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/good.png", &media), ("/videos/bad.png", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交候选隔离评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].0, "/videos/good.png");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].0, "/videos/bad.png");
        assert_eq!(failures[0].2, "bad candidate failed");
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 3, "同窗失败后应按候选拆分：{calls:?}");
        assert!(calls[0].contains("good.png") && calls[0].contains("bad.png"));
        assert!(calls[1].contains("good.png") && !calls[1].contains("bad.png"));
        assert!(calls[2].contains("bad.png") && !calls[2].contains("good.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_branch_failure_splits_metrics_and_halves_thread_budget() {
        let dir = test_dir("quality-engine-branch-isolation");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  if grep -q 'psnr=eof_action=endall' "$graph" && grep -q 'ssim=eof_action=endall' "$graph"; then
    echo "both branches failed" >&2
    exit 1
  fi
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    if grep -q 'psnr=eof_action=endall' "$graph"; then
      printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=44.0\n' > "$path"
    else
      printf 'n:1 Y:0.99 U:0.99 V:0.99 All:0.91 (dB:0)\n' > "$path"
    fi
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let ffprobe = r#"#!/bin/sh
printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=1.000000|size=1000|flags=K__\n'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(1.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr, QualityMetric::Ssim],
            QualitySampling::full(),
            &[("/videos/a.png", &media)],
            Some(4),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交指标隔离评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 2);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(
            calls[0].contains("-filter_complex_threads 4"),
            "{}",
            calls[0]
        );
        assert!(
            calls[1].contains("-filter_complex_threads 2"),
            "拆分后线程预算应减半：{}",
            calls[1]
        );
        assert!(
            calls[2].contains("-filter_complex_threads 2"),
            "拆分后线程预算应减半：{}",
            calls[2]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_prefailed_pairs_emit_lifecycle_events() {
        let dir = test_dir("quality-engine-prefail-lifecycle");
        let invocations = dir.join("invocations.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            invocations.display()
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = engine_media(36.0, "25/1");
        let (mut job, _) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Vmaf],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        job.model = Some(quality::VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h"));
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划预失败命令");
        assert!(
            commands
                .iter()
                .all(|command| command.metric == QualityMetric::Vmaf
                    && command.prefailed.as_deref() == Some(VMAF_NON_HDR_ERROR))
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交全预失败评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let events = handle.0.events.lock().unwrap().clone();
        for path in ["/videos/a.mkv", "/videos/b.mkv"] {
            let begin_file = format!("quality_begin_file:{path}");
            let begin_metric = format!("quality_begin_metric:{path}:Vmaf");
            let fail_metric = format!("quality_fail_metric:{path}:Vmaf");
            let finish_file = format!("quality_finish_file:{path}");
            assert_eq!(
                events.iter().filter(|event| **event == begin_file).count(),
                1,
                "{begin_file}: {events:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| **event == begin_metric)
                    .count(),
                1,
                "{begin_metric}: {events:?}"
            );
            assert_eq!(
                events.iter().filter(|event| **event == fail_metric).count(),
                1,
                "{fail_metric}: {events:?}"
            );
            assert_eq!(
                events.iter().filter(|event| **event == finish_file).count(),
                1,
                "{finish_file}: {events:?}"
            );
        }
        assert!(
            !events
                .iter()
                .any(|event| event.starts_with("quality_cancel_metric")),
            "预失败项应按失败而不是取消：{events:?}"
        );
        assert!(engine_invocations(&invocations).is_empty());
        assert!(handle.0.quality_results.lock().unwrap().is_empty());
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 2, "{failures:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_measured_peak_memory_reduces_next_group_budget() {
        let dir = test_dir("quality-engine-measured-peak");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  sleep 0.2
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\n' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let resources = FakeResources::ample();
        resources.set_memory(Some(8 * 1024 * 1024 * 1024));
        resources.set_vram(None);
        resources.set_vram_cuda(None);
        resources.set_peak(Some(10 * 1024 * 1024 * 1024));
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources,
            QUALITY_BUDGET_REFRESH,
            Duration::from_millis(10),
        );
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交已测峰值反馈评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].0, "/videos/a.mkv");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].0, "/videos/b.mkv");
        assert_eq!(failures[0].2, "内存或显存可用量不足，无法启动该评测项");
        assert_eq!(engine_invocations(&invocations).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_pressure_split_persists_single_candidate_limit() {
        let dir = test_dir("quality-engine-pressure-limit");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  if [ "$(grep -o 'psnr=eof_action=endall' "$graph" | wc -l)" -gt 1 ]; then
    echo "CUDA_ERROR_OUT_OF_MEMORY" >&2
    exit 1
  fi
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=44.0\n' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let ffprobe = r#"#!/bin/sh
printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=1.000000|size=1000|flags=K__\n'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(1.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[
                ("/videos/a.png", &media),
                ("/videos/b.png", &media),
                ("/videos/c.png", &media),
                ("/videos/d.png", &media),
            ],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交压力拆分评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 4);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 5, "{calls:?}");
        assert_eq!(calls[0].matches("-map ").count(), 2, "{}", calls[0]);
        for call in calls.iter().skip(1) {
            assert_eq!(
                call.matches("-map ").count(),
                1,
                "压力后应只允许单候选窗口：{call}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_cancel_shared_window_cancels_all_pending_items() {
        let dir = test_dir("quality-engine-cancel-shared");
        let invocations = dir.join("invocations.log");
        let pid_file = dir.join("ffmpeg.pid");
        let child_file = dir.join("child.pid");
        let marker = dir.join("started");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -z "$graph" ]; then exit 0; fi
echo $$ > '{pid}'
sleep 10 &
echo $! > '{child}'
touch '{marker}'
wait
"##,
            inv = invocations.display(),
            pid = pid_file.display(),
            child = child_file.display(),
            marker = marker.display(),
        );
        let ffprobe = r#"#!/bin/sh
printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=1.000000|size=1000|flags=K__\n'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(1.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[
                ("/videos/a.png", &media),
                ("/videos/b.png", &media),
                ("/videos/c.png", &media),
            ],
            Some(16),
        );
        let stats_dir = job.stats_dir.clone();
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交共享窗口取消评测");
        assert!(
            wait_until(|| marker.is_file(), Duration::from_secs(5)),
            "共享窗口应已启动"
        );
        let pid = wait_pid_file(&pid_file);
        let child = wait_pid_file(&child_file);
        assert!(service.cancel_run(&run_id), "运行中取消应返回 true");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Cancelled, "{dto:?}");
        assert_eq!(*handle.0.quality_finish.lock().unwrap(), Some((true, None)));
        assert!(handle.0.quality_results.lock().unwrap().is_empty());
        let cancelled = handle.0.quality_cancelled_metrics.lock().unwrap().clone();
        assert_eq!(cancelled.len(), 3, "{cancelled:?}");
        for path in ["/videos/a.png", "/videos/b.png", "/videos/c.png"] {
            assert!(
                cancelled
                    .iter()
                    .any(|(candidate, metric)| candidate == path && *metric == QualityMetric::Psnr),
                "未完成项应收到 cancel：{path} {cancelled:?}"
            );
        }
        let events = handle.0.events.lock().unwrap().clone();
        for path in ["/videos/a.png", "/videos/b.png", "/videos/c.png"] {
            let begin_file = format!("quality_begin_file:{path}");
            let finish_file = format!("quality_finish_file:{path}");
            assert_eq!(
                events.iter().filter(|event| **event == begin_file).count(),
                1,
                "{events:?}"
            );
            assert_eq!(
                events.iter().filter(|event| **event == finish_file).count(),
                1,
                "{events:?}"
            );
        }
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 1, "取消后不得继续调度：{calls:?}");
        wait_proc_gone(pid);
        wait_proc_gone(child);
        if let Ok(entries) = std::fs::read_dir(&stats_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(!name.starts_with("window-"), "临时窗口目录未清理：{name}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_low_memory_refresh_lowers_window_capacity() {
        let dir = test_dir("quality-engine-budget-refresh");
        let invocations = dir.join("invocations.log");
        let marker = dir.join("started");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  touch '{marker}'
  sleep 0.2
  line=$(grep -m1 'trim=start_pts=' "$graph")
  range=$(printf '%s\n' "$line" | grep -oE 'trim=start_pts=[0-9]+:end_pts=[0-9]+')
  start=$(printf '%s\n' "$range" | sed -E 's/.*start_pts=([0-9]+).*/\1/')
  end=$(printf '%s\n' "$range" | sed -E 's/.*end_pts=([0-9]+).*/\1/')
  rows=$(( (end - start) / 40000 ))
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    awk -v rows="$rows" 'BEGIN{{for(i=0;i<rows;i++){{printf "frame:%d pts:%d pts_time:0\nlavfi.psnr.psnr_avg=40.0\n", i, i}}}}' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
            marker = marker.display(),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<6000;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let resources = FakeResources::ample();
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            ffprobe,
            resources.clone(),
            Duration::from_secs(10),
            Duration::from_millis(50),
        );
        let media = engine_media(240.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交预算刷新评测");
        assert!(
            wait_until(|| marker.is_file(), Duration::from_secs(5)),
            "首窗口应已启动"
        );
        resources.set_memory(Some(500 * 1024 * 1024));
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 2, "{results:?}");
        for (_, _, result) in &results {
            assert_eq!(result.total_frames, 6000);
            assert_eq!(result.processed_frames, 6000);
        }
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 3, "低内存刷新后窗口应拆为单候选：{calls:?}");
        assert_eq!(calls[0].matches("-map ").count(), 2, "{}", calls[0]);
        assert_eq!(calls[1].matches("-map ").count(), 1, "{}", calls[1]);
        assert_eq!(calls[2].matches("-map ").count(), 1, "{}", calls[2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_alignment_fault_only_fails_affected_sampled_branch() {
        let dir = test_dir("quality-engine-alignment-isolation");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let showinfo = showinfo_from_graph_snippet(40_000).replace(
            "[ -n \"$id\" ] || continue",
            "[ \"$id\" = \"2\" ] && continue\n  [ -n \"$id\" ] || continue",
        );
        let script = shared_graph_extract_script()
            .replace("{inv}", &invocations.to_string_lossy())
            .replace("{graph}", &graph_copy.to_string_lossy())
            .replace(
                "{metric0}",
                r#"awk 'BEGIN{for(i=0;i<600;i++){printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}' > "$path""#,
            )
            .replace(
                "{metric1}",
                r#"awk 'BEGIN{for(i=0;i<600;i++){printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}' > "$path""#,
            )
            .replace("{extra}", &showinfo);
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let mut sampling = QualitySampling::full();
        sampling.ssim = 0.5;
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Ssim],
            sampling,
            &[("/videos/a.mkv", &media), ("/videos/b.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交对齐隔离评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].0, "/videos/a.mkv");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].0, "/videos/b.mkv");
        assert_eq!(
            failures[0].2,
            "抽样帧无法可靠对齐，请检查时间戳，或将 2SE 上限设为 0"
        );
        assert_eq!(engine_invocations(&invocations).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_falls_back_through_all_optional_capabilities() {
        let dir = test_dir("quality-engine-capability-fallback");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
case " $* " in
  *" -stats_mux_pre "*) echo "Unrecognized option 'stats_mux_pre'." >&2; exit 1 ;;
  *" -filter_buffered_frames "*) echo "Unrecognized option 'filter_buffered_frames'." >&2; exit 1 ;;
  *" -/filter_complex "*) echo "Unrecognized option '/filter_complex'." >&2; exit 1 ;;
esac
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\n' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, "#!/bin/sh\nexit 1\n");
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交能力回退评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?}",
            handle.0.quality_failures.lock().unwrap()
        );
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 1);
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert!(calls[0].contains("-stats_mux_pre"), "{}", calls[0]);
        assert!(calls[0].contains("-filter_buffered_frames"), "{}", calls[0]);
        assert!(!calls[1].contains("-stats_mux_pre"), "{}", calls[1]);
        assert!(calls[1].contains("-filter_buffered_frames"), "{}", calls[1]);
        assert!(!calls[2].contains("-stats_mux_pre"), "{}", calls[2]);
        assert!(
            !calls[2].contains("-filter_buffered_frames"),
            "{}",
            calls[2]
        );
        assert!(calls[2].contains("-/filter_complex"), "{}", calls[2]);
        assert!(calls[3].contains("-filter_complex_script"), "{}", calls[3]);
        assert!(!calls[3].contains("-stats_mux_pre"), "{}", calls[3]);
        assert!(
            !calls[3].contains("-filter_buffered_frames"),
            "{}",
            calls[3]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_capability_fallback_caps_future_window_frames() {
        let dir = test_dir("quality-engine-capability-frames");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
case " $* " in
  *" -stats_mux_pre "*) echo "Unrecognized option 'stats_mux_pre'." >&2; exit 1 ;;
  *" -filter_buffered_frames "*) echo "Unrecognized option 'filter_buffered_frames'." >&2; exit 1 ;;
  *" -/filter_complex "*) echo "Unrecognized option '/filter_complex'." >&2; exit 1 ;;
esac
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  line=$(grep -m1 'trim=start_pts=' "$graph")
  range=$(printf '%s\n' "$line" | grep -oE 'trim=start_pts=[0-9]+:end_pts=[0-9]+')
  start=$(printf '%s\n' "$range" | sed -E 's/.*start_pts=([0-9]+).*/\1/')
  end=$(printf '%s\n' "$range" | sed -E 's/.*end_pts=([0-9]+).*/\1/')
  rows=$(( (end - start) / 40000 ))
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    awk -v rows="$rows" 'BEGIN{{for(i=0;i<rows;i++){{printf "frame:%d pts:%d pts_time:0\nlavfi.psnr.psnr_avg=40.0\n", i, i}}}}' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<6000;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(240.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[
                ("/videos/a.mkv", &media),
                ("/videos/b.mkv", &media),
                ("/videos/c.mkv", &media),
            ],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交能力降级后帧窗口上限评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 3, "{results:?}");
        for (_, _, result) in &results {
            assert_eq!(result.processed_frames, 6000);
        }
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 17, "降级后后续组应改用 512 帧窗口：{calls:?}");
        assert!(calls[0].contains("-stats_mux_pre"), "{}", calls[0]);
        assert!(
            !calls[1].contains("-stats_mux_pre") && calls[1].contains("-filter_buffered_frames"),
            "{}",
            calls[1]
        );
        assert!(
            !calls[2].contains("-stats_mux_pre")
                && !calls[2].contains("-filter_buffered_frames")
                && calls[2].contains("-/filter_complex"),
            "{}",
            calls[2]
        );
        assert!(calls[3].contains("-filter_complex_script"), "{}", calls[3]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_vram_baseline_is_sampled_before_spawn() {
        let dir = test_dir("quality-engine-vram-baseline-order");
        let script = r##"#!/bin/sh
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  sleep 0.1
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=40.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\n' > "$path"
  done
fi
exit 0
"##;
        let ffmpeg = dir.join("ffmpeg");
        let ffprobe = dir.join("ffprobe");
        write_executable(&ffmpeg, script.as_bytes());
        write_executable(&ffprobe, b"#!/bin/sh\nexit 1\n");
        let resources = FakeResources::ample();
        let process = ToolProcess::new(
            Arc::new(SpawnFlagRunner {
                inner: crate::tools::runs::SystemProcessRunner,
                resources: resources.clone(),
            }),
            Arc::new(crate::tools::runs::SystemProcessControl),
        );
        let service = service_with_quality_resources_and_process(
            &FfmpegPaths {
                ffmpeg,
                ffprobe,
                ffplay: None,
            },
            &dir.join("tmp"),
            resources.clone(),
            process,
            QUALITY_BUDGET_REFRESH,
            Duration::from_millis(20),
        );
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media)],
            Some(16),
        );
        let handle = RecordingSink::default();
        let sink: Arc<dyn QualitySink> = Arc::new(handle.clone());
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交显存基线顺序评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert!(handle.0.quality_failures.lock().unwrap().is_empty());
        assert_eq!(handle.0.quality_results.lock().unwrap().len(), 1);
        assert!(
            resources.vram_calls_before_spawn() >= 2,
            "组入口预算 + spawn 前显存基线应至少两次 spawn 前显存查询，实际 {}",
            resources.vram_calls_before_spawn()
        );
        assert!(
            resources.vram_calls_after_spawn() >= 1,
            "运行中资源轮询应在 spawn 后采样显存，实际 {}",
            resources.vram_calls_after_spawn()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_budget_refresh_never_increases_frames_or_hardware() {
        use ffmpegfreeui_rs_core::tools::quality::{QualityBudgetEnv, QualityBudgetPair, budget};
        let dir = test_dir("quality-engine-budget-refresh-monotonic");
        let invocations = dir.join("invocations.log");
        let marker = dir.join("windows.log");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  echo x >> '{marker}'
  sleep 0.2
  line=$(grep -m1 'trim=start_pts=' "$graph")
  range=$(printf '%s\n' "$line" | grep -oE 'trim=start_pts=[0-9]+:end_pts=[0-9]+')
  start=$(printf '%s\n' "$range" | sed -E 's/.*start_pts=([0-9]+).*/\1/')
  end=$(printf '%s\n' "$range" | sed -E 's/.*end_pts=([0-9]+).*/\1/')
  rows=$(( (end - start) / 40000 ))
  for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
    awk -v rows="$rows" 'BEGIN{{for(i=0;i<rows;i++){{printf "frame:%d pts:%d pts_time:0\nlavfi.psnr.psnr_avg=40.0\n", i, i}}}}' > "$path"
  done
fi
exit 0
"##,
            inv = invocations.display(),
            marker = marker.display(),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<16000;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        let resources = FakeResources::ample();
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            ffprobe,
            resources.clone(),
            Duration::from_millis(1),
            Duration::from_millis(20),
        );
        let mut media = engine_media(640.0, "25/1");
        for stream in &mut media.streams {
            if stream.codec_type == "video" {
                stream.width = Some(3840);
                stream.height = Some(2160);
            }
        }
        let env = QualityBudgetEnv {
            cpu: 16,
            ram_available: Some(1024 * 1024 * 1024 * 1024),
            vram_available: None,
            vram_available_cuda: None,
            measured_ram: 0,
            measured_vram: 0,
            cuda_model: false,
            shared_candidate_limit: 4,
            filter_frame_limit_supported: true,
        };
        let pair = QualityBudgetPair {
            pixels: 3840 * 2160,
            frames: 16000,
            pending_jobs: 1,
            pending_vmaf: false,
            high_bit_depth: false,
            reference_is_image: false,
        };
        let host_cost = budget(&[pair], &env).host_cost;
        let low_memory = host_cost.saturating_mul(3);
        assert!(low_memory > host_cost.saturating_mul(2));
        assert!(low_memory < host_cost.saturating_mul(4));
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.png",
            &media,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &[("/videos/a.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交预算刷新单调性评测");
        let marker_lines = || {
            std::fs::read_to_string(&marker)
                .map(|text| text.lines().count())
                .unwrap_or(0)
        };
        assert!(
            wait_until(|| marker_lines() >= 1, Duration::from_secs(5)),
            "首窗口应已启动"
        );
        resources.set_memory(Some(low_memory));
        resources.set_vram(None);
        assert!(
            wait_until(|| marker_lines() >= 2, Duration::from_secs(5)),
            "第二轮窗口应已启动"
        );
        resources.set_memory(Some(64 * 1024 * 1024 * 1024));
        resources.set_vram(Some(64 * 1024 * 1024 * 1024));
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?}",
            handle.0.quality_failures.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].2.processed_frames, 16000);
        let calls = engine_invocations(&invocations);
        assert_eq!(
            calls.len(),
            6,
            "预算刷新后 frames 不得回升（后续窗口应保持 2048 帧）：{calls:?}"
        );
        assert!(calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        for call in calls.iter().skip(1) {
            assert!(
                call.contains("-hwaccel none"),
                "预算刷新后 hardware 不得回升：{call}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_budget_exclusion_emits_complete_lifecycle() {
        let dir = test_dir("quality-engine-exclusion-lifecycle");
        let invocations = dir.join("invocations.log");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            invocations.display()
        );
        let resources = FakeResources::ample();
        resources.set_memory(Some(0));
        resources.set_vram(None);
        resources.set_vram_cuda(None);
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            "#!/bin/sh\nexit 1\n",
            resources,
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let media = engine_media(36.0, "25/1");
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Psnr, QualityMetric::Vmaf],
            QualitySampling::full(),
            &[("/videos/dist.mkv", &media)],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交预算排除生命周期评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let events = handle.0.events.lock().unwrap().clone();
        let count = |expected: &str| events.iter().filter(|event| *event == expected).count();
        assert_eq!(
            count("quality_begin_file:/videos/dist.mkv"),
            1,
            "{events:?}"
        );
        assert_eq!(
            count("quality_begin_metric:/videos/dist.mkv:Psnr"),
            1,
            "{events:?}"
        );
        assert_eq!(
            count("quality_begin_metric:/videos/dist.mkv:Vmaf"),
            1,
            "{events:?}"
        );
        assert_eq!(
            count("quality_fail_metric:/videos/dist.mkv:Psnr"),
            1,
            "{events:?}"
        );
        assert_eq!(
            count("quality_fail_metric:/videos/dist.mkv:Vmaf"),
            1,
            "{events:?}"
        );
        assert_eq!(
            count("quality_finish_file:/videos/dist.mkv"),
            1,
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| event.starts_with("quality_cancel_metric")),
            "{events:?}"
        );
        let vmaf_fail = events
            .iter()
            .position(|event| event == "quality_fail_metric:/videos/dist.mkv:Vmaf")
            .expect("VMAF 失败事件");
        let psnr_fail = events
            .iter()
            .position(|event| event == "quality_fail_metric:/videos/dist.mkv:Psnr")
            .expect("PSNR 失败事件");
        assert!(
            vmaf_fail < psnr_fail,
            "预算排除应先 VMAF 后其余：{events:?}"
        );
        assert!(handle.0.quality_results.lock().unwrap().is_empty());
        assert_eq!(handle.0.quality_failures.lock().unwrap().len(), 2);
        assert!(engine_invocations(&invocations).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_shared_reference_alignment_fault_isolated() {
        let dir = test_dir("quality-engine-shared-ref-alignment");
        let invocations = dir.join("invocations.log");
        let showinfo = showinfo_from_graph_snippet(40_000).replace(
            "[ -n \"$id\" ] || continue",
            "[ \"$id\" = \"0\" ] && continue\n  [ -n \"$id\" ] || continue",
        );
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  if grep -q "select='" "$graph"; then
    i=0
    for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
      case "$i" in
        0|2) awk 'BEGIN{{for(i=0;i<600;i++){{printf "n:%d Y:0.99 U:0.99 V:0.99 All:%.4f (dB:0)\n", i+1, 0.8+0.0001*i}}}}' > "$path" ;;
        1|3) awk 'BEGIN{{for(i=0;i<900;i++){{printf "frame:%d pts:%d pts_time:0\nlavfi.psnr.psnr_avg=40.0\n", i, i}}}}' > "$path" ;;
      esac
      i=$((i+1))
    done
  else
    for path in $(grep -oE '(stats_file|log_path|file)=[^:;"]+' "$graph" | sed -E 's/^[^=]+=//; s/\[.*$//'); do
      printf 'frame:0 pts:0 pts_time:0\nlavfi.psnr.psnr_avg=39.0\nframe:1 pts:1 pts_time:0.04\nlavfi.psnr.psnr_avg=41.0\n' > "$path"
    done
  fi
fi
{showinfo}
exit 0
"##,
            inv = invocations.display(),
            showinfo = showinfo,
        );
        let ffprobe = r#"#!/bin/sh
case "$*" in
  *"/videos/c.mkv"*)
    awk 'BEGIN{for(i=0;i<864;i++){pts=i/24; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.041667|size=1000|flags=%s\n", pts, pts, (i%48==0?"K__":"___")}}'
    ;;
  *)
    awk 'BEGIN{for(i=0;i<900;i++){pts=i/25; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.040000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
    ;;
esac
"#;
        let (service, recorder) = service_with_fake_ffmpeg(&dir, &script, ffprobe);
        let media = engine_media(36.0, "25/1");
        let slow = engine_media(36.0, "24/1");
        let sampling = QualitySampling {
            psnr: 0.0,
            ssim: 0.5,
            vmaf: 0.0,
            xpsnr: 0.0,
        };
        let (job, commands) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Ssim, QualityMetric::Psnr],
            sampling,
            &[
                ("/videos/a.mkv", &media),
                ("/videos/b.mkv", &media),
                ("/videos/c.mkv", &slow),
            ],
            Some(16),
        );
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交共享参考对齐隔离评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(
            dto.state,
            ApiRunState::Completed,
            "{dto:?} failures={:?} logs={:?}",
            handle.0.quality_failures.lock().unwrap(),
            handle.0.quality_logs.lock().unwrap()
        );
        let results = handle.0.quality_results.lock().unwrap().clone();
        assert_eq!(results.len(), 3, "仅非抽样 PSNR 应成功：{results:?}");
        for path in ["/videos/a.mkv", "/videos/b.mkv", "/videos/c.mkv"] {
            assert!(
                results
                    .iter()
                    .any(|(candidate, metric, _)| candidate == path
                        && *metric == QualityMetric::Psnr),
                "非抽样 PSNR 不应被对齐异常误伤：{path} {results:?}"
            );
        }
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert_eq!(failures.len(), 3, "{failures:?}");
        for path in ["/videos/a.mkv", "/videos/b.mkv"] {
            assert!(
                failures.iter().any(|(candidate, metric, error)| {
                    candidate == path
                        && *metric == QualityMetric::Ssim
                        && error == "抽样帧无法可靠对齐，请检查时间戳，或将 2SE 上限设为 0"
                }),
                "共享参考路由异常应使抽样 pair 失败：{path} {failures:?}"
            );
        }
        assert!(
            failures.iter().any(|(candidate, metric, error)| {
                candidate == "/videos/c.mkv"
                    && *metric == QualityMetric::Ssim
                    && error == "无法对齐抽样帧，请检查帧率和时间戳，或将 2SE 上限设为 0"
            }),
            "非同步候选只应保留自身抽样预失败：{failures:?}"
        );
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(
            calls[0].contains("/videos/a.mkv")
                && calls[0].contains("/videos/b.mkv")
                && !calls[0].contains("/videos/c.mkv"),
            "{}",
            calls[0]
        );
        assert!(
            calls[1].contains("/videos/c.mkv")
                && !calls[1].contains("/videos/a.mkv")
                && !calls[1].contains("/videos/b.mkv"),
            "{}",
            calls[1]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_engine_skip_holes_truncates_window_before_gap() {
        let dir = test_dir("quality-engine-skip-holes");
        let invocations = dir.join("invocations.log");
        let graph_copy = dir.join("graph.txt");
        let script = format!(
            r##"#!/bin/sh
printf '%s\n' "$*" >> '{inv}'
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
if [ -n "$graph" ]; then
  cp "$graph" '{graph}'
  echo "hole-skip-probe" >&2
  exit 1
fi
exit 0
"##,
            inv = invocations.display(),
            graph = graph_copy.display(),
        );
        let ffprobe = r#"#!/bin/sh
awk 'BEGIN{for(i=0;i<6400;i++){pts=i/8; printf "stream_index=0|pts_time=%.6f|dts_time=%.6f|duration_time=0.125000|size=1000|flags=%s\n", pts, pts, (i%50==0?"K__":"___")}}'
"#;
        const COUNT: u32 = 6400;
        const FPS: f64 = 8.0;
        const GOAL: f64 = 1.0;
        const TIME_US: i64 = 125_000;
        let keyframe_gap = 50i64;
        let mut selected = None;
        for seed in 0..512u32 {
            let table = StratifiedFrameTable::new(StratifiedTableParams {
                count: COUNT,
                fps: FPS,
                vmaf_goal: GOAL,
                seed,
            });
            let targets: Vec<i32> = table
                .new_targets(0, 2)
                .into_iter()
                .map(|frame| frame as i32)
                .collect();
            let Some(&start) = targets.first() else {
                continue;
            };
            let initial_finish = (start + 4096).min(COUNT as i32);
            let mut last = start;
            let mut skip = None;
            for &index in targets.iter().filter(|&&frame| frame < initial_finish) {
                if index.saturating_sub(last) > 8 {
                    let before_frame = i64::from(index).saturating_sub(2).max(0);
                    let kf_frame = (before_frame / keyframe_gap) * keyframe_gap;
                    let after_time = i64::from(last + 1).min(i64::from(COUNT)) * TIME_US;
                    if kf_frame * TIME_US > after_time {
                        skip = Some(index);
                        break;
                    }
                }
                last = index;
            }
            if let Some(skip) = skip {
                let expected_last = targets
                    .iter()
                    .copied()
                    .filter(|&frame| frame < skip)
                    .max()
                    .expect("跳过点前应有目标");
                selected = Some((seed, skip, expected_last));
                break;
            }
        }
        let (seed, skip_index, expected_last) = selected.expect("应能找到触发空洞跳过的种子");
        let expected_end =
            (i64::from(expected_last + 1).min(i64::from(COUNT)) * TIME_US).to_string();
        let resources = FakeResources::ample();
        resources.set_vram(None);
        resources.set_vram_cuda(None);
        let (service, recorder) = service_with_fake_ffmpeg_and_resources(
            &dir,
            &script,
            ffprobe,
            resources,
            QUALITY_BUDGET_REFRESH,
            QUALITY_RESOURCE_POLL,
        );
        let media = engine_media(800.0, "8/1");
        let sampling = QualitySampling {
            psnr: 0.0,
            ssim: 1.0,
            vmaf: 1.0,
            xpsnr: 0.0,
        };
        let (mut job, _) = engine_job_with(
            &dir,
            "/videos/ref.mkv",
            &media,
            vec![QualityMetric::Ssim, QualityMetric::Vmaf],
            sampling,
            &[("/videos/a.mkv", &media)],
            Some(16),
        );
        job.model = Some(quality::VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h"));
        job.seed = Some(seed);
        std::fs::create_dir_all(&job.stats_dir).expect("创建统计目录");
        let commands = quality::plan_jobs(&job).expect("规划空洞跳过评测");
        let handle = recorder.clone();
        let sink: Arc<dyn QualitySink> = Arc::new(recorder);
        let run_id = service
            .start_quality(job, commands, "test".to_owned(), false, Some(sink))
            .expect("提交空洞跳过评测");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let failures = handle.0.quality_failures.lock().unwrap().clone();
        assert!(
            failures
                .iter()
                .any(|(_, metric, error)| *metric == QualityMetric::Ssim
                    && error.contains("hole-skip-probe")),
            "首个窗口应按设计探针失败：{failures:?}"
        );
        let calls = engine_invocations(&invocations);
        assert_eq!(calls.len(), 1, "设计探针应在首个窗口失败：{calls:?}");
        let graph = std::fs::read_to_string(&graph_copy).expect("读取窗口滤镜图");
        assert!(
            graph.contains(&format!("end_pts={expected_end}")),
            "窗口应在空洞处提前截断（skip={skip_index}, last={expected_last}）：{graph}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_quality_maps_sampling_thresholds_and_trim_options() {
        use crate::tools::plan::PlanContext;
        let media = load_media_fixture("tools_quality_media.json");
        let base_request = || QualityRequest {
            reference: "/videos/ref.mkv".to_owned(),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidateRequest {
                path: "/videos/dist.mkv".to_owned(),
                media: Some(media.clone()),
            }],
            ..QualityRequest::default()
        };
        let context = PlanContext::default();
        // 默认：抽样 SSIM/VMAF/XPSNR、PSNR 关闭、默认阈值、trim/outliers 关闭、统一引擎开启。
        let plan = crate::tools::quality::plan_quality(&context, &base_request());
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        let job = &plan.job;
        assert_eq!(
            job.metrics,
            vec![
                QualityMetric::Ssim,
                QualityMetric::Vmaf,
                QualityMetric::Xpsnr
            ]
        );
        assert_eq!(job.sampling.ssim, 0.001);
        assert_eq!(job.sampling.vmaf, 0.1);
        assert_eq!(job.sampling.xpsnr, 0.1);
        assert!(!job.trim.edges && !job.trim.outliers);
        assert!(job.unified);
        // 阈值按 2 位有效数字规范化；0 = 该项全量；sampling=false 回退全部全量。
        let mut request = base_request();
        request.metrics = vec![QualityMetricDto::Psnr, QualityMetricDto::Ssim];
        request.thresholds.psnr = 0.00125;
        request.thresholds.ssim = 0.0;
        let plan = crate::tools::quality::plan_quality(&context, &request);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.job.sampling.psnr, 0.0013, "阈值规范化为 2 位有效数字");
        assert_eq!(plan.job.sampling.ssim, 0.0, "阈值 0 = 该项逐帧全量");
        assert!(!plan.job.sampling.any_sampling(&[QualityMetric::Ssim]));
        let mut request = base_request();
        request.sampling = false;
        request.thresholds.psnr = 5.0;
        let plan = crate::tools::quality::plan_quality(&context, &request);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.job.sampling, QualitySampling::full(), "关闭抽样回全量");
        // 长片掐头去尾/去极值/手动片头片尾/种子透传。
        let mut request = base_request();
        request.trim = true;
        request.outliers = true;
        request.head = Some(1.0);
        request.tail = Some(5.0);
        request.seed = Some(9);
        let plan = crate::tools::quality::plan_quality(&context, &request);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert!(plan.job.trim.edges && plan.job.trim.outliers);
        assert_eq!(plan.job.trim.head_seconds, Some(1.0));
        assert_eq!(plan.job.trim.tail_seconds, Some(5.0));
        assert_eq!(plan.job.seed, Some(9));
        // 非法阈值/片头片尾明确报错。
        let mut request = base_request();
        request.sampling = true;
        request.thresholds.vmaf = -1.0;
        let plan = crate::tools::quality::plan_quality(&context, &request);
        assert!(
            plan.errors.iter().any(|error| error.contains("2SE")),
            "{:?}",
            plan.errors
        );
        let mut request = base_request();
        request.head = Some(5.0);
        request.tail = Some(5.0);
        let plan = crate::tools::quality::plan_quality(&context, &request);
        assert!(
            plan.errors
                .iter()
                .any(|error| error.contains("片尾时间必须大于片头时间")),
            "{:?}",
            plan.errors
        );
        let mut request = base_request();
        request.head = Some(f64::NAN);
        let plan = crate::tools::quality::plan_quality(&context, &request);
        assert!(
            plan.errors.iter().any(|error| error.contains("片头时间")),
            "{:?}",
            plan.errors
        );
        // 显式旧式全量请求（四项指标 + sampling=false）仍完整兼容。
        let mut request = base_request();
        request.metrics = QualityMetricDto::ALL.to_vec();
        request.sampling = false;
        let plan = crate::tools::quality::plan_quality(&context, &request);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.job.metrics.len(), 4);
        assert_eq!(plan.commands.len(), 4);
    }

    // ---- 质量评测页持久化（B 阶段：store 注入/页面 sink/page_config/preserve/原子守卫） ----

    fn quality_page_fixture(
        dir: &Path,
    ) -> (
        Arc<crate::quality_page::QualityPageStore>,
        PathBuf,
        PathBuf,
        PathBuf,
    ) {
        let media_dir = dir.join("media");
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&media_dir).expect("创建媒体根");
        std::fs::create_dir_all(&data_dir).expect("创建数据目录");
        let reference = media_dir.join("ref.mkv");
        let candidate = media_dir.join("dist.mkv");
        std::fs::write(&reference, b"ref").expect("写参考文件");
        std::fs::write(&candidate, b"dist").expect("写对比文件");
        let media = Arc::new(
            crate::media::MediaRoots::from_roots(&[media_dir], &data_dir).expect("媒体根"),
        );
        let store = crate::quality_page::QualityPageStore::load(&data_dir, media);
        (store, data_dir, reference, candidate)
    }

    fn quality_page_request(
        reference: &Path,
        candidate: &Path,
        media: &MediaInfo,
        metrics: &[&str],
        preserve_existing: bool,
    ) -> QualityRequest {
        let media_value = serde_json::to_value(media).expect("序列化媒体信息");
        serde_json::from_value(serde_json::json!({
            "reference": reference.to_string_lossy(),
            "reference_media": media_value,
            "candidates": [{"path": candidate.to_string_lossy(), "media": media_value}],
            "metrics": metrics,
            "sampling": false,
            "thresholds": {"psnr": 0.0, "ssim": 0.0, "vmaf": 0.0, "xpsnr": 0.0},
            "preserve_existing": preserve_existing
        }))
        .expect("构造质量页请求")
    }

    fn quality_page_config(
        reference: &Path,
        candidate: &Path,
        metric_flags: [bool; 4],
    ) -> serde_json::Value {
        serde_json::json!({
            "reference": reference.to_string_lossy(),
            "candidates": [candidate.to_string_lossy()],
            "metric_flags": metric_flags,
            "sampling_flags": [false, false, false, false],
            "thresholds": ["0.1", "0.001", "0.1", "0.1"],
            "model": {"label": "AUTO", "cuda": false, "local": false},
            "local_models": [],
            "chart_metric": 0
        })
    }

    /// 统一引擎假 ffmpeg：按滤镜图里的 `stats_file=` 写 2 帧 SSIM stats 并成功退出。
    fn quality_ssim_script() -> String {
        format!(
            r#"#!/bin/sh
{probe}
graph=""
prev=""
for arg in "$@"; do
  case "$prev" in
    -/filter_complex|-filter_complex_script) graph="$arg" ;;
  esac
  prev="$arg"
done
[ -n "$graph" ] || exit 0
for path in $(grep -oE 'stats_file=[^:;"]+' "$graph" | sed -E 's/^stats_file=//; s/\[.*$//'); do
  printf 'n:1 Y:0.99 U:0.99 V:0.99 All:0.900000 (dB:0)\nn:2 Y:0.99 U:0.99 V:0.99 All:0.920000 (dB:0)\n' > "$path"
done
exit 0
"#,
            probe = probe_skip_prelude()
        )
    }

    /// 统一引擎慢速失败假 ffmpeg（运行保持约 1 秒后失败）：用于并发守卫与活动窗口。
    fn quality_slow_failing_script() -> String {
        format!("#!/bin/sh\n{}\nsleep 1\nexit 1\n", probe_skip_prelude())
    }

    #[test]
    fn quality_run_installs_page_sink_writes_page_config_and_preserves_done_cells() {
        use ffmpegfreeui_rs_core::tools::quality::page::{
            QualityCellSnapshot, QualityCellState, QualityFileSnapshot, QualityPageConfig,
            QualityRunSnapshot, page_document_json,
        };
        let dir = test_dir("quality-page-run");
        let (_, data_dir, reference, candidate) = quality_page_fixture(&dir);
        let candidate_text = candidate.to_string_lossy().into_owned();
        // 预置页面：旧配置 + 已完成的 PSNR 成绩（frames 必须被 preserve 保留）。
        let config = QualityPageConfig {
            reference: "/videos/old.mkv".to_owned(),
            candidates: vec![candidate_text.clone()],
            ..QualityPageConfig::default()
        };
        let mut cells: [QualityCellSnapshot; 4] = Default::default();
        cells[0] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(41.0),
            frames: vec![(0, 41.0), (1, 42.0)],
            processed_frames: 2,
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        let snapshot = QualityRunSnapshot {
            finished: true,
            reference: "/videos/old.mkv".to_owned(),
            metrics: vec![QualityMetric::Psnr],
            files: vec![QualityFileSnapshot {
                path: candidate_text.clone(),
                state: QualityCellState::Done,
                fps: 25.0,
                cells,
                ..QualityFileSnapshot::default()
            }],
            ..QualityRunSnapshot::default()
        };
        std::fs::write(
            data_dir.join("QualityPage.json"),
            page_document_json(&config, &snapshot),
        )
        .expect("预置页面");
        // 重新加载以读取预置文档。
        let media = Arc::new(
            crate::media::MediaRoots::from_roots(&[dir.join("media")], &data_dir).expect("媒体根"),
        );
        let store = crate::quality_page::QualityPageStore::load(&data_dir, media);

        let (service, _recorder) =
            service_with_fake_ffmpeg(&dir, &quality_ssim_script(), "#!/bin/sh\nexit 1\n");
        service.install_quality_page_store(Arc::clone(&store));
        let media_info = engine_media(0.08, "25/1");
        let request = quality_page_request(&reference, &candidate, &media_info, &["ssim"], true);
        let page_config = quality_page_config(&reference, &candidate, [false, true, false, false]);
        let response = service
            .run_with_page_config(
                ToolKind::Quality,
                ToolRequestDto::Quality(request),
                Some(page_config),
            )
            .expect("启动质量运行");
        let ToolRunResponse::Run { run_id } = response else {
            panic!("质量运行应返回 run：{response:?}");
        };
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");

        let view = store.view().expect("终态视图");
        assert_eq!(view.active_run_id, None, "终态后活动 run id 清空");
        assert_eq!(view.evaluation_run_id.as_deref(), Some(run_id.as_str()));
        let doc = view.document.expect("页面文档");
        assert_eq!(
            doc["reference"],
            serde_json::json!(reference.to_string_lossy()),
            "page_config 已在运行前写入页面配置"
        );
        assert_eq!(
            doc["candidates"],
            serde_json::json!([candidate_text]),
            "page_config 覆盖候选列表"
        );
        assert_eq!(doc["evaluation"]["finished"], serde_json::json!(true));
        assert_eq!(doc["evaluation"]["running"], serde_json::json!(false));
        let files = doc["evaluation"]["files"].as_array().expect("files");
        assert_eq!(files.len(), 1);
        let results = &files[0]["results"];
        assert_eq!(
            results["PSNR"]["status"],
            serde_json::json!("done"),
            "preserve_existing 保留已有 Done 成绩：{results}"
        );
        assert_eq!(
            results["PSNR"]["frames"],
            serde_json::json!([41.0, 42.0]),
            "preserve_existing 保留已有帧曲线：{results}"
        );
        assert_eq!(
            results["SSIM"]["status"],
            serde_json::json!("done"),
            "新指标 SSIM 已评测：{results}"
        );
        assert_eq!(
            results["SSIM"]["frames"].as_array().map(Vec::len),
            Some(2),
            "SSIM 应写入 2 帧：{results}"
        );
        // 落盘与视图一致。
        let disk: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(data_dir.join("QualityPage.json")).expect("读页面"),
        )
        .expect("页面 JSON");
        assert_eq!(disk, doc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_start_guard_is_atomic_under_concurrency() {
        let dir = test_dir("quality-atomic-guard");
        let (service, _recorder) =
            service_with_fake_ffmpeg(&dir, &quality_slow_failing_script(), "#!/bin/sh\nexit 1\n");
        let media = engine_media(0.08, "25/1");
        let (job, commands) = engine_job(
            &dir,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &media,
            &media,
        );
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let service = Arc::clone(&service);
            let job = job.clone();
            let commands = commands.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                service.start_quality(job, commands, "并发".to_owned(), false, None)
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("并发线程"))
            .collect();
        let accepted: Vec<ToolRunId> = results
            .iter()
            .filter_map(|result| result.as_ref().ok().cloned())
            .collect();
        let rejected: Vec<String> = results
            .iter()
            .filter_map(|result| result.as_ref().err().cloned())
            .collect();
        assert_eq!(accepted.len(), 1, "并发 start 只允许一个成功：{results:?}");
        assert_eq!(rejected.len(), 7);
        assert!(
            rejected.iter().all(|error| error == "已有质量评测正在运行"),
            "{rejected:?}"
        );
        let dto = wait_run_done(&service, &accepted[0]);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        // 终态后可再次启动（守卫释放）。
        let next = service
            .start_quality(
                job.clone(),
                commands.clone(),
                "再次".to_owned(),
                false,
                None,
            )
            .expect("终态后允许新运行");
        let dto = wait_run_done(&service, &next);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_and_bitrate_start_guards_are_atomic_under_concurrency() {
        let dir = test_dir("extract-bitrate-atomic-guard");
        let extract_script = format!(
            r#"#!/bin/sh
{probe}
for arg in "$@"; do out="$arg"; done
case "$out" in -*) exit 0 ;; esac
sleep 1
: > "$out"
exit 0
"#,
            probe = probe_skip_prelude()
        );
        let bitrate_probe_script = "#!/bin/sh\nsleep 1\nexit 1\n";
        let (service, _recorder) =
            service_with_fake_ffmpeg(&dir, &extract_script, bitrate_probe_script);
        // 抽流：8 线程并发 start_extract 仅一个成功。
        let source = dir.join("source.mkv");
        std::fs::write(&source, b"src").expect("写源文件");
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "并发抽流",
            Some(output.clone()),
        );
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let service = Arc::clone(&service);
            let source = source.clone();
            let command = command.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                service.start_extract(source, vec![command], 1.0, None)
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("抽流并发线程"))
            .collect();
        let accepted: Vec<ToolRunId> = results
            .iter()
            .filter_map(|result| result.as_ref().ok().cloned())
            .collect();
        let rejected: Vec<String> = results
            .iter()
            .filter_map(|result| result.as_ref().err().cloned())
            .collect();
        assert_eq!(accepted.len(), 1, "并发抽流只允许一个成功：{results:?}");
        assert!(
            rejected.iter().all(|error| error == "已有抽流任务正在运行"),
            "{rejected:?}"
        );
        let dto = wait_run_done(&service, &accepted[0]);
        assert_ne!(dto.state, ApiRunState::Running, "{dto:?}");

        // 比特率：8 线程并发 start_bitrate 仅一个成功。
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let service = Arc::clone(&service);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                service.start_bitrate(
                    vec![BitrateInput {
                        path: PathBuf::from("/videos/missing.mkv"),
                        selection: String::new(),
                    }],
                    BitratePrecision::PerSecond,
                    BitrateView::Both,
                    None,
                )
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("比特率并发线程"))
            .collect();
        let accepted: Vec<ToolRunId> = results
            .iter()
            .filter_map(|result| result.as_ref().ok().cloned())
            .collect();
        let rejected: Vec<String> = results
            .iter()
            .filter_map(|result| result.as_ref().err().cloned())
            .collect();
        assert_eq!(accepted.len(), 1, "并发比特率只允许一个成功：{results:?}");
        assert!(
            rejected
                .iter()
                .all(|error| error == "已有比特率分析正在运行"),
            "{rejected:?}"
        );
        let dto = wait_run_done(&service, &accepted[0]);
        assert_ne!(dto.state, ApiRunState::Running, "{dto:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_run_with_blocked_page_store_still_runs_without_overwriting() {
        let dir = test_dir("quality-page-blocked-run");
        let (_, data_dir, _, _) = quality_page_fixture(&dir);
        let corrupt = b"{broken".to_vec();
        std::fs::write(data_dir.join("QualityPage.json"), &corrupt).expect("写损坏页面");
        let media_roots = Arc::new(
            crate::media::MediaRoots::from_roots(&[dir.join("media")], &data_dir).expect("媒体根"),
        );
        let store = crate::quality_page::QualityPageStore::load(&data_dir, media_roots);
        let (service, _recorder) =
            service_with_fake_ffmpeg(&dir, &quality_slow_failing_script(), "#!/bin/sh\nexit 1\n");
        service.install_quality_page_store(Arc::clone(&store));
        let media = engine_media(0.08, "25/1");
        let (job, commands) = engine_job(
            &dir,
            vec![QualityMetric::Psnr],
            QualitySampling::full(),
            &media,
            &media,
        );
        let run_id = service
            .start_quality(job, commands, "blocked".to_owned(), false, None)
            .expect("blocked 页面不阻断质量运行");
        let dto = wait_run_done(&service, &run_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        assert_eq!(
            std::fs::read(data_dir.join("QualityPage.json")).expect("读页面"),
            corrupt,
            "运行不得覆盖损坏原文件"
        );
        let view = store.view().expect("视图");
        assert_eq!(view.document, None);
        assert_eq!(
            view.blocked.as_ref().map(|blocked| blocked.reason),
            Some(crate::api::tools::QualityPageBlockedReason::Corrupt)
        );
        assert_eq!(view.active_run_id, None);
        assert_eq!(view.evaluation_run_id.as_deref(), Some(run_id.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejected_second_quality_run_does_not_write_page_config() {
        let dir = test_dir("quality-page-config-guard");
        let (store, _data_dir, reference, candidate) = quality_page_fixture(&dir);
        let (service, _recorder) =
            service_with_fake_ffmpeg(&dir, &quality_slow_failing_script(), "#!/bin/sh\nexit 1\n");
        service.install_quality_page_store(Arc::clone(&store));
        let media = engine_media(0.08, "25/1");
        let request = quality_page_request(&reference, &candidate, &media, &["psnr"], false);
        let first_config = quality_page_config(&reference, &candidate, [true, false, false, false]);
        let first = service
            .run_with_page_config(
                ToolKind::Quality,
                ToolRequestDto::Quality(request.clone()),
                Some(first_config),
            )
            .expect("首轮质量运行");
        let ToolRunResponse::Run { run_id: first_id } = first else {
            panic!("应返回 run");
        };
        // 运行中：第二次质量 run 被守卫拒绝，且其 page_config 不得写入/覆盖页面。
        let second_config = serde_json::json!({
            "reference": "/videos/second.mkv",
            "candidates": [candidate.to_string_lossy()],
            "metric_flags": [true, false, false, false],
            "sampling_flags": [false, false, false, false],
            "thresholds": ["0.1", "0.001", "0.1", "0.1"],
            "model": {"label": "AUTO", "cuda": false, "local": false},
            "local_models": [],
            "chart_metric": 0
        });
        let error = service
            .run_with_page_config(
                ToolKind::Quality,
                ToolRequestDto::Quality(request.clone()),
                Some(second_config),
            )
            .expect_err("活动质量运行期间必须拒绝第二个质量 run");
        assert!(error.contains("已有质量评测正在运行"), "{error}");
        let view = store.view().expect("运行中视图");
        assert_eq!(view.active_run_id.as_deref(), Some(first_id.as_str()));
        let doc = view.document.expect("运行中文档");
        assert_eq!(
            doc["reference"],
            serde_json::json!(reference.to_string_lossy()),
            "被拒绝的第二次请求不得覆盖页面配置"
        );
        assert_eq!(doc["evaluation"]["running"], serde_json::json!(true));
        let dto = wait_run_done(&service, &first_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");

        // 终态后允许新运行（守卫释放），新 page_config 生效。
        let third_config = serde_json::json!({
            "reference": reference.to_string_lossy(),
            "candidates": [candidate.to_string_lossy()],
            "metric_flags": [true, false, false, false],
            "sampling_flags": [false, false, false, false],
            "thresholds": ["0.1", "0.001", "0.1", "0.1"],
            "model": {"label": "AUTO", "cuda": false, "local": false},
            "local_models": [],
            "chart_metric": 0
        });
        let third = service
            .run_with_page_config(
                ToolKind::Quality,
                ToolRequestDto::Quality(request),
                Some(third_config),
            )
            .expect("终态后允许新质量运行");
        let ToolRunResponse::Run { run_id: third_id } = third else {
            panic!("应返回 run");
        };
        let dto = wait_run_done(&service, &third_id);
        assert_eq!(dto.state, ApiRunState::Completed, "{dto:?}");
        let view = store.view().expect("终态视图");
        assert_eq!(view.active_run_id, None);
        assert_eq!(view.evaluation_run_id.as_deref(), Some(third_id.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
