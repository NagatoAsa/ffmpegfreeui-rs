//! Pure tools-host model for the browser WebUI.
//!
//! The browser never starts local `ffmpeg`/`ffprobe` processes or reads local
//! files. The service exposes the tool endpoints under `/api/v1/tools/*`; this
//! module maps the UI/core tool parameters into those request DTOs, maps the
//! responses back into the UI state objects and owns the small async caches
//! (`ProbeCache`, capability/run trackers). The wasm adapter
//! (`crates/ui-web/src/tools.rs`, `HttpToolsHost`) performs the actual fetch
//! calls and applies the actions produced here.
//!
//! Covered endpoints:
//! - `GET /tools/capabilities` -> [`ToolCapabilities`] (`vmaf_models`/`vmaf_hdr`/
//!   `vmaf_cuda` included);
//! - `POST /tools/probe` `{path, feature?}` -> [`MediaInfo`] (parsed with
//!   `core::probe::parse_media_info_json` so derived fields are recomputed);
//! - `POST /tools/{tool}/plan` -> [`ToolPlan`]; non-empty `errors` block the run;
//! - `POST /tools/{tool}/run` -> [`RunStart`] (`{kind:"task"}` for
//!   concat/mux/whisper, `{kind:"run"}` for extract/bitrate/quality);
//! - `GET /tools/runs/{id}` -> [`ToolRunStatus`];
//! - `GET /tools/runs/{id}/bitrate/files/{index}/points` -> one
//!   [`BitratePointsPage`] (terminal bitrate summaries are paged separately
//!   and reassembled by [`BitrateResultAssembler`]);
//! - `DELETE /tools/runs/{id}` -> [`CancelOutcome`] (`204` accepted, `409`
//!   already finished, `404` unknown).
//!
//! The browser cannot observe local filesystems. Terminal `/tools/runs/{id}`
//! responses carry per-file bitrate summaries (`BitrateAnalysisSummary`, no
//! points); the client fetches the points page by page and rebuilds the full
//! [`BitrateAnalysis`] before the tracker sees the run. Running responses omit
//! `bitrate` to keep polling small. Quality metric summaries arrive through
//! the service `notice` SSE events ([`QualityTracker::on_notice`]). A terminal
//! (Completed/Cancelled) bitrate run without the `bitrate` result is a
//! protocol error (explicit `FailAll`), never a silent unavailable marker.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::probe::streams::{
    StreamInfo as SelectorStreamInfo, StreamKind, StreamSelectorData,
};
use ffmpegfreeui_rs_core::probe::{MediaInfo, StreamInfo};
use ffmpegfreeui_rs_core::tools::bitrate::{
    BitrateAnalysis, BitratePoint, BitratePrecision, BitrateView, MAX_POINTS_PER_FILE,
    MAX_POINTS_PER_RUN,
};
use ffmpegfreeui_rs_core::tools::extract::ExtractTarget;
use ffmpegfreeui_rs_core::tools::mux::{MuxDefaults, MuxInput, MuxStreamRef};
use ffmpegfreeui_rs_core::tools::quality::page::{
    QualityCellState, QualityPageConfig, QualityRunSnapshot, metric_from_key, metric_index,
    restore_page_document,
};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCommand, QualityJob, QualityMetric, VmafModelSource,
};
use ffmpegfreeui_rs_core::tools::whisper::{WhisperGpu, WhisperOptions};
use ffmpegfreeui_rs_core::tools::{ToolCommand, ToolError};
use ffmpegfreeui_rs_ui::pages::tools::bitrate::{BitrateRequestFile, BitrateRunState};
use ffmpegfreeui_rs_ui::pages::tools::quality::VmafModelCheckSnapshot;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::core::queue::HttpRequest;
use crate::core::settings::parse_api_error;

/// `GET /api/v1/tools/capabilities`.
pub const TOOLS_CAPABILITIES_PATH: &str = "/api/v1/tools/capabilities";
/// `POST /api/v1/tools/probe`.
pub const TOOLS_PROBE_PATH: &str = "/api/v1/tools/probe";
/// `/api/v1/tools/runs/{run_id}` prefix.
pub const TOOLS_RUNS_PREFIX: &str = "/api/v1/tools/runs/";
/// 比特率分页默认/请求页大小（镜像 service `BITRATE_POINTS_PAGE_SIZE`）。
pub const BITRATE_POINTS_PAGE_SIZE: usize = 8_192;
/// 分页响应允许的最大 `limit`（镜像 service `BITRATE_POINTS_PAGE_LIMIT_MAX`）。
pub const BITRATE_POINTS_PAGE_LIMIT_MAX: usize = 8_192;
/// `GET/POST/DELETE /api/v1/tools/vmaf-model-check`。
pub const VMAF_MODEL_CHECK_PATH: &str = "/api/v1/tools/vmaf-model-check";
/// `GET /api/v1/quality/page`（镜像 service 路由；本地常量不依赖 service crate）。
pub const QUALITY_PAGE_PATH: &str = "/api/v1/quality/page";
/// `PUT /api/v1/quality/page/config`.
pub const QUALITY_PAGE_CONFIG_PATH: &str = "/api/v1/quality/page/config";
/// `POST /api/v1/quality/page/clear`.
pub const QUALITY_PAGE_CLEAR_PATH: &str = "/api/v1/quality/page/clear";
/// `POST /api/v1/quality/page/remove`.
pub const QUALITY_PAGE_REMOVE_PATH: &str = "/api/v1/quality/page/remove";
/// 质量页读取失败的统一前缀。
pub const QUALITY_PAGE_LOAD_FAILED_MESSAGE: &str = "读取质量评测页面状态失败";
/// 质量页保存失败的统一前缀。
pub const QUALITY_PAGE_SAVE_FAILED_MESSAGE: &str = "保存质量评测页面状态失败";
/// 服务端 blocked 的兜底提示（与桌面加载文案一致）。
pub const QUALITY_PAGE_BLOCKED_MESSAGE: &str =
    "质量评测页面状态文件损坏或版本不兼容，已保留原文件并暂停自动保存。";
/// 首次页面读取失败后的自动重试间隔。
pub const QUALITY_PAGE_LOAD_RETRY_INTERVAL_MS: u64 = 2000;
/// 配置保存瞬时失败后的重试间隔。
pub const QUALITY_PAGE_SAVE_RETRY_INTERVAL_MS: u64 = 1500;
/// 移除操作等待在途配置 PUT 收敛的轮询间隔。
pub const REMOVE_SAVE_SETTLE_POLL_INTERVAL_MS: u64 = 25;

/// 终态轮询 404 文案（运行记录被淘汰或服务重启，所有 run 工具共用）。
pub const RUN_NOT_FOUND_MESSAGE: &str = "运行记录不存在（可能已过期，或服务已重启）";

/// 客户端取页/协议错误的统一前缀。
pub const BITRATE_RESULT_FETCH_ERROR_PREFIX: &str = "获取比特率结果失败：";

/// 会话结束时仍在跟踪的比特率运行的错误文案。
pub const BITRATE_SESSION_END_MESSAGE: &str =
    "登录已过期，已停止跟踪比特率分析（任务可能仍在运行）";

/// Fixed Chinese error while an async probe is in flight (the sync
/// `ToolsHost::probe_media` contract cannot block; the UI retries next frame).
pub const PROBE_PENDING_MESSAGE: &str = "正在读取媒体信息…";

/// Polling interval for `/tools/runs/{id}` (brief: 100-500 ms).
pub const RUN_POLL_INTERVAL_MS: u64 = 250;

/// Polling interval for `GET /tools/vmaf-model-check` (300-500 ms).
pub const VMAF_CHECK_POLL_INTERVAL_MS: u64 = 350;

/// Cooldown before a failed `/tools/capabilities` request is retried
/// automatically (periodic/last-operation retry; explicit refresh retries
/// immediately).
pub const CAPABILITIES_RETRY_INTERVAL_MS: u64 = 2000;

/// Browser tool kind (`concat`/`mux`/`extract`/`quality`/`bitrate`/`whisper`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolKind {
    /// Concat.
    Concat,
    /// Mux.
    Mux,
    /// Extract streams.
    Extract,
    /// Quality evaluation.
    Quality,
    /// Bitrate visualization.
    Bitrate,
    /// Whisper subtitles.
    Whisper,
}

impl ToolKind {
    /// Stable route/JSON name.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Concat => "concat",
            Self::Mux => "mux",
            Self::Extract => "extract",
            Self::Quality => "quality",
            Self::Bitrate => "bitrate",
            Self::Whisper => "whisper",
        }
    }

    /// Chinese display label (notifications/report).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Concat => "合并",
            Self::Mux => "混流",
            Self::Extract => "抽流",
            Self::Quality => "质量评测",
            Self::Bitrate => "比特率分析",
            Self::Whisper => "Whisper 字幕",
        }
    }

    /// Parse a stable tool name.
    #[must_use]
    pub fn from_id(raw: &str) -> Option<Self> {
        match raw.trim() {
            "concat" => Some(Self::Concat),
            "mux" => Some(Self::Mux),
            "extract" => Some(Self::Extract),
            "quality" => Some(Self::Quality),
            "bitrate" => Some(Self::Bitrate),
            "whisper" => Some(Self::Whisper),
            _ => None,
        }
    }
}

/// Tools whose `/run` response is a queue task (`{kind:"task"}`).
#[must_use]
pub fn is_queue_tool(tool: ToolKind) -> bool {
    matches!(tool, ToolKind::Concat | ToolKind::Mux | ToolKind::Whisper)
}

/// Build a GET request without a body.
fn get_request(path: impl Into<String>) -> HttpRequest {
    HttpRequest {
        method: "GET",
        path: path.into(),
        body: None,
        csrf: false,
        if_match: None,
    }
}

/// Build a mutating JSON request (CSRF header attached by the API client).
fn json_request(method: &'static str, path: impl Into<String>, body: Value) -> HttpRequest {
    HttpRequest {
        method,
        path: path.into(),
        body: Some(body.to_string()),
        csrf: true,
        if_match: None,
    }
}

/// `GET /api/v1/tools/capabilities` (server default feature `primary_encode`).
#[must_use]
pub fn capabilities_request() -> HttpRequest {
    get_request(TOOLS_CAPABILITIES_PATH)
}

/// `GET /api/v1/tools/capabilities?feature=<id>`.
#[must_use]
pub fn capabilities_request_for(feature: FfmpegFeature) -> HttpRequest {
    get_request(format!(
        "{TOOLS_CAPABILITIES_PATH}?feature={}",
        feature.id()
    ))
}

/// `POST /api/v1/tools/probe` `{path, feature?}`.
#[must_use]
pub fn probe_request(feature: FfmpegFeature, path: &Path) -> HttpRequest {
    json_request(
        "POST",
        TOOLS_PROBE_PATH,
        json!({
            "path": path.to_string_lossy(),
            "feature": feature.id(),
        }),
    )
}

/// `POST /api/v1/tools/{tool}/plan` with the tool request body.
#[must_use]
pub fn plan_request(tool: ToolKind, body: &Value) -> HttpRequest {
    json_request(
        "POST",
        format!("/api/v1/tools/{}/plan", tool.id()),
        body.clone(),
    )
}

/// `POST /api/v1/tools/{tool}/run` with the tool request body.
#[must_use]
pub fn run_request(tool: ToolKind, body: &Value) -> HttpRequest {
    json_request(
        "POST",
        format!("/api/v1/tools/{}/run", tool.id()),
        body.clone(),
    )
}

/// `GET /api/v1/tools/runs/{run_id}`.
#[must_use]
pub fn run_status_request(run_id: &str) -> HttpRequest {
    get_request(format!("{TOOLS_RUNS_PREFIX}{run_id}"))
}

/// `DELETE /api/v1/tools/runs/{run_id}` (CSRF protected).
#[must_use]
pub fn cancel_run_request(run_id: &str) -> HttpRequest {
    HttpRequest {
        method: "DELETE",
        path: format!("{TOOLS_RUNS_PREFIX}{run_id}"),
        body: None,
        csrf: true,
        if_match: None,
    }
}

/// `GET /api/v1/tools/runs/{run_id}/bitrate/files/{index}/points?offset&limit`.
#[must_use]
pub fn bitrate_points_request(
    run_id: &str,
    file_index: usize,
    offset: usize,
    limit: usize,
) -> HttpRequest {
    get_request(format!(
        "{TOOLS_RUNS_PREFIX}{run_id}/bitrate/files/{file_index}/points?offset={offset}&limit={limit}"
    ))
}

/// `GET /api/v1/tools/vmaf-model-check`: current VMAF per-model check snapshot.
#[must_use]
pub fn vmaf_model_check_request() -> HttpRequest {
    get_request(VMAF_MODEL_CHECK_PATH)
}

