//! 静态 SPA 资源与回退（安全头/CSP 由 `router.rs` 全局层添加）。
//!
//! 规则：
//! - `/`、`/index.html` 返回 `<static_dir>/index.html`（`Cache-Control: no-cache`）；
//! - `/assets/*` 返回 `<static_dir>/assets/*`（校验路径段；canonicalize 后 **assets 根必须
//!   仍在 canonical 静态根内**（`<static_dir>/assets` 外链/符号链接 → fail-closed 404），
//!   且目标必须仍在 assets 根内；拒绝 `..`/编码穿越/目录外符号链接；`immutable` 长缓存）；
//! - 静态文件（index/assets/favicon）存在预压缩兄弟文件（`<file>.gz`，构建产物如
//!   `assets/pkg/x.wasm.gz`、`index.html.gz`）且请求 `Accept-Encoding` 接受 gzip 时，
//!   原样返回压缩体：`Content-Encoding: gzip`、`Vary: Accept-Encoding`、`Content-Length`
//!   为压缩体长度（不重复压缩，Content-Type 仍按逻辑文件判定）；不接受 gzip、`.gz`
//!   缺失或读取失败时回退明文；存在 `.gz` 变体时明文响应也带 `Vary: Accept-Encoding`。
//!   `.gz` 兄弟文件同样 canonicalize 并限制在允许根内（越界符号链接忽略并回退明文）；
//! - `/favicon.ico` 返回 `<static_dir>/favicon.ico`（`no-cache`）；
//! - API 命名空间按原始、解码与规范化（折叠斜杠/解析 `.`/`..`）路径判定；编码或非规范的
//!   `/api*`、`/healthz*` 一律 JSON 404（不回退 SPA）；其余无扩展名 GET/HEAD 回退 `index.html`；
//! - 带扩展名但不存在/不匹配的路径、以及静态目录外符号链接 → 404 `not_found`；
//! - 静态目录缺失或缺少 `index.html` → 503 `service_unavailable`（API 仍可用）；
//! - 非 GET/HEAD 请求 → 405 `method_not_allowed`；
//! - 所有静态响应都由 `router.rs` 的全局层补齐安全头；错误响应统一走 [`WebError`]。
//!
//! 静态文件读取使用 `tokio::fs`；请求路径先做百分号解码（单次），再按 `/` 分段校验。
//! 不使用 `OriginalUri`/`X-Forwarded-*`；路径安全以 canonicalize + `starts_with` 为准。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::ErrorCode;

use crate::LOG_PREFIX;
use crate::error::WebError;
use crate::state::AppState;

const INDEX_CACHE_CONTROL: &str = "no-cache";
const ASSET_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// 顶层 fallback：处理静态 SPA、静态资源与未知的非 API 路径。
pub async fn spa_fallback(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path();
    // 先单次百分号解码：无法解码的路径 fail-closed 为 JSON 404（不回退 SPA）。
    let Some(decoded) = percent_decode(path) else {
        return WebError::from_code(ErrorCode::NotFound).into_response();
    };
    // `/api`、`/api/*`、`/healthz`、`/healthz/*` 不得回退 SPA（未知 API/healthz 路由为 JSON 404）。
    // 原始路径、解码路径与规范化路径（折叠重复斜杠、解析 `.`/`..` 段）任一命中即拒绝，
    // 防止 `/%61pi/...`、`/api%2f...`、`/./api/...`、`//api/...` 等编码/非规范形式绕过 API 判定。
    if is_api_like(path) || is_api_like(&decoded) || is_api_like(&normalize_path(&decoded)) {
        return WebError::from_code(ErrorCode::NotFound).into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return WebError::from_code(ErrorCode::MethodNotAllowed).into_response();
    }
    if decoded.contains('\0') {
        return not_found();
    }
    serve_static(
        &state.config.static_dir,
        &decoded,
        method == Method::HEAD,
        &headers,
    )
    .await
}

/// `/api`、`/api/*`、`/healthz`、`/healthz/*`：不得作为 SPA 回退。
fn is_api_like(path: &str) -> bool {
    path == "/api"
        || path.starts_with("/api/")
        || path == "/healthz"
        || path.starts_with("/healthz/")
}

/// 规范化请求路径（仅用于 API 命名空间判定）：把 `\` 视为分隔符（跨平台 fail-closed）、
/// 折叠重复斜杠、忽略 `.` 段、按 `..` 回退段（不在根之上继续回退），结果始终以 `/` 开头。
fn normalize_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return "/".to_owned();
    }
    let mut normalized = String::with_capacity(path.len());
    for segment in segments {
        normalized.push('/');
        normalized.push_str(segment);
    }
    normalized
}

