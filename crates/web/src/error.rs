//! Web 层错误与 JSON 请求体提取（统一错误信封）。
//!
//! - [`WebError`] 包装 service 的 [`ApiError`]，`IntoResponse` 输出
//!   `{"error":{"code","message","details"?}}`（`Content-Type: application/json`、
//!   `Cache-Control: no-store`）；安全头由 `router.rs` 全局层统一添加；
//! - [`WebError::rate_limited_response`]：429 `rate_limited` + `Retry-After`（秒），供登录
//!   限速使用；
//! - [`JsonBody`] 是全部 JSON 写路由的提取器：基于 axum 默认 2 MiB 请求体限制，
//!   把拒绝映射为统一错误码：JSON 语法错误 → 400 `invalid_json`；数据形状错误 →
//!   422 `invalid_request`；缺少/不支持的 `Content-Type` → 415 `unsupported_media_type`；
//!   超限 → 413 `json_too_large`（`LengthLimitError`）；其它读取失败 → 400 `bad_request`；
//! - 预设导入路由另加 1 MiB 请求体上限（`DefaultBodyLimit::max(PRESET_IMPORT_BODY_LIMIT)`）；
//!   [`JsonBody`] 的拒绝映射同样适用。
//! - 条件请求与设置写错误映射：
//!   - [`parse_if_match`]：`If-Match` 缺失 → 428 `precondition_required`；格式非法 →
//!     400 `bad_request`；接受带/不带双引号、大小写不敏感的 64 位 SHA-256 十六进制，
//!     归一化为小写（产出 ETag 恒为带引号小写，[`etag_header_value`]/[`attach_etag`]）；
//!   - [`settings_write_error`]：`SettingsWriteError` → 409 `settings_revision_conflict`
//!     （`details.current_revision`）/ 422 `settings_field_not_writable`（`details.field`）/
//!     422 `invalid_settings_value`（`details.field` + `details.reason`）/ 500 `internal`；
//!   - [`settings_applied_but_runtime_failed`]：设置已写盘但运行时应用失败 → 固定日志 +
//!     500 `internal`（`details.settings_written=true`/`revision`/`operation`/`error`）。

use std::fmt;

use axum::body::Body;
use axum::extract::rejection::{BytesRejection, FailedToBufferBody, JsonRejection};
use axum::extract::{FromRequest, Request};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ffmpegfreeui_rs_service::api::error::{ApiError, ErrorCode, ErrorResponse};
use ffmpegfreeui_rs_service::settings::SettingsWriteError;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::LOG_PREFIX;

/// 默认 JSON 请求体上限：2 MiB（axum 默认 `DefaultBodyLimit`）。
pub const JSON_BODY_LIMIT: usize = 2 * 1024 * 1024;
/// 预设导入 JSON 请求体上限：1 MiB（路由级 `DefaultBodyLimit`）。
pub const PRESET_IMPORT_BODY_LIMIT: usize = 1024 * 1024;

/// Web 层统一错误：错误码 + 简体中文消息 + 可选详情。
#[derive(Debug, Clone, PartialEq)]
pub struct WebError {
    error: ApiError,
}

impl WebError {
    /// 以错误码与自定义消息构造。
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: ApiError::new(code, message),
        }
    }

    /// 以错误码默认消息构造。
    #[must_use]
    pub fn from_code(code: ErrorCode) -> Self {
        Self {
            error: ApiError::from_code(code),
        }
    }

    /// 附加结构化详情。
    #[must_use]
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.error = self.error.with_details(details);
        self
    }

    /// 稳定错误码。
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        self.error.code
    }

    /// 简体中文消息。
    #[must_use]
    pub fn message(&self) -> &str {
        &self.error.message
    }

    /// HTTP 状态码。
    #[must_use]
    pub fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    /// 限速错误响应：429 `rate_limited` + `Retry-After`（秒，至少 1）。
    ///
    /// 错误体仍为统一信封；`Retry-After` 为十进制秒数（登录限速）。
    #[must_use]
    pub fn rate_limited_response(retry_after_secs: u64) -> Response {
        let mut response = WebError::from_code(ErrorCode::RateLimited).into_response();
        let seconds = retry_after_secs.max(1);
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

impl From<ApiError> for WebError {
    fn from(error: ApiError) -> Self {
        Self { error }
    }
}

impl fmt::Display for WebError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.error)
    }
}

impl std::error::Error for WebError {}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = ErrorResponse::from(self.error);
        let bytes = match serde_json::to_vec(&body) {
            Ok(bytes) => bytes,
            Err(_) => serde_json::to_vec(&ErrorResponse::new(
                ErrorCode::Internal,
                ErrorCode::Internal.default_message(),
            ))
            .unwrap_or_default(),
        };
        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| {
                let mut fallback = Response::new(Body::empty());
                *fallback.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                fallback
            })
    }
}

// ---------------------------------------------------------------------------
// ETag / If-Match
// ---------------------------------------------------------------------------

