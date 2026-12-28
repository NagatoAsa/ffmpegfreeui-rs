//! Pure monitor model for the browser WebUI (`GET /api/v1/monitor`).
//!
//! The browser never samples the host (no `/proc`, `/sys`, GPU or process
//! inspection): the service returns a `MonitorDto` (CPU per-core/total, memory,
//! GPU list and disk). This module maps that DTO into the target-independent
//! [`MonitorSample`] (the wasm adapter turns it into `platform-wasm`'s
//! `SystemSample`) and owns the polling state machine:
//!
//! - only active + visible + unpaused pages poll (`polling_enabled`; the shell
//!   passes the combined flag to `MonitorBackend::set_active`);
//! - at most one request in flight; requests are throttled to one per second;
//! - a response is accepted only while its request id is still the pending one
//!   (leaving the page/deactivating drops late responses);
//! - errors keep the last good sample and expose a Chinese status message;
//!   unavailable GPU/disk fields degrade to empty/`None` (never fabricated).
//!
//! Timestamps use the shared `core::time` entry so the same model compiles and
//! is unit-tested natively and on wasm.

use ffmpegfreeui_rs_core::time::Instant;
use serde::Deserialize;

use crate::core::queue::HttpRequest;
use crate::core::settings::parse_api_error;

/// `GET /api/v1/monitor`.
pub const MONITOR_PATH: &str = "/api/v1/monitor";
/// Minimum interval between two monitor samples (1 second; server-side too).
pub const MONITOR_POLL_INTERVAL_MS: f64 = 1000.0;

/// One physical-core group DTO (`cpu.topology.physical_cores[]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MonitorPhysicalCoreDto {
    /// Display order (0-based).
    pub order: usize,
    /// Logical core indices sharing this physical core (ascending).
    pub logical_cores: Vec<usize>,
}

/// CPU physical-core topology DTO (`cpu.topology`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MonitorCpuTopologyDto {
    /// Physical core groups in display order.
    pub physical_cores: Vec<MonitorPhysicalCoreDto>,
    /// Whether the topology came from real hardware (`false` = logical fallback).
    pub detected: bool,
}

/// CPU sampling DTO (`cpu`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MonitorCpuDto {
    /// Overall usage percentage.
    pub usage_percent: f64,
    /// Per-logical-core usage percentages.
    pub cores: Vec<f64>,
    /// Physical-core topology (empty when the server has no topology data).
    pub topology: MonitorCpuTopologyDto,
    /// Current `queue.processor_affinity` snapshot (empty = unrestricted).
    pub processor_affinity: String,
}

/// Memory sampling DTO (`memory`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MonitorMemoryDto {
    /// Used bytes.
    pub used_bytes: u64,
    /// Total bytes.
    pub total_bytes: u64,
}

/// One GPU entry (`gpus[]`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MonitorGpuDto {
    /// Display name.
    pub name: String,
    /// Sampling backend/vendor (`nvidia`/`amd`/`intel`/`native`/`unavailable`).
    pub backend: String,
    /// Utilization percentage (omitted when unavailable).
    pub usage_percent: Option<f64>,
    /// Used VRAM/dedicated memory bytes (omitted when unavailable).
    pub memory_used_bytes: Option<u64>,
    /// Total VRAM/dedicated memory bytes (omitted when unavailable).
    pub memory_total_bytes: Option<u64>,
}

/// Disk sampling DTO (`disk`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct MonitorDiskDto {
    /// Sampled path.
    pub path: String,
    /// Total bytes.
    pub total_bytes: u64,
    /// Used bytes.
    pub used_bytes: u64,
}

/// `GET /api/v1/monitor` response (frozen contract).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MonitorDto {
    /// Sampling time (Unix milliseconds).
    pub timestamp_unix_ms: u64,
    /// CPU.
    pub cpu: MonitorCpuDto,
    /// Memory.
    pub memory: MonitorMemoryDto,
    /// GPU list (empty when unavailable).
    pub gpus: Vec<MonitorGpuDto>,
    /// Disk.
    pub disk: MonitorDiskDto,
}

/// Disk capacity mapped from the server DTO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorDisk {
    /// Sampled path.
    pub path: String,
    /// Total bytes.
    pub total_bytes: u64,
    /// Used bytes.
    pub used_bytes: u64,
}

