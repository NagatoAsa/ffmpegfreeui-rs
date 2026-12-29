//! `HttpToolsHost`: browser-side [`ToolsHost`] over the same-origin
//! `/api/v1/tools/*` endpoints.
//!
//! - `capabilities` / VMAF model fields come from `GET /tools/capabilities`
//!   (cached; re-requested when feature paths change or after login);
//! - `probe_media` is the synchronous cache contract: a cache hit returns the
//!   result, a miss starts `POST /tools/probe` and returns the fixed Chinese
//!   [`PROBE_PENDING_MESSAGE`] without blocking; the UI retries next frame;
//! - `start_stream_probe` posts `/tools/probe` and fills the shared
//!   `StreamProbeState` with the mapped stream-selector data;
//! - `submit_queue` (structured [`ServerToolRequest`]) and
//!   `start_extract`/`start_bitrate_run`/`submit_quality_run` run the server
//!   flow `POST /tools/{tool}/plan` -> block on `errors` -> `POST
//!   /tools/{tool}/run`; queue tools notify + refresh the queue, run tools
//!   store the `run_id` and poll `GET /tools/runs/{id}` every
//!   [`model::RUN_POLL_INTERVAL_MS`];
//! - cancellation sends `DELETE /tools/runs/{id}`; bitrate keeps polling to its
//!   terminal status so partial per-file results and the current file's
//!   `Stopped` error are applied (other run tools stop tracking on `204`);
//! - `start_vmaf_model_check` (`POST /tools/vmaf-model-check`), polling
//!   (`GET`, every [`model::VMAF_CHECK_POLL_INTERVAL_MS`]) and cancellation
//!   (`DELETE`) mirror the service `VmafCheckState` into the UI
//!   `VmafModelCheckState` (VMAF per-model check); generation/last-check
//!   epoch and session end drop stale results;
//! - quality metric summaries are mapped from `notice` SSE events
//!   ([`handle_sse_notice`]); terminal bitrate runs carry per-file summaries in
//!   `/tools/runs/{id}` and the Web fetches the points pages before handing the
//!   run to the tracker (a terminal Completed/Cancelled run without results
//!   surfaces an explicit protocol error instead of an unavailable marker);
//! - no local process/thread/filesystem/ffmpeg is used; all work is fetch +
//!   `spawn_local` driven by the browser.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::bitrate::{BitratePrecision, BitrateView};
use ffmpegfreeui_rs_core::tools::quality::page::{
    QualityCellState, QualityPageConfig, metric_index,
};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCommand, QualityJob, QualityMetric, QualityResult,
};
use ffmpegfreeui_rs_platform_wasm::ffmpeg::{FfmpegCapabilities, FfmpegVersion};
use ffmpegfreeui_rs_ui::events::{AppUiEvent, UiNoticeLevel};
use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeState;
use ffmpegfreeui_rs_ui::pages::tools::bitrate::{
    BitrateFileStatus, BitrateRequestFile, BitrateRunState,
};
use ffmpegfreeui_rs_ui::pages::tools::extract::ExtractRunState;
use ffmpegfreeui_rs_ui::pages::tools::quality::{QualityRunState, VmafModelCheckState};
use ffmpegfreeui_rs_ui::pages::tools::{
    QualityPageBlockedView, QualityPageHostLoad, QualityPageHostState, QualityPageHostView,
    QualityPagePersistence, ServerToolRequest, ToolNotifyLevel, ToolRunRequest, ToolsHost,
};
use serde_json::Value;
#[cfg(feature = "e2e")]
use serde_json::json;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, WebState};
use crate::core::tools as model;
use crate::core::tools::{
    BitrateAction, BitrateFileErrorKind, BitrateResultAssembler, BitrateRetrievalOutcome,
    CAPABILITIES_RETRY_INTERVAL_MS, CancelOutcome, ExtractAction, PROBE_PENDING_MESSAGE,
    ParsedToolRunStatus, PlanGate, ProbeLookup, QualityAction, QualityTracker,
    RUN_NOT_FOUND_MESSAGE, RunStart, RunState, ToolCapabilities, ToolKind, ToolRunStatus,
};
use crate::queue_bridge::QueueBridgeHttp;

/// Global host handle for the SSE notice hook and e2e state (`None` before
/// the shell installs the host).
static ACTIVE: OnceLock<Arc<Shared>> = OnceLock::new();

/// Shared mutable host state.
struct Shared {
    web: Arc<WebState>,
    queue: Arc<QueueBridgeHttp>,
    inner: Mutex<Inner>,
    extract_state: Arc<ExtractRunState>,
    bitrate_state: Arc<BitrateRunState>,
    quality_state: Arc<QualityRunState>,
    quality_page_state: Arc<QualityPageHostState>,
    quality_page_persistence: OnceLock<Arc<dyn QualityPagePersistence>>,
}

/// Tools-host inner state (caches/trackers; all guarded by one mutex).
struct Inner {
    capabilities: model::ToolsCapabilitiesState,
    /// Wall-clock ms (`Date.now()`) before which a failed capability load is
    /// not retried automatically. Explicit refreshes bypass this cooldown.
    capabilities_retry_at: Option<f64>,
    probes: model::ProbeCache,
    feature_paths: Option<FeatureProgramsTable>,
    extract: model::ExtractTracker,
    extract_run_id: Option<String>,
    extract_generation: u64,
    bitrate: model::BitrateTracker,
    bitrate_run_id: Option<String>,
    bitrate_generation: u64,
    quality: QualityTracker,
    quality_run_id: Option<String>,
    quality_generation: u64,
    quality_cancel_sent: bool,
    /// 服务端质量运行仍在活动（运行开始到终态轮询/附着）。配置保存期间冻结。
    quality_run_active: bool,
    /// 质量页配置保存单飞/合并/失败重试状态机。
    quality_page: model::QualityConfigSaver,
    /// 页面首次读取/重新读取在途。
    quality_page_load_in_flight: bool,
    /// 首次读取失败后的自动重试时间（`Date.now()` 毫秒）。
    quality_page_load_retry_at: Option<f64>,
    /// 页面读取尝试代次（会话重置/新请求后丢弃迟到响应）。
    quality_page_load_attempt: u64,
    stream_probe: Option<Arc<StreamProbeState>>,
    /// Current VMAF per-model check state (Web polling mirror of the service
    /// `VmafCheckState`; `None` = no check started in this browser session).
    vmaf_check: Option<Arc<VmafModelCheckState>>,
    /// Generation bumped on start / cancel-race / path change / session end;
    /// stale poll responses are dropped.
    vmaf_check_generation: u64,
    /// Last `scan_error` from a `/tools/vmaf-model-check` envelope (authoritative
    /// after the first check; before that `vmaf_model_scan_error` falls back to
    /// the capability error).
    vmaf_scan_error: Option<String>,
    vmaf_scan_error_known: bool,
    /// Latest `vmaf_models` from a `/tools/vmaf-model-check` envelope; preferred
    /// over the capability snapshot so a late capability response cannot roll
    /// back the post-check model list.
    vmaf_models_override: Option<Vec<String>>,
}

impl Inner {
    fn new() -> Self {
        Self {
            capabilities: model::ToolsCapabilitiesState::default(),
            capabilities_retry_at: None,
            probes: model::ProbeCache::new(),
            feature_paths: None,
            extract: model::ExtractTracker::default(),
            extract_run_id: None,
            extract_generation: 0,
            bitrate: model::BitrateTracker::default(),
            bitrate_run_id: None,
            bitrate_generation: 0,
            quality: QualityTracker::default(),
            quality_run_id: None,
            quality_generation: 0,
            quality_cancel_sent: false,
            quality_run_active: false,
            quality_page: model::QualityConfigSaver::new(),
            quality_page_load_in_flight: false,
            quality_page_load_retry_at: None,
            quality_page_load_attempt: 0,
            stream_probe: None,
            vmaf_check: None,
            vmaf_check_generation: 0,
            vmaf_scan_error: None,
            vmaf_scan_error_known: false,
            vmaf_models_override: None,
        }
    }

    fn is_current(&self, tool: ToolKind, generation: u64) -> bool {
        match tool {
            ToolKind::Extract => self.extract_generation == generation,
            ToolKind::Bitrate => self.bitrate_generation == generation,
            ToolKind::Quality => self.quality_generation == generation,
            ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper => true,
        }
    }

    fn set_run_id(&mut self, tool: ToolKind, run_id: Option<String>) {
        match tool {
            ToolKind::Extract => self.extract_run_id = run_id,
            ToolKind::Bitrate => self.bitrate_run_id = run_id,
            ToolKind::Quality => self.quality_run_id = run_id,
            ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper => {}
        }
    }

    fn run_id(&self, tool: ToolKind) -> Option<String> {
        match tool {
            ToolKind::Extract => self.extract_run_id.clone(),
            ToolKind::Bitrate => self.bitrate_run_id.clone(),
            ToolKind::Quality => self.quality_run_id.clone(),
            ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper => None,
        }
    }
}

/// [`QualityPagePersistence`] adapter over the shared HTTP tools host state.
struct HttpQualityPagePersistence {
    shared: Arc<Shared>,
}

impl QualityPagePersistence for HttpQualityPagePersistence {
    fn snapshot(&self) -> ffmpegfreeui_rs_ui::pages::tools::QualityPageHostSnapshot {
        self.shared.quality_page_state.snapshot()
    }

    fn ensure_loaded(&self) {
        HttpToolsHost::ensure_quality_page_loaded(&self.shared);
    }

    fn reload(&self) {
        HttpToolsHost::spawn_quality_page_reload(&self.shared);
    }

    fn save_config(&self, config: QualityPageConfig) {
        HttpToolsHost::save_quality_page_config(&self.shared, config);
    }

    fn clear_records(&self, path: Option<String>) {
        HttpToolsHost::spawn_quality_page_clear(&self.shared, path);
    }

    fn remove_files(&self, paths: Vec<String>, all: bool, config: QualityPageConfig) {
        HttpToolsHost::spawn_quality_page_remove(&self.shared, paths, all, config);
    }
}

/// Purpose of a `GET /api/v1/quality/page` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QualityPageLoadPurpose {
    /// First load of the page (gates start/config writes; failures retried with backoff).
    Initial,
    /// Server-authoritative refresh after an action/save rejection.
    Reload,
}

/// Failure of a quality page GET (session expiry handled by the API client).
enum QualityPageFetchError {
    /// The session ended while the request was in flight.
    Unauthenticated,
    /// Non-2xx response with server error envelope/text.
    Http { status: u16, text: String },
    /// Transport failure.
    Transport(String),
    /// Malformed success body.
    Parse(String),
}

/// Fixed prefix for clear action failures (matches the service message).
const QUALITY_PAGE_CLEAR_FAILED_MESSAGE: &str = "清除质量评测页面记录失败";
/// Fixed prefix for remove action failures (matches the service message).
const QUALITY_PAGE_REMOVE_FAILED_MESSAGE: &str = "移除质量评测页面文件失败";

/// Browser-side tools host installed by the WebUI shell.
pub struct HttpToolsHost {
    shared: Arc<Shared>,
}

impl HttpToolsHost {
    /// Create the host around the shared session state and queue bridge, and
    /// register it as the active host for SSE/e2e hooks.
    #[must_use]
    pub fn new(web: Arc<WebState>, queue: Arc<QueueBridgeHttp>) -> Arc<Self> {
        let shared = Arc::new(Shared {
            web,
            queue,
            inner: Mutex::new(Inner::new()),
            extract_state: ExtractRunState::new(),
            bitrate_state: BitrateRunState::new(),
            quality_state: QualityRunState::new(),
            quality_page_state: Arc::new(QualityPageHostState::new()),
            quality_page_persistence: OnceLock::new(),
        });
        let _ = shared
            .quality_page_persistence
            .set(Arc::new(HttpQualityPagePersistence {
                shared: Arc::clone(&shared),
            }));
        let _ = ACTIVE.set(Arc::clone(&shared));
        Arc::new(Self { shared })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        Self::lock_shared(&self.shared)
    }

    fn lock_shared(shared: &Shared) -> MutexGuard<'_, Inner> {
        shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // -- notifications -----------------------------------------------------

    fn notice(&self, level: ToolNotifyLevel, text: String) {
        Self::push_notice(&self.shared.web, level, text);
    }

