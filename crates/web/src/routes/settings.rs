//! 设置 revision 与 PATCH 路由。
//!
//! - `GET /api/v1/settings` → `{settings, revision}` + `ETag: "<sha256>"`：`settings` 保持
//!   core `Settings` 既有 JSON；`revision` 为 `Settings.json` 文件字节 SHA-256（小写 hex、
//!   不带引号）；ETag 固定为带引号的强 ETag（[`crate::error::etag_header_value`]）；
//! - `PATCH /api/v1/settings`：局部 `{queue?, behavior?}`；白名单为
//!   `service::api::SETTINGS_PATCH_WHITELIST` 的 12 键（`queue.self_recovery_enabled` 走
//!   `/queue/recovery`，其余所有键 422 `settings_field_not_writable`）：
//!   - 缺 `If-Match` → 428 `precondition_required`；格式错 → 400 `bad_request`；
//!   - 不匹配 → 409 `settings_revision_conflict`（`details.current_revision`）；
//!   - 非白名单键 → 422 `settings_field_not_writable`（`details.field`）；非法值 → 422
//!     `invalid_settings_value`（`details.field`/`details.reason`）；
//!   - 顶层或 `queue`/`behavior` 节非对象（结构错误）→ 400 `bad_request`；JSON 语法错误
//!     由 [`JsonBody`] 映射 400 `invalid_json`；
//!   - 成功顺序固定：`SettingsService::apply_patch` 原子写盘 → 回读文件得到新 revision →
//!     `AppState::reload_settings(&settings)` → 返回 `{settings, revision}` + 新 ETag；
//!   - `reload_settings` 失败（运行时已停止/未启动）→ 500 `internal`，但设置已写：
//!     固定日志 + `details {settings_written: true, revision, operation, error}`，不 panic；
//! - 写请求的 CSRF+Origin 由 `router.rs` 在 protected 路由层统一强制（外层
//!   `require_session` → 内层 `require_csrf`）；安全头与 `Cache-Control: no-store` 由全局层补。

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::SettingsResponse;
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::settings::SettingsWriteError;
use serde_json::json;

use crate::error::{
    JsonBody, WebError, attach_etag, parse_if_match, settings_applied_but_runtime_failed,
    settings_write_error,
};
use crate::state::AppState;

/// `GET /api/v1/settings` → `{settings, revision}` + `ETag: "<sha256>"`。
pub async fn get_settings(State(state): State<Arc<AppState>>) -> Response {
    let (body, revision) = {
        let service = state
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let revision = service.revision().to_owned();
        (
            SettingsResponse {
                settings: service.settings().clone(),
                revision: revision.clone(),
            },
            revision,
        )
    };
    attach_etag(Json(body).into_response(), &revision)
}

/// `PATCH /api/v1/settings`：白名单局部更新 + revision 并发控制。
pub async fn patch_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    JsonBody(patch): JsonBody<serde_json::Value>,
) -> Response {
    let expected = match parse_if_match(&headers) {
        Ok(revision) => revision,
        Err(error) => return error.into_web_error().into_response(),
    };

    // 写盘与 runtime.reload_settings 在同一设置锁临界区内完成：并发 PATCH/FFmpeg/恢复写入
    // 按 revision 串行，runtime 只按写入顺序收到重载（不会乱序）。
    let outcome = {
        let mut service = state
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match service.apply_patch(&patch, &expected) {
            Ok(write) => match state.reload_settings(&write.settings) {
                Ok(()) => Ok(write),
                Err(error) => Err(settings_applied_but_runtime_failed(
                    "reload_settings",
                    &write.revision,
                    &error,
                )
                .into_response()),
            },
            Err(error) => Err(map_patch_write_error(error).into_response()),
        }
    };

    match outcome {
        Ok(write) => {
            let revision = write.revision.clone();
            attach_etag(Json(write).into_response(), &revision)
        }
        Err(response) => response,
    }
}

/// PATCH 结构错误（`patch`/`queue`/`behavior` 非对象）→ 400 `bad_request`；其余走统一映射。
///
/// `SettingsService::apply_patch` 对顶层非对象（`field="patch"`）与 `queue`/`behavior`
/// 非对象（`field="queue"`/`"behavior"`）返回 `InvalidValue`；这些是 JSON 结构错误而非字段
/// 值非法，Web 层按计划固定映射 400 `bad_request`（字段值非法仍为 422）。
fn map_patch_write_error(error: SettingsWriteError) -> WebError {
    match error {
        SettingsWriteError::InvalidValue { field, reason }
            if matches!(field.as_str(), "patch" | "queue" | "behavior") =>
        {
            WebError::new(
                ErrorCode::BadRequest,
                format!("PATCH 请求体结构无效（{field}）：{reason}"),
            )
            .with_details(json!({ "field": field }))
        }
        other => settings_write_error(other),
    }
}
