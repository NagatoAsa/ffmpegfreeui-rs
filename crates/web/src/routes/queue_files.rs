//! `POST /api/v1/queue/files` 入队路由。
//!
//! 请求 `{preset?, preset_json?, inputs, output_dir?, allow_auto_start?}` → `202 {request_id}`：
//! 1. **严格二选一**：`preset` 与 `preset_json` 必须恰好给一个，缺/都给 → 422 `invalid_request`；
//! 2. 预设解析：
//!    - `preset` 名称按内置 → 用户 → 社区（`PresetService::load_any`）解析并加载；不存在 →
//!      404 `preset_not_found`；名称/JSON 错误按 `PresetError` 映射；加载后按 Web 运行时语义
//!      启用其保存的输出位置（`runtime_use_output_location = !output_location.trim().is_empty()`，
//!      目录存在方才生效）——因此已保存预设的根外既有 `output_location` 会被输出根预校验拒绝；
//!    - `preset_json` 经 `PresetIo::from_str_3fui` 规范化（422 `invalid_preset`），**保持
//!      `output_location` 原值**且不注入 `runtime_use_output_location`（core `#[serde(skip)]`，
//!      保持 false；机器名不匹配/目录缺失时回退输入目录，可入队）；仅入队不写盘；
//! 3. `inputs` 非空（否则 422 `invalid_request`）；逐项 `MediaRoots::resolve_input`（文件或
//!    目录）：越界/符号链接逃逸 → 400 `path_outside_root`；缺失/非法 → 400 `invalid_path`；
//! 4. `output_dir` 若给：`MediaRoots::resolve_output_dir`（必须已存在目录且在根内；不创建），
//!    克隆本批预设并设 `output_location=canonical_dir`、`runtime_use_output_location=true`
//!    （不设 `extra_save_output_location`、不写盘）；
//! 5. **输出根预校验**：对每个输入调用 core `compute_output_path`（与引擎创建期校验同一
//!    算法：空 reserved、当前时间；自动命名/`runtime_use_output_location`/`output_dir` 规则
//!    一致），再经 `OutputRoots::new(媒体根)` + `validate_output`；任一失败（越界/父目录
//!    不存在/无效路径）→ 400 `output_out_of_root`（消息即 `OutputRootError` 的
//!    `"输出路径不在允许的媒体根内：<路径>…"`），**零任务入队**；
//! 6. 全部通过后构造共享 `Arc<PresetV6>`，一次性调用
//!    `QueueService::submit_preset_batch(inputs, preset, allow_auto_start, 0)`：`request_id`
//!    由 service 生成、批次结果经 `ServiceEvent::Batch`（`batch` SSE）发布；返回
//!    `202 {request_id}`。`QueueService` 的预检（分段冲突/缺输出后缀）失败同样表现为
//!    批次失败事件（不产生任务）。
//!
//! 本路由**不调用任何 `PresetStore` 写方法**、不创建目录、不改写预设；所有校验在提交前
//! 完成，失败批次零任务零事件；并发请求各自独立预校验并共享同一不可变预设快照。
//! 写请求的 CSRF+Origin 由 `router.rs` 统一强制。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_core::command::output::compute_output_path;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::io::PresetIo;
use ffmpegfreeui_rs_core::queue::OutputRoots;
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::{QueueFilesRequest, QueueFilesResponse};
use ffmpegfreeui_rs_service::media::PathError;

use crate::LOG_PREFIX;
use crate::error::{JsonBody, WebError};
use crate::routes::presets::map_preset_error;
use crate::state::AppState;

/// 输入路径解析错误 → 统一错误（根外 400 `path_outside_root`；缺失/无效 400 `invalid_path`；
/// 消息含路径）。
fn map_input_path_error(error: &PathError) -> WebError {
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
        PathError::Invalid(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("无效路径：{}", path.display()),
        ),
        PathError::NotADirectory(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("不是目录：{}", path.display()),
        ),
        PathError::NotAFile(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("不是普通文件：{}", path.display()),
        ),
    }
}

/// `output_dir` 覆盖目录解析错误 → 统一错误（根外 400 `path_outside_root`；不存在/非目录/
/// 无效 400 `invalid_path`；必须已存在，不创建）。
fn map_output_dir_error(error: &PathError) -> WebError {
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
            format!("输出目录不存在：{}", path.display()),
        ),
        PathError::NotADirectory(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("输出路径不是目录：{}", path.display()),
        ),
        PathError::Invalid(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("无效输出目录：{}", path.display()),
        ),
        PathError::NotAFile(path) => WebError::new(
            ErrorCode::InvalidPath,
            format!("不是普通文件：{}", path.display()),
        ),
    }
}

