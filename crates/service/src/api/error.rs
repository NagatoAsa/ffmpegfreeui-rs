//! API 错误码、HTTP 状态映射与统一错误信封（接口契约）。
//!
//! 错误体固定为 `{"error":{"code":"...","message":"...","details":{...}?}}`：
//! - `code` 使用稳定 snake_case 字符串（[`ErrorCode`] 的 serde 表示与 [`ErrorCode::as_str`] 一致）；
//! - `message` 为简体中文；`details` 仅在提供时出现；
//! - 越界输出消息由路由层用 `core::queue::output_roots::OUTPUT_OUT_OF_ROOT_MESSAGE`
//!   拼接路径构造（core 常量；本模块只冻结错误码与信封）。
//!
//! 本模块不依赖 HTTP 框架，[`ErrorCode::http_status`] 返回应使用的 HTTP 状态码数字。

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 全部错误码（顺序固定，契约测试固定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// 400：请求无效。
    BadRequest,
    /// 400：请求体不是合法 JSON。
    InvalidJson,
    /// 400：路径无效。
    InvalidPath,
    /// 400：输入/访问路径不在媒体根内。
    PathOutsideRoot,
    /// 400：输出路径不在允许的媒体根内。
    OutputOutOfRoot,
    /// 401：未认证。
    Unauthenticated,
    /// 401：密码错误。
    InvalidCredentials,
    /// 403：CSRF 令牌缺失或错误。
    CsrfFailed,
    /// 403：Origin 不被允许。
    OriginNotAllowed,
    /// 404：资源不存在。
    NotFound,
    /// 404：预设不存在。
    PresetNotFound,
    /// 404：任务不存在。
    TaskNotFound,
    /// 404：工具/基准运行记录不存在。
    RunNotFound,
    /// 405：方法不允许。
    MethodNotAllowed,
    /// 409：与当前状态冲突。
    Conflict,
    /// 409：预设已存在（`save_new` 不覆盖）。
    PresetExists,
    /// 409：设置 revision 不匹配。
    SettingsRevisionConflict,
    /// 413：请求体过大。
    JsonTooLarge,
    /// 415：`Content-Type` 不支持。
    UnsupportedMediaType,
    /// 422：预设无效。
    InvalidPreset,
    /// 422：请求参数无效。
    InvalidRequest,
    /// 422：设置项不可写（不在白名单）。
    SettingsFieldNotWritable,
    /// 422：设置值无效。
    InvalidSettingsValue,
    /// 428：缺少 `If-Match`。
    PreconditionRequired,
    /// 429：触发限速。
    RateLimited,
    /// 500：内部错误。
    Internal,
    /// 503：服务不可用。
    ServiceUnavailable,
}

impl ErrorCode {
    /// 全部错误码（顺序固定；契约测试逐项核对码与 HTTP 状态）。
    pub const ALL: [ErrorCode; 27] = [
        ErrorCode::BadRequest,
        ErrorCode::InvalidJson,
        ErrorCode::InvalidPath,
        ErrorCode::PathOutsideRoot,
        ErrorCode::OutputOutOfRoot,
        ErrorCode::Unauthenticated,
        ErrorCode::InvalidCredentials,
        ErrorCode::CsrfFailed,
        ErrorCode::OriginNotAllowed,
        ErrorCode::NotFound,
        ErrorCode::PresetNotFound,
        ErrorCode::TaskNotFound,
        ErrorCode::RunNotFound,
        ErrorCode::MethodNotAllowed,
        ErrorCode::Conflict,
        ErrorCode::PresetExists,
        ErrorCode::SettingsRevisionConflict,
        ErrorCode::JsonTooLarge,
        ErrorCode::UnsupportedMediaType,
        ErrorCode::InvalidPreset,
        ErrorCode::InvalidRequest,
        ErrorCode::SettingsFieldNotWritable,
        ErrorCode::InvalidSettingsValue,
        ErrorCode::PreconditionRequired,
        ErrorCode::RateLimited,
        ErrorCode::Internal,
        ErrorCode::ServiceUnavailable,
    ];

