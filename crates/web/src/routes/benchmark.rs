//! 编码器基准测试 API 路由。
//!
//! - `POST /api/v1/benchmark/runs`：请求体 `{preset, resolution_index}`（两字段均必填，
//!   镜像 UI `BenchmarkState` 输入）→ 202 `{run_id}`。`preset` 必须可反序列化为 `PresetV6`
//!   且能经 core `generate_benchmark_stage` 生成命令（不可用预设 422 `invalid_request`，
//!   `details.field = "preset"`）；`resolution_index` 必须落在 `0..RESOLUTIONS.len()`
//!   （越界 422 `invalid_request`，`details.field = "resolution_index"`，不启动进程/不建临时
//!   目录）；校验通过后先刷新基准服务功能路径表（`AppState::sync_benchmark_programs`，
//!   使 `/ffmpeg/versions` 更新后的下一次基准生效），再 `spawn_blocking` 调
//!   `BenchmarkService::start`；启动期的服务端失败（临时目录/进程启动等）→ 503
//!   `service_unavailable`（消息为 service 中文错误；不依赖错误文本分类）；
//! - `GET /api/v1/benchmark/runs/{id}`：`BenchmarkRunDto`（`running/completed/failed/
//!   cancelled`；`progress`/`result`/`error` 按状态省略）；不存在 404 `run_not_found`
//!   （消息含运行 id）；读取为内存状态查询，不阻塞；
//! - `DELETE /api/v1/benchmark/runs/{id}`：同 tools 语义——运行中取消 → 204（终止
//!   子进程树、等待工作线程收尾并清理临时目录）；已完成/已失败/已取消（或取消竞态）→ 409
//!   `conflict`；不存在 → 404 `run_not_found`；取消在 `spawn_blocking` 中执行（可能等待
//!   进程树终止宽限期），不阻塞 async worker；
//! - 写请求的 CSRF+Origin 由 `router.rs` 对 protected 路由层统一强制；安全头与
//!   `Cache-Control: no-store` 由全局层补齐。运行记录仅内存保存（重启丢失）；本模块不实现
//!   基准命令/进度/汇总逻辑（全部委托 `BenchmarkService` 与 core）。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_core::command::benchmark::generate_benchmark_stage;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_service::api::benchmark::{
    BenchmarkRequest, BenchmarkRunState, BenchmarkStartResponse,
};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::benchmark::RESOLUTIONS;
use serde::Deserialize;
use serde_json::json;

use crate::LOG_PREFIX;
use crate::error::{JsonBody, WebError};
use crate::state::AppState;

/// `POST /api/v1/benchmark/runs` 请求体（镜像 UI `BenchmarkState` 输入；两字段均必填）。
#[derive(Debug, Deserialize)]
pub struct BenchmarkStartRequest {
    /// 用于生成基准命令的预设（3FUI 预设 JSON / `PresetV6`）。
    pub preset: PresetV6,
    /// 分辨率下标（`RESOLUTIONS` 顺序：0=720P … 5=4320P）。
    pub resolution_index: usize,
}

/// 基准启动失败分类（仅由 service 错误 + 同一 core 纯函数判定，不匹配错误消息文本）。
enum StartFailure {
    /// 预设不可用于生成基准命令（core 返回的中文原因）。
    Preset(String),
    /// 服务端启动失败（临时目录/进程启动/线程创建等）。
    Service(String),
}

/// `DELETE /api/v1/benchmark/runs/{id}` 的取消结果（同 tools 语义）。
enum CancelOutcome {
    /// 运行中且取消成功。
    Cancelled,
    /// 运行已处于终态（或取消竞态失败）。
    Terminal,
    /// 运行记录不存在。
    NotFound,
}

/// 越界分辨率下标 → 422 `invalid_request`（`details.field = "resolution_index"`）。
fn invalid_resolution(resolution_index: usize) -> WebError {
    WebError::new(
        ErrorCode::InvalidRequest,
        format!(
            "基准测试分辨率下标非法：{}（有效范围 0..{}）。",
            resolution_index,
            RESOLUTIONS.len()
        ),
    )
    .with_details(json!({ "field": "resolution_index" }))
}

