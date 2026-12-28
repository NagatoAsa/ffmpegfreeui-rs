//! 工具 API 集成测试（`/api/v1/tools/*`；探测/能力/六工具 plan/run/认证/CSRF）。
//!
//! - `GET /tools/capabilities`：返回冻结的 `ToolCapabilitiesDto` 字段（不含 `feature`）或
//!   503 `service_unavailable` 明确错误；
//! - `POST /tools/probe`：路径必须媒体根内普通文件；越界 400 `path_outside_root`、缺失
//!   400 `invalid_path`；成功返回 core `MediaInfo`；
//! - `POST /tools/{tool}/plan`：六工具规划命令来自 core 构建器；输入/输出路径媒体根校验
//!   失败 400（`invalid_path`/`path_outside_root`/`output_out_of_root`）；纯规划不写文件、
//!   不入队；
//! - `POST /tools/{tool}/run`：concat/mux/whisper 入队返回 `{kind:"task", task_id}`；
//!   extract/bitrate/quality 启动后台运行返回 `{kind:"run", run_id}`；
//! - 所有写路由需 CSRF+Origin，所有路由需会话认证。

mod support;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::{FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::probe::{MediaInfo, StreamInfo};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_core::tools::bitrate::sample_packets_command;
use ffmpegfreeui_rs_core::tools::concat::build_concat_command;
use ffmpegfreeui_rs_core::tools::extract::{ExtractTarget, build_extract_command};
use ffmpegfreeui_rs_core::tools::mux::{MuxDefaults, MuxInput, MuxStreamRef, build_mux_command};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCandidate, QualityJob, QualityMetric, VmafPool, plan_jobs,
};
use ffmpegfreeui_rs_core::tools::whisper::{WhisperFormat, WhisperOptions, build_whisper_command};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 探测/媒体 fixture（core 测试固定 JSON）。
const MEDIA_FIXTURE: &str = include_str!("../../core/tests/fixtures/probe_media_info.json");
/// 质量规划 fixture（参考/对比媒体信息均用同一视频流）。
const QUALITY_FIXTURE: &str = include_str!("../../core/tests/fixtures/tools_quality_media.json");

/// 能力探针假脚本：输出可解析的 `-version/-encoders/-filters/-hwaccels/-formats`，
/// 含 `whisper` 与 `libvmaf`/`libvmaf_cuda` 滤镜，供能力/Whisper 规划与 VMAF 扫描使用。
const CAPABILITY_FFMPEG: &str = r#"#!/bin/sh
case "$*" in
  *-version*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... zlib zlib wrapper\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... whisper A->A Whisper\n ... libvmaf VV->V VMAF\n ... libvmaf_cuda VV->V CUDA VMAF\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\nvaapi\n' ;;
  *-formats*) printf 'Formats:\n DE matroska\n' ;;
  *) exit 0 ;;
esac
"#;

struct StateApp {
    state: Arc<AppState>,
    _lock: DataDirLock,
}

impl Drop for StateApp {
    fn drop(&mut self) {
        self.state.cancel_background_services();
        let _ = self.state.shutdown_runtime();
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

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

/// 假 ffprobe：忽略参数，输出固定的 MediaInfo JSON（`probe_media_info.json`）。
fn fixture_ffprobe_script() -> String {
    format!("#!/bin/sh\ncat <<'__FFPROBE_JSON__'\n{MEDIA_FIXTURE}\n__FFPROBE_JSON__\n")
}

/// 假 ffprobe：逐字 `cat` fixture 文件（raw stdout 等于 fixture 原文）。
fn fixture_cat_ffprobe_script() -> String {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/fixtures/probe_media_info.json");
    format!("#!/bin/sh\ncat '{}'\n", fixture.display())
}

/// 写入含能力探针 ffmpeg 与 fixture ffprobe 的测试工具目录。
fn write_capability_tools(dir: &Path) {
    write_executable(
        &dir.join(FfmpegComponent::Ffmpeg.file_name()),
        CAPABILITY_FFMPEG,
    );
    write_executable(
        &dir.join(FfmpegComponent::Ffprobe.file_name()),
        &fixture_ffprobe_script(),
    );
}

/// 默认测试设置：主功能指向假工具目录（避免真实 ffmpeg 探测）；队列自动开始关闭
/// （工具入队测试只验证任务创建，不启动真实子进程）。
fn write_test_settings(fixtures: &Fixtures, configure: impl FnOnce(&Fixtures, &mut Settings)) {
    let tool_dir = fixtures.root().join("fake-tools");
    write_capability_tools(&tool_dir);
    let mut settings = Settings::default();
    settings.queue.auto_start = false;
    let tool_text = path_text(&tool_dir);
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&tool_text));
    configure(fixtures, &mut settings);
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    fs::write(
        &paths.settings_file,
        settings.to_json_pretty().expect("序列化设置失败"),
    )
    .expect("写设置文件失败");
}

/// 启动完整生产装配（自定义工具路径设置）；返回路由与可观察状态。
fn state_router_with(
    fixtures: &Fixtures,
    configure: impl FnOnce(&Fixtures, &mut Settings),
) -> (Router, StateApp) {
    write_test_settings(fixtures, configure);
    let bootstrap =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]))
            .expect("启动测试 AppState 失败");
    let state = bootstrap.state;
    let app = StateApp {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), app)
}

fn state_router(fixtures: &Fixtures) -> (Router, StateApp) {
    state_router_with(fixtures, |_, _| {})
}

/// 在媒体根内写一个普通文件（内容仅需存在；核心校验只要求 is_file）。
fn write_media(fixtures: &Fixtures, name: &str) -> PathBuf {
    let path = fixtures.media.join(name);
    fs::write(&path, b"dummy-media").expect("写测试媒体文件失败");
    path
}

