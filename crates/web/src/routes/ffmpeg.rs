//! FFmpeg 版本、扫描与能力路由。
//!
//! - `GET /api/v1/ffmpeg` → `{custom_dirs, feature_assignments, resolved:[{feature, ffmpeg,
//!   ffprobe}], revision}`：`custom_dirs`/`feature_assignments`/`revision` 从
//!   `SettingsService` 读取；`resolved` 由共享 `FfmpegService` 按 `ALL_FFMPEG_FEATURES`
//!   固定顺序解析（缺失时为空串/裸组件名，不报错）；
//! - `PUT /api/v1/ffmpeg/versions`：If-Match 规则同设置（缺 428/格式错 400/陈旧
//!   409/带引号与不带引号均可）；成功顺序固定：`SettingsService::update_ffmpeg` 校验/
//!   规范化/原子写 → 共享 `FfmpegService::update`（8 功能重解析 + 能力缓存清空；与
//!   `ToolService` 同一实例）→ `AppState::reload_settings` → 返回同 GET + 新 revision/ETag；
//!   未知功能 → 422 `invalid_settings_value`（`details.field`/`details.reason`）零改动；
//!   运行时应用失败 → 500 `internal` 但设置已写（固定日志 + details）；
//! - `POST /api/v1/ffmpeg/scan`：`spawn_blocking` 调 `FfmpegService::scan`；响应
//!   `{entries}`；`directories` 缺省/空 = 当前设置与平台默认候选；不写设置；
//! - `GET /api/v1/ffmpeg/capabilities`：`spawn_blocking` 调
//!   `FfmpegService::capabilities`（按功能 + 解析出的 ffmpeg 路径缓存）；默认
//!   `primary_encode`，支持可选 `?feature=<稳定 id>`（可选扩展；省略=Primary，
//!   未知 id → 422 `invalid_request`）；探测失败（缺失/不可执行 ffmpeg）→ 503
//!   `service_unavailable` 明确错误（消息含解析出的 ffmpeg 路径）；阻塞任务异常 → 500
//!   `internal`，不 panic；
//! - 写请求的 CSRF+Origin 由 `router.rs` 在 protected 路由层统一强制；安全头与
//!   `Cache-Control: no-store` 由全局层补齐。

use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_core::ffmpeg::{ALL_FFMPEG_FEATURES, FfmpegFeature};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::{
    FfmpegResolvedDto, FfmpegScanRequest, FfmpegScanResponse, FfmpegStateDto, FfmpegVersionsUpdate,
};
use ffmpegfreeui_rs_service::ffmpeg::FfmpegService;
use ffmpegfreeui_rs_service::settings::SettingsService;
use serde::Deserialize;
use serde_json::json;

use crate::LOG_PREFIX;
use crate::error::{
    JsonBody, WebError, attach_etag, parse_if_match, settings_applied_but_runtime_failed,
    settings_write_error,
};
use crate::state::AppState;

/// 由当前设置快照与共享 `FfmpegService` 构造 `GET /ffmpeg` 响应体。
fn build_state(service: &SettingsService, ffmpeg: &FfmpegService) -> FfmpegStateDto {
    let settings = service.settings();
    FfmpegStateDto {
        custom_dirs: settings.ffmpeg_versions.custom_dirs.clone(),
        feature_assignments: settings.ffmpeg_versions.feature_assignments.clone(),
        resolved: resolve_all(ffmpeg),
        revision: service.revision().to_owned(),
    }
}

/// 解析全部 8 个功能（顺序与 `ALL_FFMPEG_FEATURES` 一致）。
fn resolve_all(ffmpeg: &FfmpegService) -> Vec<FfmpegResolvedDto> {
    ALL_FFMPEG_FEATURES
        .iter()
        .map(|feature| {
            let paths = ffmpeg.resolve(*feature);
            FfmpegResolvedDto {
                feature: feature.id().to_owned(),
                ffmpeg: paths.ffmpeg.to_string_lossy().into_owned(),
                ffprobe: paths.ffprobe.to_string_lossy().into_owned(),
            }
        })
        .collect()
}

/// `GET /api/v1/ffmpeg`：当前 FFmpeg 版本设置与 8 功能解析结果。
pub async fn get_ffmpeg(State(state): State<Arc<AppState>>) -> Json<FfmpegStateDto> {
    let service = state
        .settings
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let ffmpeg = state
        .ffmpeg
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    Json(build_state(&service, &ffmpeg))
}