/// `POST /api/v1/tools/vmaf-model-check` (CSRF protected): start a check round.
#[must_use]
pub fn start_vmaf_model_check_request() -> HttpRequest {
    HttpRequest {
        method: "POST",
        path: VMAF_MODEL_CHECK_PATH.to_owned(),
        body: None,
        csrf: true,
        if_match: None,
    }
}

/// `DELETE /api/v1/tools/vmaf-model-check` (CSRF protected): cancel the running check.
#[must_use]
pub fn cancel_vmaf_model_check_request() -> HttpRequest {
    HttpRequest {
        method: "DELETE",
        path: VMAF_MODEL_CHECK_PATH.to_owned(),
        body: None,
        csrf: true,
        if_match: None,
    }
}

/// Map a non-2xx tools response to the Chinese server message.
#[must_use]
pub fn api_error_message(status: u16, text: &str) -> String {
    parse_api_error(status, text).message
}

// ---------------------------------------------------------------------------
// Capabilities
// ---------------------------------------------------------------------------

/// Parsed `GET /tools/capabilities` response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCapabilities {
    /// FFmpeg executable path used for probing.
    pub ffmpeg: String,
    /// Raw version text.
    pub version: String,
    /// Encoders.
    pub encoders: Vec<String>,
    /// Filters.
    pub filters: Vec<String>,
    /// Hardware accelerators.
    pub hwaccels: Vec<String>,
    /// Formats.
    pub formats: Vec<String>,
    /// Scanned libvmaf model names.
    pub vmaf_models: Vec<String>,
    /// libvmaf HDR (zimg) support.
    pub vmaf_hdr: bool,
    /// libvmaf CUDA support.
    pub vmaf_cuda: bool,
}

#[derive(Debug, Deserialize)]
struct CapabilitiesDto {
    #[serde(default)]
    ffmpeg: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    encoders: Vec<String>,
    #[serde(default)]
    filters: Vec<String>,
    #[serde(default)]
    hwaccels: Vec<String>,
    #[serde(default)]
    formats: Vec<String>,
    #[serde(default)]
    vmaf_models: Vec<String>,
    #[serde(default)]
    vmaf_hdr: bool,
    #[serde(default)]
    vmaf_cuda: bool,
}

/// Parse a `GET /tools/capabilities` body.
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_capabilities(text: &str) -> Result<ToolCapabilities, String> {
    let dto: CapabilitiesDto =
        serde_json::from_str(text).map_err(|error| format!("工具能力响应解析失败：{error}"))?;
    Ok(ToolCapabilities {
        ffmpeg: dto.ffmpeg,
        version: dto.version,
        encoders: dto.encoders,
        filters: dto.filters,
        hwaccels: dto.hwaccels,
        formats: dto.formats,
        vmaf_models: dto.vmaf_models,
        vmaf_hdr: dto.vmaf_hdr,
        vmaf_cuda: dto.vmaf_cuda,
    })
}

/// Parse FFmpeg version numbers from a `ffmpeg -version` line (`9.0.3`).
#[must_use]
pub fn parse_version_numbers(line: &str) -> (u32, u32, u32) {
    let token: String = line
        .chars()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    let mut numbers = token
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    (
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
    )
}

/// Cached capability state (`/tools/capabilities`) for the wasm host.
///
/// A request generation makes sure a slow capability response cannot overwrite
/// a newer invalidation (feature path change / re-login).
#[derive(Debug, Default)]
pub struct ToolsCapabilitiesState {
    snapshot: Option<ToolCapabilities>,
    error: Option<String>,
    requested: bool,
    request_seq: u64,
}

impl ToolsCapabilitiesState {
    /// Start a capability request; returns its generation.
    pub fn begin_request(&mut self) -> u64 {
        self.request_seq = self.request_seq.wrapping_add(1);
        self.requested = true;
        self.error = None;
        self.request_seq
    }

    /// Whether a response for `seq` is still current.
    #[must_use]
    pub fn accept(&self, seq: u64) -> bool {
        self.request_seq == seq
    }

    /// Apply the **body** of a 2xx capability response for `seq`.
    pub fn apply_body(&mut self, seq: u64, text: &str) -> bool {
        if !self.accept(seq) {
            return false;
        }
        match parse_capabilities(text) {
            Ok(capabilities) => {
                self.snapshot = Some(capabilities);
                self.error = None;
                self.requested = false;
                true
            }
            Err(message) => self.apply_error(seq, message),
        }
    }

    /// Apply a failure (transport or non-2xx server message) for `seq`.
    pub fn apply_error(&mut self, seq: u64, message: impl Into<String>) -> bool {
        if !self.accept(seq) {
            return false;
        }
        self.snapshot = None;
        self.error = Some(message.into());
        // A failed load is not terminal: `requested=false` lets the host start
        // a retry (after its cooldown / on the next operation or explicit
        // refresh) instead of staying disabled until logout.
        self.requested = false;
        true
    }

    /// Drop cached capabilities and invalidate in-flight requests (feature
    /// paths changed / session end).
    pub fn invalidate(&mut self) {
        self.snapshot = None;
        self.error = None;
        self.requested = false;
        self.request_seq = self.request_seq.wrapping_add(1);
    }

    /// Whether capabilities are loaded.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.snapshot.is_some()
    }

    /// Last loaded capabilities.
    #[must_use]
    pub fn snapshot(&self) -> Option<&ToolCapabilities> {
        self.snapshot.as_ref()
    }

    /// Last capability failure text.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether a request is in flight.
    #[must_use]
    pub fn is_requested(&self) -> bool {
        self.requested
    }

    /// VMAF model names from the loaded capabilities.
    #[must_use]
    pub fn vmaf_model_names(&self) -> Vec<String> {
        self.snapshot
            .as_ref()
            .map(|capabilities| capabilities.vmaf_models.clone())
            .unwrap_or_default()
    }

    /// Replace the cached `vmaf_models` with the latest scan list from a
    /// `/tools/vmaf-model-check` envelope.
    ///
    /// Mirrors the native host, whose `vmaf_model_names()` reads the freshly
    /// scanned cache after a per-model check. No-op while capabilities are not
    /// loaded (the capability request will return its own list).
    pub fn apply_vmaf_models(&mut self, models: Vec<String>) {
        if let Some(capabilities) = &mut self.snapshot {
            capabilities.vmaf_models = models;
        }
    }

    /// Whether libvmaf HDR is available (false when capabilities are missing).
    #[must_use]
    pub fn vmaf_hdr(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|capabilities| capabilities.vmaf_hdr)
    }

    /// Whether `libvmaf_cuda` is available (false when capabilities are missing).
    #[must_use]
    pub fn vmaf_cuda(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|capabilities| capabilities.vmaf_cuda)
    }

    /// Chinese reason why tool operations are disabled (`None` = available).
    #[must_use]
    pub fn disabled_reason(&self) -> Option<String> {
        if self.snapshot.is_some() {
            return None;
        }
        if let Some(error) = &self.error {
            return Some(format!("FFmpeg 能力不可用：{error}"));
        }
        if self.requested {
            Some("正在加载 FFmpeg 能力，请稍候".to_owned())
        } else {
            Some("尚未加载 FFmpeg 能力，请稍后重试".to_owned())
        }
    }
}

// ---------------------------------------------------------------------------
// Probe cache + stream selector mapping
// ---------------------------------------------------------------------------

/// Per-`(feature, path)` probe entry.
#[derive(Debug)]
enum ProbeEntry {
    Pending,
    Ready(Box<MediaInfo>),
    Failed(String),
}

/// Result of [`ProbeCache::lookup`].
#[derive(Debug)]
pub enum ProbeLookup {
    /// The request is still in flight: the UI must retry next frame.
    Pending,
    /// A cached success or terminal failure.
    Cached(Result<Box<MediaInfo>, String>),
    /// No entry yet: the caller must start the async probe.
    Start,
}

/// Synchronous cache for `POST /tools/probe` (sync `ToolsHost::probe_media`).
#[derive(Debug, Default)]
pub struct ProbeCache {
    entries: BTreeMap<(String, String), ProbeEntry>,
    pending: usize,
}

impl ProbeCache {
    /// Fresh empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn key(feature: FfmpegFeature, path: &Path) -> (String, String) {
        (feature.id().to_owned(), path.to_string_lossy().into_owned())
    }

    /// Look up a probe; marks a new key as pending (caller starts the request).
    ///
    /// A failed result is returned once and then dropped so the next lookup
    /// re-triggers the probe (failures are never cached until logout).
    pub fn lookup(&mut self, feature: FfmpegFeature, path: &Path) -> ProbeLookup {
        let key = Self::key(feature, path);
        if let Some(ProbeEntry::Failed(message)) = self.entries.get(&key) {
            let message = message.clone();
            self.entries.remove(&key);
            return ProbeLookup::Cached(Err(message));
        }
        match self.entries.get(&key) {
            Some(ProbeEntry::Pending) => ProbeLookup::Pending,
            Some(ProbeEntry::Ready(media)) => ProbeLookup::Cached(Ok(media.clone())),
            None => {
                self.entries.insert(key, ProbeEntry::Pending);
                self.pending += 1;
                ProbeLookup::Start
            }
            Some(ProbeEntry::Failed(_)) => unreachable!("failed entries handled above"),
        }
    }

    /// Resolve a pending probe with a 2xx body.
    pub fn resolve_body(&mut self, feature: FfmpegFeature, path: &Path, text: &str) {
        let result = parse_probe_response(text);
        self.resolve_result(feature, path, result);
    }

    /// Resolve a pending probe with an already parsed result.
    pub fn resolve_result(
        &mut self,
        feature: FfmpegFeature,
        path: &Path,
        result: Result<MediaInfo, String>,
    ) {
        let key = Self::key(feature, path);
        if matches!(self.entries.get(&key), Some(ProbeEntry::Pending)) {
            self.pending = self.pending.saturating_sub(1);
        }
        match result {
            Ok(media) => {
                self.entries.insert(key, ProbeEntry::Ready(Box::new(media)));
            }
            Err(message) => {
                self.entries.insert(key, ProbeEntry::Failed(message));
            }
        }
    }

    /// Drop all entries (feature paths changed / session end).
    pub fn invalidate_all(&mut self) {
        self.entries.clear();
        self.pending = 0;
    }

    /// Number of cached entries (ready/failed/pending) for diagnostics.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of in-flight probes.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending
    }

    /// All cached keys `("feature", "path")` for diagnostics.
    #[must_use]
    pub fn keys(&self) -> Vec<(String, String)> {
        self.entries.keys().cloned().collect()
    }
}

/// Parse a `POST /tools/probe` body as [`MediaInfo`].
///
/// Uses `parse_media_info_json` so derived fields (`fps`,
/// `attachment_filename`, ...) are recomputed in the browser.
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_probe_response(text: &str) -> Result<MediaInfo, String> {
    ffmpegfreeui_rs_core::probe::parse_media_info_json(text).map_err(|error| {
        ffmpegfreeui_rs_ui::components::notice::probe_parse_failure(&error.to_string())
    })
}

/// Map a probed [`MediaInfo`] to the stream selector's display data.
#[must_use]
pub fn stream_selector_data(media: &MediaInfo) -> StreamSelectorData {
    let mut data = StreamSelectorData::default();
    for stream in &media.streams {
        let kind = match stream.codec_type.as_str() {
            "video" => StreamKind::Video,
            "audio" => StreamKind::Audio,
            "subtitle" => StreamKind::Subtitle,
            _ => continue,
        };
        let index = data.group(kind).len();
        let info = SelectorStreamInfo {
            index,
            kind,
            language: stream
                .tags
                .get("language")
                .map(|value| value.trim().to_owned())
                .unwrap_or_default(),
            title: stream
                .tags
                .get("title")
                .map(|value| value.trim().to_owned())
                .unwrap_or_default(),
            codec: codec_display(stream),
            encoder_library: stream
                .tags
                .get("encoder")
                .map(|value| value.trim().to_owned())
                .unwrap_or_default(),
            resolution: match (stream.width, stream.height) {
                (Some(width), Some(height)) => format!("{width}x{height}"),
                _ => String::new(),
            },
            fps: stream
                .frame_rate()
                .map(|fps| format!("{}fps", fps.round_ties_even() as i64))
                .unwrap_or_default(),
            bitrate: stream
                .bit_rate
                .map(|bit_rate| format!("{}kbps", bit_rate / 1000))
                .unwrap_or_default(),
            pixel_format: stream.pix_fmt.clone().unwrap_or_default(),
            channels: stream.channel_layout.clone().unwrap_or_else(|| {
                stream
                    .channels
                    .map(|channels| channels.to_string())
                    .unwrap_or_default()
            }),
            sample_rate: stream
                .sample_rate
                .map(|rate| format!("{rate}Hz"))
                .unwrap_or_default(),
        };
        match kind {
            StreamKind::Video => data.video.push(info),
            StreamKind::Audio => data.audio.push(info),
            StreamKind::Subtitle => data.subtitle.push(info),
        }
    }
    data
}

