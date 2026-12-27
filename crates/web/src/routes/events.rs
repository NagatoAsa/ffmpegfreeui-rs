//! `GET /api/v1/events`（SSE）。
//!
//! - 会话认证由 `require_session` 全局中间件完成（未认证 401 统一 JSON，不建立流）；
//! - 解析可选 `Last-Event-ID` 请求头（缺失、`0`、非法/多值视为首连 → 先发 `snapshot`）；
//!   有效区间仅重放缺失事件；大于最新 → `resync{server_restart}` + `snapshot`；早于缓冲
//!   最旧 → `resync{gap}` + `snapshot`（见 [`crate::sse::EventHub::subscribe`]）；
//! - 响应头：`Content-Type: text/event-stream`、`Cache-Control: no-cache`（覆盖 API 默认
//!   `no-store`）与 `X-Accel-Buffering: no`；安全头由全局层补齐；
//! - 每 15s 通过 axum `KeepAlive` 发送注释 `: ping`（不算事件、不分配 id）；
//! - 连接断开只清理连接资源（`SseSubscription` Drop），**不**自动退订日志；日志订阅保留
//!   到 `DELETE /tasks/{id}/log`、登出或会话过期清理；
//! - `AppState::shutdown` watch 置 true 时结束全部 SSE 流（优雅关闭阶段 2）。

use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::ErrorCode;

use crate::auth::session::AuthenticatedSession;
use crate::error::WebError;
use crate::sse::PING_INTERVAL;
use crate::state::AppState;

/// 解析 `Last-Event-ID`：仅接受单个十进制非负整数；缺失/空/非法/多值一律视为首连（`None`）。
fn parse_last_event_id(headers: &HeaderMap) -> Option<u64> {
    let mut values = headers.get_all("last-event-id").iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let text = value.to_str().ok()?.trim();
    if text.is_empty() {
        return None;
    }
    text.parse::<u64>().ok()
}

/// `GET /api/v1/events`：建立 SSE 流（首帧 `snapshot` / `Last-Event-ID` 续传）。
pub async fn events(
    State(state): State<Arc<AppState>>,
    session: Option<Extension<AuthenticatedSession>>,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(session)) = session else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };
    let last_event_id = parse_last_event_id(&headers);
    let subscription = state.hub.subscribe(&session.sid, last_event_id);
    let stream = subscription.into_sse_stream(state.shutdown_signal());
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(PING_INTERVAL).text("ping"))
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    // 显式覆盖（axum `Sse` 已设置 `no-cache`；此处保持对未来改动/中间件顺序的稳健性）。
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", HeaderValue::from_str(value).expect("头值"));
        headers
    }

    #[test]
    fn last_event_id_parses_single_non_negative_integer() {
        assert_eq!(parse_last_event_id(&headers_with("0")), Some(0));
        assert_eq!(parse_last_event_id(&headers_with("42")), Some(42));
        assert_eq!(parse_last_event_id(&headers_with(" 42 ")), Some(42));
        assert_eq!(parse_last_event_id(&headers_with("")), None);
        assert_eq!(parse_last_event_id(&headers_with("abc")), None);
        assert_eq!(parse_last_event_id(&headers_with("-1")), None);
        assert_eq!(parse_last_event_id(&headers_with("1.5")), None);
        assert_eq!(parse_last_event_id(&HeaderMap::new()), None);
    }

    #[test]
    fn last_event_id_rejects_multiple_values() {
        let mut headers = HeaderMap::new();
        headers.append("last-event-id", HeaderValue::from_static("1"));
        headers.append("last-event-id", HeaderValue::from_static("2"));
        assert_eq!(parse_last_event_id(&headers), None, "多值视为首连");
    }
}
