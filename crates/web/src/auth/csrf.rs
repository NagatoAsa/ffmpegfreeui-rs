//! CSRF 令牌、常量时间比较与 Origin 校验。
//!
//! - CSRF 令牌 256-bit 随机（base64url，无填充）；与会话绑定，`X-CSRF-Token` 头恒时比较；
//! - Origin 规则：
//!   - 缺失 → 允许（由 CSRF 令牌把关；非浏览器客户端/curl 场景）；
//!   - 存在 → 必须是 `http(s)://host[:port]`；完整 origin 在 `allowed_origins` 配置列表
//!     （精确匹配）→ 允许；否则其 host 必须与 `Host` 请求头一致，端口按 scheme 默认值
//!     （http=80、https=443）与 `Host` 显式端口（若给出）比对；
//!   - **不读取 `X-Forwarded-Host`/`X-Forwarded-Proto` 等转发头**，反代必须保留 `Host`；
//!   - `null`、`file:`、带路径/用户信息/空白的 Origin 一律拒绝。

use base64::Engine as _;
use rand::RngCore as _;
use sha2::{Digest as _, Sha256};

/// CSRF 请求头名（HTTP 头大小写不敏感）。
pub const CSRF_HEADER_NAME: &str = "x-csrf-token";

/// 生成 256-bit 随机令牌（base64url，无填充；43 字符）。
#[must_use]
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 常量时间字符串比较：两侧先做 SHA-256，再对 32 字节摘要逐字节 XOR 累积。
///
/// 不因内容或长度不同提前返回（长度仅影响哈希计算时间；会话/CSRF 令牌长度固定公开），
/// 避免按字节比较的时序侧信道。
#[must_use]
pub fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = Sha256::digest(left.as_bytes());
    let right = Sha256::digest(right.as_bytes());
    let mut difference = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right.iter()) {
        difference |= left_byte ^ right_byte;
    }
    difference == 0
}

/// Origin 是否允许（规则见模块文档）。
///
/// - `origin == None` → `true`（由 CSRF 令牌把关）；
/// - `origin == Some(_)` → 完整 origin 精确命中 `allowed_origins`，或 host:port 与
///   `host`（`Host` 头）一致；否则 `false`。
/// - `X-Forwarded-*` 不在此函数可见范围，调用方不得传入。
#[must_use]
pub fn origin_allowed(
    origin: Option<&str>,
    host: Option<&str>,
    allowed_origins: &[String],
) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let Some(parts) = parse_origin(origin) else {
        return false;
    };
    if allowed_origins.iter().any(|allowed| allowed == origin) {
        return true;
    }
    let Some(host) = host else {
        return false;
    };
    let Some((host_name, host_port)) = parse_authority(host) else {
        return false;
    };
    if !host_name.eq_ignore_ascii_case(parts.host) {
        return false;
    }
    let origin_port = parts.port.unwrap_or_else(|| default_port(parts.scheme));
    match host_port {
        Some(port) => port == origin_port,
        None => origin_port == default_port(parts.scheme),
    }
}

struct OriginParts<'a> {
    scheme: &'a str,
    host: &'a str,
    port: Option<u16>,
}

fn default_port(scheme: &str) -> u16 {
    if scheme == "https" { 443 } else { 80 }
}

fn parse_origin(origin: &str) -> Option<OriginParts<'_>> {
    let (scheme, authority) = if let Some(rest) = origin.strip_prefix("https://") {
        ("https", rest)
    } else {
        ("http", origin.strip_prefix("http://")?)
    };
    if authority.is_empty()
        || authority
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return None;
    }
    let (host, port) = parse_authority(authority)?;
    Some(OriginParts { scheme, host, port })
}

/// 解析 `host[:port]` / `[ipv6][:port]`（Origin 的 authority 或 `Host` 头）。
fn parse_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.is_empty()
        || authority.chars().any(|character| {
            character.is_whitespace()
                || character.is_control()
                || matches!(character, '/' | '?' | '#' | '@' | '\\')
        })
    {
        return None;
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let (host, suffix) = after_bracket.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        // 保留方括号形式用于与 Origin/Host 的 host 部分比较（两侧形式一致）。
        let bracketed_len = host.len() + 2;
        let bracketed = &authority[..bracketed_len];
        if suffix.is_empty() {
            return Some((bracketed, None));
        }
        let port_text = suffix.strip_prefix(':')?;
        let port = parse_port(port_text)?;
        Some((bracketed, Some(port)))
    } else if let Some((host, port_text)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        let port = parse_port(port_text)?;
        Some((host, Some(port)))
    } else {
        Some((authority, None))
    }
}

