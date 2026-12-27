//! 任务日志订阅/退订路由。
//!
//! - `POST /api/v1/tasks/{id}/log`：订阅任务日志（会话引用计数）；首次订阅调用
//!   `QueueService::request_log`；返回初始 `{entries, next_seq}`（重复订阅幂等仍返回快照）；
//!   任务不在当前队列 → 404 `task_not_found`；
//! - `DELETE /api/v1/tasks/{id}/log`：退订（引用计数 -1）；最后一方调用
//!   `QueueService::close_log_task`；始终 204（不存在/重复退订幂等）；
//! - 日志订阅与 SSE 连接解耦：连接断开（刷新）不自动退订；保留到 DELETE、登出或会话
//!   过期清理（`AppState::logout_session` / `cleanup_expired_sessions` 调用
//!   `EventHub::remove_session`）；
//! - 写路由的 CSRF+Origin 由 `router.rs` 对 `protected_api_routes` 统一强制；会话认证由
//!   `require_session` 全局中间件完成（未认证 401）。

use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::ErrorCode;

use crate::auth::session::AuthenticatedSession;
use crate::error::WebError;
use crate::sse::LogSubscribeResult;
use crate::state::AppState;

/// `POST /api/v1/tasks/{id}/log`：订阅日志并返回初始快照。
pub async fn subscribe_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    session: Option<Extension<AuthenticatedSession>>,
) -> Response {
    let Some(Extension(session)) = session else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };
    match state.hub.subscribe_log(&session.sid, &id) {
        LogSubscribeResult::Subscribed(dto) => Json(dto).into_response(),
        LogSubscribeResult::TaskNotFound => {
            WebError::new(ErrorCode::TaskNotFound, format!("任务不存在：{id}")).into_response()
        }
    }
}

/// `DELETE /api/v1/tasks/{id}/log`：退订日志（引用计数 -1）；始终 204。
pub async fn unsubscribe_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    session: Option<Extension<AuthenticatedSession>>,
) -> Response {
    let Some(Extension(session)) = session else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };
    state.hub.unsubscribe_log(&session.sid, &id);
    StatusCode::NO_CONTENT.into_response()
}
