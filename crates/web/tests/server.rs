//! 路由/静态/健康/错误映射集成测试（`build_router` + `tower::ServiceExt::oneshot`）。
//!
//! 每个测试用独立临时数据/媒体/静态目录启动完整生产装配（`router_app`），
//! 不绑定真实端口；进程级行为见 `tests/shutdown.rs`。

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::VERSION;
use support::*;

/// 固定 CSP（`script-src 'self' 'wasm-unsafe-eval'` 位于末尾，
/// 与规范串逐字一致；其余安全头指令不变）。
const CSP: &str = "default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; connect-src 'self'; script-src 'self' 'wasm-unsafe-eval'";

/// 断言统一错误信封（`{"error":{"code","message"}}`）并返回解析后的 JSON。
async fn assert_error(
    response: Response,
    expected_status: StatusCode,
    expected_code: &str,
) -> serde_json::Value {
    assert_eq!(
        response.status(),
        expected_status,
        "错误响应状态码不符（期望 {} 错误 {}）",
        expected_status,
        expected_code
    );
    assert_eq!(
        header(&response, "content-type"),
        Some("application/json"),
        "错误响应必须是 application/json"
    );
    let body = read_json(response).await;
    let error = body
        .get("error")
        .unwrap_or_else(|| panic!("错误信封缺少 error：{body}"));
    assert_eq!(
        error.get("code").and_then(|value| value.as_str()),
        Some(expected_code),
        "错误码不符：{body}"
    );
    let message = error
        .get("message")
        .and_then(|value| value.as_str())
        .unwrap_or_else(|| panic!("错误信封缺少 message：{body}"));
    assert!(!message.is_empty(), "错误消息不得为空：{body}");
    body
}

fn oversized_login_body() -> String {
    // 2 MiB 默认 JSON 体限 + 1 字节；内容为合法 JSON 形状（超限在解析前被拒绝）。
    let payload = "a".repeat(2 * 1024 * 1024);
    format!("{{\"password\":\"{payload}\"}}")
}

#[tokio::test]
async fn healthz_ok_without_auth_and_contains_version() {
    let fixtures = Fixtures::new("healthz", true);
    let (router, _app) = router_app(&fixtures);

    // 不携带 Cookie/Authorization：healthz 必须免认证（无认证；仍在免认证白名单）。
    let response = get(&router, "/healthz").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("application/json"));
    let body = read_json(response).await;
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], VERSION);
    assert_eq!(
        body.as_object().map(|object| object.len()),
        Some(2),
        "healthz 只应包含 status/version：{body}"
    );
}

#[tokio::test]
async fn unknown_api_route_returns_json_404_not_spa() {
    let fixtures = Fixtures::new("api-404", true);
    let (router, _app) = router_app(&fixtures);
    // `/api/*` 受会话保护：未知 API 路由在已认证时仍应为 JSON 404（不是 SPA）。
    let session = login_anonymous(&router).await;

    for uri in [
        "/api/v1/unknown",
        "/api/v1/unknown/nested",
        "/api/v1/unknown.js",
        "/api/v1",
        "/api/v2/thing",
        "/api",
        "/healthz/extra",
    ] {
        let response = send(
            &router,
            Method::GET,
            uri,
            &[("cookie", session.cookie.as_str())],
            Body::empty(),
        )
        .await;
        let body = assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
        assert!(
            !body.to_string().contains("TEST-INDEX-BODY"),
            "未知 API 路由不得回退 SPA index：{uri}"
        );
    }

    // 非 GET 的未知 API 路由同样是 JSON 404（不是 405/SPA）。
    let response = send(
        &router,
        Method::POST,
        "/api/v1/does-not-exist",
        &[
            ("cookie", session.cookie.as_str()),
            ("content-type", "application/json"),
        ],
        Body::from("{}"),
    )
    .await;
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
}

#[tokio::test]
async fn known_route_wrong_method_returns_json_405() {
    let fixtures = Fixtures::new("method-405", true);
    let (router, _app) = router_app(&fixtures);

    let response = send(&router, Method::POST, "/healthz", &[], Body::empty()).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        header(&response, "allow").is_some_and(|allow| allow.contains("GET")),
        "405 响应应带 Allow 头"
    );
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], "method_not_allowed");

    let response = get(&router, "/api/v1/auth/login").await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(
        header(&response, "allow").is_some_and(|allow| allow.contains("POST")),
        "405 响应应带 Allow 头"
    );
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], "method_not_allowed");
}

