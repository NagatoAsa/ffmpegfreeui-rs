//! Same-origin HTTP client, session/CSRF state and remote status shared by the
//! browser shell and the HTTP queue bridge.
//!
//! The UI runs against the existing `ffmpegfreeui-rs-web` API. All requests use
//! `fetch` with `credentials: include`; mutating requests attach the session
//! CSRF token, refresh it once on `csrf_failed`, and any authenticated 401
//! expires the local session so the shell returns to the login form.

use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_ui::events::{AppUiEvent, MemoryUiEventSink, UiEventSink, UiNoticeLevel};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, RequestCredentials, RequestInit, Response};

use crate::core::queue::{
    QUEUE_ACTIONS_PATH, QUEUE_FILES_PATH, QUEUE_ORDER_PATH, QUEUE_PATH, QUEUE_RECOVERY_PATH,
    TASKS_PATH,
};
use crate::core::session::{AuthState, RequestOutcome, SseStatus, request_outcome};
use crate::core::tools::{
    QUALITY_PAGE_CLEAR_PATH, QUALITY_PAGE_CONFIG_PATH, QUALITY_PAGE_PATH, QUALITY_PAGE_REMOVE_PATH,
};

// ---- API paths (mirror of service::api::routes; kept local so ui-web stays lean) ----

/// Public health endpoint.
pub const HEALTHZ: &str = "/healthz";
/// Login endpoint (public, no CSRF).
pub const AUTH_LOGIN: &str = "/api/v1/auth/login";
/// Logout endpoint (session + CSRF).
pub const AUTH_LOGOUT: &str = "/api/v1/auth/logout";
/// Current session (returns CSRF token).
pub const AUTH_SESSION: &str = "/api/v1/auth/session";
/// Queue snapshot.
#[allow(dead_code)] // mirrored in `core::queue`; kept for the shell/adapters
pub const QUEUE: &str = QUEUE_PATH;
/// Queue semantic actions.
#[allow(dead_code)]
pub const QUEUE_ACTIONS: &str = QUEUE_ACTIONS_PATH;
/// Full queue order.
#[allow(dead_code)]
pub const QUEUE_ORDER: &str = QUEUE_ORDER_PATH;
/// Batch enqueue of server-side media-root paths.
#[allow(dead_code)]
pub const QUEUE_FILES: &str = QUEUE_FILES_PATH;
/// Queue self-recovery switch (`GET/PUT`, If-Match revisioned).
#[allow(dead_code)]
pub const QUEUE_RECOVERY: &str = QUEUE_RECOVERY_PATH;
/// Task resource prefix (`/api/v1/tasks/{id}`).
#[allow(dead_code)]
pub const TASKS: &str = TASKS_PATH;
/// SSE stream.
pub const EVENTS: &str = "/api/v1/events";
/// Media roots.
pub const FS_ROOTS: &str = "/api/v1/fs/roots";
/// About info.
pub const ABOUT: &str = "/api/v1/about";
/// Quality page persistence view (`GET`; mirror of service `routes::QUALITY_PAGE`).
#[allow(dead_code)] // built from `core::tools` request helpers; kept for the shell/adapters
pub const QUALITY_PAGE: &str = QUALITY_PAGE_PATH;
/// Quality page config (`PUT`).
#[allow(dead_code)]
pub const QUALITY_PAGE_CONFIG: &str = QUALITY_PAGE_CONFIG_PATH;
/// Quality page clear action (`POST`).
#[allow(dead_code)]
pub const QUALITY_PAGE_CLEAR: &str = QUALITY_PAGE_CLEAR_PATH;
/// Quality page remove action (`POST`).
#[allow(dead_code)]
pub const QUALITY_PAGE_REMOVE: &str = QUALITY_PAGE_REMOVE_PATH;

/// Session response (`POST /auth/login` and `GET /auth/session`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionResponse {
    /// CSRF token for subsequent mutating requests.
    #[serde(default)]
    pub csrf_token: Option<String>,
}

/// Remote status data shown by the WebUI top bar/status window. Queue state is
/// owned by `QueueBridgeHttp`; everything else lives here.
#[derive(Debug, Clone, Default)]
pub struct WebStatus {
    /// A status refresh is in flight.
    pub refresh_in_flight: bool,
    /// Health summary (`ok v0.11.0`) or error text.
    pub health: Option<String>,
    /// Health check error.
    pub health_error: Option<String>,
    /// Media roots.
    pub fs_roots: Vec<String>,
    /// `/api/v1/about` payload.
    pub about: Option<Value>,
    /// Bumped when metadata changes; the shell copies it into `AppState`.
    pub meta_generation: u64,
    /// EventSource status.
    pub sse_status: SseStatus,
    /// Received SSE events counter.
    pub sse_events: u64,
    /// Compact description of the latest SSE event (diagnostics only).
    pub sse_last: Option<String>,
}

