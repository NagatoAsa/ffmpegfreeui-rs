//! 任务详情/修改/日志路由。
//!
//! - `GET /api/v1/tasks/{id}` → `TaskDetailDto`：`task`（列表 DTO）、`preset`（完整
//!   预设，由 `QueueView` 预设备注 JSON 还原；命令行任务省略）、`steps`（步骤列表）；
//!   **不含日志**；不存在 → 404 `task_not_found`；
//! - `PATCH /api/v1/tasks/{id}`：`{name?, task_auto_start?}` 互斥可选（都给/都不给 →
//!   422 `invalid_request`）；`name` 原样透传（允许空串，展示回退输入文件名，语义同
//!   `rename_task`）；`task_auto_start` 为 bool（`set_task_auto_start`）；不存在 → 404
//!   `task_not_found`；等待引擎应用到快照后返回更新后的 `TaskDto`（超时 500，不返回旧值）；
//! - `GET /api/v1/tasks/{id}/log?after_seq=` → `{entries, next_seq}`：
//!   `QueueService::log_snapshot`（仅内存缓存；`seq` 会话内单调）；不存在任务 404；
//!   `after_seq` 大于最新 → 空 entries 且 `next_seq` 为当前游标；非法 `after_seq` → 400
//!   `bad_request`（统一 JSON 错误）；
//! - `GET /api/v1/tasks/{id}/log/export` → `text/plain; charset=utf-8` 附件：
//!   文件名 `task-<id>-log.txt`（ASCII 回退 + RFC 5987 `filename*`）；内容为当前内存日志
//!   的原始行文本（行间 `\n`、无末尾换行，与桌面「导出日志/复制当前视图」同源语义）；
//!   仅内存日志（重启后为空）；不存在任务 404；空日志返回空文本附件。
//!
//! `POST/DELETE /tasks/{id}/log`（日志订阅/退订）属 SSE 路由，本文件不注册。
//! 写路由的 CSRF+Origin 由 `router.rs` 对 `protected_api_routes` 统一强制。

use std::path::Path as StdPath;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::queue::{
    LogEntryDto, TaskDetailDto, TaskDto, TaskLogDto, TaskPatchRequest, log_category_name,
};
use ffmpegfreeui_rs_service::queue::LogEntryView;
use serde::Deserialize;

use crate::LOG_PREFIX;
use crate::error::{JsonBody, WebError};
use crate::state::AppState;

/// 任务不存在错误（404 `task_not_found`；消息含 id）。
fn task_not_found(id: &str) -> WebError {
    WebError::new(ErrorCode::TaskNotFound, format!("任务不存在：{id}"))
}

/// 当前已发布视图中的任务 DTO（`None` = 不在队列）。
fn task_dto(state: &AppState, id: &str) -> Option<TaskDto> {
    let view = state.queue.snapshot_shared();
    view.tasks
        .iter()
        .find(|task| task.dto.id == id)
        .map(|task| task.dto.clone())
}