    fn push_notice(web: &WebState, level: ToolNotifyLevel, text: String) {
        let level = match level {
            ToolNotifyLevel::Info | ToolNotifyLevel::Success => UiNoticeLevel::Info,
            ToolNotifyLevel::Warning => UiNoticeLevel::Warning,
            ToolNotifyLevel::Error => UiNoticeLevel::Error,
        };
        web.push_event(AppUiEvent::Notice { level, text });
    }

    // -- capabilities ------------------------------------------------------

    /// Start a `/tools/capabilities` request if none is loaded/in flight.
    ///
    /// A failed load is retried after [`CAPABILITIES_RETRY_INTERVAL_MS`] (the
    /// quality page polls `vmaf_model_names`, so this also acts as a periodic
    /// refresh while a tools page is visible); `refresh_vmaf_models` and the
    /// next tool operation retry immediately.
    fn ensure_capabilities(&self) {
        let now = js_sys::Date::now();
        let seq = {
            let mut inner = self.lock();
            if inner.capabilities.is_loaded() || inner.capabilities.is_requested() {
                return;
            }
            if inner
                .capabilities_retry_at
                .is_some_and(|retry_at| now < retry_at)
            {
                return;
            }
            inner.capabilities_retry_at = None;
            inner.capabilities.begin_request()
        };
        self.spawn_capabilities(seq);
    }

    /// Invalidate and re-request capabilities (feature paths changed/refresh).
    fn refresh_capabilities(&self) {
        let seq = {
            let mut inner = self.lock();
            inner.capabilities_retry_at = None;
            inner.capabilities.invalidate();
            inner.capabilities.begin_request()
        };
        self.spawn_capabilities(seq);
    }

