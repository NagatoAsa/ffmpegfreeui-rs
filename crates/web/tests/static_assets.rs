//! 静态同源资源集成测试。
//!
//! 覆盖：WASM/JS/HTML/CSS/JSON/图片 MIME、哈希资产 immutable 与 index no-cache、
//! `.gz` 预压缩协商（`Content-Encoding: gzip`/`Vary`/`Content-Length`/回退明文）、
//! 路径穿越与符号链接拒绝、静态目录缺失 503、未知 API 不回退 SPA、index 无内联脚本。
//!
//! task-113 已加的测试与断言保留在 `server.rs`（含
//! `wasm_assets_are_served_as_immutable_application_wasm_with_wasm_capable_csp`）。

mod support;

use std::path::Path;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use support::*;

const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const INDEX_CACHE: &str = "no-cache";

async fn send_with_accept_encoding(router: &Router, uri: &str, accept_encoding: &str) -> Response {
    send(
        router,
        Method::GET,
        uri,
        &[("accept-encoding", accept_encoding)],
        Body::empty(),
    )
    .await
}

fn content_length(response: &Response) -> Option<usize> {
    header(response, "content-length").and_then(|value| value.parse().ok())
}

/// 断言统一错误信封（`{"error":{"code","message"}}`）并返回解析后的 JSON。
async fn assert_error(
    response: Response,
    expected_status: StatusCode,
    expected_code: &str,
) -> serde_json::Value {
    assert_eq!(
        response.status(),
        expected_status,
        "错误响应状态码不符（期望 {expected_status} 错误 {expected_code}）"
    );
    assert_eq!(
        header(&response, "content-type"),
        Some("application/json"),
        "错误响应必须是 application/json"
    );
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], expected_code, "错误码不符：{body}");
    body
}

#[tokio::test]
async fn wasm_served_with_application_wasm_mime() {
    let fixtures = Fixtures::new("wasm-mime", true);
    let (router, _app) = router_app(&fixtures);

    let response = get(&router, "/assets/pkg/ffmpegfreeui_rs_ui_web_bg.wasm").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-type"),
        Some("application/wasm"),
        ".wasm 必须以 application/wasm 提供（WebAssembly.instantiateStreaming 依赖）"
    );
    assert_eq!(header(&response, "cache-control"), Some(IMMUTABLE));
    assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
    assert_eq!(
        header(&response, "content-encoding"),
        None,
        "未声明 Accept-Encoding: gzip 时不得返回压缩体"
    );
    assert_eq!(content_length(&response), Some(WASM_MODULE_BYTES.len()));
    assert_eq!(read_bytes(response).await.as_slice(), WASM_MODULE_BYTES);
}