/// Display codec text (mirrors the ffprobe text parser: `name (profile)`).
fn codec_display(stream: &StreamInfo) -> String {
    let name = stream.codec_name.as_deref().unwrap_or("").trim();
    let profile = stream.profile.as_deref().unwrap_or("").trim();
    match (name.is_empty(), profile.is_empty()) {
        (true, _) => String::new(),
        (false, true) => name.to_owned(),
        (false, false) => format!("{name} ({profile})"),
    }
}

// ---------------------------------------------------------------------------
// Plan / run / runs DTO parsing
// ---------------------------------------------------------------------------

/// One planned command (`commands[].display`; argv is not needed by the UI).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPlanCommand {
    /// Program name (`ffmpeg`/`ffprobe`/`whisper`).
    pub program: String,
    /// Arguments without the program name.
    pub argv: Vec<String>,
    /// Full copyable command line.
    pub display: String,
    /// Output file (when applicable).
    pub output: Option<String>,
}

/// Parsed `POST /tools/{tool}/plan` response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPlan {
    /// Suggested task name.
    pub name: String,
    /// Commands.
    pub commands: Vec<ToolPlanCommand>,
    /// Non-blocking warnings.
    pub warnings: Vec<String>,
    /// Blocking errors.
    pub errors: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PlanDto {
    #[serde(default)]
    name: String,
    #[serde(default)]
    commands: Vec<PlanCommandDto>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    errors: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PlanCommandDto {
    #[serde(default)]
    program: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    display: String,
    #[serde(default)]
    output: Option<String>,
}

/// Parse a plan response body.
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_plan(text: &str) -> Result<ToolPlan, String> {
    let dto: PlanDto =
        serde_json::from_str(text).map_err(|error| format!("工具计划响应解析失败：{error}"))?;
    Ok(ToolPlan {
        name: dto.name,
        commands: dto
            .commands
            .into_iter()
            .map(|command| ToolPlanCommand {
                program: command.program,
                argv: command.argv,
                display: command.display,
                output: command.output,
            })
            .collect(),
        warnings: dto.warnings,
        errors: dto.errors,
    })
}

/// Plan gate: errors block `/run`, warnings are informational.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanGate {
    /// No blocking errors; run may proceed.
    Proceed {
        /// Non-blocking warnings (Chinese).
        warnings: Vec<String>,
    },
    /// Blocking errors; `/run` must not be called.
    Block {
        /// Blocking errors (Chinese).
        errors: Vec<String>,
    },
}

/// Decide whether a plan allows the run to proceed.
#[must_use]
pub fn plan_gate(plan: &ToolPlan) -> PlanGate {
    if plan.errors.is_empty() {
        PlanGate::Proceed {
            warnings: plan.warnings.clone(),
        }
    } else {
        PlanGate::Block {
            errors: plan.errors.clone(),
        }
    }
}

/// `POST /tools/{tool}/run` outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunStart {
    /// Queued as a queue task (concat/mux/whisper).
    Task {
        /// Queue task id.
        task_id: String,
    },
    /// Started a background run (extract/bitrate/quality).
    Run {
        /// Run id for `GET/DELETE /tools/runs/{id}`.
        run_id: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RunResponseDto {
    Task { task_id: String },
    Run { run_id: String },
}

/// Parse a `POST /tools/{tool}/run` body.
///
/// # Errors
/// Returns a Chinese message when the body is malformed or ids are empty.
pub fn parse_run_response(text: &str) -> Result<RunStart, String> {
    let dto: RunResponseDto =
        serde_json::from_str(text).map_err(|error| format!("工具运行响应解析失败：{error}"))?;
    match dto {
        RunResponseDto::Task { task_id } => {
            let task_id = task_id.trim().to_owned();
            if task_id.is_empty() {
                return Err("工具运行响应缺少 task_id".to_owned());
            }
            Ok(RunStart::Task { task_id })
        }
        RunResponseDto::Run { run_id } => {
            let run_id = run_id.trim().to_owned();
            if run_id.is_empty() {
                return Err("工具运行响应缺少 run_id".to_owned());
            }
            Ok(RunStart::Run { run_id })
        }
    }
}

/// Background run state (`running`/`completed`/`failed`/`cancelled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// Running.
    Running,
    /// Completed successfully.
    Completed,
    /// Failed.
    Failed,
    /// Cancelled.
    Cancelled,
}

impl RunState {
    /// Whether this is a terminal state.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        self != Self::Running
    }
}

/// Parsed `GET /tools/runs/{id}` response.
///
/// `A` is [`BitrateAnalysis`] for the complete status handed to
/// [`BitrateTracker`], and [`BitrateAnalysisSummary`] for the summary-only
/// response returned by [`parse_run_status`].
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRunStatus<A = BitrateAnalysis> {
    /// Run id.
    pub id: String,
    /// Tool kind (`concat`/...).
    pub tool: Option<ToolKind>,
    /// State.
    pub state: RunState,
    /// Progress percent (`0..=100`).
    pub percent: Option<f64>,
    /// Progress message (Chinese).
    pub message: Option<String>,
    /// Produced output files (completed runs).
    pub outputs: Vec<String>,
    /// Failure text (failed runs).
    pub error: Option<String>,
    /// Bitrate per-file results (terminal bitrate runs; `None` on other/running runs).
    pub bitrate: Option<BitrateRunResult<A>>,
}

/// Run status as parsed from `GET /tools/runs/{id}` (bitrate files carry only
/// the terminal summary; points are fetched separately through
/// [`BitrateResultAssembler`]).
pub type ParsedToolRunStatus = ToolRunStatus<BitrateAnalysisSummary>;