    fn spawn_capabilities(&self, seq: u64) {
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            if !shared.web.is_authenticated() {
                return;
            }
            let request = model::capabilities_request();
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                return;
            }
            let mut inner = Self::lock_shared(&shared);
            match result {
                Ok(response) if response.is_success() => {
                    if inner.capabilities.apply_body(seq, &response.text) {
                        if inner.capabilities.is_loaded() {
                            inner.capabilities_retry_at = None;
                        } else {
                            // Malformed body was mapped to an error: retry later.
                            inner.capabilities_retry_at =
                                Some(js_sys::Date::now() + CAPABILITIES_RETRY_INTERVAL_MS as f64);
                        }
                    }
                }
                Ok(response) => {
                    let message = model::api_error_message(response.status, &response.text);
                    if inner.capabilities.apply_error(seq, message) {
                        inner.capabilities_retry_at =
                            Some(js_sys::Date::now() + CAPABILITIES_RETRY_INTERVAL_MS as f64);
                    }
                }
                Err(error) => {
                    if inner
                        .capabilities
                        .apply_error(seq, format!("加载工具能力失败：{error}"))
                    {
                        inner.capabilities_retry_at =
                            Some(js_sys::Date::now() + CAPABILITIES_RETRY_INTERVAL_MS as f64);
                    }
                }
            }
        });
    }

    fn capabilities_snapshot(&self) -> Option<ToolCapabilities> {
        self.ensure_capabilities();
        self.lock().capabilities.snapshot().cloned()
    }

    fn feature_programs(&self, feature: FfmpegFeature) -> (String, String) {
        let table = {
            let inner = self.lock();
            inner.feature_paths.clone()
        }
        .or_else(|| {
            ffmpegfreeui_rs_ui::remote::ffmpeg::ffmpeg_backend()
                .and_then(|backend| backend.state())
                .map(|state| state.resolved)
        });
        match table {
            Some(table) => {
                let programs = table.get(feature);
                (
                    programs.ffmpeg.to_string_lossy().into_owned(),
                    programs.ffprobe.to_string_lossy().into_owned(),
                )
            }
            None => (String::new(), String::new()),
        }
    }

    // -- probes ------------------------------------------------------------

    fn spawn_probe(&self, feature: FfmpegFeature, path: PathBuf) {
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            if !shared.web.is_authenticated() {
                return;
            }
            let request = model::probe_request(feature, &path);
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                return;
            }
            let resolved: Result<MediaInfo, String> = match result {
                Ok(response) if response.is_success() => {
                    model::parse_probe_response(&response.text)
                }
                Ok(response) => Err(model::api_error_message(response.status, &response.text)),
                Err(error) => Err(format!("探测媒体信息失败：{error}")),
            };
            let mut inner = Self::lock_shared(&shared);
            inner.probes.resolve_result(feature, &path, resolved);
        });
    }

    // -- run flow ----------------------------------------------------------

    /// Dispatch a structured tool request: reset the tool's UI state and start
    /// the plan -> run flow.
    fn start_server_tool(&self, server: ServerToolRequest) {
        if !self.shared.web.is_authenticated() {
            self.notice(ToolNotifyLevel::Warning, "请先登录后再运行工具".to_owned());
            return;
        }
        // Next tool operation: retry a previously failed capability load now
        // (unless it already loaded or is in flight).
        self.ensure_capabilities();
        let tool = match server.tool_id() {
            "concat" => ToolKind::Concat,
            "mux" => ToolKind::Mux,
            "extract" => ToolKind::Extract,
            "quality" => ToolKind::Quality,
            "bitrate" => ToolKind::Bitrate,
            _ => ToolKind::Whisper,
        };
        let body = match &server {
            ServerToolRequest::Concat { files, output } => model::concat_body(files, output),
            ServerToolRequest::Mux {
                files,
                output,
                defaults,
                chapters_from,
                metadata_from,
            } => model::mux_body(files, output, defaults, *chapters_from, *metadata_from),
            ServerToolRequest::Extract {
                source,
                output_dir,
                targets,
            } => model::extract_body(source, output_dir, targets),
            ServerToolRequest::Quality {
                job,
                preserve_existing,
                page_config,
                ..
            } => model::quality_body(job, *preserve_existing, page_config.as_deref()),
            ServerToolRequest::Bitrate {
                files,
                precision,
                view,
            } => model::bitrate_body(files, *precision, *view),
            ServerToolRequest::Whisper { options } => model::whisper_body(options),
        };
        let generation = {
            let mut inner = self.lock();
            match &server {
                ServerToolRequest::Extract { targets, .. } => {
                    inner.extract_generation = inner.extract_generation.wrapping_add(1);
                    inner.extract_run_id = None;
                    inner.extract.begin(targets.len());
                    self.shared.extract_state.begin(targets.len());
                    inner.extract_generation
                }
                ServerToolRequest::Bitrate {
                    files,
                    precision,
                    view,
                } => {
                    inner.bitrate_generation = inner.bitrate_generation.wrapping_add(1);
                    inner.bitrate_run_id = None;
                    let paths: Vec<String> = files
                        .iter()
                        .map(|file| file.path.to_string_lossy().into_owned())
                        .collect();
                    inner.bitrate.begin(&paths);
                    self.shared.bitrate_state.begin(files, *precision, *view);
                    inner.bitrate_generation
                }
                ServerToolRequest::Quality {
                    job,
                    commands,
                    note,
                    preserve_existing,
                    ..
                } => {
                    inner.quality_generation = inner.quality_generation.wrapping_add(1);
                    inner.quality_run_id = None;
                    inner.quality_cancel_sent = false;
                    inner.quality_run_active = true;
                    inner.quality = QualityTracker::new(model::quality_cell_plans(commands));
                    let candidates: Vec<String> = job
                        .candidates
                        .iter()
                        .map(|candidate| candidate.path.to_string_lossy().into_owned())
                        .collect();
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
                    self.shared.quality_state.begin_with_timing(
                        &job.reference.to_string_lossy(),
                        &candidates,
                        &candidate_fps,
                        job.start,
                        &job.metrics,
                        note,
                        *preserve_existing,
                    );
                    for command in commands {
                        let path = command.candidate.to_string_lossy().into_owned();
                        self.shared.quality_state.begin_file(&path);
                        self.shared
                            .quality_state
                            .begin_metric(&path, command.metric);
                        if let Some(error) = &command.prefailed {
                            self.shared
                                .quality_state
                                .fail_metric(&path, command.metric, error);
                        }
                    }
                    inner.quality_generation
                }
                _ => 0,
            }
        };
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            Self::run_tool(shared, tool, body, generation).await;
        });
    }

    async fn run_tool(shared: Arc<Shared>, tool: ToolKind, body: Value, generation: u64) {
        if !shared.web.is_authenticated() {
            return;
        }
        // 1) plan: validate server-side (path roots, whisper filter, quality media).
        let plan_request = model::plan_request(tool, &body);
        let plan_result = api::request(
            &shared.web,
            plan_request.method,
            &plan_request.path,
            plan_request.body.as_deref(),
        )
        .await;
        if !shared.web.is_authenticated() {
            return;
        }
        let plan = match plan_result {
            Ok(response) if response.is_success() => match model::parse_plan(&response.text) {
                Ok(plan) => plan,
                Err(message) => {
                    Self::fail_tool(
                        &shared,
                        tool,
                        generation,
                        format!("无法开始{}：{message}", tool.label()),
                    );
                    return;
                }
            },
            Ok(response) => {
                Self::fail_tool(
                    &shared,
                    tool,
                    generation,
                    format!(
                        "无法开始{}：{}",
                        tool.label(),
                        model::api_error_message(response.status, &response.text)
                    ),
                );
                return;
            }
            Err(error) => {
                Self::fail_tool(
                    &shared,
                    tool,
                    generation,
                    format!("无法开始{}：{error}", tool.label()),
                );
                return;
            }
        };
        match model::plan_gate(&plan) {
            PlanGate::Block { errors } => {
                Self::fail_tool(
                    &shared,
                    tool,
                    generation,
                    format!("无法开始{}：{}", tool.label(), errors.join("；")),
                );
                return;
            }
            PlanGate::Proceed { warnings } => {
                if !warnings.is_empty() {
                    Self::push_notice(
                        &shared.web,
                        ToolNotifyLevel::Warning,
                        format!("{}提示：{}", tool.label(), warnings.join("；")),
                    );
                }
            }
        }
        // 2) run: queue task (concat/mux/whisper) or background run (extract/...).
        let run_request = model::run_request(tool, &body);
        let run_result = api::request(
            &shared.web,
            run_request.method,
            &run_request.path,
            run_request.body.as_deref(),
        )
        .await;
        if !shared.web.is_authenticated() {
            return;
        }
        let start = match run_result {
            Ok(response) if response.is_success() => {
                match model::parse_run_response(&response.text) {
                    Ok(start) => start,
                    Err(message) => {
                        Self::fail_tool(
                            &shared,
                            tool,
                            generation,
                            format!("无法开始{}：{message}", tool.label()),
                        );
                        return;
                    }
                }
            }
            Ok(response) => {
                Self::fail_tool(
                    &shared,
                    tool,
                    generation,
                    format!(
                        "无法开始{}：{}",
                        tool.label(),
                        model::api_error_message(response.status, &response.text)
                    ),
                );
                return;
            }
            Err(error) => {
                Self::fail_tool(
                    &shared,
                    tool,
                    generation,
                    format!("无法开始{}：{error}", tool.label()),
                );
                return;
            }
        };
        let queue_tool = model::is_queue_tool(tool);
        match start {
            RunStart::Task { task_id } => {
                shared.queue.refresh_snapshot();
                if queue_tool {
                    Self::push_notice(
                        &shared.web,
                        ToolNotifyLevel::Success,
                        format!("已添加到编码队列：{}（任务 {task_id}）", tool.label()),
                    );
                } else {
                    Self::push_notice(
                        &shared.web,
                        ToolNotifyLevel::Error,
                        format!("{}返回了队列任务（应为后台运行）：{task_id}", tool.label()),
                    );
                }
            }
            RunStart::Run { run_id } => {
                if queue_tool {
                    Self::fail_tool(
                        &shared,
                        tool,
                        generation,
                        format!("{}返回了后台运行（应为队列任务）：{run_id}", tool.label()),
                    );
                    return;
                }
                let accepted = {
                    let mut inner = Self::lock_shared(&shared);
                    if !inner.is_current(tool, generation) {
                        false
                    } else {
                        inner.set_run_id(tool, Some(run_id.clone()));
                        if tool == ToolKind::Quality {
                            inner.quality_run_active = true;
                        }
                        true
                    }
                };
                if !accepted {
                    return;
                }
                if tool == ToolKind::Quality {
                    shared
                        .quality_page_state
                        .update_run_ids(Some(run_id.clone()), Some(run_id.clone()));
                }
                Self::push_notice(
                    &shared.web,
                    ToolNotifyLevel::Info,
                    format!("已开始{}运行", tool.label()),
                );
                // The user may have requested cancellation before the run id arrived.
                let cancel_pending = match tool {
                    ToolKind::Extract => shared.extract_state.cancel_requested(),
                    ToolKind::Bitrate => shared.bitrate_state.cancel_requested(),
                    ToolKind::Quality => shared.quality_state.cancel_requested(),
                    _ => false,
                };
                if cancel_pending {
                    Self::spawn_cancel(Arc::clone(&shared), tool, generation);
                }
                Self::spawn_poll(shared, tool, run_id, generation);
            }
        }
    }

    /// Mark a run failed before it started (plan/run error) and notify.
    fn fail_tool(shared: &Arc<Shared>, tool: ToolKind, generation: u64, message: String) {
        {
            let mut inner = Self::lock_shared(shared);
            if !inner.is_current(tool, generation) {
                return;
            }
            match tool {
                ToolKind::Extract => {
                    shared.extract_state.fail(message.clone());
                    inner.extract_generation = inner.extract_generation.wrapping_add(1);
                }
                ToolKind::Bitrate => {
                    shared.bitrate_state.fail_all(&message);
                    inner.bitrate_generation = inner.bitrate_generation.wrapping_add(1);
                }
                ToolKind::Quality => {
                    shared.quality_state.finish(false, Some(&message));
                    inner.quality_generation = inner.quality_generation.wrapping_add(1);
                    inner.quality_run_active = false;
                }
                ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper => {}
            }
        }
        if tool == ToolKind::Quality {
            shared.quality_page_state.update_run_ids(None, None);
        }
        Self::push_notice(&shared.web, ToolNotifyLevel::Error, message);
    }

    /// Assemble one terminal bitrate status: fetch the paged points after the
    /// summary and rebuild the complete per-file analyses before the tracker
    /// sees the status.
    ///
    /// Returns `None` when the session or run generation became stale; the
    /// caller stops polling without applying anything. Page failures are
    /// recorded per file and the returned status is a client-side `Failed`
    /// preserving the files that did succeed. An over-budget summary is a
    /// protocol error: no page is requested and the whole run fails.
    async fn complete_bitrate_status(
        shared: &Arc<Shared>,
        generation: u64,
        status: &ParsedToolRunStatus,
        run_id: &str,
    ) -> Option<ToolRunStatus> {
        let Some(result) = status.bitrate.as_ref() else {
            return Some(status.assemble_bitrate_results(BitrateRetrievalOutcome::default()));
        };
        if !status.state.is_terminal() {
            return Some(status.assemble_bitrate_results(BitrateRetrievalOutcome::default()));
        }
        if let Some(error) = model::bitrate_run_budget_error(&result.files) {
            let mut failed = status.clone();
            failed.state = RunState::Failed;
            failed.error = Some(error);
            failed.bitrate = None;
            return Some(failed.assemble_bitrate_results(BitrateRetrievalOutcome::default()));
        }
        let mut outcome = BitrateRetrievalOutcome::default();
        for file in &result.files {
            let Some(summary) = file.analysis.as_ref() else {
                continue;
            };
            if summary.point_count == 0 {
                outcome
                    .analyses
                    .insert(file.index, summary.clone().into_analysis(Vec::new()));
                continue;
            }
            let mut assembler = match BitrateResultAssembler::new(summary.clone()) {
                Ok(assembler) => assembler,
                Err(error) => {
                    outcome.errors.insert(file.index, error);
                    continue;
                }
            };
            let mut error = None;
            while !assembler.is_complete() {
                if !model::bitrate_fetch_allowed(
                    shared.web.is_authenticated(),
                    Self::lock_shared(shared).is_current(ToolKind::Bitrate, generation),
                ) {
                    return None;
                }
                let request = model::bitrate_points_request(
                    run_id,
                    file.index,
                    assembler.next_offset(),
                    model::BITRATE_POINTS_PAGE_SIZE,
                );
                let result = api::request(&shared.web, request.method, &request.path, None).await;
                if !model::bitrate_fetch_allowed(
                    shared.web.is_authenticated(),
                    Self::lock_shared(shared).is_current(ToolKind::Bitrate, generation),
                ) {
                    return None;
                }
                match result {
                    Ok(response) if response.is_success() => {
                        match model::parse_bitrate_points_page(&response.text) {
                            Ok(page) => {
                                if let Err(message) = assembler.push_page(page) {
                                    error = Some(message);
                                    break;
                                }
                            }
                            Err(message) => {
                                error = Some(message);
                                break;
                            }
                        }
                    }
                    Ok(response) => {
                        error = Some(model::api_error_message(response.status, &response.text));
                        break;
                    }
                    Err(message) => {
                        error = Some(format!("读取响应失败：{message}"));
                        break;
                    }
                }
            }
            match error {
                Some(message) => {
                    outcome.errors.insert(file.index, message);
                }
                None => match assembler.finish() {
                    Ok(analysis) => {
                        outcome.analyses.insert(file.index, analysis);
                    }
                    Err(message) => {
                        outcome.errors.insert(file.index, message);
                    }
                },
            }
        }
        if !model::bitrate_fetch_allowed(
            shared.web.is_authenticated(),
            Self::lock_shared(shared).is_current(ToolKind::Bitrate, generation),
        ) {
            return None;
        }
        Some(status.assemble_bitrate_results(outcome))
    }

    fn spawn_poll(shared: Arc<Shared>, tool: ToolKind, run_id: String, generation: u64) {
        spawn_local(async move {
            loop {
                if !shared.web.is_authenticated() {
                    break;
                }
                if !Self::lock_shared(&shared).is_current(tool, generation) {
                    break;
                }
                // Quality: the page requests cancellation on the shared state
                // (native app runner honors `cancel_requested`); the browser
                // has to translate it into DELETE /tools/runs/{id}.
                if tool == ToolKind::Quality {
                    let should_cancel = {
                        let mut inner = Self::lock_shared(&shared);
                        if shared.quality_state.cancel_requested() && !inner.quality_cancel_sent {
                            inner.quality_cancel_sent = true;
                            true
                        } else {
                            false
                        }
                    };
                    if should_cancel {
                        Self::spawn_cancel(Arc::clone(&shared), tool, generation);
                    }
                }
                let request = model::run_status_request(&run_id);
                let result = api::request(&shared.web, request.method, &request.path, None).await;
                if !shared.web.is_authenticated() {
                    break;
                }
                let terminal = match result {
                    Ok(response) if response.is_success() => {
                        match model::parse_run_status(&response.text) {
                            Ok(status) => {
                                let status = if tool == ToolKind::Bitrate {
                                    match Self::complete_bitrate_status(
                                        &shared, generation, &status, &run_id,
                                    )
                                    .await
                                    {
                                        Some(status) => status,
                                        None => break,
                                    }
                                } else {
                                    status.assemble_bitrate_results(
                                        BitrateRetrievalOutcome::default(),
                                    )
                                };
                                let quality_terminal =
                                    tool == ToolKind::Quality && status.state.is_terminal();
                                let terminal =
                                    Self::apply_run_status(&shared, tool, generation, &status);
                                if quality_terminal && terminal {
                                    // 终态后回读服务端页面快照（含 frames/曲线）；代次与
                                    // evaluation_run_id 校验保证新运行丢弃旧回读。
                                    // 同时补存运行期间积压的最新配置（不依赖回读成功）。
                                    Self::flush_quality_page_pending_save(&shared);
                                    Self::spawn_quality_terminal_readback(
                                        Arc::clone(&shared),
                                        run_id.clone(),
                                        generation,
                                    );
                                }
                                terminal
                            }
                            Err(message) => {
                                Self::fail_tool(
                                    &shared,
                                    tool,
                                    generation,
                                    format!("解析运行状态失败：{message}"),
                                );
                                true
                            }
                        }
                    }
                    Ok(response) if response.status == 404 => {
                        Self::fail_tool(
                            &shared,
                            tool,
                            generation,
                            RUN_NOT_FOUND_MESSAGE.to_owned(),
                        );
                        true
                    }
                    Ok(response) => {
                        Self::fail_tool(
                            &shared,
                            tool,
                            generation,
                            model::api_error_message(response.status, &response.text),
                        );
                        true
                    }
                    Err(error) => {
                        Self::fail_tool(
                            &shared,
                            tool,
                            generation,
                            format!("查询运行状态失败：{error}"),
                        );
                        true
                    }
                };
                if terminal {
                    break;
                }
                sleep_ms(model::RUN_POLL_INTERVAL_MS as i32).await;
            }
        });
    }

    /// Apply one run status; returns `true` when the run is terminal.
    fn apply_run_status(
        shared: &Arc<Shared>,
        tool: ToolKind,
        generation: u64,
        status: &ToolRunStatus,
    ) -> bool {
        let mut notifications: Vec<(ToolNotifyLevel, String)> = Vec::new();
        let terminal = {
            let mut inner = Self::lock_shared(shared);
            if !inner.is_current(tool, generation) {
                return true;
            }
            match tool {
                ToolKind::Extract => {
                    let actions = inner.extract.on_status(status);
                    for action in actions {
                        match action {
                            ExtractAction::Progress {
                                index,
                                current,
                                percent,
                            } => {
                                if let Some(current) = current {
                                    shared.extract_state.begin_stream(index, current, percent);
                                } else {
                                    shared.extract_state.set_percent(percent);
                                }
                            }
                            ExtractAction::Fail(error) => {
                                notifications
                                    .push((ToolNotifyLevel::Error, format!("抽流失败：{error}")));
                                shared.extract_state.fail(error);
                            }
                            ExtractAction::Finish { cancelled } => {
                                if cancelled {
                                    notifications
                                        .push((ToolNotifyLevel::Info, "抽流已取消".to_owned()));
                                }
                                shared.extract_state.finish(cancelled);
                            }
                        }
                    }
                    inner.extract.is_terminal()
                }
                ToolKind::Bitrate => {
                    let actions = inner.bitrate.on_status(status);
                    for action in actions {
                        match action {
                            BitrateAction::BeginFile(index) => {
                                shared.bitrate_state.begin_file(index);
                            }
                            BitrateAction::SetStreams {
                                index,
                                selected,
                                available,
                                duration,
                            } => {
                                shared
                                    .bitrate_state
                                    .set_streams(index, selected, available, duration);
                            }
                            BitrateAction::SetResult { index, analysis } => {
                                shared.bitrate_state.set_result(index, analysis);
                            }
                            BitrateAction::SetError { index, kind, error } => {
                                let status = match kind {
                                    BitrateFileErrorKind::Failed => BitrateFileStatus::Failed,
                                    BitrateFileErrorKind::Stopped => BitrateFileStatus::Stopped,
                                };
                                shared.bitrate_state.set_error(index, status, error);
                            }
                            BitrateAction::FailAll(error) => {
                                notifications.push((
                                    ToolNotifyLevel::Error,
                                    format!("比特率分析失败：{error}"),
                                ));
                                shared.bitrate_state.fail_all(&error);
                            }
                            BitrateAction::Finish { cancelled } => {
                                if cancelled {
                                    notifications.push((
                                        ToolNotifyLevel::Info,
                                        "比特率分析已停止".to_owned(),
                                    ));
                                } else {
                                    notifications
                                        .push((ToolNotifyLevel::Info, "比特率分析完成".to_owned()));
                                }
                                shared.bitrate_state.finish(cancelled);
                            }
                        }
                    }
                    inner.bitrate.is_terminal()
                }
                ToolKind::Quality => {
                    let actions = inner.quality.on_status(status);
                    let terminal = status.state.is_terminal();
                    Self::apply_quality_actions(shared, actions, &mut notifications);
                    if terminal {
                        inner.quality_run_active = false;
                        let run_id = inner.quality_run_id.clone();
                        shared.quality_page_state.update_run_ids(None, run_id);
                    }
                    terminal
                }
                ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper => true,
            }
        };
        for (level, text) in notifications {
            Self::push_notice(&shared.web, level, text);
        }
        terminal
    }

    /// Frames already restored/recorded for a Done cell (late SSE notices carry no frames
    /// and must not clear the frames restored by the terminal page read-back).
    fn existing_done_frames(shared: &Shared, path: &str, metric: QualityMetric) -> Vec<(u32, f64)> {
        shared
            .quality_state
            .snapshot()
            .files
            .iter()
            .find(|file| file.path == path)
            .map(|file| {
                let cell = &file.cells[metric_index(metric)];
                if cell.state == QualityCellState::Done {
                    cell.frames.clone()
                } else {
                    Vec::new()
                }
            })
            .unwrap_or_default()
    }

    fn apply_quality_actions(
        shared: &Shared,
        actions: Vec<QualityAction>,
        notifications: &mut Vec<(ToolNotifyLevel, String)>,
    ) {
        for action in actions {
            match action {
                QualityAction::BeginMetric { path, metric } => {
                    // Refreshed/attached runs may already hold live frames for a Running
                    // cell: do not reset it when the poll repeats the current metric.
                    let already_running = shared
                        .quality_state
                        .snapshot()
                        .files
                        .iter()
                        .find(|file| file.path == path)
                        .is_some_and(|file| {
                            file.cells[metric_index(metric)].state == QualityCellState::Running
                        });
                    if !already_running {
                        shared.quality_state.begin_file(&path);
                        shared.quality_state.begin_metric(&path, metric);
                    }
                }
                QualityAction::FinishMetric {
                    path,
                    metric,
                    summary,
                } => {
                    let finished = shared.quality_state.snapshot().finished;
                    let frames = Self::existing_done_frames(shared, &path, metric);
                    shared.quality_state.finish_metric(
                        &path,
                        metric,
                        &QualityResult {
                            summary: Some(summary),
                            frames,
                            model_note: None,
                            ..Default::default()
                        },
                    );
                    if finished {
                        // Late notice after the run completed: update the file
                        // row state from Failed to Done now that a result exists.
                        shared.quality_state.finish_file(&path);
                    }
                }
                QualityAction::FinishMetricDetailed { notice } => {
                    let finished = shared.quality_state.snapshot().finished;
                    let path = notice.candidate.clone();
                    let frames = Self::existing_done_frames(shared, &path, notice.metric);
                    shared.quality_state.finish_metric(
                        &path,
                        notice.metric,
                        &QualityResult {
                            summary: Some(notice.summary),
                            error: notice.error,
                            sampled: notice.sampled,
                            processed_frames: notice.processed_frames,
                            total_frames: notice.total_frames,
                            frame_step: notice.frame_step,
                            first_frame: notice.first_frame,
                            start_seconds: notice.start_seconds,
                            actual_model: notice.actual_model,
                            frames,
                            model_note: None,
                        },
                    );
                    if finished {
                        shared.quality_state.finish_file(&path);
                    }
                }
                QualityAction::FailCells { cells, error } => {
                    for (path, metric) in cells {
                        shared.quality_state.fail_metric(&path, metric, &error);
                    }
                }
                QualityAction::Finish { cancelled, error } => {
                    if let Some(error) = &error {
                        notifications
                            .push((ToolNotifyLevel::Error, format!("质量评测失败：{error}")));
                    }
                    if cancelled {
                        notifications.push((ToolNotifyLevel::Info, "质量评测已取消".to_owned()));
                    }
                    shared.quality_state.finish(cancelled, error.as_deref());
                }
            }
        }
    }

    /// Send `DELETE /tools/runs/{id}` for `tool` and apply the outcome.
    fn spawn_cancel(shared: Arc<Shared>, tool: ToolKind, generation: u64) {
        spawn_local(async move {
            let run_id = {
                let inner = Self::lock_shared(&shared);
                if !inner.is_current(tool, generation) {
                    return;
                }
                inner.run_id(tool)
            };
            let Some(run_id) = run_id else {
                return;
            };
            let request = model::cancel_run_request(&run_id);
            let result = api::request(&shared.web, request.method, &request.path, None).await;
            if !shared.web.is_authenticated() {
                return;
            }
            let mut notifications: Vec<(ToolNotifyLevel, String)> = Vec::new();
            match result {
                Ok(response) => match model::map_cancel_response(response.status, &response.text) {
                    CancelOutcome::Accepted => {
                        let mut inner = Self::lock_shared(&shared);
                        if !inner.is_current(tool, generation) {
                            return;
                        }
                        match tool {
                            ToolKind::Extract => {
                                let actions = inner.extract.on_cancel_accepted();
                                for action in actions {
                                    if let ExtractAction::Finish { cancelled } = action {
                                        shared.extract_state.finish(cancelled);
                                    }
                                }
                                notifications
                                    .push((ToolNotifyLevel::Info, "已请求取消抽流".to_owned()));
                                inner.extract_generation = inner.extract_generation.wrapping_add(1);
                            }
                            ToolKind::Bitrate => {
                                // Keep polling until the server reports the terminal
                                // `cancelled` status: that response carries the partial
                                // per-file results and the current file's `Stopped`.
                                notifications.push((
                                    ToolNotifyLevel::Info,
                                    "已请求停止比特率分析".to_owned(),
                                ));
                            }
                            ToolKind::Quality => {
                                let actions = inner.quality.on_cancel_accepted();
                                Self::apply_quality_actions(&shared, actions, &mut notifications);
                                // Keep polling until the server reports the terminal
                                // cancelled status so the terminal page read-back can
                                // restore frames/snapshot (generation stays current).
                            }
                            ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper => {}
                        }
                    }
                    CancelOutcome::AlreadyFinished => {
                        // The run reached a terminal state; the poll loop keeps
                        // going and applies the final status.
                    }
                    CancelOutcome::NotFound => {
                        Self::fail_tool(
                            &shared,
                            tool,
                            generation,
                            format!("运行记录不存在：{run_id}"),
                        );
                    }
                    CancelOutcome::Failed { message } => {
                        notifications
                            .push((ToolNotifyLevel::Error, format!("取消运行失败：{message}")));
                    }
                },
                Err(error) => {
                    notifications.push((ToolNotifyLevel::Error, format!("取消运行失败：{error}")));
                }
            }
            // Notifications are pushed after the locks above were released.
            for (level, text) in notifications {
                Self::push_notice(&shared.web, level, text);
            }
        });
    }

    // -- quality notice hook -----------------------------------------------

    fn on_quality_notice(&self, text: &str) {
        let action = {
            let mut inner = self.lock();
            inner.quality.on_notice(text)
        };
        if let Some(action) = action {
            let mut notifications = Vec::new();
            Self::apply_quality_actions(&self.shared, vec![action], &mut notifications);
            for (level, text) in notifications {
                Self::push_notice(&self.shared.web, level, text);
            }
        }
    }

    // -- VMAF per-model check ------------------

    /// Whether `generation` is still the active VMAF check generation.
    fn vmaf_check_current(shared: &Shared, generation: u64) -> bool {
        Self::lock_shared(shared).vmaf_check_generation == generation
    }

    /// Store `scan_error` / latest `vmaf_models` from an envelope in the host
    /// caches (`vmaf_model_names` prefers the envelope list; capability
    /// snapshots alone fall back to `/tools/capabilities`).
    fn apply_vmaf_cache(inner: &mut Inner, scan_error: Option<String>, vmaf_models: Vec<String>) {
        inner.vmaf_scan_error_known = true;
        inner.vmaf_scan_error = scan_error;
        inner.capabilities.apply_vmaf_models(vmaf_models.clone());
        inner.vmaf_models_override = Some(vmaf_models);
    }

    /// Apply a `/tools/vmaf-model-check` envelope: store the caches and mirror
    /// the check snapshot into the UI state. `check=None` (service restarted)
    /// is handled by the caller.
    fn apply_vmaf_envelope(
        shared: &Arc<Shared>,
        state: &Arc<VmafModelCheckState>,
        envelope: model::VmafModelCheckEnvelope,
    ) {
        let model::VmafModelCheckEnvelope {
            check,
            scan_error,
            vmaf_models,
        } = envelope;
        {
            let mut inner = Self::lock_shared(shared);
            Self::apply_vmaf_cache(&mut inner, scan_error, vmaf_models);
        }
        if let Some(check) = check {
            state.apply_snapshot(check);
        }
    }

    /// GET the current service envelope; maps transport/non-2xx failures to a
    /// Chinese message (callers handle 401/session separately).
    async fn fetch_vmaf_envelope(
        shared: &Arc<Shared>,
    ) -> Result<model::VmafModelCheckEnvelope, String> {
        let request = model::vmaf_model_check_request();
        match api::request(&shared.web, request.method, &request.path, None).await {
            Ok(response) if response.is_success() => {
                model::parse_vmaf_model_check_envelope(&response.text)
            }
            Ok(response) => Err(model::api_error_message(response.status, &response.text)),
            Err(error) => Err(format!("查询 VMAF 模型检查状态失败：{error}")),
        }
    }

    /// Poll `GET /tools/vmaf-model-check` every
    /// [`model::VMAF_CHECK_POLL_INTERVAL_MS`] until the snapshot is finished
    /// (or the generation/session becomes stale).
    async fn poll_vmaf_model_check(
        shared: Arc<Shared>,
        state: Arc<VmafModelCheckState>,
        generation: u64,
    ) {
        loop {
            if !shared.web.is_authenticated() {
                if Self::vmaf_check_current(&shared, generation) {
                    state.finish(Some(
                        "登录已过期，已停止跟踪 VMAF 模型检查（任务可能仍在运行）".to_owned(),
                    ));
                }
                break;
            }
            if !Self::vmaf_check_current(&shared, generation) {
                break;
            }
            let result = Self::fetch_vmaf_envelope(&shared).await;
            if !shared.web.is_authenticated() {
                if Self::vmaf_check_current(&shared, generation) {
                    state.finish(Some(
                        "登录已过期，已停止跟踪 VMAF 模型检查（任务可能仍在运行）".to_owned(),
                    ));
                }
                break;
            }
            if !Self::vmaf_check_current(&shared, generation) {
                break;
            }
            let done = match result {
                Ok(envelope) => {
                    let done = envelope.check.as_ref().is_some_and(|check| check.finished);
                    let missing = envelope.check.is_none();
                    Self::apply_vmaf_envelope(&shared, &state, envelope);
                    if missing {
                        state.finish(Some("VMAF 模型检查状态已丢失（服务可能已重启）".to_owned()));
                        true
                    } else {
                        done
                    }
                }
                Err(message) => {
                    state.finish(Some(message));
                    true
                }
            };
            if done {
                break;
            }
            sleep_ms(model::VMAF_CHECK_POLL_INTERVAL_MS as i32).await;
        }
    }

    // -- quality page persistence -----------------------------------------

    /// Shared quality run submission; `page_config` is sent as the route-level sibling
    /// field so the server writes the current page config before starting the run.
    fn submit_quality_run_request(
        &self,
        job: QualityJob,
        commands: Vec<QualityCommand>,
        note: String,
        preserve_existing: bool,
        page_config: Option<QualityPageConfig>,
    ) -> Result<(), String> {
        if !self.shared.web.is_authenticated() {
            return Err("请先登录后再运行工具".to_owned());
        }
        {
            let inner = self.lock();
            if inner.quality_run_active || self.shared.quality_state.snapshot().running {
                return Err("已有质量评测正在运行".to_owned());
            }
        }
        if commands.is_empty() {
            return Err("没有可执行的质量评测命令".to_owned());
        }
        self.start_server_tool(ServerToolRequest::Quality {
            job: Box::new(job),
            commands,
            note,
            preserve_existing,
            page_config: page_config.map(Box::new),
        });
        Ok(())
    }

    /// Map a page GET failure to the Chinese message shown in the quality page.
    fn quality_page_fetch_error_message(error: &QualityPageFetchError) -> String {
        match error {
            QualityPageFetchError::Unauthenticated => "登录已过期，请重新登录".to_owned(),
            QualityPageFetchError::Http { status, text } => model::quality_page_http_error(
                model::QUALITY_PAGE_LOAD_FAILED_MESSAGE,
                *status,
                text,
            ),
            QualityPageFetchError::Transport(error) | QualityPageFetchError::Parse(error) => {
                model::quality_page_transport_error(model::QUALITY_PAGE_LOAD_FAILED_MESSAGE, error)
            }
        }
    }

    /// Mirror the config saver's in-flight/pending flags into the shared page state.
    fn update_quality_page_saving(shared: &Shared) {
        let (saving, pending) = {
            let inner = Self::lock_shared(shared);
            (
                inner.quality_page.in_flight().is_some(),
                inner.quality_page.pending().is_some(),
            )
        };
        shared.quality_page_state.set_saving(saving, pending);
    }

    /// Whether the loaded page view is blocked (writes paused).
    fn quality_page_load_blocked(shared: &Shared) -> bool {
        match shared.quality_page_state.snapshot().load {
            Some(QualityPageHostLoad::Ready(view)) => view.blocked.is_some(),
            _ => false,
        }
    }

    /// `GET /api/v1/quality/page` mapped to a parsed view or a categorized error.
    async fn fetch_quality_page(
        shared: &Arc<Shared>,
    ) -> Result<model::QualityPageView, QualityPageFetchError> {
        if !shared.web.is_authenticated() {
            return Err(QualityPageFetchError::Unauthenticated);
        }
        let request = model::quality_page_get_request();
        let result = api::request(&shared.web, request.method, &request.path, None).await;
        if !shared.web.is_authenticated() {
            return Err(QualityPageFetchError::Unauthenticated);
        }
        match result {
            Ok(response) if response.is_success() => {
                model::parse_quality_page_view(&response.text).map_err(QualityPageFetchError::Parse)
            }
            Ok(response) => Err(QualityPageFetchError::Http {
                status: response.status,
                text: response.text,
            }),
            Err(error) => Err(QualityPageFetchError::Transport(error)),
        }
    }

    /// Ensure the quality page GET is requested once (including a backoff retry after a
    /// failed first load). Never falls back to a local/no-persistence path.
    fn ensure_quality_page_loaded(shared: &Arc<Shared>) {
        if !shared.web.is_authenticated() {
            return;
        }
        let now = js_sys::Date::now();
        let epoch = shared.quality_page_state.snapshot().epoch;
        let attempt = {
            let mut inner = Self::lock_shared(shared);
            let load = shared.quality_page_state.snapshot().load;
            if matches!(load, Some(QualityPageHostLoad::Ready(_)))
                || inner.quality_page_load_in_flight
            {
                return;
            }
            if load.is_none() {
                shared.quality_page_state.begin_load();
            }
            if let Some(retry_at) = inner.quality_page_load_retry_at
                && now < retry_at
            {
                return;
            }
            inner.quality_page_load_retry_at = None;
            inner.quality_page_load_in_flight = true;
            inner.quality_page_load_attempt = inner.quality_page_load_attempt.wrapping_add(1);
            inner.quality_page_load_attempt
        };
        let shared = Arc::clone(shared);
        spawn_local(async move {
            Self::load_quality_page(shared, QualityPageLoadPurpose::Initial, attempt, epoch).await;
        });
    }

    /// Re-GET the page so the server is authoritative after an action/save rejection.
    fn spawn_quality_page_reload(shared: &Arc<Shared>) {
        if !shared.web.is_authenticated() {
            return;
        }
        let epoch = shared.quality_page_state.snapshot().epoch;
        let attempt = {
            let mut inner = Self::lock_shared(shared);
            if inner.quality_page_load_in_flight {
                return;
            }
            inner.quality_page_load_in_flight = true;
            inner.quality_page_load_retry_at = None;
            inner.quality_page_load_attempt = inner.quality_page_load_attempt.wrapping_add(1);
            inner.quality_page_load_attempt
        };
        let shared = Arc::clone(shared);
        spawn_local(async move {
            Self::load_quality_page(shared, QualityPageLoadPurpose::Reload, attempt, epoch).await;
        });
    }

    /// Re-GET the page once pending remove barriers are finished (a failed remove while
    /// another barrier is still settling must not apply the server view mid-barrier).
    fn spawn_quality_page_reload_when_idle(shared: &Arc<Shared>) {
        let shared = Arc::clone(shared);
        spawn_local(async move {
            loop {
                if !shared.web.is_authenticated() {
                    return;
                }
                let removing = {
                    let inner = Self::lock_shared(&shared);
                    inner.quality_page.removing()
                };
                if !removing {
                    break;
                }
                sleep_ms(model::REMOVE_SAVE_SETTLE_POLL_INTERVAL_MS as i32).await;
            }
            Self::spawn_quality_page_reload(&shared);
        });
    }

    /// Execute one page GET and apply its result (or explicit error).
    async fn load_quality_page(
        shared: Arc<Shared>,
        purpose: QualityPageLoadPurpose,
        attempt: u64,
        epoch: u64,
    ) {
        let result = Self::fetch_quality_page(&shared).await;
        let current = {
            let inner = Self::lock_shared(&shared);
            shared.quality_page_state.snapshot().epoch == epoch
                && inner.quality_page_load_attempt == attempt
        };
        if !current {
            return;
        }
        match result {
            Ok(view) => Self::apply_loaded_quality_view(&shared, &view),
            Err(QualityPageFetchError::Unauthenticated) => {
                let mut inner = Self::lock_shared(&shared);
                inner.quality_page_load_in_flight = false;
            }
            Err(error) => {
                let message = Self::quality_page_fetch_error_message(&error);
                let mut inner = Self::lock_shared(&shared);
                inner.quality_page_load_in_flight = false;
                if purpose == QualityPageLoadPurpose::Initial {
                    inner.quality_page_load_retry_at = Some(
                        js_sys::Date::now() + model::QUALITY_PAGE_LOAD_RETRY_INTERVAL_MS as f64,
                    );
                }
                drop(inner);
                match purpose {
                    QualityPageLoadPurpose::Initial => {
                        shared.quality_page_state.apply_load_error(message);
                    }
                    QualityPageLoadPurpose::Reload => {
                        shared.quality_page_state.set_error(message);
                    }
                }
            }
        }
    }

    /// Apply a successfully loaded page view: restore the shared run snapshot, attach/poll
    /// an active run, sync the config saver baseline and publish the UI view.
    fn apply_loaded_quality_view(shared: &Arc<Shared>, view: &model::QualityPageView) {
        let applied = model::apply_quality_page_view(view);
        let host_view = QualityPageHostView {
            document: view.document.clone(),
            active_run_id: view.active_run_id.clone(),
            evaluation_run_id: view.evaluation_run_id.clone(),
            blocked: view.blocked.as_ref().map(|blocked| QualityPageBlockedView {
                reason: blocked.reason.clone(),
                message: blocked.message.clone(),
            }),
            snapshot: applied.snapshot.clone(),
        };
        let mut attach: Option<(String, u64)> = None;
        {
            let mut inner = Self::lock_shared(shared);
            inner.quality_page_load_in_flight = false;
            inner.quality_page_load_retry_at = None;
            if inner.quality_run_active
                || shared.quality_state.snapshot().running
                || inner.quality_page.removing()
            {
                // 本地已跟踪活动运行：迟到的页面视图不覆盖运行/配置状态。
                return;
            }
            match (&applied.snapshot, applied.active_run_id.as_deref()) {
                (Some(snapshot), Some(run_id)) => {
                    let _ = shared.quality_state.restore_snapshot(snapshot.clone());
                    inner.quality = QualityTracker::attach(snapshot);
                    inner.quality_run_id = Some(run_id.to_owned());
                    inner.quality_cancel_sent = false;
                    inner.quality_run_active = true;
                    inner.quality_generation = inner.quality_generation.wrapping_add(1);
                    attach = Some((run_id.to_owned(), inner.quality_generation));
                }
                _ => {
                    let _ = shared
                        .quality_state
                        .restore_snapshot(applied.snapshot.clone().unwrap_or_default());
                    inner.quality = QualityTracker::default();
                    inner.quality_run_id = None;
                    inner.quality_cancel_sent = false;
                    inner.quality_run_active = false;
                }
            }
            let saved_config = applied
                .config
                .as_ref()
                .map(QualityPageConfig::to_json_value);
            inner.quality_page.sync_loaded(saved_config);
            // 重新加载以服务端配置为准：丢弃重载前未提交的本地配置积压，避免旧编辑
            // 在页面回到服务端配置后被延迟写回；在途 PUT 仍按其响应收敛。
            inner.quality_page.discard_pending();
            let saving = inner.quality_page.in_flight().is_some();
            let pending = inner.quality_page.pending().is_some();
            drop(inner);
            shared.quality_page_state.apply_load(host_view);
            if let Some(blocked) = &view.blocked {
                shared.quality_page_state.set_error(blocked.message.clone());
            }
            shared.quality_page_state.set_saving(saving, pending);
        }
        if let Some((run_id, generation)) = attach {
            Self::spawn_poll(Arc::clone(shared), ToolKind::Quality, run_id, generation);
        }
        Self::flush_quality_page_pending_save(shared);
    }

    /// Save the current page config through the single-flight saver (frozen while a run is
    /// active; pending configs are retried after a cooldown or after the terminal read-back).
    fn save_quality_page_config(shared: &Arc<Shared>, config: QualityPageConfig) {
        if !shared.web.is_authenticated() || Self::quality_page_load_blocked(shared) {
            return;
        }
        let value = config.to_json_value();
        let to_send = {
            let mut inner = Self::lock_shared(shared);
            if inner.quality_run_active || shared.quality_state.snapshot().running {
                inner.quality_page.defer(value);
                None
            } else {
                inner.quality_page.request(value)
            }
        };
        Self::update_quality_page_saving(shared);
        if let Some(config) = to_send {
            let shared = Arc::clone(shared);
            spawn_local(async move {
                Self::put_quality_config(shared, config).await;
            });
        }
    }

    /// Send one `PUT /quality/page/config` and apply its outcome to the saver/host state.
    async fn put_quality_config(shared: Arc<Shared>, config: Value) {
        let request = model::quality_page_config_request_value(&config);
        let result = api::request(
            &shared.web,
            request.method,
            &request.path,
            request.body.as_deref(),
        )
        .await;
        if !shared.web.is_authenticated() {
            let mut inner = Self::lock_shared(&shared);
            let _ = inner
                .quality_page
                .on_failure(model::QualityConfigSaveKind::Fatal);
            drop(inner);
            Self::update_quality_page_saving(&shared);
            return;
        }
        let outcome = match result {
            Ok(response) if response.is_success() => Ok(()),
            Ok(response) => Err((
                model::quality_config_save_kind(response.status, &response.text),
                if response.status == 409 {
                    model::api_error_message(response.status, &response.text)
                } else {
                    model::quality_page_http_error(
                        model::QUALITY_PAGE_SAVE_FAILED_MESSAGE,
                        response.status,
                        &response.text,
                    )
                },
            )),
            Err(error) => Err((
                model::QualityConfigSaveKind::Retry,
                model::quality_page_transport_error(
                    model::QUALITY_PAGE_SAVE_FAILED_MESSAGE,
                    &error,
                ),
            )),
        };
        let next;
        let mut retry = false;
        let mut reload = false;
        let mut error = None;
        {
            let mut inner = Self::lock_shared(&shared);
            // 移除屏障期间：在途 PUT 的完成只更新基线/合并待保存，不链式重发、不重试、
            // 不触发 reload（由 remove 任务在 PUT 收敛后串行发送请求并收敛配置）。
            let removing = inner.quality_page.removing();
            match outcome {
                Ok(()) => {
                    next = inner.quality_page.on_success();
                }
                Err((kind, message)) => {
                    next = inner.quality_page.on_failure(kind);
                    error = Some(message);
                    retry = !removing && kind == model::QualityConfigSaveKind::Retry;
                    reload = !removing
                        && matches!(
                            kind,
                            model::QualityConfigSaveKind::Blocked
                                | model::QualityConfigSaveKind::RunActive
                        );
                }
            }
        }
        Self::update_quality_page_saving(&shared);
        if let Some(message) = error {
            shared.quality_page_state.set_error(message);
        } else {
            shared.quality_page_state.clear_error();
        }
        if reload {
            Self::spawn_quality_page_reload(&shared);
        }
        if let Some(config) = next {
            let shared = Arc::clone(&shared);
            spawn_local(async move {
                Self::put_quality_config(shared, config).await;
            });
        }
        if retry {
            let shared_retry = Arc::clone(&shared);
            spawn_local(async move {
                sleep_ms(model::QUALITY_PAGE_SAVE_RETRY_INTERVAL_MS as i32).await;
                Self::flush_quality_page_pending_save(&shared_retry);
            });
        }
    }

    /// Send the pending config when idle and no run is active (retry/terminal backlog).
    fn flush_quality_page_pending_save(shared: &Arc<Shared>) {
        if !shared.web.is_authenticated() || Self::quality_page_load_blocked(shared) {
            return;
        }
        let next = {
            let mut inner = Self::lock_shared(shared);
            if inner.quality_run_active || shared.quality_state.snapshot().running {
                None
            } else {
                inner.quality_page.retry()
            }
        };
        Self::update_quality_page_saving(shared);
        if let Some(config) = next {
            let shared = Arc::clone(shared);
            spawn_local(async move {
                Self::put_quality_config(shared, config).await;
            });
        }
    }

    /// Terminal read-back: GET the page after the run became terminal, restore the snapshot
    /// (with frames) when it still belongs to this run, and drop stale/discarded results.
    fn spawn_quality_terminal_readback(shared: Arc<Shared>, run_id: String, generation: u64) {
        spawn_local(async move {
            let epoch = shared.quality_page_state.snapshot().epoch;
            let allowed = {
                let inner = Self::lock_shared(&shared);
                model::quality_readback_allowed(
                    shared.web.is_authenticated(),
                    generation,
                    inner.quality_generation,
                ) && inner.is_current(ToolKind::Quality, generation)
            };
            if !allowed {
                return;
            }
            let result = Self::fetch_quality_page(&shared).await;
            let current = {
                let inner = Self::lock_shared(&shared);
                let inner_ok = model::quality_readback_allowed(
                    shared.web.is_authenticated(),
                    generation,
                    inner.quality_generation,
                ) && inner.is_current(ToolKind::Quality, generation)
                    && !inner.quality_run_active;
                inner_ok && shared.quality_page_state.snapshot().epoch == epoch
            };
            if !current {
                return;
            }
            match result {
                Ok(view) => Self::apply_quality_terminal_readback(&shared, &view, &run_id),
                Err(QualityPageFetchError::Unauthenticated) => {}
                Err(error) => {
                    // 失败保留 SSE/轮询摘要（不清空已有结果），仅显示错误。
                    shared
                        .quality_page_state
                        .set_error(Self::quality_page_fetch_error_message(&error));
                }
            }
        });
    }

    /// Apply the terminal page read-back decision (Apply/Blocked/Empty/Stale).
    fn apply_quality_terminal_readback(
        shared: &Arc<Shared>,
        view: &model::QualityPageView,
        run_id: &str,
    ) {
        match model::decide_terminal_readback(view, run_id) {
            model::QualityTerminalReadback::Apply(snapshot) => {
                {
                    let inner = Self::lock_shared(shared);
                    if inner.quality_run_active {
                        return;
                    }
                }
                if shared.quality_state.restore_snapshot(*snapshot) {
                    shared.quality_page_state.clear_error();
                    shared
                        .quality_page_state
                        .update_run_ids(None, Some(run_id.to_owned()));
                }
                Self::flush_quality_page_pending_save(shared);
            }
            model::QualityTerminalReadback::Blocked(blocked) => {
                let host_view = QualityPageHostView {
                    document: None,
                    active_run_id: None,
                    evaluation_run_id: view.evaluation_run_id.clone(),
                    blocked: Some(QualityPageBlockedView {
                        reason: blocked.reason.clone(),
                        message: blocked.message.clone(),
                    }),
                    snapshot: None,
                };
                shared.quality_page_state.apply_load(host_view);
                shared.quality_page_state.set_error(blocked.message);
            }
            model::QualityTerminalReadback::Empty => {
                shared.quality_page_state.set_error(format!(
                    "{}：页面中没有本轮评测结果",
                    model::QUALITY_PAGE_LOAD_FAILED_MESSAGE
                ));
            }
            model::QualityTerminalReadback::Stale { .. } => {}
        }
    }

    /// `POST /quality/page/clear` (local UI semantics already applied); failure shows the
    /// error and re-reads the page so the server stays authoritative.
    fn spawn_quality_page_clear(shared: &Arc<Shared>, path: Option<String>) {
        if !shared.web.is_authenticated() {
            return;
        }
        let shared = Arc::clone(shared);
        spawn_local(async move {
            let request = model::quality_page_clear_request(path.as_deref());
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                return;
            }
            match result {
                Ok(response) if response.is_success() => {
                    shared.quality_page_state.clear_error();
                }
                Ok(response) => {
                    let message = if response.status == 409 {
                        model::api_error_message(response.status, &response.text)
                    } else {
                        model::quality_page_http_error(
                            QUALITY_PAGE_CLEAR_FAILED_MESSAGE,
                            response.status,
                            &response.text,
                        )
                    };
                    shared.quality_page_state.set_error(message);
                    Self::spawn_quality_page_reload(&shared);
                }
                Err(error) => {
                    shared
                        .quality_page_state
                        .set_error(model::quality_page_transport_error(
                            QUALITY_PAGE_CLEAR_FAILED_MESSAGE,
                            &error,
                        ));
                }
            }
        });
    }

    /// `POST /quality/page/remove` (local UI semantics already applied).
    ///
    /// The remove route mutates `config.candidates` server-side, so the config-save flow is
    /// serialized around it:
    /// 1. a remove barrier freezes config PUTs (new saves only replace the latest pending
    ///    post-removal config; the current in-flight PUT settles with its baseline update
    ///    but never chains another PUT);
    /// 2. the remove request is only sent after any in-flight PUT has completed, so an old
    ///    PUT body containing the removed candidates can never be written after the remove;
    /// 3. on success the saved baseline is aligned with the server-side removal and any
    ///    remaining post-removal UI config (edits/re-added candidates) is PUT afterwards;
    /// 4. on failure the barrier/pending body is dropped and the page is re-read so the
    ///    server stays authoritative.
    fn spawn_quality_page_remove(
        shared: &Arc<Shared>,
        paths: Vec<String>,
        all: bool,
        config: QualityPageConfig,
    ) {
        if !shared.web.is_authenticated() {
            return;
        }
        {
            let mut inner = Self::lock_shared(shared);
            inner.quality_page.begin_removal(config.to_json_value());
            // 使移除前已发出的页面 GET（reload）迟到响应失效，避免旧视图回滚本地移除。
            inner.quality_page_load_attempt = inner.quality_page_load_attempt.wrapping_add(1);
            inner.quality_page_load_in_flight = false;
        }
        Self::update_quality_page_saving(shared);
        let shared = Arc::clone(shared);
        spawn_local(async move {
            // 1) 等待在途配置 PUT 收敛（屏障期间不会启动新 PUT）。
            loop {
                if !shared.web.is_authenticated() {
                    let mut inner = Self::lock_shared(&shared);
                    inner.quality_page.finish_removal_failure();
                    drop(inner);
                    Self::update_quality_page_saving(&shared);
                    return;
                }
                let busy = {
                    let inner = Self::lock_shared(&shared);
                    inner.quality_page.in_flight().is_some()
                };
                if !busy {
                    break;
                }
                sleep_ms(model::REMOVE_SAVE_SETTLE_POLL_INTERVAL_MS as i32).await;
            }
            if !shared.web.is_authenticated() {
                let mut inner = Self::lock_shared(&shared);
                inner.quality_page.finish_removal_failure();
                drop(inner);
                Self::update_quality_page_saving(&shared);
                return;
            }
            // 2) 发送 remove（此时无在途 PUT）。
            let request = model::quality_page_remove_request(&paths, all);
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                let mut inner = Self::lock_shared(&shared);
                inner.quality_page.finish_removal_failure();
                drop(inner);
                Self::update_quality_page_saving(&shared);
                return;
            }
            match result {
                Ok(response) if response.is_success() => {
                    // 3) 对齐服务端移除后的保存基线；若最新 UI 配置不同（其他编辑/加回
                    //    候选）则立即 PUT，使服务端最终与 UI 一致。
                    let next = {
                        let mut inner = Self::lock_shared(&shared);
                        inner.quality_page.finish_removal_success(&paths, all)
                    };
                    Self::update_quality_page_saving(&shared);
                    shared.quality_page_state.clear_error();
                    if let Some(config) = next {
                        let shared = Arc::clone(&shared);
                        spawn_local(async move {
                            Self::put_quality_config(shared, config).await;
                        });
                    }
                }
                Ok(response) => {
                    let message = if response.status == 409 {
                        model::api_error_message(response.status, &response.text)
                    } else {
                        model::quality_page_http_error(
                            QUALITY_PAGE_REMOVE_FAILED_MESSAGE,
                            response.status,
                            &response.text,
                        )
                    };
                    let mut inner = Self::lock_shared(&shared);
                    inner.quality_page.finish_removal_failure();
                    drop(inner);
                    Self::update_quality_page_saving(&shared);
                    shared.quality_page_state.set_error(message);
                    Self::spawn_quality_page_reload_when_idle(&shared);
                }
                Err(error) => {
                    let mut inner = Self::lock_shared(&shared);
                    inner.quality_page.finish_removal_failure();
                    drop(inner);
                    Self::update_quality_page_saving(&shared);
                    shared
                        .quality_page_state
                        .set_error(model::quality_page_transport_error(
                            QUALITY_PAGE_REMOVE_FAILED_MESSAGE,
                            &error,
                        ));
                }
            }
        });
    }
}