async fn serve_static(static_dir: &Path, path: &str, head: bool, headers: &HeaderMap) -> Response {
    let root = match canonical_static_root(static_dir).await {
        Ok(root) => root,
        Err(response) => return response,
    };
    if path == "/" || path == "/index.html" {
        return serve_index(&root, head, headers).await;
    }
    if path == "/favicon.ico" {
        return serve_favicon(&root, head, headers).await;
    }
    if let Some(relative) = asset_relative(path) {
        return serve_asset(&root, relative, head, headers).await;
    }
    if is_spa_route(path) {
        return serve_index(&root, head, headers).await;
    }
    not_found()
}

/// canonical 静态根；缺失/非目录 → 503 `service_unavailable`。
async fn canonical_static_root(static_dir: &Path) -> Result<PathBuf, Response> {
    match tokio::fs::canonicalize(static_dir).await {
        Ok(root) => match tokio::fs::metadata(&root).await {
            Ok(metadata) if metadata.is_dir() => Ok(root),
            Ok(_) => Err(static_unavailable()),
            Err(_) => Err(static_unavailable()),
        },
        Err(_) => Err(static_unavailable()),
    }
}

async fn serve_index(root: &Path, head: bool, headers: &HeaderMap) -> Response {
    let canonical = match tokio::fs::canonicalize(root.join("index.html")).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return static_unavailable();
        }
        Err(error) => return internal(format!("无法定位 index.html：{error}")),
    };
    if !canonical.starts_with(root) {
        return not_found();
    }
    respond_with_static_file(
        &canonical,
        root,
        "text/html; charset=utf-8",
        INDEX_CACHE_CONTROL,
        headers,
        head,
        MissingStatic::Unavailable,
    )
    .await
}

async fn serve_favicon(root: &Path, head: bool, headers: &HeaderMap) -> Response {
    let canonical = match tokio::fs::canonicalize(root.join("favicon.ico")).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return not_found(),
        Err(error) => return internal(format!("无法定位 favicon.ico：{error}")),
    };
    if !canonical.starts_with(root) {
        return not_found();
    }
    match tokio::fs::metadata(&canonical).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return not_found(),
        Err(_) => return not_found(),
    }
    respond_with_static_file(
        &canonical,
        root,
        mime_for_path(&canonical),
        INDEX_CACHE_CONTROL,
        headers,
        head,
        MissingStatic::NotFound,
    )
    .await
}

async fn serve_asset(root: &Path, relative: &str, head: bool, headers: &HeaderMap) -> Response {
    if !validate_asset_relative(relative) {
        return not_found();
    }
    let assets_root = match tokio::fs::canonicalize(root.join("assets")).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return not_found(),
        Err(error) => return internal(format!("无法访问 assets 目录：{error}")),
    };
    // assets 目录本身必须位于 canonical 静态根内：`<static_dir>/assets` 若是指向静态根外的
    // 符号链接/外链，canonicalize 后不在 root 下 —— fail-closed（404），不得继续用其作为
    // 后续前缀校验的“根”（否则会以根外目录为基准放行读取）。
    if !assets_root.starts_with(root) {
        return not_found();
    }
    match tokio::fs::metadata(&assets_root).await {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return not_found(),
        Err(_) => return not_found(),
    }
    let canonical = match tokio::fs::canonicalize(assets_root.join(relative)).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return not_found(),
        Err(error) => return internal(format!("无法定位静态资源：{error}")),
    };
    // 符号链接逃逸（指向 assets 目录外）一律拒绝。
    if !canonical.starts_with(&assets_root) {
        return not_found();
    }
    match tokio::fs::metadata(&canonical).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return not_found(),
        Err(_) => return not_found(),
    }
    respond_with_static_file(
        &canonical,
        &assets_root,
        mime_for_path(&canonical),
        ASSET_CACHE_CONTROL,
        headers,
        head,
        MissingStatic::NotFound,
    )
    .await
}

/// 明文读取遇到 `NotFound` 时的既有行为：index 缺失 → 503（静态前端未就绪）；
/// favicon/assets 缺失 → 404。
#[derive(Clone, Copy)]
enum MissingStatic {
    NotFound,
    Unavailable,
}

