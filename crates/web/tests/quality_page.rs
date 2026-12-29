//! 质量评测页持久化 API 集成测试（`/api/v1/quality/page*` 与 `/api/v1/tools/quality/run`
//! 增量字段 `page_config`/`preserve_existing`）。
//!
//! 覆盖：鉴权/CSRF/Origin/405；GET 空/存在/blocked（损坏/非法/高版本）/读取 IO 失败；
//! PUT 创建与保留 evaluation/形状错误/2 MiB 体限/运行中 409；clear/remove 语义与形状错误；
//! run 的 page_config 提取（DTO 解析前）/非法形状 422/plan 忽略/preserve 语义；
//! 单活动质量运行守卫（并发 409 且失败请求不写配置）；并发配置写文件完整；
//! 重启后 run id 清空；陈旧 running 归一；媒体根外路径不探测、不触碰媒体/根外文件。
//!
//! 所有测试使用临时数据/媒体目录与假 ffmpeg（不依赖外部程序）；质量运行为统一引擎。

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::{FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_core::tools::quality::QualityMetric;
use ffmpegfreeui_rs_core::tools::quality::page::{
    QualityCellSnapshot, QualityCellState, QualityFileSnapshot, QualityPageConfig,
    QualityRunSnapshot, page_document_json,
};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";
const MEDIA_FIXTURE: &str = include_str!("../../core/tests/fixtures/probe_media_info.json");
const QUALITY_MEDIA_FIXTURE: &str =
    include_str!("../../core/tests/fixtures/tools_quality_media.json");

const CAPABILITY_FFMPEG: &str = r#"#!/bin/sh
case "$*" in
  *-version*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... zlib zlib wrapper\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... libvmaf VV->V VMAF\n ... libvmaf_cuda VV->V CUDA VMAF\n' ;;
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

fn fixture_ffprobe_script() -> String {
    format!("#!/bin/sh\ncat <<'__FFPROBE_JSON__'\n{MEDIA_FIXTURE}\n__FFPROBE_JSON__\n")
}

fn probe_prelude() -> &'static str {
    r#"case " $* " in *" -filters "*|*" -version "*|*" -encoders "*|*" -hwaccels "*|*" -formats "*|*" -h "*) exit 0 ;; esac"#
}

/// 假质量 ffmpeg：失败退出。
fn quality_failing_script() -> String {
    format!("#!/bin/sh\n{}\nexit 1\n", probe_prelude())
}

/// 慢速假 ffprobe：`-show_packets` 时间轴扫描先休眠 2 秒再失败（制造确定的活动运行窗口，
/// 不受宿主可用内存预算影响）。
fn slow_quality_probe_script() -> String {
    format!(
        r#"#!/bin/sh
case " $* " in *" -show_packets "*) sleep 2; exit 1 ;; esac
cat <<'__FFPROBE_JSON__'
{MEDIA_FIXTURE}
__FFPROBE_JSON__
"#
    )
}

/// 写入测试设置：主功能与质量功能指向假工具（避免探测真实 ffmpeg）。
fn write_test_settings(fixtures: &Fixtures, quality_script: Option<&str>) {
    write_test_settings_with_probe(fixtures, quality_script, None);
}

/// 同 [`write_test_settings`]，可指定质量功能的假 ffprobe（慢速时间轴探测用）。
fn write_test_settings_with_probe(
    fixtures: &Fixtures,
    quality_script: Option<&str>,
    quality_probe_script: Option<&str>,
) {
    let tool_dir = fixtures.root().join("fake-tools");
    write_executable(
        &tool_dir.join(FfmpegComponent::Ffmpeg.file_name()),
        CAPABILITY_FFMPEG,
    );
    write_executable(
        &tool_dir.join(FfmpegComponent::Ffprobe.file_name()),
        &fixture_ffprobe_script(),
    );
    let tool_text = tool_dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings.queue.auto_start = false;
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&tool_text));
    match quality_script {
        Some(script) => {
            let quality_dir = fixtures.root().join("quality-tools");
            write_executable(
                &quality_dir.join(FfmpegComponent::Ffmpeg.file_name()),
                script,
            );
            let probe = quality_probe_script
                .map(str::to_owned)
                .unwrap_or_else(fixture_ffprobe_script);
            write_executable(
                &quality_dir.join(FfmpegComponent::Ffprobe.file_name()),
                &probe,
            );
            let quality_text = quality_dir.to_string_lossy().into_owned();
            settings
                .ffmpeg_versions
                .set_feature_dir(FfmpegFeature::Quality, Some(&quality_text));
        }
        None => {
            settings
                .ffmpeg_versions
                .set_feature_dir(FfmpegFeature::Quality, Some(&tool_text));
        }
    }
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    fs::write(
        &paths.settings_file,
        settings.to_json_pretty().expect("序列化设置失败"),
    )
    .expect("写设置文件失败");
}

fn boot_router(fixtures: &Fixtures) -> (Router, StateApp) {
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

fn state_router(fixtures: &Fixtures, quality_script: Option<&str>) -> (Router, StateApp) {
    write_test_settings(fixtures, quality_script);
    boot_router(fixtures)
}

fn state_router_with_probe(
    fixtures: &Fixtures,
    quality_script: Option<&str>,
    quality_probe: Option<&str>,
) -> (Router, StateApp) {
    write_test_settings_with_probe(fixtures, quality_script, quality_probe);
    boot_router(fixtures)
}

fn page_file(fixtures: &Fixtures) -> PathBuf {
    fixtures.data.join("QualityPage.json")
}

fn write_page_document(
    fixtures: &Fixtures,
    config: &QualityPageConfig,
    snapshot: &QualityRunSnapshot,
) {
    fs::write(page_file(fixtures), page_document_json(config, snapshot)).expect("写页面文档失败");
}

fn read_page_document(fixtures: &Fixtures) -> Value {
    let text = fs::read_to_string(page_file(fixtures)).expect("读取页面文件失败");
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("页面文件不是 JSON（{error}）：{text}"))
}

fn temp_entries(fixtures: &Fixtures) -> Vec<String> {
    fs::read_dir(&fixtures.data)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".tmp"))
                .collect()
        })
        .unwrap_or_default()
}

fn media_file(fixtures: &Fixtures, name: &str) -> String {
    let path = fixtures.media.join(name);
    fs::write(&path, b"media").expect("写媒体文件失败");
    path.to_string_lossy().into_owned()
}

fn media_path(fixtures: &Fixtures, name: &str) -> String {
    fixtures.media.join(name).to_string_lossy().into_owned()
}

