//! 媒体文件流路由。
//!
//! `GET/HEAD /api/v1/media?path=`：仅媒体根内存在的普通文件
//! （`MediaRoots::resolve_media_file`）；认证由 `routes::protected_api_routes` 外层的
//! `require_session` 全局覆盖；GET/HEAD 属安全方法，不要求 CSRF/Origin。
//!
//! 路径错误映射（维护者裁定；不泄露根外存在性）：
//! - 空/相对/含 `..`/NUL（`PathError::Invalid`）→ 400 `invalid_path`；
//! - 根外（含根外/悬空符号链接）、缺失、非普通文件（目录）→ **固定** 404 `not_found` +
//!   文案「文件不存在」：所有情况返回完全相同的 JSON 错误体，不区分根外/缺失/目录；
//! - 打开/元数据 IO 失败（非 NotFound，如权限）→ 500 `internal`（仅服务端 stderr 记录）。
//!
//! Range 语义（单范围，`bytes` 单位）：
//! - 无 `Range` → 200 全量（`Content-Length` = 文件长度）；
//! - `bytes=start-end`（`end` 越界夹到 `len - 1`）、`bytes=start-`（到末尾）、`bytes=-suffix`
//!   （`suffix` 大于等于文件长度时取整个文件）→ 206 + `Content-Range: bytes start-end/len`
//!   + `Content-Length`（`end - start + 1`）+ `Accept-Ranges: bytes` + `Content-Type`；
//! - 非法/越界（`start >= len`、`start > end`、`-0`、语法错误、多范围、非 `bytes` 单位、
//!   数字溢出、空文件任意范围）→ 416 + `Content-Range: bytes */len` + `Accept-Ranges: bytes`
//!   （空响应体；`ErrorCode` 没有 416 码，不伪造错误码；维护者已裁定）。
//! - 流式读取：按范围 `seek(SeekFrom::Start(start))` + `AsyncReadExt::take(count)`，以 64 KiB
//!   分块经 `Body::from_stream` 发送，**不整文件读入内存**；最大读取长度 = 范围长度（不超过
//!   文件剩余）。
//! - HEAD：与 GET 相同的状态/头（含 `Content-Range`/`Content-Length`），无 body；不流式读取
//!   文件内容。
//! - `Content-Type` 由本文件固定表 `MEDIA_CONTENT_TYPES`（67 项，与 `MEDIA_EXTENSIONS`
//!   一一对应，小写扩展名不敏感）决定；未知/无扩展名回退 `application/octet-stream`。
//! - `Cache-Control: no-store` 与安全头由 `router.rs` 全局层补齐。

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::ErrorCode;
use ffmpegfreeui_rs_service::media::PathError;
use futures_core::Stream;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf, SeekFrom};

use crate::LOG_PREFIX;
use crate::error::WebError;
use crate::state::AppState;

/// 流式读取块大小（每帧最多 64 KiB；不整文件读入内存）。
const READ_CHUNK_SIZE: usize = 64 * 1024;

/// 未知/无扩展名文件的回退 `Content-Type`。
pub const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";