/// `PUT /api/v1/ffmpeg/versions`：校验→保存→重解析→runtime 重载→同 GET + ETag。
pub async fn update_versions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    JsonBody(update): JsonBody<FfmpegVersionsUpdate>,
) -> Response {
    let expected = match parse_if_match(&headers) {
        Ok(revision) => revision,
        Err(error) => return error.into_web_error().into_response(),
    };

    // 设置写、共享 FfmpegService 重解析与 runtime 重载在设置锁临界区内按顺序完成：
    // 并发更新按 revision 串行，共享解析结果与 runtime 配置不会与设置文件乱序。
    let outcome = {
        let mut service = state
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match service.update_ffmpeg(&update, &expected) {
            Ok(write) => {
                let (dto, quality_changed) = {
                    let mut ffmpeg = state
                        .ffmpeg
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let old_quality = ffmpeg.resolve(FfmpegFeature::Quality).ffmpeg.clone();
                    ffmpeg.update(&write.settings.ffmpeg_versions);
                    let new_quality = ffmpeg.resolve(FfmpegFeature::Quality).ffmpeg.clone();
                    let dto = FfmpegStateDto {
                        custom_dirs: write.settings.ffmpeg_versions.custom_dirs.clone(),
                        feature_assignments: write
                            .settings
                            .ffmpeg_versions
                            .feature_assignments
                            .clone(),
                        resolved: resolve_all(&ffmpeg),
                        revision: write.revision.clone(),
                    };
                    (dto, old_quality != new_quality)
                };
                // Web 的工具宿主与共享 FfmpegService 实时同步：Quality 路径变化时
                // 取消活动的 VMAF 模型检查并立即重扫新 ffmpeg 的模型列表；否则扫描
                // 缓存仍按旧路径为空，切换到新 FFmpeg 后必须重启服务才能看到模型。
                if quality_changed {
                    let active = state
                        .tools
                        .vmaf_model_check_state()
                        .is_some_and(|check| !check.snapshot().finished);
                    if active {
                        state.tools.cancel_vmaf_model_check();
                    }
                    state.tools.refresh_vmaf_models();
                }
                match state.reload_settings(&write.settings) {
                    Ok(()) => Ok(dto),
                    Err(error) => Err(settings_applied_but_runtime_failed(
                        "reload_settings",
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
        Ok(dto) => {
            let revision = dto.revision.clone();
            attach_etag(Json(dto).into_response(), &revision)
        }
        Err(response) => response,
    }
}

/// `POST /api/v1/ffmpeg/scan`：在阻塞线程池扫描候选目录（不写设置）。
pub async fn scan(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<FfmpegScanRequest>,
) -> Response {
    let directories = request.directories.unwrap_or_default();
    let ffmpeg = Arc::clone(&state.ffmpeg);
    // `FfmpegService::scan` 会同步启动探测进程（平台超时控制），放到阻塞线程池避免占用
    // async worker；锁只在阻塞任务内持有（不跨 await）。
    let result = tokio::task::spawn_blocking(move || {
        let guard = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.scan(&directories)
    })
    .await;
    match result {
        Ok(Ok(entries)) => Json(FfmpegScanResponse { entries }).into_response(),
        Ok(Err(message)) => {
            // 扫描错误（如工作线程创建失败/已取消）为服务端内部错误；消息已为简体中文。
            eprintln!("{LOG_PREFIX} [错误] {message}");
            WebError::new(ErrorCode::Internal, message).into_response()
        }
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] FFmpeg 版本扫描阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// `GET /api/v1/ffmpeg/capabilities?feature=` 查询参数（省略 = `primary_encode`）。
#[derive(Debug, Default, Deserialize)]
pub struct CapabilitiesQuery {
    /// 功能稳定 id（`primary_encode`/`media_info`/...）；省略 = Primary，空串/未知 id → 422。
    #[serde(default)]
    pub feature: Option<String>,
}

/// `GET /api/v1/ffmpeg/capabilities`：`spawn_blocking` + 缓存的能力探测。
pub async fn capabilities(
    State(state): State<Arc<AppState>>,
    query: Result<Query<CapabilitiesQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(_) => return WebError::from_code(ErrorCode::BadRequest).into_response(),
    };
    let feature = match query.feature.as_deref() {
        None => FfmpegFeature::PrimaryEncode,
        Some(id) => match FfmpegFeature::from_id(id) {
            Some(feature) => feature,
            None => {
                return WebError::new(
                    ErrorCode::InvalidRequest,
                    format!("未知的 FFmpeg 功能：{id}"),
                )
                .with_details(json!({ "field": "feature" }))
                .into_response();
            }
        },
    };

    let ffmpeg = Arc::clone(&state.ffmpeg);
    let result = tokio::task::spawn_blocking(move || {
        let mut guard = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.capabilities(feature)
    })
    .await;
    match result {
        Ok(Ok(capabilities)) => Json(capabilities).into_response(),
        Ok(Err(message)) => {
            // 探测失败（ffmpeg 缺失/不可执行/探测命令失败）：503 + 服务层中文错误
            // （含解析出的 ffmpeg 路径；失败不缓存，下次访问会重新尝试）。
            eprintln!("{LOG_PREFIX} [错误] {message}");
            WebError::new(ErrorCode::ServiceUnavailable, message).into_response()
        }
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] FFmpeg 能力探测阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}