fn page_config(reference: &str, candidate: &str, metric_flags: [bool; 4]) -> Value {
    json!({
        "reference": reference,
        "candidates": [candidate],
        "metric_flags": metric_flags,
        "sampling_flags": [false, false, false, false],
        "thresholds": ["0.1", "0.001", "0.1", "0.1"],
        "model": {"label": "AUTO", "cuda": false, "local": false},
        "local_models": [],
        "chart_metric": 0
    })
}

/// 质量媒体信息（2 帧：0.08s @ 25fps）。
fn quality_media_value() -> Value {
    let mut media: Value = serde_json::from_str(QUALITY_MEDIA_FIXTURE).expect("质量媒体 fixture");
    media["format"]["duration"] = json!("0.080000");
    media
}

fn quality_run_request(
    reference: &str,
    candidate: &str,
    metrics: &[&str],
    preserve_existing: bool,
    page_config: Option<Value>,
) -> Value {
    quality_run_request_sampling(
        reference,
        candidate,
        metrics,
        preserve_existing,
        page_config,
        false,
    )
}

/// 质量 run 请求；`sampling=true` 时使用默认 2SE 阈值（触发时间轴 ffprobe 扫描）。
fn quality_run_request_sampling(
    reference: &str,
    candidate: &str,
    metrics: &[&str],
    preserve_existing: bool,
    page_config: Option<Value>,
    sampling: bool,
) -> Value {
    let media = quality_media_value();
    let thresholds = if sampling {
        json!({"psnr": 0.1, "ssim": 0.001, "vmaf": 0.1, "xpsnr": 0.1})
    } else {
        json!({"psnr": 0.0, "ssim": 0.0, "vmaf": 0.0, "xpsnr": 0.0})
    };
    let mut request = json!({
        "reference": reference,
        "reference_media": media.clone(),
        "candidates": [{"path": candidate, "media": media}],
        "metrics": metrics,
        "sampling": sampling,
        "thresholds": thresholds,
        "preserve_existing": preserve_existing
    });
    if let Some(config) = page_config {
        request["page_config"] = config;
    }
    request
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

/// 带会话/CSRF/Origin 的写请求（可选 content-type 与原始 JSON 字符串）。
async fn authed_send(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: &str,
    origin: Option<&str>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("x-csrf-token", session.csrf.clone());
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    router
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_owned()))
                .expect("构造测试请求失败"),
        )
        .await
        .expect("路由服务返回错误")
}

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: &Value,
) -> Response {
    authed_send(
        router,
        session,
        method,
        uri,
        Some("application/json"),
        &body.to_string(),
        Some(ORIGIN),
    )
    .await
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

async fn expect_204(response: Response) {
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

async fn wait_terminal(
    router: &Router,
    session: &SessionCookie,
    run_id: &str,
    timeout: Duration,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let status =
            ok_json(authed_get(router, session, &format!("/api/v1/tools/runs/{run_id}")).await)
                .await;
        if status["state"] != "running" {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "等待运行 {run_id} 终态超时：{status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn seed_evaluation_page(fixtures: &Fixtures) -> (String, String) {
    let reference = media_file(fixtures, "ref.mkv");
    let candidate = media_file(fixtures, "dist.mkv");
    let config = QualityPageConfig {
        reference: "/videos/old.mkv".to_owned(),
        candidates: vec![candidate.clone()],
        ..QualityPageConfig::default()
    };
    let mut cells: [QualityCellSnapshot; 4] = Default::default();
    cells[0] = QualityCellSnapshot {
        state: QualityCellState::Done,
        summary: Some(41.0),
        frames: vec![(0, 41.0), (1, 42.0)],
        processed_frames: 2,
        frame_step: 1,
        ..QualityCellSnapshot::default()
    };
    let snapshot = QualityRunSnapshot {
        finished: true,
        reference: "/videos/old.mkv".to_owned(),
        metrics: vec![QualityMetric::Psnr],
        files: vec![QualityFileSnapshot {
            path: candidate.clone(),
            state: QualityCellState::Done,
            fps: 25.0,
            cells,
            ..QualityFileSnapshot::default()
        }],
        ..QualityRunSnapshot::default()
    };
    write_page_document(fixtures, &config, &snapshot);
    (reference, candidate)
}

// ---------------------------------------------------------------------------
// 1) 鉴权 / CSRF / Origin / 405
// ---------------------------------------------------------------------------

#[tokio::test]
async fn quality_page_routes_enforce_auth_csrf_origin_and_methods() {
    let fixtures = Fixtures::new("quality-page-auth", true);
    let (router, _app) = state_router(&fixtures, None);
    let write_routes = [
        (Method::PUT, "/api/v1/quality/page/config"),
        (Method::POST, "/api/v1/quality/page/clear"),
        (Method::POST, "/api/v1/quality/page/remove"),
    ];
    // 未认证：GET/PUT/POST 全部 401 unauthenticated。
    let response = send(
        &router,
        Method::GET,
        "/api/v1/quality/page",
        &[],
        Body::empty(),
    )
    .await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;
    for (method, uri) in &write_routes {
        let response = send(
            &router,
            method.clone(),
            uri,
            &[("content-type", "application/json")],
            Body::from("{}"),
        )
        .await;
        expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;
    }

    let session = login_anonymous(&router).await;
    // GET 免 CSRF/Origin；响应 no-store。
    let response = authed_get(&router, &session, "/api/v1/quality/page").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), Some("no-store"));

    // 写方法缺 CSRF → 403 csrf_failed（不执行动作）。
    for (method, uri) in &write_routes {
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
    }
    // 错误 CSRF → 403 csrf_failed。
    let response = send_authed(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        HOST,
        Some(ORIGIN),
        Some("wrong-token-value"),
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "csrf_failed").await;

    // 错误 Origin → 403 origin_not_allowed。
    let response = authed_send_with_csrf(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        Some("application/json"),
        "{}",
        Some("http://evil.test"),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "origin_not_allowed").await;

    // 已知路径错误方法 → 405 method_not_allowed（JSON 信封）。
    for (method, uri) in [
        (Method::POST, "/api/v1/quality/page"),
        (Method::DELETE, "/api/v1/quality/page/config"),
        (Method::GET, "/api/v1/quality/page/clear"),
        (Method::PUT, "/api/v1/quality/page/remove"),
    ] {
        let response = send_authed(
            &router,
            &session,
            method,
            uri,
            HOST,
            Some(ORIGIN),
            Some(&session.csrf),
            Body::empty(),
        )
        .await;
        expect_error(
            response,
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
        )
        .await;
    }
}

/// 带会话与给定 CSRF/Origin 的原始写请求（便于验证错误 CSRF/Origin）。
async fn authed_send_with_csrf(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: &str,
    origin: Option<&str>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("x-csrf-token", session.csrf.clone());
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    router
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_owned()))
                .expect("构造测试请求失败"),
        )
        .await
        .expect("路由服务返回错误")
}