/// ETag 头值：强 ETag `"<revision>"`（引号包裹；hex 小写固定由 revision 提供方保证）。
///
/// 非法头值返回 `None`（调用方跳过附加，不 panic）。
#[must_use]
pub fn etag_header_value(revision: &str) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!("\"{revision}\"")).ok()
}

/// 为成功响应附加 `ETag: "<revision>"`（`revision` 为不带引号的小写十六进制 SHA-256）。
pub fn attach_etag(mut response: Response, revision: &str) -> Response {
    if let Some(value) = etag_header_value(revision) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response
}

/// `If-Match` 读取/解析失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfMatchError {
    /// 请求未携带 `If-Match`（映射 428 `precondition_required`）。
    Missing,
    /// `If-Match` 格式非法（映射 400 `bad_request`）。
    Malformed,
}

impl IfMatchError {
    /// 映射为统一错误（缺省 428 `precondition_required`；格式错误 400 `bad_request`）。
    #[must_use]
    pub fn into_web_error(self) -> WebError {
        match self {
            Self::Missing => WebError::from_code(ErrorCode::PreconditionRequired),
            Self::Malformed => WebError::new(
                ErrorCode::BadRequest,
                "If-Match 预条件格式无效（需要带引号或不带引号的 SHA-256 十六进制）",
            ),
        }
    }
}

/// 解析 `If-Match` 为 revision（不带引号的小写十六进制 SHA-256）。
///
/// 规则（固定）：
/// - 缺省 → [`IfMatchError::Missing`]；
/// - 仅接受单个头部值：重复/多值、非 UTF-8、空值、弱 ETag（`W/`）、`*`、单引号、
///   不配对引号、带逗号列表 → [`IfMatchError::Malformed`]；
/// - 带引号（`"<hex>"`）或不带引号（`<hex>`）均可；必须恰好 64 位十六进制（`0-9a-fA-F`）；
/// - 十六进制大小写不敏感：解析后归一化为小写，与 revision（恒小写）比较；
///   ETag 输出始终为带引号小写（[`etag_header_value`]）。
pub fn parse_if_match(headers: &HeaderMap) -> Result<String, IfMatchError> {
    let mut values = headers.get_all(header::IF_MATCH).iter();
    let value = values.next().ok_or(IfMatchError::Missing)?;
    if values.next().is_some() {
        return Err(IfMatchError::Malformed);
    }
    let text = value.to_str().map_err(|_| IfMatchError::Malformed)?.trim();
    let unquoted = match text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        Some(inner) => inner,
        None if text.contains('"') => return Err(IfMatchError::Malformed),
        None => text,
    };
    if unquoted.len() != 64 || !unquoted.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(IfMatchError::Malformed);
    }
    Ok(unquoted.to_ascii_lowercase())
}

/// 比较 `If-Match` revision 与当前 revision（64 位十六进制大小写不敏感）。
///
/// 存储/产出的 revision 与 ETag 恒为小写；此函数允许调用方对输入的十六进制大小写
/// 不敏感比较（[`parse_if_match`] 已归一化为小写）。
#[must_use]
pub fn etag_matches(expected: &str, revision: &str) -> bool {
    expected.eq_ignore_ascii_case(revision)
}

// ---------------------------------------------------------------------------
// 设置写错误映射
// ---------------------------------------------------------------------------

/// 把 [`SettingsWriteError`] 映射为统一 HTTP 错误。
///
/// - `Conflict` → 409 `settings_revision_conflict`，details `{current_revision}`；
/// - `FieldNotWritable` → 422 `settings_field_not_writable`，details `{field}`；
/// - `InvalidValue` → 422 `invalid_settings_value`，details `{field, reason}`；
/// - `Io` → 固定错误日志 + 500 `internal`（不向客户端暴露路径/IO 细节）。
#[must_use]
pub fn settings_write_error(error: SettingsWriteError) -> WebError {
    match error {
        SettingsWriteError::Conflict { current, .. } => WebError::new(
            ErrorCode::SettingsRevisionConflict,
            ErrorCode::SettingsRevisionConflict.default_message(),
        )
        .with_details(json!({ "current_revision": current })),
        SettingsWriteError::FieldNotWritable { field } => WebError::new(
            ErrorCode::SettingsFieldNotWritable,
            format!("该设置项不允许通过 Web 修改：{field}"),
        )
        .with_details(json!({ "field": field })),
        SettingsWriteError::InvalidValue { field, reason } => WebError::new(
            ErrorCode::InvalidSettingsValue,
            format!("设置值无效（{field}）：{reason}"),
        )
        .with_details(json!({ "field": field, "reason": reason })),
        SettingsWriteError::Io(message) => {
            eprintln!("{LOG_PREFIX} [错误] 设置写入失败：{message}");
            WebError::from_code(ErrorCode::Internal)
        }
    }
}