/// Shared browser-side state (session, CSRF, remote status, UI event sink).
pub struct WebState {
    auth: Mutex<AuthState>,
    status: Mutex<WebStatus>,
    ui_sink: Arc<MemoryUiEventSink>,
}

impl WebState {
    /// Create state around the UI event sink installed globally at startup.
    #[must_use]
    pub fn new(ui_sink: Arc<MemoryUiEventSink>) -> Self {
        Self {
            auth: Mutex::new(AuthState::default()),
            status: Mutex::new(WebStatus::default()),
            ui_sink,
        }
    }

    /// Push an event to the UI (drained by the shell each frame).
    pub fn push_event(&self, event: AppUiEvent) {
        self.ui_sink.push(event);
    }

    /// Drain one UI event, if any.
    #[must_use]
    pub fn try_recv_event(&self) -> Option<AppUiEvent> {
        self.ui_sink.try_recv()
    }

    /// Snapshot of the auth state.
    #[must_use]
    pub fn auth_view(&self) -> AuthState {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Snapshot of remote status.
    #[must_use]
    pub fn status_view(&self) -> WebStatus {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Current CSRF token, if logged in.
    #[must_use]
    pub fn csrf(&self) -> Option<String> {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .csrf()
    }

    /// Whether a session is currently active.
    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_authenticated()
    }

    /// Session epoch captured by async work before it starts.
    #[must_use]
    pub fn auth_epoch(&self) -> u64 {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .auth_epoch()
    }

    /// Login/session check succeeded.
    pub fn set_authenticated(&self, csrf: String) {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .set_authenticated(csrf);
    }

    /// Explicit logout or initial unauthenticated state.
    pub fn clear_session(&self, error: Option<String>) {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear_session(error);
        self.clear_remote_status();
    }

    /// Authenticated request returned 401: expire the local session and tell
    /// the user once. No-op (apart from clearing auth) when not authenticated.
    pub fn mark_session_expired(&self, context: &str) {
        let was_authenticated = self
            .auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .mark_session_expired(context);
        if was_authenticated {
            self.clear_remote_status();
            self.push_event(AppUiEvent::Notice {
                level: UiNoticeLevel::Error,
                text: "登录已过期，请重新登录".to_owned(),
            });
        }
    }

    /// Replace the CSRF token after a `csrf_failed` retry refresh.
    pub(crate) fn replace_csrf(&self, csrf: String) {
        self.auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace_csrf(csrf);
    }

    /// Mutate auth state (used by login orchestration in the shell).
    pub(crate) fn update_auth(&self, update: impl FnOnce(&mut AuthState)) {
        let mut auth = self
            .auth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut auth);
    }

    /// Mutate remote status.
    pub(crate) fn update_status(&self, update: impl FnOnce(&mut WebStatus)) {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut status);
    }

    /// Atomically claim the single status-refresh slot.
    pub(crate) fn try_begin_refresh(&self) -> bool {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if status.refresh_in_flight {
            false
        } else {
            status.refresh_in_flight = true;
            true
        }
    }

    /// Release the status-refresh slot.
    pub(crate) fn end_refresh(&self) {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .refresh_in_flight = false;
    }

    /// Clear all remote data derived from an authenticated session while
    /// keeping the public health line.
    pub fn clear_remote_status(&self) {
        self.update_status(|status| {
            status.fs_roots.clear();
            status.about = None;
            status.meta_generation = status.meta_generation.wrapping_add(1);
            status.sse_status = SseStatus::Disconnected;
            status.sse_events = 0;
            status.sse_last = None;
        });
    }
}

/// Result of an HTTP request. Non-2xx responses are returned as `Ok` so callers
/// can map route-specific errors; transport failures are `Err`.
#[derive(Debug, Clone)]
pub struct ApiResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response body text.
    pub text: String,
}

impl ApiResponse {
    /// Whether the response is 2xx.
    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Parse the body as JSON (empty/invalid body is an error).
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_str::<T>(&self.text)
            .map_err(|error| format!("响应解析失败（{}）：{error}", truncate(&self.text, 120)))
    }

    /// Parse the body as an untyped JSON value.
    #[must_use]
    pub fn value(&self) -> Value {
        serde_json::from_str::<Value>(&self.text).unwrap_or(Value::Null)
    }

    /// Human-readable error message (`HTTP status code: message`).
    #[must_use]
    pub fn error_message(&self) -> String {
        error_message(self.status, &self.text)
    }
}

/// Convert a JS error value into readable text.
#[must_use]
pub fn js_error_text(value: &JsValue) -> String {
    value.as_string().unwrap_or_else(|| format!("{value:?}"))
}