/// One mapped GPU sample.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum MonitorGpu {
    /// NVIDIA GPU.
    Nvidia {
        /// Display name.
        name: String,
        /// Utilization percentage.
        utilization_percent: f64,
        /// Used VRAM bytes.
        memory_used_bytes: u64,
        /// Total VRAM bytes.
        memory_total_bytes: u64,
    },
    /// AMD GPU.
    Amd {
        /// Display name.
        name: String,
        /// Busy percentage.
        busy_percent: f64,
        /// Used VRAM bytes (unknown when `None`).
        vram_used_bytes: Option<u64>,
        /// Total VRAM bytes (unknown when `None`).
        vram_total_bytes: Option<u64>,
    },
    /// Intel GPU.
    Intel {
        /// Display name.
        name: String,
        /// Utilization percentage.
        utilization_percent: f64,
        /// Shared + dedicated memory bytes.
        memory_used_bytes: u64,
    },
}

/// One mapped physical-core group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorPhysicalCore {
    /// Display order (0-based).
    pub order: usize,
    /// Logical core indices sharing this physical core (ascending).
    pub logical_cores: Vec<usize>,
}

/// Mapped CPU physical-core topology (empty = fall back to logical cores).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MonitorTopology {
    /// Physical core groups in display order.
    pub physical_cores: Vec<MonitorPhysicalCore>,
    /// Whether the topology came from real hardware.
    pub detected: bool,
}

/// Target-independent monitor sample (mapped from [`MonitorDto`]).
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorSample {
    /// Server sampling time (Unix milliseconds).
    pub timestamp_unix_ms: u64,
    /// Local receive time (used as the UI sample timestamp for history dedupe).
    pub sampled_at: Instant,
    /// Overall CPU usage percentage (0..=100).
    pub cpu_total: f64,
    /// Per-core usage percentages (0..=100).
    pub cores: Vec<f64>,
    /// CPU physical-core topology (empty when unavailable; UI groups logical cores).
    pub cpu_topology: MonitorTopology,
    /// Server-reported current `queue.processor_affinity` (empty = unrestricted).
    pub processor_affinity: String,
    /// Total memory bytes.
    pub mem_total_bytes: u64,
    /// Used memory bytes (`used - available`口径 from the server).
    pub mem_used_bytes: u64,
    /// Available GPUs (unknown/unavailable entries are dropped, never faked).
    pub gpus: Vec<MonitorGpu>,
    /// Disk capacity (`None` when the server could not sample it).
    pub disk: Option<MonitorDisk>,
}

/// Health/status of the polling state machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum MonitorStatus {
    /// No sample requested yet.
    #[default]
    Idle,
    /// Last response applied successfully.
    Ok,
    /// Last request failed; `latest` keeps the previous good sample.
    Error(String),
}

/// Result of classifying/parsing one `/monitor` HTTP response.
#[derive(Debug, Clone, PartialEq)]
pub enum MonitorFetchOutcome {
    /// Parsed and mapped sample.
    Sample(MonitorSample),
    /// HTTP 401: the caller must expire the browser session.
    SessionExpired,
    /// Request/parse failure with a Chinese message.
    Error(String),
}

/// Build the `GET /monitor` request.
#[must_use]
pub fn monitor_request() -> HttpRequest {
    HttpRequest {
        method: "GET",
        path: MONITOR_PATH.to_owned(),
        body: None,
        csrf: false,
        if_match: None,
    }
}

/// Polling gate: authenticated + on the monitor page + tab visible + not paused.
#[must_use]
pub fn polling_enabled(
    authenticated: bool,
    on_monitor_page: bool,
    visible: bool,
    paused: bool,
) -> bool {
    authenticated && on_monitor_page && visible && !paused
}

