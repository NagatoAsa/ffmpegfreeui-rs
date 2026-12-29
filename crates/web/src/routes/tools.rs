//! 集成工具 API 路由。
//!
//! - `GET /api/v1/tools/capabilities`：默认主功能 `primary_encode`，支持可选
//!   `?feature=<稳定 id>`；`spawn_blocking` 调共享 `FfmpegService::capabilities`（缓存 +
//!   VMAF/HDR/CUDA 信息；与 `ToolService` 同一实例）；输出冻结的
//!   [`ToolCapabilitiesDto`]（不含 `feature`）；探测失败（缺失/不可执行 ffmpeg）→ 503
//!   `service_unavailable` 明确错误；未知功能 id → 422 `invalid_request`；
//! - `POST /api/v1/tools/probe`：`{path, feature?}`；`spawn_blocking` 内
//!   `MediaRoots::resolve_media_file`（必须媒体根内普通文件；越界/符号链接逃逸 400
//!   `path_outside_root`，缺失/非文件/无效 400 `invalid_path`）→ `ToolService::probe_media`
//!   （失败 422 `invalid_request` 明确错误）；成功返回 core `MediaInfo`；
//! - `POST /api/v1/tools/probe/raw`（additive）：请求体同
//!   `ToolProbeRequest`；缺省 feature=`media_info`（显式 feature 允许，未知 422）；路径校验
//!   同 `/tools/probe`；`ToolService::probe_media_raw` 捕获 ffprobe 原始 stdout（16 MiB 上限、
//!   退出码 0 且可解析），成功 200 `ProbeRawDto{raw,ffprobe,elapsed_ms}`；启动/执行/非 0
//!   退出/解析失败/超限 → 422 `invalid_request` 中性中文错误；
//! - `POST /api/v1/tools/{tool}/plan` 与 `POST /api/v1/tools/{tool}/run`：
//!   `tool` ∈ `concat/mux/extract/quality/bitrate/whisper`（未知 404 `not_found`）；请求体按
//!   工具反序列化为 core/工具页镜像 DTO（字段/枚举 snake_case；缺省=core 默认）；
//!   - **共享路径校验**（plan/run 同一函数，仅读文件系统、不写/不入队）：
//!     输入（源/输入/参考/对比/音频等）必须媒体根内已存在普通文件（非空时校验；越界 400
//!     `path_outside_root`，缺失/非文件/无效 400 `invalid_path`）；输出文件（concat/mux/
//!     whisper）经 core `OutputRoots::validate_output` 校验（必须根内且父目录存在；越界/父
//!     目录缺失/无效一律 400 `output_out_of_root`，消息以
//!     `OUTPUT_OUT_OF_ROOT_MESSAGE + "：" + 路径` 开头）；extract 输出目录非空时经
//!     `MediaRoots::resolve_output_dir`（必须已存在目录且根内；越界 400
//!     `output_out_of_root`，缺失/非目录 400 `invalid_path`；空/“输出到原目录”= 源目录）；
//!     quality（无输出）与 bitrate（无输出）不校验输出；Whisper 模型/VAD 模型、quality
//!     本地模型为只读素材不设根限（仍为 JSON 字符串路径，存在性/能力由 service/core 校验）；
//!   - plan 调 `ToolService::plan_prepared`（探测/注入后调用纯规划；命令构建全部来自
//!     core 构建器；不写 concat 清单/质量统计目录、不入队）；
//!   - run 调 `ToolService::run`：**归属固定** `concat/mux/whisper` → `{kind:"task",
//!     task_id}`（经 `AddCommandLineTask` 入队）；`extract/bitrate/quality` →
//!     `{kind:"run", run_id}`（后台运行）；规划/能力错误 422 `invalid_request`（含缺失
//!     whisper 滤镜/模型等明确中文消息）；队列不可用/入队等待超时 503 `service_unavailable`；
//!   - 质量 run 增量：请求体可带与 `QualityRequest` 字段同级的兄弟字段 `page_config`
//!     （可选 JSON 对象；在 DTO 解析前从原始 JSON 提取，不进入 core `QualityJob`；`null`
//!     视为未提供）。形状非法（非对象/含保留键 `version`/`evaluation`）在启动前 422
//!     `invalid_request`；合法时运行前 best-effort 写入页面存储（失败不阻断运行，不写坏
//!     文件）；plan 路由忽略 `page_config`。`QualityRequest.preserve_existing`（缺省
//!     false）由 run 传给页面 sink（plan 忽略）。已有活动质量运行时拒绝启动第二个质量
//!     run：409 `conflict`「已有质量评测正在运行」（单活动守卫在 `ToolService` 内原子
//!     claim，含并发 start）；
//! - `GET /api/v1/tools/runs/{run_id}`：`ToolRunDto`（状态/进度/输出/error；比特率
//!   运行终态附带可选 `bitrate` 逐文件结果，运行中省略；仅内存，重启丢失）；
//!   不存在 404 `run_not_found`；
//! - `GET /api/v1/tools/runs/{run_id}/bitrate/files/{index}/points?offset=&limit=`：
//!   终态比特率运行的单文件采样点分页（`offset` 缺省 0，`limit` 缺省
//!   `BITRATE_POINTS_PAGE_SIZE`/上限 `BITRATE_POINTS_PAGE_LIMIT_MAX`）；响应
//!   `{offset,limit,total,points}`，`total` 与该文件终态摘要 `point_count` 相等；
//!   `offset==total` / `point_count==0` 返回 200 空页。查询非法（负数/非整数/重复字段）、
//!   `limit` 为 0 或超上限、`offset > total` → 422 `invalid_request`（路径 `index` 非整数
//!   同样 422）；未知 run 404 `run_not_found`、越界文件序号 404 `not_found`；非比特率
//!   运行/运行中/该文件无结果/结果已清理 → 409 `conflict`；未认证 401 沿用受保护层。
//! - `DELETE /api/v1/tools/runs/{run_id}`：运行中 → `ToolService::cancel_run` 成功
//!   204；已完成/已取消/失败等终态（或取消竞态失败）→ 409 `conflict`；不存在 404
//!   `run_not_found`。
//! - `GET /api/v1/tools/vmaf-model-check`：VMAF 逐模型检查信封
//!   `{check, scan_error?, vmaf_models}`（additive）；未启动/重启后 `check=null`；
//! - `POST /api/v1/tools/vmaf-model-check`：`spawn_blocking` 校验 Quality 能力
//!   （缺失/不可执行 → 503 `service_unavailable`）→ `vmaf_check_guard` 串行锁内检查是否
//!   已有未结束的检查（有 → 409 `conflict`）→ `ToolService::start_vmaf_model_check()`；
//!   成功 202 + 信封；扫描/滤镜错误异步写入快照 `error`/`scan_error`；
//! - `DELETE /api/v1/tools/vmaf-model-check`：运行中 → 取消并 202 + 快照
//!   （`cancelled=true`，随后 GET 收敛到终态）；未启动/已结束 → 409 `conflict`。
//!
//! 写请求的 CSRF+Origin 由 `router.rs` 对 protected 路由层统一强制；安全头与
//! `Cache-Control: no-store` 由全局层补齐。本模块不复制 core 工具命令构建逻辑
//! （plan/run 均委托 `ToolService`/`core::tools::*`），不直接写任何输出/清单/统计文件。

