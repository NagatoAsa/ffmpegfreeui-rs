//! Browser `BenchmarkBackend` implementation (`/api/v1/benchmark/runs`).
//!
//! The service runs the benchmark with its own ffmpeg (no browser process or
//! thread). This adapter drives the pure state machine in
//! [`crate::core::benchmark`]:
//!
//! - `start` validates the resolution locally (Chinese error, no request on
//!   invalid input), sends `POST /benchmark/runs {preset, resolution_index}`
//!   asynchronously and returns a local request token; the server `run_id` is
//!   delivered through `BenchmarkEvent::Started` (browser fetch cannot block,
//!   port trait signatures stay frozen);
//! - `poll` returns a ready result once, triggers the next throttled `GET` when
//!   due and handles `401`/request errors; polling stops at terminal states;
//! - `cancel` sends `DELETE /benchmark/runs/{id}` (204 done, 409 already
//!   terminal, other statuses surface a Chinese error);
//! - session changes drop stale completions (poll aborts silently so a run can
//!   resume after re-login; start/cancel failures surface neutral messages).
//!
//! `crates/ui/src/benchmark.rs` only consumes this port and the existing pure
//! `BenchmarkResult` mapping/rating/formatting helpers.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use ffmpegfreeui_rs_core::preset::PresetV6;
#[cfg(feature = "e2e")]
use ffmpegfreeui_rs_ui::benchmark::BenchmarkState;
use ffmpegfreeui_rs_ui::remote::benchmark::{
    BenchmarkBackend, BenchmarkEvent, BenchmarkRunData, install_benchmark_backend,
};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, WebState};
use crate::core::benchmark::{
    BENCHMARK_CANCEL_NETWORK_ERROR, BENCHMARK_POLL_NETWORK_ERROR, BENCHMARK_START_NETWORK_ERROR,
    BenchmarkBackendModel, BenchmarkCancelOutcome, BenchmarkPollOutcome, BenchmarkStartOutcome,
    cancel_request, classify_cancel_response, classify_poll_response, classify_start_response,
    poll_request, start_request, validate_start_resolution,
};

/// Shared installed benchmark backend (session cleanup / e2e).
static ACTIVE: OnceLock<Arc<HttpBenchmarkBackend>> = OnceLock::new();

/// Browser benchmark backend over the same-origin benchmark API.
pub struct HttpBenchmarkBackend {
    web: Arc<WebState>,
    model: Arc<Mutex<BenchmarkBackendModel>>,
}

fn lock_model(model: &Mutex<BenchmarkBackendModel>) -> MutexGuard<'_, BenchmarkBackendModel> {
    model
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl HttpBenchmarkBackend {
    /// Create and install the browser benchmark backend (idempotent for the shell).
    #[must_use]
    pub fn install(web: Arc<WebState>) -> Arc<Self> {
        let backend = Arc::new(Self {
            web,
            model: Arc::new(Mutex::new(BenchmarkBackendModel::new())),
        });
        let _ = ACTIVE.set(Arc::clone(&backend));
        let _ = install_benchmark_backend(backend.clone());
        backend
    }
}

impl BenchmarkBackend for HttpBenchmarkBackend {
    fn start(&self, preset: PresetV6, resolution_index: usize) -> Result<String, String> {
        if !self.web.is_authenticated() {
            return Err("请先登录后再进行基准测试".to_owned());
        }
        validate_start_resolution(resolution_index)?;
        let start_seq = lock_model(&self.model).begin_start(js_sys::Date::now());
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        spawn_local(async move {
            let epoch = web.auth_epoch();
            let request = start_request(&preset, resolution_index);
            let result =
                api::request(&web, request.method, &request.path, request.body.as_deref()).await;
            if !web.is_authenticated() || web.auth_epoch() != epoch {
                lock_model(&model).start_failed(start_seq, "登录状态已变化，基准测试未启动");
                return;
            }
            let outcome = match result {
                Ok(response) => classify_start_response(response.status, &response.text),
                Err(error) => {
                    // 传输层异常原文（含浏览器/wasm 栈）只进日志，不进入界面/错误弹窗。
                    log::warn!("基准测试启动请求传输失败：{error}");
                    BenchmarkStartOutcome::Error(BENCHMARK_START_NETWORK_ERROR.to_owned())
                }
            };
            match outcome {
                BenchmarkStartOutcome::Started(run_id) => {
                    lock_model(&model).start_succeeded(start_seq, run_id, js_sys::Date::now());
                }
                BenchmarkStartOutcome::SessionExpired => {
                    lock_model(&model).start_failed(start_seq, "登录已过期，请重新登录");
                }
                BenchmarkStartOutcome::Error(message) => {
                    lock_model(&model).start_failed(start_seq, message);
                }
            }
        });
        // 浏览器无法阻塞等待 202：返回本地启动请求令牌；服务端 run_id 经
        // `BenchmarkEvent::Started` 交付（端口 trait 签名不变）。
        Ok(format!("pending-start-{start_seq}"))
    }