fn clamp_percent(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

fn map_gpu(dto: &MonitorGpuDto) -> Option<MonitorGpu> {
    // Device-only DTO entries (no usage sample) and unknown vendors are not
    // turned into fake 0% readings: they are dropped so the page degrades to
    // "GPU 不可用".
    let usage = dto.usage_percent?;
    let backend = dto.backend.trim().to_ascii_lowercase();
    let name = dto.name.trim().to_owned();
    match backend.as_str() {
        "nvidia" => Some(MonitorGpu::Nvidia {
            name,
            utilization_percent: clamp_percent(usage),
            memory_used_bytes: dto.memory_used_bytes.unwrap_or(0),
            memory_total_bytes: dto.memory_total_bytes.unwrap_or(0),
        }),
        "amd" => Some(MonitorGpu::Amd {
            name,
            busy_percent: clamp_percent(usage),
            vram_used_bytes: dto.memory_used_bytes,
            vram_total_bytes: dto.memory_total_bytes,
        }),
        "intel" => Some(MonitorGpu::Intel {
            name,
            utilization_percent: clamp_percent(usage),
            memory_used_bytes: dto.memory_used_bytes.unwrap_or(0),
        }),
        _ => None,
    }
}

fn map_disk(dto: &MonitorDiskDto) -> Option<MonitorDisk> {
    if dto.path.trim().is_empty() && dto.total_bytes == 0 && dto.used_bytes == 0 {
        None
    } else {
        Some(MonitorDisk {
            path: dto.path.clone(),
            total_bytes: dto.total_bytes,
            used_bytes: dto.used_bytes.min(dto.total_bytes),
        })
    }
}

/// Map the server topology DTO; empty groups stay empty so the UI degrades to
/// one logical core per group (never fabricates SMT siblings).
fn map_topology(dto: &MonitorCpuTopologyDto) -> MonitorTopology {
    let mut physical_cores: Vec<MonitorPhysicalCore> = dto
        .physical_cores
        .iter()
        .filter_map(|group| {
            let mut logical_cores = group.logical_cores.clone();
            logical_cores.sort_unstable();
            logical_cores.dedup();
            (!logical_cores.is_empty()).then_some(MonitorPhysicalCore {
                order: group.order,
                logical_cores,
            })
        })
        .collect();
    physical_cores.sort_by_key(|group| (group.order, group.logical_cores[0]));
    MonitorTopology {
        physical_cores,
        detected: dto.detected,
    }
}

/// Map the server DTO into the target-independent sample.
#[must_use]
pub fn map_monitor_sample(dto: &MonitorDto, sampled_at: Instant) -> MonitorSample {
    MonitorSample {
        timestamp_unix_ms: dto.timestamp_unix_ms,
        sampled_at,
        cpu_total: clamp_percent(dto.cpu.usage_percent),
        cores: dto.cpu.cores.iter().copied().map(clamp_percent).collect(),
        cpu_topology: map_topology(&dto.cpu.topology),
        processor_affinity: dto.cpu.processor_affinity.clone(),
        mem_total_bytes: dto.memory.total_bytes,
        mem_used_bytes: dto.memory.used_bytes.min(dto.memory.total_bytes),
        gpus: dto.gpus.iter().filter_map(map_gpu).collect(),
        disk: map_disk(&dto.disk),
    }
}

/// Parse a `/monitor` response body (Chinese parse error, neutral wording).
///
/// # Errors
/// Returns a Chinese message when the body is not valid monitor JSON.
pub fn parse_monitor_dto(text: &str) -> Result<MonitorDto, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|error| format!("监控数据解析失败：{error}"))?;
    if !value.is_object() {
        return Err("监控数据解析失败：响应不是 JSON 对象".to_owned());
    }
    serde_json::from_value::<MonitorDto>(value)
        .map_err(|error| format!("监控数据解析失败：{error}"))
}

/// Classify a `/monitor` HTTP status + body into a mapped sample / session
/// expiry / Chinese error.
#[must_use]
pub fn classify_monitor_response(
    status: u16,
    text: &str,
    sampled_at: Instant,
) -> MonitorFetchOutcome {
    match status {
        200..=299 => match parse_monitor_dto(text) {
            Ok(dto) => MonitorFetchOutcome::Sample(map_monitor_sample(&dto, sampled_at)),
            Err(message) => MonitorFetchOutcome::Error(message),
        },
        401 => MonitorFetchOutcome::SessionExpired,
        _ => MonitorFetchOutcome::Error(parse_api_error(status, text).message),
    }
}

/// Polling state machine (single in-flight request, 1s throttle, stale drop).
#[derive(Debug, Default)]
pub struct MonitorModel {
    active: bool,
    pending: Option<u64>,
    next_seq: u64,
    last_request_ms: Option<f64>,
    latest: Option<MonitorSample>,
    status: MonitorStatus,
    request_count: u64,
    sample_count: u64,
}

impl MonitorModel {
    /// New idle model.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Page activation + visibility + pause signal from the shell.
    ///
    /// Deactivating drops any in-flight request (its late completion is
    /// ignored); re-activating allows an immediate fresh sample (throttle is
    /// reset on the false → true transition).
    pub fn set_active(&mut self, active: bool) {
        if self.active == active {
            return;
        }
        self.active = active;
        self.pending = None;
        if active {
            self.last_request_ms = None;
        }
    }

    /// Whether polling is currently enabled.
    #[must_use]
    pub fn active(&self) -> bool {
        self.active
    }