use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::queue::OutputRoots;
use ffmpegfreeui_rs_core::queue::output_roots::{OUTPUT_OUT_OF_ROOT_MESSAGE, OutputRootError};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::{
    BITRATE_POINTS_PAGE_SIZE, BitrateRequest, ConcatRequest, ExtractRequest, MuxRequest,
    ProbeRawDto, QualityRequest, ToolCapabilitiesDto, ToolKind, ToolPlanDto, ToolProbeRequest,
    ToolRequestDto, ToolRunResponse, ToolRunState, VmafModelCheckDto, VmafModelCheckEnvelope,
    WhisperRequest,
};
use ffmpegfreeui_rs_service::media::{MediaRoots, PathError};
use ffmpegfreeui_rs_service::quality_page::{QualityPageError, validate_page_config_value};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::LOG_PREFIX;
use crate::error::{JsonBody, WebError};
use crate::state::AppState;

/// `GET /tools/capabilities` 查询参数（省略 = `primary_encode`；空串/未知 id → 422）。
#[derive(Debug, Default, Deserialize)]
pub struct ToolsCapabilitiesQuery {
    /// 功能稳定 id（`primary_encode`/`media_info`/...）。
    #[serde(default)]
    pub feature: Option<String>,
}

/// `GET /tools/runs/{run_id}/bitrate/files/{index}/points` 查询参数
/// （`offset` 缺省 0；`limit` 缺省 [`BITRATE_POINTS_PAGE_SIZE`]，上限由 service 校验）。
#[derive(Debug, Default, Deserialize)]
pub struct BitratePointsQuery {
    /// 本页起始点数偏移。
    #[serde(default)]
    pub offset: Option<usize>,
    /// 本页最大点数。
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 工具路径名 → `ToolKind`（未知工具 404 `not_found`，消息含工具名）。
fn parse_tool(raw: &str) -> Result<ToolKind, WebError> {
    match raw {
        "concat" => Ok(ToolKind::Concat),
        "mux" => Ok(ToolKind::Mux),
        "extract" => Ok(ToolKind::Extract),
        "quality" => Ok(ToolKind::Quality),
        "bitrate" => Ok(ToolKind::Bitrate),
        "whisper" => Ok(ToolKind::Whisper),
        _ => Err(WebError::new(
            ErrorCode::NotFound,
            format!("未知的工具：{raw}"),
        )),
    }
}

/// 功能稳定 id → `FfmpegFeature`（未知 → 422 `invalid_request`，details `{field:"feature"}`）。
fn parse_feature(id: &str) -> Result<FfmpegFeature, WebError> {
    FfmpegFeature::from_id(id).ok_or_else(|| {
        WebError::new(
            ErrorCode::InvalidRequest,
            format!("未知的 FFmpeg 功能：{id}"),
        )
        .with_details(json!({ "field": "feature" }))
    })
}

/// 按路由 `{tool}` 反序列化请求体为统一 `ToolRequestDto`（形状错误 → 422 `invalid_request`）。
///
/// `ToolRequestDto` 的 `tool` 标签由路由路径决定，因此请求体是各工具纯请求结构体
/// （`ConcatRequest` 等），不会要求请求体再带 `tool` 字段。
fn parse_tool_request(tool: ToolKind, value: Value) -> Result<ToolRequestDto, WebError> {
    let invalid = |error: serde_json::Error| {
        WebError::new(
            ErrorCode::InvalidRequest,
            format!("工具请求字段无效：{error}"),
        )
    };
    match tool {
        ToolKind::Concat => serde_json::from_value::<ConcatRequest>(value)
            .map(ToolRequestDto::Concat)
            .map_err(invalid),
        ToolKind::Mux => serde_json::from_value::<MuxRequest>(value)
            .map(ToolRequestDto::Mux)
            .map_err(invalid),
        ToolKind::Extract => serde_json::from_value::<ExtractRequest>(value)
            .map(ToolRequestDto::Extract)
            .map_err(invalid),
        ToolKind::Quality => serde_json::from_value::<QualityRequest>(value)
            .map(ToolRequestDto::Quality)
            .map_err(invalid),
        ToolKind::Bitrate => serde_json::from_value::<BitrateRequest>(value)
            .map(ToolRequestDto::Bitrate)
            .map_err(invalid),
        ToolKind::Whisper => serde_json::from_value::<WhisperRequest>(value)
            .map(ToolRequestDto::Whisper)
            .map_err(invalid),
    }
}

/// 从质量 run 原始 JSON 提取 `page_config`（DTO 解析前；非质量工具忽略）。
///
/// - 缺省或 `null` 视为未提供；
/// - 必须为 JSON 对象且不含保留键 `version`/`evaluation`（共享配置模型校验）；
/// - 非法形状返回 422 `invalid_request`，不启动运行/不写页面存储。
fn take_quality_page_config(tool: ToolKind, value: &mut Value) -> Result<Option<Value>, WebError> {
    if tool != ToolKind::Quality {
        return Ok(None);
    }
    let Some(object) = value.as_object_mut() else {
        return Ok(None);
    };
    let Some(raw) = object.remove("page_config") else {
        return Ok(None);
    };
    match raw {
        Value::Null => Ok(None),
        Value::Object(_) => {
            validate_page_config_value(&raw).map_err(page_config_error)?;
            Ok(Some(raw))
        }
        _ => Err(WebError::new(
            ErrorCode::InvalidRequest,
            "page_config 必须是 JSON 对象",
        )),
    }
}

/// `page_config` 校验错误 → 422 `invalid_request`（保留共享模型/存储的中文消息）。
fn page_config_error(error: QualityPageError) -> WebError {
    match error {
        QualityPageError::InvalidRequest(message) => {
            WebError::new(ErrorCode::InvalidRequest, message)
        }
        other => {
            eprintln!("{LOG_PREFIX} [错误] 校验质量评测页面配置失败：{other}");
            WebError::new(ErrorCode::InvalidRequest, "质量评测页面配置无效")
        }
    }
}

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

/// 输出目录解析错误 → 统一错误（根外 400 `output_out_of_root`，消息统一前缀；不存在/
/// 非目录/无效 400 `invalid_path`；必须已存在，不创建）。
fn map_output_dir_error(error: &PathError) -> WebError {
    match error {
        PathError::OutsideRoot(path) => WebError::new(
            ErrorCode::OutputOutOfRoot,
            format!("{OUTPUT_OUT_OF_ROOT_MESSAGE}：{}", path.display()),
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

/// 输出文件校验错误 → 400 `output_out_of_root`（消息沿用 core 统一前缀与原因）。
fn map_output_root_error(error: OutputRootError) -> WebError {
    WebError::new(ErrorCode::OutputOutOfRoot, error.to_string())
}

/// 校验非空输入路径：媒体根内已存在普通文件（空串交由 core 规划给出字段级错误）。
fn validate_input(media: &MediaRoots, raw: &str) -> Result<(), WebError> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(());
    }
    media
        .resolve_media_file(Path::new(text))
        .map(|_| ())
        .map_err(|error| map_input_path_error(&error))
}

/// 校验非空输出文件路径：根内且父目录存在（core `OutputRoots`；只读校验，不创建目录/
/// 文件、不改写路径）。
fn validate_output_file(roots: &OutputRoots, raw: &str) -> Result<(), WebError> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(());
    }
    roots
        .validate_output(Path::new(text))
        .map(|_| ())
        .map_err(map_output_root_error)
}