async fn authed_get(router: &Router, session: &SessionCookie, uri: &str) -> Response {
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

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: &Value,
) -> Response {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone())
        .header("content-type", "application/json");
    router
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_string()))
                .expect("构造测试请求失败"),
        )
        .await
        .expect("路由服务返回错误")
}

async fn authed_delete(router: &Router, session: &SessionCookie, uri: &str) -> Response {
    let builder = Request::builder()
        .method(Method::DELETE)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone());
    router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

async fn ok_json(response: Response) -> Value {
    let status = response.status();
    let body = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "响应应成功：{body}");
    body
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

fn argv_strings(command: &Value) -> Vec<String> {
    command["argv"]
        .as_array()
        .unwrap_or_else(|| panic!("命令缺少 argv 数组：{command}"))
        .iter()
        .map(|value| value.as_str().expect("argv 项应为字符串").to_owned())
        .collect()
}

/// 递归收集目录下的文件列表（目录不存在返回空；排序便于比较）。
fn list_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

// ---------------------------------------------------------------------------
// 能力 / 探测
// ---------------------------------------------------------------------------

#[tokio::test]
async fn capabilities_returns_contract_fields_or_error() {
    let fixtures = Fixtures::new("tools-capabilities", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/tools/capabilities").await;
    let status = response.status();
    let body = read_json(response).await;
    if status == StatusCode::OK {
        let object = body.as_object().expect("能力响应应为 JSON 对象");
        for key in [
            "ffmpeg",
            "version",
            "encoders",
            "filters",
            "hwaccels",
            "formats",
            "vmaf_models",
            "vmaf_hdr",
            "vmaf_cuda",
        ] {
            assert!(object.contains_key(key), "缺少契约字段 {key}：{body}");
        }
        assert!(
            !object.contains_key("feature"),
            "ToolCapabilitiesDto 不应输出 feature：{body}"
        );
        let tool_dir = fixtures.root().join("fake-tools");
        assert_eq!(
            body["ffmpeg"],
            path_text(&tool_dir.join(FfmpegComponent::Ffmpeg.file_name()))
        );
        assert!(
            body["version"]
                .as_str()
                .is_some_and(|version| version.contains("9.0.0")),
            "version 应包含版本：{body}"
        );
        let array = |key: &str| body[key].as_array().expect("能力列表应为数组");
        assert!(array("encoders").iter().any(|value| value == "libx264"));
        assert!(array("filters").iter().any(|value| value == "whisper"));
        assert!(array("filters").iter().any(|value| value == "libvmaf_cuda"));
        assert!(array("hwaccels").iter().any(|value| value == "vaapi"));
        assert!(array("formats").iter().any(|value| value == "matroska"));
        assert!(array("vmaf_models").is_empty());
        assert_eq!(body["vmaf_hdr"], true);
        assert_eq!(body["vmaf_cuda"], true);
    } else {
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "非 200 时仅允许 503 明确错误：{body}"
        );
        assert_eq!(body["error"]["code"], "service_unavailable");
    }
}

#[tokio::test]
async fn capabilities_missing_ffmpeg_returns_explicit_error() {
    let fixtures = Fixtures::new("tools-capabilities-missing", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        // 主功能指向不存在的目录 → 探测失败；Quality 指向假目录避免真实 ffmpeg 扫描。
        let missing = fixtures.root().join("missing-tools");
        let missing_text = path_text(&missing);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&missing_text));
        let fake = fixtures.root().join("fake-tools");
        let fake_text = path_text(&fake);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Quality, Some(&fake_text));
    });
    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/tools/capabilities").await;
    let body = expect_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;
    let message = body["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.contains("探测 FFmpeg 能力失败") || message.contains("missing-tools"),
        "错误消息应明确说明探测失败路径：{message}"
    );
}

#[tokio::test]
async fn capabilities_supports_feature_query_and_rejects_unknown_feature() {
    let fixtures = Fixtures::new("tools-capabilities-feature", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let ok = ok_json(
        authed_get(
            &router,
            &session,
            "/api/v1/tools/capabilities?feature=primary_encode",
        )
        .await,
    )
    .await;
    assert!(ok["ffmpeg"].is_string());
    let body = expect_error(
        authed_get(&router, &session, "/api/v1/tools/capabilities?feature=nope").await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("nope")),
        "未知功能错误应含功能 id：{body}"
    );
}

#[tokio::test]
async fn probe_returns_media_info_and_rejects_outside_root() {
    let fixtures = Fixtures::new("tools-probe", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe",
        &json!({"path": path_text(&media_file)}),
    )
    .await;
    let body = ok_json(response).await;
    let expected: MediaInfo = serde_json::from_str(MEDIA_FIXTURE).expect("fixture 可解析");
    assert_eq!(
        body,
        serde_json::to_value(&expected).expect("MediaInfo 可序列化")
    );

    let outside = fixtures.root().join("outside.mp4");
    fs::write(&outside, b"outside").expect("写根外文件失败");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe",
        &json!({"path": path_text(&outside)}),
    )
    .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "path_outside_root").await;
    let message = error["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.contains("outside.mp4"),
        "越界错误应包含路径：{message}"
    );
}

#[tokio::test]
async fn probe_missing_file_400() {
    let fixtures = Fixtures::new("tools-probe-missing", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let missing = fixtures.media.join("missing.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe",
        &json!({"path": path_text(&missing)}),
    )
    .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "invalid_path").await;
    let message = error["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.contains("missing.mp4"),
        "缺失错误应包含路径：{message}"
    );

    // 相对/含 `..` 路径与目录均按 invalid_path；根外逃逸按 path_outside_root。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe",
        &json!({"path": "../outside.mp4"}),
    )
    .await;
    expect_error(response, StatusCode::BAD_REQUEST, "invalid_path").await;
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe",
        &json!({"path": path_text(&fixtures.media)}),
    )
    .await;
    expect_error(response, StatusCode::BAD_REQUEST, "invalid_path").await;
}

