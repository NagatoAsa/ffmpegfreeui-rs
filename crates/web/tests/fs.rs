//! 文件浏览集成测试（`GET /fs/roots`、`GET /fs/list?path=`）。
//!
//! - 全部路由测试使用密码认证模式完整装配（`password_router_app` /
//!   `bootstrap_with_media_roots_and_auth`），经真实 `require_session`/`require_csrf`
//!   中间件与 `build_router` 完整路由；
//! - 媒体根、数据目录均在测试临时目录内；不读写真实数据目录或 `/media`；
//! - 响应形状与错误信封按契约口径：
//!   - `/fs/roots` → `{roots:[string]}`（配置顺序、canonical）；
//!   - `/fs/list` 省略 `path` → 仅 `{entries}`（根条目，无 `path`）；
//!     带 `path` → `{path, entries}`（`path` 为 canonical 目录，条目由 `MediaRoots::list` 给出）；
//!   - 根外（含根外/悬空符号链接、根外不存在路径）→ 400 `path_outside_root`（同体，不泄露
//!     根外存在性）；`..`/相对/文件路径 → 400 `invalid_path`；根内缺失 → 404 `not_found`。

mod support;

use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::auth::{AuthService, SESSION_COOKIE_NAME};
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use support::*;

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

fn canonical_text(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|error| panic!("规范化 {} 失败：{error}", path.display()))
        .to_string_lossy()
        .into_owned()
}

fn list_uri(path: &Path) -> String {
    format!(
        "/api/v1/fs/list?path={}",
        encode_query_value(&path.to_string_lossy())
    )
}

async fn get_authed(
    router: &Router,
    session: &SessionCookie,
    uri: &str,
) -> axum::response::Response {
    send_authed(
        router,
        session,
        Method::GET,
        uri,
        "127.0.0.1",
        None,
        None,
        Body::empty(),
    )
    .await
}

/// 多媒体根测试夹具：密码认证模式、显式注入配置顺序的媒体根。
struct MultiRootApp {
    router: Router,
    state: Arc<AppState>,
    _lock: DataDirLock,
}

impl Drop for MultiRootApp {
    fn drop(&mut self) {
        self.state.cancel_background_services();
        let _ = self.state.shutdown_runtime();
    }
}

fn multi_root_app(fixtures: &Fixtures, roots: Vec<std::path::PathBuf>) -> MultiRootApp {
    let mut config = fixtures.config();
    config.no_auth = false;
    let bootstrap =
        AppState::bootstrap_with_media_roots_and_auth(config, Some(roots), |config, data| {
            AuthService::with_password(config, data, TEST_PASSWORD, fast_argon2_params())
        })
        .expect("启动多根测试 AppState 失败");
    let state = bootstrap.state;
    let router = build_router(Arc::clone(&state));
    MultiRootApp {
        router,
        state,
        _lock: bootstrap.lock,
    }
}

#[tokio::test]
async fn fs_roots_returns_configured_roots() {
    let fixtures = Fixtures::new("fs-roots", true);
    let second = fixtures.root().join("media-two");
    fs::create_dir_all(&second).expect("创建第二媒体根");
    // 传入带 `.` 组件的非 canonical 根路径：响应必须是 canonical 路径且保留配置顺序。
    let first_configured = fixtures.media.join(".");
    let app = multi_root_app(&fixtures, vec![first_configured, second.clone()]);
    let session = login_password_ok(&app.router, TEST_PASSWORD, peer()).await;

    let response = get_authed(&app.router, &session, "/api/v1/fs/roots").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("application/json"));
    assert_eq!(header(&response, "cache-control"), Some("no-store"));
    assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
    let body = read_json(response).await;
    assert_eq!(
        body,
        json!({"roots": [canonical_text(&fixtures.media), canonical_text(&second)]}),
        "应按配置顺序返回 canonical 媒体根"
    );
    assert!(
        body.get("entries").is_none(),
        "roots 响应不得夹带 entries：{body}"
    );
}