#[tokio::test]
async fn spa_fallback_serves_index_for_get_and_assets_are_public() {
    let fixtures = Fixtures::new("spa", true);
    let (router, _app) = router_app(&fixtures);

    for uri in [
        "/",
        "/index.html",
        "/queue",
        "/queue/abc",
        "/presets",
        "/settings/queue",
        "/param/overview",
    ] {
        let response = get(&router, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        assert!(
            header(&response, "content-type").is_some_and(|value| value.starts_with("text/html")),
            "GET {uri} 应返回 text/html"
        );
        assert_eq!(
            read_text(response).await,
            INDEX_HTML,
            "GET {uri} 应回退 index.html"
        );
    }

    let response = get(&router, "/assets/app.js").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "content-type").is_some_and(|value| value.starts_with("text/javascript")),
        "app.js 应返回 text/javascript"
    );
    assert_eq!(read_text(response).await, APP_JS);

    let response = get(&router, "/assets/style.css").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "content-type").is_some_and(|value| value.starts_with("text/css")),
        "style.css 应返回 text/css"
    );
    assert_eq!(read_text(response).await, APP_CSS);

    let response = get(&router, "/favicon.ico").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_bytes(response).await, FAVICON);

    // 不存在的带扩展名路径与 assets 路径不回退 SPA。
    let response = get(&router, "/missing.js").await;
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
    let response = get(&router, "/assets/nonexistent.js").await;
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
}

#[tokio::test]
async fn wasm_assets_are_served_as_immutable_application_wasm_with_wasm_capable_csp() {
    let fixtures = Fixtures::new("wasm-assets", true);
    let (router, _app) = router_app(&fixtures);

    let response = get(&router, "/assets/pkg/ffmpegfreeui_rs_ui_web.js").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "content-type").is_some_and(|value| value.starts_with("text/javascript")),
        "wasm-bindgen glue 应返回 text/javascript"
    );
    assert_eq!(read_text(response).await, WASM_MODULE_JS);

    let response = get(&router, "/assets/pkg/ffmpegfreeui_rs_ui_web_bg.wasm").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("application/wasm"));
    assert_eq!(
        header(&response, "cache-control"),
        Some("public, max-age=31536000, immutable")
    );
    assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
    assert_eq!(
        header(&response, "content-security-policy"),
        Some(CSP),
        "WASM WebUI 页面必须允许 'wasm-unsafe-eval'（脚本仍限同源）"
    );
    assert!(
        header(&response, "content-security-policy")
            .is_some_and(|value| value.contains("script-src 'self' 'wasm-unsafe-eval'"))
    );
    assert_eq!(read_bytes(response).await, WASM_MODULE_BYTES);

    // Nested wasm paths still reject traversal/symlink escapes via the existing guards.
    let response = get(&router, "/assets/pkg/../pkg/ffmpegfreeui_rs_ui_web_bg.wasm").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn head_static_and_healthz_return_headers_without_body() {
    let fixtures = Fixtures::new("head", true);
    let (router, _app) = router_app(&fixtures);

    let response = head(&router, "/").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(header(&response, "content-type").is_some_and(|value| value.starts_with("text/html")));
    assert!(read_bytes(response).await.is_empty(), "HEAD / 不应有响应体");

    let response = head(&router, "/assets/app.js").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "content-type").is_some_and(|value| value.starts_with("text/javascript"))
    );
    assert!(
        read_bytes(response).await.is_empty(),
        "HEAD 资产不应有响应体"
    );

    let response = head(&router, "/healthz").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        read_bytes(response).await.is_empty(),
        "HEAD /healthz 不应有响应体"
    );
}

#[tokio::test]
async fn missing_static_dir_returns_503_but_healthz_works() {
    let fixtures = Fixtures::new("missing-static", false);
    assert!(!fixtures.static_dir.exists(), "测试前提：静态目录不存在");
    let (router, _app) = router_app(&fixtures);

    let response = get(&router, "/").await;
    assert_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;

    let response = get(&router, "/queue").await;
    assert_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;

    // API 仍可用：静态前端缺失不影响 /healthz 与 API 错误信封。
    let response = get(&router, "/healthz").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_json(response).await["status"], "ok");
    let session = login_anonymous(&router).await;
    let response = send(
        &router,
        Method::GET,
        "/api/v1/unknown",
        &[("cookie", session.cookie.as_str())],
        Body::empty(),
    )
    .await;
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
}

