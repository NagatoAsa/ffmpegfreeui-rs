//! 预设 CRUD、导入导出、排序、schema、参数预览与裁剪预览路由。
//!
//! - `GET /presets`：内置 12 + 用户 + 社区 + 用户排序（`PresetService::list`）；
//! - `GET /presets/schema`：`PresetSchemaDto`（`service::api::preset_schema`，13 分组/13 弹窗/
//!   191 字段）；
//! - `POST /presets/preview`：`{preset}` → `{overview, command:{text,spans}, warnings}`
//!   （只调用 service/core 渲染）；
//! - `POST /presets/clip-preview`：`{input_path, timestamp}` → `image/png` 字节；输入必须为
//!   媒体根内普通文件（根外 400 `path_outside_root`、缺失/非文件 400 `invalid_path`，校验
//!   失败不启动 ffmpeg）；ffmpeg 取当前 `PrimaryEncode` 功能解析路径，截帧在
//!   `spawn_blocking` 中执行（临时目录 `<data>/tmp/crop-preview`，与桌面裁剪弹窗一致，由 `ClipPreviewer`
//!   清理）；
//! - `POST /presets/import`：原始 3FUI 预设 JSON（≤1 MiB、`Content-Type: application/json`，
//!   超限 413 `json_too_large`、解析失败 422 `invalid_preset`）；可选 `?name=` 经 service
//!   名称校验，缺省由 core `new_preset_name()` 生成并经 `save_new` 避让；返回 `{name}`；
//! - 用户预设：`POST /presets/user`（`save_new`，不覆盖）、`PUT /presets/user/{name}`
//!   （`save_user`，按 `extra_save_output_location` 语义）、`DELETE /presets/user/{name}`
//!   （204）、`copy`/`rename`、`GET /presets/user/{name}/export`（附件 JSON）、
//!   `GET /presets/{user,community,builtin}/{name}`、`PUT /presets/order`（204）；
//! - **保存语义**：core `PresetV6::extra_save_output_location` 为 `#[serde(skip)]`，
//!   故保存请求包装（`PresetSaveRequest`/`PresetSaveNewRequest`）显式携带可选
//!   `extra_save_output_location`（默认 false）。本路由把它映射到 `PresetV6` 后再调用
//!   `PresetService`：`false` 时与桌面 `save_with_output_location(..., false)` 等价地清空
//!   `output_location`（随后 service/core 的 `save`/`save_new` 保留规则清空机器名/起始点），
//!   `true` 时保留输出位置；绝不从 preset JSON 推断该标志；
//! - 路径参数 `{name}` 由 axum 百分号解码；解码后非法（空/前导点/`/`/`\`/`..`/NUL）→
//!   400 `invalid_path`；body/query 名称由 service 校验 → `InvalidName` 映射 422
//!   `invalid_request`；`PresetError` 统一映射（`NotFound`→404 `preset_not_found`、
//!   `NameConflict`→409 `preset_exists`、`Json`→422 `invalid_preset`、IO→500 `internal`）；
//! - 写请求的 CSRF+Origin 由 `router.rs` 在 protected 路由层统一强制；安全头与
//!   `Cache-Control: no-store` 由全局层补。

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::{BytesRejection, FailedToBufferBody, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::io::PresetError;
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::{
    PresetCopyRequest, PresetDetailDto, PresetListDto, PresetNameDto, PresetOrderUpdate,
    PresetPreviewDto, PresetRenameRequest, PresetSaveNewRequest, PresetSaveRequest,
    PresetSchemaDto, preset_schema,
};
use ffmpegfreeui_rs_service::media::PathError;
use ffmpegfreeui_rs_service::presets::{ClipPreviewError, ClipPreviewer};
use serde::Deserialize;
use serde_json::json;

use crate::LOG_PREFIX;
use crate::error::{JsonBody, WebError};
use crate::state::AppState;

/// `POST /presets/import?name=` 查询参数（`name` 省略 = core 生成时间戳名）。
#[derive(Debug, Deserialize)]
pub struct ImportQuery {
    /// 可选目标名称（经 service 名称校验；重名由 `save_new` 避让）。
    #[serde(default)]
    pub name: Option<String>,
}

/// `POST /presets/preview` 请求：`{preset}`。
#[derive(Debug, Deserialize)]
pub struct PresetPreviewRequest {
    /// 预设全文。
    pub preset: PresetV6,
}

/// `POST /presets/clip-preview` 请求：`{input_path, timestamp}`。
#[derive(Debug, Deserialize)]
pub struct ClipPreviewRequest {
    /// 媒体根内输入文件路径。
    pub input_path: String,
    /// 预览时间戳（缺省/空 → 第 10 秒；映射与桌面裁剪弹窗一致）。
    #[serde(default)]
    pub timestamp: Option<String>,
}

/// 预设名称 → 统一错误（`PresetError` 映射见模块文档）。
pub(crate) fn map_preset_error(error: PresetError) -> WebError {
    match error {
        PresetError::NotFound(name) => {
            WebError::new(ErrorCode::PresetNotFound, format!("找不到预设：{name}"))
        }
        PresetError::InvalidName(name) => {
            WebError::new(ErrorCode::InvalidRequest, format!("预设名称无效：{name}"))
                .with_details(json!({ "name": name }))
        }
        PresetError::NameConflict(name) => {
            WebError::new(ErrorCode::PresetExists, format!("预设名称冲突：{name}"))
        }
        PresetError::Json(error) => WebError::new(
            ErrorCode::InvalidPreset,
            format!("预设 JSON 解析失败：{error}"),
        ),
        PresetError::Read { path, source } => {
            eprintln!(
                "{LOG_PREFIX} [错误] 无法读取预设文件 {}：{source}",
                path.display()
            );
            WebError::from_code(ErrorCode::Internal)
        }
        PresetError::Write { path, source } => {
            eprintln!(
                "{LOG_PREFIX} [错误] 无法写入预设文件 {}：{source}",
                path.display()
            );
            WebError::from_code(ErrorCode::Internal)
        }
    }
}

/// 路径参数预设名称校验（axum 已百分号解码）：空/前导点/`/`/`\`/`..`/NUL → 400 `invalid_path`。
fn path_param_name(name: String) -> Result<String, WebError> {
    let trimmed = name.trim();
    let invalid = trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0');
    if invalid {
        return Err(WebError::new(
            ErrorCode::InvalidPath,
            format!("预设名称无效（路径参数）：{name}"),
        ));
    }
    Ok(name)
}

/// 把显式 `extra_save_output_location` 映射到 `PresetV6`（见模块文档）。
///
/// `false`（默认）先清空 `output_location`，使 `PresetService` 的
/// `false→store.save` / `save_new` 保留规则与桌面 `save_with_output_location(..., false)` 等价
/// （core 随后清空机器名与起始点）；`true` 时设置标志并保留输出位置。不读取 preset JSON 内
/// 任何同名未知键。
fn apply_save_output_flag(preset: &mut PresetV6, extra_save_output_location: bool) {
    preset.extra_save_output_location = extra_save_output_location;
    if !extra_save_output_location {
        preset.output_location.clear();
    }
}

/// `GET /api/v1/presets`。
pub async fn list(State(state): State<Arc<AppState>>) -> Result<Json<PresetListDto>, WebError> {
    state.presets.list().map(Json).map_err(map_preset_error)
}

/// `GET /api/v1/presets/schema`。
pub async fn schema() -> Json<PresetSchemaDto> {
    Json(preset_schema())
}

/// `POST /api/v1/presets/preview`：参数总览/命令行模板/高亮片段/警告。
pub async fn preview(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<PresetPreviewRequest>,
) -> Json<PresetPreviewDto> {
    Json(state.presets.preview(&request.preset))
}

/// 媒体根内普通文件解析错误 → 统一错误（裁剪预览输入：根外 400 `path_outside_root`，
/// 缺失/无效/非普通文件 400 `invalid_path`；不泄露根外存在性）。
pub(crate) fn map_clip_input_error(error: &PathError) -> WebError {
    match error {
        PathError::OutsideRoot(path) => WebError::new(
            ErrorCode::PathOutsideRoot,
            format!(
                "{}：{}",
                ErrorCode::PathOutsideRoot.default_message(),
                path.display()
            ),
        ),
        PathError::NotFound(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("输入路径不存在：{}", path.display()),
        ),
        PathError::NotADirectory(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("不是目录：{}", path.display()),
        ),
        PathError::NotAFile(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("不是普通文件：{}", path.display()),
        ),
        PathError::Invalid(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("无效路径：{}", path.display()),
        ),
    }
}

/// `ClipPreviewError` → 统一错误：路径错误按媒体根口径；ffmpeg 不可启动 503
/// `service_unavailable`；输入导致的截帧失败/超时 422 `invalid_request`；其余服务端错误 500
/// `internal`（仅服务端记录细节，不向客户端泄露临时路径）。
fn map_clip_error(error: ClipPreviewError) -> WebError {
    match error {
        ClipPreviewError::Path(path_error) => map_clip_input_error(&path_error),
        ClipPreviewError::Spawn { ffmpeg, source } => WebError::new(
            ErrorCode::ServiceUnavailable,
            format!(
                "无法启动 ffmpeg（{}）：{source}；请在「设置 → FFmpeg 版本管理」中确认「主要编码任务」的 ffmpeg 路径",
                ffmpeg.display()
            ),
        ),
        ClipPreviewError::Timeout { .. } | ClipPreviewError::FfmpegFailed { .. } => {
            WebError::new(ErrorCode::InvalidRequest, error.to_string())
        }
        ClipPreviewError::TempDir { path, source } => {
            eprintln!(
                "{LOG_PREFIX} [错误] 无法创建裁剪预览临时目录 {}：{source}",
                path.display()
            );
            WebError::new(ErrorCode::Internal, "无法生成裁剪预览")
        }
        ClipPreviewError::Wait(message) => {
            eprintln!("{LOG_PREFIX} [错误] 裁剪预览等待 ffmpeg 失败：{message}");
            WebError::new(ErrorCode::Internal, "无法生成裁剪预览")
        }
        ClipPreviewError::ReadOutput { path, source } => {
            eprintln!(
                "{LOG_PREFIX} [错误] 无法读取裁剪预览结果 {}：{source}",
                path.display()
            );
            WebError::new(ErrorCode::Internal, "无法生成裁剪预览")
        }
        ClipPreviewError::MissingOutput => {
            eprintln!("{LOG_PREFIX} [错误] 裁剪预览：ffmpeg 未生成预览图");
            WebError::new(ErrorCode::Internal, "无法生成裁剪预览")
        }
    }
}

/// `POST /api/v1/presets/clip-preview`：截取 `input_path` 在 `timestamp` 处的 PNG。
///
/// ffmpeg 路径取共享 `FfmpegService` 的 PrimaryEncode 解析结果（随 `/ffmpeg/versions`
/// 更新即时生效）；截帧在 `spawn_blocking` 执行，输入校验失败不会启动 ffmpeg。
pub async fn clip_preview(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<ClipPreviewRequest>,
) -> Response {
    let ffmpeg = {
        let service = state
            .ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        service.resolve(FfmpegFeature::PrimaryEncode).ffmpeg
    };
    let previewer = ClipPreviewer::new(
        ffmpeg,
        Arc::clone(&state.media),
        state.data.tmp_dir.join("crop-preview"),
    );
    let input = PathBuf::from(request.input_path);
    let timestamp = request.timestamp.unwrap_or_default();
    let outcome = tokio::task::spawn_blocking(move || previewer.render(&input, &timestamp)).await;
    match outcome {
        Ok(Ok(bytes)) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| WebError::from_code(ErrorCode::Internal).into_response()),
        Ok(Err(error)) => map_clip_error(error).into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 裁剪预览阻塞任务失败：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// 原始 JSON 请求体拒绝 → 统一错误：超限 413 `json_too_large`；其余 400 `bad_request`。
fn map_bytes_rejection(rejection: BytesRejection) -> WebError {
    match rejection {
        BytesRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_)) => {
            WebError::from_code(ErrorCode::JsonTooLarge)
        }
        _ => WebError::from_code(ErrorCode::BadRequest),
    }
}