/// Map a `notice` SSE payload (`{"level":..,"text":..}`) to quality results.
///
/// The service publishes `质量评测完成（<metric>，候选 <path>）：<summary>` as a
/// `notice`; the frozen `/tools/runs/{id}` DTO has no metric result fields.
pub fn handle_sse_notice(data: &str) {
    let Some(shared) = ACTIVE.get() else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let Some(text) = value.get("text").and_then(Value::as_str) else {
        return;
    };
    let host = HttpToolsHost {
        shared: Arc::clone(shared),
    };
    host.on_quality_notice(text);
}

/// Session end (logout/401): drop caches, stop polling, and stop tracking runs.
pub fn on_session_end() {
    let Some(shared) = ACTIVE.get() else {
        return;
    };
    let mut inner = HttpToolsHost::lock_shared(shared);
    inner.capabilities_retry_at = None;
    inner.capabilities.invalidate();
    inner.probes.invalidate_all();
    if let Some(state) = inner.stream_probe.take() {
        state.cancel();
    }
    if !inner.extract.is_terminal() && shared.extract_state.snapshot().running {
        shared
            .extract_state
            .fail("登录已过期，已停止跟踪抽流运行（任务可能仍在运行）");
        inner.extract = model::ExtractTracker::default();
    }
    model::abort_bitrate_tracking(&mut inner.bitrate, &shared.bitrate_state);
    // 质量页/运行本地状态清理：跟踪、快照、待保存配置与页面加载/错误状态全部丢弃；
    // 服务端页面文件与活动任务保留，新会话重新 GET / 按 active_run_id 附着。
    inner.quality = QualityTracker::default();
    inner.quality_run_active = false;
    inner.quality_page.on_session_end();
    inner.quality_page_load_in_flight = false;
    inner.quality_page_load_retry_at = None;
    inner.quality_page_load_attempt = inner.quality_page_load_attempt.wrapping_add(1);
    shared.quality_state.reset();
    shared.quality_page_state.reset_session();
    inner.extract_generation = inner.extract_generation.wrapping_add(1);
    inner.bitrate_generation = inner.bitrate_generation.wrapping_add(1);
    inner.quality_generation = inner.quality_generation.wrapping_add(1);
    inner.extract_run_id = None;
    inner.bitrate_run_id = None;
    inner.quality_run_id = None;
    inner.quality_cancel_sent = false;
    // VMAF per-model check: stop polling, finish local tracking, drop cached scan error.
    inner.vmaf_check_generation = inner.vmaf_check_generation.wrapping_add(1);
    inner.vmaf_scan_error = None;
    inner.vmaf_scan_error_known = false;
    inner.vmaf_models_override = None;
    if let Some(state) = inner.vmaf_check.take()
        && !state.snapshot().finished
    {
        state.finish(Some(
            "登录已过期，已停止跟踪 VMAF 模型检查（任务可能仍在运行）".to_owned(),
        ));
    }
}