#[tokio::test]
async fn js_html_mime_types() {
    let fixtures = Fixtures::new("mime-types", true);
    let assets = fixtures.static_dir.join("assets");
    let page_html = b"<p>TASK4-PAGE</p>\n";
    let module_mjs = b"export const answer = 42;\n";
    let data_json = b"{\"ok\":true}\n";
    let icon_png = b"\x89PNG\r\n\x1a\nTASK4-PNG";
    std::fs::write(assets.join("page.html"), page_html).expect("写测试 page.html 失败");
    std::fs::write(assets.join("module.mjs"), module_mjs).expect("写测试 module.mjs 失败");
    std::fs::write(assets.join("data.json"), data_json).expect("写测试 data.json 失败");
    std::fs::write(assets.join("icon.png"), icon_png).expect("写测试 icon.png 失败");
    let (router, _app) = router_app(&fixtures);

    let cases: [(&str, &str, &[u8]); 10] = [
        ("/", "text/html; charset=utf-8", INDEX_HTML.as_bytes()),
        (
            "/index.html",
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes(),
        ),
        ("/assets/page.html", "text/html; charset=utf-8", page_html),
        (
            "/assets/app.js",
            "text/javascript; charset=utf-8",
            APP_JS.as_bytes(),
        ),
        (
            "/assets/pkg/ffmpegfreeui_rs_ui_web.js",
            "text/javascript; charset=utf-8",
            WASM_MODULE_JS.as_bytes(),
        ),
        (
            "/assets/module.mjs",
            "text/javascript; charset=utf-8",
            module_mjs,
        ),
        (
            "/assets/style.css",
            "text/css; charset=utf-8",
            APP_CSS.as_bytes(),
        ),
        ("/assets/data.json", "application/json", data_json),
        ("/assets/icon.png", "image/png", icon_png),
        ("/favicon.ico", "image/x-icon", FAVICON),
    ];
    for (uri, expected_type, expected_body) in cases {
        let response = get(&router, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        assert_eq!(
            header(&response, "content-type"),
            Some(expected_type),
            "GET {uri} 的 Content-Type 不符"
        );
        assert_eq!(
            read_bytes(response).await.as_slice(),
            expected_body,
            "GET {uri} 的响应体不符"
        );
    }
}

#[tokio::test]
async fn hashed_assets_immutable_and_index_no_cache() {
    let fixtures = Fixtures::new("cache-policy", true);
    let hashed = "export const hashed = true;\n";
    std::fs::write(
        fixtures
            .static_dir
            .join("assets")
            .join("app-0123456789abcdef.js"),
        hashed,
    )
    .expect("写测试带哈希资产失败");
    let (router, _app) = router_app(&fixtures);

    // index（含 SPA 回退）每次重新验证：no-cache。
    for uri in ["/", "/index.html", "/queue"] {
        let response = get(&router, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        assert_eq!(
            header(&response, "cache-control"),
            Some(INDEX_CACHE),
            "GET {uri} 的 index 必须 no-cache"
        );
        assert_eq!(
            header(&response, "content-type"),
            Some("text/html; charset=utf-8"),
            "GET {uri} 的 index Content-Type 不符"
        );
    }

    // 内容哈希资产（含 wasm）长期 immutable 缓存。
    for uri in [
        "/assets/app.js",
        "/assets/app-0123456789abcdef.js",
        "/assets/pkg/ffmpegfreeui_rs_ui_web_bg.wasm",
    ] {
        let response = get(&router, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        assert_eq!(
            header(&response, "cache-control"),
            Some(IMMUTABLE),
            "GET {uri} 的哈希资产必须 immutable"
        );
    }
    let response = get(&router, "/assets/app-0123456789abcdef.js").await;
    assert_eq!(read_text(response).await, hashed);

    // favicon 与 index 同为短期验证（行为保持）。
    let response = get(&router, "/favicon.ico").await;
    assert_eq!(header(&response, "cache-control"), Some(INDEX_CACHE));

    // 静态 404 为错误信封：no-store，不得被缓存。
    let response = get(&router, "/assets/nonexistent-1234.js").await;
    assert_eq!(
        header(&response, "cache-control"),
        Some("no-store"),
        "静态 404 不应缓存"
    );
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
}

#[tokio::test]
async fn gzip_served_when_accepted_with_vary() {
    let fixtures = Fixtures::new("gzip-accepted", true);
    let (router, _app) = router_app(&fixtures);

    // JS：命中 app.js.gz 时原样返回预压缩体（不再压缩/不返回明文），Vary + 正确长度。
    let response = send_with_accept_encoding(&router, "/assets/app.js", "gzip").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-encoding"), Some("gzip"));
    assert_eq!(header(&response, "vary"), Some("Accept-Encoding"));
    assert_eq!(
        header(&response, "content-type"),
        Some("text/javascript; charset=utf-8"),
        "gzip 响应的 Content-Type 仍按逻辑文件（.js）判定，而非 .gz"
    );
    assert_eq!(header(&response, "cache-control"), Some(IMMUTABLE));
    assert_eq!(
        content_length(&response),
        Some(APP_JS_GZ.len()),
        "Content-Length 必须等于压缩体字节数"
    );
    let body = read_bytes(response).await;
    assert_eq!(body.as_slice(), APP_JS_GZ, "必须返回预压缩 .gz 的原始字节");
    assert_eq!(
        &body[..2],
        &[0x1f, 0x8b],
        "响应体必须是 gzip 魔数开头的压缩体"
    );
    assert_ne!(
        body.as_slice(),
        APP_JS.as_bytes(),
        "不得把明文当作 gzip 返回（也不是重复压缩）"
    );

    // WASM：协商串带质量值仍命中；Content-Type 保持 application/wasm。
    let response = send_with_accept_encoding(
        &router,
        "/assets/pkg/ffmpegfreeui_rs_ui_web_bg.wasm",
        "br, gzip;q=0.8",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-encoding"), Some("gzip"));
    assert_eq!(header(&response, "vary"), Some("Accept-Encoding"));
    assert_eq!(header(&response, "content-type"), Some("application/wasm"));
    assert_eq!(content_length(&response), Some(WASM_MODULE_BYTES_GZ.len()));
    assert_eq!(read_bytes(response).await.as_slice(), WASM_MODULE_BYTES_GZ);

    // index：也产出 index.html.gz；命中时压缩传输但缓存策略保持 no-cache。
    let response = send_with_accept_encoding(&router, "/index.html", "gzip").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-encoding"), Some("gzip"));
    assert_eq!(header(&response, "vary"), Some("Accept-Encoding"));
    assert_eq!(
        header(&response, "content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(header(&response, "cache-control"), Some(INDEX_CACHE));
    assert_eq!(
        content_length(&response),
        Some(INDEX_HTML_GZ.len()),
        "index gzip 的 Content-Length 必须等于压缩体字节数"
    );
    assert_eq!(read_bytes(response).await.as_slice(), INDEX_HTML_GZ);

    // SPA 回退（`/queue`）走同一 index 协商路径。
    let response = send_with_accept_encoding(&router, "/queue", "gzip").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-encoding"), Some("gzip"));
    assert_eq!(read_bytes(response).await.as_slice(), INDEX_HTML_GZ);

    // HEAD：头部与 GET 一致（含 gzip 长度/编码），但不返回响应体。
    let response = send(
        &router,
        Method::HEAD,
        "/assets/app.js",
        &[("accept-encoding", "gzip")],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-encoding"), Some("gzip"));
    assert_eq!(header(&response, "vary"), Some("Accept-Encoding"));
    assert_eq!(content_length(&response), Some(APP_JS_GZ.len()));
    assert!(
        read_bytes(response).await.is_empty(),
        "HEAD 的 gzip 响应不应有响应体"
    );
}

#[tokio::test]
async fn gzip_not_served_without_accept_encoding() {
    let fixtures = Fixtures::new("gzip-not-accepted", true);
    let (router, _app) = router_app(&fixtures);

    // 不带 Accept-Encoding：返回明文；因存在 .gz 变体仍声明 Vary 供缓存正确区分。
    for (uri, plain) in [
        ("/assets/app.js", APP_JS.as_bytes()),
        ("/index.html", INDEX_HTML.as_bytes()),
    ] {
        let response = get(&router, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        assert_eq!(
            header(&response, "content-encoding"),
            None,
            "未声明 gzip 时不得返回压缩体：{uri}"
        );
        assert_eq!(
            header(&response, "vary"),
            Some("Accept-Encoding"),
            "存在 .gz 变体时明文响应也应声明 Vary: Accept-Encoding：{uri}"
        );
        assert_eq!(content_length(&response), Some(plain.len()), "GET {uri}");
        assert_eq!(read_bytes(response).await.as_slice(), plain, "GET {uri}");
    }

    // 明确列出不支持 gzip 的客户端：同样得到明文。
    for coding in ["identity", "br", "deflate"] {
        let response = send_with_accept_encoding(&router, "/assets/app.js", coding).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header(&response, "content-encoding"),
            None,
            "Accept-Encoding: {coding} 不得返回 gzip"
        );
        assert_eq!(
            read_bytes(response).await.as_slice(),
            APP_JS.as_bytes(),
            "Accept-Encoding: {coding} 应返回明文"
        );
    }
}

#[tokio::test]
async fn gzip_ignored_when_missing_falls_back_to_plain() {
    let fixtures = Fixtures::new("gzip-missing", true);
    let (router, _app) = router_app(&fixtures);

    // style.css 没有 .css.gz 预压缩兄弟文件：接受 gzip 也回退到明文，不报错、不伪造压缩。
    let response = send_with_accept_encoding(&router, "/assets/style.css", "gzip").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "content-encoding"),
        None,
        "缺失 .gz 时不得声明 Content-Encoding: gzip"
    );
    assert_eq!(
        header(&response, "content-type"),
        Some("text/css; charset=utf-8")
    );
    assert_eq!(header(&response, "cache-control"), Some(IMMUTABLE));
    assert_eq!(content_length(&response), Some(APP_CSS.len()));
    assert_eq!(read_bytes(response).await.as_slice(), APP_CSS.as_bytes());

    // 明文与 .gz 均缺失：仍是 404 错误信封（不是 500，也不是 SPA 回退）。
    let response = send_with_accept_encoding(&router, "/assets/does-not-exist.js", "gzip").await;
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
}

#[tokio::test]
async fn gzip_negotiation_honors_quality_values_and_wildcard() {
    let fixtures = Fixtures::new("gzip-negotiation", true);
    let (router, _app) = router_app(&fixtures);

    let cases = [
        ("gzip;q=0", false),
        ("gzip; q=0.000", false),
        ("gzip;q=0, *", false),
        ("br, gzip;q=0.5", true),
        ("GZIP", true),
        ("*", true),
        ("deflate, gzip;q=0.001", true),
        ("identity", false),
    ];
    for (accept_encoding, expects_gzip) in cases {
        let response = send_with_accept_encoding(&router, "/assets/app.js", accept_encoding).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "Accept-Encoding: {accept_encoding}"
        );
        if expects_gzip {
            assert_eq!(
                header(&response, "content-encoding"),
                Some("gzip"),
                "Accept-Encoding: {accept_encoding} 应命中 .gz"
            );
            assert_eq!(header(&response, "vary"), Some("Accept-Encoding"));
            assert_eq!(content_length(&response), Some(APP_JS_GZ.len()));
            assert_eq!(
                read_bytes(response).await.as_slice(),
                APP_JS_GZ,
                "Accept-Encoding: {accept_encoding}"
            );
        } else {
            assert_eq!(
                header(&response, "content-encoding"),
                None,
                "Accept-Encoding: {accept_encoding} 不应命中 .gz"
            );
            assert_eq!(
                read_bytes(response).await.as_slice(),
                APP_JS.as_bytes(),
                "Accept-Encoding: {accept_encoding}"
            );
        }
    }
}

#[tokio::test]
async fn static_path_traversal_and_symlink_rejected() {
    let fixtures = Fixtures::new("traversal-task4", true);
    let secret = fixtures.root().join("secret.txt");
    std::fs::write(&secret, "TASK4-SECRET-OUTSIDE-STATIC").expect("写静态目录外秘密文件");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let assets = fixtures.static_dir.join("assets");
        symlink(&secret, assets.join("escape.js")).expect("创建越界文件符号链接");
        // 可选 `.gz` 兄弟文件越界：不得被当作压缩变体读取，只能回退静态根内明文。
        std::fs::write(assets.join("leak.js"), "console.log('TASK4-SAFE-PLAIN');\n")
            .expect("写静态根内明文");
        symlink(&secret, assets.join("leak.js.gz")).expect("创建越界 .gz 符号链接");
    }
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
        assert!(
            !read_text(response)
                .await
                .contains("TASK4-SECRET-OUTSIDE-STATIC"),
            "不得泄露静态目录外文件：{uri}"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let assets = fixtures.static_dir.join("assets");

        // 指向静态根外的文件符号链接：404，不泄露目标内容。
        let response = get(&router, "/assets/escape.js").await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "指向静态目录外的符号链接不得被提供"
        );
        assert!(
            !read_text(response)
                .await
                .contains("TASK4-SECRET-OUTSIDE-STATIC"),
            "不得泄露符号链接目标内容"
        );

        // `.gz` 兄弟文件越界：无论是否接受 gzip 都回退根内明文，绝不读取根外目标。
        let header_cases: [&[(&str, &str)]; 2] = [&[], &[("accept-encoding", "gzip")]];
        for headers in header_cases {
            let response = send(
                &router,
                Method::GET,
                "/assets/leak.js",
                headers,
                Body::empty(),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "越界 .gz 变体应被忽略并回退根内明文"
            );
            assert_eq!(
                header(&response, "content-encoding"),
                None,
                "越界 .gz 不得作为压缩变体返回"
            );
            let body = read_text(response).await;
            assert_eq!(body, "console.log('TASK4-SAFE-PLAIN');\n");
            assert!(
                !body.contains("TASK4-SECRET-OUTSIDE-STATIC"),
                "不得泄露越界 .gz 目标内容"
            );
        }

        // 目录符号链接（assets/escaped-dir → 静态根外目录）同样拒绝。
        let outside_dir = fixtures.root().join("outside-dir");
        std::fs::create_dir_all(&outside_dir).expect("创建静态根外目录");
        std::fs::write(outside_dir.join("secret.js"), "TASK4-SECRET-OUTSIDE-STATIC")
            .expect("写静态根外目录秘密文件");
        symlink(&outside_dir, assets.join("escaped-dir")).expect("创建越界目录符号链接");
        let response = get(&router, "/assets/escaped-dir/secret.js").await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "指向静态根外目录的符号链接不得被遍历"
        );
        assert!(
            !read_text(response)
                .await
                .contains("TASK4-SECRET-OUTSIDE-STATIC"),
            "不得泄露静态根外目录内容"
        );

        // assets 根自身外链：fail-closed 404，不得越界读取；index 仍可服务。
        let outside_assets = fixtures.root().join("outside-assets");
        std::fs::create_dir_all(&outside_assets).expect("创建静态根外 assets 目录");
        std::fs::write(
            outside_assets.join("secret.js"),
            "console.log('TASK4-OUTSIDE-ASSETS');\n",
        )
        .expect("写静态根外 assets 文件");
        std::fs::remove_dir_all(&assets).expect("移除测试 assets 目录");
        symlink(&outside_assets, &assets).expect("创建越界 assets 根符号链接");
        let response = get(&router, "/assets/secret.js").await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "assets 根外链必须 fail-closed 为 404"
        );
        assert!(
            !read_text(response).await.contains("TASK4-OUTSIDE-ASSETS"),
            "不得读取静态根外 assets 目录内容"
        );
        let response = get(&router, "/").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_text(response).await, INDEX_HTML);
    }
}

