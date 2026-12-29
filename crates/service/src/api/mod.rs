//! 已冻结的 HTTP/SSE API 契约。
//!
//! 本模块只包含纯类型、常量与纯映射函数（无 HTTP/网络/异步依赖）：
//! - 错误码/错误信封：[`error`]；
//! - 9 个 SSE 事件名与 data DTO：[`events`]；
//! - 队列/任务/日志 DTO 与 `task_dto`/`log_entry_dto`：[`queue`]；
//! - 设置/PATCH 白名单/revision DTO：[`settings`]；
//! - 预设/预览/schema DTO 与 `preset_schema()` 重导出：[`presets`]；
//! - FFmpeg 版本/能力、文件浏览、工具、监控、基准、关于 DTO：[`ffmpeg`]、[`files`]、
//!   [`tools`]（契约见 [`monitor`]/[`benchmark`]/[`about`]）。
//!
//! 路由常量集中在 [`routes`]（API 路由含 `/api/v1` 前缀；`healthz` 为例外根路径）。
//! 本模块所有 DTO 的 JSON 字段均为 snake_case；可选字段缺省时省略（`?` 语义）。

pub mod about;
pub mod benchmark;
pub mod error;
pub mod events;
pub mod ffmpeg;
pub mod files;
pub mod monitor;
pub mod presets;
pub mod queue;
pub mod settings;
pub mod tools;

pub use about::*;
pub use benchmark::*;
pub use error::{ApiError, ErrorBody, ErrorCode, ErrorResponse};
pub use events::*;
pub use ffmpeg::*;
pub use files::*;
pub use monitor::*;
pub use presets::*;
pub use queue::*;
pub use settings::*;
pub use tools::*;

/// API 版本号（`API_BASE` 的版本段，如 `v1`）。
pub const API_VERSION: &str = "v1";

/// API 基路径（`/healthz` 为例外根路径）。
pub const API_BASE: &str = "/api/v1";

/// Web 副标题（固定值；不含 `egui`/原项目名，与桌面 `core::PRODUCT_SUBTITLE` 区分）。
pub const PRODUCT_SUBTITLE_WEB: &str = "FFmpeg 图形界面（WebUI）";

/// 全部路由路径常量（`/api/v1/{...}`；`healthz` 为根路径）。
///
/// `{...}` 为路径参数占位符（与路径表逐项对应；`{name}`/`{id}`/`{run_id}`/
/// `{tool}` 由 Web 路由按框架语法绑定）。
pub mod routes {
    /// `GET /healthz`（免认证；非 `/api/v1`）。
    pub const HEALTHZ: &str = "/healthz";

    /// `POST /auth/login`（免认证）。
    pub const AUTH_LOGIN: &str = "/api/v1/auth/login";
    /// `POST /auth/logout`（204）。
    pub const AUTH_LOGOUT: &str = "/api/v1/auth/logout";
    /// `GET /auth/session`。
    pub const AUTH_SESSION: &str = "/api/v1/auth/session";

    /// `GET/PATCH /settings`（PATCH 需并发控制）。
    pub const SETTINGS: &str = "/api/v1/settings";

    /// `GET /ffmpeg`。
    pub const FFMPEG: &str = "/api/v1/ffmpeg";
    /// `POST /ffmpeg/scan`。
    pub const FFMPEG_SCAN: &str = "/api/v1/ffmpeg/scan";
    /// `PUT /ffmpeg/versions`。
    pub const FFMPEG_VERSIONS: &str = "/api/v1/ffmpeg/versions";
    /// `GET /ffmpeg/capabilities`。
    pub const FFMPEG_CAPABILITIES: &str = "/api/v1/ffmpeg/capabilities";

    /// `GET /presets`。
    pub const PRESETS: &str = "/api/v1/presets";
    /// `GET /presets/schema`。
    pub const PRESETS_SCHEMA: &str = "/api/v1/presets/schema";
    /// `POST /presets/preview`。
    pub const PRESETS_PREVIEW: &str = "/api/v1/presets/preview";
    /// `POST /presets/clip-preview`。
    pub const PRESETS_CLIP_PREVIEW: &str = "/api/v1/presets/clip-preview";
    /// `POST /presets/import`（可选 `?name=`）。
    pub const PRESETS_IMPORT: &str = "/api/v1/presets/import";
    /// `POST /presets/user`。
    pub const PRESETS_USER: &str = "/api/v1/presets/user";
    /// `GET/PUT/DELETE /presets/user/{name}`。
    pub const PRESETS_USER_ITEM: &str = "/api/v1/presets/user/{name}";
    /// `GET /presets/community/{name}`。
    pub const PRESETS_COMMUNITY_ITEM: &str = "/api/v1/presets/community/{name}";
    /// `GET /presets/builtin/{name}`。
    pub const PRESETS_BUILTIN_ITEM: &str = "/api/v1/presets/builtin/{name}";
    /// `POST /presets/user/{name}/copy`。
    pub const PRESETS_USER_COPY: &str = "/api/v1/presets/user/{name}/copy";
    /// `POST /presets/user/{name}/rename`。
    pub const PRESETS_USER_RENAME: &str = "/api/v1/presets/user/{name}/rename";
    /// `GET /presets/user/{name}/export`。
    pub const PRESETS_USER_EXPORT: &str = "/api/v1/presets/user/{name}/export";
    /// `PUT /presets/order`（204）。
    pub const PRESETS_ORDER: &str = "/api/v1/presets/order";