    /// 稳定错误码字符串（与 serde 的 snake_case 表示一致）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::BadRequest => "bad_request",
            ErrorCode::InvalidJson => "invalid_json",
            ErrorCode::InvalidPath => "invalid_path",
            ErrorCode::PathOutsideRoot => "path_outside_root",
            ErrorCode::OutputOutOfRoot => "output_out_of_root",
            ErrorCode::Unauthenticated => "unauthenticated",
            ErrorCode::InvalidCredentials => "invalid_credentials",
            ErrorCode::CsrfFailed => "csrf_failed",
            ErrorCode::OriginNotAllowed => "origin_not_allowed",
            ErrorCode::NotFound => "not_found",
            ErrorCode::PresetNotFound => "preset_not_found",
            ErrorCode::TaskNotFound => "task_not_found",
            ErrorCode::RunNotFound => "run_not_found",
            ErrorCode::MethodNotAllowed => "method_not_allowed",
            ErrorCode::Conflict => "conflict",
            ErrorCode::PresetExists => "preset_exists",
            ErrorCode::SettingsRevisionConflict => "settings_revision_conflict",
            ErrorCode::JsonTooLarge => "json_too_large",
            ErrorCode::UnsupportedMediaType => "unsupported_media_type",
            ErrorCode::InvalidPreset => "invalid_preset",
            ErrorCode::InvalidRequest => "invalid_request",
            ErrorCode::SettingsFieldNotWritable => "settings_field_not_writable",
            ErrorCode::InvalidSettingsValue => "invalid_settings_value",
            ErrorCode::PreconditionRequired => "precondition_required",
            ErrorCode::RateLimited => "rate_limited",
            ErrorCode::Internal => "internal",
            ErrorCode::ServiceUnavailable => "service_unavailable",
        }
    }

    /// 该错误码对应的 HTTP 状态码。
    #[must_use]
    pub fn http_status(self) -> u16 {
        match self {
            ErrorCode::BadRequest
            | ErrorCode::InvalidJson
            | ErrorCode::InvalidPath
            | ErrorCode::PathOutsideRoot
            | ErrorCode::OutputOutOfRoot => 400,
            ErrorCode::Unauthenticated | ErrorCode::InvalidCredentials => 401,
            ErrorCode::CsrfFailed | ErrorCode::OriginNotAllowed => 403,
            ErrorCode::NotFound
            | ErrorCode::PresetNotFound
            | ErrorCode::TaskNotFound
            | ErrorCode::RunNotFound => 404,
            ErrorCode::MethodNotAllowed => 405,
            ErrorCode::Conflict | ErrorCode::PresetExists | ErrorCode::SettingsRevisionConflict => {
                409
            }
            ErrorCode::JsonTooLarge => 413,
            ErrorCode::UnsupportedMediaType => 415,
            ErrorCode::InvalidPreset
            | ErrorCode::InvalidRequest
            | ErrorCode::SettingsFieldNotWritable
            | ErrorCode::InvalidSettingsValue => 422,
            ErrorCode::PreconditionRequired => 428,
            ErrorCode::RateLimited => 429,
            ErrorCode::Internal => 500,
            ErrorCode::ServiceUnavailable => 503,
        }
    }

    /// 默认简体中文消息（调用方可按场景覆盖；不得为空）。
    #[must_use]
    pub fn default_message(self) -> &'static str {
        match self {
            ErrorCode::BadRequest => "请求无效",
            ErrorCode::InvalidJson => "请求体不是合法的 JSON",
            ErrorCode::InvalidPath => "路径无效",
            ErrorCode::PathOutsideRoot => "路径不在允许的媒体根内",
            ErrorCode::OutputOutOfRoot => "输出路径不在允许的媒体根内",
            ErrorCode::Unauthenticated => "未登录或会话已失效",
            ErrorCode::InvalidCredentials => "密码错误",
            ErrorCode::CsrfFailed => "CSRF 令牌缺失或无效",
            ErrorCode::OriginNotAllowed => "请求来源不被允许",
            ErrorCode::NotFound => "资源不存在",
            ErrorCode::PresetNotFound => "预设不存在",
            ErrorCode::TaskNotFound => "任务不存在",
            ErrorCode::RunNotFound => "运行记录不存在",
            ErrorCode::MethodNotAllowed => "请求方法不被允许",
            ErrorCode::Conflict => "操作与当前状态冲突",
            ErrorCode::PresetExists => "预设已存在",
            ErrorCode::SettingsRevisionConflict => "设置已被修改，请刷新后重试",
            ErrorCode::JsonTooLarge => "请求体过大",
            ErrorCode::UnsupportedMediaType => "不支持的 Content-Type",
            ErrorCode::InvalidPreset => "预设无效",
            ErrorCode::InvalidRequest => "请求参数无效",
            ErrorCode::SettingsFieldNotWritable => "该设置项不允许通过 Web 修改",
            ErrorCode::InvalidSettingsValue => "设置值无效",
            ErrorCode::PreconditionRequired => "缺少 If-Match 预条件",
            ErrorCode::RateLimited => "请求过于频繁，请稍后重试",
            ErrorCode::Internal => "服务器内部错误",
            ErrorCode::ServiceUnavailable => "服务暂不可用",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 服务层统一错误：错误码 + 简体中文消息 + 可选结构化详情。
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    /// 稳定错误码。
    pub code: ErrorCode,
    /// 面向用户/客户端的简体中文消息。
    pub message: String,
    /// 结构化详情（如 `field`、`current_revision`）；无则不序列化。
    pub details: Option<Value>,
}

impl ApiError {
    /// 构造错误（消息非空；调用方按场景给出简体中文）。
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    /// 使用错误码的默认中文消息构造错误。
    #[must_use]
    pub fn from_code(code: ErrorCode) -> Self {
        Self::new(code, code.default_message())
    }

    /// 附加结构化详情。
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// HTTP 状态码。
    #[must_use]
    pub fn http_status(&self) -> u16 {
        self.code.http_status()
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ApiError {}

/// 错误信封内层对象。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// 稳定错误码。
    pub code: ErrorCode,
    /// 简体中文消息。
    pub message: String,
    /// 可选详情（缺省不写 JSON 键）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// 统一错误响应信封 `{"error":{...}}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// 错误对象。
    pub error: ErrorBody,
}

impl ErrorResponse {
    /// 由错误码与消息构造。
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: ErrorBody {
                code,
                message: message.into(),
                details: None,
            },
        }
    }
}

impl From<ApiError> for ErrorResponse {
    fn from(error: ApiError) -> Self {
        Self {
            error: ErrorBody {
                code: error.code,
                message: error.message,
                details: error.details,
            },
        }
    }
}