#[tokio::test]
async fn static_dir_without_index_returns_503() {
    let fixtures = Fixtures::new("no-index", true);
    std::fs::remove_file(fixtures.static_dir.join("index.html")).expect("删除 index.html");
    let (router, _app) = router_app(&fixtures);

    let response = get(&router, "/").await;
    assert_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;
    let response = get(&router, "/queue").await;
    assert_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;
    // API 与静态资源不因 index 缺失而失效（assets 仍可提供）。
    let response = get(&router, "/healthz").await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = get(&router, "/assets/app.js").await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn invalid_json_returns_error_envelope_400() {
    let fixtures = Fixtures::new("invalid-json", true);
    let (router, _app) = router_app(&fixtures);

    // 登录端点为免认证白名单，仍经共享 JsonBody 读取 JSON；无效 JSON 必须映射为
    // 400 invalid_json（真实登录实现后仍成立）。
    let response = post(
        &router,
        "/api/v1/auth/login",
        "application/json",
        "{not-json",
    )
    .await;
    assert_error(response, StatusCode::BAD_REQUEST, "invalid_json").await;

    let response = post(&router, "/api/v1/auth/login", "application/json", "").await;
    assert_error(response, StatusCode::BAD_REQUEST, "invalid_json").await;
}

#[tokio::test]
async fn unsupported_content_type_returns_415() {
    let fixtures = Fixtures::new("content-type", true);
    let (router, _app) = router_app(&fixtures);

    let response = post(&router, "/api/v1/auth/login", "text/plain", "{}").await;
    assert_error(
        response,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_media_type",
    )
    .await;
}

#[tokio::test]
async fn oversized_json_returns_413_json_too_large() {
    let fixtures = Fixtures::new("oversized-json", true);
    let (router, _app) = router_app(&fixtures);

    let body = oversized_login_body();
    assert!(body.len() > 2 * 1024 * 1024);
    let response = post(&router, "/api/v1/auth/login", "application/json", body).await;
    assert_error(response, StatusCode::PAYLOAD_TOO_LARGE, "json_too_large").await;
}

#[tokio::test]
async fn security_headers_present_on_api_and_static() {
    let fixtures = Fixtures::new("security-headers", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;

    let responses = [
        ("healthz", get(&router, "/healthz").await),
        (
            "api 404",
            send(
                &router,
                Method::GET,
                "/api/v1/unknown",
                &[("cookie", session.cookie.as_str())],
                Body::empty(),
            )
            .await,
        ),
        ("index", get(&router, "/").await),
        ("asset", get(&router, "/assets/app.js").await),
        (
            "invalid json 400",
            post(&router, "/api/v1/auth/login", "application/json", "{bad").await,
        ),
        ("static 404", get(&router, "/missing.js").await),
    ];
    for (label, response) in responses {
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
        assert_eq!(
            header(&response, "content-security-policy"),
            Some(CSP),
            "{label} 的 CSP 与安全头规范不一致"
        );
    }
}

#[tokio::test]
async fn encoded_api_paths_do_not_fall_back_to_spa() {
    let fixtures = Fixtures::new("encoded-api-404", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;

    // 编码/非规范化路径不得把 API/healthz 命名空间送进 SPA index：一律 JSON 404。
    for uri in [
        "/%61pi/v1/unknown",
        "/%61pi",
        "/api%2fv1/unknown",
        "/api/v1%2funknown",
        "/api//v1/unknown",
        "/./api/v1/unknown",
        "/%61pi/./v1/unknown",
        "/%2e/api/v1/unknown",
        "/%2fapi/v1/unknown",
        "/api%5cv1/unknown",
        "/%68ealthz",
        "/%68ealthz/extra",
    ] {
        let response = send(
            &router,
            Method::GET,
            uri,
            &[("cookie", session.cookie.as_str())],
            Body::empty(),
        )
        .await;
        let body = assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
        assert!(
            !body.to_string().contains("TEST-INDEX-BODY"),
            "编码 API 路径不得回退 SPA index：{uri}"
        );
    }

    // 非 GET：同样是 JSON 404（不是 405/SPA）。
    let response = send(
        &router,
        Method::POST,
        "/%61pi/v1/unknown",
        &[
            ("cookie", session.cookie.as_str()),
            ("content-type", "application/json"),
        ],
        Body::from("{}"),
    )
    .await;
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;

    // 编码的合法静态/SPA 路径仍按解码后的路径正常提供。
    let response = get(&router, "/%71ueue").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_text(response).await, INDEX_HTML);
    let response = get(&router, "/%61ssets/app.js").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_text(response).await, APP_JS);
}

#[tokio::test]
async fn api_cache_control_no_store() {
    let fixtures = Fixtures::new("cache-control", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;

    // API（/api/v1/...、/healthz）一律 Cache-Control: no-store，包括错误响应。
    let responses = [
        ("healthz", get(&router, "/healthz").await),
        (
            "api 404",
            send(
                &router,
                Method::GET,
                "/api/v1/unknown",
                &[("cookie", session.cookie.as_str())],
                Body::empty(),
            )
            .await,
        ),
        ("api 405", get(&router, "/api/v1/auth/login").await),
        (
            "api 400",
            post(&router, "/api/v1/auth/login", "application/json", "{bad").await,
        ),
        (
            "api 413",
            post(
                &router,
                "/api/v1/auth/login",
                "application/json",
                oversized_login_body(),
            )
            .await,
        ),
    ];
    for (label, response) in responses {
        assert_eq!(
            header(&response, "cache-control"),
            Some("no-store"),
            "{label} 应带 Cache-Control: no-store"
        );
    }

    // 静态：index 每次重新验证（no-cache），带哈希的 assets 可长期缓存（immutable）。
    let response = get(&router, "/").await;
    assert_eq!(header(&response, "cache-control"), Some("no-cache"));
    let response = get(&router, "/assets/app.js").await;
    assert_eq!(
        header(&response, "cache-control"),
        Some("public, max-age=31536000, immutable")
    );
    // 静态 404 不缓存。
    let response = get(&router, "/missing.js").await;
    assert_eq!(header(&response, "cache-control"), Some("no-store"));
}

#[tokio::test]
async fn static_assets_reject_traversal_and_symlink_escape() {
    let fixtures = Fixtures::new("traversal", true);
    let secret = fixtures.root().join("secret.txt");
    std::fs::write(&secret, "TASK11-SECRET-OUTSIDE-STATIC").expect("写静态目录外秘密文件");
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        &secret,
        fixtures.static_dir.join("assets").join("escape.js"),
    )
    .expect("创建越界符号链接");
    let (router, _app) = router_app(&fixtures);

    for uri in [
        "/assets/../secret.txt",
        "/assets/%2e%2e/secret.txt",
        "/assets/%2e%2e%2fsecret.txt",
        "/assets/..%2f..%2fsecret.txt",
        "/assets/%2e%2e%2f%2e%2e%2fsecret.txt",
    ] {
        let response = get(&router, uri).await;
        assert_ne!(response.status(), StatusCode::OK, "路径穿越不得成功：{uri}");
        let body = read_text(response).await;
        assert!(
            !body.contains("TASK11-SECRET-OUTSIDE-STATIC"),
            "不得泄露静态目录外文件：{uri}"
        );
    }

    #[cfg(unix)]
    {
        let response = get(&router, "/assets/escape.js").await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "指向静态目录外的符号链接不得被提供"
        );
        assert!(
            !read_text(response)
                .await
                .contains("TASK11-SECRET-OUTSIDE-STATIC"),
            "不得泄露符号链接目标内容"
        );

        // 目录符号链接（assets/escaped-dir → 静态根外目录）同样拒绝。
        let outside_dir = fixtures.root().join("outside-dir");
        std::fs::create_dir_all(&outside_dir).expect("创建静态根外目录");
        std::fs::write(
            outside_dir.join("secret.js"),
            "TASK11-SECRET-OUTSIDE-STATIC",
        )
        .expect("写静态根外目录秘密文件");
        std::os::unix::fs::symlink(
            &outside_dir,
            fixtures.static_dir.join("assets").join("escaped-dir"),
        )
        .expect("创建越界目录符号链接");
        let response = get(&router, "/assets/escaped-dir/secret.js").await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "指向静态根外目录的符号链接不得被遍历"
        );
        assert!(
            !read_text(response)
                .await
                .contains("TASK11-SECRET-OUTSIDE-STATIC"),
            "不得泄露静态根外目录内容"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn assets_directory_symlink_outside_static_root_is_rejected() {
    use std::os::unix::fs::symlink;

    let fixtures = Fixtures::new("assets-root-escape", true);
    let outside = fixtures.root().join("outside-assets");
    std::fs::create_dir_all(&outside).expect("创建静态根外 assets 目录");
    std::fs::write(
        outside.join("secret.js"),
        "console.log('TASK11-OUTSIDE-ASSETS');\n",
    )
    .expect("写静态根外 assets 文件");
    // 把 <static_dir>/assets 替换为指向静态根外的符号链接（审查实测可越界读）。
    std::fs::remove_dir_all(fixtures.static_dir.join("assets")).expect("移除测试 assets 目录");
    symlink(&outside, fixtures.static_dir.join("assets")).expect("创建越界 assets 根符号链接");

    let (router, _app) = router_app(&fixtures);
    let response = get(&router, "/assets/secret.js").await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "assets 根外链必须 fail-closed 为 404"
    );
    let body = read_text(response).await;
    assert!(
        !body.contains("TASK11-OUTSIDE-ASSETS"),
        "不得读取静态根外 assets 目录内容"
    );
    // 静态根自身仍可服务 index（assets 越界只影响 assets）。
    let response = get(&router, "/").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_text(response).await, INDEX_HTML);
}