/// `window.__ffmpegfreeuiE2E.state().tools` payload (e2e builds only).
#[cfg(feature = "e2e")]
#[must_use]
pub fn state_for_e2e() -> Value {
    let Some(shared) = ACTIVE.get() else {
        return Value::Null;
    };
    let host = HttpToolsHost {
        shared: Arc::clone(shared),
    };
    let inner = host.lock();
    let extract = shared.extract_state.snapshot();
    let bitrate = shared.bitrate_state.snapshot();
    let quality = shared.quality_state.snapshot();
    let cell_state = |state: QualityCellState| match state {
        QualityCellState::Waiting => "waiting",
        QualityCellState::Running => "running",
        QualityCellState::Done => "done",
        QualityCellState::Failed => "failed",
        QualityCellState::Cancelled => "cancelled",
    };
    let quality_cells: Vec<Value> = quality
        .files
        .iter()
        .flat_map(|file| {
            file.cells
                .iter()
                .enumerate()
                .filter(|(index, _)| {
                    quality
                        .metrics
                        .iter()
                        .any(|metric| quality_metric_index(*metric) == *index)
                })
                .map(move |(index, cell)| {
                    json!({
                        "path": file.path,
                        "metric": quality_metric_id(index),
                        "state": cell_state(cell.state),
                        "summary": cell.summary,
                        "error": cell.error,
                        // Read-only frame assertions for the persistence e2e (terminal
                        // read-back/refresh curves): count + first/last frame number.
                        "frames": cell.frames.len(),
                        "first_frame": cell.first_frame,
                        "frames_first": cell.frames.first().map(|(frame, _)| *frame),
                        "frames_last": cell.frames.last().map(|(frame, _)| *frame),
                        "processed_frames": cell.processed_frames,
                        "sampled": cell.sampled,
                    })
                })
        })
        .collect();
    let bitrate_files: Vec<Value> = bitrate
        .files
        .iter()
        .map(|file| {
            let analysis = file.analysis.as_ref();
            json!({
                "path": file.path,
                "status": format!("{:?}", file.status),
                "error": file.error,
                "selected": file.selected,
                "available": file.available,
                "duration": file.duration,
                "has_analysis": analysis.is_some(),
                "avg_kbps": analysis.map(|analysis| analysis.avg_kbps),
                "min_kbps": analysis.map(|analysis| analysis.min_kbps),
                "max_kbps": analysis.map(|analysis| analysis.max_kbps),
                "point_count": analysis.map_or(0, |analysis| analysis.points.len()),
                "summary": analysis.map(|analysis| {
                    format!(
                        "平均 {:.2} kbit/s（{} 个采样点）",
                        analysis.avg_kbps,
                        analysis.points.len()
                    )
                }),
            })
        })
        .collect();
    let probes: Vec<Value> = inner
        .probes
        .keys()
        .into_iter()
        .map(|(feature, path)| json!({"feature": feature, "path": path}))
        .collect();
    let page_snapshot = shared.quality_page_state.snapshot();
    let quality_page = match page_snapshot.load.as_ref() {
        None => json!({"state": "none"}),
        Some(QualityPageHostLoad::Loading) => json!({"state": "loading"}),
        Some(QualityPageHostLoad::Ready(view)) => json!({
            "state": "ready",
            "document": view.document.is_some(),
            "active_run_id": view.active_run_id,
            "evaluation_run_id": view.evaluation_run_id,
            "blocked": view.blocked.as_ref().map(|blocked| json!({
                "reason": blocked.reason,
                "message": blocked.message,
            })),
            "snapshot": view.snapshot.is_some(),
        }),
        Some(QualityPageHostLoad::Failed(message)) => {
            json!({"state": "failed", "error": message})
        }
    };
    let quality_page = json!({
        "load": quality_page,
        "error": page_snapshot.error,
        "saving": page_snapshot.saving,
        "save_pending": page_snapshot.save_pending,
        "epoch": page_snapshot.epoch,
        // Last server-aligned config (baseline after load/save) for refresh assertions.
        "config": inner.quality_page.last_saved().cloned(),
    });
    json!({
        "capabilities": {
            "loaded": inner.capabilities.is_loaded(),
            "error": inner.capabilities.error(),
            "disabled_reason": inner.capabilities.disabled_reason(),
            "vmaf_models": inner
                .vmaf_models_override
                .clone()
                .unwrap_or_else(|| inner.capabilities.vmaf_model_names()),
            "vmaf_hdr": inner.capabilities.vmaf_hdr(),
            "vmaf_cuda": inner.capabilities.vmaf_cuda(),
        },
        "probes": {
            "cached": inner.probes.len(),
            "pending": inner.probes.pending_count(),
            "keys": probes,
        },
        "extract": {
            "run_id": inner.extract_run_id,
            "running": extract.running,
            "finished": extract.finished,
            "cancelled": extract.cancelled,
            "percent": extract.percent,
            "completed": extract.completed,
            "total": extract.total,
            "current": extract.current,
            "error": extract.error,
        },
        "bitrate": {
            "run_id": inner.bitrate_run_id,
            "running": bitrate.running,
            "finished": bitrate.finished,
            "cancelled": bitrate.cancelled,
            "files": bitrate_files,
        },
        "quality": {
            "run_id": inner.quality_run_id,
            "running": quality.running,
            "finished": quality.finished,
            "cancelled": quality.cancelled,
            "error": quality.error,
            "cells": quality_cells,
        },
        "quality_page": quality_page,
        "stream_probe": inner.stream_probe.as_ref().map(|state| {
            let snapshot = state.snapshot();
            let (kind, streams) = match snapshot {
                ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot::Ready(data) => {
                    ("ready", data.stream_count())
                }
                ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot::Loading => ("loading", 0),
                ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot::EmptyOutput => ("empty", 0),
                ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot::Error(_) => ("error", 0),
                ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot::Cancelled => ("cancelled", 0),
                ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot::Idle => ("idle", 0),
            };
            json!({"kind": kind, "streams": streams})
        }),
        "vmaf_check": {
            "supported": true,
            "check": inner.vmaf_check.as_ref().map(|state| {
                let snapshot = state.snapshot();
                json!({
                    "running": snapshot.running,
                    "finished": snapshot.finished,
                    "cancelled": snapshot.cancelled,
                    "total": snapshot.total,
                    "checked": snapshot.checked,
                    "current_model": snapshot.current_model,
                    "other_models": snapshot.other_models,
                    "cuda_available": snapshot.cuda_available,
                    "error": snapshot.error,
                })
            }),
            "scan_error": if inner.vmaf_scan_error_known {
                inner.vmaf_scan_error.clone()
            } else {
                inner.capabilities.error().map(str::to_owned)
            },
        },
    })
}

