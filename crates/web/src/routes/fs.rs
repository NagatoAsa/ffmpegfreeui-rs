//! 文件浏览路由。
//!
//! - `GET /api/v1/fs/roots` → `{roots:[string]}`：`MediaRoots::roots()`（配置顺序、
//!   canonical 路径）；媒体根校验与数据目录重叠拒绝均在启动装配完成。
//! - `GET /api/v1/fs/list?path=` → `{path?, entries}`：
//!   - 省略 `path`：返回媒体根条目（`MediaRoots::list(None)`），响应**不含** `path`；
//!   - 带 `path`：先校验目录，再复用 `MediaRoots::list(Some(dir))` 列举；响应 `path` 为
//!     canonical 目录路径，条目排序（目录优先、小写名、原名）与 `is_media` 标记由 service
//!     统一给出；
//!   - 路径安全（维护者裁定，与 `/media` 不泄露口径对齐）：
//!     - 空/相对/含 `..`/NUL、文件（非目录）→ 400 `invalid_path`；
//!     - 根外（根外存在/不存在路径、根外/悬空符号链接逃逸）→ 400 `path_outside_root`：
//!       先以「原始路径安全 + `MediaRoots::contains`」判定，根外存在与不存在、符号链接
//!       逃逸与悬空链接返回相同错误体，不泄露根外存在性/内容；
//!     - 根内缺失 → 404 `not_found`；
//!     - 读取目录 IO 失败 → 500 `internal`（仅服务端 stderr 记录路径）。
//! - 路由注册于 `routes::protected_api_routes`：`require_session` 全局覆盖（未认证 401），
//!   GET 不要求 CSRF（`require_csrf` 跳过安全方法）；响应 `Cache-Control: no-store` 与
//!   安全头由 `router.rs` 全局层补齐。

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::api::{FsListDto, FsRootsDto};
use ffmpegfreeui_rs_service::media::{FsError, PathError};
use serde::Deserialize;

use crate::LOG_PREFIX;
use crate::error::WebError;
use crate::state::AppState;

/// `GET /api/v1/fs/list?path=` 查询参数（`path` 省略 = 返回媒体根列表）。
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub path: Option<String>,
}

/// `GET /api/v1/fs/roots`：已校验的 canonical 媒体根（配置顺序）。
pub async fn roots(State(state): State<Arc<AppState>>) -> Json<FsRootsDto> {
    Json(FsRootsDto {
        roots: state
            .media
            .roots()
            .iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect(),
    })
}

/// `GET /api/v1/fs/list?path=`：根列表或根内目录条目。
pub async fn list(
    State(state): State<Arc<AppState>>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<FsListDto>, WebError> {
    // 查询串无法解析（如重复 path、无效转义）→ 400 bad_request（统一 JSON 错误）。
    let Query(query) = query.map_err(|_| WebError::from_code(ErrorCode::BadRequest))?;
    let Some(raw_path) = query.path else {
        let entries = state
            .media
            .list(None)
            .map_err(|error| map_fs_error(&error))?;
        return Ok(Json(FsListDto {
            path: None,
            entries,
        }));
    };
    let path = PathBuf::from(raw_path);
    // 根外判定先于 service：原始路径安全且 `contains` 为 false（根外存在/不存在、逃逸/悬空
    // 符号链接、无法确认落点）→ 400 path_outside_root；现有/不存在的根外路径同体，不泄露。
    // 原始路径不安全（空/相对/`..`/NUL）不做该判定，交由 service 归类为 invalid_path。
    if raw_path_is_safe(&path) && !state.media.contains(&path) {
        return Err(WebError::from_code(ErrorCode::PathOutsideRoot));
    }
    // 目录解析：canonical 路径 + 存在/目录校验（根内文件 → NotADirectory → invalid_path）。
    let directory = state
        .media
        .resolve_output_dir(&path)
        .map_err(|error| map_path_error(&error))?;
    // 条目由 service `MediaRoots::list` 统一给出（排序/媒体标记/隐藏逃逸链接）。
    let entries = state
        .media
        .list(Some(&directory))
        .map_err(|error| map_fs_error(&error))?;
    Ok(Json(FsListDto {
        path: Some(directory.to_string_lossy().into_owned()),
        entries,
    }))
}

/// 与 service 原始路径前置检查一致的「安全路径」判定（仅用于错误归类；真正拒绝由
/// service 完成）：绝对、非空、无 NUL、无 `..` 组件。
fn raw_path_is_safe(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.is_absolute()
        && !path.to_string_lossy().contains('\0')
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

/// `PathError` → 统一错误（`/fs/list` 口径：非法/非目录 400 `invalid_path`；根外 400
/// `path_outside_root`；缺失 404 `not_found`）。
fn map_path_error(error: &PathError) -> WebError {
    match error {
        PathError::Invalid(_) | PathError::NotADirectory(_) | PathError::NotAFile(_) => {
            WebError::from_code(ErrorCode::InvalidPath)
        }
        PathError::OutsideRoot(_) => WebError::from_code(ErrorCode::PathOutsideRoot),
        PathError::NotFound(_) => WebError::from_code(ErrorCode::NotFound),
    }
}

/// `FsError` → 统一错误（`FsError::Read` 仅服务端记录，客户端 500 `internal`）。
fn map_fs_error(error: &FsError) -> WebError {
    match error {
        FsError::Path(path_error) => map_path_error(path_error),
        FsError::Read { path, source } => {
            eprintln!(
                "{LOG_PREFIX} [错误] 无法读取目录 {}：{source}",
                path.display()
            );
            WebError::from_code(ErrorCode::Internal)
        }
    }
}