/// Shorten text for UI labels/diagnostics (character-safe).
#[must_use]
pub fn truncate(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

/// Extract the stable error code from a JSON error envelope.
#[must_use]
pub fn error_code(text: &str) -> Option<String> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value["error"]["code"].as_str().map(str::to_owned))
}

/// Human-readable API error text.
#[must_use]
pub fn error_message(status: u16, text: &str) -> String {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value["error"]["code"].as_str())
        .unwrap_or("");
    let message = parsed
        .as_ref()
        .and_then(|value| value["error"]["message"].as_str())
        .unwrap_or_else(|| text.trim());
    if code.is_empty() {
        format!("HTTP {status}: {}", truncate(message, 180))
    } else {
        format!("HTTP {status} {code}: {}", truncate(message, 180))
    }
}

/// One raw `fetch` call with same-origin credentials and optional CSRF header.
async fn send_raw(
    method: &str,
    path: &str,
    body: Option<&str>,
    csrf: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> Result<ApiResponse, String> {
    let window = web_sys::window().ok_or_else(|| "window 不可用".to_owned())?;
    let init = RequestInit::new();
    init.set_method(method);
    init.set_credentials(RequestCredentials::Include);
    let headers = Headers::new().map_err(|err| js_error_text(&err))?;
    headers.set("Accept", "application/json").ok();
    if body.is_some() {
        headers.set("Content-Type", "application/json").ok();
    }
    if let Some(token) = csrf {
        headers.set("X-CSRF-Token", token).ok();
    }
    for (name, value) in extra_headers {
        headers.set(name, value).ok();
    }
    init.set_headers(&headers);
    if let Some(body) = body {
        init.set_body(&JsValue::from_str(body));
    }
    let response = JsFuture::from(window.fetch_with_str_and_init(path, &init))
        .await
        .map_err(|err| {
            ffmpegfreeui_rs_ui::components::notice::network_error(path, &js_error_text(&err))
        })?;
    let response: Response = response.dyn_into().map_err(|_| "响应类型异常".to_owned())?;
    let status = response.status();
    let text = JsFuture::from(
        response
            .text()
            .map_err(|err| format!("读取响应失败：{}", js_error_text(&err)))?,
    )
    .await
    .map_err(|err| format!("读取响应失败：{}", js_error_text(&err)))?
    .as_string()
    .unwrap_or_default();
    Ok(ApiResponse { status, text })
}

/// Perform an API request with cookie auth, CSRF header for mutations, one
/// automatic CSRF refresh+retry, and centralized 401 session expiry.
pub async fn request(
    web: &Arc<WebState>,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<ApiResponse, String> {
    request_with_headers(web, method, path, body, &[]).await
}

/// Same as [`request`] with extra request headers (e.g. `If-Match` for
/// revisioned settings/recovery endpoints).
pub async fn request_with_headers(
    web: &Arc<WebState>,
    method: &str,
    path: &str,
    body: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> Result<ApiResponse, String> {
    let method = method.to_ascii_uppercase();
    let mutating = !matches!(method.as_str(), "GET" | "HEAD");
    // Mirrors the Web client contract: POST/PUT/PATCH always send JSON `{}` when
    // no body is supplied; DELETE omits the body but still declares JSON.
    let body = match (mutating, body) {
        (true, None) if method != "DELETE" => Some("{}"),
        (_, body) => body,
    };
    let csrf = if mutating { web.csrf() } else { None };
    let mut response = send_raw(&method, path, body, csrf.as_deref(), extra_headers).await?;

    let auth_path = matches!(path, AUTH_LOGIN | AUTH_LOGOUT);
    match request_outcome(
        response.status,
        error_code(&response.text).as_deref(),
        mutating,
        auth_path,
        web.is_authenticated(),
        false,
    ) {
        RequestOutcome::SessionExpired => {
            web.mark_session_expired(path);
            return Ok(response);
        }
        RequestOutcome::Done => return Ok(response),
        RequestOutcome::RefreshCsrf => {}
    }

    // Refresh the CSRF token and retry exactly once.
    if let Ok(refreshed) = send_raw("GET", AUTH_SESSION, None, None, &[]).await {
        if refreshed.status == 200
            && let Some(token) = refreshed
                .json::<SessionResponse>()
                .ok()
                .and_then(|session| session.csrf_token)
        {
            web.replace_csrf(token.clone());
            response = send_raw(&method, path, body, Some(&token), extra_headers).await?;
            if request_outcome(
                response.status,
                error_code(&response.text).as_deref(),
                mutating,
                auth_path,
                web.is_authenticated(),
                true,
            ) == RequestOutcome::SessionExpired
            {
                web.mark_session_expired(path);
            }
        } else if refreshed.status == 401 && web.is_authenticated() {
            web.mark_session_expired(path);
        }
    }

    Ok(response)
}