/// 返回静态文件响应并按 `Accept-Encoding` 协商预压缩 `.gz` 兄弟文件。
///
/// - `canonical` 是已通过安全校验的明文文件 canonical 路径；`scope_root` 是
///   `canonical` 必须位于其中的 canonical 允许根（assets 为 assets 根，其余为静态根）；
/// - `.gz` 变体仅在 canonicalize 后仍位于 `scope_root` 内且为普通文件时可用；
///   缺失、越界或读取失败都回退明文（不因可选变体失败而破坏既有错误映射）；
/// - 压缩体原样返回（不做服务端压缩），`Content-Length` 为压缩体长度；
/// - 存在可用 `.gz` 变体时，无论本次返回压缩体还是明文都声明 `Vary: Accept-Encoding`。
async fn respond_with_static_file(
    canonical: &Path,
    scope_root: &Path,
    content_type: &'static str,
    cache_control: &'static str,
    headers: &HeaderMap,
    head: bool,
    missing: MissingStatic,
) -> Response {
    let gzip_variant = resolve_gzip_variant(canonical, scope_root).await;
    if let Some(gzip_path) = gzip_variant.as_ref()
        && accepts_gzip(headers)
    {
        // 预压缩兄弟文件读取失败（如竞态删除）时走下面的明文回退。
        if let Ok(bytes) = tokio::fs::read(gzip_path).await {
            return file_response(bytes, content_type, cache_control, head, Some("gzip"), true);
        }
    }
    match tokio::fs::read(canonical).await {
        Ok(bytes) => file_response(
            bytes,
            content_type,
            cache_control,
            head,
            None,
            gzip_variant.is_some(),
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match missing {
            MissingStatic::NotFound => not_found(),
            MissingStatic::Unavailable => static_unavailable(),
        },
        Err(error) => internal(format!("无法读取静态文件 {}：{error}", canonical.display())),
    }
}

/// 解析 `<canonical>.gz` 预压缩兄弟文件：必须 canonicalize 成功、仍位于 `scope_root`
/// 内且为普通文件；否则视为没有可用变体（越界符号链接被忽略，回退明文）。
async fn resolve_gzip_variant(canonical: &Path, scope_root: &Path) -> Option<PathBuf> {
    let mut candidate = canonical.as_os_str().to_os_string();
    candidate.push(".gz");
    let resolved = tokio::fs::canonicalize(PathBuf::from(candidate))
        .await
        .ok()?;
    if !resolved.starts_with(scope_root) {
        return None;
    }
    match tokio::fs::metadata(&resolved).await {
        Ok(metadata) if metadata.is_file() => Some(resolved),
        _ => None,
    }
}

/// 请求是否接受 gzip 预压缩体（RFC 9110 `Accept-Encoding` 协商）。
///
/// 支持逗号分隔多编码、大小写不敏感、`q=` 质量值（`q=0` 拒绝）与通配符 `*`；
/// 显式 `gzip` 优先于 `*`。未提供 `Accept-Encoding` 或仅列其它编码时返回 `false`。
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut explicit_gzip: Option<bool> = None;
    let mut wildcard: Option<bool> = None;
    for value in headers.get_all(header::ACCEPT_ENCODING).iter() {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if coding.is_empty() {
                continue;
            }
            let mut acceptable = true;
            for param in parts {
                let Some((name, raw_value)) = param.split_once('=') else {
                    continue;
                };
                if name.trim().eq_ignore_ascii_case("q") {
                    acceptable = raw_value
                        .trim()
                        .parse::<f32>()
                        .map(|quality| quality > 0.0)
                        .unwrap_or(false);
                }
            }
            match coding.as_str() {
                "gzip" => explicit_gzip = Some(acceptable),
                "*" => wildcard = Some(acceptable),
                _ => {}
            }
        }
    }
    explicit_gzip.or(wildcard).unwrap_or(false)
}

/// `/assets` 或 `/assets/<相对路径>` → 相对路径（空串交给校验拒绝）。
fn asset_relative(path: &str) -> Option<&str> {
    if path == "/assets" {
        return Some("");
    }
    path.strip_prefix("/assets/")
}

/// 相对路径校验：非空、无绝对路径/反斜杠/NUL/冒号、无空段/`.`/`..` 段。
fn validate_asset_relative(relative: &str) -> bool {
    !relative.is_empty()
        && !relative.starts_with('/')
        && !relative.contains('\\')
        && !relative.contains('\0')
        && !relative.contains(':')
        && relative
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// 无扩展名的非 API 路径回退 SPA（`/queue`、`/param/overview` 等）。
fn is_spa_route(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|last| !last.contains('.'))
}