#[derive(Debug, Deserialize, Default)]
struct RunProgressDto {
    #[serde(default)]
    percent: Option<f64>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunDto {
    #[serde(default)]
    id: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    progress: RunProgressDto,
    #[serde(default)]
    outputs: Vec<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    bitrate: Option<RunBitrateDto>,
}

#[derive(Debug, Deserialize)]
struct RunBitrateFileDto {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    selected: String,
    #[serde(default)]
    available: String,
    #[serde(default)]
    duration: f64,
    #[serde(default)]
    analysis: Option<BitrateAnalysisSummary>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_kind: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct RunBitrateDto {
    #[serde(default)]
    files: Vec<RunBitrateFileDto>,
}

/// Parse a `GET /tools/runs/{id}` body.
///
/// # Errors
/// Returns a Chinese message when the body is malformed or the state unknown.
pub fn parse_run_status(text: &str) -> Result<ParsedToolRunStatus, String> {
    let dto: RunDto =
        serde_json::from_str(text).map_err(|error| format!("工具运行状态解析失败：{error}"))?;
    let state = match dto.state.as_str() {
        "running" => RunState::Running,
        "completed" => RunState::Completed,
        "failed" => RunState::Failed,
        "cancelled" => RunState::Cancelled,
        other => {
            return Err(format!("工具运行状态未知：{other}"));
        }
    };
    let bitrate = dto.bitrate.map(|result| BitrateRunResult {
        files: result
            .files
            .into_iter()
            .map(|file| BitrateFileResult {
                index: file.index,
                selected: file.selected,
                available: file.available,
                duration: if file.duration.is_finite() {
                    file.duration.max(0.0)
                } else {
                    0.0
                },
                analysis: file.analysis,
                error: file.error.filter(|error| !error.trim().is_empty()),
                error_kind: match file.error_kind.as_deref() {
                    Some("failed") => Some(BitrateFileErrorKind::Failed),
                    Some("stopped") => Some(BitrateFileErrorKind::Stopped),
                    _ => None,
                },
            })
            .collect(),
    });
    Ok(ToolRunStatus {
        id: dto.id,
        tool: ToolKind::from_id(&dto.tool),
        state,
        percent: dto
            .progress
            .percent
            .filter(|percent| percent.is_finite())
            .map(|percent| percent.clamp(0.0, 100.0)),
        message: dto.progress.message.filter(|message| !message.is_empty()),
        outputs: dto.outputs,
        error: dto.error.filter(|error| !error.trim().is_empty()),
        bitrate,
    })
}

/// Result of `DELETE /tools/runs/{id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// `204`: cancellation accepted (run still finishing).
    Accepted,
    /// `409`: run already reached a terminal state.
    AlreadyFinished,
    /// `404`: unknown run record.
    NotFound,
    /// Other failure.
    Failed {
        /// Chinese message.
        message: String,
    },
}

/// Map a `DELETE /tools/runs/{id}` response.
#[must_use]
pub fn map_cancel_response(status: u16, text: &str) -> CancelOutcome {
    match status {
        200 | 202 | 204 => CancelOutcome::Accepted,
        404 => CancelOutcome::NotFound,
        409 => CancelOutcome::AlreadyFinished,
        _ => CancelOutcome::Failed {
            message: api_error_message(status, text),
        },
    }
}

// ---------------------------------------------------------------------------
// Tool request bodies (core fields -> `/tools/{tool}/run` DTO)
// ---------------------------------------------------------------------------

/// Build the `ConcatRequest` body.
#[must_use]
pub fn concat_body(files: &[PathBuf], output: &Path) -> Value {
    json!({
        "files": files
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        "output": output.to_string_lossy(),
    })
}

fn mux_stream_ref_value(reference: &MuxStreamRef) -> Value {
    let mut object = Map::new();
    if let Some(input) = reference.input {
        object.insert("input".to_owned(), json!(input));
    }
    object.insert("index".to_owned(), json!(reference.index));
    Value::Object(object)
}

fn mux_input_value(input: &MuxInput) -> Value {
    let mut object = Map::new();
    object.insert(
        "path".to_owned(),
        json!(input.path.to_string_lossy().into_owned()),
    );
    if let Some(media) = &input.media
        && let Ok(value) = serde_json::to_value(media)
    {
        object.insert("media".to_owned(), value);
    }
    object.insert(
        "video".to_owned(),
        Value::Array(input.video.iter().map(mux_stream_ref_value).collect()),
    );
    object.insert(
        "audio".to_owned(),
        Value::Array(input.audio.iter().map(mux_stream_ref_value).collect()),
    );
    object.insert(
        "subtitle".to_owned(),
        Value::Array(input.subtitle.iter().map(mux_stream_ref_value).collect()),
    );
    Value::Object(object)
}

/// Build the `MuxRequest` body from core inputs/defaults/output.
#[must_use]
pub fn mux_body(
    files: &[MuxInput],
    output: &Path,
    defaults: &MuxDefaults,
    chapters_from: Option<usize>,
    metadata_from: Option<usize>,
) -> Value {
    let mut object = Map::new();
    object.insert(
        "files".to_owned(),
        Value::Array(files.iter().map(mux_input_value).collect()),
    );
    object.insert(
        "output".to_owned(),
        json!(output.to_string_lossy().into_owned()),
    );
    if let Some(index) = defaults.video {
        object.insert("default_video".to_owned(), json!(index));
    }
    if let Some(index) = defaults.audio {
        object.insert("default_audio".to_owned(), json!(index));
    }
    if let Some(index) = defaults.subtitle {
        object.insert("default_subtitle".to_owned(), json!(index));
    }
    if let Some(index) = chapters_from {
        object.insert("chapters_from".to_owned(), json!(index));
    }
    if let Some(index) = metadata_from {
        object.insert("metadata_from".to_owned(), json!(index));
    }
    Value::Object(object)
}

/// Build the `ExtractRequest` body (source + output dir + targets).
#[must_use]
pub fn extract_body(source: &Path, output_dir: &str, targets: &[ExtractTarget]) -> Value {
    let targets: Vec<Value> = targets
        .iter()
        .map(|target| {
            json!({
                "stream": serde_json::to_value(&target.stream).unwrap_or(Value::Null),
                "type_index": target.type_index,
            })
        })
        .collect();
    json!({
        "source": source.to_string_lossy(),
        "output_dir": output_dir,
        "targets": targets,
    })
}

/// Build the `QualityRequest` body from a core [`QualityJob`].
///
/// `preserve_existing` is the desktop/shared "不覆盖" flag (the run route passes it to the
/// page sink begin); `page_config` is the current page config sent as the route-level
/// sibling field `page_config` (plan ignores it; run writes it best-effort before starting).
#[must_use]
pub fn quality_body(
    job: &QualityJob,
    preserve_existing: bool,
    page_config: Option<&QualityPageConfig>,
) -> Value {
    let mut object = Map::new();
    object.insert(
        "reference".to_owned(),
        json!(job.reference.to_string_lossy().into_owned()),
    );
    if let Some(media) = &job.reference_media
        && let Ok(value) = serde_json::to_value(media)
    {
        object.insert("reference_media".to_owned(), value);
    }
    let candidates: Vec<Value> = job
        .candidates
        .iter()
        .map(|candidate| {
            let mut entry = Map::new();
            entry.insert(
                "path".to_owned(),
                json!(candidate.path.to_string_lossy().into_owned()),
            );
            if let Some(media) = &candidate.media
                && let Ok(value) = serde_json::to_value(media)
            {
                entry.insert("media".to_owned(), value);
            }
            Value::Object(entry)
        })
        .collect();
    object.insert("candidates".to_owned(), Value::Array(candidates));
    object.insert(
        "metrics".to_owned(),
        Value::Array(
            job.metrics
                .iter()
                .map(|metric| json!(metric.as_str()))
                .collect(),
        ),
    );
    if let Some(model) = &job.model {
        let model = match &model.source {
            VmafModelSource::Builtin(version) => version.clone(),
            VmafModelSource::File(path) => path.to_string_lossy().into_owned(),
        };
        object.insert("model".to_owned(), json!(model));
    }
    object.insert("subsample".to_owned(), json!(job.subsample));
    object.insert("pool".to_owned(), json!(job.pool.as_str()));
    object.insert("start".to_owned(), json!(job.start));
    if let Some(duration) = job.duration {
        object.insert("duration".to_owned(), json!(duration));
    }
    if let Some(threads) = job.threads {
        object.insert("threads".to_owned(), json!(threads));
    }
    object.insert("vmaf_cuda".to_owned(), json!(job.vmaf_cuda));
    // 自适应抽样/2SE 与长片掐头去尾/去极值（默认抽样 SSIM/VMAF/XPSNR、PSNR 关闭）。
    object.insert(
        "sampling".to_owned(),
        json!(job.sampling.any_sampling(&job.metrics)),
    );
    object.insert(
        "thresholds".to_owned(),
        json!({
            "psnr": job.sampling.psnr,
            "ssim": job.sampling.ssim,
            "vmaf": job.sampling.vmaf,
            "xpsnr": job.sampling.xpsnr,
        }),
    );
    object.insert("trim".to_owned(), json!(job.trim.edges));
    if let Some(head) = job.trim.head_seconds {
        object.insert("head".to_owned(), json!(head));
    }
    if let Some(tail) = job.trim.tail_seconds {
        object.insert("tail".to_owned(), json!(tail));
    }
    object.insert("outliers".to_owned(), json!(job.trim.outliers));
    if let Some(seed) = job.seed {
        object.insert("seed".to_owned(), json!(seed));
    }
    object.insert("preserve_existing".to_owned(), json!(preserve_existing));
    if let Some(config) = page_config {
        object.insert("page_config".to_owned(), config.to_json_value());
    }
    Value::Object(object)
}

/// `GET /api/v1/quality/page`（免 CSRF）。
#[must_use]
pub fn quality_page_get_request() -> HttpRequest {
    get_request(QUALITY_PAGE_PATH)
}

/// `PUT /api/v1/quality/page/config` with the current page config object.
#[must_use]
pub fn quality_page_config_request(config: &QualityPageConfig) -> HttpRequest {
    quality_page_config_request_value(&config.to_json_value())
}

/// `PUT /api/v1/quality/page/config` from an owned config JSON object (host saver).
#[must_use]
pub fn quality_page_config_request_value(config: &Value) -> HttpRequest {
    json_request("PUT", QUALITY_PAGE_CONFIG_PATH, config.clone())
}

/// `POST /api/v1/quality/page/clear`: `{}` (all) or `{"path": "..."}` (single file).
#[must_use]
pub fn quality_page_clear_request(path: Option<&str>) -> HttpRequest {
    let body = match path {
        Some(path) => json!({ "path": path }),
        None => json!({}),
    };
    json_request("POST", QUALITY_PAGE_CLEAR_PATH, body)
}

/// `POST /api/v1/quality/page/remove`: `{"all":true}` or `{"paths":[...]}`.
#[must_use]
pub fn quality_page_remove_request(paths: &[String], all: bool) -> HttpRequest {
    let body = if all {
        json!({ "all": true })
    } else {
        json!({ "paths": paths })
    };
    json_request("POST", QUALITY_PAGE_REMOVE_PATH, body)
}

/// Apply a successful server remove action to the saved-config baseline.
///
/// The server remove route mutates `config.candidates` (and evaluation files) without a
/// config PUT; the client's saved baseline must apply the same removal so a later config
/// identical to a pre-remove baseline is still sent instead of being skipped.
#[must_use]
pub fn remove_candidates_from_config(
    baseline: Option<&Value>,
    paths: &[String],
    all: bool,
) -> Option<Value> {
    let mut baseline = baseline?.clone();
    let Value::Object(object) = &mut baseline else {
        return Some(baseline);
    };
    let Some(Value::Array(candidates)) = object.get_mut("candidates") else {
        return Some(baseline);
    };
    if all {
        candidates.clear();
    } else {
        candidates.retain(|candidate| {
            candidate
                .as_str()
                .is_none_or(|path| !paths.iter().any(|removed| removed == path))
        });
    }
    Some(baseline)
}

/// Build the `BitrateRequest` body.
#[must_use]
pub fn bitrate_body(
    files: &[BitrateRequestFile],
    precision: BitratePrecision,
    view: BitrateView,
) -> Value {
    let precision = match precision {
        BitratePrecision::PerSecond => "per_second",
        BitratePrecision::PerFrame => "per_frame",
        BitratePrecision::PerKeyframe => "per_keyframe",
    };
    let view = match view {
        BitrateView::Both => "both",
        BitrateView::VideoOnly => "video_only",
        BitrateView::AudioOnly => "audio_only",
    };
    json!({
        "files": files
            .iter()
            .map(|file| json!({
                "path": file.path.to_string_lossy(),
                "selection": file.selection,
            }))
            .collect::<Vec<_>>(),
        "precision": precision,
        "view": view,
    })
}

/// Build the `WhisperRequest` body from core [`WhisperOptions`].
#[must_use]
pub fn whisper_body(options: &WhisperOptions) -> Value {
    let gpu = match options.gpu {
        WhisperGpu::Auto => json!("auto"),
        WhisperGpu::Disabled => json!("disabled"),
        WhisperGpu::Enabled { device } => json!({ "enabled": { "device": device } }),
    };
    let mut object = Map::new();
    object.insert(
        "input".to_owned(),
        json!(options.input.to_string_lossy().into_owned()),
    );
    if let Some(audio_stream) = options.audio_stream {
        object.insert("audio_stream".to_owned(), json!(audio_stream));
    }
    object.insert(
        "model".to_owned(),
        json!(options.model.to_string_lossy().into_owned()),
    );
    object.insert("language".to_owned(), json!(options.language.as_arg()));
    object.insert("translate".to_owned(), json!(options.translate));
    object.insert("queue".to_owned(), json!(options.queue));
    object.insert("gpu".to_owned(), gpu);
    object.insert(
        "destination".to_owned(),
        json!(options.destination.to_string_lossy().into_owned()),
    );
    object.insert("format".to_owned(), json!(options.format.as_arg()));
    object.insert("max_len".to_owned(), json!(options.max_len));
    if let Some(vad_model) = &options.vad_model {
        object.insert(
            "vad_model".to_owned(),
            json!(vad_model.to_string_lossy().into_owned()),
        );
    }
    if let Some(value) = options.vad_threshold {
        object.insert("vad_threshold".to_owned(), json!(value));
    }
    if let Some(value) = options.vad_min_speech_duration {
        object.insert("vad_min_speech_duration".to_owned(), json!(value));
    }
    if let Some(value) = options.vad_min_silence_duration {
        object.insert("vad_min_silence_duration".to_owned(), json!(value));
    }
    Value::Object(object)
}

/// Quality request body metrics for a job (helper for tests/UI).
#[must_use]
pub fn job_metric_labels(job: &QualityJob) -> Vec<&'static str> {
    job.metrics.iter().map(|metric| metric.as_str()).collect()
}

// ---------------------------------------------------------------------------
// Extract targets reconstructed from planned commands (`start_extract`)
// ---------------------------------------------------------------------------

/// Parse the stream global index from `-map 0:<index>` or the attachment type
/// index from `-dump_attachment:t:<index>`.
fn parse_extract_mapping(argv: &[String]) -> Option<ExtractMapping> {
    let mut index = 0usize;
    while index < argv.len() {
        let arg = &argv[index];
        if arg == "-map"
            && let Some(value) = argv.get(index + 1)
            && let Some(global) = value.strip_prefix("0:")
            && let Ok(global) = global.trim().parse::<usize>()
        {
            return Some(ExtractMapping::Stream(global));
        }
        if let Some(type_index) = arg.strip_prefix("-dump_attachment:t:")
            && let Ok(type_index) = type_index.trim().parse::<usize>()
        {
            return Some(ExtractMapping::Attachment(type_index));
        }
        index += 1;
    }
    None
}

enum ExtractMapping {
    Stream(usize),
    Attachment(usize),
}

/// Reconstruct an `ExtractRequest` from the page's local extract commands and
/// cached media info (used by `ToolsHost::start_extract` on the Web).
///
/// Returns `(output_dir, targets)`: the output directory is the parent of the
/// first command output (empty = source directory), targets are derived from
/// the `-map 0:<index>` / `-dump_attachment:t:<index>` arguments.
///
/// # Errors
/// Returns a Chinese message when a command cannot be mapped to a media
/// stream or no command output directory can be derived.
pub fn extract_request_from_commands(
    commands: &[ToolCommand],
    media: &MediaInfo,
) -> Result<(String, Vec<ExtractTarget>), String> {
    if commands.is_empty() {
        return Err("没有可执行的抽流命令".to_owned());
    }
    let mut targets = Vec::with_capacity(commands.len());
    for command in commands {
        let Some(mapping) = parse_extract_mapping(&command.argv) else {
            return Err("无法从抽流命令解析要提取的媒体流".to_owned());
        };
        let target = match mapping {
            ExtractMapping::Stream(global) => ExtractTarget::from_media(media, global)
                .ok_or_else(|| format!("流 #{global} 不存在"))?,
            ExtractMapping::Attachment(type_index) => {
                let stream = media
                    .attachment_streams()
                    .nth(type_index)
                    .cloned()
                    .ok_or_else(|| format!("附件流 #{type_index} 不存在"))?;
                ExtractTarget { stream, type_index }
            }
        };
        targets.push(target);
    }
    let output_dir = commands
        .iter()
        .filter_map(|command| command.output.as_deref())
        .filter_map(Path::parent)
        .find(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((output_dir, targets))
}

// ---------------------------------------------------------------------------
// Run trackers (poll DTO -> UI state actions)
// ---------------------------------------------------------------------------

/// UI mutation actions for the extract run state.
#[derive(Debug, Clone, PartialEq)]
pub enum ExtractAction {
    /// Progress update (`current` = output name when changed).
    Progress {
        /// Stream index being processed (0-based).
        index: usize,
        /// Current output name (when changed).
        current: Option<String>,
        /// Total progress percent.
        percent: f64,
    },
    /// Failed with a Chinese message.
    Fail(String),
    /// Finished (`cancelled=true` = user cancelled).
    Finish {
        /// Whether the run was cancelled.
        cancelled: bool,
    },
}

/// Tracks one extract run from `GET /tools/runs/{id}`.
#[derive(Debug, Default)]
pub struct ExtractTracker {
    total: usize,
    started: bool,
    last_index: Option<usize>,
    last_message: String,
    last_percent: f64,
    finished: bool,
    cancelled: bool,
}

impl ExtractTracker {
    /// Reset for a new run with `total` targets.
    pub fn begin(&mut self, total: usize) {
        *self = Self {
            total,
            started: true,
            ..Self::default()
        };
    }

    /// Apply one run status; returns the UI state actions.
    pub fn on_status<A>(&mut self, status: &ToolRunStatus<A>) -> Vec<ExtractAction> {
        let mut actions = Vec::new();
        if self.finished || !self.started {
            return actions;
        }
        match status.state {
            RunState::Running => {
                let percent = status
                    .percent
                    .unwrap_or(self.last_percent)
                    .clamp(0.0, 100.0);
                let message = status.message.clone().unwrap_or_default();
                let index = if self.total == 0 {
                    0
                } else {
                    ((percent / 100.0 * self.total as f64).floor() as usize)
                        .min(self.total.saturating_sub(1))
                };
                let index_changed = self.last_index != Some(index);
                let message_changed = !message.is_empty() && message != self.last_message;
                let percent_changed = (percent - self.last_percent).abs() > f64::EPSILON;
                if index_changed || message_changed || percent_changed {
                    self.last_index = Some(index);
                    if message_changed {
                        self.last_message = message.clone();
                    }
                    self.last_percent = percent;
                    actions.push(ExtractAction::Progress {
                        index,
                        current: message_changed.then_some(message),
                        percent,
                    });
                }
            }
            RunState::Completed => {
                self.finished = true;
                actions.push(ExtractAction::Finish { cancelled: false });
            }
            RunState::Failed => {
                self.finished = true;
                let error = status
                    .error
                    .clone()
                    .unwrap_or_else(|| "抽流失败".to_owned());
                actions.push(ExtractAction::Fail(error));
            }
            RunState::Cancelled => {
                self.finished = true;
                self.cancelled = true;
                actions.push(ExtractAction::Finish { cancelled: true });
            }
        }
        actions
    }

    /// `DELETE /tools/runs/{id}` accepted (`204`): mark the UI run cancelled.
    pub fn on_cancel_accepted(&mut self) -> Vec<ExtractAction> {
        if self.finished || !self.started {
            return Vec::new();
        }
        self.finished = true;
        self.cancelled = true;
        vec![ExtractAction::Finish { cancelled: true }]
    }

    /// Whether the run reached a terminal state (polling may stop).
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.finished
    }

    /// Whether the run was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

/// Server error/stop category for one bitrate file (`error_kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateFileErrorKind {
    /// File analysis failed.
    Failed,
    /// User stopped the run.
    Stopped,
}