/// `GET /api/v1/tasks/{id}`：任务详情（含预设全文与步骤，不含日志）。
pub async fn get_task(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<TaskDetailDto>, WebError> {
    state
        .queue
        .task_detail(&id)
        .map(Json)
        .ok_or_else(|| task_not_found(&id))
}

/// `PATCH` 目标字段（`name` 与 `task_auto_start` 互斥可选）。
enum TaskPatch {
    /// 重命名（允许空串）。
    Name(String),
    /// 设置单任务自动开始。
    AutoStart(bool),
}

/// 任务名称展示回退：引擎 `Task::display_name` 在名称为空/纯空白时回退输入文件名。
fn fallback_task_name(input: &str) -> String {
    StdPath::new(input)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `PATCH /api/v1/tasks/{id}`：重命名或设置单任务自动开始（返回 TaskDto）。
pub async fn patch_task(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    JsonBody(request): JsonBody<TaskPatchRequest>,
) -> Result<Json<TaskDto>, WebError> {
    let patch = match (request.name, request.task_auto_start) {
        (Some(name), None) => TaskPatch::Name(name),
        (None, Some(enabled)) => TaskPatch::AutoStart(enabled),
        (Some(_), Some(_)) => {
            return Err(WebError::new(
                ErrorCode::InvalidRequest,
                "name 与 task_auto_start 不能同时提供",
            ));
        }
        (None, None) => {
            return Err(WebError::new(
                ErrorCode::InvalidRequest,
                "必须提供 name 或 task_auto_start 之一",
            ));
        }
    };

    // 存在性检查与期望值计算在一次快照读取内完成（避免与引擎竞态导致误判 404）。
    let Some(before) = task_dto(&state, &id) else {
        return Err(task_not_found(&id));
    };
    let expected = match &patch {
        TaskPatch::Name(name) => {
            // 空名/纯空白：引擎允许并原样保存，展示回退输入文件名（3FUI 标签编辑语义）。
            let expected = if name.trim().is_empty() {
                fallback_task_name(&before.input)
            } else {
                name.clone()
            };
            state.queue.rename_task(&id, name.clone());
            Expected::Name(expected)
        }
        TaskPatch::AutoStart(enabled) => {
            state.queue.set_task_auto_start(&id, *enabled);
            Expected::AutoStart(*enabled)
        }
    };

    // 等待引擎处理并发布快照后返回更新后的 TaskDto（不返回命令下发前的旧值）。
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let view = state.queue.snapshot_shared();
        let Some(task) = view.tasks.iter().find(|task| task.dto.id == id) else {
            return Err(task_not_found(&id));
        };
        let matched = match &expected {
            Expected::Name(name) => task.dto.name == *name,
            Expected::AutoStart(enabled) => task.dto.allow_auto_start == *enabled,
        };
        if matched {
            return Ok(Json(task.dto.clone()));
        }
        if Instant::now() >= deadline {
            eprintln!("{LOG_PREFIX} [错误] 等待任务补丁生效超时：{id}");
            return Err(WebError::from_code(ErrorCode::Internal));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 等待任务补丁生效的期望值。
enum Expected {
    /// 期望展示名称（空名已换算为输入文件名回退）。
    Name(String),
    /// 期望单任务自动开始开关。
    AutoStart(bool),
}

/// `GET /tasks/{id}/log` 查询参数（`after_seq` 缺省 = 0，即全部当前日志）。
#[derive(Debug, Default, Deserialize)]
pub struct LogQuery {
    /// 只返回 `seq > after_seq` 的日志条目（`after_seq` 续传游标）。
    #[serde(default)]
    pub after_seq: Option<u64>,
}

/// 日志视图条目 → 契约 [`LogEntryDto`]（`category` 为 snake_case 字符串）。
fn log_entry_dto(entry: LogEntryView) -> LogEntryDto {
    LogEntryDto {
        seq: entry.seq,
        time: entry.time,
        category: log_category_name(entry.category).to_owned(),
        text: entry.text,
    }
}

/// `GET /api/v1/tasks/{id}/log?after_seq=`：当前内存日志快照（重同步用，不订阅）。
pub async fn get_task_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    query: Result<Query<LogQuery>, QueryRejection>,
) -> Result<Json<TaskLogDto>, WebError> {
    // 统一 JSON 错误：非法 after_seq（非数字/负数/小数）→ 400 bad_request。
    let Query(query) = query.map_err(|_| WebError::from_code(ErrorCode::BadRequest))?;
    let Some((entries, next_seq)) = state.queue.log_snapshot(&id, query.after_seq) else {
        return Err(task_not_found(&id));
    };
    Ok(Json(TaskLogDto {
        entries: entries.into_iter().map(log_entry_dto).collect(),
        next_seq,
    }))
}

/// ASCII 安全 id 片段（`Content-Disposition` 的 `filename="..."` 回退）：保留 ASCII 字母
/// 数字与 `-`/`_`，其余替换为 `_`（空则 `task`）。
fn ascii_safe_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "task".to_owned()
    } else {
        cleaned
    }
}

/// RFC 5987 `filename*` 百分号编码（UTF-8；仅保留 unreserved `A-Za-z0-9-._~`）。
fn percent_encode_rfc5987(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// `Content-Disposition: attachment; filename="task-<safe>-log.txt"; filename*=UTF-8''<pct>`。
fn log_export_disposition(id: &str) -> String {
    let safe = format!("task-{}-log.txt", ascii_safe_id(id));
    let encoded = percent_encode_rfc5987(&format!("task-{id}-log.txt"));
    format!("attachment; filename=\"{safe}\"; filename*=UTF-8''{encoded}")
}

/// `GET /api/v1/tasks/{id}/log/export`：当前内存日志的文本附件。
///
/// 内容与桌面导出/复制同源：日志条目原始文本按行以 `\n` 连接、无末尾换行；空日志返回空
/// 文本附件。仅读取内存日志缓存（重启后为空）。
pub async fn export_task_log(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let Some((entries, _next_seq)) = state.queue.log_snapshot(&id, None) else {
        return Err(task_not_found(&id));
    };
    let text = entries
        .iter()
        .map(|entry| entry.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let disposition = HeaderValue::from_str(&log_export_disposition(&id))
        .map_err(|_| WebError::from_code(ErrorCode::Internal))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from(text))
        .map_err(|_| WebError::from_code(ErrorCode::Internal))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_export_disposition_uses_task_id_filename_and_safe_fallback() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            log_export_disposition(id),
            format!(
                "attachment; filename=\"task-{id}-log.txt\"; filename*=UTF-8''task-{id}-log.txt"
            )
        );
        // 非 ASCII/带引号/分号的 id 不得破坏头部格式：ASCII 回退替换、filename* 百分号编码。
        let weird = "任务\"1;x";
        let disposition = log_export_disposition(weird);
        assert!(disposition.starts_with("attachment; filename=\"task-"));
        assert!(disposition.contains("filename*=UTF-8''task-%E4%BB%BB%E5%8A%A1%221%3Bx-log.txt"));
        assert_eq!(
            disposition.matches('"').count(),
            2,
            "只有 filename 的引号对：{disposition}"
        );
        assert!(!disposition.contains("任务"));
        assert_eq!(ascii_safe_id(""), "task");
        assert_eq!(ascii_safe_id("a-b_c"), "a-b_c");
    }
}
