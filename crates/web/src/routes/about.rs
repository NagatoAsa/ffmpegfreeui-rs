//! 关于页 API 路由。
//!
//! `GET /api/v1/about` → `AboutDto`：
//! - `product_name = core::PRODUCT_NAME`、`subtitle = PRODUCT_SUBTITLE_WEB`（Web 副标题）、
//!   `version = core::VERSION`（由 `service::about::about` 组装，不在路由硬编码产品名）；
//! - `ffmpeg` 为可选 `{major, legacy}`（**无 `path`**）：以共享
//!   `FfmpegService::resolve(PrimaryEncode)` 的已解析路径为准——路径不存在（未安装/未分配）
//!   时不扫描、不探测，直接省略该键；路径存在时在 `spawn_blocking` 中经
//!   `FfmpegService::raw_capabilities` 读取（或探测并缓存）`ffmpeg -version` 结果，取主版本与
//!   legacy（`< MIN_SUPPORTED_MAJOR`）；探测失败记录警告并省略该键，不阻塞、不报 500；
//! - 不扫描目录（`FfmpegService::scan` 不在此调用）；认证由全局 `require_session` 强制。

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use ffmpegfreeui_rs_core::VERSION;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_service::about::about as about_dto;
use ffmpegfreeui_rs_service::api::about::AboutDto;

use crate::LOG_PREFIX;
use crate::state::AppState;

/// 读取当前 Primary 解析路径的 FFmpeg 主版本与 legacy 标记（不可用/失败时 `None`）。
async fn ffmpeg_version(state: &Arc<AppState>) -> Option<(u32, bool)> {
    let resolved = {
        let service = state
            .ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        service.resolve(FfmpegFeature::PrimaryEncode).ffmpeg
    };
    // `resolve` 未找到时返回裸组件名（非文件）或空路径：不探测、不系统查找。
    if !resolved.is_file() {
        return None;
    }
    let ffmpeg = Arc::clone(&state.ffmpeg);
    let outcome = tokio::task::spawn_blocking(move || {
        let mut service = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        service.raw_capabilities(FfmpegFeature::PrimaryEncode)
    })
    .await;
    match outcome {
        Ok(Ok(capabilities)) => Some((capabilities.version.major, capabilities.is_legacy())),
        Ok(Err(error)) => {
            eprintln!(
                "{LOG_PREFIX} [警告] 读取 FFmpeg 版本失败（/about 省略 ffmpeg 字段）：{error}"
            );
            None
        }
        Err(error) => {
            eprintln!(
                "{LOG_PREFIX} [警告] 读取 FFmpeg 版本阻塞任务异常终止（/about 省略 ffmpeg 字段）：{error}"
            );
            None
        }
    }
}

/// `GET /api/v1/about`：产品名、Web 副标题、版本与可选 FFmpeg 主版本/legacy。
pub async fn get_about(State(state): State<Arc<AppState>>) -> Json<AboutDto> {
    let ffmpeg = ffmpeg_version(&state).await;
    Json(about_dto(VERSION, ffmpeg))
}
