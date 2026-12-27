//! Browser `ProbeBackend` implementation: crop clip previews over
//! `POST /api/v1/presets/clip-preview` and media probes over
//! `POST /api/v1/tools/probe`.
//!
//! The browser shell supplies the clip-preview transport/state; the probe page
//! consumes [`ProbeBackend::probe`] on the same installed backend. The probe page
//! consumes [`ProbeBackend::probe_raw`] (`POST /tools/probe/raw`,
//! default `media_info` feature, raw ffprobe stdout + metadata). Both probe
//! paths keep only the latest in-flight request (a superseded/cancelled
//! request's late completion is dropped); raw request/response mapping and
//! latest-result storage live in the natively tested [`crate::core::probe`]
//! model. This module owns only the binary fetch, CSRF/session handling and
//! async completion.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_ui::remote::probe::{ProbeBackend, ProbeRawData, install_probe_backend};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Headers, RequestCredentials, RequestInit, Response};

use crate::api::{self, SessionResponse, WebState};
use crate::core::preview::{ClipFetch, ClipModel, ClipPoll};
use crate::core::probe::{
    ProbeRawCalls, ProbeRawOutcome, classify_probe_raw_response, probe_raw_request,
};
use crate::core::tools::{parse_probe_response, probe_request};

/// Shared installed probe backend (session cleanup / diagnostics).
static ACTIVE: OnceLock<Arc<HttpProbeBackend>> = OnceLock::new();

/// In-flight / ready `POST /tools/probe` results keyed by public request id.
#[derive(Default)]
struct ProbeCalls {
    next: u64,
    /// 当前（最新）探测请求号；被取代/取消的旧请求完成时丢弃结果。
    current: Option<u64>,
    ready: HashMap<u64, Result<MediaInfo, String>>,
}

/// Browser probe backend: clip preview + `/tools/probe`.
pub struct HttpProbeBackend {
    web: Arc<WebState>,
    clips: Arc<Mutex<ClipModel>>,
    probes: Arc<Mutex<ProbeCalls>>,
    raw_probes: Arc<Mutex<ProbeRawCalls>>,
}

impl HttpProbeBackend {
    /// Create and install the browser probe backend (idempotent for the shell).
    #[must_use]
    pub fn install(web: Arc<WebState>) -> Arc<Self> {
        let backend = Arc::new(Self {
            web,
            clips: Arc::new(Mutex::new(ClipModel::new())),
            probes: Arc::new(Mutex::new(ProbeCalls::default())),
            raw_probes: Arc::new(Mutex::new(ProbeRawCalls::default())),
        });
        let _ = ACTIVE.set(Arc::clone(&backend));
        let _ = install_probe_backend(backend.clone());
        backend
    }
}

