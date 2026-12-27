//! 媒体流集成测试（`GET/HEAD /media?path=`，Range/206/416/HEAD/认证/不泄露）。
//!
//! - 全部路由测试使用密码认证模式完整装配，经真实 `require_session`/`require_csrf`
//!   中间件与 `build_router` 完整路由；
//! - 文件、媒体根与数据目录均在测试临时目录内；
//! - 口径（维护者裁定）：
//!   - 无 `Range` → 200 全量 + `Content-Length` + `Accept-Ranges: bytes` + `Content-Type`；
//!   - 单范围 `bytes=start-end` / `bytes=start-` / `bytes=-suffix` → 206 + `Content-Range`；
//!   - 非法/越界范围 → 416 + `Content-Range: bytes */len` + `Accept-Ranges: bytes`（空体）；
//!   - 根外（含符号链接逃逸、根外不存在、根内缺失、目录）→ 固定 404 `not_found` +
//!     「文件不存在」（同一 JSON 体，不泄露根外存在性）；
//!   - `..`/相对/空/缺 path → 400 `invalid_path`；
//!   - GET/HEAD 需会话、无需 CSRF。

mod support;

use std::fs;
use std::net::IpAddr;
use std::path::Path;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_web::auth::SESSION_COOKIE_NAME;
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

fn peer() -> IpAddr {
    "127.0.0.1".parse().expect("对端地址")
}

/// 查询参数值百分号编码（保留 `/`；临时路径不含需编码字符，仍按 URL 语义编码）。
fn encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                encoded.push(char::from(byte));
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    encoded
}

fn media_uri(path: &Path) -> String {
    format!(
        "/api/v1/media?path={}",
        encode_query_value(&path.to_string_lossy())
    )
}

/// 直接构造媒体请求（可选会话与 `Range` 头）。
async fn media_request(
    router: &Router,
    session: Option<&SessionCookie>,
    method: Method,
    uri: &str,
    range: Option<&str>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1");
    if let Some(session) = session {
        builder = builder.header("cookie", session.cookie.clone());
    }
    if let Some(range) = range {
        builder = builder.header("range", range);
    }
    router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

async fn authed_media_get(
    router: &Router,
    session: &SessionCookie,
    path: &Path,
    range: Option<&str>,
) -> Response {
    media_request(router, Some(session), Method::GET, &media_uri(path), range).await
}

/// 断言一个 206/200 媒体响应的状态、范围头、内容类型与 body。
#[allow(clippy::too_many_arguments)]
async fn assert_media_bytes(
    router: &Router,
    session: &SessionCookie,
    path: &Path,
    range: Option<&str>,
    status: StatusCode,
    expected_body: &[u8],
    content_range: Option<&str>,
    content_length: &str,
    content_type: &str,
) {
    let response = authed_media_get(router, session, path, range).await;
    assert_eq!(response.status(), status, "Range: {range:?}");
    assert_eq!(
        header(&response, "content-type"),
        Some(content_type),
        "Range: {range:?}"
    );
    assert_eq!(
        header(&response, "content-length"),
        Some(content_length),
        "Range: {range:?}"
    );
    assert_eq!(
        header(&response, "accept-ranges"),
        Some("bytes"),
        "Range: {range:?}"
    );
    assert_eq!(
        header(&response, "content-range"),
        content_range,
        "Range: {range:?}"
    );
    let body = read_bytes(response).await;
    assert_eq!(body, expected_body, "Range: {range:?}");
}

fn sample_bytes() -> Vec<u8> {
    b"0123456789ABCDEF".to_vec()
}

#[tokio::test]
async fn media_full_get_returns_bytes_and_headers() {
    let fixtures = Fixtures::new("media-full", true);
    let content = sample_bytes();
    let file = fixtures.media.join("clip.mp4");
    fs::write(&file, &content).expect("写测试媒体文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    let response = authed_media_get(&router, &session, &file, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("video/mp4"));
    assert_eq!(header(&response, "content-length"), Some("16"));
    assert_eq!(header(&response, "accept-ranges"), Some("bytes"));
    assert!(
        header(&response, "content-range").is_none(),
        "200 全量响应不得带 Content-Range"
    );
    assert_eq!(header(&response, "cache-control"), Some("no-store"));
    assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
    assert_eq!(header(&response, "x-frame-options"), Some("DENY"));
    assert_eq!(read_bytes(response).await, content);
}

#[tokio::test]
async fn media_range_start_end_returns_206() {
    let fixtures = Fixtures::new("media-range-start-end", true);
    let content = sample_bytes();
    let file = fixtures.media.join("clip.mp4");
    fs::write(&file, &content).expect("写测试媒体文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // bytes=start-end（闭区间）。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=2-5"),
        StatusCode::PARTIAL_CONTENT,
        b"2345",
        Some("bytes 2-5/16"),
        "4",
        "video/mp4",
    )
    .await;
    // 单字节范围。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=0-0"),
        StatusCode::PARTIAL_CONTENT,
        b"0",
        Some("bytes 0-0/16"),
        "1",
        "video/mp4",
    )
    .await;
    // 末尾单字节。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=15-15"),
        StatusCode::PARTIAL_CONTENT,
        b"F",
        Some("bytes 15-15/16"),
        "1",
        "video/mp4",
    )
    .await;
    // end 超过文件长度：夹到文件末尾（最大范围长度=文件剩余）。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=10-999"),
        StatusCode::PARTIAL_CONTENT,
        b"ABCDEF",
        Some("bytes 10-15/16"),
        "6",
        "video/mp4",
    )
    .await;
    // 整个文件作为范围 → 206 全量。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=0-15"),
        StatusCode::PARTIAL_CONTENT,
        &content,
        Some("bytes 0-15/16"),
        "16",
        "video/mp4",
    )
    .await;
}