/// plan 与 run 共享的请求路径校验（DRY；**只读**：不写文件、不入队、不启动后台运行）。
///
/// 校验字段见模块文档：输入文件媒体根内且存在；输出文件/输出目录根内且父目录/目录存在；
/// Whisper 模型/VAD 模型与 quality 本地模型为只读素材不设根限。请求 DTO 原样保留（不改写
/// 路径），由 `ToolService`/core 构建命令与最终执行。
fn validate_tool_request(state: &AppState, request: &ToolRequestDto) -> Result<(), WebError> {
    let media = &state.media;
    match request {
        ToolRequestDto::Concat(request) => {
            for file in &request.files {
                validate_input(media, file)?;
            }
            let roots = output_roots(state)?;
            validate_output_file(&roots, &request.output)?;
        }
        ToolRequestDto::Mux(request) => {
            for file in &request.files {
                validate_input(media, &file.path)?;
            }
            let roots = output_roots(state)?;
            validate_output_file(&roots, &request.output)?;
        }
        ToolRequestDto::Extract(request) => {
            validate_input(media, &request.source)?;
            let output_dir = request.output_dir.trim();
            // 空/“输出到原目录”/“浏览 ...” = 输出到源文件所在目录（源已在媒体根内）。
            if !output_dir.is_empty() && output_dir != "输出到原目录" && output_dir != "浏览 ..."
            {
                media
                    .resolve_output_dir(Path::new(output_dir))
                    .map_err(|error| map_output_dir_error(&error))?;
            }
        }
        ToolRequestDto::Quality(request) => {
            validate_input(media, &request.reference)?;
            for candidate in &request.candidates {
                validate_input(media, &candidate.path)?;
            }
            // `model` 为 AUTO 标签或本地只读模型 JSON（不设媒体根限制；存在性/可用性由
            // service prepare/core 校验）。
        }
        ToolRequestDto::Bitrate(request) => {
            for file in &request.files {
                validate_input(media, &file.path)?;
            }
        }
        ToolRequestDto::Whisper(request) => {
            validate_input(media, &request.input)?;
            let roots = output_roots(state)?;
            validate_output_file(&roots, &request.destination)?;
            // Whisper 模型/VAD 模型为只读素材（不设媒体根限制，必须为字符串路径；非空与
            // 存在性/滤镜能力由 core `validate_whisper_options`/service prepare 校验）。
        }
    }
    Ok(())
}