/// Session end (logout/401): drop cached PNGs/probe results; in-flight calls
/// stay so their transport completion resolves the UI with an explicit error.
pub fn on_session_end() {
    // 探针页：清空结果/加载/错误与待探测路径，避免登出后残留旧媒体信息。
    ffmpegfreeui_rs_ui::pages::probe_page::reset();
    if let Some(backend) = ACTIVE.get() {
        backend
            .clips
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear_cache();
        let mut probes = backend
            .probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        probes.ready.clear();
        probes.current = None;
        backend
            .raw_probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

impl ProbeBackend for HttpProbeBackend {
    fn probe(&self, path: String) -> u64 {
        let request_id = {
            let mut calls = self
                .probes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            calls.next += 1;
            let request_id = calls.next;
            calls.current = Some(request_id);
            calls.ready.clear();
            request_id
        };
        let web = Arc::clone(&self.web);
        let probes = Arc::clone(&self.probes);
        spawn_local(async move {
            let epoch = web.auth_epoch();
            let request = probe_request(FfmpegFeature::MediaInfo, Path::new(&path));
            let result =
                api::request(&web, request.method, &request.path, request.body.as_deref()).await;
            let outcome = match result {
                Ok(response) if response.is_success() => parse_probe_response(&response.text),
                Ok(response) if response.status == 401 => {
                    Err("登录已过期，请重新登录后重试".to_owned())
                }
                Ok(response) => Err(response.error_message()),
                Err(error) => Err(error),
            };
            let outcome = if !web.is_authenticated() || web.auth_epoch() != epoch {
                Err("登录状态已变化，探测已取消，请重新登录后重试".to_owned())
            } else {
                outcome
            };
            let mut calls = probes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // 只有最新请求的结果才交付（旧请求/取消/会话结束后的迟到完成丢弃）。
            if calls.current == Some(request_id) {
                calls.ready.insert(request_id, outcome);
            }
        });
        request_id
    }

    fn poll(&self, request_id: u64) -> Option<Result<MediaInfo, String>> {
        self.probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ready
            .remove(&request_id)
    }

    fn probe_raw(&self, path: String) -> u64 {
        let request_id = self
            .raw_probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin();
        let web = Arc::clone(&self.web);
        let probes = Arc::clone(&self.raw_probes);
        spawn_local(async move {
            let epoch = web.auth_epoch();
            let request = probe_raw_request(&path);
            let result =
                api::request(&web, request.method, &request.path, request.body.as_deref()).await;
            let outcome = match result {
                Ok(response) => {
                    match classify_probe_raw_response(response.status, &response.text) {
                        ProbeRawOutcome::Ready(data) => Ok(data),
                        ProbeRawOutcome::SessionExpired => {
                            web.mark_session_expired(crate::core::probe::PROBE_RAW_PATH);
                            Err("登录已过期，请重新登录后重试".to_owned())
                        }
                        ProbeRawOutcome::Error(message) => Err(message),
                    }
                }
                Err(error) => Err(error),
            };
            let outcome = if !web.is_authenticated() || web.auth_epoch() != epoch {
                Err("登录状态已变化，探测已取消，请重新登录后重试".to_owned())
            } else {
                outcome
            };
            probes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .complete(request_id, outcome);
        });
        request_id
    }

    fn poll_probe_raw(&self, request_id: u64) -> Option<Result<ProbeRawData, String>> {
        self.raw_probes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .poll(request_id)
    }

    fn clip_preview(&self, input: String, timestamp: String) -> u64 {
        let begin = self
            .clips
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin(&input, &timestamp);
        if let Some(fetch) = begin.start {
            spawn_local(fetch_clip(
                Arc::clone(&self.web),
                Arc::clone(&self.clips),
                fetch,
            ));
        }
        begin.call_id
    }

    fn poll_clip_preview(&self, request_id: u64) -> Option<Result<Vec<u8>, String>> {
        match self
            .clips
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .poll(request_id)
        {
            ClipPoll::Pending => None,
            ClipPoll::Ready(bytes) => Some(Ok(bytes)),
            ClipPoll::Error(message) => Some(Err(message)),
        }
    }

    fn cancel_clip_preview(&self, request_id: u64) {
        // 取消 waiter；若这是该 fetch 的最后一个 waiter，模型丢弃在途 fetch，
        // 之后的迟到完成既不会交付也不会写入缓存。
        self.clips
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel(request_id);
    }
}

/// Serialize the probe page state for e2e assertions.
#[cfg(feature = "e2e")]
#[must_use]
pub fn state_for_e2e() -> serde_json::Value {
    let snapshot = ffmpegfreeui_rs_ui::pages::probe_page::snapshot();
    serde_json::json!({
        "path": snapshot.path,
        "loading": snapshot.loading,
        "error": snapshot.error,
        "has_result": snapshot.has_result,
        "raw": snapshot.raw,
        "ffprobe": snapshot.ffprobe,
        "elapsed_ms": snapshot.elapsed_ms,
        "output_lines": snapshot.output_lines,
        "open_button_text": ffmpegfreeui_rs_ui::pages::probe_page::OPEN_FILE_BUTTON_TEXT,
    })
}

/// Raw binary/error-body response for one fetch.
struct RawResponse {
    status: u16,
    bytes: Vec<u8>,
}

async fn raw_request(
    path: &str,
    body: Option<&str>,
    csrf: Option<&str>,
) -> Result<RawResponse, String> {
    let window = web_sys::window().ok_or_else(|| "window 不可用".to_owned())?;
    let init = RequestInit::new();
    init.set_method("POST");
    init.set_credentials(RequestCredentials::Include);
    let headers = Headers::new().map_err(|error| api::js_error_text(&error))?;
    headers.set("Accept", "image/png, application/json").ok();
    headers.set("Content-Type", "application/json").ok();
    if let Some(token) = csrf {
        headers.set("X-CSRF-Token", token).ok();
    }
    init.set_headers(&headers);
    if let Some(body) = body {
        init.set_body(&JsValue::from_str(body));
    }
    let response = JsFuture::from(window.fetch_with_str_and_init(path, &init))
        .await
        .map_err(|error| {
            ffmpegfreeui_rs_ui::components::notice::network_error(path, &api::js_error_text(&error))
        })?;
    let response: Response = response.dyn_into().map_err(|_| "响应类型异常".to_owned())?;
    let status = response.status();
    let bytes = if (200..300).contains(&status) {
        let buffer = JsFuture::from(
            response
                .array_buffer()
                .map_err(|error| format!("读取响应失败：{}", api::js_error_text(&error)))?,
        )
        .await
        .map_err(|error| format!("读取响应失败：{}", api::js_error_text(&error)))?;
        js_sys::Uint8Array::new(&buffer).to_vec()
    } else {
        let text = JsFuture::from(
            response
                .text()
                .map_err(|error| format!("读取响应失败：{}", api::js_error_text(&error)))?,
        )
        .await
        .map_err(|error| format!("读取响应失败：{}", api::js_error_text(&error)))?;
        text.as_string().unwrap_or_default().into_bytes()
    };
    Ok(RawResponse { status, bytes })
}

async fn fetch_clip(web: Arc<WebState>, clips: Arc<Mutex<ClipModel>>, fetch: ClipFetch) {
    let epoch = web.auth_epoch();
    let csrf = web.csrf();
    let mut response = match raw_request(
        &fetch.request.path,
        fetch.request.body.as_deref(),
        csrf.as_deref(),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            clips
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .complete(fetch.fetch_id, Err(error));
            return;
        }
    };

    // One CSRF refresh+retry, matching `api::request`.
    if response.status == 403 && web.is_authenticated() {
        let text = String::from_utf8_lossy(&response.bytes);
        if api::error_code(&text).as_deref() == Some("csrf_failed")
            && let Ok(refreshed) = api::request(&web, "GET", api::AUTH_SESSION, None).await
            && refreshed.status == 200
            && let Ok(session) = refreshed.json::<SessionResponse>()
            && let Some(token) = session.csrf_token
        {
            web.replace_csrf(token.clone());
            match raw_request(
                &fetch.request.path,
                fetch.request.body.as_deref(),
                Some(&token),
            )
            .await
            {
                Ok(retry) => response = retry,
                Err(error) => {
                    clips
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .complete(fetch.fetch_id, Err(error));
                    return;
                }
            }
        }
    }

    if web.auth_epoch() != epoch || !web.is_authenticated() {
        // Session changed while in flight: never apply/cache the stale image.
        clips
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .complete(
                fetch.fetch_id,
                Err("登录状态已变化，裁剪预览已取消".to_owned()),
            );
        return;
    }

    let outcome = if (200..300).contains(&response.status) {
        Ok(response.bytes)
    } else {
        let text = String::from_utf8_lossy(&response.bytes);
        if response.status == 401 {
            web.mark_session_expired(&fetch.request.path);
            Err("登录已过期，请重新登录".to_owned())
        } else {
            Err(api::error_message(response.status, &text))
        }
    };
    clips
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .complete(fetch.fetch_id, outcome);
}