// ---------------------------------------------------------------------------
// 2) GET 空态 / 文件不存在不创建
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_empty_page_returns_null_document_and_actions_do_not_create_file() {
    let fixtures = Fixtures::new("quality-page-empty", true);
    let (router, _app) = state_router(&fixtures, None);
    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/quality/page").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header(&response, "cache-control"), Some("no-store"));
    assert_eq!(
        read_json(response).await,
        json!({
            "document": null,
            "active_run_id": null,
            "evaluation_run_id": null,
            "blocked": null
        })
    );
    assert!(!page_file(&fixtures).exists(), "GET 不得创建页面文件");

    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/quality/page/clear",
            &json!({}),
        )
        .await,
    )
    .await;
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/quality/page/remove",
            &json!({"all": true}),
        )
        .await,
    )
    .await;
    assert!(!page_file(&fixtures).exists(), "空页面动作不得创建页面文件");
}

// ---------------------------------------------------------------------------
// 3) PUT 配置：创建/迁移/保留 evaluation/形状/体限
// ---------------------------------------------------------------------------

#[tokio::test]
async fn put_config_creates_v4_document_and_migrates_legacy_fields() {
    let fixtures = Fixtures::new("quality-page-put-create", true);
    let (router, _app) = state_router(&fixtures, None);
    let session = login_anonymous(&router).await;
    let candidate = media_file(&fixtures, "a.mkv");
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        &json!({
            "reference": "/videos/ref.mkv",
            "candidates": [candidate],
            "start": "00:05",
            "duration": "10",
            "metric_flags": [true, false, true, false],
            "chart_metric": 9
        }),
    )
    .await;
    expect_204(response).await;
    assert!(page_file(&fixtures).exists(), "首次 PUT 应创建标准 v4 文档");
    let disk = read_page_document(&fixtures);
    assert_eq!(disk["version"], json!(4));
    assert_eq!(disk["reference"], json!("/videos/ref.mkv"));
    assert_eq!(disk["head"], json!("00:05"));
    assert_eq!(disk["tail"], json!("15"));
    assert!(disk.get("start").is_none() && disk.get("duration").is_none());
    assert_eq!(disk["chart_metric"], json!(3), "越界 chart_metric 夹紧");
    assert_eq!(disk["evaluation"]["files"], json!([]));
    assert_eq!(disk["evaluation"]["running"], json!(false));
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["document"], disk);
    assert_eq!(view["active_run_id"], Value::Null);
    assert_eq!(view["evaluation_run_id"], Value::Null);
    assert_eq!(view["blocked"], Value::Null);
    assert!(temp_entries(&fixtures).is_empty());
}

#[tokio::test]
async fn put_config_preserves_existing_evaluation_frames() {
    let fixtures = Fixtures::new("quality-page-put-preserve", true);
    write_test_settings(&fixtures, None);
    let (_, candidate) = seed_evaluation_page(&fixtures);
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        &json!({
            "reference": "/videos/new-ref.mkv",
            "candidates": [candidate],
            "metric_flags": [false, true, true, true],
            "sampling_flags": [false, true, true, true],
            "trim_outliers": true,
            "subsample_index": 3
        }),
    )
    .await;
    expect_204(response).await;
    let disk = read_page_document(&fixtures);
    assert_eq!(disk["reference"], json!("/videos/new-ref.mkv"));
    assert_eq!(disk["trim_outliers"], json!(true));
    assert_eq!(disk["subsample_index"], json!(3));
    let results = &disk["evaluation"]["files"][0]["results"];
    assert_eq!(results["PSNR"]["status"], json!("done"));
    assert_eq!(results["PSNR"]["frames"], json!([41.0, 42.0]));
    assert_eq!(results["PSNR"]["frame_numbers"], json!([0, 1]));
    assert_eq!(results["PSNR"]["summary"], json!(41.0));
    assert_eq!(disk["evaluation"]["reference"], json!("/videos/old.mkv"));
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["document"], disk);
}

#[tokio::test]
async fn put_config_rejects_invalid_shapes_reserved_keys_and_oversized_body() {
    let fixtures = Fixtures::new("quality-page-put-invalid", true);
    let (router, _app) = state_router(&fixtures, None);
    let session = login_anonymous(&router).await;
    let uri = "/api/v1/quality/page/config";

    // 顶层非对象 / 保留键 → 422 invalid_request。
    for body in [
        json!([]),
        json!(null),
        json!("text"),
        json!({"reference": "/a.mkv", "version": 4}),
        json!({"reference": "/a.mkv", "evaluation": {}}),
    ] {
        let response = authed_json(&router, &session, Method::PUT, uri, &body).await;
        let error = expect_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty())
        );
    }
    // JSON 语法错误 → 400 invalid_json；缺 Content-Type → 415。
    let response = authed_send(
        &router,
        &session,
        Method::PUT,
        uri,
        Some("application/json"),
        "{",
        Some(ORIGIN),
    )
    .await;
    expect_error(response, StatusCode::BAD_REQUEST, "invalid_json").await;
    let response = authed_send(
        &router,
        &session,
        Method::PUT,
        uri,
        None,
        "{}",
        Some(ORIGIN),
    )
    .await;
    expect_error(
        response,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_media_type",
    )
    .await;
    // 超过 2 MiB → 413 json_too_large。
    let oversized = format!("{{\"reference\":\"{}\"}}", "a".repeat(2 * 1024 * 1024 + 64));
    let response = authed_send(
        &router,
        &session,
        Method::PUT,
        uri,
        Some("application/json"),
        &oversized,
        Some(ORIGIN),
    )
    .await;
    expect_error(response, StatusCode::PAYLOAD_TOO_LARGE, "json_too_large").await;
    assert!(
        !page_file(&fixtures).exists(),
        "被拒绝的 PUT 不得创建/改写页面文件"
    );
}

