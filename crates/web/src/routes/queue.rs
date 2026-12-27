//! 队列视图与控制路由。
//!
//! - `GET /api/v1/queue` → `{snapshot: QueueSnapshotDto}`：任务列表（`TaskDto`，不含
//!   预设全文）、`auto_start`（引擎运行时开关）、`concurrency`（当前设置）、
//!   `generated_at_unix_ms`（生成时刻）；
//! - `POST /api/v1/queue/actions`：`{action, ids, preset?}` → `{accepted}`：全部动作
//!   映射到桌面同一引擎语义命令（[`QueueService`] 透传 → `QueueWiring` → `QueueCommand`）：
//!   - `start` → `start_tasks`；`pause` → `pause_tasks`；`resume` → `resume_tasks`；
//!     `stop` → `stop_tasks`；`remove` → `remove_tasks`；`reset` → `reset_tasks`；
//!   - `cancel_auto_start` → `cancel_auto_start`；`move_up`/`move_down`（仅单个 id）→
//!     对应引擎命令；
//!   - `apply_preset`：先解析 `preset.name`（内置→用户→社区）或 `preset.preset_json`
//!     （`PresetIo::from_str_3fui` 规范化；仅内存不写盘），再 `apply_preset_tasks(ids, preset)`；
//!     名称/JSON 均缺失或同时提供 → 422 `invalid_request`；未知名称 → 404 `preset_not_found`；
//!     非法 JSON → 422 `invalid_preset`；
//!   - 空 `ids` 对所有动作 → 422 `invalid_request`（先于预设解析）；未知任务 id 不校验存在性
//!     （避免与引擎竞态），仍返回 `{accepted: ids.len()}`，由引擎忽略并由 SSE/快照体现；
//!   - `remove`（仅可移除状态）与 `reset`（仅完成/停止/错误）等状态约束由引擎强制，路由不做
//!     UI 侧状态门控（桌面语义不漂移）。
//! - `PUT /api/v1/queue/order`：`{ids}` 必须是当前队列的完整无重复排列（缺失/重复/
//!   未知/多余 id → 422 `invalid_request`），通过后转 `reorder` 并返回 204；运行中任务位置
//!   不变等引擎约束保持原样。
//!
//! 写路由的 CSRF+Origin 由 `router.rs` 对 `protected_api_routes` 统一强制。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::io::PresetIo;
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::{
    PresetRef, QueueAction, QueueActionsRequest, QueueActionsResponse, QueueOrderRequest,
    QueueSnapshotDto,
};
use ffmpegfreeui_rs_service::queue::QueueService;
use serde::Serialize;

use crate::error::{JsonBody, WebError};
use crate::routes::presets::map_preset_error;
use crate::state::AppState;

/// `GET /api/v1/queue` 响应（`{snapshot}` 包装）。
#[derive(Debug, Serialize)]
pub struct QueueResponse {
    /// 队列快照。
    pub snapshot: QueueSnapshotDto,
}

/// 组装队列快照 DTO（`GET /queue`；SSE 快照可复用同一纯函数）。
///
/// 仅读取 `QueueService` 的已发布视图（任务列表 DTO，不含预设全文）与调用方提供的
/// `auto_start`/`concurrency`；`generated_at_unix_ms` 取当前时刻。
#[must_use]
pub fn snapshot_dto(queue: &QueueService, auto_start: bool, concurrency: u32) -> QueueSnapshotDto {
    let view = queue.snapshot_shared();
    QueueSnapshotDto {
        tasks: view.tasks.iter().map(|task| task.dto.clone()).collect(),
        auto_start,
        concurrency,
        generated_at_unix_ms: now_unix_ms(),
    }
}

/// 当前 Unix 毫秒时间戳（`generated_at_unix_ms`）。
#[must_use]
fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 当前设置中的队列并发数（1..=10；`SettingsService` 保存最近一次成功写入的值）。
fn current_concurrency(state: &AppState) -> u32 {
    state
        .settings
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .settings()
        .queue
        .concurrency
}

/// `GET /api/v1/queue`：当前队列快照。
pub async fn get_queue(State(state): State<Arc<AppState>>) -> Json<QueueResponse> {
    let auto_start = state.queue.queue().auto_start_enabled();
    let concurrency = current_concurrency(&state);
    Json(QueueResponse {
        snapshot: snapshot_dto(&state.queue, auto_start, concurrency),
    })
}

