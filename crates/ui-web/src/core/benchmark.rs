//! Pure benchmark backend model for the browser WebUI
//! (`POST/GET/DELETE /api/v1/benchmark/runs`).
//!
//! The browser never spawns a local ffmpeg/process/thread: the service runs the
//! same `generate_benchmark_stage` command in its own benchmark worker and
//! exposes the run state. This module owns the request construction, the
//! DTO→UI mapping (`BenchmarkRunData`/`BenchmarkResult` reuse the existing UI
//! pure types, so rating/formatting are shared) and the polling state machine:
//!
//! - `start` validates the resolution index locally (same Chinese message as
//!   the server), sends `POST /benchmark/runs {preset, resolution_index}` and
//!   delivers the server `run_id` through `BenchmarkEvent::Started` (the HTTP
//!   call is asynchronous in the browser; port trait signatures stay frozen);
//! - `poll` is throttled ([`BENCHMARK_POLL_INTERVAL_MS`]), allows one request
//!   in flight, drops stale completions and stops at terminal states;
//! - timeouts (start/poll/run) surface Chinese errors instead of spinning
//!   forever; request failures keep the server's Chinese message unchanged;
//! - `cancel` maps `DELETE /benchmark/runs/{id}` (204 done, 409 already
//!   terminal, other statuses error).
//!
//! All state is pure (no platform types, no wasm), so it is unit-tested
//! natively in `tests/benchmark_model.rs`; `crates/ui-web/src/benchmark.rs`
//! only performs the fetch/`spawn_local` and maps the model to the UI
//! `BenchmarkState`.

use std::collections::VecDeque;

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_ui::benchmark::{BenchmarkResult, RESOLUTIONS, ResourceStats};
use ffmpegfreeui_rs_ui::remote::benchmark::{
    BenchmarkEvent, BenchmarkProgress, BenchmarkRunData, BenchmarkRunState,
};
use serde::Deserialize;
use serde_json::json;

use crate::core::queue::HttpRequest;
use crate::core::settings::parse_api_error;