#[tokio::test]
async fn media_range_open_ended_and_suffix() {
    let fixtures = Fixtures::new("media-range-open-suffix", true);
    let content = sample_bytes();
    let file = fixtures.media.join("clip.mp4");
    fs::write(&file, &content).expect("写测试媒体文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // bytes=start-（到文件末尾）。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=8-"),
        StatusCode::PARTIAL_CONTENT,
        b"89ABCDEF",
        Some("bytes 8-15/16"),
        "8",
        "video/mp4",
    )
    .await;
    // bytes=0-（整个文件仍为 206）。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=0-"),
        StatusCode::PARTIAL_CONTENT,
        &content,
        Some("bytes 0-15/16"),
        "16",
        "video/mp4",
    )
    .await;
    // bytes=-suffix（最后 N 字节）。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=-4"),
        StatusCode::PARTIAL_CONTENT,
        b"CDEF",
        Some("bytes 12-15/16"),
        "4",
        "video/mp4",
    )
    .await;
    // suffix 等于文件长度 → 全文件。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=-16"),
        StatusCode::PARTIAL_CONTENT,
        &content,
        Some("bytes 0-15/16"),
        "16",
        "video/mp4",
    )
    .await;
    // suffix 大于文件长度 → 全文件。
    assert_media_bytes(
        &router,
        &session,
        &file,
        Some("bytes=-100"),
        StatusCode::PARTIAL_CONTENT,
        &content,
        Some("bytes 0-15/16"),
        "16",
        "video/mp4",
    )
    .await;
}

#[tokio::test]
async fn media_large_range_streams_across_multiple_read_chunks() {
    let fixtures = Fixtures::new("media-large-range", true);
    // 150,000 字节：覆盖多个 64 KiB 读取块（全量与范围都跨块）。
    let content: Vec<u8> = (0..150_000_u32)
        .map(|value| u8::try_from(value % 251).expect("0..251 可转 u8"))
        .collect();
    let file = fixtures.media.join("big.mkv");
    fs::write(&file, &content).expect("写大媒体文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // 全量 200：跨块读取仍逐字节完整、Content-Length 正确。
    let response = authed_media_get(&router, &session, &file, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("video/x-matroska"));
    assert_eq!(header(&response, "content-length"), Some("150000"));
    assert_eq!(header(&response, "accept-ranges"), Some("bytes"));
    assert_eq!(read_bytes(response).await, content);

    // 范围跨 64 KiB 边界：bytes=65530-131080（65551 字节）。
    let (start, end) = (65_530_usize, 131_080_usize);
    let range = format!("bytes={start}-{end}");
    let response = authed_media_get(&router, &session, &file, Some(&range)).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header(&response, "content-range"),
        Some(format!("bytes {start}-{end}/150000").as_str())
    );
    assert_eq!(
        header(&response, "content-length"),
        Some((end - start + 1).to_string().as_str())
    );
    assert_eq!(
        read_bytes(response).await,
        content[start..=end],
        "跨块范围内容必须逐字节一致"
    );

    // 开放范围到末尾（跨块）：bytes=131000-（19,000 字节）。
    let response = authed_media_get(&router, &session, &file, Some("bytes=131000-")).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        header(&response, "content-range"),
        Some("bytes 131000-149999/150000")
    );
    assert_eq!(header(&response, "content-length"), Some("19000"));
    assert_eq!(read_bytes(response).await, content[131_000..]);
}