/// 媒体扩展名 → `Content-Type` 固定映射表（小写扩展名；与 `service::media::MEDIA_EXTENSIONS`
/// 逐项对应，顺序一致；由单元测试钉住）。
pub const MEDIA_CONTENT_TYPES: &[(&str, &str)] = &[
    // 视频
    ("mp4", "video/mp4"),
    ("mkv", "video/x-matroska"),
    ("mov", "video/quicktime"),
    ("avi", "video/x-msvideo"),
    ("webm", "video/webm"),
    ("ts", "video/mp2t"),
    ("m2ts", "video/mp2t"),
    ("flv", "video/x-flv"),
    ("wmv", "video/x-ms-wmv"),
    ("mp4v", "video/mp4"),
    ("m4v", "video/mp4"),
    ("es", "video/mpeg"),
    ("mpg", "video/mpeg"),
    ("mpeg", "video/mpeg"),
    ("vob", "video/mpeg"),
    ("3gp", "video/3gpp"),
    ("ogv", "video/ogg"),
    ("mxf", "application/mxf"),
    ("rmvb", "application/vnd.rn-realmedia-vbr"),
    ("rm", "application/vnd.rn-realmedia"),
    ("divx", "video/divx"),
    ("asf", "video/x-ms-asf"),
    ("f4v", "video/x-f4v"),
    // 音频
    ("mp3", "audio/mpeg"),
    ("aac", "audio/aac"),
    ("flac", "audio/flac"),
    ("wav", "audio/wav"),
    ("m4a", "audio/mp4"),
    ("opus", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("oga", "audio/ogg"),
    ("wma", "audio/x-ms-wma"),
    ("ape", "audio/x-ape"),
    ("alac", "audio/mp4"),
    ("aiff", "audio/aiff"),
    ("aif", "audio/aiff"),
    ("ac3", "audio/ac3"),
    ("dts", "audio/vnd.dts"),
    ("mka", "audio/x-matroska"),
    ("amr", "audio/amr"),
    ("mid", "audio/midi"),
    ("midi", "audio/midi"),
    // 字幕
    ("srt", "application/x-subrip"),
    ("ass", "text/x-ssa"),
    ("ssa", "text/x-ssa"),
    ("vtt", "text/vtt"),
    ("sup", "application/octet-stream"),
    ("sub", "application/octet-stream"),
    ("idx", "application/octet-stream"),
    ("sbv", "text/plain"),
    ("lrc", "text/plain"),
    ("ttml", "application/ttml+xml"),
    ("dfxp", "application/ttml+xml"),
    // 图片
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("png", "image/png"),
    ("webp", "image/webp"),
    ("bmp", "image/bmp"),
    ("gif", "image/gif"),
    ("tif", "image/tiff"),
    ("tiff", "image/tiff"),
    ("avif", "image/avif"),
    ("jxl", "image/jxl"),
    ("heic", "image/heic"),
    ("heif", "image/heif"),
    ("ico", "image/x-icon"),
    ("svg", "image/svg+xml"),
];

/// 路径扩展名对应的 `Content-Type`（大小写不敏感；未知/无扩展名回退
/// [`DEFAULT_CONTENT_TYPE`]）。
#[must_use]
pub fn content_type_for_path(path: &std::path::Path) -> &'static str {
    path.extension()
        .and_then(|extension| extension.to_str())
        .and_then(|extension| {
            let extension = extension.to_ascii_lowercase();
            MEDIA_CONTENT_TYPES
                .iter()
                .find(|(candidate, _)| *candidate == extension)
                .map(|(_, content_type)| *content_type)
        })
        .unwrap_or(DEFAULT_CONTENT_TYPE)
}

/// 单范围请求解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    /// 无 `Range` 头：返回 200 全量。
    Full,
    /// 可满足的闭区间 `[start, end]`（`end < len`）：返回 206。
    Partial {
        /// 起始字节偏移。
        start: u64,
        /// 结束字节偏移（含）。
        end: u64,
    },
    /// 非法/越界/不支持的范围：返回 416。
    Unsatisfiable,
}

/// 解析 `Range` 头（单 `bytes` 范围；`len` 为文件长度）。
///
/// 仅支持单个 `bytes=start-end` / `bytes=start-` / `bytes=-suffix`；多范围、非 `bytes`
/// 单位、语法错误、`start >= len`、`start > end`、`-0` 与空文件的任意范围均为
/// [`ByteRange::Unsatisfiable`]（416）。`end` 越界夹到 `len - 1`；`suffix` 大于等于
/// `len` 时取整个文件。
#[must_use]
pub fn parse_range_header(header: Option<&str>, len: u64) -> ByteRange {
    let Some(raw) = header else {
        return ByteRange::Full;
    };
    let Some((unit, spec)) = raw.trim().split_once('=') else {
        return ByteRange::Unsatisfiable;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return ByteRange::Unsatisfiable;
    }
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(',') || len == 0 {
        return ByteRange::Unsatisfiable;
    }
    let Some((start_part, end_part)) = spec.split_once('-') else {
        return ByteRange::Unsatisfiable;
    };
    if start_part.is_empty() {
        // `bytes=-suffix`：最后 suffix 字节（suffix=0 不可满足）。
        let Some(suffix) = parse_u64_digits(end_part) else {
            return ByteRange::Unsatisfiable;
        };
        if suffix == 0 {
            return ByteRange::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return ByteRange::Partial {
            start,
            end: len - 1,
        };
    }
    let Some(start) = parse_u64_digits(start_part) else {
        return ByteRange::Unsatisfiable;
    };
    if start >= len {
        return ByteRange::Unsatisfiable;
    }
    let end = if end_part.is_empty() {
        len - 1
    } else {
        let Some(end) = parse_u64_digits(end_part) else {
            return ByteRange::Unsatisfiable;
        };
        if end < start {
            return ByteRange::Unsatisfiable;
        }
        end.min(len - 1)
    };
    ByteRange::Partial { start, end }
}

/// 严格十进制无符号整数（拒绝空串、正负号、非数字；溢出 → `None`）。
fn parse_u64_digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok()
}