/// Terminal per-file bitrate summary returned by `GET /tools/runs/{id}`
/// (mirrors the service `ToolBitrateAnalysisSummary`; points are not included).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BitrateAnalysisSummary {
    /// Average bitrate (kbit/s).
    pub avg_kbps: f64,
    /// Minimum bitrate (kbit/s).
    pub min_kbps: f64,
    /// Maximum bitrate (kbit/s).
    pub max_kbps: f64,
    /// Analyzed duration (seconds).
    pub duration: f64,
    /// Whether the media has a video stream.
    pub has_video: bool,
    /// Whether the media has an audio stream.
    pub has_audio: bool,
    /// Total number of sampling points (pages hold the actual points).
    pub point_count: usize,
}

impl BitrateAnalysisSummary {
    /// Rebuild the complete analysis with the fetched points.
    #[must_use]
    pub fn into_analysis(self, points: Vec<BitratePoint>) -> BitrateAnalysis {
        BitrateAnalysis {
            points,
            avg_kbps: self.avg_kbps,
            min_kbps: self.min_kbps,
            max_kbps: self.max_kbps,
            duration: self.duration,
            has_video: self.has_video,
            has_audio: self.has_audio,
        }
    }
}

/// One per-file bitrate result from the terminal `/tools/runs/{id}` DTO.
#[derive(Debug, Clone, PartialEq)]
pub struct BitrateFileResult<A = BitrateAnalysis> {
    /// Index in the requested file list.
    pub index: usize,
    /// Selected streams text.
    pub selected: String,
    /// Available streams text.
    pub available: String,
    /// Media duration (seconds).
    pub duration: f64,
    /// Per-file numeric result (summary when parsed; complete analysis when
    /// assembled for the tracker).
    pub analysis: Option<A>,
    /// Per-file error/stop text.
    pub error: Option<String>,
    /// Per-file error/stop category.
    pub error_kind: Option<BitrateFileErrorKind>,
}

/// Bitrate per-file result set (`ToolRunStatus.bitrate`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BitrateRunResult<A = BitrateAnalysis> {
    /// Per-file results (same order as the requested files).
    pub files: Vec<BitrateFileResult<A>>,
}

/// One page of bitrate points from
/// `GET /api/v1/tools/runs/{run_id}/bitrate/files/{index}/points`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BitratePointsPage {
    /// Page starting offset (in points).
    pub offset: usize,
    /// Effective page size returned by the server.
    pub limit: usize,
    /// Complete point count for this file.
    pub total: usize,
    /// Points in this page.
    pub points: Vec<BitratePoint>,
}

/// Parse a bitrate points page response body.
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_bitrate_points_page(text: &str) -> Result<BitratePointsPage, String> {
    serde_json::from_str(text).map_err(|error| format!("比特率分页解析失败：{error}"))
}

/// Pure assembler for one file's terminal summary and its paged points.
///
/// The caller requests the next offset with [`Self::next_offset`], feeds each
/// response to [`Self::push_page`], and stops once [`Self::is_complete`] is
/// true. Validation covers the response offset/total/limit/length, short and
/// empty pages, and an upper bound on the number of pages (loop protection).
#[derive(Debug, Clone)]
pub struct BitrateResultAssembler {
    summary: BitrateAnalysisSummary,
    points: Vec<BitratePoint>,
    next_offset: usize,
    pages: usize,
    min_limit: usize,
    complete: bool,
}

impl BitrateResultAssembler {
    /// Start assembling the points for `summary`.
    ///
    /// # Errors
    /// Returns the shared single-file limit error when the summary's
    /// `point_count` exceeds [`MAX_POINTS_PER_FILE`]; no page should be
    /// requested in that case.
    pub fn new(summary: BitrateAnalysisSummary) -> Result<Self, String> {
        if summary.point_count > MAX_POINTS_PER_FILE {
            return Err(ToolError::BitratePointLimitExceeded {
                scope: "单文件",
                limit: MAX_POINTS_PER_FILE,
                points: summary.point_count,
            }
            .to_string());
        }
        let complete = summary.point_count == 0;
        Ok(Self {
            summary,
            points: Vec::new(),
            next_offset: 0,
            pages: 0,
            min_limit: usize::MAX,
            complete,
        })
    }

    /// Whether all points have been collected (0-point files are immediately
    /// complete and need no request).
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Offset to request for the next page.
    #[must_use]
    pub fn next_offset(&self) -> usize {
        self.next_offset
    }

    /// Apply one page response after validating it against the summary.
    ///
    /// # Errors
    /// Returns a Chinese protocol/validation error for mismatched offsets or
    /// totals, invalid limits, pages longer than the limit, empty pages before
    /// `total`, or too many pages.
    pub fn push_page(&mut self, page: BitratePointsPage) -> Result<(), String> {
        if page.total != self.summary.point_count {
            return Err(format!(
                "比特率分页 total（{}）与摘要 point_count（{}）不一致",
                page.total, self.summary.point_count
            ));
        }
        if page.limit == 0 || page.limit > BITRATE_POINTS_PAGE_LIMIT_MAX {
            return Err(format!(
                "比特率分页 limit 非法（{}，允许 1..={BITRATE_POINTS_PAGE_LIMIT_MAX}）",
                page.limit
            ));
        }
        if page.points.len() > page.limit {
            return Err(format!(
                "比特率分页点数超过 limit（{} > {}）",
                page.points.len(),
                page.limit
            ));
        }
        if page.offset != self.next_offset {
            return Err(format!(
                "比特率分页 offset 不连续（期望 {}，收到 {}）",
                self.next_offset, page.offset
            ));
        }
        if page.offset > self.summary.point_count {
            return Err(format!(
                "比特率分页 offset 越界（{} > {}）",
                page.offset, self.summary.point_count
            ));
        }
        if page.points.is_empty() {
            if page.offset != self.summary.point_count {
                return Err(format!(
                    "比特率分页返回空页但尚未到达 total（offset {}，total {}）",
                    page.offset, self.summary.point_count
                ));
            }
            self.complete = true;
            return Ok(());
        }
        if page.offset.saturating_add(page.points.len()) > self.summary.point_count {
            return Err(format!(
                "比特率分页返回点数超过 total（{}+{} > {}）",
                page.offset,
                page.points.len(),
                self.summary.point_count
            ));
        }
        self.pages = self.pages.saturating_add(1);
        self.min_limit = self.min_limit.min(page.limit);
        let allowed_pages = self
            .summary
            .point_count
            .div_ceil(self.min_limit)
            .saturating_add(1);
        if self.pages > allowed_pages {
            return Err(format!(
                "比特率分页页数超过上限（{} > {}），疑似循环响应",
                self.pages, allowed_pages
            ));
        }
        self.next_offset = self.next_offset.saturating_add(page.points.len());
        self.points.extend(page.points);
        if self.next_offset == self.summary.point_count {
            self.complete = true;
        }
        Ok(())
    }

    /// Finish assembly and rebuild the complete [`BitrateAnalysis`].
    ///
    /// # Errors
    /// Returns a Chinese error when not all points were collected.
    pub fn finish(self) -> Result<BitrateAnalysis, String> {
        if !self.complete || self.points.len() != self.summary.point_count {
            return Err(format!(
                "比特率分页未取完（已取 {} / {}）",
                self.points.len(),
                self.summary.point_count
            ));
        }
        Ok(self.summary.into_analysis(self.points))
    }
}

/// Per-file point budgets (client-side defense against an over-budget
/// summary): returns the shared limit error text without requesting points.
#[must_use]
pub fn bitrate_run_budget_error(
    files: &[BitrateFileResult<BitrateAnalysisSummary>],
) -> Option<String> {
    let mut total = 0usize;
    for file in files {
        let Some(summary) = file.analysis.as_ref() else {
            continue;
        };
        if summary.point_count > MAX_POINTS_PER_FILE {
            return Some(
                ToolError::BitratePointLimitExceeded {
                    scope: "单文件",
                    limit: MAX_POINTS_PER_FILE,
                    points: summary.point_count,
                }
                .to_string(),
            );
        }
        total = total.saturating_add(summary.point_count);
        if total > MAX_POINTS_PER_RUN {
            return Some(
                ToolError::BitratePointLimitExceeded {
                    scope: "本轮",
                    limit: MAX_POINTS_PER_RUN,
                    points: total,
                }
                .to_string(),
            );
        }
    }
    None
}

/// Whether a paged bitrate result fetch may continue (session still active
/// and the run generation still current).
#[must_use]
pub fn bitrate_fetch_allowed(is_authenticated: bool, generation_current: bool) -> bool {
    is_authenticated && generation_current
}

/// Fetch outcome for one terminal bitrate status: successfully assembled full
/// analyses and per-file retrieval errors, keyed by file index.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BitrateRetrievalOutcome {
    /// Complete analyses for successfully assembled files.
    pub analyses: BTreeMap<usize, BitrateAnalysis>,
    /// Per-file retrieval/protocol errors (without the global prefix).
    pub errors: BTreeMap<usize, String>,
}

impl BitrateRetrievalOutcome {
    /// Global client-side error when at least one file failed to retrieve.
    #[must_use]
    pub fn failure_message(&self) -> Option<String> {
        if self.errors.is_empty() {
            return None;
        }
        let mut messages: Vec<&str> = Vec::new();
        for message in self.errors.values() {
            if !messages.contains(&message.as_str()) {
                messages.push(message);
            }
        }
        Some(format!(
            "{BITRATE_RESULT_FETCH_ERROR_PREFIX}{}",
            messages.join("；")
        ))
    }
}

impl ToolRunStatus<BitrateAnalysisSummary> {
    /// Build the complete tracker status from the parsed summary status and
    /// the fetched point pages.
    ///
    /// Files with an assembled analysis keep it; files whose pages failed get
    /// their per-file error and the whole run is synthesized as `Failed` with
    /// the global `获取比特率结果失败：…` message. Running responses never
    /// carry bitrate data, so a non-terminal status drops a stray `bitrate`.
    #[must_use]
    pub fn assemble_bitrate_results(&self, outcome: BitrateRetrievalOutcome) -> ToolRunStatus {
        let bitrate = if self.state.is_terminal() {
            self.bitrate.as_ref().map(|result| BitrateRunResult {
                files: result
                    .files
                    .iter()
                    .map(|file| {
                        let analysis = match file.analysis.as_ref() {
                            None => None,
                            Some(_) => {
                                if let Some(full) = outcome.analyses.get(&file.index) {
                                    Some(full.clone())
                                } else {
                                    let message =
                                        outcome.errors.get(&file.index).cloned().unwrap_or_else(
                                            || format!("未取回文件 {} 的采样点", file.index),
                                        );
                                    return BitrateFileResult {
                                        index: file.index,
                                        selected: file.selected.clone(),
                                        available: file.available.clone(),
                                        duration: file.duration,
                                        analysis: None,
                                        error: Some(message),
                                        error_kind: Some(BitrateFileErrorKind::Failed),
                                    };
                                }
                            }
                        };
                        BitrateFileResult {
                            index: file.index,
                            selected: file.selected.clone(),
                            available: file.available.clone(),
                            duration: file.duration,
                            analysis,
                            error: file.error.clone(),
                            error_kind: file.error_kind,
                        }
                    })
                    .collect(),
            })
        } else {
            None
        };
        let failure = outcome.failure_message();
        ToolRunStatus {
            id: self.id.clone(),
            tool: self.tool,
            state: if failure.is_some() {
                RunState::Failed
            } else {
                self.state
            },
            percent: self.percent,
            message: self.message.clone(),
            outputs: self.outputs.clone(),
            error: failure.or_else(|| self.error.clone()),
            bitrate,
        }
    }
}

