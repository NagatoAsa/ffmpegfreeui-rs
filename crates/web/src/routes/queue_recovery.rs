//! 编码队列自恢复路由。
//!
//! - `GET /api/v1/queue/recovery` → `{enabled, revision}`：`enabled` 取自当前设置
//!   `queue.self_recovery_enabled`（不读默认值），`revision` 为当前 `Settings.json` 字节
//!   SHA-256（小写 hex、不带引号）；
//! - `PUT /api/v1/queue/recovery`：If-Match 规则同设置（缺 428/格式错 400/陈旧
//!   409 零改动）；成功顺序固定：`SettingsService::set_recovery` 原子写 `queue.self_recovery_enabled`
//!   → 新 revision → `AppState::set_self_recovery(enabled)`（下发
//!   `QueueCommand::SetSelfRecovery`；关闭时引擎停写并删除队列缓存、保留内存队列；重新
//!   启用时从当前内存队列重建检查点）→ 返回 `{enabled, revision}` + 新 ETag；
//!   运行时应用失败（运行时已停止/未启动）→ 500 `internal` 但设置已写：固定日志 +
//!   `details {settings_written: true, revision, operation: "set_self_recovery", error}`；
//! - 写请求的 CSRF+Origin 由 `router.rs` 在 protected 路由层统一强制；安全头与
//!   `Cache-Control: no-store` 由全局层补齐。

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::{QueueRecoveryDto, QueueRecoveryUpdate};

use crate::error::{
    JsonBody, attach_etag, parse_if_match, settings_applied_but_runtime_failed,
    settings_write_error,
};
use crate::state::AppState;

/// `GET /api/v1/queue/recovery` → `{enabled, revision}`。
pub async fn get_recovery(State(state): State<Arc<AppState>>) -> Json<QueueRecoveryDto> {
    let service = state
        .settings
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Json(QueueRecoveryDto {
        enabled: service.settings().queue.self_recovery_enabled,
        revision: service.revision().to_owned(),
    })
}

/// `PUT /api/v1/queue/recovery`：保存自恢复开关→下发引擎→`{enabled, revision}`+ETag。
pub async fn put_recovery(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    JsonBody(update): JsonBody<QueueRecoveryUpdate>,
) -> Response {
    let expected = match parse_if_match(&headers) {
        Ok(revision) => revision,
        Err(error) => return error.into_web_error().into_response(),
    };

    // 写盘与 set_self_recovery 在设置锁临界区内按顺序完成：与 PATCH/FFmpeg 更新串行，
    // 引擎只按写入顺序收到命令。
    let outcome = {
        let mut service = state
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match service.set_recovery(update.enabled, &expected) {
            Ok(write) => {
                let enabled = write.settings.queue.self_recovery_enabled;
                match state.set_self_recovery(enabled) {
                    Ok(()) => Ok((enabled, write.revision)),
                    Err(error) => Err(settings_applied_but_runtime_failed(
                        "set_self_recovery",
                        &write.revision,
                        &error,
                    )
                    .into_response()),
                }
            }
            Err(error) => Err(settings_write_error(error).into_response()),
        }
    };

    match outcome {
        Ok((enabled, revision)) => {
            let body = QueueRecoveryDto {
                enabled,
                revision: revision.clone(),
            };
            attach_etag(Json(body).into_response(), &revision)
        }
        Err(response) => response,
    }
}
