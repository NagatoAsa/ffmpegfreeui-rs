//! CSP / 安全头集成测试（固定 CSP 串）。
//!
//! - CSP 精确常量与响应头逐字对齐设计固定串（指令顺序：`script-src` 位于末尾）；
//! - 不含 `'unsafe-eval'`、不含第三方来源（`http:`/`https:`/通配符），含 `'wasm-unsafe-eval'`；
//! - 安全头覆盖静态、错误（404/405/400/503）与 API 响应，gzip 响应同样覆盖。
//!
//! task-113 的既有断言保留在 `server.rs`（`security_headers_present_on_api_and_static`
//! 与 `wasm_assets_are_served_as_immutable_application_wasm_with_wasm_capable_csp`）。

mod support;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_web::router::CONTENT_SECURITY_POLICY;
use support::*;

/// 与规定的固定 CSP 串（逐字）。
const EXPECTED_CSP: &str = "default-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; connect-src 'self'; script-src 'self' 'wasm-unsafe-eval'";

/// 断言 CSP 的安全性质（独立于精确串断言，失败信息指出具体违规面）。
fn assert_csp_is_strict(csp: &str) {
    assert!(
        csp.contains("'wasm-unsafe-eval'"),
        "CSP 必须允许 'wasm-unsafe-eval' 才能实例化 WebAssembly：{csp}"
    );
    assert!(
        !csp.contains("'unsafe-eval'"),
        "CSP 不得包含 'unsafe-eval'（可被任意 JS 字符串求值利用）：{csp}"
    );
    assert!(
        !csp.contains("http:") && !csp.contains("https:"),
        "CSP 不得放行 http:/https: 第三方来源：{csp}"
    );
    assert!(
        !csp.contains("://") && !csp.contains('*'),
        "CSP 不得包含第三方 URL 或通配符来源：{csp}"
    );
    let script_src = csp
        .split(';')
        .map(str::trim)
        .find(|directive| directive.starts_with("script-src"))
        .unwrap_or_else(|| panic!("CSP 缺少 script-src 指令：{csp}"));
    assert_eq!(
        script_src, "script-src 'self' 'wasm-unsafe-eval'",
        "脚本来源只能同源 + wasm-unsafe-eval（无内联/无 unsafe-eval/无第三方）"
    );
    assert!(
        !script_src.contains("unsafe-inline") && !script_src.contains("'unsafe-eval'"),
        "script-src 不得允许内联或 unsafe-eval：{script_src}"
    );
    // style-src 仍需 'unsafe-inline'（index 的 <style> 内联样式块），但不得放宽脚本。
    assert!(
        csp.contains("style-src 'self' 'unsafe-inline'"),
        "style-src 应保持 'self' 'unsafe-inline'：{csp}"
    );
}

fn assert_security_headers(response: &Response, label: &str) {
    assert_eq!(
        header(response, "x-content-type-options"),
        Some("nosniff"),
        "{label} 缺少 X-Content-Type-Options: nosniff"
    );
    assert_eq!(
        header(response, "x-frame-options"),
        Some("DENY"),
        "{label} 缺少 X-Frame-Options: DENY"
    );
    assert_eq!(
        header(response, "referrer-policy"),
        Some("no-referrer"),
        "{label} 缺少 Referrer-Policy: no-referrer"
    );
    assert_eq!(
        header(response, "content-security-policy"),
        Some(EXPECTED_CSP),
        "{label} 的 CSP 必须与设计固定串逐字一致"
    );
}

#[tokio::test]
async fn csp_allows_wasm_unsafe_eval_without_unsafe_eval() {
    // 常量本身必须逐字等于设计串（顺序也一致）。
    assert_eq!(
        CONTENT_SECURITY_POLICY, EXPECTED_CSP,
        "CONTENT_SECURITY_POLICY 必须与固定串逐字一致"
    );
    assert_csp_is_strict(CONTENT_SECURITY_POLICY);

    let fixtures = Fixtures::new("csp-exact", true);
    let (router, _app) = router_app(&fixtures);

    // 实际响应头（静态 index）必须与常量/设计串逐字一致。
    let response = get(&router, "/").await;
    assert_eq!(response.status(), StatusCode::OK);
    let csp = header(&response, "content-security-policy")
        .expect("静态 index 响应缺少 Content-Security-Policy")
        .to_owned();
    assert_eq!(csp, EXPECTED_CSP, "响应头 CSP 必须与设计固定串逐字一致");
    assert_csp_is_strict(&csp);

    // SPA 回退与错误响应同样使用固定 CSP。
    let response = get(&router, "/queue").await;
    assert_csp_is_strict(
        header(&response, "content-security-policy").expect("SPA 回退响应缺少 CSP"),
    );
    assert_eq!(
        header(&response, "content-security-policy"),
        Some(EXPECTED_CSP)
    );

    let response = get(&router, "/missing.js").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        header(&response, "content-security-policy"),
        Some(EXPECTED_CSP)
    );
}

#[tokio::test]
async fn security_headers_on_static_and_errors() {
    let fixtures = Fixtures::new("security-headers-static-errors", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;

    let responses = [
        ("index", get(&router, "/").await),
        ("index.html", get(&router, "/index.html").await),
        ("spa fallback", get(&router, "/queue").await),
        ("asset", get(&router, "/assets/app.js").await),
        (
            "wasm asset",
            get(&router, "/assets/pkg/ffmpegfreeui_rs_ui_web_bg.wasm").await,
        ),
        (
            "gzip asset",
            send(
                &router,
                Method::GET,
                "/assets/app.js",
                &[("accept-encoding", "gzip")],
                Body::empty(),
            )
            .await,
        ),
        ("static 404", get(&router, "/missing.js").await),
        (
            "static traversal 404",
            get(&router, "/assets/../secret.txt").await,
        ),
        (
            "invalid json 400",
            post(&router, "/api/v1/auth/login", "application/json", "{bad").await,
        ),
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
        (
            "method 405",
            post(&router, "/", "application/json", "{}").await,
        ),
        ("healthz", get(&router, "/healthz").await),
    ];
    for (label, response) in responses {
        assert_security_headers(&response, label);
    }

    // 缺失静态目录的 503 错误响应同样带全部安全头（API 仍可用）。
    let missing = Fixtures::new("security-headers-static-503", false);
    let (missing_router, _missing_app) = router_app(&missing);
    for (label, response) in [
        ("503 index", get(&missing_router, "/").await),
        ("503 asset", get(&missing_router, "/assets/app.js").await),
        ("503 spa fallback", get(&missing_router, "/queue").await),
    ] {
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{label} 应为 503"
        );
        assert_security_headers(&response, label);
    }
}