// ---------------------------------------------------------------------------
// 4) blocked（损坏/非法/高版本）与读取 IO 失败
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_reports_blocked_documents_and_page_writes_are_rejected() {
    let cases = [
        ("corrupt", "{broken json".to_owned(), "corrupt"),
        ("invalid", json!({"version": "4"}).to_string(), "invalid"),
        (
            "invalid-evaluation",
            json!({"version": 4, "evaluation": []}).to_string(),
            "invalid",
        ),
        (
            "newer",
            json!({"version": 5, "reference": "/videos/ref.mkv"}).to_string(),
            "version_newer",
        ),
    ];
    for (tag, content, expected_reason) in cases {
        let fixtures = Fixtures::new(&format!("quality-page-blocked-{tag}"), true);
        write_test_settings(&fixtures, None);
        fs::write(page_file(&fixtures), &content).expect("写损坏页面");
        let (router, _app) = boot_router(&fixtures);
        let session = login_anonymous(&router).await;
        let response = authed_get(&router, &session, "/api/v1/quality/page").await;
        assert_eq!(response.status(), StatusCode::OK, "{tag}: blocked 仍是 200");
        assert_eq!(header(&response, "cache-control"), Some("no-store"));
        let view = read_json(response).await;
        assert_eq!(view["document"], Value::Null, "{tag}");
        assert_eq!(view["active_run_id"], Value::Null, "{tag}");
        assert_eq!(view["evaluation_run_id"], Value::Null, "{tag}");
        assert_eq!(view["blocked"]["reason"], json!(expected_reason), "{tag}");
        let message = view["blocked"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{tag}: blocked 缺消息"));
        assert!(!message.is_empty(), "{tag}");
        if expected_reason == "version_newer" {
            assert!(message.contains("版本较新"), "{tag}: {message}");
        }

        // PUT 配置 → 409 conflict + 保留原文件提示；不修改文件。
        let response = authed_json(
            &router,
            &session,
            Method::PUT,
            "/api/v1/quality/page/config",
            &json!({"reference": "/videos/new.mkv", "candidates": []}),
        )
        .await;
        let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
        assert_eq!(
            error["error"]["details"]["reason"],
            json!("quality_page_blocked")
        );
        assert_eq!(
            error["error"]["message"],
            json!("质量评测页面状态文件损坏或版本不兼容，已保留原文件并暂停自动保存。")
        );
        // clear / remove → 409 conflict。
        let response = authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/quality/page/clear",
            &json!({}),
        )
        .await;
        let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
        assert_eq!(
            error["error"]["details"]["reason"],
            json!("quality_page_blocked")
        );
        let response = authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/quality/page/remove",
            &json!({"all": true}),
        )
        .await;
        let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
        assert_eq!(
            error["error"]["details"]["reason"],
            json!("quality_page_blocked")
        );
        assert_eq!(
            fs::read_to_string(page_file(&fixtures)).expect("读页面"),
            content,
            "{tag}: 原文件必须保留"
        );
        assert!(temp_entries(&fixtures).is_empty(), "{tag}");
    }
}

#[tokio::test]
async fn get_returns_500_when_page_read_fails_without_leaking_paths() {
    let fixtures = Fixtures::new("quality-page-read-fail", true);
    write_test_settings(&fixtures, None);
    let page_dir = page_file(&fixtures);
    fs::create_dir(&page_dir).expect("创建与页面同名的目录以制造读取 IO 失败");
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/quality/page").await;
    let error = expect_error(response, StatusCode::INTERNAL_SERVER_ERROR, "internal").await;
    assert_eq!(error["error"]["message"], json!("读取质量评测页面状态失败"));
    let message = error["error"]["message"].as_str().expect("消息");
    let data_text = fixtures.data.to_string_lossy();
    assert!(
        !message.contains(data_text.as_ref()),
        "错误不得回显数据目录路径：{message}"
    );
    // 写操作同样 500 且不触碰该目录。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        &json!({"reference": "/videos/ref.mkv"}),
    )
    .await;
    let error = expect_error(response, StatusCode::INTERNAL_SERVER_ERROR, "internal").await;
    assert_eq!(error["error"]["message"], json!("保存质量评测页面状态失败"));
    assert!(page_dir.is_dir(), "读取失败时不得覆盖/删除原路径");
}

// ---------------------------------------------------------------------------
// 5) 质量运行中的配置冻结与 page_config
// ---------------------------------------------------------------------------

#[tokio::test]
async fn active_quality_run_freezes_config_and_get_reports_running_state() {
    let fixtures = Fixtures::new("quality-page-active-run", true);
    let (router, _app) = state_router_with_probe(
        &fixtures,
        Some(&quality_failing_script()),
        Some(&slow_quality_probe_script()),
    );
    let session = login_anonymous(&router).await;
    let reference = media_file(&fixtures, "ref.mkv");
    let candidate = media_file(&fixtures, "dist.mkv");
    let config = page_config(&reference, &candidate, [true, false, false, false]);
    let request =
        quality_run_request_sampling(&reference, &candidate, &["psnr"], false, Some(config), true);
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request,
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["kind"], json!("run"));
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();

    // 运行中 GET：active_run_id/evaluation_run_id 指向 run，running 保留，page_config 已写。
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["active_run_id"], json!(run_id));
    assert_eq!(view["evaluation_run_id"], json!(run_id));
    assert_eq!(view["blocked"], Value::Null);
    let doc = &view["document"];
    assert_eq!(doc["reference"], json!(reference));
    assert_eq!(doc["candidates"], json!([candidate]));
    assert_eq!(doc["evaluation"]["running"], json!(true));
    assert_eq!(doc["evaluation"]["finished"], json!(false));

    // 运行中 PUT/clear/remove 全部 409 conflict；不得改写配置/记录（运行自身仍可推进状态）。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        &json!({"reference": "/videos/blocked-change.mkv", "candidates": [candidate]}),
    )
    .await;
    let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
    assert_eq!(
        error["error"]["details"]["reason"],
        json!("quality_run_active")
    );
    assert_eq!(
        error["error"]["message"],
        json!("质量评测正在运行，暂不能保存页面配置")
    );
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/quality/page/clear",
        &json!({}),
    )
    .await;
    let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
    assert_eq!(
        error["error"]["details"]["reason"],
        json!("quality_run_active")
    );
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/quality/page/remove",
        &json!({"all": true}),
    )
    .await;
    let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
    assert_eq!(
        error["error"]["details"]["reason"],
        json!("quality_run_active")
    );
    let after_rejected = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(
        after_rejected["document"]["reference"],
        json!(reference),
        "被拒绝的 PUT 不得修改配置"
    );
    assert_eq!(
        after_rejected["document"]["candidates"],
        json!([candidate]),
        "被拒绝的 remove/clear 不得移除候选/文件"
    );
    assert_eq!(
        after_rejected["document"]["evaluation"]["files"][0]["path"],
        json!(candidate),
        "被拒绝的 clear/remove 不得清空记录"
    );
    let running_file = fs::read_to_string(page_file(&fixtures)).expect("读页面");
    assert!(
        !running_file.contains("/videos/blocked-change.mkv"),
        "被拒绝的 PUT 不得写入页面文件"
    );

    // 终态后：active 清空、evaluation_run_id 保留、running=false；配置可再次保存。
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(20)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["active_run_id"], Value::Null);
    assert_eq!(view["evaluation_run_id"], json!(run_id));
    assert_eq!(view["document"]["evaluation"]["running"], json!(false));
    assert_eq!(view["document"]["evaluation"]["finished"], json!(true));
    assert_eq!(
        view["document"]["evaluation"]["files"][0]["results"]["PSNR"]["status"],
        json!("failed"),
        "假 ffmpeg 失败应记录为 failed：{view}"
    );
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        &json!({"reference": "/videos/after-run.mkv", "candidates": [candidate]}),
    )
    .await;
    expect_204(response).await;
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(
        view["document"]["reference"],
        json!("/videos/after-run.mkv")
    );
    assert_eq!(
        view["document"]["evaluation"]["files"][0]["results"]["PSNR"]["status"],
        json!("failed"),
        "终态后保存配置仍保留 evaluation"
    );
}

