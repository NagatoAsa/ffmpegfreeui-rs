//! CSRF/Origin 集成测试（`POST /api/v1/auth/logout` 作为受保护写路由）。
//!
//! 使用 `--web-no-auth` 装配 + 匿名会话（登录不耗 Argon2），验证：
//! - 非 GET/HEAD/OPTIONS 需要 `X-CSRF-Token`（常量时间比较）与 Origin 允许；
//! - Origin 缺失时仅凭 CSRF；Origin 存在时其 host:port 必须与 Host 一致或完整 origin 在
//!   配置列表；`X-Forwarded-Host`/`X-Forwarded-Proto` 不被信任；
//! - 安全方法 GET 不需要 CSRF；无会话先 401；CSRF 与 Origin 失败均 403 对应错误码；
//! - 失败请求不销毁会话。

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use support::*;

async fn session_valid(router: &axum::Router, session: &SessionCookie) -> bool {
    let response = send(
        router,
        Method::GET,
        "/api/v1/auth/session",
        &[("cookie", session.cookie.as_str())],
        Body::empty(),
    )
    .await;
    response.status() == StatusCode::OK
}

#[tokio::test]
async fn mutation_without_csrf_header_403() {
    let fixtures = Fixtures::new("csrf-missing", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://example.test"),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(read_json(response).await["error"]["code"], "csrf_failed");
    assert!(
        session_valid(&router, &session).await,
        "CSRF 失败不得注销会话"
    );
}

#[tokio::test]
async fn mutation_with_wrong_csrf_403() {
    let fixtures = Fixtures::new("csrf-wrong", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://example.test"),
        Some("wrong-token-value"),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(read_json(response).await["error"]["code"], "csrf_failed");
    assert!(session_valid(&router, &session).await);

    // 会话 A 的 Cookie + 会话 B 的 CSRF 令牌同样拒绝（令牌绑定会话）。
    let other = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://example.test"),
        Some(&other.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(read_json(response).await["error"]["code"], "csrf_failed");
    assert!(session_valid(&router, &session).await);
    assert!(session_valid(&router, &other).await);
}

#[tokio::test]
async fn mutation_with_valid_csrf_and_same_host_origin_ok() {
    let fixtures = Fixtures::new("csrf-same-host", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://example.test"),
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(
        !session_valid(&router, &session).await,
        "注销后会话必须失效"
    );
}

#[tokio::test]
async fn mutation_with_evil_origin_403() {
    let fixtures = Fixtures::new("csrf-evil-origin", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://evil.test"),
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        read_json(response).await["error"]["code"],
        "origin_not_allowed"
    );
    assert!(
        session_valid(&router, &session).await,
        "Origin 失败不得注销会话"
    );
}

#[tokio::test]
async fn allowed_origins_exact_match() {
    let mut fixtures = Fixtures::new("csrf-allowed-origins", true);
    fixtures.config.allowed_origins = vec![
        "https://ff.example".to_owned(),
        "http://localhost:5173".to_owned(),
    ];
    let (router, _app) = router_app(&fixtures);

    // Host 与 Origin 不一致，但完整 origin 在配置列表 → 允许。
    for origin in ["https://ff.example", "http://localhost:5173"] {
        let session = login_anonymous(&router).await;
        let response = send_authed(
            &router,
            &session,
            Method::POST,
            "/api/v1/auth/logout",
            "127.0.0.1:8080",
            Some(origin),
            Some(&session.csrf),
            Body::empty(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "配置列表中的完整 origin 应允许：{origin}"
        );
    }

    // 只有完整 origin 精确匹配才放行（scheme/host/port/子域均不得放宽）。
    for origin in [
        "https://ff.example.evil.test",
        "http://ff.example",
        "https://ff.example:443",
        "https://ff.example/",
        "https://ff.example:8443",
    ] {
        let session = login_anonymous(&router).await;
        let response = send_authed(
            &router,
            &session,
            Method::POST,
            "/api/v1/auth/logout",
            "127.0.0.1:8080",
            Some(origin),
            Some(&session.csrf),
            Body::empty(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "非精确匹配的 origin 必须拒绝：{origin}"
        );
        assert_eq!(
            read_json(response).await["error"]["code"],
            "origin_not_allowed"
        );
    }
}

#[tokio::test]
async fn x_forwarded_host_is_not_trusted() {
    let fixtures = Fixtures::new("csrf-forwarded", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;

    // 攻击面：Host=真实站点，Origin=恶意站点，伪造 X-Forwarded-Host=恶意站点 → 拒绝。
    let headers_attack = [
        ("cookie", session.cookie.as_str()),
        ("x-csrf-token", session.csrf.as_str()),
        ("host", "example.test"),
        ("origin", "http://evil.test"),
        ("x-forwarded-host", "evil.test"),
        ("x-forwarded-proto", "http"),
    ];
    let response = send(
        &router,
        Method::POST,
        "/api/v1/auth/logout",
        &headers_attack,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        read_json(response).await["error"]["code"],
        "origin_not_allowed"
    );
    assert!(session_valid(&router, &session).await);

    // 反向场景：合法同源请求即使带伪造 X-Forwarded-Host 也不受影响（该头被忽略）。
    let headers_ok = [
        ("cookie", session.cookie.as_str()),
        ("x-csrf-token", session.csrf.as_str()),
        ("host", "example.test"),
        ("origin", "http://example.test"),
        ("x-forwarded-host", "evil.test"),
        ("x-forwarded-proto", "https"),
    ];
    let response = send(
        &router,
        Method::POST,
        "/api/v1/auth/logout",
        &headers_ok,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn origin_missing_with_valid_csrf_is_allowed() {
    let fixtures = Fixtures::new("csrf-origin-missing", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        None,
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn get_requests_do_not_require_csrf() {
    let fixtures = Fixtures::new("csrf-get", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;
    // 安全方法（GET）不需要 CSRF，也不检查 Origin（含恶意 Origin 仍由会话鉴权）。
    let headers = [
        ("cookie", session.cookie.as_str()),
        ("host", "example.test"),
        ("origin", "http://evil.test"),
    ];
    let response = send(
        &router,
        Method::GET,
        "/api/v1/auth/session",
        &headers,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    // HEAD 同属安全方法：带会话、无 CSRF 也能访问（axum 对 GET 路由自动处理 HEAD）。
    let response = send(
        &router,
        Method::HEAD,
        "/api/v1/auth/session",
        &[("cookie", session.cookie.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn mutation_without_session_returns_401_not_403() {
    let fixtures = Fixtures::new("csrf-no-session", true);
    let (router, _app) = router_app(&fixtures);
    let headers = [
        ("host", "example.test"),
        ("origin", "http://example.test"),
        ("x-csrf-token", "some-token"),
    ];
    let response = send(
        &router,
        Method::POST,
        "/api/v1/auth/logout",
        &headers,
        Body::empty(),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "无会话时先 401 unauthenticated，而不是 403"
    );
    assert_eq!(
        read_json(response).await["error"]["code"],
        "unauthenticated"
    );
}

#[tokio::test]
async fn mutation_origin_port_must_match_host() {
    let fixtures = Fixtures::new("csrf-port", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test:8080",
        Some("http://example.test:9090"),
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        read_json(response).await["error"]["code"],
        "origin_not_allowed"
    );
    assert!(session_valid(&router, &session).await);

    // 主机与端口都一致 → 允许。
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test:8080",
        Some("http://example.test:8080"),
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn auth_and_csrf_rejections_keep_security_headers_and_no_store() {
    let fixtures = Fixtures::new("csrf-error-headers", true);
    let (router, _app) = router_app(&fixtures);
    let unauthenticated_api = get(&router, "/api/v1/queue").await;
    let unauthenticated_logout = send(
        &router,
        Method::POST,
        "/api/v1/auth/logout",
        &[("host", "example.test"), ("origin", "http://example.test")],
        Body::empty(),
    )
    .await;
    let session = login_anonymous(&router).await;
    let csrf_failed = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://example.test"),
        None,
        Body::empty(),
    )
    .await;
    let origin_failed = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://evil.test"),
        Some(&session.csrf),
        Body::empty(),
    )
    .await;

    for (label, expected_status, response) in [
        ("401 api", StatusCode::UNAUTHORIZED, unauthenticated_api),
        (
            "401 logout",
            StatusCode::UNAUTHORIZED,
            unauthenticated_logout,
        ),
        ("403 csrf", StatusCode::FORBIDDEN, csrf_failed),
        ("403 origin", StatusCode::FORBIDDEN, origin_failed),
    ] {
        assert_eq!(response.status(), expected_status, "{label} 状态码");
        assert_eq!(
            header(&response, "x-content-type-options"),
            Some("nosniff"),
            "{label} 缺少 X-Content-Type-Options"
        );
        assert_eq!(
            header(&response, "x-frame-options"),
            Some("DENY"),
            "{label} 缺少 X-Frame-Options"
        );
        assert_eq!(
            header(&response, "referrer-policy"),
            Some("no-referrer"),
            "{label} 缺少 Referrer-Policy"
        );
        assert!(
            header(&response, "content-security-policy")
                .is_some_and(|value| value.contains("default-src 'self'")),
            "{label} 缺少 CSP"
        );
        assert_eq!(
            header(&response, "cache-control"),
            Some("no-store"),
            "{label} 应带 Cache-Control: no-store"
        );
        assert_eq!(
            header(&response, "content-type"),
            Some("application/json"),
            "{label} 应为 JSON 错误信封"
        );
    }
}