#[tokio::test]
async fn fs_list_without_path_returns_roots() {
    let fixtures = Fixtures::new("fs-list-roots", true);
    fs::create_dir_all(fixtures.media.join("sub")).expect("创建子目录");
    fs::write(fixtures.media.join("clip.mp4"), b"x").expect("写测试文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // 省略 path：仅返回 `{entries}`，entries 为媒体根条目（不返回 `path`）。
    let response = get_authed(&router, &session, "/api/v1/fs/list").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert!(
        body.get("path").is_none(),
        "省略 path 时响应不得包含 path：{body}"
    );
    let entries = body["entries"].as_array().expect("entries 应为数组");
    assert_eq!(entries.len(), 1, "仅配置一个媒体根：{body}");
    let root = &entries[0];
    assert_eq!(root["name"], "media");
    assert_eq!(root["path"], canonical_text(&fixtures.media));
    assert_eq!(root["kind"], "dir");
    assert_eq!(root["is_media"], false);
    assert!(root.get("size").is_none(), "根目录不返回 size：{root}");
    assert!(
        root.get("modified_unix_ms").is_some(),
        "根应带修改时间：{root}"
    );

    // 带 path：返回 canonical 目录路径与条目（目录优先排序由 service `MediaRoots::list` 给出）。
    let response = get_authed(&router, &session, &list_uri(&fixtures.media)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["path"], canonical_text(&fixtures.media));
    let names: Vec<&str> = body["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, ["sub", "clip.mp4"]);
}

#[tokio::test]
async fn fs_list_marks_media_files_and_sorts_dirs_first() {
    let fixtures = Fixtures::new("fs-list-sort", true);
    for directory in ["Gamma", "alpha", "Beta"] {
        fs::create_dir_all(fixtures.media.join(directory)).expect("创建测试目录");
    }
    let files: [(&str, &[u8]); 6] = [
        ("Zed.mp4", b"zz"),
        ("apple.txt", b"a"),
        ("Banana.txt", b"bb"),
        ("clip.MKV", b"mkv"),
        ("readme.md", b"md"),
        ("noext", b""),
    ];
    for (name, bytes) in files {
        fs::write(fixtures.media.join(name), bytes).expect("写测试文件");
    }
    fs::write(fixtures.media.join("alpha/nested.flac"), b"flac").expect("写子目录文件");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    let response = get_authed(&router, &session, &list_uri(&fixtures.media)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    let root = canonical_text(&fixtures.media);
    assert_eq!(body["path"], root);
    let entries = body["entries"].as_array().expect("entries");
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    assert_eq!(
        names,
        [
            "alpha",
            "Beta",
            "Gamma",
            "apple.txt",
            "Banana.txt",
            "clip.MKV",
            "noext",
            "readme.md",
            "Zed.mp4"
        ],
        "目录优先，再按小写名称、再按原名称排序"
    );

    let by_name = |name: &str| -> &Value {
        entries
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("缺少条目 {name}"))
    };
    for directory in ["alpha", "Beta", "Gamma"] {
        let entry = by_name(directory);
        assert_eq!(entry["kind"], "dir", "{directory}");
        assert_eq!(entry["is_media"], false, "{directory}");
        assert!(entry.get("size").is_none(), "目录不返回 size：{entry}");
        assert!(
            entry.get("modified_unix_ms").is_some(),
            "目录应带修改时间：{entry}"
        );
    }
    for (name, size, is_media) in [
        ("Zed.mp4", 2_u64, true),
        ("clip.MKV", 3, true),
        ("apple.txt", 1, false),
        ("Banana.txt", 2, false),
        ("readme.md", 2, false),
        ("noext", 0, false),
    ] {
        let entry = by_name(name);
        assert_eq!(entry["kind"], "file", "{name}");
        assert_eq!(entry["is_media"], is_media, "{name} 的媒体标记");
        assert_eq!(entry["size"], size, "{name} 的大小");
        assert!(
            entry.get("modified_unix_ms").is_some(),
            "{name} 应带修改时间：{entry}"
        );
        let expected_path = Path::new(&root).join(name);
        assert_eq!(
            entry["path"],
            expected_path.to_string_lossy().into_owned(),
            "{name} 的路径"
        );
    }

    // 子目录：只列本身内容，path 为子目录 canonical 路径。
    let alpha = fixtures.media.join("alpha");
    let response = get_authed(&router, &session, &list_uri(&alpha)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["path"], canonical_text(&alpha));
    let entries = body["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "nested.flac");
    assert_eq!(entries[0]["kind"], "file");
    assert_eq!(entries[0]["is_media"], true);
    assert_eq!(entries[0]["size"], 4);
}

#[tokio::test]
async fn fs_list_rejects_outside_dotdot_and_symlink_escape() {
    let fixtures = Fixtures::new("fs-list-escape", true);
    let outside = fixtures.root().join("outside");
    fs::create_dir_all(&outside).expect("创建根外目录");
    fs::write(outside.join("secret.mp4"), b"secret").expect("写根外文件");
    fs::create_dir_all(fixtures.media.join("sub")).expect("创建根内子目录");
    let (router, _guard) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;

    // 根外已存在目录 → 400 path_outside_root（不列出/不泄露根外内容）。
    let existing_outside = get_authed(&router, &session, &list_uri(&outside)).await;
    assert_eq!(existing_outside.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        header(&existing_outside, "content-type"),
        Some("application/json")
    );
    let existing_body = read_json(existing_outside).await;
    assert_eq!(
        existing_body["error"]["code"], "path_outside_root",
        "{existing_body}"
    );
    assert!(
        !existing_body.to_string().contains("secret"),
        "错误体不得包含根外内容：{existing_body}"
    );

    // 根外不存在目录 → 与已存在根外完全相同的 400 响应（不泄露根外存在性）。
    let missing_outside = fixtures.root().join("no-such-outside");
    let response = get_authed(&router, &session, &list_uri(&missing_outside)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let missing_outside_body = read_json(response).await;
    assert_eq!(
        missing_outside_body, existing_body,
        "根外存在/不存在路径应返回相同错误体"
    );

    // 根内不存在目录 → 404 not_found（与根外 400 明显区分）。
    let missing_inside = fixtures.media.join("missing-dir");
    let response = get_authed(&router, &session, &list_uri(&missing_inside)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], "not_found", "{body}");

    // `..` 遍历：根外与根内（即使最终仍落在根内）一律 400 invalid_path。
    for dotdot in [
        fixtures.media.join("..").join("outside"),
        fixtures.media.join("sub").join(".."),
        fixtures.media.join(".."),
    ] {
        let response = get_authed(&router, &session, &list_uri(&dotdot)).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{}",
            dotdot.display()
        );
        let body = read_json(response).await;
        assert_eq!(body["error"]["code"], "invalid_path", "{body}");
    }

    // 相对路径、空 path 与文件路径（非目录）→ 400 invalid_path，不列出文件。
    fs::write(fixtures.media.join("plain.txt"), b"x").expect("写根内文件");
    let plain_uri = list_uri(&fixtures.media.join("plain.txt"));
    for uri in [
        "/api/v1/fs/list?path=media",
        "/api/v1/fs/list?path=",
        plain_uri.as_str(),
    ] {
        let response = get_authed(&router, &session, uri).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        let body = read_json(response).await;
        assert_eq!(body["error"]["code"], "invalid_path", "{uri}: {body}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // 根内符号链接指向根外目录 → 400 path_outside_root，不列出外部内容。
        let escape = fixtures.media.join("escape");
        symlink(&outside, &escape).expect("创建逃逸符号链接");
        let response = get_authed(&router, &session, &list_uri(&escape)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = read_json(response).await;
        assert_eq!(body["error"]["code"], "path_outside_root", "{body}");
        assert_eq!(
            body, existing_body,
            "符号链接逃逸应与根外路径同体（不泄露）"
        );

        // 悬空符号链接（目标在根外且不存在）→ 同样 400 path_outside_root。
        let dangling = fixtures.media.join("dangling");
        symlink(outside.join("missing-dir"), &dangling).expect("创建悬空符号链接");
        let response = get_authed(&router, &session, &list_uri(&dangling)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(read_json(response).await, existing_body);

        // 根内符号链接指向根内目录：允许列举，响应 path 为 canonical 目标。
        let alias = fixtures.media.join("alias");
        symlink(fixtures.media.join("sub"), &alias).expect("创建根内符号链接");
        fs::write(fixtures.media.join("sub/inside.mp4"), b"in").expect("写根内文件");
        let response = get_authed(&router, &session, &list_uri(&alias)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_json(response).await;
        assert_eq!(body["path"], canonical_text(&fixtures.media.join("sub")));
        let entries = body["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "inside.mp4");
        assert_eq!(entries[0]["is_media"], true);

        // 列举媒体根时同样不暴露逃逸/悬空符号链接（根内符号链接按链接名保留）。
        let response = get_authed(&router, &session, &list_uri(&fixtures.media)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_json(response).await;
        let names: Vec<&str> = body["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry["name"].as_str().expect("name"))
            .collect();
        assert!(
            !names.contains(&"escape"),
            "逃逸符号链接不得列出：{names:?}"
        );
        assert!(
            !names.contains(&"dangling"),
            "悬空符号链接不得列出：{names:?}"
        );
        assert!(names.contains(&"alias"), "根内符号链接应保留：{names:?}");
        assert!(names.contains(&"plain.txt"));
    }
}

#[tokio::test]
async fn fs_list_requires_auth() {
    let fixtures = Fixtures::new("fs-auth", true);
    fs::write(fixtures.media.join("clip.mp4"), b"x").expect("写测试文件");
    let (router, _guard) = password_router_app(&fixtures);
    let media_uri = list_uri(&fixtures.media);
    let protected_uris = ["/api/v1/fs/roots", "/api/v1/fs/list", media_uri.as_str()];

    // 未带会话 → 401 unauthenticated（/fs/roots 与 /fs/list）。
    for uri in protected_uris {
        let response = get(&router, uri).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(
            header(&response, "content-type"),
            Some("application/json"),
            "{uri}"
        );
        assert_eq!(
            header(&response, "cache-control"),
            Some("no-store"),
            "{uri}"
        );
        let body = read_json(response).await;
        assert_eq!(body["error"]["code"], "unauthenticated", "{uri}: {body}");
        assert!(
            body.get("entries").is_none(),
            "401 不得返回目录条目：{body}"
        );
    }

    // 伪造会话 Cookie → 401。
    let forged = format!("{SESSION_COOKIE_NAME}=forged-session");
    let response = send(
        &router,
        Method::GET,
        "/api/v1/fs/roots",
        &[("cookie", forged.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        read_json(response).await["error"]["code"],
        "unauthenticated"
    );

    // 有效会话的 GET 无需 CSRF → 200（会话覆盖 + CSRF 不适用于 GET）。
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    for uri in protected_uris {
        let response = get_authed(&router, &session, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
    }

    // 登出后旧会话失效 → 401。
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "127.0.0.1",
        None,
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = get_authed(&router, &session, "/api/v1/fs/roots").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