/// 运行记录不存在 → 404 `run_not_found`（消息含运行 id；同 tools 语义）。
fn run_not_found(run_id: &str) -> WebError {
    WebError::new(ErrorCode::RunNotFound, format!("运行记录不存在：{run_id}"))
}

/// `POST /api/v1/benchmark/runs` → 202 `{run_id}`。
pub async fn start(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<BenchmarkStartRequest>,
) -> Result<(StatusCode, Json<BenchmarkStartResponse>), WebError> {
    let BenchmarkStartRequest {
        preset,
        resolution_index,
    } = request;
    let Some(resolution) = RESOLUTIONS.get(resolution_index).copied() else {
        return Err(invalid_resolution(resolution_index));
    };

    let state_for_start = Arc::clone(&state);
    let outcome = tokio::task::spawn_blocking(move || {
        // 刷新 8 功能路径表（`/ffmpeg/versions` 更新只改共享 FfmpegService）。
        state_for_start.sync_benchmark_programs();
        // 保留预设副本：仅在 start 失败时用同一 core 纯函数区分“预设不可用”与“服务端
        // 启动失败”，避免按错误消息文本分类。
        let preset_for_check = preset.clone();
        match state_for_start.benchmark.start(BenchmarkRequest {
            preset,
            resolution_index,
        }) {
            Ok(run_id) => Ok(run_id),
            Err(message) => {
                match generate_benchmark_stage(
                    &preset_for_check,
                    resolution.width,
                    resolution.height,
                ) {
                    Err(error) => Err(StartFailure::Preset(error)),
                    Ok(_) => Err(StartFailure::Service(message)),
                }
            }
        }
    })
    .await;

    match outcome {
        Ok(Ok(run_id)) => Ok((
            StatusCode::ACCEPTED,
            Json(BenchmarkStartResponse { run_id }),
        )),
        Ok(Err(StartFailure::Preset(error))) => Err(WebError::new(
            ErrorCode::InvalidRequest,
            format!("无法生成基准测试命令：{error}"),
        )
        .with_details(json!({ "field": "preset" }))),
        Ok(Err(StartFailure::Service(message))) => {
            eprintln!("{LOG_PREFIX} [错误] 启动基准测试失败：{message}");
            Err(WebError::new(ErrorCode::ServiceUnavailable, message))
        }
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 启动基准测试阻塞任务异常终止：{error}");
            Err(WebError::from_code(ErrorCode::Internal))
        }
    }
}

/// `GET /api/v1/benchmark/runs/{id}`：运行状态（未知 id → 404 `run_not_found`）。
pub async fn status(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    match state.benchmark.status(&run_id) {
        Some(dto) => Json(dto).into_response(),
        None => run_not_found(&run_id).into_response(),
    }
}

/// `DELETE /api/v1/benchmark/runs/{id}`：取消运行中的基准（同 tools 语义）。
pub async fn cancel(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    let benchmark = Arc::clone(&state.benchmark);
    let id = run_id.clone();
    // 取消需终止子进程树并等待工作线程/临时目录收尾（可能等待终止宽限期）：放到阻塞线程池。
    let outcome = tokio::task::spawn_blocking(move || match benchmark.status(&id) {
        None => CancelOutcome::NotFound,
        Some(status) if status.state != BenchmarkRunState::Running => CancelOutcome::Terminal,
        Some(_) => {
            if benchmark.cancel(&id) {
                CancelOutcome::Cancelled
            } else {
                // 查询与取消之间运行进入终态：按冲突返回，不谎报取消成功。
                CancelOutcome::Terminal
            }
        }
    })
    .await;

    match outcome {
        Ok(CancelOutcome::Cancelled) => StatusCode::NO_CONTENT.into_response(),
        Ok(CancelOutcome::Terminal) => WebError::new(
            ErrorCode::Conflict,
            format!("运行已结束，无法取消：{run_id}"),
        )
        .into_response(),
        Ok(CancelOutcome::NotFound) => run_not_found(&run_id).into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 取消基准测试阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}
