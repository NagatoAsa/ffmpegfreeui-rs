//! 基准测试 API 集成测试（`/api/v1/benchmark/runs*`）。
//!
//! - `POST /benchmark/runs`：`{preset, resolution_index}` 两字段均必填；preset 必须可反序列化
//!   且可用于生成基准命令；resolution_index 范围 0..RESOLUTIONS.len()；成功 202 `{run_id}`；
//! - `GET /benchmark/runs/{id}`：`BenchmarkRunDto`；未知 id 404 `run_not_found`；
//! - `DELETE /benchmark/runs/{id}`：运行中取消 204；终态 409 `conflict`；未知 id 404；
//! - 基准进程经生产 `ProcessRunner` 运行**假 ffmpeg 脚本**（忽略真实编码器；确定性完成/取消），
//!   启动前由共享 `FfmpegService` 同步功能路径（`/ffmpeg/versions` 更新后下一次基准生效）；
//! - 写路由需 CSRF+Origin；全部路由需会话；关闭时 `BenchmarkService::shutdown` 取消运行并清理。

mod support;

use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::{FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_service::api::monitor::MonitorDto;
use ffmpegfreeui_rs_service::monitor::MonitorSource;
use ffmpegfreeui_rs_web::{AppState, AuthService, build_router};
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 假监控源（基准进程资源采样默认无数据；不触发平台采样）。
struct NoSampleSource;

impl MonitorSource for NoSampleSource {
    fn sample(&self, _data_dir: &Path) -> MonitorDto {
        MonitorDto::default()
    }
}

/// 持有可观察 `AppState` 与数据目录锁；Drop 时先取消后台服务（含基准）再停止运行时/释放锁。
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

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// 假 ffmpeg：仅对基准调用（参数含 `testsrc2`）记录启动信息并输出 5 帧后退出 0；
/// 其它调用（如后台 VMAF 扫描/能力探测）静默退出 0，避免干扰基准测试。
fn completing_script(marker: &Path) -> String {
    let marker = shell_quote(marker);
    format!(
        r#"#!/bin/sh
case "$*" in
  *testsrc2*)
    printf 'program: %s\n' "$0" >> {marker}
    printf 'pwd: %s\n' "$(pwd)" >> {marker}
    printf 'args: %s\n' "$*" >> {marker}
    for i in 1 2 3 4 5; do
      echo "frame=$i"
      sleep 0.02
    done
    exit 0
    ;;
  *) exit 0 ;;
esac
"#
    )
}

/// 假 ffmpeg：对基准调用保持运行直到被取消/终止；其它调用静默退出 0。
const SILENT_BENCHMARK_SCRIPT: &str = r#"#!/bin/sh
case "$*" in
  *testsrc2*) exec sleep 30 ;;
  *) exit 0 ;;
esac
"#;

fn write_ffmpeg_dir(dir: &Path, script: &str) {
    write_executable(&dir.join(FfmpegComponent::Ffmpeg.file_name()), script);
}

fn write_settings_with_dir(fixtures: &Fixtures, dir: &Path) {
    let dir_text = dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings.queue.auto_start = false;
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&dir_text));
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    fs::write(
        &paths.settings_file,
        settings.to_json_pretty().expect("序列化设置失败"),
    )
    .expect("写设置文件失败");
}

/// 启动完整装配（`--web-no-auth` + 注入无采样监控源）；设置文件需已写好。
fn bootstrap_router(fixtures: &Fixtures) -> (Router, StateApp) {
    let bootstrap = AppState::bootstrap_with_monitor_source(
        fixtures.config(),
        Some(vec![fixtures.media.clone()]),
        AuthService::new,
        Arc::new(NoSampleSource),
    )
    .expect("启动测试 AppState 失败");
    let state = bootstrap.state;
    let app = StateApp {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), app)
}

/// 写假 ffmpeg + 设置并启动路由。
fn state_router(fixtures: &Fixtures, script: &str) -> (Router, StateApp) {
    let dir = fixtures.root().join("fake-tools");
    write_ffmpeg_dir(&dir, script);
    write_settings_with_dir(fixtures, &dir);
    bootstrap_router(fixtures)
}