/// UI mutation actions for the bitrate run state.
#[derive(Debug, Clone, PartialEq)]
pub enum BitrateAction {
    /// A file started being analyzed.
    BeginFile(usize),
    /// Selected/available streams and media duration for a file.
    SetStreams {
        /// File index.
        index: usize,
        /// Selected streams text.
        selected: String,
        /// Available streams text.
        available: String,
        /// Media duration (seconds).
        duration: f64,
    },
    /// A file finished with real numeric analysis.
    SetResult {
        /// File index.
        index: usize,
        /// Parsed analysis result.
        analysis: BitrateAnalysis,
    },
    /// A file failed or was stopped.
    SetError {
        /// File index.
        index: usize,
        /// Failure/stop category.
        kind: BitrateFileErrorKind,
        /// Chinese error/stop text.
        error: String,
    },
    /// The whole run failed.
    FailAll(String),
    /// Finished (`cancelled=true` = user stopped).
    Finish {
        /// Whether the run was stopped.
        cancelled: bool,
    },
}

/// Error for a terminal bitrate run whose DTO has no per-file result
/// (Completed/Cancelled are treated identically).
pub const BITRATE_RESULT_MISSING_ERROR: &str = "服务端未返回比特率结果";

/// Tracks one bitrate run from `GET /tools/runs/{id}`.
#[derive(Debug, Default)]
pub struct BitrateTracker {
    files: Vec<String>,
    current: Option<usize>,
    started: bool,
    finished: bool,
    cancelled: bool,
}

impl BitrateTracker {
    /// Reset for a new run with the requested file paths.
    pub fn begin(&mut self, files: &[String]) {
        *self = Self {
            files: files.to_vec(),
            started: true,
            ..Self::default()
        };
    }

    /// Apply one run status; returns the UI state actions.
    pub fn on_status(&mut self, status: &ToolRunStatus) -> Vec<BitrateAction> {
        let mut actions = Vec::new();
        if self.finished || !self.started {
            return actions;
        }
        if let Some(result) = status.bitrate.as_ref() {
            actions.extend(self.result_actions(result));
        }
        match status.state {
            RunState::Running => {
                if let Some(message) = status.message.as_deref()
                    && let Some(index) = self.files.iter().position(|path| path == message.trim())
                    && self.current != Some(index)
                {
                    self.current = Some(index);
                    actions.push(BitrateAction::BeginFile(index));
                }
            }
            RunState::Completed => {
                self.finished = true;
                if !status
                    .bitrate
                    .as_ref()
                    .is_some_and(|result| !result.files.is_empty())
                {
                    actions.push(BitrateAction::FailAll(
                        BITRATE_RESULT_MISSING_ERROR.to_owned(),
                    ));
                    return actions;
                }
                actions.push(BitrateAction::Finish { cancelled: false });
            }
            RunState::Failed => {
                self.finished = true;
                actions.push(BitrateAction::FailAll(
                    status
                        .error
                        .clone()
                        .unwrap_or_else(|| "比特率分析失败".to_owned()),
                ));
            }
            RunState::Cancelled => {
                self.finished = true;
                if !status
                    .bitrate
                    .as_ref()
                    .is_some_and(|result| !result.files.is_empty())
                {
                    actions.push(BitrateAction::FailAll(
                        BITRATE_RESULT_MISSING_ERROR.to_owned(),
                    ));
                    return actions;
                }
                self.cancelled = true;
                actions.push(BitrateAction::Finish { cancelled: true });
            }
        }
        actions
    }

    fn result_actions(&self, result: &BitrateRunResult) -> Vec<BitrateAction> {
        let mut actions = Vec::new();
        for file in &result.files {
            if file.index >= self.files.len() {
                continue;
            }
            if !file.selected.is_empty() || !file.available.is_empty() || file.duration > 0.0 {
                actions.push(BitrateAction::SetStreams {
                    index: file.index,
                    selected: file.selected.clone(),
                    available: file.available.clone(),
                    duration: file.duration,
                });
            }
            if let Some(analysis) = &file.analysis {
                actions.push(BitrateAction::SetResult {
                    index: file.index,
                    analysis: analysis.clone(),
                });
            }
            if let Some(error) = &file.error {
                actions.push(BitrateAction::SetError {
                    index: file.index,
                    kind: file.error_kind.unwrap_or(BitrateFileErrorKind::Failed),
                    error: error.clone(),
                });
            }
        }
        actions
    }

    /// `DELETE /tools/runs/{id}` accepted: mark the analysis stopped.
    pub fn on_cancel_accepted(&mut self) -> Vec<BitrateAction> {
        if self.finished || !self.started {
            return Vec::new();
        }
        self.finished = true;
        self.cancelled = true;
        vec![BitrateAction::Finish { cancelled: true }]
    }

    /// Whether the run reached a terminal state.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.finished
    }

    /// Whether the run was stopped.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

/// Session end (logout/401): stop tracking an in-flight bitrate run.
///
/// Waiting/Reading files are marked Failed with [`BITRATE_SESSION_END_MESSAGE`]
/// and the tracker is reset so late poll responses are ignored. Returns
/// whether an active run was dropped. The caller bumps the generation and
/// clears the run id.
pub fn abort_bitrate_tracking(tracker: &mut BitrateTracker, state: &BitrateRunState) -> bool {
    if !tracker.is_terminal() && state.snapshot().running {
        state.fail_all(BITRATE_SESSION_END_MESSAGE);
        *tracker = BitrateTracker::default();
        true
    } else {
        false
    }
}

/// One planned quality cell (candidate × metric).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityCellPlan {
    /// Candidate file path (as sent in the request).
    pub path: String,
    /// Metric.
    pub metric: QualityMetric,
    /// Pre-failed reason from the local plan (no command is run).
    pub prefailed: Option<String>,
}

/// Plan the quality cells from the page's planned commands.
#[must_use]
pub fn quality_cell_plans(commands: &[QualityCommand]) -> Vec<QualityCellPlan> {
    commands
        .iter()
        .map(|command| QualityCellPlan {
            path: command.candidate.to_string_lossy().into_owned(),
            metric: command.metric,
            prefailed: command.prefailed.clone(),
        })
        .collect()
}

/// UI mutation actions for the quality run state.
#[derive(Debug, Clone, PartialEq)]
pub enum QualityAction {
    /// A metric cell started.
    BeginMetric {
        /// Candidate path.
        path: String,
        /// Metric.
        metric: QualityMetric,
    },
    /// A metric cell finished with a summary value (from a legacy `notice` SSE event).
    FinishMetric {
        /// Candidate path.
        path: String,
        /// Metric.
        metric: QualityMetric,
        /// Summary value.
        summary: f64,
    },
    /// A metric cell finished with a structured result (2SE/抽样帧数/首帧号/模型等).
    FinishMetricDetailed {
        /// Parsed structured notice.
        notice: QualityNotice,
    },
    /// Cells without any result failed.
    FailCells {
        /// Cells to mark failed.
        cells: Vec<(String, QualityMetric)>,
        /// Chinese error text.
        error: String,
    },
    /// Finished the run.
    Finish {
        /// Whether the run was cancelled.
        cancelled: bool,
        /// Whole-run failure text.
        error: Option<String>,
    },
}

/// Parsed quality result `notice` SSE text (structured or legacy).
#[derive(Debug, Clone, PartialEq)]
pub struct QualityNotice {
    /// Metric.
    pub metric: QualityMetric,
    /// Candidate path.
    pub candidate: String,
    /// Summary value.
    pub summary: f64,
    /// 2 倍标准误（抽样估计时；全量时为 `None`）。
    pub error: Option<f64>,
    /// 是否为抽样估计值。
    pub sampled: bool,
    /// 参与计分帧数。
    pub processed_frames: u32,
    /// 有效评测区间总帧数。
    pub total_frames: u32,
    /// 帧间隔（VMAF Subsample / 抽样时 1）。
    pub frame_step: u32,
    /// 原始首帧号（有效区间起点在时间轴上的帧号）。
    pub first_frame: u32,
    /// 评测起始秒数。
    pub start_seconds: f64,
    /// 实际使用的 VMAF 模型名（手动模型时）。
    pub actual_model: Option<String>,
}

fn notice_metric(label: &str) -> Option<QualityMetric> {
    match label.trim() {
        "PSNR" => Some(QualityMetric::Psnr),
        "SSIM" => Some(QualityMetric::Ssim),
        "VMAF" => Some(QualityMetric::Vmaf),
        "XPSNR" => Some(QualityMetric::Xpsnr),
        _ => None,
    }
}

/// Parse the legacy service `notice` text
/// `质量评测完成（<metric>，候选 <path>）：<summary>`.
#[must_use]
pub fn parse_quality_notice(text: &str) -> Option<QualityNotice> {
    let rest = text.strip_prefix("质量评测完成（")?;
    let (metric_label, rest) = rest.split_once("，候选 ")?;
    let (candidate, value) = rest.split_once("）：")?;
    let metric = notice_metric(metric_label)?;
    let summary: f64 = value.trim().parse().ok()?;
    if summary.is_nan() {
        return None;
    }
    Some(QualityNotice {
        metric,
        candidate: candidate.trim().to_owned(),
        summary,
        error: None,
        sampled: false,
        processed_frames: 0,
        total_frames: 0,
        frame_step: 1,
        first_frame: 0,
        start_seconds: 0.0,
        actual_model: None,
    })
}

/// Parse the structured service `notice` text
/// `质量评测结果（<metric>，候选 <path>）：<json>`（含 ±2SE/抽样帧数/首帧号/模型）。
#[must_use]
pub fn parse_quality_result_notice(text: &str) -> Option<QualityNotice> {
    let rest = text.strip_prefix("质量评测结果（")?;
    let (metric_label, rest) = rest.split_once("，候选 ")?;
    let (candidate, payload) = rest.split_once("）：")?;
    let metric = notice_metric(metric_label)?;
    let value: Value = serde_json::from_str(payload.trim()).ok()?;
    let summary = match value.get("summary")? {
        Value::Number(number) => number.as_f64().filter(|value| !value.is_nan())?,
        Value::String(text) if text == "Infinity" => f64::INFINITY,
        Value::String(text) if text == "-Infinity" => f64::NEG_INFINITY,
        _ => return None,
    };
    Some(QualityNotice {
        metric,
        candidate: candidate.trim().to_owned(),
        summary,
        error: value
            .get("error")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite()),
        sampled: value
            .get("sampled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        processed_frames: value
            .get("processed_frames")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0),
        total_frames: value
            .get("total_frames")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0),
        frame_step: value
            .get("frame_step")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .unwrap_or(1),
        first_frame: value
            .get("first_frame")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(0),
        start_seconds: value
            .get("start_seconds")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(0.0),
        actual_model: value
            .get("actual_model")
            .and_then(Value::as_str)
            .filter(|model| !model.trim().is_empty())
            .map(str::to_owned),
    })
}

/// Tracks one quality run (cells, progress, result notices) on the Web.
#[derive(Debug, Default)]
pub struct QualityTracker {
    cells: Vec<QualityCellPlan>,
    resolved: Vec<(String, QualityMetric)>,
    current: Option<(String, QualityMetric)>,
    finished: bool,
    cancelled: bool,
}

impl QualityTracker {
    /// Create a tracker for the planned cells.
    #[must_use]
    pub fn new(cells: Vec<QualityCellPlan>) -> Self {
        Self {
            cells,
            ..Self::default()
        }
    }

    /// Attach to a run restored from the persisted page view (refresh with an active run).
    ///
    /// The cell plans are reconstructed from the restored snapshot (`files × metrics`);
    /// cells that already hold a terminal result (`Done`/`Failed`/`Cancelled`) are marked
    /// resolved so late notices/failure handling never overwrite restored results, and the
    /// tracker keeps polling the existing run instead of treating it as stale/cancelled.
    #[must_use]
    pub fn attach(snapshot: &QualityRunSnapshot) -> Self {
        let mut cells = Vec::new();
        let mut resolved = Vec::new();
        for file in &snapshot.files {
            for metric in &snapshot.metrics {
                cells.push(QualityCellPlan {
                    path: file.path.clone(),
                    metric: *metric,
                    prefailed: None,
                });
                let cell = &file.cells[metric_index(*metric)];
                if !matches!(
                    cell.state,
                    QualityCellState::Waiting | QualityCellState::Running
                ) {
                    resolved.push((file.path.clone(), *metric));
                }
            }
        }
        Self {
            cells,
            resolved,
            current: None,
            finished: snapshot.finished,
            cancelled: snapshot.cancelled,
        }
    }