/// 单次百分号解码；非法转义或非 UTF-8 → `None`（按 404 处理，不 panic）。
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex_value(*bytes.get(index + 1)?)?;
                let low = hex_value(*bytes.get(index + 2)?)?;
                output.push((high << 4) | low);
                index += 3;
            }
            byte => {
                output.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(output).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn file_response(
    bytes: Vec<u8>,
    content_type: &'static str,
    cache_control: &'static str,
    head: bool,
    content_encoding: Option<&'static str>,
    vary_accept_encoding: bool,
) -> Response {
    let length = bytes.len();
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    if let Some(encoding) = content_encoding {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
    if vary_accept_encoding {
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    let body = if head {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    (StatusCode::OK, headers, body).into_response()
}

/// 静态资源 Content-Type（按文件扩展名；未知类型为 `application/octet-stream`）。
fn mime_for_path(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "wasm" => "application/wasm",
        "gz" => "application/gzip",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        _ => "application/octet-stream",
    }
}

fn not_found() -> Response {
    WebError::from_code(ErrorCode::NotFound).into_response()
}

fn static_unavailable() -> Response {
    WebError::new(
        ErrorCode::ServiceUnavailable,
        "静态前端尚未就绪（静态目录不存在或缺少 index.html）",
    )
    .into_response()
}

fn internal(message: String) -> Response {
    eprintln!("{LOG_PREFIX} [错误] {message}");
    WebError::from_code(ErrorCode::Internal).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_collapses_slashes_and_resolves_dot_segments() {
        assert_eq!(normalize_path("/api/v1/unknown"), "/api/v1/unknown");
        assert_eq!(normalize_path("//api//v1/unknown"), "/api/v1/unknown");
        assert_eq!(normalize_path("/./api/./v1/unknown"), "/api/v1/unknown");
        assert_eq!(normalize_path("/api/../v1"), "/v1");
        assert_eq!(normalize_path("/../../api"), "/api");
        assert_eq!(normalize_path("/api\\v1\\unknown"), "/api/v1/unknown");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("/queue/"), "/queue");
    }

    #[test]
    fn encoded_and_normalized_api_paths_are_detected() {
        for raw in [
            "/%61pi/v1/unknown",
            "/api%2fv1/unknown",
            "/%2fapi/v1/unknown",
            "/%61pi",
            "/api%5cv1/unknown",
            "/%68ealthz/extra",
        ] {
            let decoded = percent_decode(raw).expect("测试路径应可解码");
            assert!(
                is_api_like(raw) || is_api_like(&decoded) || is_api_like(&normalize_path(&decoded)),
                "编码/非规范 API 路径应判定为 API：{raw} → {decoded}"
            );
        }
        for raw in ["/%71ueue", "/queue", "/%61ssets/app.js", "/"] {
            let decoded = percent_decode(raw).expect("测试路径应可解码");
            assert!(
                !is_api_like(raw)
                    && !is_api_like(&decoded)
                    && !is_api_like(&normalize_path(&decoded)),
                "普通 SPA/静态路径不应判定为 API：{raw}"
            );
        }
    }

    #[test]
    fn percent_decode_rejects_invalid_escapes_and_accepts_utf8() {
        assert_eq!(percent_decode("/%61pi").as_deref(), Some("/api"));
        assert_eq!(
            percent_decode("/%E4%B8%AD%E6%96%87").as_deref(),
            Some("/中文")
        );
        assert_eq!(percent_decode("/%zz"), None);
        assert_eq!(percent_decode("/%e"), None);
        assert_eq!(percent_decode("/%"), None);
    }

    #[test]
    fn gzip_negotiation_parses_accept_encoding() {
        let request = |value: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(
                    header::ACCEPT_ENCODING,
                    HeaderValue::from_str(value).expect("测试请求头必须有效"),
                );
            }
            headers
        };
        assert!(
            !accepts_gzip(&request(None)),
            "无 Accept-Encoding 不返回 gzip"
        );
        assert!(accepts_gzip(&request(Some("gzip"))));
        assert!(accepts_gzip(&request(Some("GZIP"))), "编码名大小写不敏感");
        assert!(accepts_gzip(&request(Some("br, gzip;q=0.5"))));
        assert!(accepts_gzip(&request(Some("deflate, gzip;q=0.001"))));
        assert!(accepts_gzip(&request(Some("*"))), "通配符可匹配 gzip");
        assert!(!accepts_gzip(&request(Some("gzip;q=0"))));
        assert!(
            !accepts_gzip(&request(Some("gzip;q=0, *"))),
            "显式拒绝优先于通配符"
        );
        assert!(!accepts_gzip(&request(Some("gzip;q=bogus"))));
        assert!(!accepts_gzip(&request(Some("br, deflate"))));
        assert!(!accepts_gzip(&request(Some(""))));
    }
}