fn benchmark_preset() -> Value {
    let preset = PresetV6 {
        video_encoder_codec: "libx264".to_owned(),
        ..PresetV6::default()
    };
    serde_json::to_value(&preset).expect("序列化测试预设失败")
}

fn benchmark_body(resolution_index: usize) -> Value {
    json!({
        "preset": benchmark_preset(),
        "resolution_index": resolution_index,
    })
}

fn benchmark_tmp_entries(fixtures: &Fixtures) -> Vec<String> {
    fs::read_dir(fixtures.data.join("tmp"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("benchmark-"))
                .collect()
        })
        .unwrap_or_default()
}

/// 带会话 Cookie、Origin 与 CSRF 的请求（JSON 体可选）。
async fn authed_request(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone());
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    router
        .clone()
        .oneshot(builder.body(body).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

async fn authed_post(
    router: &Router,
    session: &SessionCookie,
    uri: &str,
    body: &Value,
) -> Response {
    authed_request(router, session, Method::POST, uri, Some(body)).await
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

async fn wait_for_status(
    router: &Router,
    session: &SessionCookie,
    run_id: &str,
    expected: &str,
) -> Value {
    let uri = format!("/api/v1/benchmark/runs/{run_id}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let response = authed_request(router, session, Method::GET, &uri, None).await;
        assert_eq!(response.status(), StatusCode::OK, "查询基准状态应成功");
        let body = read_json(response).await;
        let state = body["state"].as_str().unwrap_or("");
        if state == expected {
            return body;
        }
        if matches!(state, "completed" | "failed" | "cancelled") {
            panic!("基准进入非预期终态（期望 {expected}）：{body}");
        }
        if Instant::now() >= deadline {
            panic!("等待基准状态 {expected} 超时：{body}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn benchmark_start_requires_preset_and_resolution() {
    let fixtures = Fixtures::new("benchmark-required", true);
    let marker = fixtures.root().join("benchmark-run.log");
    let script = completing_script(&marker);
    let (router, _app) = state_router(&fixtures, &script);
    let session = login_anonymous(&router).await;

    let cases = [
        ("缺少全部字段", json!({})),
        ("缺少 preset", json!({"resolution_index": 2})),
        (
            "缺少 resolution_index",
            json!({"preset": benchmark_preset()}),
        ),
        (
            "preset 类型错误",
            json!({"preset": "libx264", "resolution_index": 2}),
        ),
        (
            "resolution_index 类型错误",
            json!({"preset": benchmark_preset(), "resolution_index": "1080P"}),
        ),
        (
            "preset 为 null",
            json!({"preset": null, "resolution_index": 2}),
        ),
        (
            "preset 缺少可用编码器",
            json!({"preset": {}, "resolution_index": 2}),
        ),
    ];
    for (label, body) in cases {
        let response = authed_post(&router, &session, "/api/v1/benchmark/runs", &body).await;
        let error = expect_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{label}：错误消息不得为空"
        );
    }
    assert!(
        !marker.exists(),
        "缺少/无效 preset 或 resolution 的请求不得启动基准进程"
    );
}

#[tokio::test]
async fn benchmark_invalid_resolution_422() {
    let fixtures = Fixtures::new("benchmark-invalid-resolution", true);
    let marker = fixtures.root().join("benchmark-run.log");
    let script = completing_script(&marker);
    let (router, _app) = state_router(&fixtures, &script);
    let session = login_anonymous(&router).await;

    for index in [6usize, 7, 100] {
        let response = authed_post(
            &router,
            &session,
            "/api/v1/benchmark/runs",
            &benchmark_body(index),
        )
        .await;
        let error = expect_error(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
        assert_eq!(
            error["error"]["details"]["field"], "resolution_index",
            "越界 resolution_index 的 details.field：{error}"
        );
        let message = error["error"]["message"].as_str().unwrap_or("");
        assert!(
            message.contains("分辨率下标非法"),
            "越界分辨率错误消息应明确：{message}"
        );
    }
    // 负数/超大数值在 JSON 反序列化阶段即被拒绝（422）。
    let response = authed_post(
        &router,
        &session,
        "/api/v1/benchmark/runs",
        &json!({"preset": benchmark_preset(), "resolution_index": -1}),
    )
    .await;
    expect_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(!marker.exists(), "非法分辨率不得启动基准进程");
    assert!(
        benchmark_tmp_entries(&fixtures).is_empty(),
        "非法分辨率不得创建基准临时目录"
    );
}

#[tokio::test]
async fn benchmark_start_spawn_failure_returns_service_unavailable() {
    let fixtures = Fixtures::new("benchmark-spawn-failure", true);
    // 主功能指向不存在 ffmpeg 的目录：预设/分辨率校验通过，进程启动失败 → 503。
    let missing_dir = fixtures.root().join("missing-tools");
    write_settings_with_dir(&fixtures, &missing_dir);
    let (router, _app) = bootstrap_router(&fixtures);
    let session = login_anonymous(&router).await;

    let response = authed_post(
        &router,
        &session,
        "/api/v1/benchmark/runs",
        &benchmark_body(2),
    )
    .await;
    let error = expect_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;
    let message = error["error"]["message"].as_str().unwrap_or("");
    assert!(
        message.contains("基准测试启动失败"),
        "服务端启动失败应返回明确中文消息：{message}"
    );
    assert!(
        benchmark_tmp_entries(&fixtures).is_empty(),
        "启动失败后不得残留基准临时目录：{:?}",
        benchmark_tmp_entries(&fixtures)
    );
}

#[tokio::test]
async fn benchmark_start_and_status_with_fake_runner() {
    let fixtures = Fixtures::new("benchmark-complete", true);
    let marker = fixtures.root().join("benchmark-run.log");
    let script = completing_script(&marker);
    let (router, _app) = state_router(&fixtures, &script);
    let settings_before = fs::read(fixtures.data.join("Settings.json")).expect("读取设置文件");
    let data_tmp = fixtures.data.join("tmp");
    fs::create_dir_all(&data_tmp).expect("创建 tmp 目录失败");
    let data_tmp_canonical = fs::canonicalize(&data_tmp).expect("解析 tmp 目录失败");

    let session = login_anonymous(&router).await;
    let response = authed_post(
        &router,
        &session,
        "/api/v1/benchmark/runs",
        &benchmark_body(0),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = read_json(response).await;
    assert_eq!(body, json!({"run_id": "benchmark-1"}));
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();

    let status = wait_for_status(&router, &session, &run_id, "completed").await;
    assert_eq!(status["id"], run_id);
    assert_eq!(status["state"], "completed");
    assert!(
        status.get("progress").is_none(),
        "完成态不应返回 progress：{status}"
    );
    assert!(
        status.get("error").is_none(),
        "完成态不应返回 error：{status}"
    );

    let result = &status["result"];
    assert!(result.is_object(), "完成态必须返回 result 对象：{status}");
    // 假脚本输出 frame=1..5：首帧为 1，累计 4 帧。
    assert_eq!(result["total_frames"], 4);
    assert!(
        result["average_fps"].as_f64().is_some_and(|fps| fps > 0.0),
        "average_fps 应为正数：{result}"
    );
    assert!(result["min_fps"].as_f64().is_some());
    assert!(result["max_fps"].as_f64().is_some());
    let duration = result["duration_secs"].as_f64().expect("duration_secs");
    assert!(
        duration > 0.0 && duration <= 10.0,
        "duration_secs 应在 (0, 10]：{duration}"
    );
    for key in ["cpu", "ram", "gpu"] {
        let stats = &result[key];
        assert!(
            stats["samples"].is_u64(),
            "{key}.samples 应为数字：{result}"
        );
        assert!(stats["average"].is_number(), "{key}.average");
        assert!(stats["min"].is_number(), "{key}.min");
        assert!(stats["max"].is_number(), "{key}.max");
    }

    // 假 ffmpeg 实际由生产 ProcessRunner 启动：程序路径、临时工作目录与命令参数均可观察。
    let log = fs::read_to_string(&marker).expect("读取假 ffmpeg 日志");
    let program_line = log
        .lines()
        .find(|line| line.starts_with("program: "))
        .unwrap_or_else(|| panic!("假 ffmpeg 未记录 program：{log}"));
    assert_eq!(
        program_line,
        format!(
            "program: {}",
            fixtures.root().join("fake-tools").join("ffmpeg").display()
        )
    );
    let pwd_text = log
        .lines()
        .find_map(|line| line.strip_prefix("pwd: "))
        .unwrap_or_else(|| panic!("假 ffmpeg 未记录 pwd：{log}"));
    let pwd = Path::new(pwd_text);
    assert!(
        pwd.starts_with(&data_tmp_canonical),
        "基准工作目录必须位于 <data>/tmp 下：{pwd_text}"
    );
    assert!(
        pwd.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("benchmark-")),
        "基准临时目录名应以 benchmark- 开头：{pwd_text}"
    );
    let args_line = log
        .lines()
        .find_map(|line| line.strip_prefix("args: "))
        .unwrap_or_else(|| panic!("假 ffmpeg 未记录 args：{log}"));
    assert!(
        args_line.contains("testsrc2=size=1280x720:rate=30"),
        "resolution_index=0 应生成 720P 合成源：{args_line}"
    );
    assert!(
        args_line.contains("-progress pipe:1"),
        "基准命令应输出 -progress pipe:1：{args_line}"
    );

    // 完成后临时目录已清理；用户设置未被改写。
    assert!(
        benchmark_tmp_entries(&fixtures).is_empty(),
        "基准完成后临时目录应清理：{:?}",
        benchmark_tmp_entries(&fixtures)
    );
    assert!(!pwd.exists(), "基准临时目录应已删除：{pwd_text}");
    assert_eq!(
        fs::read(fixtures.data.join("Settings.json")).expect("读取设置文件"),
        settings_before,
        "基准测试不得改写 Settings.json"
    );
}

#[tokio::test]
async fn benchmark_cancel_returns_204_and_status_cancelled() {
    let fixtures = Fixtures::new("benchmark-cancel", true);
    let (router, _app) = state_router(&fixtures, SILENT_BENCHMARK_SCRIPT);
    let session = login_anonymous(&router).await;

    let response = authed_post(
        &router,
        &session,
        "/api/v1/benchmark/runs",
        &benchmark_body(2),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let run_id = read_json(response).await["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();

    let uri = format!("/api/v1/benchmark/runs/{run_id}");
    let response = authed_request(&router, &session, Method::DELETE, &uri, None).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(read_bytes(response).await.is_empty(), "取消响应体应为空");

    let status = wait_for_status(&router, &session, &run_id, "cancelled").await;
    assert_eq!(status["id"], run_id);
    assert_eq!(status["state"], "cancelled");
    assert!(
        status.get("progress").is_none(),
        "取消态不应返回 progress：{status}"
    );
    assert!(
        status.get("result").is_none(),
        "取消态不应返回 result：{status}"
    );
    assert!(
        status.get("error").is_none(),
        "取消态不应返回 error：{status}"
    );
    assert!(
        benchmark_tmp_entries(&fixtures).is_empty(),
        "取消后临时目录应清理：{:?}",
        benchmark_tmp_entries(&fixtures)
    );

    // 已取消属于终态：再次取消 → 409 conflict（同 tools 语义）。
    let response = authed_request(&router, &session, Method::DELETE, &uri, None).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;
}

#[tokio::test]
async fn benchmark_unknown_run_404() {
    let fixtures = Fixtures::new("benchmark-unknown", true);
    let (router, _app) = router_app(&fixtures);
    let session = login_anonymous(&router).await;

    let uri = "/api/v1/benchmark/runs/does-not-exist";
    let response = authed_request(&router, &session, Method::GET, uri, None).await;
    let error = expect_error(response, StatusCode::NOT_FOUND, "run_not_found").await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("does-not-exist")),
        "错误消息应包含运行 id：{error}"
    );

    let response = authed_request(&router, &session, Method::DELETE, uri, None).await;
    let error = expect_error(response, StatusCode::NOT_FOUND, "run_not_found").await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("does-not-exist")),
        "错误消息应包含运行 id：{error}"
    );
}

#[tokio::test]
async fn benchmark_requires_auth() {
    let fixtures = Fixtures::new("benchmark-auth", true);
    let (router, _app) = password_router_app(&fixtures);

    let response = send(
        &router,
        Method::POST,
        "/api/v1/benchmark/runs",
        &[("content-type", "application/json")],
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;

    let response = send(
        &router,
        Method::GET,
        "/api/v1/benchmark/runs/benchmark-1",
        &[],
        Body::empty(),
    )
    .await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;

    let response = send(
        &router,
        Method::DELETE,
        "/api/v1/benchmark/runs/benchmark-1",
        &[],
        Body::empty(),
    )
    .await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;

    // 登录后可到达路由（避免“路由缺失同样 401”的假阳性）：未知运行 → 404 run_not_found。
    let session = login_password_ok(&router, TEST_PASSWORD, IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let response = authed_request(
        &router,
        &session,
        Method::GET,
        "/api/v1/benchmark/runs/benchmark-1",
        None,
    )
    .await;
    expect_error(response, StatusCode::NOT_FOUND, "run_not_found").await;
}

#[tokio::test]
async fn benchmark_requires_csrf() {
    let fixtures = Fixtures::new("benchmark-csrf", true);
    let (router, _app) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let uri = "/api/v1/benchmark/runs";

    // 缺 CSRF → 403 csrf_failed（即使 Origin 正确）。
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        uri,
        HOST,
        Some(ORIGIN),
        None,
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "csrf_failed").await;

    // CSRF 错误 → 403 csrf_failed。
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        uri,
        HOST,
        Some(ORIGIN),
        Some("wrong-csrf-token"),
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "csrf_failed").await;

    // CSRF 正确但 Origin 不允许 → 403 origin_not_allowed。
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        uri,
        HOST,
        Some("http://evil.test"),
        Some(&session.csrf),
        Body::from("{}"),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "origin_not_allowed").await;

    // DELETE 同样需要 CSRF。
    let response = send_authed(
        &router,
        &session,
        Method::DELETE,
        "/api/v1/benchmark/runs/benchmark-1",
        HOST,
        Some(ORIGIN),
        None,
        Body::empty(),
    )
    .await;
    expect_error(response, StatusCode::FORBIDDEN, "csrf_failed").await;

    // CSRF+Origin 合法 → 到达 handler（空对象缺字段 → 422，而非 403/404）。
    let response = authed_post(&router, &session, uri, &json!({})).await;
    expect_error(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
}

#[tokio::test]
async fn benchmark_shutdown_cancels_running_runs() {
    let fixtures = Fixtures::new("benchmark-shutdown", true);
    let (router, app) = state_router(&fixtures, SILENT_BENCHMARK_SCRIPT);
    let session = login_anonymous(&router).await;

    let response = authed_post(
        &router,
        &session,
        "/api/v1/benchmark/runs",
        &benchmark_body(2),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let run_id = read_json(response).await["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();

    // 关闭阶段 4：取消工具后台运行 + 基准运行（BenchmarkService::shutdown）。
    app.state.cancel_background_services();

    let response = authed_request(
        &router,
        &session,
        Method::GET,
        &format!("/api/v1/benchmark/runs/{run_id}"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let status = read_json(response).await;
    assert_eq!(
        status["state"], "cancelled",
        "服务关闭后运行中的基准必须标记 cancelled：{status}"
    );
    assert!(status.get("result").is_none(), "{status}");
    assert!(
        benchmark_tmp_entries(&fixtures).is_empty(),
        "服务关闭后基准临时目录应清理：{:?}",
        benchmark_tmp_entries(&fixtures)
    );
}

/// `/ffmpeg/versions` 更新 Primary 分配后，下一次基准必须使用新路径（状态内功能路径表同步）。
async fn authed_put_if_match(
    router: &Router,
    session: &SessionCookie,
    uri: &str,
    if_match: &str,
    body: &Value,
) -> Response {
    let request = Request::builder()
        .method(Method::PUT)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone())
        .header("if-match", if_match)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("构造测试请求失败");
    router
        .clone()
        .oneshot(request)
        .await
        .expect("路由服务返回错误")
}

#[tokio::test]
async fn benchmark_uses_updated_primary_ffmpeg_after_ffmpeg_update() {
    let fixtures = Fixtures::new("benchmark-ffmpeg-update", true);
    let dir_a = fixtures.root().join("tools-a");
    let dir_b = fixtures.root().join("tools-b");
    let marker_a = fixtures.root().join("benchmark-a.log");
    let marker_b = fixtures.root().join("benchmark-b.log");
    write_ffmpeg_dir(&dir_a, &completing_script(&marker_a));
    write_ffmpeg_dir(&dir_b, &completing_script(&marker_b));
    write_settings_with_dir(&fixtures, &dir_a);
    let (router, _app) = bootstrap_router(&fixtures);
    let session = login_anonymous(&router).await;

    // 第一次基准使用启动时解析的 Primary（目录 A）。
    let response = authed_post(
        &router,
        &session,
        "/api/v1/benchmark/runs",
        &benchmark_body(0),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let run_a = read_json(response).await["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();
    wait_for_status(&router, &session, &run_a, "completed").await;
    let log_a = fs::read_to_string(&marker_a).expect("读取目录 A 的假 ffmpeg 日志");
    assert!(
        log_a.contains(&format!("program: {}", dir_a.join("ffmpeg").display())),
        "首次基准应调用目录 A 的 ffmpeg：{log_a}"
    );

    // 通过 PUT /ffmpeg/versions 把 Primary 改到目录 B（If-Match 使用当前 revision）。
    let response = authed_request(&router, &session, Method::GET, "/api/v1/ffmpeg", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let revision = read_json(response).await["revision"]
        .as_str()
        .expect("FFmpeg revision")
        .to_owned();
    let dir_b_text = dir_b.to_string_lossy().into_owned();
    let update = json!({
        "custom_dirs": [dir_b_text],
        "feature_assignments": {"primary_encode": dir_b_text},
    });
    let response = authed_put_if_match(
        &router,
        &session,
        "/api/v1/ffmpeg/versions",
        &revision,
        &update,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "FFmpeg 更新应成功");
    let updated = read_json(response).await;
    assert_eq!(
        updated["resolved"][0]["ffmpeg"],
        dir_b
            .join(FfmpegComponent::Ffmpeg.file_name())
            .to_string_lossy()
            .as_ref(),
        "Primary 应更新为目录 B：{updated}"
    );

    // 下一次基准必须使用更新后的目录 B（启动前同步共享 FfmpegService 的功能路径表）。
    let response = authed_post(
        &router,
        &session,
        "/api/v1/benchmark/runs",
        &benchmark_body(1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let run_b = read_json(response).await["run_id"]
        .as_str()
        .expect("run_id")
        .to_owned();
    wait_for_status(&router, &session, &run_b, "completed").await;
    let log_b = fs::read_to_string(&marker_b).expect("读取目录 B 的假 ffmpeg 日志");
    assert!(
        log_b.contains(&format!("program: {}", dir_b.join("ffmpeg").display())),
        "更新后基准应调用目录 B 的 ffmpeg：{log_b}"
    );
    assert!(
        log_b.contains("testsrc2=size=1600x900:rate=30"),
        "resolution_index=1 应生成 900P 合成源：{log_b}"
    );
    assert_eq!(
        fs::read_to_string(&marker_a).expect("读取目录 A 的假 ffmpeg 日志"),
        log_a,
        "更新后不得再调用旧目录 A 的 ffmpeg"
    );
}