/// `Content-Type` 是否为 JSON（接受 `application/json` 及带参数形式如 `; charset=utf-8`）。
fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("application/json"))
}

/// `POST /api/v1/presets/import`：原始 3FUI 预设 JSON（≤1 MiB）导入为**新**用户预设。
pub async fn import(
    State(state): State<Arc<AppState>>,
    query: Result<Query<ImportQuery>, QueryRejection>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<PresetNameDto>, WebError> {
    if !is_json_content_type(&headers) {
        return Err(WebError::from_code(ErrorCode::UnsupportedMediaType));
    }
    let Query(query) = query.map_err(|_| WebError::from_code(ErrorCode::BadRequest))?;
    let bytes = body.map_err(map_bytes_rejection)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| WebError::new(ErrorCode::InvalidPreset, "预设 JSON 不是有效的 UTF-8 文本"))?;
    let name = state
        .presets
        .import_json_with_name(text, query.name.as_deref())
        .map_err(map_preset_error)?;
    Ok(Json(PresetNameDto { name }))
}

/// `POST /api/v1/presets/user`：`{name?, preset, extra_save_output_location?}` → `{name}`。
pub async fn save_new(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<PresetSaveNewRequest>,
) -> Result<Json<PresetNameDto>, WebError> {
    let mut preset = request.preset;
    apply_save_output_flag(&mut preset, request.extra_save_output_location);
    let requested = request.name.as_deref().unwrap_or("");
    let name = state
        .presets
        .save_new(requested, &preset)
        .map_err(map_preset_error)?;
    Ok(Json(PresetNameDto { name }))
}