#[tokio::test]
async fn probe_failure_returns_explicit_error() {
    let fixtures = Fixtures::new("tools-probe-failure", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("bad-probe-tools");
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            "#!/bin/sh\nexit 1\n",
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe",
        &json!({"path": path_text(&media_file)}),
    )
    .await;
    let body = expect_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    let message = body["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.contains("ffprobe") || message.contains("媒体信息"),
        "探测失败消息应明确：{message}"
    );
}

#[tokio::test]
async fn probe_raw_returns_raw_stdout_and_metadata() {
    let fixtures = Fixtures::new("tools-probe-raw", true);
    let tool_dir = fixtures.root().join("raw-tools");
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("raw-tools");
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            &fixture_cat_ffprobe_script(),
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::MediaInfo, Some(&text));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&media_file)}),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(
        body["raw"], MEDIA_FIXTURE,
        "raw 必须逐字等于 ffprobe stdout（不重排/不格式化/不追加说明）"
    );
    assert_eq!(
        body["ffprobe"],
        path_text(&tool_dir.join(FfmpegComponent::Ffprobe.file_name())),
        "ffprobe 应为所选功能解析出的显示路径"
    );
    assert!(
        body["elapsed_ms"].is_u64(),
        "elapsed_ms 应为毫秒整数：{}",
        body["elapsed_ms"]
    );
    assert_eq!(
        body.as_object().expect("对象").len(),
        3,
        "ProbeRawDto 仅含 raw/ffprobe/elapsed_ms：{body}"
    );
}

#[tokio::test]
async fn probe_raw_defaults_to_media_info_feature() {
    let fixtures = Fixtures::new("tools-probe-raw-default", true);
    let media_dir = fixtures.root().join("raw-media-info");
    let primary_dir = fixtures.root().join("raw-primary");
    let media_marker = fixtures.root().join("used-media-info.txt");
    let primary_marker = fixtures.root().join("used-primary.txt");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/fixtures/probe_media_info.json");
    let media_script = format!(
        "#!/bin/sh\ntouch '{}'\ncat '{}'\n",
        media_marker.display(),
        fixture.display()
    );
    let primary_script = format!(
        "#!/bin/sh\ntouch '{}'\ncat '{}'\n",
        primary_marker.display(),
        fixture.display()
    );
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let media_dir = fixtures.root().join("raw-media-info");
        let primary_dir = fixtures.root().join("raw-primary");
        write_executable(
            &media_dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &media_dir.join(FfmpegComponent::Ffprobe.file_name()),
            &media_script,
        );
        write_executable(
            &primary_dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &primary_dir.join(FfmpegComponent::Ffprobe.file_name()),
            &primary_script,
        );
        let media_text = path_text(&media_dir);
        let primary_text = path_text(&primary_dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::MediaInfo, Some(&media_text));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&primary_text));
    });
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");

    // 缺省 feature = media_info（与原生探针页一致），不回退 primary_encode。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&media_file)}),
    )
    .await;
    let body = ok_json(response).await;
    assert!(
        media_marker.is_file(),
        "缺省功能应调用 media_info 的 ffprobe"
    );
    assert!(
        !primary_marker.is_file(),
        "缺省功能不得回退到 primary_encode"
    );
    assert_eq!(
        body["ffprobe"],
        path_text(&media_dir.join(FfmpegComponent::Ffprobe.file_name()))
    );

    // 显式 feature 允许使用其它功能解析的 ffprobe。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&media_file), "feature": "primary_encode"}),
    )
    .await;
    let body = ok_json(response).await;
    assert!(
        primary_marker.is_file(),
        "显式 feature 应使用对应功能的 ffprobe"
    );
    assert_eq!(
        body["ffprobe"],
        path_text(&primary_dir.join(FfmpegComponent::Ffprobe.file_name()))
    );

    // 未知 feature → 422 invalid_request，details.field=feature。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&media_file), "feature": "nope"}),
    )
    .await;
    let error = expect_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("nope")),
        "未知功能错误应含功能 id：{error}"
    );
    assert_eq!(error["error"]["details"]["field"], "feature");
}

#[tokio::test]
async fn probe_raw_rejects_outside_missing_nonfile() {
    let fixtures = Fixtures::new("tools-probe-raw-paths", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let outside = fixtures.root().join("outside.mp4");
    fs::write(&outside, b"outside").expect("写根外文件失败");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&outside)}),
    )
    .await;
    let error = expect_error(response, StatusCode::BAD_REQUEST, "path_outside_root").await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("outside.mp4"))
    );

    let missing = fixtures.media.join("missing.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&missing)}),
    )
    .await;
    expect_error(response, StatusCode::BAD_REQUEST, "invalid_path").await;

    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": "../outside.mp4"}),
    )
    .await;
    expect_error(response, StatusCode::BAD_REQUEST, "invalid_path").await;

    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&fixtures.media)}),
    )
    .await;
    expect_error(response, StatusCode::BAD_REQUEST, "invalid_path").await;
}

#[tokio::test]
async fn probe_raw_ffprobe_nonzero_maps_422_neutral_message() {
    let fixtures = Fixtures::new("tools-probe-raw-nonzero", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("raw-bad");
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            "#!/bin/sh\necho 'raw boom' >&2\nexit 1\n",
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::MediaInfo, Some(&text));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&media_file)}),
    )
    .await;
    let error = expect_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    let message = error["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.starts_with("ffprobe 读取媒体信息失败："),
        "非 0 退出应映射为中性 ffprobe 失败文案：{message}"
    );
    assert!(
        message.contains("raw boom"),
        "应保留 stderr 末行：{message}"
    );
    assert!(
        !message.contains("Web") && !message.contains("浏览器") && !message.contains("服务器"),
        "错误消息不得含 Web 专属措辞：{message}"
    );
}