fn parse_port(text: &str) -> Option<u16> {
    let port = text.parse::<u16>().ok()?;
    if port == 0 { None } else { Some(port) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(origin: Option<&str>, host: Option<&str>, list: &[&str]) -> bool {
        let allowed: Vec<String> = list.iter().map(|value| (*value).to_owned()).collect();
        origin_allowed(origin, host, &allowed)
    }

    #[test]
    fn origin_missing_is_allowed() {
        assert!(allowed(None, None, &[]));
        assert!(allowed(None, Some("example.test"), &[]));
    }

    #[test]
    fn origin_host_and_port_must_match_host_header() {
        // 同主机 + 默认端口（Host 省略端口或显式写出默认端口）。
        assert!(allowed(
            Some("http://example.test"),
            Some("example.test"),
            &[]
        ));
        assert!(allowed(
            Some("https://example.test"),
            Some("example.test"),
            &[]
        ));
        assert!(allowed(
            Some("https://example.test"),
            Some("example.test:443"),
            &[]
        ));
        assert!(allowed(
            Some("http://example.test"),
            Some("example.test:80"),
            &[]
        ));
        assert!(allowed(
            Some("http://example.test:8080"),
            Some("example.test:8080"),
            &[]
        ));
        assert!(allowed(
            Some("https://EXAMPLE.test"),
            Some("example.TEST"),
            &[]
        ));
        // 端口不一致 / 非默认端口但 Host 未带端口 / scheme 默认端口与 Host 端口不一致。
        assert!(!allowed(
            Some("http://example.test:8080"),
            Some("example.test"),
            &[]
        ));
        assert!(!allowed(
            Some("http://example.test"),
            Some("example.test:8080"),
            &[]
        ));
        assert!(!allowed(
            Some("https://example.test"),
            Some("example.test:80"),
            &[]
        ));
        assert!(!allowed(
            Some("http://example.test"),
            Some("example.test:443"),
            &[]
        ));
        assert!(!allowed(
            Some("http://example.test:8080"),
            Some("example.test:9090"),
            &[]
        ));
        // 不同主机 / 缺少 Host。
        assert!(!allowed(
            Some("http://evil.test"),
            Some("example.test"),
            &[]
        ));
        assert!(!allowed(Some("http://example.test"), None, &[]));
        assert!(!allowed(
            Some("http://example.test"),
            Some("evil.test"),
            &[]
        ));
    }

    #[test]
    fn origin_supports_bracketed_ipv6_hosts() {
        assert!(allowed(Some("http://[::1]:8080"), Some("[::1]:8080"), &[]));
        assert!(allowed(Some("http://[::1]"), Some("[::1]"), &[]));
        assert!(!allowed(Some("http://[::1]:8080"), Some("[::1]:9090"), &[]));
        assert!(!allowed(Some("http://[::1]"), Some("::1"), &[]));
    }

    #[test]
    fn allowed_origins_require_exact_full_origin_match() {
        let list = ["https://ff.example", "http://localhost:5173"];
        assert!(allowed(
            Some("https://ff.example"),
            Some("127.0.0.1:8080"),
            &list
        ));
        assert!(allowed(
            Some("http://localhost:5173"),
            Some("127.0.0.1:8080"),
            &list
        ));
        // 完整 origin 命中配置列表时不要求 Host（例如某些代理省略/改写 Host 的场景）。
        assert!(allowed(Some("https://ff.example"), None, &list));
        // 仅完整 origin 精确匹配；scheme/子域/端口/尾斜杠均不放宽（且 Host 不匹配）。
        for origin in [
            "http://ff.example",
            "https://ff.example.evil.test",
            "https://ff.example:443",
            "https://ff.example/",
            "https://ff.example:8443",
        ] {
            assert!(
                !allowed(Some(origin), Some("127.0.0.1:8080"), &list),
                "不得接受非精确匹配的 origin：{origin}"
            );
        }
        // 即使列表为空，同源（host:port 与 Host 一致）仍允许。
        assert!(allowed(Some("https://ff.example"), Some("ff.example"), &[]));
    }

    #[test]
    fn malformed_and_non_http_origins_are_rejected() {
        for origin in [
            "null",
            "",
            "file:///etc/passwd",
            "ftp://example.test",
            "https://",
            "https://ff.example/path",
            "https://ff.example?x=1",
            "https://ff.example#frag",
            "https://user@ff.example",
            "https://ff example",
            "https://ff.example:0",
            "https://ff.example:notaport",
            "http://[::1",
            "//ff.example",
        ] {
            assert!(
                !allowed(Some(origin), Some("ff.example"), &[]),
                "畸形/非 http(s) origin 必须拒绝：{origin}"
            );
        }
    }

    #[test]
    fn constant_time_eq_matches_only_identical_tokens() {
        assert!(constant_time_eq("", ""));
        assert!(constant_time_eq("same-token", "same-token"));
        assert!(!constant_time_eq("same-token", "same-tokeN"));
        assert!(!constant_time_eq("short", "longer"));
        assert!(!constant_time_eq("token", ""));
    }

    #[test]
    fn tokens_are_256_bit_urlsafe_and_unique() {
        let first = generate_token();
        let second = generate_token();
        assert_ne!(first, second, "随机令牌不得重复");
        assert_eq!(first.len(), 43, "32 字节 base64url 无填充应为 43 字符");
        assert!(
            first.chars().all(
                |character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            )
        );
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&first)
            .expect("base64url 解码");
        assert_eq!(decoded.len(), 32, "令牌必须为 256-bit");
    }
}
