//! `--web-no-auth` 与免认证白名单/401 边界测试。
//!
//! - `--web-no-auth` 仅允许绑定回环地址（`0.0.0.0:8080` 配置必须启动失败 exit 2）；
//! - 匿名登录发行会话，但受保护写请求仍强制 CSRF+Origin；
//! - 免认证白名单仅 `/healthz`、登录端点与 SPA 静态资源；其它 API（含 SSE/媒体/文件/
//!   预设 schema/about/events 等）未认证一律 401。

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use ffmpegfreeui_rs_core::settings::DataPaths;
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::auth::{AuthError, AuthService};
use ffmpegfreeui_rs_web::{AppState, StartupError};
use support::*;

#[test]
fn no_auth_rejected_on_non_loopback_bind() {
    let fixtures = Fixtures::new("no-auth-non-loopback", true);
    let mut config = fixtures.config();
    config.bind = "0.0.0.0:8080".parse().expect("解析配置地址");
    config.no_auth = true;
    let data = DataPaths::from_root(&fixtures.data);
    data.ensure_dirs().expect("创建测试数据目录");

    // 直接构造 AuthService 也必须拒绝（不可绕过启动校验）。
    let error = match AuthService::new(&config, &data) {
        Ok(_) => panic!("--web-no-auth 在非回环绑定上必须被拒绝"),
        Err(error) => error,
    };
    match &error {
        AuthError::NoAuthNonLoopback { bind } => assert_eq!(*bind, config.bind),
        other => panic!("期望 AuthError::NoAuthNonLoopback，实际：{other:?}"),
    }
    assert_eq!(error.exit_code(), 2, "非回环 --web-no-auth 必须 exit 2");
    let message = error.to_string();
    assert!(
        message.contains("--web-no-auth"),
        "错误应提及开关：{message}"
    );
    assert!(message.contains("回环"), "错误应说明仅允许回环：{message}");
    assert!(
        message.contains("0.0.0.0:8080"),
        "错误应包含当前绑定地址：{message}"
    );

    // 完整启动装配同样失败，且必须释放数据目录锁。
    let result = AppState::bootstrap_with_media_roots(config, Some(vec![fixtures.media.clone()]));
    let error = match result {
        Ok(_) => panic!("非回环 --web-no-auth 完整启动必须失败"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, StartupError::Auth(_)),
        "应为 StartupError::Auth，实际：{error:?}"
    );
    assert_eq!(error.exit_code(), 2);
    let lock = DataDirLock::acquire(&fixtures.data).expect("启动失败必须释放数据目录锁");
    drop(lock);
}

#[tokio::test]
async fn no_auth_login_issues_anonymous_session_and_mutations_still_require_csrf() {
    let fixtures = Fixtures::new("no-auth-flow", true);
    assert!(fixtures.config().no_auth, "夹具应启用 --web-no-auth");
    let (router, _app) = router_app(&fixtures);

    // 空对象或任意合法 JSON body 均可；密码字段被忽略。
    for body in [
        "{}",
        "{\"password\":\"ignored-password-value\"}",
        "{\"anything\":[1,2,3],\"nested\":{\"x\":true}}",
    ] {
        let response = post(&router, "/api/v1/auth/login", "application/json", body).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "no-auth 登录应发行匿名会话（body={body}）"
        );
        let set_cookie = header(&response, "set-cookie")
            .expect("匿名登录也应 Set-Cookie")
            .to_owned();
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        let json = read_json(response).await;
        assert!(
            json["csrf_token"]
                .as_str()
                .is_some_and(|token| !token.is_empty()),
            "应返回 CSRF 令牌：{json}"
        );
        assert!(json["expires_at_unix"].as_u64().is_some());
    }

    let session = login_anonymous(&router).await;
    let response = send(
        &router,
        Method::GET,
        "/api/v1/auth/session",
        &[("cookie", session.cookie.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    // 匿名会话的写请求仍必须带 CSRF+Origin。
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
        !fixtures.data.join("web-auth.json").exists(),
        "no-auth 无密码，不应创建 web-auth.json"
    );
}

#[tokio::test]
async fn unauthenticated_requests_401_except_health_login_and_static() {
    let fixtures = Fixtures::new("no-auth-whitelist", true);
    let (router, _app) = router_app(&fixtures);

    // 未认证的受保护 API（含 SSE/媒体/文件/预设 schema/about/settings/auth 系列）→ 401。
    for uri in [
        "/api/v1/queue",
        "/api/v1/events",
        "/api/v1/media",
        "/api/v1/fs/list",
        "/api/v1/fs/roots",
        "/api/v1/presets/schema",
        "/api/v1/about",
        "/api/v1/settings",
        "/api/v1/ffmpeg",
        "/api/v1/tools/capabilities",
        "/api/v1/tools/vmaf-model-check",
        "/api/v1/monitor",
        "/api/v1/auth/session",
        "/api/v1/auth/logout",
    ] {
        let method = if uri == "/api/v1/auth/logout" {
            Method::POST
        } else {
            Method::GET
        };
        let label = format!("{method} {uri}");
        let response = send(&router, method, uri, &[], Body::empty()).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "未认证 {label} 必须 401"
        );
        assert_eq!(
            header(&response, "content-type"),
            Some("application/json"),
            "401 应为 JSON 错误信封"
        );
        assert_eq!(
            read_json(response).await["error"]["code"],
            "unauthenticated"
        );
    }
    // HEAD /media 同样需要会话。
    let response = head(&router, "/api/v1/media?path=x").await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "未认证 HEAD /api/v1/media 必须 401"
    );

    // 免认证白名单：/healthz、SPA 静态资源（含 SPA 回退）与登录端点不得 401。
    for uri in [
        "/healthz",
        "/",
        "/index.html",
        "/assets/app.js",
        "/favicon.ico",
        "/queue",
        "/presets",
        "/param/overview",
    ] {
        let response = get(&router, uri).await;
        assert_ne!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "免认证路径 {uri} 不得返回 401"
        );
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
    }
    let response = post(&router, "/api/v1/auth/login", "application/json", "{}").await;
    assert_eq!(response.status(), StatusCode::OK);

    // 登录端点错误方法仍为 405（不是 401）。
    let response = get(&router, "/api/v1/auth/login").await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

    // 已认证会话可进入受保护 API 命名空间：未知路由统一 JSON 404（而非被 401 拦截）。
    let session = login_anonymous(&router).await;
    for method in [Method::GET, Method::POST] {
        let response = send(
            &router,
            method.clone(),
            "/api/v1/unknown-route",
            &[("cookie", session.cookie.as_str())],
            Body::empty(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "已认证访问未知路由 {method} 应为 404（不再是 401）"
        );
        assert_eq!(read_json(response).await["error"]["code"], "not_found");
    }
}

#[tokio::test]
async fn invalid_or_prefix_session_cookie_returns_401() {
    let fixtures = Fixtures::new("session-cookie-invalid", true);
    let (router, _app) = router_app(&fixtures);
    for cookie in [
        "ffmpegfreeui_session=bogus-session-id",
        "ffmpegfreeui_session_extra=abc",
        "other=1",
        "ffmpegfreeui_session=",
    ] {
        let response = send(
            &router,
            Method::GET,
            "/api/v1/auth/session",
            &[("cookie", cookie)],
            Body::empty(),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "无效/前缀 Cookie 必须 401：{cookie}"
        );
        assert_eq!(
            read_json(response).await["error"]["code"],
            "unauthenticated"
        );
    }
}
