//! WebUI 服务（独立二进制 `ffmpegfreeui-rs-web`，v0.11.1 Web 例外：仅本 crate 允许
//! `axum`/`tokio`/网络与新增依赖；桌面不链接）。
//!
//! 模块：
//! - [`config`]：CLI/env 解析（`--data-dir`/`--bind`/`--static-dir`/`--web-no-auth`/
//!   `--health-check`/`--version`/`--help`）；
//! - [`auth`]：密码来源/Argon2id/`web-auth.json`、内存会话、CSRF+Origin、登录限速、JSONL
//!   审计与 `require_session`/`require_csrf` 中间件；
//! - [`error`]：统一错误信封 `{"error":{"code","message","details"?}}` 与 `JsonBody`
//!   （2 MiB 默认体限、`413 json_too_large`）；
//! - [`state`]：`AppState` 与启动装配（顺序见模块文档）；
//! - [`router`]：路由装配、安全头/CSP/`Cache-Control`、统一 404/405；
//! - [`routes`]：`/healthz`、静态 SPA、登录/登出/会话（各功能 API 在此装配）；
//! - [`sse`]：`EventHub` 环形缓冲/重放/`resync`/定向日志/订阅引用计数与 `EventPump`；
//! - [`shutdown`]：`run`、信号/优雅关闭、退出码与 `--health-check`。
//!
//! 后续扩展点：`AppState::events`（`ServiceEventBus`）→ `EventHub`；
//! 受保护 API 路由统一注册在 `routes::protected_api_routes`（自动获得会话 + CSRF/Origin）。

#![forbid(unsafe_code)]

pub mod auth;
pub mod config;
pub mod error;
pub mod router;
pub mod routes;
pub mod shutdown;
pub mod sse;
pub mod state;

pub use auth::{AuthError, AuthService, LoginError, LoginSuccess, SessionInfo};
pub use config::{ConfigError, WebConfig};
pub use error::{JSON_BODY_LIMIT, JsonBody, PRESET_IMPORT_BODY_LIMIT, WebError};
pub use router::build_router;
pub use shutdown::{
    GRACEFUL_SHUTDOWN_TIMEOUT, HEALTH_CHECK_TIMEOUT, StartupError, run, run_health_check,
};
pub use state::{AppState, Bootstrap};

/// 日志前缀（stderr；与桌面 `[ffmpegfreeui-rs]` 区分）。
pub(crate) const LOG_PREFIX: &str = "[ffmpegfreeui-rs-web]";
