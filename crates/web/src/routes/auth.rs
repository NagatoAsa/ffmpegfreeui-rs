//! 认证路由。
//!
//! - `POST /api/v1/auth/login`（免会话、免 CSRF）：密码模式用 `{password?}` 在
//!   `tokio::task::spawn_blocking` 中调 `AuthService::verify_login`（Argon2 为同步 CPU
//!   操作，不阻塞 async worker）；`--web-no-auth` 时空对象/任意合法 JSON body 发行匿名会话。
//!   成功 200 `{csrf_token, expires_at_unix}` + `Set-Cookie`；失败 401 `invalid_credentials`
//!   或 429 `rate_limited` + `Retry-After`。JSON 体仍经共享 [`JsonBody`] 映射
//!   （非法 JSON 400、错误 Content-Type 415、超限 413）。
//! - `POST /api/v1/auth/logout`（受保护路由层）：删除内存会话 + 清 Cookie → 204；
//!   审计 `logout` 由 `AuthService::logout` 写入。
//! - `GET /api/v1/auth/session`：返回当前会话 `{csrf_token, expires_at_unix}`。
//!
//! 响应安全头/`Cache-Control: no-store` 由 `router.rs` 全局层补齐。日志/审计不输出密码、
//! Cookie、会话 ID 或 CSRF 令牌。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use serde_json::json;

use crate::LOG_PREFIX;
use crate::auth::middleware::PeerAddr;
use crate::auth::session::{AuthenticatedSession, clear_session_cookie, set_session_cookie};
use crate::auth::{LoginError, LoginSuccess};
use crate::error::{JsonBody, WebError};
use crate::state::AppState;

/// `POST /api/v1/auth/login`。
pub async fn login(
    State(state): State<Arc<AppState>>,
    PeerAddr(peer): PeerAddr,
    JsonBody(body): JsonBody<serde_json::Value>,
) -> Response {
    let result = if state.config.no_auth {
        state.auth.issue_anonymous_session(peer)
    } else {
        // 缺失/非字符串密码按空密码校验（与错误密码同样计一次失败，避免时序差异）。
        let password = body
            .get("password")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();
        let auth_state = Arc::clone(&state);
        // Argon2 校验（及单锁原子限速占用）是同步阻塞操作：放到阻塞线程池，保持结果语义；
        // 阻塞任务异常终止（panic/取消）映射为 500 internal，不 panic 请求任务。
        match tokio::task::spawn_blocking(move || auth_state.auth.verify_login(&password, peer))
            .await
        {
            Ok(result) => result,
            Err(error) => {
                eprintln!("{LOG_PREFIX} [错误] 登录校验阻塞任务异常终止：{error}");
                return WebError::from_code(ErrorCode::Internal).into_response();
            }
        }
    };
    match result {
        Ok(success) => login_success(&state, success),
        Err(error) => login_error(error),
    }
}

fn login_success(state: &AppState, success: LoginSuccess) -> Response {
    let cookie = set_session_cookie(&success.sid, state.config.cookie_secure);
    let mut response = Json(json!({
        "csrf_token": success.csrf_token,
        "expires_at_unix": success.expires_at_unix,
    }))
    .into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

fn login_error(error: LoginError) -> Response {
    match error {
        LoginError::InvalidCredentials | LoginError::AnonymousNotAllowed => {
            WebError::from_code(ErrorCode::InvalidCredentials).into_response()
        }
        LoginError::RateLimited { retry_after_secs } => {
            WebError::rate_limited_response(retry_after_secs)
        }
    }
}

/// `POST /api/v1/auth/logout`：清会话 + 清 Cookie，204。
pub async fn logout(
    State(state): State<Arc<AppState>>,
    session: Option<Extension<AuthenticatedSession>>,
) -> Response {
    let Some(Extension(session)) = session else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };
    state.logout_session(&session.sid);
    let mut cookie = clear_session_cookie();
    if state.config.cookie_secure {
        cookie.push_str("; Secure");
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// `GET /api/v1/auth/session`：返回当前会话 CSRF 与到期。
pub async fn session(session: Option<Extension<AuthenticatedSession>>) -> Response {
    let Some(Extension(session)) = session else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };
    Json(json!({
        "csrf_token": session.info.csrf_token,
        "expires_at_unix": session.info.expires_at_unix,
    }))
    .into_response()
}