#[tokio::test]
async fn probe_raw_parse_failure_maps_422() {
    let fixtures = Fixtures::new("tools-probe-raw-parse", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("raw-parse-bad");
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            "#!/bin/sh\necho 'not json'\n",
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::MediaInfo, Some(&text));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&media_file)}),
    )
    .await;
    let error = expect_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    let message = error["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.starts_with("解析 ffprobe JSON 失败："),
        "解析失败应映射为中性 422：{message}"
    );
    assert!(
        !message.contains("Web") && !message.contains("浏览器") && !message.contains("服务器"),
        "错误消息不得含 Web 专属措辞：{message}"
    );
}

#[tokio::test]
async fn probe_raw_oversize_maps_422_neutral() {
    let fixtures = Fixtures::new("tools-probe-raw-oversize", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("raw-oversize");
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            "#!/bin/sh\nhead -c 17000000 /dev/zero\n",
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::MediaInfo, Some(&text));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &json!({"path": path_text(&media_file)}),
    )
    .await;
    let error = expect_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert_eq!(
        error["error"]["message"], "ffprobe 输出过大，无法显示",
        "超限应返回中性中文错误：{error}"
    );
}

#[tokio::test]
async fn probe_raw_route_requires_auth() {
    let fixtures = Fixtures::new("tools-probe-raw-auth", true);
    write_test_settings(&fixtures, |_, _| {});
    let (router, _app) = password_router_app(&fixtures);
    let headers = [("content-type", "application/json")];
    let response = send(
        &router,
        Method::POST,
        "/api/v1/tools/probe/raw",
        &headers,
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;
}

#[tokio::test]
async fn probe_raw_requires_csrf_and_origin() {
    let fixtures = Fixtures::new("tools-probe-raw-csrf", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        HOST,
        Some(ORIGIN),
        None,
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "csrf_failed").await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/probe/raw",
        HOST,
        Some("http://evil.test"),
        Some(&session.csrf),
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "origin_not_allowed").await;
}

#[tokio::test]
async fn probe_raw_does_not_change_tools_probe_contract() {
    let fixtures = Fixtures::new("tools-probe-raw-contract", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("raw-contract-tools");
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nexit 0\n",
        );
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            &fixture_cat_ffprobe_script(),
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::MediaInfo, Some(&text));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let media_file = write_media(&fixtures, "sample.mp4");

    let structured = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/probe",
            &json!({"path": path_text(&media_file)}),
        )
        .await,
    )
    .await;
    let expected: MediaInfo = serde_json::from_str(MEDIA_FIXTURE).expect("fixture 可解析");
    assert_eq!(
        structured,
        serde_json::to_value(&expected).expect("MediaInfo 可序列化"),
        "既有 /tools/probe 仍返回 MediaInfo"
    );
    assert!(
        structured.get("raw").is_none()
            && structured.get("ffprobe").is_none()
            && structured.get("elapsed_ms").is_none(),
        "既有结构化探测响应不得混入 raw 字段"
    );

    let raw = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/probe/raw",
            &json!({"path": path_text(&media_file)}),
        )
        .await,
    )
    .await;
    assert_eq!(raw["raw"], MEDIA_FIXTURE);
    assert!(
        raw.get("format").is_none() && raw.get("streams").is_none(),
        "raw 响应不得混入结构化 MediaInfo 字段"
    );
}