    /// Planned cells.
    #[must_use]
    pub fn cells(&self) -> &[QualityCellPlan] {
        &self.cells
    }

    fn metric_from_label(label: &str) -> Option<QualityMetric> {
        match label.trim() {
            "PSNR" => Some(QualityMetric::Psnr),
            "SSIM" => Some(QualityMetric::Ssim),
            "VMAF" => Some(QualityMetric::Vmaf),
            "XPSNR" => Some(QualityMetric::Xpsnr),
            _ => None,
        }
    }

    /// Apply one run status; returns the UI state actions.
    pub fn on_status<A>(&mut self, status: &ToolRunStatus<A>) -> Vec<QualityAction> {
        let mut actions = Vec::new();
        if self.finished {
            return actions;
        }
        match status.state {
            RunState::Running => {
                if let Some(message) = status.message.as_deref()
                    && !message.starts_with("质量评测：")
                    && let Some((label, path)) = message.split_once('：')
                    && let Some(metric) = Self::metric_from_label(label)
                {
                    let path = path.trim().to_owned();
                    let current = (path, metric);
                    if self.current.as_ref() != Some(&current)
                        && self
                            .cells
                            .iter()
                            .any(|cell| cell.path == current.0 && cell.metric == current.1)
                    {
                        self.current = Some(current.clone());
                        actions.push(QualityAction::BeginMetric {
                            path: current.0,
                            metric: current.1,
                        });
                    }
                }
            }
            RunState::Completed => {
                self.finished = true;
                // Per-metric results arrive asynchronously through `notice`
                // SSE events; `QualityRunState::finish` marks any still
                // unresolved selected cell as failed. A late notice may still
                // fill in the summary afterwards.
                actions.push(QualityAction::Finish {
                    cancelled: false,
                    error: None,
                });
            }
            RunState::Failed => {
                self.finished = true;
                let error = status
                    .error
                    .clone()
                    .unwrap_or_else(|| "质量评测失败".to_owned());
                let unresolved: Vec<(String, QualityMetric)> = self
                    .cells
                    .iter()
                    .filter(|cell| cell.prefailed.is_none())
                    .filter(|cell| {
                        !self
                            .resolved
                            .iter()
                            .any(|(path, metric)| path == &cell.path && *metric == cell.metric)
                    })
                    .map(|cell| (cell.path.clone(), cell.metric))
                    .collect();
                if !unresolved.is_empty() {
                    actions.push(QualityAction::FailCells {
                        cells: unresolved,
                        error: error.clone(),
                    });
                }
                actions.push(QualityAction::Finish {
                    cancelled: false,
                    error: Some(error),
                });
            }
            RunState::Cancelled => {
                self.finished = true;
                self.cancelled = true;
                actions.push(QualityAction::Finish {
                    cancelled: true,
                    error: None,
                });
            }
        }
        actions
    }

    /// Apply a quality result from an SSE `notice` event text.
    pub fn on_notice(&mut self, text: &str) -> Option<QualityAction> {
        // Notices may arrive just after the run reached its terminal state
        // (SSE vs. poll race): still map them so summaries are not lost.
        // Structured notice（含 ±2SE/抽样帧数）优先；旧纯数值通知继续兼容。
        let (notice, structured) = if let Some(notice) = parse_quality_result_notice(text) {
            (notice, true)
        } else {
            (parse_quality_notice(text)?, false)
        };
        if !self
            .cells
            .iter()
            .any(|cell| cell.path == notice.candidate && cell.metric == notice.metric)
        {
            return None;
        }
        if self
            .resolved
            .iter()
            .any(|(path, metric)| path == &notice.candidate && *metric == notice.metric)
        {
            return None;
        }
        self.resolved
            .push((notice.candidate.clone(), notice.metric));
        if structured {
            Some(QualityAction::FinishMetricDetailed { notice })
        } else {
            Some(QualityAction::FinishMetric {
                path: notice.candidate,
                metric: notice.metric,
                summary: notice.summary,
            })
        }
    }

    /// `DELETE /tools/runs/{id}` accepted: mark the evaluation cancelled.
    pub fn on_cancel_accepted(&mut self) -> Vec<QualityAction> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.cancelled = true;
        vec![QualityAction::Finish {
            cancelled: true,
            error: None,
        }]
    }

    /// Whether the run reached a terminal state.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.finished
    }

    /// Whether the run was cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

// ---------------------------------------------------------------------------
// Quality page persistence (`GET/PUT/POST /api/v1/quality/page*`)
// ---------------------------------------------------------------------------

/// Parsed `blocked` state from `GET /api/v1/quality/page`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityPageBlockedInfo {
    /// `corrupt` / `invalid` / `version_newer`.
    pub reason: String,
    /// Chinese message shown to the user.
    pub message: String,
}

/// Parsed `GET /api/v1/quality/page` view (normalized server document + run metadata).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QualityPageView {
    /// Normalized v4 document (or `None` when empty/blocked).
    pub document: Option<Value>,
    /// Currently active quality run id (used to attach polling after a refresh).
    pub active_run_id: Option<String>,
    /// Run id that produced the current evaluation (terminal read-back validation).
    pub evaluation_run_id: Option<String>,
    /// Blocked state (corrupt/invalid/version newer).
    pub blocked: Option<QualityPageBlockedInfo>,
}

#[derive(Debug, Deserialize, Default)]
struct QualityPageViewDto {
    #[serde(default)]
    document: Option<Value>,
    #[serde(default)]
    active_run_id: Option<String>,
    #[serde(default)]
    evaluation_run_id: Option<String>,
    #[serde(default)]
    blocked: Option<QualityPageBlockedDto>,
}

#[derive(Debug, Deserialize, Default)]
struct QualityPageBlockedDto {
    #[serde(default)]
    reason: String,
    #[serde(default)]
    message: String,
}

/// Parse a `GET /api/v1/quality/page` body.
///
/// # Errors
/// Returns a Chinese message when the body is malformed or `document` is not an object.
pub fn parse_quality_page_view(text: &str) -> Result<QualityPageView, String> {
    let dto: QualityPageViewDto =
        serde_json::from_str(text).map_err(|error| format!("质量评测页面响应解析失败：{error}"))?;
    let blocked = dto.blocked.map(|blocked| {
        let reason = if blocked.reason.trim().is_empty() {
            "invalid".to_owned()
        } else {
            blocked.reason
        };
        let message = if blocked.message.trim().is_empty() {
            QUALITY_PAGE_BLOCKED_MESSAGE.to_owned()
        } else {
            blocked.message
        };
        QualityPageBlockedInfo { reason, message }
    });
    let document = if blocked.is_some() {
        None
    } else {
        match dto.document {
            Some(Value::Object(object)) => Some(Value::Object(object)),
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err("质量评测页面响应格式无效：document 不是对象".to_owned());
            }
        }
    };
    Ok(QualityPageView {
        document,
        active_run_id: dto.active_run_id.filter(|id| !id.is_empty()),
        evaluation_run_id: dto.evaluation_run_id.filter(|id| !id.is_empty()),
        blocked,
    })
}

/// Restored view applied to the client state.
#[derive(Debug, Clone, Default)]
pub struct QualityPageApplied {
    /// Migrated/normalized page config (when a document is present and not blocked).
    pub config: Option<QualityPageConfig>,
    /// Restored run snapshot (with frames; live/running preserved when attaching an active run).
    pub snapshot: Option<QualityRunSnapshot>,
    /// Active run id to attach/poll (only when the document still marks the run running).
    pub active_run_id: Option<String>,
    /// Blocked state (document is `None`).
    pub blocked: Option<QualityPageBlockedInfo>,
}