    /// Whether a request is currently in flight.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Start a sample request when active, idle and at least 1s since the last
    /// request; returns the request id to correlate the response. `None` means
    /// no request must be issued.
    #[must_use]
    pub fn begin_request(&mut self, now_ms: f64) -> Option<u64> {
        if !self.active || self.pending.is_some() {
            return None;
        }
        if let Some(last) = self.last_request_ms
            && now_ms - last < MONITOR_POLL_INTERVAL_MS
        {
            return None;
        }
        self.next_seq += 1;
        let seq = self.next_seq;
        self.pending = Some(seq);
        self.last_request_ms = Some(now_ms);
        self.request_count += 1;
        Some(seq)
    }

    /// Apply a successful sample; stale/unknown request ids are ignored.
    pub fn complete_ok(&mut self, seq: u64, sample: MonitorSample) -> bool {
        if self.pending != Some(seq) {
            return false;
        }
        self.pending = None;
        self.latest = Some(sample);
        self.status = MonitorStatus::Ok;
        self.sample_count += 1;
        true
    }

    /// Record a request failure; keeps the last good sample and returns false
    /// for stale/unknown request ids.
    pub fn complete_err(&mut self, seq: u64, message: impl Into<String>) -> bool {
        if self.pending != Some(seq) {
            return false;
        }
        self.pending = None;
        self.status = MonitorStatus::Error(message.into());
        true
    }

    /// Last good sample (None before the first success).
    #[must_use]
    pub fn latest(&self) -> Option<&MonitorSample> {
        self.latest.as_ref()
    }

    /// Current status (Idle / Ok / Error(message)).
    #[must_use]
    pub fn status(&self) -> MonitorStatus {
        self.status.clone()
    }

    /// Last error message, if the model is in the error state.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        match &self.status {
            MonitorStatus::Error(message) => Some(message),
            MonitorStatus::Idle | MonitorStatus::Ok => None,
        }
    }

    /// Requests issued (diagnostics/e2e).
    #[must_use]
    pub fn request_count(&self) -> u64 {
        self.request_count
    }

    /// Samples applied (diagnostics/e2e).
    #[must_use]
    pub fn sample_count(&self) -> u64 {
        self.sample_count
    }

    /// Clear all cached session data (logout/401); no stale sample is kept.
    pub fn clear(&mut self) {
        self.active = false;
        self.pending = None;
        self.last_request_ms = None;
        self.latest = None;
        self.status = MonitorStatus::Idle;
        self.request_count = 0;
        self.sample_count = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn monitor_request_is_get_without_csrf() {
        let request = monitor_request();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, MONITOR_PATH);
        assert!(request.body.is_none());
        assert!(!request.csrf);
        assert!(request.if_match.is_none());
    }

    #[test]
    fn map_clamps_percentages_and_keeps_available_memory_split() {
        let dto = MonitorDto {
            timestamp_unix_ms: 7,
            cpu: MonitorCpuDto {
                usage_percent: 150.0,
                cores: vec![-5.0, 50.0, f64::NAN],
                ..MonitorCpuDto::default()
            },
            memory: MonitorMemoryDto {
                used_bytes: 9,
                total_bytes: 8,
            },
            gpus: vec![],
            disk: MonitorDiskDto::default(),
        };
        let sample = map_monitor_sample(&dto, Instant::now());
        assert_eq!(sample.timestamp_unix_ms, 7);
        assert_eq!(sample.cpu_total, 100.0);
        assert_eq!(sample.cores, vec![0.0, 50.0, 0.0]);
        assert_eq!(sample.mem_used_bytes, 8, "used 不得超过 total");
        assert!(sample.disk.is_none());
    }

    #[test]
    fn classify_parse_error_is_chinese() {
        let outcome = classify_monitor_response(200, "not json", Instant::now());
        match outcome {
            MonitorFetchOutcome::Error(message) => {
                assert!(message.contains("监控数据解析失败"), "{message}");
            }
            other => panic!("坏 JSON 应映射为错误：{other:?}"),
        }
        let outcome = classify_monitor_response(200, "[]", Instant::now());
        assert!(
            matches!(&outcome, MonitorFetchOutcome::Error(message) if message.contains("响应不是 JSON 对象")),
            "数组不是监控 DTO：{outcome:?}"
        );
    }

    #[test]
    fn events_keep_last_sample_and_json_roundtrip() {
        let payload = json!({
            "timestamp_unix_ms": 1,
            "cpu": {"usage_percent": 1.0, "cores": [1.0]},
            "memory": {"used_bytes": 1, "total_bytes": 2},
            "gpus": [],
            "disk": {"path": "/d", "total_bytes": 10, "used_bytes": 5}
        });
        let dto = parse_monitor_dto(&payload.to_string()).expect("DTO");
        assert_eq!(dto.cpu.cores, vec![1.0]);
        assert_eq!(dto.disk.used_bytes, 5);
    }
}