// ---------------------------------------------------------------------------
// 六工具 plan
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plan_concat_returns_core_commands() {
    let fixtures = Fixtures::new("tools-plan-concat", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let a = write_media(&fixtures, "a.mp4");
    let b = write_media(&fixtures, "b.mp4");
    let output = fixtures.media.join("out.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/concat/plan",
        &json!({"files": [path_text(&a), path_text(&b)], "output": path_text(&output)}),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["errors"], json!([]));
    assert!(
        body["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("合并任务")),
        "任务名应镜像 core：{body}"
    );
    let commands = body["commands"].as_array().expect("commands 数组");
    assert_eq!(commands.len(), 1);
    let command = &commands[0];
    assert_eq!(command["program"], "ffmpeg");
    assert_eq!(command["output"], path_text(&output));
    let argv = argv_strings(command);
    let list_index = argv.iter().position(|value| value == "-i").expect("-i") + 1;
    let manifest = PathBuf::from(&argv[list_index]);
    assert!(
        manifest.starts_with(fixtures.data.join("tmp").join("tools")),
        "清单应位于工具临时目录：{}",
        manifest.display()
    );
    let expected = build_concat_command(&[a, b], &output, &manifest).expect("core 合并命令");
    assert_eq!(argv, expected.argv);
    assert_eq!(command["display"], expected.display());
}

#[tokio::test]
async fn plan_mux_returns_core_commands() {
    let fixtures = Fixtures::new("tools-plan-mux", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = write_media(&fixtures, "a.mp4");
    let output = fixtures.media.join("muxed.mkv");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/mux/plan",
        &json!({
            "files": [{"path": path_text(&input), "video": [{"index": 0}]}],
            "output": path_text(&output)
        }),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["errors"], json!([]));
    let commands = body["commands"].as_array().expect("commands 数组");
    assert_eq!(commands.len(), 1);
    let command = &commands[0];
    assert_eq!(command["program"], "ffmpeg");
    assert_eq!(command["output"], path_text(&output));
    let argv = argv_strings(command);
    let mux_input = MuxInput {
        path: input.clone(),
        media: None,
        video: vec![MuxStreamRef::local(0)],
        audio: Vec::new(),
        subtitle: Vec::new(),
    };
    let expected = build_mux_command(&[mux_input], &output, None, None, &MuxDefaults::default())
        .expect("core 混流命令");
    assert_eq!(argv, expected.argv);
    assert_eq!(command["display"], expected.display());
}

#[tokio::test]
async fn plan_extract_returns_core_commands() {
    let fixtures = Fixtures::new("tools-plan-extract", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let source = write_media(&fixtures, "sample.mp4");
    let output_dir = fixtures.media.join("out");
    fs::create_dir_all(&output_dir).expect("创建输出目录失败");
    let stream = StreamInfo {
        index: 1,
        codec_type: "audio".to_owned(),
        codec_name: Some("aac".to_owned()),
        ..StreamInfo::default()
    };
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/extract/plan",
        &json!({
            "source": path_text(&source),
            "output_dir": path_text(&output_dir),
            "targets": [{"stream": stream, "type_index": 0}]
        }),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["errors"], json!([]));
    let commands = body["commands"].as_array().expect("commands 数组");
    assert_eq!(commands.len(), 1);
    let command = &commands[0];
    assert_eq!(command["program"], "ffmpeg");
    assert_eq!(
        command["output"],
        path_text(&output_dir.join("sample_a0_aac.aac"))
    );
    let argv = argv_strings(command);
    let target = ExtractTarget {
        stream: stream.clone(),
        type_index: 0,
    };
    let expected = build_extract_command(&source, &target, &output_dir.join("sample_a0_aac.aac"))
        .expect("core 抽流命令");
    assert_eq!(argv, expected.argv);
    assert_eq!(command["display"], expected.display());
}

#[tokio::test]
async fn plan_quality_returns_core_commands() {
    let fixtures = Fixtures::new("tools-plan-quality", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let reference = write_media(&fixtures, "ref.mkv");
    let candidate = write_media(&fixtures, "dist.mkv");
    let media: MediaInfo = serde_json::from_str(QUALITY_FIXTURE).expect("fixture 可解析");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/plan",
        &json!({
            "reference": path_text(&reference),
            "reference_media": media,
            "candidates": [{"path": path_text(&candidate), "media": media}],
            "metrics": ["psnr"]
        }),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["errors"], json!([]));
    let commands = body["commands"].as_array().expect("commands 数组");
    assert_eq!(commands.len(), 1);
    let command = &commands[0];
    assert_eq!(command["program"], "ffmpeg");
    assert!(
        command.get("output").is_none(),
        "质量命令无输出文件：{command}"
    );
    let argv = argv_strings(command);
    let lavfi_index = argv
        .iter()
        .position(|value| value == "-lavfi")
        .expect("-lavfi");
    let graph = argv[lavfi_index + 1].clone();
    let stats_prefix = "stats_file=";
    let stats_start = graph.find(stats_prefix).expect("psnr stats_file") + stats_prefix.len();
    let stats_file = PathBuf::from(&graph[stats_start..]);
    let stats_dir = stats_file
        .parent()
        .expect("stats 文件应有父目录")
        .to_path_buf();
    let job = QualityJob {
        reference: reference.clone(),
        reference_media: Some(media.clone()),
        candidates: vec![QualityCandidate::new(candidate.clone(), Some(media))],
        metrics: vec![QualityMetric::Psnr],
        model: None,
        subsample: 1,
        pool: VmafPool::Mean,
        start: 0.0,
        duration: None,
        stats_dir,
        threads: None,
        vmaf_cuda: false,
        sampling: Default::default(),
        trim: Default::default(),
        seed: None,
        unified: false,
    };
    let expected = plan_jobs(&job).expect("core 质量规划");
    assert_eq!(argv, expected[0].command.argv);
    assert_eq!(command["display"], expected[0].command.display());
}

#[tokio::test]
async fn plan_bitrate_returns_core_commands() {
    let fixtures = Fixtures::new("tools-plan-bitrate", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = write_media(&fixtures, "sample.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/bitrate/plan",
        &json!({"files": [{"path": path_text(&input), "selection": ""}]}),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["errors"], json!([]));
    let commands = body["commands"].as_array().expect("commands 数组");
    assert_eq!(commands.len(), 1);
    let command = &commands[0];
    assert_eq!(command["program"], "ffprobe");
    let expected = sample_packets_command(&input);
    assert_eq!(argv_strings(command), expected.argv);
    assert_eq!(command["display"], expected.display());
    assert!(command.get("output").is_none());
}

#[tokio::test]
async fn plan_whisper_returns_core_commands() {
    let fixtures = Fixtures::new("tools-plan-whisper", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = write_media(&fixtures, "talk.mp4");
    let model = fixtures.root().join("models").join("ggml.bin");
    fs::create_dir_all(model.parent().expect("模型父目录")).expect("创建模型目录失败");
    fs::write(&model, b"model").expect("写模型文件失败");
    let destination = fixtures.media.join("talk.srt");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/whisper/plan",
        &json!({
            "input": path_text(&input),
            "model": path_text(&model),
            "destination": path_text(&destination)
        }),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["errors"], json!([]));
    let commands = body["commands"].as_array().expect("commands 数组");
    assert_eq!(commands.len(), 1);
    let command = &commands[0];
    assert_eq!(command["program"], "ffmpeg");
    let argv = argv_strings(command);
    let options = WhisperOptions::new(
        input.clone(),
        model.clone(),
        destination.clone(),
        WhisperFormat::Srt,
    );
    let filters: HashSet<String> = HashSet::from(["whisper".to_owned()]);
    let expected = build_whisper_command(&options, &filters).expect("core whisper 命令");
    assert_eq!(argv, expected.argv);
    assert_eq!(command["display"], expected.display());
    assert_eq!(command["output"], path_text(&destination));
    assert_eq!(body["name"], "Whisper 生成字幕 talk");
    // 模型位于媒体根外仍允许规划（只读素材不设根限）。
    assert!(!model.starts_with(&fixtures.media));
}

#[tokio::test]
async fn plan_rejects_outside_inputs_and_outputs() {
    let fixtures = Fixtures::new("tools-plan-paths", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let inside_a = write_media(&fixtures, "a.mp4");
    let inside_b = write_media(&fixtures, "b.mp4");
    let outside = fixtures.root().join("outside-input.mp4");
    fs::write(&outside, b"outside").expect("写根外文件失败");
    let outside_output = fixtures.root().join("outside-output.mp4");
    let media_text = path_text(&fixtures.media);
    let outside_text = path_text(&outside);
    let outside_output_text = path_text(&outside_output);
    let inside_output = path_text(&fixtures.media.join("out.mp4"));
    let inside_a_text = path_text(&inside_a);
    let inside_b_text = path_text(&inside_b);

    // concat：输入根外、输出根外、输出父目录不存在。
    let body = json!({"files": [outside_text, inside_a_text], "output": inside_output});
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/concat/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;
    let body = json!({"files": [inside_a_text, inside_b_text], "output": outside_output_text});
    let error = expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/concat/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    )
    .await;
    let message = error["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.starts_with("输出路径不在允许的媒体根内："),
        "越界输出消息前缀不符：{message}"
    );
    let body = json!({
        "files": [inside_a_text, inside_b_text],
        "output": path_text(&fixtures.media.join("missing-dir").join("out.mp4"))
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/concat/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    )
    .await;

    // mux：输入根外、输出根外。
    let body = json!({
        "files": [{"path": outside_text, "video": [{"index": 0}]}],
        "output": inside_output
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/mux/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;
    let body = json!({
        "files": [{"path": inside_a_text, "video": [{"index": 0}]}],
        "output": outside_output_text
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/mux/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    )
    .await;

    // extract：源根外、输出目录根外、输出目录不存在。
    let stream = json!({"index": 1, "codec_type": "audio", "codec_name": "aac"});
    let body = json!({
        "source": outside_text,
        "output_dir": media_text,
        "targets": [{"stream": stream, "type_index": 0}]
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;
    let body = json!({
        "source": inside_a_text,
        "output_dir": path_text(fixtures.root()),
        "targets": [{"stream": stream, "type_index": 0}]
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    )
    .await;
    let body = json!({
        "source": inside_a_text,
        "output_dir": path_text(&fixtures.media.join("does-not-exist")),
        "targets": [{"stream": stream, "type_index": 0}]
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "invalid_path",
    )
    .await;

    // quality：参考/对比根外。
    let body = json!({
        "reference": outside_text,
        "candidates": [{"path": inside_b_text}],
        "metrics": ["psnr"]
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;
    let body = json!({
        "reference": inside_a_text,
        "candidates": [{"path": outside_text}],
        "metrics": ["psnr"]
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;

    // bitrate：输入根外。
    let body = json!({"files": [{"path": outside_text, "selection": ""}]});
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/bitrate/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;

    // whisper：输入根外、输出根外。
    let model = fixtures.root().join("models").join("ggml.bin");
    fs::create_dir_all(model.parent().expect("模型父目录")).expect("创建模型目录失败");
    fs::write(&model, b"model").expect("写模型文件失败");
    let body = json!({
        "input": outside_text,
        "model": path_text(&model),
        "destination": inside_output
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/whisper/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;
    let body = json!({
        "input": inside_a_text,
        "model": path_text(&model),
        "destination": outside_output_text
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/whisper/plan",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    )
    .await;
}

#[tokio::test]
async fn plan_does_not_create_files_or_enqueue() {
    let fixtures = Fixtures::new("tools-plan-pure", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let a = write_media(&fixtures, "a.mp4");
    let b = write_media(&fixtures, "b.mp4");
    let output = fixtures.media.join("out.mp4");
    let extract_dir = fixtures.media.join("out");
    fs::create_dir_all(&extract_dir).expect("创建输出目录失败");
    let model = fixtures.root().join("models").join("ggml.bin");
    fs::create_dir_all(model.parent().expect("模型父目录")).expect("创建模型目录失败");
    fs::write(&model, b"model").expect("写模型文件失败");
    let quality_media: MediaInfo = serde_json::from_str(QUALITY_FIXTURE).expect("fixture 可解析");

    let media_before = list_files(&fixtures.media);
    let tools_tmp_before = list_files(&fixtures.data.join("tmp").join("tools"));
    let tasks_before = app.state.queue.queue().snapshot_shared().len();

    let body = json!({"files": [path_text(&a), path_text(&b)], "output": path_text(&output)});
    ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/concat/plan",
            &body,
        )
        .await,
    )
    .await;
    let body = json!({
        "source": path_text(&a),
        "output_dir": path_text(&extract_dir),
        "targets": [{
            "stream": {"index": 1, "codec_type": "audio", "codec_name": "aac"},
            "type_index": 0
        }]
    });
    ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/plan",
            &body,
        )
        .await,
    )
    .await;
    let body = json!({"files": [{"path": path_text(&a), "selection": ""}]});
    ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/bitrate/plan",
            &body,
        )
        .await,
    )
    .await;
    let body = json!({
        "reference": path_text(&a),
        "reference_media": quality_media,
        "candidates": [{"path": path_text(&b), "media": quality_media}],
        "metrics": ["psnr"]
    });
    ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/plan",
            &body,
        )
        .await,
    )
    .await;
    let body = json!({
        "input": path_text(&a),
        "model": path_text(&model),
        "destination": path_text(&fixtures.media.join("talk.srt"))
    });
    ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/whisper/plan",
            &body,
        )
        .await,
    )
    .await;

    assert_eq!(
        app.state.queue.queue().snapshot_shared().len(),
        tasks_before,
        "plan 不得入队"
    );
    assert_eq!(
        list_files(&fixtures.media),
        media_before,
        "plan 不得在媒体根创建文件"
    );
    assert_eq!(
        list_files(&fixtures.data.join("tmp").join("tools")),
        tools_tmp_before,
        "plan 不得写 concat 清单或质量统计目录"
    );
    assert!(!output.exists(), "plan 不得创建输出文件");
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_concat_enqueues_task_with_media_root_validated_output() {
    let fixtures = Fixtures::new("tools-run-concat", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let a = write_media(&fixtures, "a.mp4");
    let b = write_media(&fixtures, "b.mp4");
    let output = fixtures.media.join("out.mp4");
    let outside_output = fixtures.root().join("outside-output.mp4");

    // 输出根外：400 `output_out_of_root`，零任务。
    let body = json!({
        "files": [path_text(&a), path_text(&b)],
        "output": path_text(&outside_output)
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/concat/run",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    )
    .await;
    assert_eq!(
        app.state.queue.queue().snapshot_shared().len(),
        0,
        "越界输出不得入队"
    );

    // 根内输出：入队并返回 task_id（归属固定 task）。
    let body = json!({
        "files": [path_text(&a), path_text(&b)],
        "output": path_text(&output)
    });
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/concat/run",
        &body,
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["kind"], "task", "concat 归属固定 task：{body}");
    let task_id = body["task_id"]
        .as_str()
        .expect("task 响应应含 task_id")
        .to_owned();
    assert!(!task_id.is_empty());
    let snapshot = app.state.queue.queue().snapshot_shared();
    let task = snapshot
        .iter()
        .find(|task| task.id.as_str() == task_id)
        .unwrap_or_else(|| panic!("队列中应存在任务 {task_id}：{snapshot:?}"));
    assert_eq!(task.output, output, "任务输出应为校验后的输出路径");
    assert_eq!(task.feature, FfmpegFeature::Concat);
    assert!(!output.exists(), "自动开始关闭时不得执行命令");
    assert!(
        !list_files(&fixtures.data.join("tmp").join("tools")).is_empty(),
        "入队应写入 concat 清单辅助文件"
    );
    // 任务不是后台 run：`/tools/runs/{task_id}` 应为 404。
    let response = authed_get(&router, &session, &format!("/api/v1/tools/runs/{task_id}")).await;
    expect_error(response, StatusCode::NOT_FOUND, "run_not_found").await;
}

#[tokio::test]
async fn run_mux_enqueues_task() {
    let fixtures = Fixtures::new("tools-run-mux", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = write_media(&fixtures, "a.mp4");
    let output = fixtures.media.join("muxed.mkv");
    let body = json!({
        "files": [{"path": path_text(&input), "video": [{"index": 0}]}],
        "output": path_text(&output)
    });
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/mux/run",
        &body,
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["kind"], "task", "mux 归属固定 task：{body}");
    let task_id = body["task_id"].as_str().expect("task_id").to_owned();
    let snapshot = app.state.queue.queue().snapshot_shared();
    let task = snapshot
        .iter()
        .find(|task| task.id.as_str() == task_id)
        .unwrap_or_else(|| panic!("队列中应存在任务 {task_id}"));
    assert_eq!(task.feature, FfmpegFeature::Mux);
    assert_eq!(task.output, output);
}

#[tokio::test]
async fn run_extract_returns_run_kind() {
    let fixtures = Fixtures::new("tools-run-extract", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("extract-tools");
        write_executable(
            &dir.join(FfmpegComponent::Ffmpeg.file_name()),
            "#!/bin/sh\nsleep 0.1\nexit 0\n",
        );
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            &fixture_ffprobe_script(),
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Extract, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let source = write_media(&fixtures, "sample.mp4");
    let body = json!({
        "source": path_text(&source),
        "output_dir": "",
        "targets": [{
            "stream": {"index": 1, "codec_type": "audio", "codec_name": "aac"},
            "type_index": 0
        }]
    });
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/extract/run",
        &body,
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["kind"], "run", "extract 归属固定 run：{body}");
    let run_id = body["run_id"].as_str().expect("run_id");
    assert!(run_id.starts_with("extract-"), "run_id：{run_id}");
    // 等待后台运行终态，避免 AppGuard 关闭时遗留线程。
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let status =
            ok_json(authed_get(&router, &session, &format!("/api/v1/tools/runs/{run_id}")).await)
                .await;
        if status["state"] != "running" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "等待抽流终态超时：{status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn run_quality_rejects_outside_reference_or_distorted() {
    let fixtures = Fixtures::new("tools-run-quality", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let inside_reference = write_media(&fixtures, "ref.mkv");
    let inside_candidate = write_media(&fixtures, "dist.mkv");
    let outside_reference = fixtures.root().join("outside-ref.mkv");
    let outside_candidate = fixtures.root().join("outside-dist.mkv");
    fs::write(&outside_reference, b"outside").expect("写根外参考失败");
    fs::write(&outside_candidate, b"outside").expect("写根外对比失败");

    let body = json!({
        "reference": path_text(&outside_reference),
        "candidates": [{"path": path_text(&inside_candidate)}],
        "metrics": ["psnr"]
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/run",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;
    let body = json!({
        "reference": path_text(&inside_reference),
        "candidates": [{"path": path_text(&outside_candidate)}],
        "metrics": ["psnr"]
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/run",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    )
    .await;
}

#[tokio::test]
async fn run_whisper_rejects_outside_output_but_allows_model_outside_root() {
    let fixtures = Fixtures::new("tools-run-whisper", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = write_media(&fixtures, "talk.mp4");
    let model = fixtures.root().join("models").join("ggml.bin");
    fs::create_dir_all(model.parent().expect("模型父目录")).expect("创建模型目录失败");
    fs::write(&model, b"model").expect("写模型文件失败");
    assert!(!model.starts_with(&fixtures.media), "模型应位于媒体根外");

    let outside_destination = fixtures.root().join("outside.srt");
    let body = json!({
        "input": path_text(&input),
        "model": path_text(&model),
        "destination": path_text(&outside_destination)
    });
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/whisper/run",
            &body,
        )
        .await,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    )
    .await;
    assert_eq!(
        app.state.queue.queue().snapshot_shared().len(),
        0,
        "越界输出不得入队"
    );

    let destination = fixtures.media.join("talk.srt");
    let body = json!({
        "input": path_text(&input),
        "model": path_text(&model),
        "destination": path_text(&destination)
    });
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/whisper/run",
        &body,
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["kind"], "task", "whisper 归属固定 task：{body}");
    let task_id = body["task_id"].as_str().expect("task_id").to_owned();
    let snapshot = app.state.queue.queue().snapshot_shared();
    let task = snapshot
        .iter()
        .find(|task| task.id.as_str() == task_id)
        .unwrap_or_else(|| panic!("队列中应存在任务 {task_id}"));
    assert_eq!(task.feature, FfmpegFeature::PrimaryEncode);
    assert_eq!(task.output, destination);
    let args = task
        .command_line_args
        .as_ref()
        .expect("whisper 命令行任务应记录 argv");
    assert!(
        args.iter().any(|arg| arg.contains(&path_text(&model))),
        "argv 应包含媒体根外模型路径：{args:?}"
    );
}

#[tokio::test]
async fn run_whisper_missing_filter_returns_explicit_error() {
    let fixtures = Fixtures::new("tools-run-whisper-missing-filter", true);
    let (router, _app) = state_router_with(&fixtures, |fixtures, settings| {
        let dir = fixtures.root().join("no-whisper-tools");
        let script = CAPABILITY_FFMPEG.replace(" ... whisper A->A Whisper\\n", "");
        write_executable(&dir.join(FfmpegComponent::Ffmpeg.file_name()), &script);
        write_executable(
            &dir.join(FfmpegComponent::Ffprobe.file_name()),
            &fixture_ffprobe_script(),
        );
        let text = path_text(&dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&text));
    });
    let session = login_anonymous(&router).await;
    let input = write_media(&fixtures, "talk.mp4");
    let model = fixtures.root().join("models").join("ggml.bin");
    fs::create_dir_all(model.parent().expect("模型父目录")).expect("创建模型目录失败");
    fs::write(&model, b"model").expect("写模型文件失败");
    let destination = fixtures.media.join("talk.srt");
    let body = json!({
        "input": path_text(&input),
        "model": path_text(&model),
        "destination": path_text(&destination)
    });
    let error = expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/whisper/run",
            &body,
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    let message = error["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.contains("whisper"),
        "缺失能力错误应明确包含 whisper：{message}"
    );
}

// ---------------------------------------------------------------------------
// 未知资源 / 认证 / CSRF
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_tool_or_run_404() {
    let fixtures = Fixtures::new("tools-unknown", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let error = expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/nope/plan",
            &json!({}),
        )
        .await,
        StatusCode::NOT_FOUND,
        "not_found",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("工具")),
        "未知工具错误消息应说明工具：{error}"
    );
    expect_error(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/nope/run",
            &json!({}),
        )
        .await,
        StatusCode::NOT_FOUND,
        "not_found",
    )
    .await;

    let error = expect_error(
        authed_get(&router, &session, "/api/v1/tools/runs/missing-run").await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing-run")),
        "未知运行错误消息应含 run_id：{error}"
    );
    expect_error(
        authed_delete(&router, &session, "/api/v1/tools/runs/missing-run").await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
}

#[tokio::test]
async fn tools_mutations_require_csrf() {
    let fixtures = Fixtures::new("tools-csrf", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let uris = [
        ("POST", "/api/v1/tools/probe"),
        ("POST", "/api/v1/tools/concat/plan"),
        ("POST", "/api/v1/tools/concat/run"),
        ("DELETE", "/api/v1/tools/runs/any-run"),
    ];
    for (method, uri) in uris {
        let method = Method::from_bytes(method.as_bytes()).expect("方法");
        // 缺少 CSRF（Origin 合法）→ 403 csrf_failed。
        let response = send_authed(
            &router,
            &session,
            method.clone(),
            uri,
            HOST,
            Some(ORIGIN),
            None,
            Body::from("{}"),
        )
        .await;
        expect_error(response, StatusCode::FORBIDDEN, "csrf_failed").await;
        // CSRF 合法但 Origin 不允许 → 403 origin_not_allowed。
        let response = send_authed(
            &router,
            &session,
            method,
            uri,
            HOST,
            Some("http://evil.test"),
            Some(&session.csrf),
            Body::from("{}"),
        )
        .await;
        expect_error(response, StatusCode::FORBIDDEN, "origin_not_allowed").await;
    }
}

#[tokio::test]
async fn tools_requires_auth() {
    let fixtures = Fixtures::new("tools-auth", true);
    write_test_settings(&fixtures, |_, _| {});
    let (router, _app) = password_router_app(&fixtures);
    let headers = [("content-type", "application/json")];
    let cases = [
        ("GET", "/api/v1/tools/capabilities"),
        ("POST", "/api/v1/tools/probe"),
        ("POST", "/api/v1/tools/concat/plan"),
        ("POST", "/api/v1/tools/concat/run"),
        ("GET", "/api/v1/tools/runs/any-run"),
        ("DELETE", "/api/v1/tools/runs/any-run"),
    ];
    for (method, uri) in cases {
        let method = Method::from_bytes(method.as_bytes()).expect("方法");
        let body = if method == Method::GET || method == Method::DELETE {
            Body::empty()
        } else {
            Body::from("{}")
        };
        let response = send(&router, method, uri, &headers, body).await;
        expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;
    }
}