/// 构造媒体根对应的输出根集合（与引擎 Web 输出根一致；只读 canonicalize）。
fn output_roots(state: &AppState) -> Result<OutputRoots, WebError> {
    OutputRoots::new(state.media.roots().iter().cloned()).map_err(|error| {
        eprintln!("{LOG_PREFIX} [错误] 输出根配置无效（媒体根）：{error}");
        WebError::from_code(ErrorCode::Internal)
    })
}

/// `ToolService::run` 错误 → HTTP 错误：队列不可用/入队等待超时 → 503；其余（规划/能力/
/// 参数校验，消息为简体中文）→ 422 `invalid_request`。
fn map_run_error(message: String) -> WebError {
    if message.contains("已有质量评测正在运行") {
        // 单活动质量运行守卫（质量页唯一写入者；并发 start 也只允许一个）。
        WebError::new(ErrorCode::Conflict, message)
    } else if message.contains("队列引擎未启动")
        || message.contains("等待队列任务创建超时")
        || message.contains("已提交工具命令")
        || message.contains("无法把工具命令加入队列")
    {
        WebError::new(ErrorCode::ServiceUnavailable, message)
    } else {
        WebError::new(ErrorCode::InvalidRequest, message)
    }
}

/// 运行记录不存在错误（404 `run_not_found`；消息含 id）。
fn run_not_found(run_id: &str) -> WebError {
    WebError::new(ErrorCode::RunNotFound, format!("运行记录不存在：{run_id}"))
}

