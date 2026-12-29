//! Web 路由模块。
//!
//! - `health`（`/healthz`）、`static_files`（SPA 静态资源回退）、`auth`（登录/登出/会话）；
//! - `fs`（`/fs/roots`、`/fs/list`）、`media`（`/media` Range 流）；
//! - `settings`（`GET/PATCH /settings`）、`ffmpeg`（`/ffmpeg`、`/ffmpeg/versions`、
//!   `/ffmpeg/scan`、`/ffmpeg/capabilities`）、`queue_recovery`（`/queue/recovery`）；
//! - `presets`（`GET/POST /presets*`、schema、preview、clip-preview、import、user CRUD/
//!   copy/rename/export/order）与 `queue_files`（`POST /queue/files`）；
//! - `queue`（`GET /queue`、`POST /queue/actions`、`PUT /queue/order`）与 `tasks`
//!   （`GET/PATCH /tasks/{id}`、`GET /tasks/{id}/log`、`GET /tasks/{id}/log/export`），
//!   `POST/DELETE /tasks/{id}/log`（日志订阅/退订）见 `task_log`；
//! - `events`（`GET /events` SSE）与 `task_log`（`POST/DELETE /tasks/{id}/log`）；
//! - `tools`（`GET /tools/capabilities`、`POST /tools/probe`、六工具
//!   `POST /tools/{tool}/plan|run`、`GET/DELETE /tools/runs/{run_id}`、
//!   `GET /tools/runs/{run_id}/bitrate/files/{index}/points`）；
//! - `quality_page`（`GET /quality/page`、`PUT /quality/page/config`、
//!   `POST /quality/page/clear`、`POST /quality/page/remove`：服务端 `<data>/QualityPage.json`
//!   规范化视图/配置保存/清除记录/移除文件；写方法 CSRF+Origin 由受保护层统一强制）；
//! - `monitor`（`GET /monitor`）、`benchmark`（`POST /benchmark/runs`、
//!   `GET/DELETE /benchmark/runs/{id}`）与 `about`（`GET /about`）；
//! - 在 [`public_api_routes`]（仅登录端点）或 [`protected_api_routes`]
//!   （需会话认证；`router.rs` 在其外层挂 `require_session` 与 `require_csrf`）追加各自路由；
//!   路由路径统一引用 `ffmpegfreeui_rs_service::api::routes` 常量。
//!
//! `protected_api_routes` 中的非安全方法由 `router.rs` 统一叠加 `require_csrf`/Origin 校验，
//! 后续 handler 无需重复实现 CSRF/Origin 检查。

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post, put};
use ffmpegfreeui_rs_service::api::routes as api_routes;

use crate::error::PRESET_IMPORT_BODY_LIMIT;
use crate::state::AppState;

pub mod about;
pub mod auth;
pub mod benchmark;
pub mod events;
pub mod ffmpeg;
pub mod fs;
pub mod health;
pub mod media;
pub mod monitor;
pub mod presets;
pub mod quality_page;
pub mod queue;
pub mod queue_files;
pub mod queue_recovery;
pub mod settings;
pub mod static_files;
pub mod task_log;
pub mod tasks;
pub mod tools;

/// 免认证 API 路由（仅登录端点；`/healthz` 单独注册）。
pub fn public_api_routes() -> Router<Arc<AppState>> {
    Router::new().route(api_routes::AUTH_LOGIN, post(auth::login))
}

