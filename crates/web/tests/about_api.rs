//! 关于 API 集成测试（`GET /api/v1/about`）。
//!
//! - 200 返回 `{product_name, subtitle: PRODUCT_SUBTITLE_WEB, version: core::VERSION}`；
//! - `ffmpeg` 为可选 `{major, legacy}`（无 `path`）；主功能解析路径不存在/不可探测时
//!   省略该键，不阻塞、不报错；
//! - 全部需会话（未认证 401；登录后 200）。

mod support;

use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::VERSION;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegComponent;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_service::api::PRODUCT_SUBTITLE_WEB;
use serde_json::{Value, json};
use support::*;

const HOST: &str = "example.test";
const PRODUCT_NAME: &str = "ffmpegfreeui-rs";

fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建测试目录失败");
    }
    fs::write(path, content).expect("写测试文件失败");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path).expect("读取元数据失败").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("设置可执行权限失败");
    }
}

/// 假 ffmpeg：`-version/-encoders/-filters/-hwaccels/-formats` 输出最小可解析结果。
fn fake_ffmpeg_script(version: &str) -> String {
    format!(
        r#"#!/bin/sh
case "$*" in
  *-version*) echo "ffmpeg version {version} Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n' ;;
  *-filters*) printf 'Filters:\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\n' ;;
  *-formats*) printf 'Formats:\n' ;;
  *) exit 0 ;;
esac
"#
    )
}

/// 写入设置：主功能指向给定工具目录（目录可为不存在；用于验证缺失时省略 ffmpeg）。
fn write_ffmpeg_settings(fixtures: &Fixtures, dir: &Path, version: Option<&str>) {
    if let Some(version) = version {
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            &fake_ffmpeg_script(version),
        );
    }
    let dir_text = dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&dir_text));
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    let text = settings.to_json_pretty().expect("序列化设置失败");
    fs::write(&paths.settings_file, text).expect("写设置文件失败");
}

async fn authed_get(router: &axum::Router, session: &SessionCookie, uri: &str) -> Response {
    send_authed(
        router,
        session,
        Method::GET,
        uri,
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await
}

async fn expect_error(
    response: Response,
    expected_status: StatusCode,
    expected_code: &str,
) -> Value {
    assert_eq!(
        response.status(),
        expected_status,
        "HTTP 状态码不符（期望 {expected_status}）"
    );
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], expected_code, "错误响应体：{body}");
    let message = body["error"]["message"]
        .as_str()
        .expect("错误消息应为字符串");
    assert!(!message.is_empty(), "错误消息不得为空：{body}");
    body
}

#[tokio::test]
async fn about_returns_web_subtitle_and_version() {
    let fixtures = Fixtures::new("about-ok", true);
    let tool_dir = fixtures.root().join("fake-tools");
    write_ffmpeg_settings(&fixtures, &tool_dir, Some("9.0.0"));
    let (router, _app) = router_app(&fixtures);

    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/about").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(
        body,
        json!({
            "product_name": PRODUCT_NAME,
            "subtitle": PRODUCT_SUBTITLE_WEB,
            "version": VERSION,
            "ffmpeg": {"major": 9, "legacy": false}
        }),
        "AboutDto 必须使用 Web 副标题、core::VERSION 与可选 {{major, legacy}}（无 path）"
    );
    let subtitle = body["subtitle"].as_str().expect("subtitle 字符串");
    assert_eq!(subtitle, "FFmpeg 图形界面（WebUI）");
    assert!(subtitle.contains("WebUI"));
    assert!(
        !subtitle.contains("egui"),
        "Web 副标题不得含 egui：{subtitle}"
    );
    let ffmpeg = body["ffmpeg"].as_object().expect("ffmpeg 对象");
    assert!(!ffmpeg.contains_key("path"), "ffmpeg 对象不得包含 path");
}

#[tokio::test]
async fn about_reports_legacy_ffmpeg() {
    let fixtures = Fixtures::new("about-legacy", true);
    let tool_dir = fixtures.root().join("fake-tools");
    write_ffmpeg_settings(&fixtures, &tool_dir, Some("7.1.2"));
    let (router, _app) = router_app(&fixtures);

    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/about").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["product_name"], PRODUCT_NAME);
    assert_eq!(body["subtitle"], PRODUCT_SUBTITLE_WEB);
    assert_eq!(body["version"], VERSION);
    assert_eq!(
        body["ffmpeg"],
        json!({"major": 7, "legacy": true}),
        "FFmpeg 主版本 < 8 必须标记 legacy：{body}"
    );
}

#[tokio::test]
async fn about_omits_ffmpeg_when_primary_path_missing() {
    let fixtures = Fixtures::new("about-missing", true);
    // 指向不存在的目录：解析路径不存在 → 不探测、不扫描，ffmpeg 键省略。
    let missing_dir = fixtures.root().join("no-such-ffmpeg-tools");
    write_ffmpeg_settings(&fixtures, &missing_dir, None);
    let (router, _app) = router_app(&fixtures);

    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/about").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["product_name"], PRODUCT_NAME);
    assert_eq!(body["subtitle"], PRODUCT_SUBTITLE_WEB);
    assert_eq!(body["version"], VERSION);
    assert!(
        body.get("ffmpeg").is_none_or(Value::is_null),
        "FFmpeg 缺失时 ffmpeg 应省略或为 null：{body}"
    );
}

#[tokio::test]
async fn about_omits_ffmpeg_when_probe_fails() {
    let fixtures = Fixtures::new("about-probe-fail", true);
    let tool_dir = fixtures.root().join("bad-tools");
    write_executable(
        &tool_dir.join(FfmpegComponent::Ffmpeg.file_name()),
        "#!/bin/sh\nexit 1\n",
    );
    write_ffmpeg_settings(&fixtures, &tool_dir, None);
    let (router, _app) = router_app(&fixtures);

    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/about").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["product_name"], PRODUCT_NAME);
    assert_eq!(body["subtitle"], PRODUCT_SUBTITLE_WEB);
    assert_eq!(body["version"], VERSION);
    assert!(
        body.get("ffmpeg").is_none_or(Value::is_null),
        "探测失败时 ffmpeg 应省略或为 null（不返回 500）：{body}"
    );
}

#[tokio::test]
async fn about_requires_auth() {
    let fixtures = Fixtures::new("about-auth", true);
    let (router, _app) = password_router_app(&fixtures);

    let response = get(&router, "/api/v1/about").await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;

    // 登录后可访问（避免“路由缺失同样 401”的假阳性）。
    let session = login_password_ok(&router, TEST_PASSWORD, IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let response = authed_get(&router, &session, "/api/v1/about").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["product_name"], PRODUCT_NAME);
    assert_eq!(body["subtitle"], PRODUCT_SUBTITLE_WEB);
    assert_eq!(body["version"], VERSION);
}
