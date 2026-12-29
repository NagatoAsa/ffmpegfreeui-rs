//! 质量评测页持久化 API 路由（服务端 `<data>/QualityPage.json` 唯一写入者）。
//!
//! 所有路由位于受保护 API 层（会话认证；写方法由 `router.rs` 统一强制 CSRF + Origin；
//! GET 免 CSRF；响应 `Cache-Control: no-store` 由全局层补齐；JSON 请求体沿用 2 MiB 默认
//! 体限与统一错误信封）。服务端存储由 [`AppState::quality_page`] 持有，文件读写/序列化
//! 放入 `spawn_blocking`（不阻塞 async worker），错误不回显绝对路径/IO 细节。
//!
//! - `GET /api/v1/quality/page`：规范化页面视图
//!   `QualityPageViewDto`（`document`/`active_run_id`/`evaluation_run_id`/`blocked`）；
//!   blocked 仍为 200；读取/解析 IO 失败 → 500 `internal`「读取质量评测页面状态失败」；
//!   文件不存在 → `document=null` 且不创建文件；读取不写盘。
//! - `PUT /api/v1/quality/page/config`：请求体为配置对象（v4 顶层配置字段，不含保留键
//!   `version`/`evaluation`；经共享配置模型迁移/规范化）；只替换配置并保留当前
//!   evaluation；写前再校验现有文件；204 成功；409 `conflict`（活动质量运行 →
//!   `details.reason="quality_run_active"`；blocked → `details.reason="quality_page_blocked"`
//!   且消息为保留原文件固定提示）；422 `invalid_request`（非对象/保留键）；413
//!   `json_too_large`；500 `internal`「保存质量评测页面状态失败」（保留原文件/可重试内存草稿）。
//! - `POST /api/v1/quality/page/clear`：[`QualityPageClearRequest`]（`path` 省略/null = 清除
//!   全部记录）；204 成功（不存在路径幂等 no-op）；409 活动运行/blocked；422 形状非法；
//!   500 写失败。语义：匹配文件状态置 waiting、清 recent_error/cell 数据，保留配置与候选。
//! - `POST /api/v1/quality/page/remove`：[`QualityPageRemoveRequest`]（`all:true` 忽略
//!   `paths` 移除全部；`all:false` 必须提供字符串数组 `paths`）；204 成功（不存在路径幂等）；
//!   409 活动运行/blocked；422 形状非法（非对象/`all` 非布尔/`paths` 非字符串数组/
//!   `all=false` 缺 `paths`/未知字段）；500 写失败。同时从配置 candidates 与 evaluation
//!   files 移除；不访问/删除 `paths` 对应本地文件。
//!
//! 不新增错误码；写/读的 blocked、活动运行与 IO 错误均复用既有 `conflict`/
//! `invalid_request`/`internal`。`page_config`/`preserve_existing` 属于质量 run 路由，
//! 见 `routes::tools`。

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::tools::{QualityPageClearRequest, QualityPageRemoveRequest};
use ffmpegfreeui_rs_service::quality_page::{
    QUALITY_PAGE_BLOCKED_MESSAGE, QualityPageError, QualityPageStore,
};
use serde_json::{Value, json};

use crate::LOG_PREFIX;
use crate::error::{JsonBody, WebError};
use crate::state::AppState;

/// 读取页面状态失败时的固定中文消息（细节只写服务端日志）。
const READ_FAILED_MESSAGE: &str = "读取质量评测页面状态失败";
/// 保存页面配置失败时的固定中文消息。
const SAVE_FAILED_MESSAGE: &str = "保存质量评测页面状态失败";
/// 清除记录失败时的固定中文消息。
const CLEAR_FAILED_MESSAGE: &str = "清除质量评测页面记录失败";
/// 移除文件失败时的固定中文消息。
const REMOVE_FAILED_MESSAGE: &str = "移除质量评测页面文件失败";

/// 409 冲突详情（`quality_run_active` / `quality_page_blocked`）。
fn conflict_reason(reason: &str) -> Value {
    json!({ "reason": reason })
}

fn page_store(state: &AppState) -> Arc<QualityPageStore> {
    Arc::clone(&state.quality_page)
}

/// `GET /api/v1/quality/page`：当前页面的规范化视图（不写盘）。
pub async fn get_page(State(state): State<Arc<AppState>>) -> Response {
    let store = page_store(&state);
    let result = tokio::task::spawn_blocking(move || store.view()).await;
    match result {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(error)) => read_failed(error).into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 质量评测页面读取阻塞任务异常终止：{error}");
            WebError::new(ErrorCode::Internal, READ_FAILED_MESSAGE).into_response()
        }
    }
}

fn read_failed(error: QualityPageError) -> WebError {
    eprintln!("{LOG_PREFIX} [错误] {READ_FAILED_MESSAGE}：{error}");
    WebError::new(ErrorCode::Internal, READ_FAILED_MESSAGE)
}

