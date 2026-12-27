//! 系统监控 API 路由。
//!
//! - `GET /api/v1/monitor`：在 `tokio::task::spawn_blocking` 中调用
//!   `MonitorService::snapshot_at(&state.data.root)`（磁盘/临时采样以 Web 数据根为准），
//!   返回 200 `MonitorDto`；采样失败由 service 降级为空字段/空 `gpus`，不 panic；
//!   阻塞任务异常终止（如采样源 panic）→ 500 `internal`，不 panic；
//! - 认证由 `router.rs` 全局 `require_session` 强制（GET 无 CSRF）；安全头与
//!   `Cache-Control: no-store` 由全局层补齐。本模块不实现业务规则（只委托 service）。

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::monitor::MonitorDto;

use crate::LOG_PREFIX;
use crate::error::WebError;
use crate::state::AppState;

/// `GET /api/v1/monitor`：`spawn_blocking` 采样一次系统状态。
pub async fn get_monitor(State(state): State<Arc<AppState>>) -> Result<Json<MonitorDto>, WebError> {
    let monitor = Arc::clone(&state.monitor);
    let data_dir = state.data.root.clone();
    let outcome = tokio::task::spawn_blocking(move || monitor.snapshot_at(&data_dir)).await;
    match outcome {
        Ok(dto) => Ok(Json(dto)),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 监控采样阻塞任务异常终止：{error}");
            Err(WebError::from_code(ErrorCode::Internal))
        }
    }
}