fn document_evaluation_running(document: &Value) -> bool {
    document
        .get("evaluation")
        .and_then(Value::as_object)
        .and_then(|evaluation| evaluation.get("running"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn document_evaluation_finished(document: &Value) -> bool {
    document
        .get("evaluation")
        .and_then(Value::as_object)
        .is_some_and(|evaluation| {
            evaluation
                .get("finished")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && !evaluation
                    .get("running")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        })
}

/// Whether the view attaches to an active run after a refresh.
///
/// Requires `active_run_id` **and** the document's `evaluation.running == true`; an idle
/// view (or a stale running document without an active run) is normalized by the shared
/// restore rules instead of being attached.
#[must_use]
pub fn quality_page_active_run_id(view: &QualityPageView) -> Option<String> {
    if view.blocked.is_some() {
        return None;
    }
    let run_id = view.active_run_id.as_deref()?;
    let document = view.document.as_ref()?;
    document_evaluation_running(document).then(|| run_id.to_owned())
}

/// Re-apply the raw `running` markers after the shared restore normalized them to
/// `cancelled` (the service view preserves live state while `active_run_id` is set).
fn restore_live_page_snapshot(document: &Value, snapshot: &mut QualityRunSnapshot) {
    snapshot.running = true;
    snapshot.finished = false;
    snapshot.cancelled = false;
    snapshot.error.clear();
    let Some(files) = document
        .get("evaluation")
        .and_then(|evaluation| evaluation.get("files"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for saved in files {
        let path = saved
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(file) = snapshot.files.iter_mut().find(|file| file.path == path) else {
            continue;
        };
        if saved.get("status").and_then(Value::as_str) == Some("running") {
            file.state = QualityCellState::Running;
        }
        let Some(results) = saved.get("results").and_then(Value::as_object) else {
            continue;
        };
        for (key, cell) in results {
            let Some((index, _)) = metric_from_key(key) else {
                continue;
            };
            if cell.get("status").and_then(Value::as_str) == Some("running") {
                file.cells[index].state = QualityCellState::Running;
            }
        }
    }
}

/// Apply a parsed page view using the shared core restore rules.
///
/// - blocked → no document/config/snapshot (writes are paused on the page);
/// - active run (`active_run_id` + `evaluation.running`) → snapshot keeps `running` and
///   running cells/files (attach to polling; never normalized to `cancelled`);
/// - otherwise → shared restore rules (stale `running` normalized to `cancelled`, frames
///   and results restored).
#[must_use]
pub fn apply_quality_page_view(view: &QualityPageView) -> QualityPageApplied {
    if let Some(blocked) = &view.blocked {
        return QualityPageApplied {
            blocked: Some(blocked.clone()),
            ..QualityPageApplied::default()
        };
    }
    let Some(document) = &view.document else {
        return QualityPageApplied::default();
    };
    let restored = restore_page_document(document, &|_| true);
    let active_run_id = quality_page_active_run_id(view);
    let mut snapshot = restored.snapshot;
    if active_run_id.is_some()
        && let Some(snapshot) = snapshot.as_mut()
    {
        restore_live_page_snapshot(document, snapshot);
    }
    QualityPageApplied {
        config: Some(restored.config),
        snapshot,
        active_run_id,
        blocked: None,
    }
}

/// Decision for the terminal post-run page read-back.
#[derive(Debug, Clone)]
pub enum QualityTerminalReadback {
    /// Apply the normalized finished snapshot (with frames) to `QualityRunState`.
    Apply(Box<QualityRunSnapshot>),
    /// The page file is blocked: show the message and keep the existing SSE/poll summary.
    Blocked(QualityPageBlockedInfo),
    /// No finished evaluation belongs to the run (keep the local summary and report an error).
    Empty,
    /// A newer run started / the evaluation belongs to another run: discard the stale read.
    Stale {
        /// Active run id reported by the page (if any).
        active_run_id: Option<String>,
        /// Evaluation owner reported by the page (if any).
        evaluation_run_id: Option<String>,
    },
}

/// Decide whether a terminal read-back belongs to `run_id`.
///
/// Requires `active_run_id == None`, `evaluation_run_id == Some(run_id)` and a finished
/// evaluation; a blocked page is surfaced separately.
#[must_use]
pub fn decide_terminal_readback(view: &QualityPageView, run_id: &str) -> QualityTerminalReadback {
    if let Some(blocked) = &view.blocked {
        return QualityTerminalReadback::Blocked(blocked.clone());
    }
    if view.active_run_id.is_some() || view.evaluation_run_id.as_deref() != Some(run_id) {
        return QualityTerminalReadback::Stale {
            active_run_id: view.active_run_id.clone(),
            evaluation_run_id: view.evaluation_run_id.clone(),
        };
    }
    let Some(document) = &view.document else {
        return QualityTerminalReadback::Empty;
    };
    if !document_evaluation_finished(document) {
        return QualityTerminalReadback::Empty;
    }
    let restored = restore_page_document(document, &|_| true);
    match restored.snapshot {
        Some(snapshot) => QualityTerminalReadback::Apply(Box::new(snapshot)),
        None => QualityTerminalReadback::Empty,
    }
}

/// Whether a terminal read-back may be applied: session valid and quality generation
/// still current (a new run started in the meantime bumps the generation).
#[must_use]
pub fn quality_readback_allowed(
    is_authenticated: bool,
    expected_generation: u64,
    current_generation: u64,
) -> bool {
    is_authenticated && expected_generation == current_generation
}

/// Format an HTTP error for the quality page (avoids duplicating the fixed server message).
#[must_use]
pub fn quality_page_http_error(prefix: &str, status: u16, text: &str) -> String {
    let message = api_error_message(status, text);
    if message.contains(prefix) {
        message
    } else {
        format!("{prefix}：{message}")
    }
}

/// Format a transport error for the quality page.
#[must_use]
pub fn quality_page_transport_error(prefix: &str, error: &str) -> String {
    format!("{prefix}：{error}")
}

/// Classification of a `PUT /quality/page/config` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityConfigSaveKind {
    /// 2xx: saved.
    Saved,
    /// 5xx / 408 / 429 / transport: retry the (latest) pending config after a cooldown.
    Retry,
    /// 409 `quality_run_active`: keep pending until the run terminal read-back.
    RunActive,
    /// 409 `quality_page_blocked`: page file blocked; pause writes and reload blocked state.
    Blocked,
    /// Other 4xx (422/413/...): invalid config; do not retry the same body.
    Fatal,
}

/// Extract `error.details.reason` from an API error envelope.
#[must_use]
pub fn quality_conflict_reason(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    value
        .get("error")?
        .get("details")?
        .get("reason")?
        .as_str()
        .map(str::to_owned)
}

/// Classify a config save HTTP response.
#[must_use]
pub fn quality_config_save_kind(status: u16, text: &str) -> QualityConfigSaveKind {
    if (200..300).contains(&status) {
        return QualityConfigSaveKind::Saved;
    }
    if status == 409 {
        return match quality_conflict_reason(text).as_deref() {
            Some("quality_run_active") => QualityConfigSaveKind::RunActive,
            Some("quality_page_blocked") => QualityConfigSaveKind::Blocked,
            _ => QualityConfigSaveKind::Fatal,
        };
    }
    if status == 408 || status == 429 || status >= 500 {
        QualityConfigSaveKind::Retry
    } else {
        QualityConfigSaveKind::Fatal
    }
}

/// Single-flight config saver with latest-value merge and retry state (pure model).
///
/// At most one `PUT /quality/page/config` is in flight; config edits arriving meanwhile
/// are merged to the newest value and sent after the current request finishes. Failures
/// keep the config pending for a cooldown retry (`Retry`), until the run terminal
/// (`RunActive`), or drop it when the server rejects the body (`Fatal`/`Blocked`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct QualityConfigSaver {
    in_flight: Option<Value>,
    pending: Option<Value>,
    last_saved: Option<Value>,
    /// Active server remove barriers (config PUT chaining/sending is frozen while > 0).
    removing: u64,
}

impl QualityConfigSaver {
    /// New empty saver.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Config currently in flight.
    #[must_use]
    pub fn in_flight(&self) -> Option<&Value> {
        self.in_flight.as_ref()
    }

    /// Latest pending config (merged while a save is in flight/frozen).
    #[must_use]
    pub fn pending(&self) -> Option<&Value> {
        self.pending.as_ref()
    }

    /// Last config acknowledged by the server (or loaded from a page view).
    #[must_use]
    pub fn last_saved(&self) -> Option<&Value> {
        self.last_saved.as_ref()
    }

    /// Whether any save is in flight or pending.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.in_flight.is_some() || self.pending.is_some()
    }

    /// Request saving `config`; returns the body to send immediately when idle.
    ///
    /// While a save is in flight the newest config is merged into `pending` (and a body
    /// identical to the in-flight one clears a redundant pending entry). While a remove
    /// barrier is active the config is only recorded as pending (no PUT may start).
    pub fn request(&mut self, config: Value) -> Option<Value> {
        if self.removing > 0 {
            self.pending = Some(config);
            return None;
        }
        if self.in_flight.is_some() {
            if self.in_flight.as_ref() == Some(&config) {
                self.pending = None;
            } else {
                self.pending = Some(config);
            }
            return None;
        }
        if self.last_saved.as_ref() == Some(&config) {
            self.pending = None;
            return None;
        }
        self.pending = None;
        self.in_flight = Some(config.clone());
        Some(config)
    }

    /// Defer `config` while config writes are frozen (run active); sends nothing.
    pub fn defer(&mut self, config: Value) {
        if self.removing > 0 {
            self.pending = Some(config);
            return;
        }
        if self.in_flight.as_ref() == Some(&config) || self.last_saved.as_ref() == Some(&config) {
            return;
        }
        if self.pending.as_ref() != Some(&config) {
            self.pending = Some(config);
        }
    }

    /// Start sending the pending config when idle (cooldown/terminal retry); returns it.
    pub fn retry(&mut self) -> Option<Value> {
        if self.removing > 0 || self.in_flight.is_some() {
            return None;
        }
        let pending = self.pending.clone()?;
        if self.last_saved.as_ref() == Some(&pending) {
            self.pending = None;
            return None;
        }
        self.pending = None;
        self.in_flight = Some(pending.clone());
        Some(pending)
    }

    /// Current in-flight config was saved; returns the next merged config to send, if any.
    pub fn on_success(&mut self) -> Option<Value> {
        if self.removing > 0 {
            let _ = self.on_success_hold();
            return None;
        }
        let saved = self.in_flight.take()?;
        self.last_saved = Some(saved);
        if self.pending.as_ref() == self.last_saved.as_ref() {
            self.pending = None;
        }
        self.retry()
    }

    /// Record a successful in-flight save while a remove barrier is active: update the
    /// saved baseline but never start/chase another PUT (the remove task waits for
    /// `in_flight` to clear before sending its request).
    fn on_success_hold(&mut self) -> Option<Value> {
        let saved = self.in_flight.take()?;
        self.last_saved = Some(saved.clone());
        if self.pending.as_ref() == self.last_saved.as_ref() {
            self.pending = None;
        }
        Some(saved)
    }

    /// Current in-flight config failed; returns a newer pending config to send immediately
    /// (only for `Fatal`, where a newer merged value may still be valid).
    pub fn on_failure(&mut self, kind: QualityConfigSaveKind) -> Option<Value> {
        if self.removing > 0 {
            let _ = self.on_failure_hold(kind);
            return None;
        }
        let failed = self.in_flight.take();
        match kind {
            QualityConfigSaveKind::Retry | QualityConfigSaveKind::RunActive => {
                if self.pending.is_none() {
                    self.pending = failed;
                }
                None
            }
            QualityConfigSaveKind::Fatal => {
                if self.pending.as_ref() == failed.as_ref() {
                    self.pending = None;
                }
                if self.pending.is_some() {
                    self.retry()
                } else {
                    None
                }
            }
            QualityConfigSaveKind::Blocked | QualityConfigSaveKind::Saved => {
                self.pending = None;
                None
            }
        }
    }

    /// Record a failed in-flight save while a remove barrier is active: never start a
    /// retry/next PUT (the remove task owns the subsequent convergence) and never drop a
    /// newer post-removal pending config because of an older failed body.
    fn on_failure_hold(&mut self, kind: QualityConfigSaveKind) -> Option<Value> {
        let failed = self.in_flight.take();
        match kind {
            QualityConfigSaveKind::Retry | QualityConfigSaveKind::RunActive => {
                if self.pending.is_none() {
                    self.pending = failed;
                }
            }
            QualityConfigSaveKind::Fatal => {
                if self.pending.as_ref() == failed.as_ref() {
                    self.pending = None;
                }
            }
            QualityConfigSaveKind::Blocked | QualityConfigSaveKind::Saved => {
                self.pending = None;
            }
        }
        None
    }

    /// Whether a server remove barrier is active.
    #[must_use]
    pub fn removing(&self) -> bool {
        self.removing > 0
    }

    /// Start a server remove barrier with the post-removal UI config.
    ///
    /// Replaces any stale pending body (which may still contain the removed candidates);
    /// config saves requested while the barrier is active replace this pending value and
    /// never start a PUT. The host waits for the current in-flight PUT to settle before
    /// sending the remove request.
    pub fn begin_removal(&mut self, config: Value) {
        self.removing = self.removing.saturating_add(1);
        self.pending = Some(config);
    }

    /// Finish a successful server remove: align the saved baseline with the server-side
    /// removal and send/park the latest post-removal UI config.
    ///
    /// The baseline is derived from the last acknowledged server config (after any
    /// in-flight PUT settled) with the removed candidates applied; a config equal to that
    /// baseline needs no PUT, while a config re-adding/editing candidates is sent.
    pub fn finish_removal_success(&mut self, paths: &[String], all: bool) -> Option<Value> {
        let baseline = remove_candidates_from_config(self.last_saved.as_ref(), paths, all);
        self.sync_loaded(baseline.clone());
        self.removing = self.removing.saturating_sub(1);
        let desired = self.take_pending();
        let default_config = QualityPageConfig::default().to_json_value();
        match desired {
            Some(desired) if !(baseline.is_none() && desired == default_config) => {
                self.request(desired)
            }
            _ => None,
        }
    }

    /// Finish a failed server remove: drop the barrier and the post-removal pending config
    /// (the host re-reads the server-authoritative page instead).
    pub fn finish_removal_failure(&mut self) {
        self.removing = self.removing.saturating_sub(1);
        self.discard_pending();
    }

    /// Take the latest pending config (used by the remove completion to decide the PUT).
    pub fn take_pending(&mut self) -> Option<Value> {
        self.pending.take()
    }

    /// Align with a freshly loaded page view (server config becomes the saved baseline).
    pub fn sync_loaded(&mut self, config: Option<Value>) {
        self.last_saved = config;
        if self.in_flight.is_none() && self.pending.as_ref() == self.last_saved.as_ref() {
            self.pending = None;
        }
    }

    /// Drop a pending config after the page re-applied the authoritative server config
    /// (a reload replaced the local edit; the in-flight PUT is left to finish).
    pub fn discard_pending(&mut self) {
        self.pending = None;
    }

    /// Session end/logout/401/reset: drop in-flight, pending and baseline state.
    pub fn on_session_end(&mut self) {
        *self = Self::default();
    }
}

// ---------------------------------------------------------------------------
// VMAF per-model check envelope
// ---------------------------------------------------------------------------

/// Parsed `GET/POST/DELETE /tools/vmaf-model-check` response envelope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmafModelCheckEnvelope {
    /// Current/last check snapshot; `None` = the service has no check in this
    /// process lifetime (never started / restart lost it).
    pub check: Option<VmafModelCheckSnapshot>,
    /// Last VMAF scan / filter-query error (if any).
    pub scan_error: Option<String>,
    /// Latest scanned builtin VMAF model names (after a check = fresh list).
    pub vmaf_models: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct VmafCheckEnvelopeDto {
    #[serde(default)]
    check: Option<VmafCheckDto>,
    #[serde(default)]
    scan_error: Option<String>,
    #[serde(default)]
    vmaf_models: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct VmafCheckDto {
    #[serde(default)]
    running: bool,
    #[serde(default)]
    finished: bool,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    total: usize,
    #[serde(default)]
    checked: usize,
    #[serde(default)]
    current_model: String,
    #[serde(default)]
    other_models: Vec<String>,
    #[serde(default)]
    cuda_available: bool,
    #[serde(default)]
    error: Option<String>,
}

/// Parse a `/tools/vmaf-model-check` envelope body.
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_vmaf_model_check_envelope(text: &str) -> Result<VmafModelCheckEnvelope, String> {
    let dto: VmafCheckEnvelopeDto = serde_json::from_str(text)
        .map_err(|error| format!("VMAF 模型检查响应解析失败：{error}"))?;
    let check = dto.check.map(|check| VmafModelCheckSnapshot {
        running: check.running,
        finished: check.finished,
        cancelled: check.cancelled,
        total: check.total,
        checked: check.checked,
        current_model: check.current_model,
        other_models: check.other_models,
        cuda_available: check.cuda_available,
        error: check.error.filter(|error| !error.trim().is_empty()),
    });
    Ok(VmafModelCheckEnvelope {
        check,
        scan_error: dto.scan_error.filter(|error| !error.trim().is_empty()),
        vmaf_models: dto.vmaf_models,
    })
}
