//! 路由装配与全局中间件（安全头/CSP/`Cache-Control`；统一 404/405 JSON 错误）。
//!
//! 装配顺序：
//! - `/healthz`（`GET`；免认证）；
//! - [`routes::public_api_routes`]：`POST /api/v1/auth/login`（免会话/免 CSRF）；
//! - [`routes::protected_api_routes`]：需认证 API 路由（登录/登出/会话、文件浏览
//!   `/fs/roots`+`/fs/list`、媒体流 `GET/HEAD /media`、设置 `GET/PATCH /settings`、
//!   FFmpeg `GET /ffmpeg`/`PUT /ffmpeg/versions`/`POST /ffmpeg/scan`/
//!   `GET /ffmpeg/capabilities`、编码队列自恢复 `GET/PUT /queue/recovery`），外层挂
//!   [`require_csrf`]（非安全方法要求 `X-CSRF-Token` + Origin 允许；GET/HEAD 跳过）；
//!   已并入预设（列表/schema/预览/裁剪预览/导入导出/用户 CRUD/排序）与
//!   `POST /queue/files`（导入路由单独收紧到 1 MiB 体限，其余沿用 2 MiB 默认体限）；
//!   已并入队列（`GET /queue`、`POST /queue/actions`、`PUT /queue/order`）与
//!   任务（`GET/PATCH /tasks/{id}`、`GET /tasks/{id}/log`、`GET /tasks/{id}/log/export`）；
//!   队列动作/排序/任务补丁的 CSRF+Origin 由本层统一强制；
//!   并入 `GET /events`（SSE；GET 跳过 CSRF）与 `POST/DELETE /tasks/{id}/log`
//!   （日志订阅/退订；CSRF+Origin 由本层统一强制）；SSE 响应由 handler 显式设置
//!   `Cache-Control: no-cache`（`api_no_store` 保留显式值）与 `X-Accel-Buffering: no`；
//!   并入工具（`GET /tools/capabilities`、`POST /tools/probe`、
//!   `POST /tools/probe/raw`（补遗 raw ffprobe，受保护层统一要求 CSRF+Origin）、六工具
//!   `POST /tools/{tool}/plan|run`、`GET/DELETE /tools/runs/{run_id}`、
//!   `GET /tools/runs/{run_id}/bitrate/files/{index}/points`（终态比特率采样点分页）；
//!   工具写路由的 CSRF+Origin 由本层统一强制）；
//!   并入质量评测页持久化（`GET /quality/page`、`PUT /quality/page/config`、
//!   `POST /quality/page/clear`、`POST /quality/page/remove`；服务端 `<data>/QualityPage.json`
//!   规范化视图/配置保存/清除记录/移除文件，写路由 CSRF+Origin 由本层统一强制）；
//!   并入监控（`GET /monitor`）、基准（`POST /benchmark/runs`、
//!   `GET/DELETE /benchmark/runs/{id}`；写路由 CSRF+Origin 由本层统一强制）与关于
//!   （`GET /about`）；
//! - 全局挂 [`require_session`]：`/api`/`/api/*` 除登录端点外需有效会话 Cookie，其它
//!   （`/healthz`、SPA 静态资源）保持公开；位于 `api_no_store`/安全头层内层，使 401/403
//!   同样带 `Cache-Control: no-store` 与安全头；
//! - 未匹配的 `/api`/`/api/*`/`/healthz/*` 路径经 [`routes::static_files::spa_fallback`]
//!   返回 JSON 404（不回退 SPA）；其余路径走静态 SPA；
//! - 已知路径的错误方法 → 405 JSON `method_not_allowed`（`Allow` 头由 axum 保留）；
//! - 全局层：API（`/api`* 与 `/healthz`*）响应默认 `Cache-Control: no-store`
//!   （handler 显式设置时保留，如 SSE 的 `no-cache`）；
//!   全部响应（含错误/静态/404/405）添加安全头与 CSP。
//!
//! **新增路由注意**：新增路由必须并入本函数中的 `merge`/`route`（位于
//! `.method_not_allowed_fallback(...)` 之前），否则该路由的错误方法不会得到 405 JSON。

use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::routes as api_routes;
use tower_http::set_header::SetResponseHeaderLayer;

use crate::auth::middleware::{require_csrf, require_session};
use crate::error::WebError;
use crate::routes;
use crate::state::AppState;

/// 固定 CSP（逐字一致）：
/// `default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:;
/// style-src 'self' 'unsafe-inline'; connect-src 'self'; script-src 'self' 'wasm-unsafe-eval'`。
///
/// `script-src 'self' 'wasm-unsafe-eval'` 是实例化 WebAssembly 所必需（不含 `'unsafe-eval'`、
/// 内联脚本与第三方域；`'self'` 限制脚本/模块只能同源加载，外部 app.js 无内联脚本）；
/// `connect-src 'self'` 同时覆盖 fetch 与 SSE；`style-src` 保留 `'unsafe-inline'` 以允许
/// index 的内联 `<style>` 样式块。
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; connect-src 'self'; script-src 'self' 'wasm-unsafe-eval'";

/// 构造完整 Web 路由（`/healthz`、API、静态 SPA；全局安全头/缓存策略）。
pub fn build_router(state: Arc<AppState>) -> Router {
    // 受保护 API：非安全方法统一 CSRF+Origin 校验（require_session 在外层全局先执行）。
    let protected_api = routes::protected_api_routes().layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        require_csrf,
    ));

    Router::new()
        .route(api_routes::HEALTHZ, get(routes::health::healthz))
        .merge(routes::public_api_routes())
        .merge(protected_api)
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(routes::static_files::spa_fallback)
        // 会话认证：/api 下除登录端点外均需会话（静态/健康/SPA 公开）。
        // 放在 api_no_store 与安全头层内层，401/403 也会补齐这些响应头。
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_session,
        ))
        // API 响应（成功/错误/404/405）统一 no-store。
        .layer(middleware::from_fn(api_no_store))
        // 安全头（覆盖全部响应，含 fallback 与 405）。
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CONTENT_SECURITY_POLICY),
        ))
        .with_state(state)
}

/// 已知路径但方法不匹配时的统一 405 JSON（`Allow` 头由 axum `MethodRouter` 补齐）。
async fn method_not_allowed() -> WebError {
    WebError::from_code(ErrorCode::MethodNotAllowed)
}

/// API（`/api`* 与 `/healthz`*）响应默认 `Cache-Control: no-store`。
///
/// 仅在 handler 未显式设置 `Cache-Control` 时补齐：错误信封与 `/healthz` 已自带
/// `no-store`；SSE `/api/v1/events` 可显式设置 `no-cache`（避免长连接被缓存）。
async fn api_no_store(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let mut response = next.run(request).await;
    let is_api = path == "/api"
        || path.starts_with("/api/")
        || path == "/healthz"
        || path.starts_with("/healthz/");
    if is_api && !response.headers().contains_key(header::CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}