/// `POST /api/v1/queue/files`：预校验后一次性入队共享预设的批次。
pub async fn enqueue_files(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<QueueFilesRequest>,
) -> Response {
    // 路径 canonicalize/输出根校验等文件系统操作在阻塞线程池执行，避免慢盘阻塞 async 运行时；
    // 每个请求独立完成预校验后才提交一次批次（全有或全无；失败零任务/零事件）。
    let blocking_state = Arc::clone(&state);
    match tokio::task::spawn_blocking(move || prepare_and_enqueue(&blocking_state, request)).await {
        Ok(Ok(response)) => (StatusCode::ACCEPTED, Json(response)).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 入队校验阻塞任务失败：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// 校验并提交：所有校验在调用 `QueueService::submit_preset_batch` 之前完成（全有或全无）。
fn prepare_and_enqueue(
    state: &AppState,
    request: QueueFilesRequest,
) -> Result<QueueFilesResponse, WebError> {
    // 1) preset 与 preset_json 严格二选一。
    match (request.preset.as_deref(), request.preset_json.as_deref()) {
        (Some(_), Some(_)) => {
            return Err(WebError::new(
                ErrorCode::InvalidRequest,
                "preset 与 preset_json 不能同时提供",
            ));
        }
        (None, None) => {
            return Err(WebError::new(
                ErrorCode::InvalidRequest,
                "必须提供 preset 或 preset_json 之一",
            ));
        }
        _ => {}
    }

    // 2) 预设解析（只读；不写任何预设文件）。
    let mut effective: PresetV6 = if let Some(name) = request.preset.as_deref() {
        let detail = state.presets.load_any(name).map_err(map_preset_error)?;
        let mut preset = detail.preset;
        // Web 无桌面输出页的运行时同步：选中的已保存预设按其保存的输出位置运行（目录存在
        // 方才生效）；因此根外且已存在的 output_location 进入输出根预校验并被 400 拒绝。
        preset.runtime_use_output_location = !preset.output_location.trim().is_empty();
        preset
    } else {
        let text = request.preset_json.as_deref().unwrap_or_default();
        // from_str_3fui 规范化并保留 output_location 原值（不因根外/机器名而删除）；
        // runtime_use_output_location 保持 false（core serde skip，不从 JSON 推断）。
        PresetIo::from_str_3fui(text).map_err(|error| {
            WebError::new(
                ErrorCode::InvalidPreset,
                format!("预设 JSON 解析失败：{error}"),
            )
        })?
    };

    // 3) inputs 非空。
    if request.inputs.is_empty() {
        return Err(WebError::new(ErrorCode::InvalidRequest, "inputs 不能为空"));
    }

    // 4) 逐项解析输入（媒体根内文件或目录；canonical）。
    let mut inputs: Vec<PathBuf> = Vec::with_capacity(request.inputs.len());
    for raw in &request.inputs {
        let resolved = state
            .media
            .resolve_input(Path::new(raw))
            .map_err(|error| map_input_path_error(&error))?;
        inputs.push(resolved);
    }

    // 5) 批级 output_dir 覆盖（仅本批克隆副本；不写预设、不创建目录）。
    if let Some(output_dir) = request.output_dir.as_deref() {
        let canonical_dir = state
            .media
            .resolve_output_dir(Path::new(output_dir))
            .map_err(|error| map_output_dir_error(&error))?;
        effective.output_location = canonical_dir.to_string_lossy().into_owned();
        effective.runtime_use_output_location = true;
        // 不设置 extra_save_output_location；不写盘。
    }

    // 6) 输出根预校验：每个输入的最终输出（与引擎创建期同一 compute_output_path 规则）。
    let roots = OutputRoots::new(state.media.roots().iter().cloned()).map_err(|error| {
        eprintln!("{LOG_PREFIX} [错误] 输出根配置无效（媒体根）：{error}");
        WebError::from_code(ErrorCode::Internal)
    })?;
    for input in &inputs {
        let output = compute_output_path(&effective, input, &HashSet::new(), SystemTime::now());
        if output.as_os_str().is_empty() {
            // 非正常输出用法/完全自己写等无法静态确定最终路径：交由引擎最终强制。
            continue;
        }
        if let Err(error) = roots.validate_output(&output) {
            return Err(WebError::new(ErrorCode::OutputOutOfRoot, error.to_string()));
        }
    }

    // 7) 全部通过后一次性提交（service 生成 request_id；批次结果经 ServiceEvent::Batch）。
    let preset = Arc::new(effective);
    let request_id = state.queue.submit_preset_batch(
        inputs,
        preset,
        request.allow_auto_start.unwrap_or(true),
        0,
    );
    Ok(QueueFilesResponse { request_id })
}
