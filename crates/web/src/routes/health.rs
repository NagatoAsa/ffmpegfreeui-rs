//! `GET /healthz`：免认证健康检查。
//!
//! 响应固定为 `{"status":"ok","version":core::VERSION}`（`Content-Type: application/json`、
//! `Cache-Control: no-store`）；安全头由 `router.rs` 全局层添加。

use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_core::VERSION;
use serde_json::json;

/// `GET /healthz` handler（HEAD 由 axum 自动处理，无响应体）。
pub async fn healthz() -> Response {
    let mut response = axum::Json(json!({
        "status": "ok",
        "version": VERSION,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