/// 需认证 API 路由（非安全方法由 `router.rs` 统一叠加 CSRF+Origin 校验）。
///
/// 注册登录/登出/会话；在此追加自己的路由。
pub fn protected_api_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(api_routes::AUTH_LOGOUT, post(auth::logout))
        .route(api_routes::AUTH_SESSION, get(auth::session))
        .route(api_routes::FS_ROOTS, get(fs::roots))
        .route(api_routes::FS_LIST, get(fs::list))
        .route(api_routes::MEDIA, get(media::media))
        .route(
            api_routes::SETTINGS,
            get(settings::get_settings).patch(settings::patch_settings),
        )
        .route(api_routes::FFMPEG, get(ffmpeg::get_ffmpeg))
        .route(api_routes::FFMPEG_SCAN, post(ffmpeg::scan))
        .route(api_routes::FFMPEG_VERSIONS, put(ffmpeg::update_versions))
        .route(api_routes::FFMPEG_CAPABILITIES, get(ffmpeg::capabilities))
        .route(
            api_routes::QUEUE_RECOVERY,
            get(queue_recovery::get_recovery).put(queue_recovery::put_recovery),
        )
        // ---- 预设 / schema / 预览 / 裁剪预览 / 导入导出 / 用户 CRUD / 排序 ----
        .route(api_routes::PRESETS, get(presets::list))
        .route(api_routes::PRESETS_SCHEMA, get(presets::schema))
        .route(api_routes::PRESETS_PREVIEW, post(presets::preview))
        .route(
            api_routes::PRESETS_CLIP_PREVIEW,
            post(presets::clip_preview),
        )
        .route(
            api_routes::PRESETS_IMPORT,
            post(presets::import).layer(DefaultBodyLimit::max(PRESET_IMPORT_BODY_LIMIT)),
        )
        .route(api_routes::PRESETS_USER, post(presets::save_new))
        .route(
            api_routes::PRESETS_USER_ITEM,
            get(presets::get_user)
                .put(presets::save_user)
                .delete(presets::delete_user),
        )
        .route(
            api_routes::PRESETS_COMMUNITY_ITEM,
            get(presets::get_community),
        )
        .route(api_routes::PRESETS_BUILTIN_ITEM, get(presets::get_builtin))
        .route(api_routes::PRESETS_USER_COPY, post(presets::copy_user))
        .route(api_routes::PRESETS_USER_RENAME, post(presets::rename_user))
        .route(api_routes::PRESETS_USER_EXPORT, get(presets::export_user))
        .route(api_routes::PRESETS_ORDER, put(presets::put_order))
        // ---- 入队（严格二选一、媒体根/输出根预校验、零任务/零预设写入） ----
        .route(api_routes::QUEUE_FILES, post(queue_files::enqueue_files))
        // ---- 队列快照/动作/完整排序、任务详情/重命名/自动开始、日志快照/导出 ----
        .route(api_routes::QUEUE, get(queue::get_queue))
        .route(api_routes::QUEUE_ACTIONS, post(queue::queue_actions))
        .route(api_routes::QUEUE_ORDER, put(queue::put_order))
        .route(
            api_routes::TASK_ITEM,
            get(tasks::get_task).patch(tasks::patch_task),
        )
        // ---- 日志订阅/退订（POST/DELETE 与 GET 同路径）与 SSE 事件流 ----
        .route(
            api_routes::TASK_LOG,
            get(tasks::get_task_log)
                .post(task_log::subscribe_log)
                .delete(task_log::unsubscribe_log),
        )
        .route(api_routes::TASK_LOG_EXPORT, get(tasks::export_task_log))
        .route(api_routes::EVENTS, get(events::events))
        // ---- 工具能力/探测/六工具 plan/run 与后台运行状态/取消 ----
        .route(api_routes::TOOLS_CAPABILITIES, get(tools::capabilities))
        .route(api_routes::TOOLS_PROBE, post(tools::probe))
        .route(api_routes::TOOLS_PROBE_RAW, post(tools::probe_raw))
        .route(api_routes::TOOLS_TOOL_PLAN, post(tools::plan))
        .route(api_routes::TOOLS_TOOL_RUN, post(tools::run))
        .route(
            api_routes::TOOLS_RUN_ITEM,
            get(tools::run_status).delete(tools::cancel_run),
        )
        .route(
            api_routes::TOOLS_RUN_BITRATE_POINTS,
            get(tools::bitrate_points),
        )
        // ---- VMAF 逐模型检查（POST 启动/GET 快照/DELETE 取消） ----
        .route(
            api_routes::TOOLS_VMAF_MODEL_CHECK,
            get(tools::vmaf_model_check_status)
                .post(tools::start_vmaf_model_check)
                .delete(tools::cancel_vmaf_model_check),
        )
        // ---- 质量评测页持久化（服务端唯一写入；GET/PUT 配置/POST 清除/移除） ----
        .route(api_routes::QUALITY_PAGE, get(quality_page::get_page))
        .route(
            api_routes::QUALITY_PAGE_CONFIG,
            put(quality_page::put_config),
        )
        .route(api_routes::QUALITY_PAGE_CLEAR, post(quality_page::clear))
        .route(api_routes::QUALITY_PAGE_REMOVE, post(quality_page::remove))
        // ---- 监控、基准测试与关于 ----
        .route(api_routes::MONITOR, get(monitor::get_monitor))
        .route(api_routes::BENCHMARK_RUNS, post(benchmark::start))
        .route(
            api_routes::BENCHMARK_RUN_ITEM,
            get(benchmark::status).delete(benchmark::cancel),
        )
        .route(api_routes::ABOUT, get(about::get_about))
}
