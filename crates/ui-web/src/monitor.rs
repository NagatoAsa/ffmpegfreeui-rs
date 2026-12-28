//! Browser `MonitorBackend` implementation (`GET /api/v1/monitor`).
//!
//! The service samples the host (CPU/内存/GPU/磁盘) and returns a `MonitorDto`;
//! this adapter maps it into the UI `SystemSample` and stores it for the monitor
//! page (`AppState.sample`). The pure polling state machine (activation gate,
//! 1s throttle, single in-flight request, stale-response drop, error status)
//! lives in [`crate::core::monitor`] and is natively unit-tested.
//!
//! - `set_active` is called by the shell when the route / `document.visibility`
//!   / pause state changes; the page calls `request_sample` each frame and only
//!   when not paused, so leaving the page or hiding the tab stops polling;
//! - the browser never reads `/proc`, `/sys` or samples local GPUs/disk: no GPU
//!   data degrades to `Unavailable` (the page shows its native unavailable
//!   state), unknown/unavailable DTO entries are dropped instead of faked;
//! - failures keep the last good sample and expose a Chinese status message
//!   (shown on the monitor page and in the e2e state).

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use ffmpegfreeui_rs_core::time::Instant;
use ffmpegfreeui_rs_platform_wasm::monitor::{
    CoreUsage, CpuSnapshot, CpuTopology, GpuSnapshot, MemSnapshot, PhysicalCore, SystemSample,
};
use ffmpegfreeui_rs_ui::remote::monitor::{MonitorBackend, install_monitor_backend};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, WebState};
use crate::core::monitor::{
    MonitorFetchOutcome, MonitorModel, MonitorSample, classify_monitor_response, monitor_request,
    polling_enabled,
};

/// Shared installed monitor backend (session cleanup / diagnostics / e2e).
static ACTIVE: OnceLock<Arc<HttpMonitorBackend>> = OnceLock::new();

/// Browser monitor backend: `/api/v1/monitor` polling + DTO mapping.
pub struct HttpMonitorBackend {
    web: Arc<WebState>,
    model: Arc<Mutex<MonitorModel>>,
}

fn lock_model(model: &Mutex<MonitorModel>) -> MutexGuard<'_, MonitorModel> {
    model
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl HttpMonitorBackend {
    /// Create and install the browser monitor backend (idempotent for the shell).
    #[must_use]
    pub fn install(web: Arc<WebState>) -> Arc<Self> {
        let backend = Arc::new(Self {
            web,
            model: Arc::new(Mutex::new(MonitorModel::new())),
        });
        let _ = ACTIVE.set(Arc::clone(&backend));
        let _ = install_monitor_backend(backend.clone());
        backend
    }
}

/// Map the target-independent sample into `platform-wasm`'s `SystemSample`.
///
/// Memory: the service reports total/used only; `free`/`available` are set to
/// `total - used` and cached/buffers to 0 so the existing monitor page shows the
/// real used figure without inventing cache/swap values. `gpu_engines` stays
/// empty (no per-engine data in the frozen DTO) so the engine gauges show "—".
fn map_sample(sample: &MonitorSample) -> SystemSample {
    let cpu = CpuSnapshot {
        per_core: sample
            .cores
            .iter()
            .enumerate()
            .map(|(index, usage_percent)| CoreUsage {
                index,
                usage_percent: *usage_percent,
            })
            .collect(),
        total: sample.cpu_total,
        timestamp: sample.sampled_at,
    };
    let available = sample.mem_total_bytes.saturating_sub(sample.mem_used_bytes);
    let mem = MemSnapshot {
        total_bytes: sample.mem_total_bytes,
        free_bytes: available,
        available_bytes: available,
        ..MemSnapshot::default()
    };
    let gpus: Vec<GpuSnapshot> = sample
        .gpus
        .iter()
        .map(|gpu| match gpu {
            crate::core::monitor::MonitorGpu::Nvidia {
                name,
                utilization_percent,
                memory_used_bytes,
                memory_total_bytes,
            } => GpuSnapshot::Nvidia {
                name: name.clone(),
                utilization_percent: *utilization_percent,
                memory_used_bytes: *memory_used_bytes,
                memory_total_bytes: *memory_total_bytes,
                temperature_c: None,
                power_watts: None,
            },
            crate::core::monitor::MonitorGpu::Amd {
                name,
                busy_percent,
                vram_used_bytes,
                vram_total_bytes,
            } => GpuSnapshot::Amd {
                name: name.clone(),
                busy_percent: *busy_percent,
                vram_used_bytes: *vram_used_bytes,
                vram_total_bytes: *vram_total_bytes,
                temperature_c: None,
            },
            crate::core::monitor::MonitorGpu::Intel {
                name,
                utilization_percent,
                memory_used_bytes,
            } => GpuSnapshot::Intel {
                name: name.clone(),
                utilization_percent: *utilization_percent,
                memory_shared_bytes: *memory_used_bytes,
                memory_dedicated_bytes: 0,
                temperature_c: None,
                power_watts: None,
            },
        })
        .collect();
    let gpu = gpus.first().cloned().unwrap_or(GpuSnapshot::Unavailable);
    let gpu_engines = vec![Vec::new(); gpus.len()];
    let cpu_topology = CpuTopology {
        detected: sample.cpu_topology.detected,
        physical_cores: sample
            .cpu_topology
            .physical_cores
            .iter()
            .map(|group| PhysicalCore {
                order: group.order,
                logical_cores: group.logical_cores.clone(),
            })
            .collect(),
    };
    SystemSample {
        cpu,
        mem,
        gpu,
        gpus,
        gpu_engines,
        cpu_topology,
    }
}