    /// `GET /queue`。
    pub const QUEUE: &str = "/api/v1/queue";
    /// `POST /queue/files`（202）。
    pub const QUEUE_FILES: &str = "/api/v1/queue/files";
    /// `POST /queue/actions`。
    pub const QUEUE_ACTIONS: &str = "/api/v1/queue/actions";
    /// `PUT /queue/order`（204）。
    pub const QUEUE_ORDER: &str = "/api/v1/queue/order";
    /// `GET/PUT /queue/recovery`。
    pub const QUEUE_RECOVERY: &str = "/api/v1/queue/recovery";

    /// `GET/PATCH /tasks/{id}`。
    pub const TASK_ITEM: &str = "/api/v1/tasks/{id}";
    /// `GET/POST/DELETE /tasks/{id}/log`。
    pub const TASK_LOG: &str = "/api/v1/tasks/{id}/log";
    /// `GET /tasks/{id}/log/export`。
    pub const TASK_LOG_EXPORT: &str = "/api/v1/tasks/{id}/log/export";

    /// `GET /events`（SSE）。
    pub const EVENTS: &str = "/api/v1/events";

    /// `GET /fs/roots`。
    pub const FS_ROOTS: &str = "/api/v1/fs/roots";
    /// `GET /fs/list?path=`。
    pub const FS_LIST: &str = "/api/v1/fs/list";
    /// `GET/HEAD /media?path=`（支持 Range）。
    pub const MEDIA: &str = "/api/v1/media";

    /// `GET /tools/capabilities`。
    pub const TOOLS_CAPABILITIES: &str = "/api/v1/tools/capabilities";
    /// `POST /tools/probe`。
    pub const TOOLS_PROBE: &str = "/api/v1/tools/probe";
    /// `POST /tools/probe/raw`（additive raw ffprobe 输出）。
    pub const TOOLS_PROBE_RAW: &str = "/api/v1/tools/probe/raw";
    /// `POST /tools/{tool}/plan`。
    pub const TOOLS_TOOL_PLAN: &str = "/api/v1/tools/{tool}/plan";
    /// `POST /tools/{tool}/run`。
    pub const TOOLS_TOOL_RUN: &str = "/api/v1/tools/{tool}/run";
    /// `GET/DELETE /tools/runs/{run_id}`。
    pub const TOOLS_RUN_ITEM: &str = "/api/v1/tools/runs/{run_id}";
    /// `GET /tools/runs/{run_id}/bitrate/files/{index}/points`（终态比特率采样点分页）。
    pub const TOOLS_RUN_BITRATE_POINTS: &str =
        "/api/v1/tools/runs/{run_id}/bitrate/files/{index}/points";
    /// `GET/POST/DELETE /tools/vmaf-model-check`。
    pub const TOOLS_VMAF_MODEL_CHECK: &str = "/api/v1/tools/vmaf-model-check";

    /// `GET /quality/page`（规范化页面视图：document/active_run_id/evaluation_run_id/blocked）。
    pub const QUALITY_PAGE: &str = "/api/v1/quality/page";
    /// `PUT /quality/page/config`（保存页面配置，保留 evaluation；204）。
    pub const QUALITY_PAGE_CONFIG: &str = "/api/v1/quality/page/config";
    /// `POST /quality/page/clear`（清除记录，保留候选/配置；204）。
    pub const QUALITY_PAGE_CLEAR: &str = "/api/v1/quality/page/clear";
    /// `POST /quality/page/remove`（移除文件/全部：候选与记录同时移除；204）。
    pub const QUALITY_PAGE_REMOVE: &str = "/api/v1/quality/page/remove";

    /// `GET /monitor`。
    pub const MONITOR: &str = "/api/v1/monitor";
    /// `POST /benchmark/runs`（202）。
    pub const BENCHMARK_RUNS: &str = "/api/v1/benchmark/runs";
    /// `GET/DELETE /benchmark/runs/{id}`。
    pub const BENCHMARK_RUN_ITEM: &str = "/api/v1/benchmark/runs/{id}";

    /// `GET /about`。
    pub const ABOUT: &str = "/api/v1/about";

    /// 工具路由 `{tool}` 允许的 6 个静态值（顺序与桌面工具导航一致）。
    pub const TOOL_NAMES: [&str; 6] = ["concat", "mux", "extract", "quality", "bitrate", "whisper"];
}