/// `PUT /api/v1/quality/page/config`：保存配置（保留 evaluation）→ 204。
pub async fn put_config(
    State(state): State<Arc<AppState>>,
    JsonBody(value): JsonBody<Value>,
) -> Response {
    let store = page_store(&state);
    let result = tokio::task::spawn_blocking(move || store.apply_config(&value)).await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => save_failed(error).into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 保存质量评测页面状态阻塞任务异常终止：{error}");
            WebError::new(ErrorCode::Internal, SAVE_FAILED_MESSAGE).into_response()
        }
    }
}

fn save_failed(error: QualityPageError) -> WebError {
    match error {
        QualityPageError::RunActive => {
            WebError::new(ErrorCode::Conflict, "质量评测正在运行，暂不能保存页面配置")
                .with_details(conflict_reason("quality_run_active"))
        }
        QualityPageError::Blocked => {
            WebError::new(ErrorCode::Conflict, QUALITY_PAGE_BLOCKED_MESSAGE)
                .with_details(conflict_reason("quality_page_blocked"))
        }
        QualityPageError::InvalidRequest(message) => {
            WebError::new(ErrorCode::InvalidRequest, message)
        }
        QualityPageError::Io(detail) => {
            eprintln!("{LOG_PREFIX} [错误] {SAVE_FAILED_MESSAGE}：{detail}");
            WebError::new(ErrorCode::Internal, SAVE_FAILED_MESSAGE)
        }
    }
}

/// `POST /api/v1/quality/page/clear`：清除记录（保留候选/配置）→ 204。
pub async fn clear(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<QualityPageClearRequest>,
) -> Response {
    let store = page_store(&state);
    let path = request.path;
    let result = tokio::task::spawn_blocking(move || store.clear_records(path.as_deref())).await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => clear_failed(error).into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 清除质量评测页面记录阻塞任务异常终止：{error}");
            WebError::new(ErrorCode::Internal, CLEAR_FAILED_MESSAGE).into_response()
        }
    }
}

fn clear_failed(error: QualityPageError) -> WebError {
    match error {
        QualityPageError::RunActive => {
            WebError::new(ErrorCode::Conflict, "质量评测正在运行，暂不能清除页面记录")
                .with_details(conflict_reason("quality_run_active"))
        }
        QualityPageError::Blocked => {
            WebError::new(ErrorCode::Conflict, QUALITY_PAGE_BLOCKED_MESSAGE)
                .with_details(conflict_reason("quality_page_blocked"))
        }
        QualityPageError::InvalidRequest(message) => {
            WebError::new(ErrorCode::InvalidRequest, message)
        }
        QualityPageError::Io(detail) => {
            eprintln!("{LOG_PREFIX} [错误] {CLEAR_FAILED_MESSAGE}：{detail}");
            WebError::new(ErrorCode::Internal, CLEAR_FAILED_MESSAGE)
        }
    }
}

/// `POST /api/v1/quality/page/remove`：移除文件/全部（候选与记录同时移除）→ 204。
pub async fn remove(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<QualityPageRemoveRequest>,
) -> Response {
    let all = request.all;
    let paths = match (all, request.paths) {
        (true, _) => Vec::new(),
        (false, Some(paths)) => paths,
        (false, None) => {
            return WebError::new(
                ErrorCode::InvalidRequest,
                "移除文件时必须提供字符串数组 paths（或 all=true 移除全部）",
            )
            .into_response();
        }
    };
    let store = page_store(&state);
    let result = tokio::task::spawn_blocking(move || store.remove_files(&paths, all)).await;
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => remove_failed(error).into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 移除质量评测页面文件阻塞任务异常终止：{error}");
            WebError::new(ErrorCode::Internal, REMOVE_FAILED_MESSAGE).into_response()
        }
    }
}

fn remove_failed(error: QualityPageError) -> WebError {
    match error {
        QualityPageError::RunActive => {
            WebError::new(ErrorCode::Conflict, "质量评测正在运行，暂不能移除页面文件")
                .with_details(conflict_reason("quality_run_active"))
        }
        QualityPageError::Blocked => {
            WebError::new(ErrorCode::Conflict, QUALITY_PAGE_BLOCKED_MESSAGE)
                .with_details(conflict_reason("quality_page_blocked"))
        }
        QualityPageError::InvalidRequest(message) => {
            WebError::new(ErrorCode::InvalidRequest, message)
        }
        QualityPageError::Io(detail) => {
            eprintln!("{LOG_PREFIX} [错误] {REMOVE_FAILED_MESSAGE}：{detail}");
            WebError::new(ErrorCode::Internal, REMOVE_FAILED_MESSAGE)
        }
    }
}