/// 解析并应用预设：`preset.name`（内置→用户→社区）或 `preset.preset_json` 严格二选一。
///
/// - 名称路径与 `POST /queue/files` 的命名预设语义一致：启用保存的输出位置
///   （`runtime_use_output_location = !output_location.trim().is_empty()`）；
/// - JSON 路径经 `PresetIo::from_str_3fui` 规范化，保留原值且不注入运行时标志，不写盘。
fn resolve_apply_preset(
    state: &AppState,
    preset: Option<&PresetRef>,
) -> Result<PresetV6, WebError> {
    let Some(preset) = preset else {
        return Err(WebError::new(
            ErrorCode::InvalidRequest,
            "apply_preset 需要 preset（name 或 preset_json）",
        ));
    };
    match (preset.name.as_deref(), preset.preset_json.as_deref()) {
        (Some(_), Some(_)) => Err(WebError::new(
            ErrorCode::InvalidRequest,
            "preset.name 与 preset.preset_json 不能同时提供",
        )),
        (None, None) => Err(WebError::new(
            ErrorCode::InvalidRequest,
            "必须提供 preset.name 或 preset.preset_json 之一",
        )),
        (Some(name), None) => {
            let detail = state.presets.load_any(name).map_err(map_preset_error)?;
            let mut preset = detail.preset;
            // 与 `/queue/files` 命名预设一致：Web 无参数面板输出页的运行时同步，
            // 已保存预设按其保存的输出位置运行（空位置不启用）。
            preset.runtime_use_output_location = !preset.output_location.trim().is_empty();
            Ok(preset)
        }
        (None, Some(text)) => PresetIo::from_str_3fui(text).map_err(|error| {
            WebError::new(
                ErrorCode::InvalidPreset,
                format!("预设 JSON 解析失败：{error}"),
            )
        }),
    }
}

/// `POST /api/v1/queue/actions`：动作 → 引擎命令（返回 `{accepted: ids.len()}`）。
pub async fn queue_actions(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<QueueActionsRequest>,
) -> Result<Json<QueueActionsResponse>, WebError> {
    // 所有动作都需要至少一个任务 id（先于预设解析，空 ids 固定 422）。
    if request.ids.is_empty() {
        return Err(WebError::new(ErrorCode::InvalidRequest, "ids 不能为空"));
    }
    let ids = request.ids;
    let accepted = ids.len();
    match request.action {
        QueueAction::Start => state.queue.start_tasks(&ids),
        QueueAction::Pause => state.queue.pause_tasks(&ids),
        QueueAction::Resume => state.queue.resume_tasks(&ids),
        QueueAction::Stop => state.queue.stop_tasks(&ids),
        QueueAction::Reset => state.queue.reset_tasks(&ids),
        QueueAction::Remove => state.queue.remove_tasks(&ids),
        QueueAction::CancelAutoStart => state.queue.cancel_auto_start(&ids),
        // 上移/下移是单任务排序命令（多选排序走 PUT /queue/order 的完整顺序）。
        QueueAction::MoveUp | QueueAction::MoveDown => {
            let [id] = ids.as_slice() else {
                return Err(WebError::new(
                    ErrorCode::InvalidRequest,
                    "move_up/move_down 仅支持单个任务 id",
                ));
            };
            if request.action == QueueAction::MoveUp {
                state.queue.move_up(id);
            } else {
                state.queue.move_down(id);
            }
        }
        QueueAction::ApplyPreset => {
            // 预解析先于下发：失败不改变任何任务/不发布命令。
            let preset = resolve_apply_preset(&state, request.preset.as_ref())?;
            state.queue.apply_preset_tasks(&ids, preset);
        }
    }
    Ok(Json(QueueActionsResponse { accepted }))
}

/// 校验 `ids` 是当前队列的完整无重复排列（缺失/重复/未知/多余均 422 `invalid_request`）。
fn validate_full_order(current: &[String], ids: &[String]) -> Result<(), WebError> {
    if ids.len() != current.len() {
        return Err(WebError::new(
            ErrorCode::InvalidRequest,
            format!(
                "ids 必须为当前队列的完整顺序（当前 {} 个任务，收到 {} 个）",
                current.len(),
                ids.len()
            ),
        ));
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
    for id in ids {
        if !seen.insert(id.as_str()) {
            return Err(WebError::new(
                ErrorCode::InvalidRequest,
                format!("ids 包含重复的任务 id：{id}"),
            ));
        }
        if !current.iter().any(|existing| existing == id) {
            return Err(WebError::new(
                ErrorCode::InvalidRequest,
                format!("ids 包含不在当前队列中的任务 id：{id}"),
            ));
        }
    }
    Ok(())
}

/// `PUT /api/v1/queue/order`：完整顺序 → 204（转 `reorder`）。
pub async fn put_order(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<QueueOrderRequest>,
) -> Result<StatusCode, WebError> {
    let current: Vec<String> = {
        let view = state.queue.snapshot_shared();
        view.tasks.iter().map(|task| task.dto.id.clone()).collect()
    };
    validate_full_order(&current, &request.ids)?;
    state.queue.reorder(&request.ids);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn full_order_accepts_exact_permutation_and_rejects_missing_duplicate_unknown() {
        let current = ids(&["a", "b", "c"]);
        assert!(validate_full_order(&current, &ids(&["c", "a", "b"])).is_ok());
        assert!(validate_full_order(&current, &ids(&["a", "b", "c"])).is_ok());
        for invalid in [
            ids(&["a", "b"]),
            ids(&["a", "a", "b"]),
            ids(&["a", "b", "x"]),
            ids(&["a", "b", "c", "x"]),
            ids(&[]),
        ] {
            assert_eq!(
                validate_full_order(&current, &invalid).map_err(|error| error.code()),
                Err(ErrorCode::InvalidRequest),
                "非法顺序应 422 invalid_request：{invalid:?}"
            );
        }
        // 空队列的完整顺序是空列表。
        assert!(validate_full_order(&[], &[]).is_ok());
    }
}