/// `GET/HEAD /api/v1/media?path=` 查询参数（`path` 必填）。
#[derive(Debug, Deserialize)]
pub struct MediaQuery {
    #[serde(default)]
    pub path: Option<String>,
}

/// `GET/HEAD /api/v1/media?path=` handler（HEAD 由 axum 的 `get` 路由自动复用本 handler）。
pub async fn media(
    State(state): State<Arc<AppState>>,
    method: Method,
    headers: HeaderMap,
    query: Result<Query<MediaQuery>, QueryRejection>,
) -> Response {
    match serve_media(&state, &method, &headers, query).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn serve_media(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    query: Result<Query<MediaQuery>, QueryRejection>,
) -> Result<Response, WebError> {
    // 查询串无法解析（如重复 path、无效转义）→ 400 bad_request。
    let Query(query) = query.map_err(|_| WebError::from_code(ErrorCode::BadRequest))?;
    let Some(raw_path) = query.path else {
        return Err(WebError::new(ErrorCode::InvalidPath, "缺少 path 参数"));
    };
    if raw_path.is_empty() {
        return Err(WebError::from_code(ErrorCode::InvalidPath));
    }
    // 仅媒体根内存在的普通文件；根外/符号链接逃逸/缺失/目录统一固定 404（不泄露）。
    let canonical = state
        .media
        .resolve_media_file(std::path::Path::new(&raw_path))
        .map_err(map_media_path_error)?;
    let mut file = match tokio::fs::File::open(&canonical).await {
        Ok(file) => file,
        Err(error) => return Err(map_open_error(&canonical, &error)),
    };
    // 以已打开文件的元数据取长度：避免与 resolve 之间文件被替换导致长度/内容不一致。
    let len = match file.metadata().await {
        Ok(metadata) if metadata.is_file() => metadata.len(),
        Ok(_) => return Err(not_found()),
        Err(error) => {
            eprintln!(
                "{LOG_PREFIX} [错误] 无法读取媒体元数据 {}：{error}",
                canonical.display()
            );
            return Err(WebError::from_code(ErrorCode::Internal));
        }
    };
    let content_type = content_type_for_path(&canonical);
    let range = range_from_headers(headers, len);
    let (status, start, count) = match range {
        ByteRange::Full => (StatusCode::OK, 0_u64, len),
        ByteRange::Partial { start, end } => (
            StatusCode::PARTIAL_CONTENT,
            start,
            end.saturating_sub(start).saturating_add(1),
        ),
        ByteRange::Unsatisfiable => return Ok(range_not_satisfiable(len)),
    };
    let content_range = (status == StatusCode::PARTIAL_CONTENT)
        .then(|| format!("bytes {start}-{}/{len}", start + count - 1));

    // HEAD：返回与 GET 相同的状态/头，不读取/不发送 body（axum 路由亦会剥离 body）。
    // HEAD 不读取/不发送内容；空文件/空范围直接返回空体。
    let body = if *method == Method::HEAD || count == 0 {
        Body::empty()
    } else {
        if let Err(error) = file.seek(SeekFrom::Start(start)).await {
            eprintln!(
                "{LOG_PREFIX} [错误] 无法定位媒体文件 {}：{error}",
                canonical.display()
            );
            return Err(WebError::from_code(ErrorCode::Internal));
        }
        // seek + take：最多读取 count 字节（范围长度，不超过文件剩余）。
        Body::from_stream(FileRangeStream::new(file.take(count)))
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    let response_headers = response.headers_mut();
    response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(value) = HeaderValue::from_str(&count.to_string()) {
        response_headers.insert(header::CONTENT_LENGTH, value);
    }
    if let Some(content_range) = content_range
        && let Ok(value) = HeaderValue::from_str(&content_range)
    {
        response_headers.insert(header::CONTENT_RANGE, value);
    }
    Ok(response)
}

/// 416 响应：`Content-Range: bytes */len` + `Accept-Ranges: bytes`，空响应体（维护者裁定：
/// `ErrorCode` 无 416 码，不套 JSON 错误信封）。
fn range_not_satisfiable(len: u64) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    let headers = response.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(value) = HeaderValue::from_str(&format!("bytes */{len}")) {
        headers.insert(header::CONTENT_RANGE, value);
    }
    response
}

/// 取请求的单 `Range` 头并解析：缺失 → 200 全量；多值/非 ASCII → 416。
fn range_from_headers(headers: &HeaderMap, len: u64) -> ByteRange {
    let mut values = headers.get_all(header::RANGE).iter();
    match (values.next(), values.next()) {
        (None, _) => ByteRange::Full,
        (Some(value), None) => match value.to_str() {
            Ok(text) => parse_range_header(Some(text), len),
            Err(_) => ByteRange::Unsatisfiable,
        },
        _ => ByteRange::Unsatisfiable,
    }
}

/// 媒体路径错误映射：非法 → 400 `invalid_path`；根外/缺失/非普通文件 → 固定 404
/// `not_found`「文件不存在」（不泄露根外存在性）。
fn map_media_path_error(error: PathError) -> WebError {
    match error {
        PathError::Invalid(_) => WebError::from_code(ErrorCode::InvalidPath),
        PathError::OutsideRoot(_)
        | PathError::NotFound(_)
        | PathError::NotADirectory(_)
        | PathError::NotAFile(_) => not_found(),
    }
}

fn not_found() -> WebError {
    WebError::new(ErrorCode::NotFound, "文件不存在")
}

/// 打开文件失败：NotFound → 固定 404；其它 IO 错误仅服务端记录，客户端 500 `internal`。
fn map_open_error(path: &std::path::Path, error: &std::io::Error) -> WebError {
    if error.kind() == std::io::ErrorKind::NotFound {
        return not_found();
    }
    eprintln!(
        "{LOG_PREFIX} [错误] 无法打开媒体文件 {}：{error}",
        path.display()
    );
    WebError::from_code(ErrorCode::Internal)
}

/// 流式文件体：持有 `Take<File>`（读取上限 = 范围长度），按 64 KiB 分块产出 `Bytes`，
/// 不整文件读入内存。
struct FileRangeStream {
    reader: tokio::io::Take<tokio::fs::File>,
    buffer: [u8; READ_CHUNK_SIZE],
}

impl FileRangeStream {
    fn new(reader: tokio::io::Take<tokio::fs::File>) -> Self {
        Self {
            reader,
            buffer: [0; READ_CHUNK_SIZE],
        }
    }
}

impl Stream for FileRangeStream {
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut read_buf = ReadBuf::new(&mut this.buffer);
        match Pin::new(&mut this.reader).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => Poll::Ready(Some(Err(error))),
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled();
                if filled.is_empty() {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(Bytes::copy_from_slice(filled))))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_service::media::MEDIA_EXTENSIONS;
    use std::path::Path;

    #[test]
    fn content_type_table_covers_all_media_extensions_once() {
        let extensions: Vec<&str> = MEDIA_CONTENT_TYPES
            .iter()
            .map(|(extension, _)| *extension)
            .collect();
        assert_eq!(
            extensions, MEDIA_EXTENSIONS,
            "Content-Type 表必须与 MEDIA_EXTENSIONS 逐项且同序对应"
        );
        let mut unique = extensions.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), extensions.len(), "扩展名不得重复");
        assert!(
            extensions
                .iter()
                .all(|extension| *extension == extension.to_ascii_lowercase()),
            "扩展名必须为小写"
        );
        for (extension, content_type) in MEDIA_CONTENT_TYPES {
            assert!(
                !content_type.is_empty() && content_type.contains('/'),
                "{extension} 的 Content-Type 无效：{content_type}"
            );
            assert!(
                !content_type.contains(char::is_whitespace),
                "{extension} 的 Content-Type 含空白：{content_type}"
            );
        }
    }

    #[test]
    fn content_type_for_common_media_and_fallback() {
        for (path, expected) in [
            ("/media/clip.mp4", "video/mp4"),
            ("/media/CLIP.MP4", "video/mp4"),
            ("/media/clip.mkv", "video/x-matroska"),
            ("/media/clip.webm", "video/webm"),
            ("/media/clip.mov", "video/quicktime"),
            ("/media/clip.avi", "video/x-msvideo"),
            ("/media/clip.mp3", "audio/mpeg"),
            ("/media/clip.flac", "audio/flac"),
            ("/media/clip.wav", "audio/wav"),
            ("/media/clip.m4a", "audio/mp4"),
            ("/media/clip.opus", "audio/ogg"),
            ("/media/clip.ogg", "audio/ogg"),
            ("/media/Sub.SRT", "application/x-subrip"),
            ("/media/sub.vtt", "text/vtt"),
            ("/media/poster.png", "image/png"),
            ("/media/poster.JPEG", "image/jpeg"),
            ("/media/poster.webp", "image/webp"),
            ("/media/poster.svg", "image/svg+xml"),
            ("/media/readme.txt", "application/octet-stream"),
            ("/media/noext", "application/octet-stream"),
            ("/media/dir.mp4/file", "application/octet-stream"),
            ("/media/trailing.", "application/octet-stream"),
        ] {
            assert_eq!(content_type_for_path(Path::new(path)), expected, "{path}");
        }
    }

    #[test]
    fn parse_range_header_full_when_absent() {
        assert_eq!(parse_range_header(None, 16), ByteRange::Full);
        assert_eq!(parse_range_header(None, 0), ByteRange::Full);
    }

    #[test]
    fn parse_range_header_start_end_clamps_end() {
        assert_eq!(
            parse_range_header(Some("bytes=2-5"), 16),
            ByteRange::Partial { start: 2, end: 5 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=0-0"), 16),
            ByteRange::Partial { start: 0, end: 0 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=15-15"), 16),
            ByteRange::Partial { start: 15, end: 15 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=10-999"), 16),
            ByteRange::Partial { start: 10, end: 15 }
        );
        assert_eq!(
            parse_range_header(Some("  BYTES=2-5  "), 16),
            ByteRange::Partial { start: 2, end: 5 }
        );
    }

    #[test]
    fn parse_range_header_open_ended_and_suffix() {
        assert_eq!(
            parse_range_header(Some("bytes=8-"), 16),
            ByteRange::Partial { start: 8, end: 15 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=0-"), 16),
            ByteRange::Partial { start: 0, end: 15 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-4"), 16),
            ByteRange::Partial { start: 12, end: 15 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-16"), 16),
            ByteRange::Partial { start: 0, end: 15 }
        );
        assert_eq!(
            parse_range_header(Some("bytes=-100"), 16),
            ByteRange::Partial { start: 0, end: 15 }
        );
    }

    #[test]
    fn parse_range_header_unsatisfiable_cases() {
        for raw in [
            "bytes=16-20",
            "bytes=100-200",
            "bytes=16-",
            "bytes=10-5",
            "bytes=5-3",
            "bytes=-0",
            "bytes=abc",
            "bytes=",
            "bytes=-",
            "bytes=0-1,2-3",
            "items=0-1",
            "bytes=+1-2",
            "bytes=1-2-3",
            "bytes 0-1",
            "bytes=18446744073709551616-",
            "bytes=0-18446744073709551616",
        ] {
            assert_eq!(
                parse_range_header(Some(raw), 16),
                ByteRange::Unsatisfiable,
                "{raw}"
            );
        }
        // 空文件：任意范围都不可满足（即使语法合法）。
        for raw in ["bytes=0-0", "bytes=0-", "bytes=-1", "bytes=-100"] {
            assert_eq!(
                parse_range_header(Some(raw), 0),
                ByteRange::Unsatisfiable,
                "空文件 {raw}"
            );
        }
    }

    #[test]
    fn content_type_of_known_extension_is_static_str() {
        // 固定表返回 `'static str`（可直接 `HeaderValue::from_static`），未知回退可复用。
        let unknown: &'static str = content_type_for_path(Path::new("x.unknown"));
        assert_eq!(unknown, DEFAULT_CONTENT_TYPE);
    }
}