/// `GET /api/v1/presets/user/{name}`。
pub async fn get_user(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<PresetDetailDto>, WebError> {
    let name = path_param_name(name)?;
    state
        .presets
        .load_user(&name)
        .map(Json)
        .map_err(map_preset_error)
}

/// `GET /api/v1/presets/community/{name}`。
pub async fn get_community(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<PresetDetailDto>, WebError> {
    let name = path_param_name(name)?;
    state
        .presets
        .load_community(&name)
        .map(Json)
        .map_err(map_preset_error)
}

/// `GET /api/v1/presets/builtin/{name}`。
pub async fn get_builtin(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<PresetDetailDto>, WebError> {
    let name = path_param_name(name)?;
    state
        .presets
        .load_builtin(&name)
        .map(Json)
        .map_err(map_preset_error)
}

/// `PUT /api/v1/presets/user/{name}`：`{preset, extra_save_output_location?}` → `{name}`。
pub async fn save_user(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    JsonBody(request): JsonBody<PresetSaveRequest>,
) -> Result<Json<PresetNameDto>, WebError> {
    let name = path_param_name(name)?;
    let mut preset = request.preset;
    apply_save_output_flag(&mut preset, request.extra_save_output_location);
    let saved = state
        .presets
        .save_user(&name, &preset)
        .map_err(map_preset_error)?;
    Ok(Json(PresetNameDto { name: saved }))
}

/// `DELETE /api/v1/presets/user/{name}` → 204。
pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<StatusCode, WebError> {
    let name = path_param_name(name)?;
    state.presets.delete_user(&name).map_err(map_preset_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/presets/user/{name}/copy`：`{name?}` → `{name}`。
pub async fn copy_user(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    JsonBody(request): JsonBody<PresetCopyRequest>,
) -> Result<Json<PresetNameDto>, WebError> {
    let name = path_param_name(name)?;
    let new_name = state
        .presets
        .copy_to_user(&name, request.name.as_deref())
        .map_err(map_preset_error)?;
    Ok(Json(PresetNameDto { name: new_name }))
}

/// `POST /api/v1/presets/user/{name}/rename`：`{new_name}` → `{name}`。
pub async fn rename_user(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    JsonBody(request): JsonBody<PresetRenameRequest>,
) -> Result<Json<PresetNameDto>, WebError> {
    let name = path_param_name(name)?;
    let new_name = state
        .presets
        .rename_user(&name, &request.new_name)
        .map_err(map_preset_error)?;
    Ok(Json(PresetNameDto { name: new_name }))
}

/// ASCII 安全文件名词干（`filename="..."` 回退）：保留 ASCII 字母数字与 `-`/`_`，其余替换
/// 为 `_`；若无可用 ASCII 字符回退 `preset`。
fn ascii_safe_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "preset".to_owned()
    } else {
        trimmed.to_owned()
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

/// `Content-Disposition: attachment; filename="<safe>.json"; filename*=UTF-8''<pct>`。
fn content_disposition_attachment(name: &str) -> String {
    let safe = format!("{}.json", ascii_safe_stem(name));
    let encoded = percent_encode_rfc5987(&format!("{name}.json"));
    format!("attachment; filename=\"{safe}\"; filename*=UTF-8''{encoded}")
}

/// `GET /api/v1/presets/user/{name}/export`：用户预设原始 JSON 附件。
pub async fn export_user(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Response, WebError> {
    let name = path_param_name(name)?;
    // 先取规范名称（不含 `.json`；与大小写/后缀归一后的实际用户预设名一致）。
    let detail = state.presets.load_user(&name).map_err(map_preset_error)?;
    let text = state
        .presets
        .export_json(&detail.name)
        .map_err(map_preset_error)?;
    let disposition = HeaderValue::from_str(&content_disposition_attachment(&detail.name))
        .map_err(|_| WebError::from_code(ErrorCode::Internal))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from(text))
        .map_err(|_| WebError::from_code(ErrorCode::Internal))
}

/// `PUT /api/v1/presets/order` → 204（写 `.preset-order.txt`）。
pub async fn put_order(
    State(state): State<Arc<AppState>>,
    JsonBody(update): JsonBody<PresetOrderUpdate>,
) -> Result<StatusCode, WebError> {
    state
        .presets
        .write_order(&update.names)
        .map_err(map_preset_error)?;
    Ok(StatusCode::NO_CONTENT)
}