// ---------------------------------------------------------------------------
// 6) clear / remove 语义与形状错误
// ---------------------------------------------------------------------------

#[tokio::test]
async fn clear_and_remove_update_config_and_evaluation_without_touching_media() {
    let fixtures = Fixtures::new("quality-page-clear-remove", true);
    write_test_settings(&fixtures, None);
    let a = media_file(&fixtures, "a.mkv");
    let b = media_file(&fixtures, "b.mkv");
    let config = QualityPageConfig {
        reference: "/videos/ref.mkv".to_owned(),
        candidates: vec![a.clone(), b.clone()],
        ..QualityPageConfig::default()
    };
    let mut a_cells: [QualityCellSnapshot; 4] = Default::default();
    a_cells[0] = QualityCellSnapshot {
        state: QualityCellState::Done,
        summary: Some(41.0),
        frames: vec![(0, 41.0), (1, 42.0)],
        processed_frames: 2,
        frame_step: 1,
        ..QualityCellSnapshot::default()
    };
    let mut b_cells: [QualityCellSnapshot; 4] = Default::default();
    b_cells[0] = QualityCellSnapshot {
        state: QualityCellState::Failed,
        error: "旧失败".to_owned(),
        frame_step: 1,
        ..QualityCellSnapshot::default()
    };
    let snapshot = QualityRunSnapshot {
        finished: true,
        reference: "/videos/ref.mkv".to_owned(),
        metrics: vec![QualityMetric::Psnr],
        files: vec![
            QualityFileSnapshot {
                path: a.clone(),
                state: QualityCellState::Done,
                fps: 25.0,
                cells: a_cells,
                ..QualityFileSnapshot::default()
            },
            QualityFileSnapshot {
                path: b.clone(),
                state: QualityCellState::Failed,
                fps: 25.0,
                cells: b_cells,
                ..QualityFileSnapshot::default()
            },
        ],
        ..QualityRunSnapshot::default()
    };
    write_page_document(&fixtures, &config, &snapshot);
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;
    let clear_uri = "/api/v1/quality/page/clear";
    let remove_uri = "/api/v1/quality/page/remove";

    // 清除单个文件记录：只清匹配文件，保留候选/配置与其它文件。
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            clear_uri,
            &json!({"path": b}),
        )
        .await,
    )
    .await;
    let doc = read_page_document(&fixtures);
    assert_eq!(
        doc["evaluation"]["files"][0]["results"]["PSNR"]["status"],
        json!("done")
    );
    assert_eq!(
        doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
        json!([41.0, 42.0])
    );
    assert_eq!(doc["evaluation"]["files"][1]["status"], json!("waiting"));
    assert_eq!(doc["evaluation"]["files"][1]["recent_error"], json!(""));
    assert!(
        doc["evaluation"]["files"][1]["results"]
            .as_object()
            .is_none_or(|results| results.is_empty()),
        "清除记录应清空 cell 数据：{}",
        doc["evaluation"]["files"][1]
    );
    assert_eq!(doc["candidates"], json!([a, b]));
    // 不存在的 path：幂等 204 且不写盘。
    let before = fs::read(page_file(&fixtures)).expect("读页面");
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            clear_uri,
            &json!({"path": "/videos/absent.mkv"}),
        )
        .await,
    )
    .await;
    assert_eq!(fs::read(page_file(&fixtures)).expect("读页面"), before);

    // 清除全部记录（省略 path / null）：保留候选，清空所有 cell。
    expect_204(authed_json(&router, &session, Method::POST, clear_uri, &json!({})).await).await;
    let doc = read_page_document(&fixtures);
    assert_eq!(doc["candidates"], json!([a, b]));
    assert_eq!(doc["evaluation"]["files"][0]["status"], json!("waiting"));
    assert_eq!(doc["evaluation"]["files"][1]["status"], json!("waiting"));
    assert!(
        doc["evaluation"]["files"][0]["results"]
            .as_object()
            .is_none_or(|results| results.is_empty())
    );

    // 移除单个文件：候选与 evaluation 同时移除；不触碰媒体文件。
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            remove_uri,
            &json!({"paths": [b]}),
        )
        .await,
    )
    .await;
    let doc = read_page_document(&fixtures);
    assert_eq!(doc["candidates"], json!([a]));
    assert_eq!(
        doc["evaluation"]["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|file| file["path"].as_str().expect("path").to_owned())
            .collect::<Vec<_>>(),
        vec![a.clone()]
    );
    assert!(fixtures.media.join("a.mkv").is_file());
    assert!(fixtures.media.join("b.mkv").is_file());
    // 空 paths / 不存在路径：幂等 no-op。
    let before = fs::read(page_file(&fixtures)).expect("读页面");
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            remove_uri,
            &json!({"paths": []}),
        )
        .await,
    )
    .await;
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            remove_uri,
            &json!({"paths": ["/videos/absent.mkv"]}),
        )
        .await,
    )
    .await;
    assert_eq!(fs::read(page_file(&fixtures)).expect("读页面"), before);
    // all=true：移除全部候选与文件（忽略 paths）。
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            remove_uri,
            &json!({"all": true}),
        )
        .await,
    )
    .await;
    let doc = read_page_document(&fixtures);
    assert_eq!(doc["candidates"], json!([]));
    assert_eq!(doc["evaluation"]["files"], json!([]));
    assert!(fixtures.media.join("a.mkv").is_file() && fixtures.media.join("b.mkv").is_file());

    // 形状错误 → 422 invalid_request。
    for (method, uri, body) in [
        (Method::POST, clear_uri, json!({"path": 5})),
        (
            Method::POST,
            clear_uri,
            json!({"path": "/a.mkv", "extra": 1}),
        ),
        (Method::POST, clear_uri, json!([])),
        (Method::POST, remove_uri, json!({})),
        (Method::POST, remove_uri, json!({"all": "true"})),
        (Method::POST, remove_uri, json!({"paths": "a.mkv"})),
        (Method::POST, remove_uri, json!({"all": true, "extra": 1})),
        (Method::POST, remove_uri, json!([])),
    ] {
        let response = authed_json(&router, &session, method, uri, &body).await;
        expect_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
    }
    assert!(temp_entries(&fixtures).is_empty());
}