#[tokio::test]
async fn media_invalid_range_returns_416_with_content_range() {
    let fixtures = Fixtures::new("media-range-416", true);
    let file = fixtures.media.join("clip.mp4");
    fs::write(&file, sample_bytes()).expect("写测试媒体文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // 越界、反向、语法错误、多范围、非 bytes 单位、溢出数字 → 416 + `bytes */len`。
    for range in [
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
        "bytes=18446744073709551616-",
    ] {
        let response = authed_media_get(&router, &session, &file, Some(range)).await;
        assert_eq!(
            response.status(),
            StatusCode::RANGE_NOT_SATISFIABLE,
            "Range: {range}"
        );
        assert_eq!(
            header(&response, "content-range"),
            Some("bytes */16"),
            "Range: {range}"
        );
        assert_eq!(
            header(&response, "accept-ranges"),
            Some("bytes"),
            "Range: {range}"
        );
        let body = read_bytes(response).await;
        assert!(
            body.is_empty(),
            "416 应为空响应体（维护者裁定）Range: {range}，实际 {} 字节",
            body.len()
        );
    }

    // 空文件：无 Range → 200 空体；任意 Range → 416 + `bytes */0`。
    let empty = fixtures.media.join("empty.mp4");
    fs::write(&empty, b"").expect("写空媒体文件");
    let response = authed_media_get(&router, &session, &empty, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("video/mp4"));
    assert_eq!(header(&response, "content-length"), Some("0"));
    assert_eq!(header(&response, "accept-ranges"), Some("bytes"));
    assert!(header(&response, "content-range").is_none());
    assert!(read_bytes(response).await.is_empty());
    for range in ["bytes=0-0", "bytes=0-", "bytes=-1"] {
        let response = authed_media_get(&router, &session, &empty, Some(range)).await;
        assert_eq!(
            response.status(),
            StatusCode::RANGE_NOT_SATISFIABLE,
            "Range: {range}"
        );
        assert_eq!(
            header(&response, "content-range"),
            Some("bytes */0"),
            "Range: {range}"
        );
        assert!(read_bytes(response).await.is_empty());
    }
}

#[tokio::test]
async fn media_head_returns_headers_without_body() {
    let fixtures = Fixtures::new("media-head", true);
    let file = fixtures.media.join("clip.mp4");
    fs::write(&file, sample_bytes()).expect("写测试媒体文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // HEAD 无 Range：与 GET 200 相同的头，无 body。
    let response = media_request(
        &router,
        Some(&session),
        Method::HEAD,
        &media_uri(&file),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("video/mp4"));
    assert_eq!(header(&response, "content-length"), Some("16"));
    assert_eq!(header(&response, "accept-ranges"), Some("bytes"));
    assert!(header(&response, "content-range").is_none());
    assert!(read_bytes(response).await.is_empty(), "HEAD 不得返回响应体");

    // HEAD 带 Range：206 头（Content-Range/Content-Length）且无 body。
    let response = media_request(
        &router,
        Some(&session),
        Method::HEAD,
        &media_uri(&file),
        Some("bytes=2-5"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(header(&response, "content-range"), Some("bytes 2-5/16"));
    assert_eq!(header(&response, "content-length"), Some("4"));
    assert_eq!(header(&response, "content-type"), Some("video/mp4"));
    assert!(
        read_bytes(response).await.is_empty(),
        "HEAD 带 Range 不得返回响应体"
    );

    // HEAD 越界范围：416 头 + 无 body。
    let response = media_request(
        &router,
        Some(&session),
        Method::HEAD,
        &media_uri(&file),
        Some("bytes=99-100"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(header(&response, "content-range"), Some("bytes */16"));
    assert!(read_bytes(response).await.is_empty());

    // HEAD 文件不存在：404 + 无 body（不泄露）。
    let response = media_request(
        &router,
        Some(&session),
        Method::HEAD,
        &media_uri(&fixtures.media.join("missing.mp4")),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(read_bytes(response).await.is_empty());
}

#[tokio::test]
async fn media_outside_root_returns_404_without_leaking() {
    let fixtures = Fixtures::new("media-no-leak", true);
    let outside = fixtures.root().join("outside");
    fs::create_dir_all(&outside).expect("创建根外目录");
    let secret = outside.join("secret.mp4");
    fs::write(&secret, b"TOP-SECRET-BYTES").expect("写根外文件");
    let inside = fixtures.media.join("clip.mp4");
    fs::write(&inside, b"inside-bytes").expect("写根内文件");
    let folder = fixtures.media.join("folder.mp4");
    fs::create_dir_all(&folder).expect("创建根内目录");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // 固定 404 信封：根外已存在、根外缺失、根内缺失、根内目录全部同体同码。
    let expected = json!({"error": {"code": "not_found", "message": "文件不存在"}});
    let outside_missing = fixtures.root().join("outside").join("missing.mp4");
    let inside_missing = fixtures.media.join("missing.mp4");
    for target in [&secret, &outside_missing, &inside_missing, &folder] {
        let response = authed_media_get(&router, &session, target, None).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{}",
            target.display()
        );
        assert_eq!(
            header(&response, "content-type"),
            Some("application/json"),
            "{}",
            target.display()
        );
        let body = read_json(response).await;
        assert_eq!(
            body,
            expected,
            "根外/缺失/目录必须固定 404 文案且不泄露：{}",
            target.display()
        );
        let text = body.to_string();
        assert!(!text.contains("TOP-SECRET"), "不得泄露根外文件内容");
        assert!(!text.contains("secret"), "不得泄露根外路径/存在性");
        assert!(!text.contains("folder"), "不得泄露根内目录存在性");
    }

    // `..` 遍历（即使目标存在）/相对路径/空 path/缺少 path → 400 invalid_path。
    let dotdot_outside = media_uri(&fixtures.media.join("..").join("outside/secret.mp4"));
    let dotdot_inside = media_uri(&fixtures.media.join("..").join("media/clip.mp4"));
    for uri in [
        dotdot_outside.as_str(),
        dotdot_inside.as_str(),
        "/api/v1/media?path=clip.mp4",
        "/api/v1/media?path=",
        "/api/v1/media",
    ] {
        let response = media_request(&router, Some(&session), Method::GET, uri, None).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        let body = read_json(response).await;
        assert_eq!(body["error"]["code"], "invalid_path", "{uri}: {body}");
        assert!(!body.to_string().contains("TOP-SECRET"));
    }
}

#[tokio::test]
async fn media_symlink_outside_root_rejected() {
    let fixtures = Fixtures::new("media-symlink", true);
    let outside = fixtures.root().join("outside");
    fs::create_dir_all(&outside).expect("创建根外目录");
    let secret = outside.join("secret.mp4");
    fs::write(&secret, b"TOP-SECRET-BYTES").expect("写根外文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    let expected = json!({"error": {"code": "not_found", "message": "文件不存在"}});

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let inside = fixtures.media.join("clip.mp4");
        fs::write(&inside, b"inside-bytes").expect("写根内文件");

        // 根内符号链接指向根外文件 → 固定 404「文件不存在」，不返回目标内容。
        let escape = fixtures.media.join("escape.mp4");
        symlink(&secret, &escape).expect("创建逃逸符号链接");
        let response = authed_media_get(&router, &session, &escape, None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(header(&response, "content-type"), Some("application/json"));
        let body = read_json(response).await;
        assert_eq!(body, expected, "符号链接逃逸必须固定 404 文案");
        assert!(!body.to_string().contains("TOP-SECRET"));
        // HEAD 同样拒绝且无 body。
        let response = media_request(
            &router,
            Some(&session),
            Method::HEAD,
            &media_uri(&escape),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(read_bytes(response).await.is_empty());

        // 根外悬空符号链接（目标不存在）→ 同样固定 404（与根外存在目标同体）。
        let dangling = fixtures.media.join("dangling.mp4");
        symlink(outside.join("missing-target.mp4"), &dangling).expect("创建悬空符号链接");
        let response = authed_media_get(&router, &session, &dangling, None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(read_json(response).await, expected);

        // 根内符号链接指向根内文件：允许（返回目标 canonical 内容）。
        let alias = fixtures.media.join("alias.mp4");
        symlink(&inside, &alias).expect("创建根内符号链接");
        let response = authed_media_get(&router, &session, &alias, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header(&response, "content-type"), Some("video/mp4"));
        assert_eq!(header(&response, "content-length"), Some("12"));
        assert_eq!(read_bytes(response).await, b"inside-bytes");
    }

    #[cfg(not(unix))]
    {
        // 非 Unix：无符号链接可创建；仍验证根外文件固定 404（不泄露）。
        let response = authed_media_get(&router, &session, &secret, None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(read_json(response).await, expected);
    }
}

#[tokio::test]
async fn media_requires_auth() {
    let fixtures = Fixtures::new("media-auth", true);
    let file = fixtures.media.join("clip.mp4");
    fs::write(&file, sample_bytes()).expect("写测试媒体文件");
    let (router, _guard) = password_router_app(&fixtures);

    // 未认证 GET/HEAD（存在文件/根外/缺 path）一律 401，不泄露文件内容/存在性。
    let cases = [
        (Method::GET, media_uri(&file)),
        (Method::HEAD, media_uri(&file)),
        (
            Method::GET,
            media_uri(&fixtures.root().join("outside/secret.mp4")),
        ),
        (Method::GET, "/api/v1/media".to_owned()),
    ];
    for (method, uri) in cases {
        let response = media_request(&router, None, method.clone(), &uri, None).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        assert_eq!(
            header(&response, "content-type"),
            Some("application/json"),
            "{method} {uri}"
        );
        let body = read_bytes(response).await;
        assert!(
            !body
                .windows(b"0123456789ABCDEF".len())
                .any(|window| window == b"0123456789ABCDEF"),
            "401 不得返回文件内容（{method} {uri}）"
        );
        if method == Method::HEAD {
            // HEAD 响应无 body（axum 路由剥离）；状态与头仍为 401 JSON。
            assert!(body.is_empty(), "HEAD 401 不得返回响应体（{uri}）");
        } else {
            let json: Value = serde_json::from_slice(&body).expect("401 应为 JSON 错误信封");
            assert_eq!(
                json["error"]["code"], "unauthenticated",
                "{method} {uri}: {json}"
            );
        }
    }

    // 伪造 Cookie → 401。
    let forged = format!("{SESSION_COOKIE_NAME}=forged-session");
    let response = send(
        &router,
        Method::GET,
        &media_uri(&file),
        &[("cookie", forged.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        read_json(response).await["error"]["code"],
        "unauthenticated"
    );

    // 有效会话 GET（无 CSRF 头）→ 200 全量；HEAD → 200 无 body；带 Range → 206。
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        &media_uri(&file),
        "127.0.0.1",
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_bytes(response).await, sample_bytes());

    let response = media_request(
        &router,
        Some(&session),
        Method::HEAD,
        &media_uri(&file),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(read_bytes(response).await.is_empty());

    let response = authed_media_get(&router, &session, &file, Some("bytes=0-3")).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(read_bytes(response).await, b"0123");
}

#[tokio::test]
async fn media_content_type_mapping_for_common_media() {
    let fixtures = Fixtures::new("media-content-type", true);
    let cases: &[(&str, &str)] = &[
        ("clip.mp4", "video/mp4"),
        ("upper.MP4", "video/mp4"),
        ("clip.m4v", "video/mp4"),
        ("clip.mkv", "video/x-matroska"),
        ("clip.mov", "video/quicktime"),
        ("clip.avi", "video/x-msvideo"),
        ("clip.webm", "video/webm"),
        ("clip.ts", "video/mp2t"),
        ("clip.flv", "video/x-flv"),
        ("clip.mp3", "audio/mpeg"),
        ("clip.aac", "audio/aac"),
        ("clip.flac", "audio/flac"),
        ("clip.wav", "audio/wav"),
        ("clip.m4a", "audio/mp4"),
        ("clip.ogg", "audio/ogg"),
        ("clip.opus", "audio/ogg"),
        ("clip.png", "image/png"),
        ("clip.jpg", "image/jpeg"),
        ("clip.jpeg", "image/jpeg"),
        ("clip.webp", "image/webp"),
        ("clip.gif", "image/gif"),
        ("clip.svg", "image/svg+xml"),
        ("clip.srt", "application/x-subrip"),
        ("clip.vtt", "text/vtt"),
        ("readme.txt", "application/octet-stream"),
        ("noext", "application/octet-stream"),
    ];
    for (name, _) in cases {
        fs::write(fixtures.media.join(name), b"content").expect("写测试文件");
    }
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    for (name, expected) in cases {
        let response = authed_media_get(&router, &session, &fixtures.media.join(name), None).await;
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        assert_eq!(
            header(&response, "content-type"),
            Some(*expected),
            "{name} 的 Content-Type"
        );
        assert_eq!(header(&response, "content-length"), Some("7"), "{name}");
        assert_eq!(read_bytes(response).await, b"content", "{name}");
    }
}