/// 设置已写盘但运行时应用失败时的统一 500 错误（固定日志 + details 说明）。
///
/// 顺序固定：原子写成功 → 新 revision → `reload_settings`/`set_self_recovery`；运行时不可用
/// （已停止/未启动）时设置已写、revision 已更新，返回 500 `internal`：
/// - 固定日志：`[ffmpegfreeui-rs-web] [错误] 设置已写入 Settings.json（revision=...），但运行时应用失败（operation）：error`；
/// - `details`：`{settings_written: true, revision, operation, error}`。
///
/// `operation` 为 `"reload_settings"` 或 `"set_self_recovery"`。
#[must_use]
pub fn settings_applied_but_runtime_failed(
    operation: &str,
    revision: &str,
    error: &str,
) -> WebError {
    eprintln!(
        "{LOG_PREFIX} [错误] 设置已写入 Settings.json（revision={revision}），但运行时应用失败（{operation}）：{error}"
    );
    WebError::new(
        ErrorCode::Internal,
        "设置已保存，但运行时应用失败，请重启服务后重试",
    )
    .with_details(json!({
        "settings_written": true,
        "revision": revision,
        "operation": operation,
        "error": error,
    }))
}

/// JSON 请求体提取器：`Result` 之外统一映射为 [`WebError`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonBody<T>(pub T);

impl<T, S> FromRequest<S> for JsonBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = WebError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<T>::from_request(request, state).await {
            Ok(axum::Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(json_rejection_to_web_error(rejection)),
        }
    }
}

/// 把 axum 的 JSON 拒绝映射为统一错误码。
fn json_rejection_to_web_error(rejection: JsonRejection) -> WebError {
    match rejection {
        JsonRejection::JsonSyntaxError(_) => WebError::from_code(ErrorCode::InvalidJson),
        JsonRejection::JsonDataError(_) => WebError::from_code(ErrorCode::InvalidRequest),
        JsonRejection::MissingJsonContentType(_) => {
            WebError::from_code(ErrorCode::UnsupportedMediaType)
        }
        JsonRejection::BytesRejection(BytesRejection::FailedToBufferBody(
            FailedToBufferBody::LengthLimitError(_),
        )) => WebError::from_code(ErrorCode::JsonTooLarge),
        // 非穷尽枚举：新增拒绝类型按 400 处理（不 panic）。
        _ => WebError::from_code(ErrorCode::BadRequest),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(value: &str) -> Result<String, IfMatchError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::IF_MATCH,
            HeaderValue::from_str(value).expect("构造 If-Match 头失败"),
        );
        parse_if_match(&headers)
    }

    #[test]
    fn if_match_accepts_quoted_unquoted_and_uppercase_hex() {
        let revision = "0123456789abcdef".repeat(4);
        assert_eq!(parsed(&format!("\"{revision}\"")), Ok(revision.clone()));
        assert_eq!(parsed(&revision), Ok(revision.clone()));
        let upper = revision.to_ascii_uppercase();
        assert_eq!(parsed(&format!("\"{upper}\"")), Ok(revision.clone()));
        assert_eq!(parsed(&upper), Ok(revision.clone()));
        assert!(etag_matches(&upper, &revision));
        assert!(!etag_matches(&"0".repeat(64), &revision));
    }

    #[test]
    fn if_match_missing_and_malformed() {
        let missing = HeaderMap::new();
        assert_eq!(parse_if_match(&missing), Err(IfMatchError::Missing));
        assert_eq!(
            IfMatchError::Missing.into_web_error().status(),
            StatusCode::PRECONDITION_REQUIRED
        );
        assert_eq!(
            IfMatchError::Malformed.into_web_error().status(),
            StatusCode::BAD_REQUEST
        );

        let revision = "a".repeat(64);
        let malformed = vec![
            String::new(),
            "abc".to_owned(),
            "z".repeat(64),
            "a".repeat(63),
            "a".repeat(65),
            format!("W/\"{revision}\""),
            "*".to_owned(),
            format!("\"{revision}"),
            format!("{revision}\""),
            format!("'{revision}'"),
            format!("\"{revision}\", \"{revision}\""),
        ];
        for value in malformed {
            assert_eq!(
                parsed(&value),
                Err(IfMatchError::Malformed),
                "值：{value:?}"
            );
        }

        let mut headers = HeaderMap::new();
        headers.append(
            header::IF_MATCH,
            HeaderValue::from_str(&revision).expect("头值"),
        );
        headers.append(
            header::IF_MATCH,
            HeaderValue::from_str(&revision).expect("头值"),
        );
        assert_eq!(parse_if_match(&headers), Err(IfMatchError::Malformed));
    }

    #[test]
    fn etag_format_is_quoted_and_attached() {
        let revision = "b".repeat(64);
        let expected = format!("\"{revision}\"");
        assert_eq!(
            etag_header_value(&revision).and_then(|value| value.to_str().ok().map(str::to_owned)),
            Some(expected.clone())
        );
        let response = attach_etag(Response::new(Body::empty()), &revision);
        assert_eq!(
            response
                .headers()
                .get(header::ETAG)
                .and_then(|value| value.to_str().ok()),
            Some(expected.as_str())
        );
    }
}