#[tokio::test]
async fn missing_static_503_but_healthz_works() {
    let fixtures = Fixtures::new("missing-static-task4", false);
    assert!(!fixtures.static_dir.exists(), "测试前提：静态目录不存在");
    let (router, _app) = router_app(&fixtures);

    for uri in ["/", "/index.html", "/queue", "/assets/app.js"] {
        let response = get(&router, uri).await;
        let body = assert_error(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
        )
        .await;
        assert!(
            !body.to_string().contains("TEST-INDEX-BODY"),
            "静态目录缺失时不得回退/伪造 index：{uri}"
        );
    }

    // API 仍可用：/healthz 与受保护 API 的 JSON 错误信封不受静态缺失影响。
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
async fn unknown_api_not_spa() {
    let fixtures = Fixtures::new("unknown-api-task4", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;

    // 未知/编码/非规范 API 与 healthz 命名空间一律 JSON 404，不得回退 SPA index。
    for uri in [
        "/api",
        "/api/",
        "/api/v1/unknown",
        "/api/v1/unknown.js",
        "/api/v1/unknown/nested",
        "/api/v1",
        "/api/v2/thing",
        "/healthz/extra",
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
            "未知/编码 API 路径不得回退 SPA index：{uri}"
        );
    }

    // 非 GET 的未知 API：JSON 404（不是 405/SPA）。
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
    let body = assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
    assert!(!body.to_string().contains("TEST-INDEX-BODY"));

    // 非 API 的无扩展名路径仍回退 SPA index。
    for uri in [
        "/queue",
        "/queue/abc",
        "/presets",
        "/settings/queue",
        "/param/overview",
    ] {
        let response = get(&router, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        assert_eq!(read_text(response).await, INDEX_HTML, "GET {uri}");
    }
}

/// 检查 HTML 标签中的内联事件属性（`onclick=`、`onerror=` 等）。
fn assert_no_event_handler_attributes(html_lower: &str, label: &str) {
    let mut rest = html_lower;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('>') else {
            break;
        };
        let tag = &after[..close];
        if !tag.starts_with('/') && !tag.starts_with('!') {
            for token in tag.split_whitespace() {
                let name = token.split('=').next().unwrap_or("");
                if name.len() > 2
                    && name.starts_with("on")
                    && name.as_bytes()[2..]
                        .iter()
                        .all(|byte| byte.is_ascii_alphabetic())
                {
                    panic!("{label}: 禁止内联事件属性 {name}=：<{tag}>");
                }
            }
        }
        rest = &after[close + 1..];
    }
}

/// 断言 index 无内联 `<script>`（所有脚本必须外链 `src` 且标签体为空）、无 `on*=` 事件属性、
/// 无 `javascript:` URL、无 http(s) 第三方资源。
fn assert_no_inline_scripts(html: &str, label: &str) {
    let lower = html.to_ascii_lowercase();
    assert!(
        !lower.contains("javascript:"),
        "{label}: 禁止 javascript: URL"
    );
    assert!(
        !lower.contains("http://") && !lower.contains("https://"),
        "{label}: index 不得引用 http(s) 第三方资源"
    );
    assert_no_event_handler_attributes(&lower, label);

    let mut rest = lower.as_str();
    let mut scripts = 0usize;
    while let Some(open) = rest.find("<script") {
        let after = &rest[open + "<script".len()..];
        let Some(tag_end) = after.find('>') else {
            panic!("{label}: <script> 标签未闭合");
        };
        let tag = &after[..tag_end];
        scripts += 1;
        assert!(
            tag.contains("src="),
            "{label}: <script> 必须外链 src，禁止内联脚本：<script{tag}>"
        );
        let body_and_rest = &after[tag_end + 1..];
        let Some(close) = body_and_rest.find("</script>") else {
            panic!("{label}: <script> 缺少 </script>");
        };
        let inline = &body_and_rest[..close];
        assert!(
            inline.trim().is_empty(),
            "{label}: <script> 标签体不得包含内联脚本：{inline}"
        );
        rest = &body_and_rest[close + "</script>".len()..];
    }
    assert!(scripts >= 1, "{label}: index 应至少包含一个外链 <script>");
}

#[tokio::test]
async fn no_inline_scripts_in_index() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let template_path = repo_root.join("crates/ui-web/web/index.html");
    let template = std::fs::read_to_string(&template_path)
        .unwrap_or_else(|error| panic!("读取 {} 失败：{error}", template_path.display()));
    assert_no_inline_scripts(&template, "crates/ui-web/web/index.html");

    // 真实产物若已在本地构建则一并断言（CI 的 cargo test 不要求先构建 wasm；
    // 产物门禁由 scripts/verify-webui-dist.sh 负责）。
    for dist in ["web/dist/index.html", "web/dist-e2e/index.html"] {
        let path = repo_root.join(dist);
        if path.is_file() {
            let html = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("读取 {} 失败：{error}", path.display()));
            assert_no_inline_scripts(&html, dist);
        }
    }

    // 服务端实际提供的 index（夹具）同样只能有外链脚本、无事件属性。
    let fixtures = Fixtures::new("no-inline-index", true);
    let (router, _app) = router_app(&fixtures);
    let served = read_text(get(&router, "/").await).await;
    assert_no_inline_scripts(&served, "served /");
}