    fn poll(&self, run_id: &str) -> Option<Result<BenchmarkRunData, String>> {
        let now = js_sys::Date::now();
        {
            let mut model = lock_model(&self.model);
            model.tick(now);
            if let Some(ready) = model.take_ready() {
                return Some(ready);
            }
            let poll_seq = model.begin_poll(run_id, now)?;
            drop(model);
            let web = Arc::clone(&self.web);
            let model = Arc::clone(&self.model);
            let run_id = run_id.to_owned();
            spawn_local(async move {
                let epoch = web.auth_epoch();
                let request = poll_request(&run_id);
                let result =
                    api::request(&web, request.method, &request.path, request.body.as_deref())
                        .await;
                if !web.is_authenticated() || web.auth_epoch() != epoch {
                    // 会话变化：中止本次轮询（不报错），重新登录后继续跟踪运行。
                    lock_model(&model).poll_aborted(poll_seq);
                    return;
                }
                let outcome = match result {
                    Ok(response) => classify_poll_response(response.status, &response.text),
                    Err(error) => {
                        log::warn!("基准测试状态查询传输失败：{error}");
                        BenchmarkPollOutcome::Error(BENCHMARK_POLL_NETWORK_ERROR.to_owned())
                    }
                };
                let completed = match outcome {
                    BenchmarkPollOutcome::Data(data) => Ok(data),
                    BenchmarkPollOutcome::SessionExpired => {
                        Err("登录已过期，请重新登录".to_owned())
                    }
                    BenchmarkPollOutcome::Error(message) => Err(message),
                };
                lock_model(&model).poll_completed(poll_seq, completed);
            });
        }
        None
    }

    fn cancel(&self, run_id: &str) {
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        let run_id = run_id.to_owned();
        spawn_local(async move {
            let epoch = web.auth_epoch();
            let request = cancel_request(&run_id);
            let result =
                api::request(&web, request.method, &request.path, request.body.as_deref()).await;
            if !web.is_authenticated() || web.auth_epoch() != epoch {
                // 会话变化：不把延迟的取消失败记到下一次运行上。
                return;
            }
            let outcome = match result {
                Ok(response) => classify_cancel_response(response.status, &response.text),
                Err(error) => {
                    log::warn!("基准测试取消请求传输失败：{error}");
                    BenchmarkCancelOutcome::Error(BENCHMARK_CANCEL_NETWORK_ERROR.to_owned())
                }
            };
            match outcome {
                // 204 已受理 / 409 已终态：后续轮询解析终态，不在取消请求里另发事件。
                BenchmarkCancelOutcome::Done | BenchmarkCancelOutcome::AlreadyTerminal => {}
                // 401 已由 `api::request` 结束本地会话并提示；运行保持可恢复，重新登录后继续。
                BenchmarkCancelOutcome::SessionExpired => {}
                BenchmarkCancelOutcome::Error(message) => {
                    lock_model(&model).record_cancel_failure(&run_id, message);
                }
            }
        });
    }

    fn take_events(&self) -> Vec<BenchmarkEvent> {
        let now = js_sys::Date::now();
        let mut model = lock_model(&self.model);
        model.tick(now);
        model.take_events()
    }
}

/// Shell activation signal for the benchmark card's page: only while active
/// AND the browser tab is visible do client-side timeout clocks advance
/// (leaving the page / backgrounding pauses them; away time is never charged).
pub fn set_active(active: bool) {
    if let Some(backend) = ACTIVE.get() {
        lock_model(&backend.model).set_active(active, js_sys::Date::now());
    }
}

/// Session end with AppState reset (explicit logout): drop the tracked run and
/// queued events. The server-side benchmark run is not stopped from the browser.
pub fn on_session_end() {
    if let Some(backend) = ACTIVE.get() {
        lock_model(&backend.model).clear();
    }
}

/// E2E state for the benchmark card (`window.__ffmpegfreeuiE2E.state().benchmark`).
#[cfg(feature = "e2e")]
#[must_use]
pub fn state_for_e2e(state: &BenchmarkState) -> serde_json::Value {
    use serde_json::{Value, json};

    fn stats_json(stats: &ffmpegfreeui_rs_ui::benchmark::ResourceStats) -> Value {
        json!({
            "samples": stats.samples,
            "average": stats.average,
            "min": stats.min,
            "max": stats.max,
        })
    }

    let result = state.result().map(|result| {
        json!({
            "total_frames": result.total_frames,
            "average_fps": result.average_fps,
            "min_fps": result.min_fps,
            "max_fps": result.max_fps,
            "duration_secs": result.duration_secs,
            "rating": result.rating().label(),
            "cpu": stats_json(&result.cpu),
            "ram": stats_json(&result.ram),
            "gpu": stats_json(&result.gpu),
        })
    });
    let config = state.config().map(|config| {
        json!({
            "cpu": config.cpu,
            "memory_bytes": config.memory_bytes,
            "gpus": config.gpus.iter().map(|gpu| gpu.name.clone()).collect::<Vec<_>>(),
        })
    });
    let backend = ACTIVE
        .get()
        .map(|backend| {
            let model = lock_model(&backend.model);
            json!({
                "run_id": model.run_id(),
                "active": model.active(),
                "pending_start": model.is_pending_start(),
                "polling": model.is_polling(),
                "terminal": model.is_terminal(),
            })
        })
        .unwrap_or(Value::Null);
    json!({
        "running": state.is_running(),
        "progress_seconds": state.progress_seconds(),
        "first_frame_seen": state.first_frame_seen(),
        "result": result,
        "error": state.error(),
        "cancelled": state.last_cancelled(),
        "pending_confirm": state.pending_confirm(),
        "resolution_index": state.resolution_index(),
        "resolution": state.resolution().label,
        "run_id": state.active_run_id(),
        "config": config,
        "backend": backend,
    })
}