// ---------------------------------------------------------------------------
// 7) run：page_config 提取/形状校验/plan 忽略/preserve
// ---------------------------------------------------------------------------

#[tokio::test]
async fn run_extracts_page_config_before_dto_and_rejects_invalid_shapes() {
    let fixtures = Fixtures::new("quality-page-run-config-shape", true);
    let script = quality_failing_script();
    let (router, _app) = state_router(&fixtures, Some(&script));
    let session = login_anonymous(&router).await;
    let reference = media_file(&fixtures, "ref.mkv");
    let candidate = media_file(&fixtures, "dist.mkv");
    let invalid_configs = [
        json!([]),
        json!("text"),
        json!(5),
        json!({"version": 4}),
        json!({"evaluation": {}}),
    ];
    for invalid in invalid_configs {
        let request = quality_run_request(&reference, &candidate, &["psnr"], false, Some(invalid));
        let response = authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/run",
            &request,
        )
        .await;
        expect_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
    }
    assert!(
        !page_file(&fixtures).exists(),
        "非法 page_config 必须在启动前拒绝且不创建页面文件"
    );

    // plan 忽略 page_config（即使形状非法也不影响规划）。
    let plan_request =
        quality_run_request(&reference, &candidate, &["psnr"], false, Some(json!([])));
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/plan",
        &plan_request,
    )
    .await;
    let plan = ok_json(response).await;
    assert_eq!(
        plan["errors"],
        json!([]),
        "plan 不应受 page_config 影响：{plan}"
    );
    assert_eq!(plan["commands"].as_array().map(Vec::len), Some(1));
    assert!(!page_file(&fixtures).exists(), "plan 不得写页面文件");

    // page_config 为 null 视为未提供：run 正常启动。
    let request = quality_run_request(&reference, &candidate, &["psnr"], false, Some(Value::Null));
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request,
    )
    .await;
    let body = ok_json(response).await;
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(15)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");
}

#[tokio::test]
async fn run_preserve_existing_keeps_done_cells_and_passes_page_config() {
    let fixtures = Fixtures::new("quality-page-run-preserve", true);
    write_test_settings(&fixtures, Some(&quality_failing_script()));
    let reference = media_file(&fixtures, "ref.mkv");
    let new_reference = media_file(&fixtures, "ref2.mkv");
    let candidate = media_file(&fixtures, "dist.mkv");
    let config = QualityPageConfig {
        reference: "/videos/old.mkv".to_owned(),
        candidates: vec![candidate.clone()],
        ..QualityPageConfig::default()
    };
    let mut cells: [QualityCellSnapshot; 4] = Default::default();
    cells[0] = QualityCellSnapshot {
        state: QualityCellState::Done,
        summary: Some(41.0),
        frames: vec![(0, 41.0), (1, 42.0)],
        processed_frames: 2,
        frame_step: 1,
        ..QualityCellSnapshot::default()
    };
    let snapshot = QualityRunSnapshot {
        finished: true,
        reference: "/videos/old.mkv".to_owned(),
        metrics: vec![QualityMetric::Psnr],
        files: vec![QualityFileSnapshot {
            path: candidate.clone(),
            state: QualityCellState::Done,
            fps: 25.0,
            cells,
            ..QualityFileSnapshot::default()
        }],
        ..QualityRunSnapshot::default()
    };
    write_page_document(&fixtures, &config, &snapshot);
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;

    // 不覆盖：请求只跑 SSIM（假 ffmpeg 失败），page_config 更新 reference。
    let page = page_config(&new_reference, &candidate, [false, true, false, false]);
    let request = quality_run_request(&reference, &candidate, &["ssim"], true, Some(page));
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request,
    )
    .await;
    let body = ok_json(response).await;
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(15)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["evaluation_run_id"], json!(run_id));
    assert_eq!(view["active_run_id"], Value::Null);
    assert_eq!(
        view["document"]["reference"],
        json!(new_reference),
        "page_config 在运行前写入页面配置"
    );
    let results = &view["document"]["evaluation"]["files"][0]["results"];
    assert_eq!(
        results["PSNR"]["status"],
        json!("done"),
        "preserve_existing 保留已有 Done 成绩：{results}"
    );
    assert_eq!(results["PSNR"]["frames"], json!([41.0, 42.0]));
    assert_eq!(results["SSIM"]["status"], json!("failed"), "{results}");
    assert_eq!(view["document"]["evaluation"]["finished"], json!(true));

    // 非「不覆盖」：重新运行后旧 PSNR 成绩被重置（未选指标保持等待不写入）。
    let page = page_config(&new_reference, &candidate, [false, true, false, false]);
    let request = quality_run_request(&reference, &candidate, &["ssim"], false, Some(page));
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request,
    )
    .await;
    let body = ok_json(response).await;
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(15)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    let results = &view["document"]["evaluation"]["files"][0]["results"];
    assert!(
        results.get("PSNR").is_none(),
        "覆盖运行应重置旧 PSNR 成绩：{results}"
    );
    assert_eq!(results["SSIM"]["status"], json!("failed"), "{results}");
}