impl MonitorBackend for HttpMonitorBackend {
    fn request_sample(&self) {
        let now_ms = js_sys::Date::now();
        let Some(seq) = lock_model(&self.model).begin_request(now_ms) else {
            return;
        };
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        spawn_local(async move {
            let epoch = web.auth_epoch();
            let request = monitor_request();
            let result =
                api::request(&web, request.method, &request.path, request.body.as_deref()).await;
            let outcome = match result {
                Ok(response) => {
                    classify_monitor_response(response.status, &response.text, Instant::now())
                }
                // 传输错误的底层 JS 对象可能带完整 wasm 栈；页面只显示简洁中文。
                Err(_) => MonitorFetchOutcome::Error("网络错误：无法获取监控数据".to_owned()),
            };
            if !web.is_authenticated() || web.auth_epoch() != epoch {
                lock_model(&model).complete_err(seq, "登录状态已变化，监控采样已停止");
                return;
            }
            match outcome {
                MonitorFetchOutcome::Sample(sample) => {
                    lock_model(&model).complete_ok(seq, sample);
                }
                MonitorFetchOutcome::SessionExpired => {
                    // `api::request` already expired the local session and
                    // emitted the login-expired notice.
                    lock_model(&model).complete_err(seq, "登录已过期，请重新登录");
                }
                MonitorFetchOutcome::Error(message) => {
                    lock_model(&model).complete_err(seq, message);
                }
            }
        });
    }

    fn latest_sample(&self) -> Option<SystemSample> {
        lock_model(&self.model)
            .latest()
            .map(|sample| map_sample(sample))
    }

    fn set_active(&self, active: bool) {
        lock_model(&self.model).set_active(active);
    }
}

/// Whether the shell should treat the monitor as active for polling: page
/// activation + browser visibility + user pause (pure helper re-exported for
/// the shell and unit tests).
#[must_use]
pub fn monitor_polling_enabled(
    authenticated: bool,
    on_monitor_page: bool,
    visible: bool,
    paused: bool,
) -> bool {
    polling_enabled(authenticated, on_monitor_page, visible, paused)
}

/// Session end (logout/401/session expiry): drop cached samples/error and reset
/// the monitor page history/pause state; no stale host data survives.
pub fn on_session_end() {
    if let Some(backend) = ACTIVE.get() {
        lock_model(&backend.model).clear();
    }
    ffmpegfreeui_rs_ui::pages::monitor::reset();
}

/// Last monitor error message for the page status line (`None` when healthy or
/// idle). The shell copies this into `AppState.monitor_error` each frame.
#[must_use]
pub fn last_error() -> Option<String> {
    let backend = ACTIVE.get()?;
    lock_model(&backend.model).error().map(str::to_owned)
}

/// E2E state for the monitor page (`window.__ffmpegfreeuiE2E.state().monitor`).
#[cfg(feature = "e2e")]
#[must_use]
pub fn state_for_e2e() -> serde_json::Value {
    use serde_json::json;

    let Some(backend) = ACTIVE.get() else {
        return json!({ "installed": false });
    };
    let model = lock_model(&backend.model);
    let latest = model.latest();
    let status = match model.status() {
        crate::core::monitor::MonitorStatus::Idle => "idle",
        crate::core::monitor::MonitorStatus::Ok => "ok",
        crate::core::monitor::MonitorStatus::Error(_) => "error",
    };
    let gpus: Vec<serde_json::Value> = latest
        .map(|sample| {
            sample
                .gpus
                .iter()
                .map(|gpu| match gpu {
                    crate::core::monitor::MonitorGpu::Nvidia {
                        name,
                        utilization_percent,
                        memory_used_bytes,
                        memory_total_bytes,
                    } => json!({
                        "backend": "nvidia",
                        "name": name,
                        "usage_percent": utilization_percent,
                        "memory_used_bytes": memory_used_bytes,
                        "memory_total_bytes": memory_total_bytes,
                    }),
                    crate::core::monitor::MonitorGpu::Amd {
                        name,
                        busy_percent,
                        vram_used_bytes,
                        vram_total_bytes,
                    } => json!({
                        "backend": "amd",
                        "name": name,
                        "usage_percent": busy_percent,
                        "memory_used_bytes": vram_used_bytes,
                        "memory_total_bytes": vram_total_bytes,
                    }),
                    crate::core::monitor::MonitorGpu::Intel {
                        name,
                        utilization_percent,
                        memory_used_bytes,
                    } => json!({
                        "backend": "intel",
                        "name": name,
                        "usage_percent": utilization_percent,
                        "memory_used_bytes": memory_used_bytes,
                        "memory_total_bytes": null,
                    }),
                })
                .collect()
        })
        .unwrap_or_default();
    let disk = latest.and_then(|sample| sample.disk.as_ref()).map(|disk| {
        json!({
            "path": disk.path,
            "total_bytes": disk.total_bytes,
            "used_bytes": disk.used_bytes,
        })
    });
    json!({
        "installed": true,
        "active": model.active(),
        "pending": model.pending(),
        "paused": ffmpegfreeui_rs_ui::pages::monitor::is_paused(),
        "has_sample": latest.is_some(),
        "status": status,
        "error": model.error(),
        "requests": model.request_count(),
        "samples": model.sample_count(),
        "cpu_percent": latest.map(|sample| sample.cpu_total),
        "cores": latest.map(|sample| sample.cores.len()),
        "mem_total_bytes": latest.map(|sample| sample.mem_total_bytes),
        "mem_used_bytes": latest.map(|sample| sample.mem_used_bytes),
        "gpu_count": gpus.len(),
        "gpu_available": !gpus.is_empty(),
        "gpus": gpus,
        "disk": disk,
        "timestamp_unix_ms": latest.map(|sample| sample.timestamp_unix_ms),
    })
}