/// Metric index helper for e2e cells (mirrors `quality::metric_index`).
#[cfg(feature = "e2e")]
fn quality_metric_index(metric: QualityMetric) -> usize {
    match metric {
        QualityMetric::Psnr => 0,
        QualityMetric::Ssim => 1,
        QualityMetric::Vmaf => 2,
        QualityMetric::Xpsnr => 3,
    }
}

#[cfg(feature = "e2e")]
fn quality_metric_id(index: usize) -> &'static str {
    match index {
        0 => "psnr",
        1 => "ssim",
        2 => "vmaf",
        _ => "xpsnr",
    }
}

/// Browser sleep helper (`setTimeout` promise; no blocking, no timers crate).
async fn sleep_ms(ms: i32) {
    let Some(window) = crate::js::window() else {
        return;
    };
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

impl ToolsHost for HttpToolsHost {
    fn apply_feature_paths(&self, table: FeatureProgramsTable) {
        {
            let mut inner = self.lock();
            let quality_changed = inner.feature_paths.as_ref().is_some_and(|old| {
                old.get(FfmpegFeature::Quality).ffmpeg != table.get(FfmpegFeature::Quality).ffmpeg
            });
            inner.feature_paths = Some(table);
            inner.capabilities_retry_at = None;
            inner.capabilities.invalidate();
            inner.probes.invalidate_all();
            if quality_changed {
                // The service cancels an active VMAF model check when the Quality
                // ffmpeg path changes; stop tracking the stale local check too.
                inner.vmaf_check_generation = inner.vmaf_check_generation.wrapping_add(1);
                inner.vmaf_scan_error = None;
                inner.vmaf_scan_error_known = false;
                inner.vmaf_models_override = None;
                if let Some(state) = inner.vmaf_check.take()
                    && !state.snapshot().finished
                {
                    state.finish(Some(
                        "FFmpeg 配置已变化，已停止跟踪 VMAF 模型检查".to_owned(),
                    ));
                }
            }
        }
        self.refresh_capabilities();
    }

    fn ffmpeg_display(&self, feature: FfmpegFeature) -> String {
        self.feature_programs(feature).0
    }

    fn ffprobe_display(&self, feature: FfmpegFeature) -> String {
        self.feature_programs(feature).1
    }

    fn capabilities(&self) -> Option<FfmpegCapabilities> {
        let snapshot = self.capabilities_snapshot()?;
        Some(to_platform_capabilities(&snapshot))
    }

    fn vmaf_filter_help(&self) -> Option<String> {
        // The server exposes scanned model names through `/tools/capabilities`;
        // raw `ffmpeg -h filter=libvmaf` output is not part of the API.
        None
    }

    fn vmaf_model_names(&self) -> Vec<String> {
        self.ensure_capabilities();
        let inner = self.lock();
        inner
            .vmaf_models_override
            .clone()
            .unwrap_or_else(|| inner.capabilities.vmaf_model_names())
    }

    fn vmaf_hdr_available(&self) -> bool {
        self.ensure_capabilities();
        self.lock().capabilities.vmaf_hdr()
    }

    fn vmaf_cuda_available(&self) -> bool {
        self.ensure_capabilities();
        self.lock().capabilities.vmaf_cuda()
    }

    fn probe_media(&self, feature: FfmpegFeature, path: &Path) -> Result<MediaInfo, String> {
        let lookup = self.lock().probes.lookup(feature, path);
        match lookup {
            ProbeLookup::Pending => Err(PROBE_PENDING_MESSAGE.to_owned()),
            ProbeLookup::Cached(Ok(media)) => Ok(*media),
            ProbeLookup::Cached(Err(error)) => Err(error),
            ProbeLookup::Start => {
                self.spawn_probe(feature, path.to_path_buf());
                Err(PROBE_PENDING_MESSAGE.to_owned())
            }
        }
    }

    fn start_stream_probe(
        &self,
        feature: FfmpegFeature,
        path: PathBuf,
    ) -> Option<Arc<StreamProbeState>> {
        let state = StreamProbeState::new();
        state.begin();
        {
            let mut inner = self.lock();
            if let Some(previous) = inner.stream_probe.replace(Arc::clone(&state)) {
                previous.cancel();
            }
        }
        let shared = Arc::clone(&self.shared);
        let probe_state = Arc::clone(&state);
        spawn_local(async move {
            if !shared.web.is_authenticated() {
                probe_state.error("读取媒体流失败：尚未登录");
                return;
            }
            let request = model::probe_request(feature, &path);
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                probe_state.error("读取媒体流失败：登录已过期");
                return;
            }
            match result {
                Ok(response) if response.is_success() => {
                    match model::parse_probe_response(&response.text) {
                        Ok(media) => {
                            let data = model::stream_selector_data(&media);
                            if data.is_empty() {
                                probe_state.empty_output();
                            } else {
                                probe_state.ready(data);
                            }
                        }
                        Err(message) => probe_state.error(format!("读取媒体流失败：{message}")),
                    }
                }
                Ok(response) => probe_state.error(format!(
                    "读取媒体流失败：{}",
                    model::api_error_message(response.status, &response.text)
                )),
                Err(error) => probe_state.error(format!("读取媒体流失败：{error}")),
            }
        });
        Some(state)
    }

    fn cancel_stream_probe(&self) {
        if let Some(state) = self.lock().stream_probe.take() {
            state.cancel();
        }
    }

    fn submit_queue(&self, request: ToolRunRequest) {
        let Some(server) = request.server else {
            // Current Web pages use `submit_server_tool`; a legacy plain
            // `ToolRunRequest` only carries local commands which cannot be
            // executed in the browser (and must not be silently dropped).
            self.notice(
                ToolNotifyLevel::Error,
                "工具参数不完整，无法提交（请使用工具页按钮）".to_owned(),
            );
            return;
        };
        self.start_server_tool(server);
    }

    fn notify(&self, level: ToolNotifyLevel, text: String) {
        self.notice(level, text);
    }

    fn extract_run_state(&self) -> Option<Arc<ExtractRunState>> {
        Some(Arc::clone(&self.shared.extract_state))
    }

    fn start_extract(
        &self,
        source: PathBuf,
        commands: Vec<ToolCommand>,
        _duration: f64,
    ) -> Result<(), String> {
        if !self.shared.web.is_authenticated() {
            return Err("请先登录后再运行工具".to_owned());
        }
        if !self.lock().extract.is_terminal() && self.shared.extract_state.snapshot().running {
            return Err("已有抽流任务正在运行".to_owned());
        }
        // Reconstruct the structured ExtractRequest from the page's commands +
        // cached media info (the sync probe cache is populated by the page's
        // "打开文件" probe). A cache miss triggers the async probe and returns
        // the pending marker so the page retries next frame.
        let media = match self.lock().probes.lookup(FfmpegFeature::Extract, &source) {
            ProbeLookup::Pending => return Err(PROBE_PENDING_MESSAGE.to_owned()),
            ProbeLookup::Cached(Ok(media)) => media,
            ProbeLookup::Cached(Err(error)) => return Err(error),
            ProbeLookup::Start => {
                self.spawn_probe(FfmpegFeature::Extract, source.clone());
                return Err(PROBE_PENDING_MESSAGE.to_owned());
            }
        };
        let (output_dir, targets) = model::extract_request_from_commands(&commands, &media)?;
        self.start_server_tool(ServerToolRequest::Extract {
            source,
            output_dir,
            targets,
        });
        Ok(())
    }

    fn cancel_extract(&self) -> bool {
        {
            let inner = self.lock();
            if inner.extract.is_terminal() {
                return false;
            }
        }
        self.shared.extract_state.request_cancel();
        Self::spawn_cancel(
            Arc::clone(&self.shared),
            ToolKind::Extract,
            self.lock().extract_generation,
        );
        true
    }

    fn bitrate_run_state(&self) -> Option<Arc<BitrateRunState>> {
        Some(Arc::clone(&self.shared.bitrate_state))
    }

    fn start_bitrate_run(
        &self,
        requests: Vec<BitrateRequestFile>,
        precision: BitratePrecision,
        view: BitrateView,
    ) -> Result<(), String> {
        if !self.shared.web.is_authenticated() {
            return Err("请先登录后再运行工具".to_owned());
        }
        {
            let inner = self.lock();
            if !inner.bitrate.is_terminal() && self.shared.bitrate_state.snapshot().running {
                return Err("已有比特率分析正在运行".to_owned());
            }
        }
        self.start_server_tool(ServerToolRequest::Bitrate {
            files: requests,
            precision,
            view,
        });
        Ok(())
    }

    fn cancel_bitrate_run(&self) -> bool {
        {
            let inner = self.lock();
            if inner.bitrate.is_terminal() {
                return false;
            }
        }
        self.shared.bitrate_state.request_cancel();
        Self::spawn_cancel(
            Arc::clone(&self.shared),
            ToolKind::Bitrate,
            self.lock().bitrate_generation,
        );
        true
    }

    fn refresh_vmaf_models(&self) {
        self.refresh_capabilities();
        // Supplement the capability refresh with one state GET so
        // `vmaf_models`/`scan_error` come from the service's latest VMAF cache
        // even when capabilities were loaded from an older probe.
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            if !shared.web.is_authenticated() {
                return;
            }
            let Ok(response) =
                api::request(&shared.web, "GET", model::VMAF_MODEL_CHECK_PATH, None).await
            else {
                return;
            };
            if !shared.web.is_authenticated() || !response.is_success() {
                return;
            }
            let Ok(envelope) = model::parse_vmaf_model_check_envelope(&response.text) else {
                return;
            };
            let mut inner = Self::lock_shared(&shared);
            let active = inner
                .vmaf_check
                .as_ref()
                .is_some_and(|state| !state.snapshot().finished);
            if active {
                // A running check poll owns the cache fields; don't clobber them.
                return;
            }
            Self::apply_vmaf_cache(&mut inner, envelope.scan_error, envelope.vmaf_models);
        });
    }

    fn start_vmaf_model_check(&self) -> Option<Arc<VmafModelCheckState>> {
        let state = Arc::new(VmafModelCheckState::new());
        let generation = {
            let mut inner = self.lock();
            inner.vmaf_check_generation = inner.vmaf_check_generation.wrapping_add(1);
            inner.vmaf_check = Some(Arc::clone(&state));
            inner.vmaf_check_generation
        };
        let shared = Arc::clone(&self.shared);
        let check_state = Arc::clone(&state);
        spawn_local(async move {
            if !shared.web.is_authenticated() {
                check_state.finish(Some("请先登录后再检查其他 VMAF 模型".to_owned()));
                return;
            }
            let request = model::start_vmaf_model_check_request();
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                if Self::vmaf_check_current(&shared, generation) {
                    check_state.finish(Some(
                        "登录已过期，已停止跟踪 VMAF 模型检查（任务可能仍在运行）".to_owned(),
                    ));
                }
                return;
            }
            if !Self::vmaf_check_current(&shared, generation) {
                return;
            }
            let done = match result {
                Ok(response) if response.is_success() => {
                    match model::parse_vmaf_model_check_envelope(&response.text) {
                        Ok(envelope) => {
                            let done = envelope.check.as_ref().is_some_and(|check| check.finished);
                            let missing = envelope.check.is_none();
                            Self::apply_vmaf_envelope(&shared, &check_state, envelope);
                            if missing {
                                check_state.finish(Some(
                                    "VMAF 模型检查状态已丢失（服务可能已重启）".to_owned(),
                                ));
                                true
                            } else {
                                done
                            }
                        }
                        Err(message) => {
                            check_state.finish(Some(message));
                            true
                        }
                    }
                }
                Ok(response) if response.status == 409 => {
                    // Another active check exists (another tab/client or a
                    // stale local state): adopt its snapshot via GET and keep
                    // polling instead of starting a second round.
                    match Self::fetch_vmaf_envelope(&shared).await {
                        Ok(envelope) => {
                            if !shared.web.is_authenticated()
                                || !Self::vmaf_check_current(&shared, generation)
                            {
                                return;
                            }
                            let done = envelope.check.as_ref().is_some_and(|check| check.finished);
                            let missing = envelope.check.is_none();
                            Self::apply_vmaf_envelope(&shared, &check_state, envelope);
                            if missing {
                                check_state.finish(Some(
                                    "已有 VMAF 模型检查正在进行，但无法读取其状态".to_owned(),
                                ));
                                true
                            } else {
                                done
                            }
                        }
                        Err(message) => {
                            check_state.finish(Some(format!(
                                "已有 VMAF 模型检查正在进行，但读取其状态失败：{message}"
                            )));
                            true
                        }
                    }
                }
                Ok(response) => {
                    check_state.finish(Some(model::api_error_message(
                        response.status,
                        &response.text,
                    )));
                    true
                }
                Err(error) => {
                    check_state.finish(Some(format!("无法启动 VMAF 模型检查：{error}")));
                    true
                }
            };
            if done {
                return;
            }
            Self::poll_vmaf_model_check(shared, check_state, generation).await;
        });
        Some(state)
    }

    fn vmaf_model_check_state(&self) -> Option<Arc<VmafModelCheckState>> {
        self.lock().vmaf_check.clone()
    }

    fn cancel_vmaf_model_check(&self) {
        let (state, generation) = {
            let inner = self.lock();
            (inner.vmaf_check.clone(), inner.vmaf_check_generation)
        };
        let Some(state) = state else {
            return;
        };
        if state.snapshot().finished {
            return;
        }
        state.request_cancel();
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            if !shared.web.is_authenticated() || !Self::vmaf_check_current(&shared, generation) {
                return;
            }
            let request = model::cancel_vmaf_model_check_request();
            let result = api::request(&shared.web, request.method, &request.path, None).await;
            if !shared.web.is_authenticated() || !Self::vmaf_check_current(&shared, generation) {
                return;
            }
            match result {
                Ok(response) if response.is_success() => {
                    if let Ok(envelope) = model::parse_vmaf_model_check_envelope(&response.text) {
                        Self::apply_vmaf_envelope(&shared, &state, envelope);
                    }
                    // The poll loop started by `start_vmaf_model_check` keeps
                    // polling until the terminal (finished) snapshot arrives.
                }
                Ok(response) if response.status == 409 => {
                    // Already finished / not started (or cancel/start race):
                    // sync one final snapshot; if a check is still running,
                    // send one more cancel request.
                    let get = model::vmaf_model_check_request();
                    if let Ok(body) = api::request(&shared.web, get.method, &get.path, None).await {
                        if body.is_success() {
                            if let Ok(envelope) = model::parse_vmaf_model_check_envelope(&body.text)
                            {
                                let running =
                                    envelope.check.as_ref().is_some_and(|check| !check.finished);
                                let missing = envelope.check.is_none();
                                Self::apply_vmaf_envelope(&shared, &state, envelope);
                                if missing {
                                    state.finish(Some(
                                        "VMAF 模型检查状态已丢失（服务可能已重启）".to_owned(),
                                    ));
                                } else if running {
                                    let retry = model::cancel_vmaf_model_check_request();
                                    let _ =
                                        api::request(&shared.web, retry.method, &retry.path, None)
                                            .await;
                                }
                            }
                        }
                    }
                }
                Ok(response) => {
                    state.finish(Some(model::api_error_message(
                        response.status,
                        &response.text,
                    )));
                }
                Err(error) => {
                    state.finish(Some(format!("取消 VMAF 模型检查失败：{error}")));
                }
            }
        });
    }

    fn vmaf_model_scan_error(&self) -> Option<String> {
        self.ensure_capabilities();
        let inner = self.lock();
        if inner.vmaf_scan_error_known {
            inner.vmaf_scan_error.clone()
        } else {
            inner.capabilities.error().map(str::to_owned)
        }
    }

    fn quality_run_state(&self) -> Option<Arc<QualityRunState>> {
        Some(Arc::clone(&self.shared.quality_state))
    }

    fn submit_quality_run(
        &self,
        job: QualityJob,
        commands: Vec<QualityCommand>,
        note: String,
        preserve_existing: bool,
    ) -> Result<(), String> {
        self.submit_quality_run_request(job, commands, note, preserve_existing, None)
    }

    fn submit_quality_run_with_page_config(
        &self,
        job: QualityJob,
        commands: Vec<QualityCommand>,
        note: String,
        preserve_existing: bool,
        page_config: Option<QualityPageConfig>,
    ) -> Result<(), String> {
        self.submit_quality_run_request(job, commands, note, preserve_existing, page_config)
    }

    fn quality_page_persistence(&self) -> Option<Arc<dyn QualityPagePersistence>> {
        self.shared.quality_page_persistence.get().cloned()
    }

    fn cancel_quality_run(&self) -> bool {
        {
            let inner = self.lock();
            if inner.quality.is_terminal() {
                return false;
            }
        }
        if !self.shared.quality_state.snapshot().running {
            return false;
        }
        self.shared.quality_state.request_cancel();
        self.lock().quality_cancel_sent = true;
        Self::spawn_cancel(
            Arc::clone(&self.shared),
            ToolKind::Quality,
            self.lock().quality_generation,
        );
        true
    }
}

fn to_platform_capabilities(snapshot: &ToolCapabilities) -> FfmpegCapabilities {
    let (major, minor, patch) = model::parse_version_numbers(&snapshot.version);
    let raw_version = if snapshot.version.trim().is_empty() {
        String::new()
    } else if snapshot.version.trim_start().starts_with("ffmpeg version") {
        snapshot.version.trim().to_owned()
    } else {
        format!("ffmpeg version {}", snapshot.version.trim())
    };
    FfmpegCapabilities {
        version: FfmpegVersion::new(major, minor, patch),
        raw_version,
        encoders: snapshot.encoders.iter().cloned().collect(),
        filters: snapshot.filters.iter().cloned().collect(),
        hwaccels: snapshot.hwaccels.iter().cloned().collect(),
        formats: snapshot.formats.iter().cloned().collect(),
        // The server does not expose a probe timestamp; 0 = unknown in the UI.
        probed_at: 0,
        executable: PathBuf::from(&snapshot.ffmpeg),
    }
}