/// `GET /api/v1/tools/capabilities?feature=`：共享 `FfmpegService` 的能力/VMAF 信息。
pub async fn capabilities(
    State(state): State<Arc<AppState>>,
    query: Result<Query<ToolsCapabilitiesQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(_) => return WebError::from_code(ErrorCode::BadRequest).into_response(),
    };
    let feature = match query.feature.as_deref() {
        None => FfmpegFeature::PrimaryEncode,
        Some(id) => match parse_feature(id) {
            Ok(feature) => feature,
            Err(error) => return error.into_response(),
        },
    };
    let ffmpeg = Arc::clone(&state.ffmpeg);
    // 能力探测会同步启动 ffmpeg 子进程，放到阻塞线程池避免占用 async worker；锁只在阻塞
    // 任务内持有（不跨 await）。
    let result = tokio::task::spawn_blocking(move || {
        let mut guard = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.capabilities(feature)
    })
    .await;
    match result {
        Ok(Ok(capabilities)) => Json(ToolCapabilitiesDto {
            ffmpeg: capabilities.ffmpeg,
            version: capabilities.version,
            encoders: capabilities.encoders,
            filters: capabilities.filters,
            hwaccels: capabilities.hwaccels,
            formats: capabilities.formats,
            vmaf_models: capabilities.vmaf_models,
            vmaf_hdr: capabilities.vmaf_hdr,
            vmaf_cuda: capabilities.vmaf_cuda,
        })
        .into_response(),
        Ok(Err(message)) => {
            // 探测失败（ffmpeg 缺失/不可执行/探测命令失败）：503 + 服务层中文错误
            // （含解析出的 ffmpeg 路径；失败不缓存，下次访问会重新尝试）。
            eprintln!("{LOG_PREFIX} [错误] {message}");
            WebError::new(ErrorCode::ServiceUnavailable, message).into_response()
        }
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 工具能力探测阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// `POST /api/v1/tools/probe`：媒体根内普通文件经 ffprobe 探测为 `MediaInfo`。
pub async fn probe(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<ToolProbeRequest>,
) -> Response {
    let feature = match request.feature.as_deref() {
        None => FfmpegFeature::PrimaryEncode,
        Some(id) => match parse_feature(id) {
            Ok(feature) => feature,
            Err(error) => return error.into_response(),
        },
    };
    let blocking_state = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || -> Result<MediaInfo, WebError> {
        // 路径必须为媒体根内普通文件（canonicalize 后前缀校验；越界/逃逸 400
        // `path_outside_root`，缺失/非文件/无效 400 `invalid_path`）。
        let path = blocking_state
            .media
            .resolve_media_file(Path::new(request.path.trim()))
            .map_err(|error| map_input_path_error(&error))?;
        blocking_state
            .tools
            .probe_media(feature, &path)
            .map_err(|message| {
                WebError::new(
                    ErrorCode::InvalidRequest,
                    format!("探测媒体信息失败：{message}"),
                )
            })
    })
    .await;
    match result {
        Ok(Ok(media)) => Json(media).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 工具探测阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// `POST /api/v1/tools/probe/raw`：媒体根内普通文件经所选功能的
/// ffprobe 探测并返回原始 stdout 与元数据。缺省功能为 `media_info`（与原生探针页一致）；
/// 既有 `/tools/probe` 结构化响应保持不变。
pub async fn probe_raw(
    State(state): State<Arc<AppState>>,
    JsonBody(request): JsonBody<ToolProbeRequest>,
) -> Response {
    let feature = match request.feature.as_deref() {
        None => FfmpegFeature::MediaInfo,
        Some(id) => match parse_feature(id) {
            Ok(feature) => feature,
            Err(error) => return error.into_response(),
        },
    };
    let blocking_state = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || -> Result<ProbeRawDto, WebError> {
        // 路径必须为媒体根内普通文件（canonicalize 后前缀校验；越界/逃逸 400
        // `path_outside_root`，缺失/非文件/无效 400 `invalid_path`）。
        let path = blocking_state
            .media
            .resolve_media_file(Path::new(request.path.trim()))
            .map_err(|error| map_input_path_error(&error))?;
        let output = blocking_state
            .tools
            .probe_media_raw(feature, &path)
            .map_err(|message| WebError::new(ErrorCode::InvalidRequest, message))?;
        let ffprobe = blocking_state.tools.ffprobe_display(feature);
        Ok(ProbeRawDto {
            raw: output.raw,
            ffprobe,
            elapsed_ms: output.elapsed_ms,
        })
    })
    .await;
    match result {
        Ok(Ok(dto)) => Json(dto).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 工具原始探测阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// `POST /api/v1/tools/{tool}/plan`：共享校验后调用 `ToolService::plan_prepared`。
///
/// 纯规划入口：不写文件/不入队/不启动后台运行；需要探测的命令（质量媒体/VMAF 模型、
/// Whisper 滤镜能力）在阻塞线程中由 service 只读探测并注入；校验错误以 core
/// `ToolPlanDto.errors` 返回（HTTP 200）；媒体根/输出根等路径校验失败直接 400。
pub async fn plan(
    State(state): State<Arc<AppState>>,
    AxumPath(tool): AxumPath<String>,
    JsonBody(value): JsonBody<Value>,
) -> Response {
    let tool = match parse_tool(&tool) {
        Ok(tool) => tool,
        Err(error) => return error.into_response(),
    };
    let request = match parse_tool_request(tool, value) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let blocking_state = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || -> Result<ToolPlanDto, WebError> {
        validate_tool_request(&blocking_state, &request)?;
        blocking_state
            .tools
            .plan_prepared(tool, request)
            .map_err(|message| WebError::new(ErrorCode::InvalidRequest, message))
    })
    .await;
    match result {
        Ok(Ok(plan)) => Json(plan).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 工具规划阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// `POST /api/v1/tools/{tool}/run`：共享校验后调用 `ToolService::run`。
///
/// 归属固定：`concat`/`mux`/`whisper` → `{kind:"task", task_id}`（入队）；
/// `extract`/`bitrate`/`quality` → `{kind:"run", run_id}`（后台运行，立即返回）。
pub async fn run(
    State(state): State<Arc<AppState>>,
    AxumPath(tool): AxumPath<String>,
    JsonBody(mut value): JsonBody<Value>,
) -> Response {
    let tool = match parse_tool(&tool) {
        Ok(tool) => tool,
        Err(error) => return error.into_response(),
    };
    // 在 DTO 解析前提取质量页 `page_config`（不得污染 core QualityJob；plan 忽略）。
    let page_config = match take_quality_page_config(tool, &mut value) {
        Ok(config) => config,
        Err(error) => return error.into_response(),
    };
    let request = match parse_tool_request(tool, value) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let blocking_state = Arc::clone(&state);
    let result = tokio::task::spawn_blocking(move || -> Result<ToolRunResponse, WebError> {
        validate_tool_request(&blocking_state, &request)?;
        blocking_state
            .tools
            .run_with_page_config(tool, request, page_config)
            .map_err(map_run_error)
    })
    .await;
    match result {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] 工具运行阻塞任务异常终止：{error}");
            WebError::from_code(ErrorCode::Internal).into_response()
        }
    }
}

/// `GET /api/v1/tools/runs/{run_id}`：后台运行状态（仅内存；重启丢失）。
pub async fn run_status(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    match state.tools.run_status(&run_id) {
        Some(status) => Json(status).into_response(),
        None => run_not_found(&run_id).into_response(),
    }
}

/// `GET /api/v1/tools/runs/{run_id}/bitrate/files/{index}/points`：终态比特率运行
/// 单文件采样点分页。
///
/// 查询参数 `offset`（缺省 0）与 `limit`（缺省 [`BITRATE_POINTS_PAGE_SIZE`]）必须为
/// 非负整数；解析失败 → 422 `invalid_request`。路径 `index` 必须为非负整数（否则 422）。
/// 读取与错误映射委托 `ToolService::bitrate_points_page`（404 `run_not_found`/越界
/// `not_found`；409 `conflict`；422 `invalid_request`）。GET 走受保护层统一会话认证，
/// 不要求 CSRF。
pub async fn bitrate_points(
    State(state): State<Arc<AppState>>,
    AxumPath((run_id, index)): AxumPath<(String, String)>,
    query: Result<Query<BitratePointsQuery>, QueryRejection>,
) -> Response {
    let Query(query) = match query {
        Ok(query) => query,
        Err(_) => {
            return WebError::new(
                ErrorCode::InvalidRequest,
                "查询参数无效：offset/limit 必须为非负整数",
            )
            .into_response();
        }
    };
    let file_index = match index.parse::<usize>() {
        Ok(index) => index,
        Err(_) => {
            return WebError::new(ErrorCode::InvalidRequest, format!("文件序号无效：{index}"))
                .into_response();
        }
    };
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(BITRATE_POINTS_PAGE_SIZE);
    match state
        .tools
        .bitrate_points_page(&run_id, file_index, offset, limit)
    {
        Ok(page) => Json(page).into_response(),
        Err(error) => WebError::from(error).into_response(),
    }
}

/// `DELETE /api/v1/tools/runs/{run_id}`：取消运行中的后台运行。
///
/// 运行中且取消请求生效 → 204；已完成/已取消/失败（或取消竞态失败）→ 409 `conflict`；
/// 不存在 → 404 `run_not_found`。
pub async fn cancel_run(
    State(state): State<Arc<AppState>>,
    AxumPath(run_id): AxumPath<String>,
) -> Response {
    let Some(status) = state.tools.run_status(&run_id) else {
        return run_not_found(&run_id).into_response();
    };
    if status.state != ToolRunState::Running {
        return WebError::new(
            ErrorCode::Conflict,
            format!("运行已结束，无法取消：{run_id}"),
        )
        .into_response();
    }
    if state.tools.cancel_run(&run_id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        // 查询与取消之间运行进入终态：按冲突返回，不谎报取消成功。
        WebError::new(
            ErrorCode::Conflict,
            format!("运行已结束，无法取消：{run_id}"),
        )
        .into_response()
    }
}

// ---------------------------------------------------------------------------
// VMAF 逐模型检查（additive）
// ---------------------------------------------------------------------------

/// 当前 VMAF 逐模型检查信封（`check=None` 表示本进程未启动/重启丢失）。
///
/// - `scan_error` 取共享 `FfmpegService` 最近一次 VMAF 扫描/滤镜查询错误；
/// - `vmaf_models` 取当前缓存的最新扫描列表（检查完成后即刷新，供 Web host 同步模型列表）。
fn vmaf_model_check_envelope(state: &AppState) -> VmafModelCheckEnvelope {
    let check = state.tools.vmaf_model_check_state().map(|check| {
        let snapshot = check.snapshot();
        VmafModelCheckDto {
            running: snapshot.running,
            finished: snapshot.finished,
            cancelled: snapshot.cancelled,
            total: snapshot.total,
            checked: snapshot.checked,
            current_model: snapshot.current_model,
            other_models: snapshot.other_models,
            cuda_available: snapshot.cuda_available,
            error: snapshot.error,
        }
    });
    VmafModelCheckEnvelope {
        check,
        scan_error: state.tools.vmaf_model_scan_error(),
        vmaf_models: state.tools.vmaf_model_names(),
    }
}

/// `GET /api/v1/tools/vmaf-model-check`：当前/最近一轮 VMAF 逐模型检查快照。
pub async fn vmaf_model_check_status(State(state): State<Arc<AppState>>) -> Response {
    Json(vmaf_model_check_envelope(&state)).into_response()
}

/// `POST /api/v1/tools/vmaf-model-check`：启动一轮「检查其他 VMAF 模型」。
///
/// - Quality 能力预检失败（未配置/不可执行 FFmpeg）→ 503 `service_unavailable`；
/// - 已有未结束的检查（含刚启动、线程尚未 `begin` 的窗口）→ 409 `conflict`；
/// - 成功 → 202 + 信封（检查在线程中异步进行，扫描/滤镜错误写入 `error`/`scan_error`）。
pub async fn start_vmaf_model_check(State(state): State<Arc<AppState>>) -> Response {
    // 1) 能力预检：会启动 ffmpeg 子进程，放到阻塞线程池；锁只在阻塞任务内持有（不跨 await）。
    let ffmpeg = Arc::clone(&state.ffmpeg);
    let preflight = tokio::task::spawn_blocking(move || {
        let mut guard = ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.capabilities(FfmpegFeature::Quality).map(|_| ())
    })
    .await;
    match preflight {
        Ok(Ok(())) => {}
        Ok(Err(message)) => {
            eprintln!("{LOG_PREFIX} [错误] {message}");
            return WebError::new(
                ErrorCode::ServiceUnavailable,
                format!("无法检查其他 VMAF 模型：{message}"),
            )
            .into_response();
        }
        Err(error) => {
            eprintln!("{LOG_PREFIX} [错误] VMAF 模型检查能力预检阻塞任务异常终止：{error}");
            return WebError::from_code(ErrorCode::Internal).into_response();
        }
    }
    // 2) 与取消串行：锁内检查活动状态并启动，避免并发 POST 各启动一轮。
    let _guard = state.vmaf_check_guard.lock().await;
    if let Some(check) = state.tools.vmaf_model_check_state() {
        let snapshot = check.snapshot();
        // 刚启动时 running=false、finished=false（线程尚未 begin）：未 finished 即视为活动。
        if !snapshot.finished {
            return WebError::new(
                ErrorCode::Conflict,
                "已有 VMAF 模型检查正在进行，请稍候或先取消",
            )
            .into_response();
        }
    }
    if state.tools.start_vmaf_model_check().is_none() {
        return WebError::new(ErrorCode::ServiceUnavailable, "无法启动 VMAF 模型检查")
            .into_response();
    }
    let envelope = vmaf_model_check_envelope(&state);
    (StatusCode::ACCEPTED, Json(envelope)).into_response()
}

/// `DELETE /api/v1/tools/vmaf-model-check`：取消运行中的 VMAF 逐模型检查。
///
/// 运行中 → 取消并返回 202 + 快照（`cancelled=true`；后台线程随后收敛为 `finished`）；
/// 未启动/已结束/已取消 → 409 `conflict`（不谎报取消成功）。
pub async fn cancel_vmaf_model_check(State(state): State<Arc<AppState>>) -> Response {
    let _guard = state.vmaf_check_guard.lock().await;
    let Some(check) = state.tools.vmaf_model_check_state() else {
        return WebError::new(ErrorCode::Conflict, "当前没有正在进行的 VMAF 模型检查")
            .into_response();
    };
    if check.snapshot().finished {
        return WebError::new(ErrorCode::Conflict, "VMAF 模型检查已结束，无法取消").into_response();
    }
    state.tools.cancel_vmaf_model_check();
    let envelope = vmaf_model_check_envelope(&state);
    (StatusCode::ACCEPTED, Json(envelope)).into_response()
}