// ---------------------------------------------------------------------------
// 8) 单活动质量运行守卫（串行 409 + 并发只允许一个）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn quality_run_single_active_guard_rejects_second_run_and_keeps_config() {
    let fixtures = Fixtures::new("quality-page-single-run", true);
    let (router, _app) = state_router_with_probe(
        &fixtures,
        Some(&quality_failing_script()),
        Some(&slow_quality_probe_script()),
    );
    let session = login_anonymous(&router).await;
    let reference = media_file(&fixtures, "ref.mkv");
    let candidate = media_file(&fixtures, "dist.mkv");
    let first_config = page_config(&reference, &candidate, [true, false, false, false]);
    let request = quality_run_request_sampling(
        &reference,
        &candidate,
        &["psnr"],
        false,
        Some(first_config),
        true,
    );
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request,
    )
    .await;
    let body = ok_json(response).await;
    let first_id = body["run_id"].as_str().expect("run_id").to_owned();

    // 运行中第二个 run → 409 conflict「已有质量评测正在运行」；其 page_config 不写入。
    let second_config = json!({
        "reference": "/videos/second.mkv",
        "candidates": [candidate],
        "metric_flags": [true, false, false, false],
        "sampling_flags": [false, false, false, false],
        "thresholds": ["0.1", "0.001", "0.1", "0.1"],
        "model": {"label": "AUTO", "cuda": false, "local": false},
        "local_models": [],
        "chart_metric": 0
    });
    let second_request = quality_run_request_sampling(
        &reference,
        &candidate,
        &["psnr"],
        false,
        Some(second_config),
        true,
    );
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &second_request,
    )
    .await;
    let error = expect_error(response, StatusCode::CONFLICT, "conflict").await;
    assert_eq!(error["error"]["message"], json!("已有质量评测正在运行"));
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["active_run_id"], json!(first_id));
    assert_eq!(
        view["document"]["reference"],
        json!(reference),
        "被拒绝请求的 page_config 不得覆盖页面配置"
    );
    let status = wait_terminal(&router, &session, &first_id, Duration::from_secs(20)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");

    // 并发两个 run：恰好一个 200、一个 409；配置为成功者提交的 page_config。
    let reference_a = media_file(&fixtures, "ref-a.mkv");
    let reference_b = media_file(&fixtures, "ref-b.mkv");
    let request_a = quality_run_request_sampling(
        &reference_a,
        &candidate,
        &["psnr"],
        false,
        Some(page_config(
            &reference_a,
            &candidate,
            [true, false, false, false],
        )),
        true,
    );
    let request_b = quality_run_request_sampling(
        &reference_b,
        &candidate,
        &["psnr"],
        false,
        Some(page_config(
            &reference_b,
            &candidate,
            [true, false, false, false],
        )),
        true,
    );
    let router_a = router.clone();
    let router_b = router.clone();
    let future_a = authed_json(
        &router_a,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request_a,
    );
    let future_b = authed_json(
        &router_b,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request_b,
    );
    let (response_a, response_b) = tokio::join!(future_a, future_b);
    let status_a = response_a.status();
    let status_b = response_b.status();
    let body_a = read_json(response_a).await;
    let body_b = read_json(response_b).await;
    assert_eq!(
        {
            let mut statuses = [status_a, status_b];
            statuses.sort_by_key(|status| status.as_u16());
            statuses
        },
        [StatusCode::OK, StatusCode::CONFLICT],
        "并发质量 run 只能成功一个：a={body_a} b={body_b}"
    );
    let (winner_id, winner_reference) = if status_a == StatusCode::OK {
        (
            body_a["run_id"].as_str().expect("run_id").to_owned(),
            reference_a.clone(),
        )
    } else {
        (
            body_b["run_id"].as_str().expect("run_id").to_owned(),
            reference_b.clone(),
        )
    };
    let loser = if status_a == StatusCode::OK {
        &body_b
    } else {
        &body_a
    };
    assert_eq!(
        loser["error"]["code"],
        json!("conflict"),
        "失败请求应返回 conflict：{loser}"
    );
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["active_run_id"], json!(winner_id));
    assert_eq!(
        view["document"]["reference"],
        json!(winner_reference),
        "仅成功者提交的 page_config 生效"
    );
    let status = wait_terminal(&router, &session, &winner_id, Duration::from_secs(20)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");
    // 终态后再次启动成功（守卫释放）。
    let request = quality_run_request(
        &reference,
        &candidate,
        &["psnr"],
        false,
        Some(page_config(
            &reference,
            &candidate,
            [true, false, false, false],
        )),
    );
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request,
    )
    .await;
    let body = ok_json(response).await;
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(20)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");
}

// ---------------------------------------------------------------------------
// 9) 并发配置写 + 读取：文件始终完整、无临时文件残留
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_config_writes_and_reads_keep_page_file_valid() {
    let fixtures = Fixtures::new("quality-page-concurrent", true);
    write_test_settings(&fixtures, None);
    let (_, candidate) = seed_evaluation_page(&fixtures);
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;
    let mut tasks = Vec::new();
    for index in 0..8 {
        let router = router.clone();
        let session = session.clone();
        let candidate = candidate.clone();
        tasks.push(tokio::spawn(async move {
            for round in 0..10 {
                let body = json!({
                    "reference": format!("/videos/concurrent-{index}-{round}.mkv"),
                    "candidates": [candidate]
                });
                let response = authed_json(
                    &router,
                    &session,
                    Method::PUT,
                    "/api/v1/quality/page/config",
                    &body,
                )
                .await;
                expect_204(response).await;
            }
        }));
    }
    for _ in 0..8 {
        let router = router.clone();
        let session = session.clone();
        tasks.push(tokio::spawn(async move {
            for _ in 0..10 {
                let response = authed_get(&router, &session, "/api/v1/quality/page").await;
                assert_eq!(response.status(), StatusCode::OK);
                let body = read_json(response).await;
                let doc = &body["document"];
                assert_eq!(doc["version"], json!(4));
                assert_eq!(
                    doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
                    json!([41.0, 42.0]),
                    "并发读取不得看到半写/丢失的 evaluation"
                );
            }
        }));
    }
    for task in tasks {
        task.await.expect("并发任务");
    }
    let disk = read_page_document(&fixtures);
    assert_eq!(disk["version"], json!(4));
    assert_eq!(
        disk["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
        json!([41.0, 42.0])
    );
    let reference = disk["reference"].as_str().expect("reference");
    assert!(
        reference.starts_with("/videos/concurrent-"),
        "reference 应是某次并发写入：{reference}"
    );
    assert!(
        temp_entries(&fixtures).is_empty(),
        "并发写入不得遗留临时文件"
    );
}

// ---------------------------------------------------------------------------
// 10) 重启清空 run id / 陈旧 running 归一 / 路径安全
// ---------------------------------------------------------------------------

#[tokio::test]
async fn restart_clears_run_ids_and_preserves_document_results() {
    let fixtures = Fixtures::new("quality-page-restart", true);
    let script = quality_failing_script();
    let (router, app) = state_router(&fixtures, Some(&script));
    let session = login_anonymous(&router).await;
    let reference = media_file(&fixtures, "ref.mkv");
    let candidate = media_file(&fixtures, "dist.mkv");
    let request = quality_run_request(
        &reference,
        &candidate,
        &["psnr"],
        false,
        Some(page_config(
            &reference,
            &candidate,
            [true, false, false, false],
        )),
    );
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/quality/run",
        &request,
    )
    .await;
    let body = ok_json(response).await;
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(15)).await;
    assert_eq!(status["state"], json!("completed"), "{status}");
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["evaluation_run_id"], json!(run_id));
    assert_eq!(view["active_run_id"], Value::Null);
    let before_restart = view["document"].clone();
    assert_eq!(
        before_restart["evaluation"]["files"][0]["results"]["PSNR"]["status"],
        json!("failed")
    );

    // 重启服务（同一数据目录）：run id 元数据清空；文档/结果保留。
    drop(router);
    drop(app);
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["active_run_id"], Value::Null);
    assert_eq!(
        view["evaluation_run_id"],
        Value::Null,
        "重启后 run id 为 null"
    );
    assert_eq!(view["blocked"], Value::Null);
    assert_eq!(view["document"]["evaluation"]["running"], json!(false));
    assert_eq!(
        view["document"]["evaluation"]["files"][0]["results"]["PSNR"]["status"],
        json!("failed"),
        "重启后结果保留"
    );
    assert_eq!(view["document"], before_restart);
}

