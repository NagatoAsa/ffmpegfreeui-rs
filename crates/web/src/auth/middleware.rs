//! 认证/CSRF 中间件。
//!
//! - [`require_session`]：全局中间件。仅 `/api`、`/api/*` 需要会话；`POST /auth/login`
//!   （按路径整条豁免，保证错误方法仍是 405）与 `/healthz`、SPA/静态资源保持公开。
//!   其余 API（含 SSE/媒体/文件/预设 schema/about/未来路由）未带有效会话 Cookie →
//!   401 `unauthenticated`。有效会话写入请求扩展 [`AuthenticatedSession`]。
//! - [`require_csrf`]：挂在 [`crate::routes::protected_api_routes`] 外层。安全方法
//!   （GET/HEAD/OPTIONS）跳过；其余要求 `X-CSRF-Token` 与会话令牌恒时相等，且 Origin
//!   允许。失败 403 `csrf_failed` / `origin_not_allowed`。先校验 CSRF、再校验 Origin。
//! - Origin 校验只读取 `Origin` 与 `Host` 头；**不读取任何 `X-Forwarded-*`**。
//! - 仅读取 Cookie 头里的会话 ID（`ffmpegfreeui_session`）；不解析 `Authorization`。
//! - 登录路由的限速对端 IP 由 [`PeerAddr`] 提取（`ConnectInfo<SocketAddr>` 扩展；缺失时
//!   回退 `0.0.0.0`，仅用于直接路由测试/嵌入调用；真实服务必须用
//!   `into_make_service_with_connect_info::<SocketAddr>()`）。

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::routes as api_routes;

use super::csrf::{CSRF_HEADER_NAME, origin_allowed};
use super::session::{AuthenticatedSession, SESSION_COOKIE_NAME, parse_cookie};
use crate::error::WebError;
use crate::state::AppState;

/// 请求对端 IP 提取器（连接信息来自 `ConnectInfo<SocketAddr>` 扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddr(pub IpAddr);

impl<S> FromRequestParts<S> for PeerAddr
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        Ok(Self(peer))
    }
}

/// `/api` 或 `/api/*`（`/healthz` 与 SPA 静态路径不算 API）。
fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// 登录端点路径（免会话/免 CSRF；错误方法仍由路由层返回 405）。
fn is_login_path(path: &str) -> bool {
    path == api_routes::AUTH_LOGIN
}

enum SingleHeader<'a> {
    Missing,
    Single(&'a str),
    Invalid,
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> SingleHeader<'a> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (None, _) => SingleHeader::Missing,
        (Some(value), None) => match value.to_str() {
            Ok(text) => SingleHeader::Single(text),
            Err(_) => SingleHeader::Invalid,
        },
        _ => SingleHeader::Invalid,
    }
}

/// 会话认证中间件：`/api/*`（登录端点除外）必须携带有效会话 Cookie。
pub async fn require_session(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    if !is_api_path(&path) || is_login_path(&path) {
        return next.run(request).await;
    }
    let sid = request
        .headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookie| parse_cookie(cookie, SESSION_COOKIE_NAME))
        .map(str::to_owned);
    let Some(sid) = sid else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };
    let Some(info) = state.auth.session(&sid) else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };
    request
        .extensions_mut()
        .insert(AuthenticatedSession { sid, info });
    next.run(request).await
}

/// CSRF+Origin 中间件：非安全方法必须带会话 CSRF 令牌且 Origin 允许。
pub async fn require_csrf(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        return next.run(request).await;
    }
    let Some(session) = request.extensions().get::<AuthenticatedSession>().cloned() else {
        return WebError::from_code(ErrorCode::Unauthenticated).into_response();
    };

    // 1) 会话 CSRF 令牌（恒时比较；缺失/多值/错误一律 csrf_failed）。
    let csrf_token = match single_header(request.headers(), CSRF_HEADER_NAME) {
        SingleHeader::Single(value) => Some(value),
        SingleHeader::Missing | SingleHeader::Invalid => None,
    };
    if !csrf_token.is_some_and(|token| state.auth.validate_csrf(&session.sid, token)) {
        return WebError::from_code(ErrorCode::CsrfFailed).into_response();
    }

    // 2) Origin（缺失由 CSRF 把关；存在时 host:port 与 Host 一致或完整 origin 在列表）。
    let origin = match single_header(request.headers(), header::ORIGIN.as_str()) {
        SingleHeader::Missing => None,
        SingleHeader::Single(value) => Some(value),
        SingleHeader::Invalid => {
            return WebError::from_code(ErrorCode::OriginNotAllowed).into_response();
        }
    };
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    if !origin_allowed(origin, host, &state.config.allowed_origins) {
        return WebError::from_code(ErrorCode::OriginNotAllowed).into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_path_classification_keeps_healthz_and_spa_public() {
        assert!(is_api_path("/api"));
        assert!(is_api_path("/api/v1/queue"));
        assert!(is_api_path("/api/v1/auth/session"));
        assert!(!is_api_path("/apiary"));
        assert!(!is_api_path("/healthz"));
        assert!(!is_api_path("/queue"));
        assert!(!is_api_path("/assets/app.js"));
        assert!(is_login_path(api_routes::AUTH_LOGIN));
        assert!(!is_login_path("/api/v1/auth/login/"));
        assert!(!is_login_path("/api/v1/auth/logout"));
        assert!(!is_login_path("/api/v1/auth/session"));
    }
}