/// `/api/v1/benchmark/runs` (POST create; GET/DELETE `{run_id}`).
pub const BENCHMARK_RUNS_PATH: &str = "/api/v1/benchmark/runs";
/// Minimum interval between two status polls (500 ms).
pub const BENCHMARK_POLL_INTERVAL_MS: f64 = 500.0;
/// Client-side timeout waiting for the 202 start response (15 s).
pub const BENCHMARK_START_TIMEOUT_MS: f64 = 15_000.0;
/// Client-side timeout for one status poll request (10 s).
pub const BENCHMARK_POLL_TIMEOUT_MS: f64 = 10_000.0;
/// Client-side watchdog for a whole run (the server caps the test at ~10 s
/// after the first frame with a 15 s first-frame timeout; 60 s is generous).
pub const BENCHMARK_RUN_TIMEOUT_MS: f64 = 60_000.0;
/// Neutral Chinese error for transport failures while starting a run (raw
/// browser exceptions are logged, never shown in the UI/dialog).
pub const BENCHMARK_START_NETWORK_ERROR: &str = "网络错误：无法启动基准测试";
/// Neutral Chinese error for transport failures while polling a run.
pub const BENCHMARK_POLL_NETWORK_ERROR: &str = "网络错误：无法获取基准测试状态";
/// Neutral Chinese error for transport failures while cancelling a run.
pub const BENCHMARK_CANCEL_NETWORK_ERROR: &str = "网络错误：无法取消基准测试";

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StartResponseDto {
    run_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ProgressDto {
    seconds: f64,
    first_frame_seen: bool,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
struct ResourceStatsDto {
    samples: usize,
    average: f64,
    min: f64,
    max: f64,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
struct ResultDto {
    total_frames: u64,
    average_fps: f64,
    min_fps: f64,
    max_fps: f64,
    duration_secs: f64,
    cpu: ResourceStatsDto,
    ram: ResourceStatsDto,
    gpu: ResourceStatsDto,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RunDto {
    id: String,
    state: String,
    progress: Option<ProgressDto>,
    result: Option<ResultDto>,
    error: Option<String>,
}

/// Classification of a `POST /benchmark/runs` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchmarkStartOutcome {
    /// 202 accepted with the server run id.
    Started(String),
    /// HTTP 401: expire the browser session.
    SessionExpired,
    /// Chinese error message (server message passed through unchanged).
    Error(String),
}

/// Classification of a `GET /benchmark/runs/{id}` response.
#[derive(Debug, Clone, PartialEq)]
pub enum BenchmarkPollOutcome {
    /// Mapped run state (progress/result/error).
    Data(BenchmarkRunData),
    /// HTTP 401: expire the browser session.
    SessionExpired,
    /// Request failure with a Chinese message.
    Error(String),
}

/// Classification of a `DELETE /benchmark/runs/{id}` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchmarkCancelOutcome {
    /// 204: cancellation accepted; the following poll sees `cancelled`.
    Done,
    /// 409: the run already reached a terminal state (poll resolves it).
    AlreadyTerminal,
    /// HTTP 401: expire the browser session.
    SessionExpired,
    /// Chinese error message (e.g. 404 run not found).
    Error(String),
}

/// Validate the resolution index locally (same message as the server route).
///
/// # Errors
/// Returns a Chinese message when the index is outside `RESOLUTIONS`.
pub fn validate_start_resolution(resolution_index: usize) -> Result<(), String> {
    if resolution_index >= RESOLUTIONS.len() {
        return Err(format!(
            "基准测试分辨率下标非法：{resolution_index}（有效范围 0..{}）。",
            RESOLUTIONS.len()
        ));
    }
    Ok(())
}

/// Build `POST /api/v1/benchmark/runs {preset, resolution_index}` (CSRF).
#[must_use]
pub fn start_request(preset: &PresetV6, resolution_index: usize) -> HttpRequest {
    let body = json!({
        "preset": preset,
        "resolution_index": resolution_index,
    });
    HttpRequest {
        method: "POST",
        path: BENCHMARK_RUNS_PATH.to_owned(),
        body: Some(body.to_string()),
        csrf: true,
        if_match: None,
    }
}

/// Build `GET /api/v1/benchmark/runs/{run_id}`.
#[must_use]
pub fn poll_request(run_id: &str) -> HttpRequest {
    HttpRequest {
        method: "GET",
        path: format!("{BENCHMARK_RUNS_PATH}/{run_id}"),
        body: None,
        csrf: false,
        if_match: None,
    }
}

/// Build `DELETE /api/v1/benchmark/runs/{run_id}` (CSRF).
#[must_use]
pub fn cancel_request(run_id: &str) -> HttpRequest {
    HttpRequest {
        method: "DELETE",
        path: format!("{BENCHMARK_RUNS_PATH}/{run_id}"),
        body: None,
        csrf: true,
        if_match: None,
    }
}

fn map_stats(dto: ResourceStatsDto) -> ResourceStats {
    ResourceStats {
        samples: dto.samples,
        average: dto.average,
        min: dto.min,
        max: dto.max,
    }
}

fn map_result(dto: ResultDto) -> BenchmarkResult {
    BenchmarkResult {
        total_frames: dto.total_frames,
        average_fps: dto.average_fps,
        min_fps: dto.min_fps,
        max_fps: dto.max_fps,
        duration_secs: dto.duration_secs,
        cpu: map_stats(dto.cpu),
        ram: map_stats(dto.ram),
        gpu: map_stats(dto.gpu),
    }
}

/// Parse + map one `GET /benchmark/runs/{id}` body into UI run data.
///
/// # Errors
/// Returns a Chinese message for malformed JSON, unknown states or missing
/// required fields (a completed run without a result, a failed run without an
/// error).
pub fn parse_run_response(text: &str) -> Result<BenchmarkRunData, String> {
    let dto: RunDto =
        serde_json::from_str(text).map_err(|error| format!("基准测试状态响应解析失败：{error}"))?;
    if dto.id.trim().is_empty() {
        return Err("基准测试状态响应缺少运行 id。".to_owned());
    }
    let state = match dto.state.trim().to_ascii_lowercase().as_str() {
        "running" => BenchmarkRunState::Running,
        "completed" => BenchmarkRunState::Completed,
        "failed" => BenchmarkRunState::Failed,
        "cancelled" => BenchmarkRunState::Cancelled,
        other => return Err(format!("基准测试状态未知：{other}")),
    };
    let progress = dto.progress.map(|progress| BenchmarkProgress {
        seconds: if progress.seconds.is_finite() {
            progress.seconds.max(0.0)
        } else {
            0.0
        },
        first_frame_seen: progress.first_frame_seen,
    });
    let result = dto.result.map(map_result);
    let error = dto
        .error
        .map(|error| error.trim().to_owned())
        .filter(|error| !error.is_empty());
    if state == BenchmarkRunState::Completed && result.is_none() {
        return Err("基准测试结果缺失（未返回结果）。".to_owned());
    }
    if state == BenchmarkRunState::Failed && error.is_none() {
        return Err("基准测试失败（未提供失败原因）。".to_owned());
    }
    Ok(BenchmarkRunData {
        id: dto.id,
        state,
        progress,
        result,
        error,
    })
}

/// Classify a `POST /benchmark/runs` response.
#[must_use]
pub fn classify_start_response(status: u16, text: &str) -> BenchmarkStartOutcome {
    match status {
        200..=299 => match serde_json::from_str::<StartResponseDto>(text) {
            Ok(dto) if !dto.run_id.trim().is_empty() => BenchmarkStartOutcome::Started(dto.run_id),
            Ok(_) => BenchmarkStartOutcome::Error("基准测试启动响应缺少运行 id。".to_owned()),
            Err(error) => {
                BenchmarkStartOutcome::Error(format!("基准测试启动响应解析失败：{error}"))
            }
        },
        401 => BenchmarkStartOutcome::SessionExpired,
        _ => BenchmarkStartOutcome::Error(parse_api_error(status, text).message),
    }
}

/// Classify a `GET /benchmark/runs/{id}` response.
#[must_use]
pub fn classify_poll_response(status: u16, text: &str) -> BenchmarkPollOutcome {
    match status {
        200..=299 => match parse_run_response(text) {
            Ok(data) => BenchmarkPollOutcome::Data(data),
            Err(message) => BenchmarkPollOutcome::Error(message),
        },
        401 => BenchmarkPollOutcome::SessionExpired,
        _ => BenchmarkPollOutcome::Error(parse_api_error(status, text).message),
    }
}

/// Classify a `DELETE /benchmark/runs/{id}` response.
#[must_use]
pub fn classify_cancel_response(status: u16, text: &str) -> BenchmarkCancelOutcome {
    match status {
        200..=299 => BenchmarkCancelOutcome::Done,
        401 => BenchmarkCancelOutcome::SessionExpired,
        409 => BenchmarkCancelOutcome::AlreadyTerminal,
        _ => BenchmarkCancelOutcome::Error(parse_api_error(status, text).message),
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingStart {
    seq: u64,
    /// Active (page visible + foreground) time accumulated since the request.
    elapsed_ms: f64,
}

#[derive(Debug, Clone, Copy)]
struct PendingPoll {
    seq: u64,
    /// Active (page visible + foreground) time accumulated since the request.
    elapsed_ms: f64,
}

/// State machine for one browser benchmark tracking session (pure, testable).
#[derive(Debug, Default)]
pub struct BenchmarkBackendModel {
    /// Whether the benchmark page is active + visible; timeouts only accumulate
    /// while this is true (leaving the page / background tab pauses the clocks).
    active: bool,
    next_start: u64,
    pending_start: Option<PendingStart>,
    next_poll: u64,
    run_id: Option<String>,
    run_elapsed_ms: f64,
    /// Last active-time sample (used to accumulate only active intervals).
    last_tick_ms: Option<f64>,
    last_poll_ms: Option<f64>,
    pending_poll: Option<PendingPoll>,
    ready: Option<Result<BenchmarkRunData, String>>,
    terminal: bool,
    events: VecDeque<BenchmarkEvent>,
}

impl BenchmarkBackendModel {
    /// New idle model.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Page activation/visibility signal from the shell (`true` only while the
    /// benchmark card's page is active AND the browser tab is visible).
    ///
    /// Deactivating pauses all client-side timeout clocks; re-activating
    /// resumes from the accumulated active time (the away gap never counts).
    pub fn set_active(&mut self, active: bool, now_ms: f64) {
        if self.active == active {
            return;
        }
        if self.active {
            self.advance(now_ms);
        }
        self.active = active;
        self.last_tick_ms = active.then_some(now_ms);
    }

    /// Whether the benchmark page is currently active + visible.
    #[must_use]
    pub fn active(&self) -> bool {
        self.active
    }

    /// Accumulate active time since the last sample into the pending/run clocks.
    fn advance(&mut self, now_ms: f64) {
        if !self.active {
            return;
        }
        let Some(last) = self.last_tick_ms else {
            self.last_tick_ms = Some(now_ms);
            return;
        };
        let delta = (now_ms - last).max(0.0);
        self.last_tick_ms = Some(now_ms);
        if let Some(pending) = &mut self.pending_start {
            pending.elapsed_ms += delta;
        }
        if let Some(pending) = &mut self.pending_poll {
            pending.elapsed_ms += delta;
        }
        if self.run_id.is_some() && !self.terminal {
            self.run_elapsed_ms += delta;
        }
    }

    /// Begin a start request; returns its request id. Supersedes any previous
    /// start/poll state and drops stale ready results/events.
    pub fn begin_start(&mut self, now_ms: f64) -> u64 {
        self.next_start += 1;
        let seq = self.next_start;
        self.pending_start = Some(PendingStart {
            seq,
            elapsed_ms: 0.0,
        });
        self.run_id = None;
        self.run_elapsed_ms = 0.0;
        self.last_tick_ms = self.active.then_some(now_ms);
        self.last_poll_ms = None;
        self.pending_poll = None;
        self.ready = None;
        self.terminal = false;
        self.events.clear();
        seq
    }

    /// 202 received: adopt the server run id and emit `Started`.
    pub fn start_succeeded(&mut self, seq: u64, run_id: impl Into<String>, now_ms: f64) -> bool {
        if self.pending_start.map(|pending| pending.seq) != Some(seq) {
            return false;
        }
        self.advance(now_ms);
        self.pending_start = None;
        let run_id = run_id.into();
        self.run_id = Some(run_id.clone());
        self.run_elapsed_ms = 0.0;
        self.last_tick_ms = self.active.then_some(now_ms);
        self.events.push_back(BenchmarkEvent::Started { run_id });
        true
    }

    /// Start request failed: emit `Failed{op:"start"}` with the Chinese reason.
    pub fn start_failed(&mut self, seq: u64, message: impl Into<String>) -> bool {
        if self.pending_start.map(|pending| pending.seq) != Some(seq) {
            return false;
        }
        self.pending_start = None;
        self.push_failed("start", message);
        true
    }

    fn push_failed(&mut self, op: &str, message: impl Into<String>) {
        self.events.push_back(BenchmarkEvent::Failed {
            op: op.to_owned(),
            message: message.into(),
        });
    }

    /// Record a cancel request failure (`Failed{op:"cancel"}`) only while
    /// `run_id` is still the tracked, non-terminal run (stale cancel responses
    /// from a previous run are dropped).
    pub fn record_cancel_failure(&mut self, run_id: &str, message: impl Into<String>) -> bool {
        if self.run_id.as_deref() != Some(run_id) || self.terminal {
            return false;
        }
        self.push_failed("cancel", message);
        true
    }

    /// Whether a poll should be issued for `run_id` now; returns its request id
    /// or `None` when throttled, in flight, unknown or already terminal.
    #[must_use]
    pub fn begin_poll(&mut self, run_id: &str, now_ms: f64) -> Option<u64> {
        self.advance(now_ms);
        if self.pending_start.is_some()
            || self.run_id.as_deref() != Some(run_id)
            || self.terminal
            || self.pending_poll.is_some()
        {
            return None;
        }
        if let Some(last) = self.last_poll_ms
            && now_ms - last < BENCHMARK_POLL_INTERVAL_MS
        {
            return None;
        }
        self.next_poll += 1;
        let seq = self.next_poll;
        self.pending_poll = Some(PendingPoll {
            seq,
            elapsed_ms: 0.0,
        });
        self.last_tick_ms = self.active.then_some(now_ms);
        self.last_poll_ms = Some(now_ms);
        Some(seq)
    }

    /// Apply a completed poll; stale/unknown request ids are ignored. Terminal
    /// states (completed/failed/cancelled) or request errors stop polling.
    pub fn poll_completed(&mut self, seq: u64, result: Result<BenchmarkRunData, String>) -> bool {
        if self.pending_poll.map(|pending| pending.seq) != Some(seq) {
            return false;
        }
        self.pending_poll = None;
        match &result {
            Ok(data) if data.state == BenchmarkRunState::Running => {}
            Ok(_) | Err(_) => self.terminal = true,
        }
        self.ready = Some(result);
        true
    }

    /// Abort an in-flight poll without surfacing an error (session changed);
    /// the next poll after re-login is allowed immediately.
    pub fn poll_aborted(&mut self, seq: u64) -> bool {
        if self.pending_poll.map(|pending| pending.seq) != Some(seq) {
            return false;
        }
        self.pending_poll = None;
        self.last_poll_ms = None;
        true
    }

    /// Check client-side timeouts; may push a `Failed{op:"start"}` event or
    /// set a ready Chinese error for the poll/run watchdogs.
    ///
    /// Clocks only advance while `active` (benchmark page active + tab visible):
    /// leaving the page or backgrounding the tab pauses the timeouts, and the
    /// away gap is never charged to the run.
    pub fn tick(&mut self, now_ms: f64) {
        if !self.active {
            self.last_tick_ms = None;
            return;
        }
        self.advance(now_ms);
        if let Some(pending) = self.pending_start
            && pending.elapsed_ms > BENCHMARK_START_TIMEOUT_MS
        {
            self.pending_start = None;
            self.push_failed("start", "基准测试启动超时：未在预期时间内收到响应。");
        }
        if let Some(pending) = self.pending_poll
            && pending.elapsed_ms > BENCHMARK_POLL_TIMEOUT_MS
        {
            self.pending_poll = None;
            self.terminal = true;
            self.ready = Some(Err("基准测试状态查询超时，请稍后重试。".to_owned()));
            return;
        }
        if !self.terminal
            && self.pending_poll.is_none()
            && self.run_id.is_some()
            && self.run_elapsed_ms > BENCHMARK_RUN_TIMEOUT_MS
        {
            self.terminal = true;
            self.ready = Some(Err(format!(
                "基准测试超时：超过 {:.0} 秒未获取到测试结果。",
                BENCHMARK_RUN_TIMEOUT_MS / 1000.0
            )));
        }
    }

    /// Take the next ready poll result once.
    pub fn take_ready(&mut self) -> Option<Result<BenchmarkRunData, String>> {
        self.ready.take()
    }

    /// Drain backend events in FIFO order.
    pub fn take_events(&mut self) -> Vec<BenchmarkEvent> {
        self.events.drain(..).collect()
    }

    /// Current server run id (None while starting/after clear).
    #[must_use]
    pub fn run_id(&self) -> Option<&str> {
        self.run_id.as_deref()
    }

    /// Whether a start request is waiting for its 202 response.
    #[must_use]
    pub fn is_pending_start(&self) -> bool {
        self.pending_start.is_some()
    }

    /// Whether a poll request is in flight.
    #[must_use]
    pub fn is_polling(&self) -> bool {
        self.pending_poll.is_some()
    }

    /// Whether the tracked run/request reached a terminal/error state.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// Clear session state (logout); no events/results leak to the next login.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_resolution_boundaries() {
        assert!(validate_start_resolution(0).is_ok());
        assert!(validate_start_resolution(RESOLUTIONS.len() - 1).is_ok());
        assert!(validate_start_resolution(RESOLUTIONS.len()).is_err());
    }

    #[test]
    fn clear_drops_pending_and_events() {
        let mut model = BenchmarkBackendModel::new();
        let seq = model.begin_start(0.0);
        assert!(model.start_succeeded(seq, "benchmark-1", 1.0));
        let poll = model.begin_poll("benchmark-1", 1.0).expect("poll");
        model.clear();
        assert!(model.run_id().is_none());
        assert!(!model.is_pending_start());
        assert!(!model.is_polling());
        assert!(model.take_events().is_empty());
        assert!(model.take_ready().is_none());
        assert!(!model.poll_completed(poll, Err("late".to_owned())));
    }
}