#[tokio::test]
async fn stale_running_document_is_normalized_to_cancelled_without_rewriting() {
    let fixtures = Fixtures::new("quality-page-stale-running", true);
    write_test_settings(&fixtures, None);
    let candidate = media_file(&fixtures, "dist.mkv");
    let config = QualityPageConfig {
        reference: "/videos/ref.mkv".to_owned(),
        candidates: vec![candidate.clone()],
        ..QualityPageConfig::default()
    };
    let mut cells: [QualityCellSnapshot; 4] = Default::default();
    cells[0] = QualityCellSnapshot {
        state: QualityCellState::Running,
        frames: vec![(0, 41.0)],
        processed_frames: 1,
        frame_step: 1,
        ..QualityCellSnapshot::default()
    };
    let snapshot = QualityRunSnapshot {
        running: true,
        finished: false,
        reference: "/videos/ref.mkv".to_owned(),
        metrics: vec![QualityMetric::Psnr],
        files: vec![QualityFileSnapshot {
            path: candidate,
            state: QualityCellState::Running,
            fps: 25.0,
            cells,
            ..QualityFileSnapshot::default()
        }],
        ..QualityRunSnapshot::default()
    };
    write_page_document(&fixtures, &config, &snapshot);
    let before = fs::read(page_file(&fixtures)).expect("读页面");
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(view["active_run_id"], Value::Null);
    assert_eq!(view["evaluation_run_id"], Value::Null);
    assert_eq!(view["document"]["evaluation"]["running"], json!(false));
    assert_eq!(view["document"]["evaluation"]["finished"], json!(true));
    assert_eq!(view["document"]["evaluation"]["cancelled"], json!(true));
    assert_eq!(
        view["document"]["evaluation"]["files"][0]["status"],
        json!("cancelled")
    );
    assert_eq!(
        view["document"]["evaluation"]["files"][0]["results"]["PSNR"]["status"],
        json!("cancelled")
    );
    assert_eq!(
        fs::read(page_file(&fixtures)).expect("读页面"),
        before,
        "GET 归一不得改写磁盘文件"
    );
}

#[tokio::test]
async fn page_api_does_not_probe_or_touch_paths_outside_media_root() {
    let fixtures = Fixtures::new("quality-page-paths", true);
    write_test_settings(&fixtures, None);
    let canary = fixtures.root().join("canary.txt");
    fs::write(&canary, b"keep-me").expect("写根外金丝雀文件");
    let canary_text = canary.to_string_lossy().into_owned();
    let _missing_in_root = media_path(&fixtures, "missing.mkv");
    let outside_missing = "/definitely/outside/missing.mkv".to_owned();
    let (router, _app) = boot_router(&fixtures);
    let session = login_anonymous(&router).await;

    // PUT 接受任意路径字符串（配置路径只作字符串，不读写/删除）。
    let config = json!({
        "reference": canary_text,
        "candidates": [canary_text, outside_missing, "../relative.mkv"],
        "metric_flags": [true, false, false, false],
        "sampling_flags": [false, false, false, false],
        "thresholds": ["0.1", "0.001", "0.1", "0.1"],
        "model": {"label": "AUTO", "cuda": false, "local": false},
        "local_models": [],
        "chart_metric": 0
    });
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/quality/page/config",
        &config,
    )
    .await;
    expect_204(response).await;
    // GET 视图保留根外/相对路径（不探测）、不创建媒体根内缺失文件。
    let view = ok_json(authed_get(&router, &session, "/api/v1/quality/page").await).await;
    assert_eq!(
        view["document"]["candidates"],
        json!([canary_text, outside_missing, "../relative.mkv"]),
        "媒体根外/相对路径保留且不探测"
    );
    assert_eq!(
        fs::read(&canary).expect("读金丝雀"),
        b"keep-me",
        "配置路径指向的文件不得被读写"
    );
    assert!(!fixtures.media.join("missing.mkv").exists());

    // clear/remove 只操作文档数组，不删除/创建配置路径对应文件。
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/quality/page/clear",
            &json!({"path": canary_text}),
        )
        .await,
    )
    .await;
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/quality/page/remove",
            &json!({"paths": [canary_text, "/etc/passwd", "../relative.mkv"]}),
        )
        .await,
    )
    .await;
    assert_eq!(
        fs::read(&canary).expect("读金丝雀"),
        b"keep-me",
        "remove 不得删除配置路径指向的文件"
    );
    let doc = read_page_document(&fixtures);
    assert_eq!(
        doc["candidates"],
        json!([outside_missing]),
        "remove 仅按精确字符串从文档移除"
    );
    assert!(
        !Path::new("/definitely/outside/missing.mkv").exists(),
        "不得探测/创建媒体根外路径"
    );
    // clear 全部 + remove 全部后仍不动金丝雀。
    expect_204(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/quality/page/remove",
            &json!({"all": true}),
        )
        .await,
    )
    .await;
    assert_eq!(fs::read(&canary).expect("读金丝雀"), b"keep-me");
    assert!(temp_entries(&fixtures).is_empty());
}
