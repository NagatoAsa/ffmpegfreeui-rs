//! 会话、Cookie 与会话信息。
//!
//! - Cookie 名固定 `ffmpegfreeui_session`；`HttpOnly; SameSite=Strict; Path=/;
//!   Max-Age=604800`，`Secure` 仅在 `FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1` 时追加；
//! - 会话仅内存（`AuthService` 持有 `HashMap<sid, Session>`）；sid 与 CSRF 均为 256-bit
//!   随机 base64url；
//! - 会话有效期 7 天（`SESSION_TTL_SECS`）；`SessionInfo` 不包含日志订阅（由 web
//!   `EventHub` 维护）；
//! - `AuthenticatedSession` 由 `require_session` 写入请求扩展，供 CSRF 与路由读取。

use std::net::IpAddr;

/// 会话 Cookie 名。
pub const SESSION_COOKIE_NAME: &str = "ffmpegfreeui_session";
/// 会话有效期（7 天，与 Cookie `Max-Age` 一致）。
pub const SESSION_TTL_SECS: u64 = 604_800;

/// 会话信息（CSRF 令牌与到期时间）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// 会话绑定 CSRF 令牌（256-bit 随机 base64url）。
    pub csrf_token: String,
    /// 到期时间（Unix 秒；`now >= expires_at_unix` 即失效）。
    pub expires_at_unix: u64,
}

/// 登录成功结果（`sid` 写入会话 Cookie）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginSuccess {
    /// 256-bit 随机会话 ID（base64url，无填充）。
    pub sid: String,
    /// 会话绑定 CSRF 令牌。
    pub csrf_token: String,
    /// 到期时间（Unix 秒）。
    pub expires_at_unix: u64,
}

/// 登录失败原因（路由映射 401/429）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoginError {
    /// 密码错误（或未配置密码时调用密码登录）。
    #[error("密码错误")]
    InvalidCredentials,
    /// 触发限速（10 次失败/5 分钟/对端 IP）；携带 `Retry-After` 秒数。
    #[error("请求过于频繁，请稍后重试")]
    RateLimited {
        /// 建议重试等待秒数（>= 1）。
        retry_after_secs: u64,
    },
    /// 当前为密码认证模式，不能发行匿名会话。
    #[error("当前认证模式不允许匿名会话")]
    AnonymousNotAllowed,
}

/// 请求扩展中的已认证会话（`require_session` 注入）。
#[derive(Debug, Clone)]
pub struct AuthenticatedSession {
    /// 会话 ID（来自 Cookie）。
    pub sid: String,
    /// 当前会话信息（CSRF/到期）。
    pub info: SessionInfo,
}

/// 内存会话条目（含登录对端 IP 供登出审计；不持久化）。
#[derive(Debug, Clone)]
pub(crate) struct Session {
    pub csrf_token: String,
    pub expires_at_unix: u64,
    pub peer: IpAddr,
}

/// 从 `Cookie` 请求头解析指定名称的 Cookie 值（精确名称、首个非空值）。
///
/// 仅按 `;` 分隔与首个 `=` 拆分；不负责 URL 解码（会话 ID 为 base64url，无需解码）。
pub fn parse_cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    for part in header.split(';') {
        let part = part.trim();
        let Some((cookie_name, cookie_value)) = part.split_once('=') else {
            continue;
        };
        if cookie_name.trim() == name {
            let value = cookie_value.trim();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// 构造登录成功的 `Set-Cookie` 值（`HttpOnly; SameSite=Strict; Path=/; Max-Age=604800`）。
#[must_use]
pub fn set_session_cookie(sid: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE_NAME}={sid}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_TTL_SECS}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// 构造清除会话的 `Set-Cookie` 值（`Max-Age=0`；路由在 `cookie_secure` 时追加 `Secure`）。
#[must_use]
pub fn clear_session_cookie() -> String {
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cookie_finds_exact_non_empty_name() {
        assert_eq!(
            parse_cookie("a=1; ffmpegfreeui_session=sid123; b=2", SESSION_COOKIE_NAME),
            Some("sid123")
        );
        assert_eq!(
            parse_cookie("  ffmpegfreeui_session = sid123  ", SESSION_COOKIE_NAME),
            Some("sid123")
        );
        // 名称必须精确匹配（不得把前缀当会话 Cookie）。
        assert_eq!(
            parse_cookie(
                "ffmpegfreeui_session_extra=evil; other=1",
                SESSION_COOKIE_NAME
            ),
            None
        );
        // 空值忽略并继续寻找后续同名非空值。
        assert_eq!(
            parse_cookie(
                "ffmpegfreeui_session=; ffmpegfreeui_session=real",
                SESSION_COOKIE_NAME
            ),
            Some("real")
        );
        assert_eq!(parse_cookie("other=1", SESSION_COOKIE_NAME), None);
        assert_eq!(parse_cookie("", SESSION_COOKIE_NAME), None);
        assert_eq!(parse_cookie("garbage", SESSION_COOKIE_NAME), None);
    }

    #[test]
    fn session_cookie_attributes_and_optional_secure() {
        let plain = set_session_cookie("abc", false);
        assert_eq!(
            plain,
            "ffmpegfreeui_session=abc; HttpOnly; SameSite=Strict; Path=/; Max-Age=604800"
        );
        assert!(!plain.contains("Secure"));
        let secure = set_session_cookie("abc", true);
        assert_eq!(
            secure,
            "ffmpegfreeui_session=abc; HttpOnly; SameSite=Strict; Path=/; Max-Age=604800; Secure"
        );
        let clear = clear_session_cookie();
        assert_eq!(
            clear,
            "ffmpegfreeui_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"
        );
        assert_eq!(SESSION_TTL_SECS, 604_800);
    }
}
