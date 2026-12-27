//! VMAF 逐模型检查 Web API 集成测试（`/api/v1/tools/vmaf-model-check`）：
//!
//! - `POST` 启动（202）→ `GET` 快照（运行中/完成/错误/取消）→ `DELETE` 取消（202）；
//! - 运行中再次 `POST` → 409 `conflict`；无可取消的运行 → 409 `conflict`；
//! - 未配置/不可用 FFmpeg → POST 503 `service_unavailable`，`check` 保持 `null`；
//! - 未认证 401；POST/DELETE 缺 CSRF 或 Origin 不允许 → 403；
//! - 完成轮追加验证通过的「其他模型」（`other_models`）、`vmaf_models` 为最新扫描列表；
//! - libvmaf 滤镜查询失败映射为快照 `error`/`scan_error`（不与能力探测混淆）。
//!
//! 假 ffmpeg 脚本同时提供能力探测输出、`-filters` 查询与单模型验证（`-filter_complex`）；
//! 模型名 `vmaf_v0.6.1` 写在脚本内容中由平台二进制/脚本扫描发现。

mod support;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::{FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::Value;
use support::*;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";
const PATH: &str = "/api/v1/tools/vmaf-model-check";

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

/// 假 VMAF 检查 ffmpeg 脚本：`# vmaf_v0.6.1` 供模型名扫描；`-filter_complex` 进入验证。
fn vmaf_check_script(validation_body: &str, with_libvmaf: bool) -> String {
    let filters = if with_libvmaf {
        "printf 'Filters:\\n ... libvmaf VV->V VMAF\\n'"
    } else {
        "printf 'Filters:\\n T. scale V->V x\\n'"
    };
    format!(
        r#"#!/bin/sh
# vmaf_v0.6.1
case " $* " in
  *" -filters "*) {filters}; exit 0 ;;
  *" -version "*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers"; exit 0 ;;
  *" -encoders "*) printf 'Encoders:\n V..... libx264 H.264\n'; exit 0 ;;
  *" -hwaccels "*) printf 'Hardware acceleration methods:\nvaapi\n'; exit 0 ;;
  *" -formats "*) printf 'Formats:\n DE matroska\n'; exit 0 ;;
  *" -filter_complex "*) {validation_body} ;;
esac
exit 0
"#
    )
}

fn write_tools_dir(dir: &Path, script: &str) {
    write_executable(&dir.join(FfmpegComponent::Ffmpeg.file_name()), script);
    write_executable(
        &dir.join(FfmpegComponent::Ffprobe.file_name()),
        "#!/bin/sh\nexit 0\n",
    );
}

/// 写入设置：Quality 功能指向 `tools_dir`（缺失时使用默认假工具目录）。
fn write_test_settings(fixtures: &Fixtures, tools_dir: Option<&Path>) {
    let tool_dir = match tools_dir {
        Some(dir) => dir.to_path_buf(),
        None => {
            let dir = fixtures.root().join("fake-tools");
            write_tools_dir(&dir, &vmaf_check_script("exit 0", true));
            dir
        }
    };
    let mut settings = Settings::default();
    settings.queue.auto_start = false;
    let tool_text = path_text(&tool_dir);
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&tool_text));
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::Quality, Some(&tool_text));
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    fs::write(
        &paths.settings_file,
        settings.to_json_pretty().expect("序列化设置失败"),
    )
    .expect("写设置文件失败");
}

fn state_router_with(fixtures: &Fixtures, tools_dir: Option<&Path>) -> (Router, StateApp) {
    write_test_settings(fixtures, tools_dir);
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

async fn authed_write(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
) -> Response {
    send_authed(
        router,
        session,
        method,
        uri,
        HOST,
        Some(ORIGIN),
        Some(&session.csrf),
        Body::empty(),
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
    assert!(
        message
            .chars()
            .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
        "错误消息应为中文：{message}"
    );
    body
}

/// 轮询 GET 直到谓词成立（返回最后一次响应体；超时 panic 并带最后响应）。
async fn wait_check(
    router: &Router,
    session: &SessionCookie,
    timeout: Duration,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let start = Instant::now();
    let mut last;
    loop {
        let body = ok_json(authed_get(router, session, PATH).await).await;
        if predicate(&body) {
            return body;
        }
        last = body;
        if start.elapsed() > timeout {
            panic!("等待 VMAF 模型检查超时；最后响应：{last}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn check_is_running(body: &Value) -> bool {
    body["check"]["running"].as_bool() == Some(true)
}

fn check_is_finished(body: &Value) -> bool {
    body["check"]["finished"].as_bool() == Some(true)
}

async fn wait_vmaf_models(
    router: &Router,
    session: &SessionCookie,
    timeout: Duration,
    present: &[&str],
    absent: &[&str],
) -> Value {
    let start = Instant::now();
    let mut last;
    loop {
        let body = ok_json(authed_get(router, session, PATH).await).await;
        let models: Vec<&str> = body["vmaf_models"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if present.iter().all(|name| models.contains(name))
            && absent.iter().all(|name| !models.contains(name))
        {
            return body;
        }
        last = body;
        if start.elapsed() > timeout {
            panic!("等待 VMAF 模型扫描超时；最后响应：{last}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 用 `PUT /api/v1/ffmpeg/versions` 切换 Quality 指向的测试 FFmpeg 目录。
async fn put_ffmpeg_quality(
    router: &Router,
    session: &SessionCookie,
    dirs: &[&str],
    primary: &str,
    quality: &str,
) -> Response {
    let current = ok_json(authed_get(router, session, "/api/v1/ffmpeg").await).await;
    let revision = current["revision"]
        .as_str()
        .expect("GET /ffmpeg 应包含 revision");
    let body = serde_json::json!({
        "custom_dirs": dirs,
        "feature_assignments": {
            "primary_encode": primary,
            "quality": quality,
        },
    });
    let headers = [
        ("cookie", session.cookie.as_str()),
        ("host", HOST),
        ("origin", ORIGIN),
        ("x-csrf-token", session.csrf.as_str()),
        ("content-type", "application/json"),
        ("if-match", revision),
    ];
    send(
        router,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        &headers,
        Body::from(body.to_string()),
    )
    .await
}

// ---------------------------------------------------------------------------
// 认证 / CSRF / Origin
// ---------------------------------------------------------------------------

#[tokio::test]
async fn vmaf_check_requires_session_and_csrf_origin_for_writes() {
    let fixtures = Fixtures::new("vmaf-check-auth", true);
    let (router, _app) = state_router_with(&fixtures, None);

    // 未认证：GET/POST/DELETE 均 401 unauthenticated。
    for method in [Method::GET, Method::POST, Method::DELETE] {
        let response = send(&router, method, PATH, &[], Body::empty()).await;
        let code = expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;
        assert!(code["error"]["message"].is_string());
    }

    let session = login_anonymous(&router).await;
    // GET 只需会话（无 CSRF）。
    let body = ok_json(authed_get(&router, &session, PATH).await).await;
    assert!(body["check"].is_null(), "未启动时 check 应为 null：{body}");

    // POST/DELETE 缺 CSRF → 403 csrf_failed；错误 Origin → 403 origin_not_allowed。
    for method in [Method::POST, Method::DELETE] {
        let response = send_authed(
            &router,
            &session,
            method.clone(),
            PATH,
            HOST,
            Some(ORIGIN),
            None,
            Body::empty(),
        )
        .await;
        expect_error(response, StatusCode::FORBIDDEN, "csrf_failed").await;

        let response = send_authed(
            &router,
            &session,
            method,
            PATH,
            HOST,
            Some("http://evil.test"),
            Some(&session.csrf),
            Body::empty(),
        )
        .await;
        expect_error(response, StatusCode::FORBIDDEN, "origin_not_allowed").await;
    }
    // 失败的写请求不得创建检查（仍为 null）。
    let body = ok_json(authed_get(&router, &session, PATH).await).await;
    assert!(body["check"].is_null(), "{body}");
}

// ---------------------------------------------------------------------------
// 启动 / 查询 / 完成 / 其他模型 / 取消 / 并发
// ---------------------------------------------------------------------------

#[tokio::test]
async fn vmaf_check_start_progress_complete_and_other_models() {
    let fixtures = Fixtures::new("vmaf-check-ok", true);
    let (router, _app) = state_router_with(&fixtures, None);
    let session = login_anonymous(&router).await;

    // 未启动 GET：check=null；scan_error 缺省省略；vmaf_models 为数组。
    let initial = ok_json(authed_get(&router, &session, PATH).await).await;
    assert!(initial["check"].is_null(), "{initial}");
    assert!(initial["scan_error"].is_null(), "{initial}");
    assert!(initial["vmaf_models"].is_array(), "{initial}");
    // 未启动时取消：没有可取消的运行 → 409 conflict。
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;

    // POST 启动 → 202 + envelope（check 非空）。
    let response = authed_write(&router, &session, Method::POST, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let started = read_json(response).await;
    let check = started["check"]
        .as_object()
        .expect("POST 应返回 check 对象");
    for key in [
        "running",
        "finished",
        "cancelled",
        "total",
        "checked",
        "current_model",
        "other_models",
        "cuda_available",
    ] {
        assert!(check.contains_key(key), "缺少字段 {key}：{started}");
    }
    assert!(started["vmaf_models"].is_array(), "{started}");

    // 完成：total=1/checked=1、追加验证通过的 vmaf_v0.6.1、无错误。
    let finished = wait_check(&router, &session, Duration::from_secs(8), check_is_finished).await;
    let check = &finished["check"];
    assert_eq!(check["running"], false, "{finished}");
    assert_eq!(check["finished"], true, "{finished}");
    assert_eq!(check["cancelled"], false, "{finished}");
    assert_eq!(check["total"], 1, "{finished}");
    assert_eq!(check["checked"], 1, "{finished}");
    assert_eq!(
        check["other_models"],
        serde_json::json!(["vmaf_v0.6.1"]),
        "{finished}"
    );
    assert_eq!(check["cuda_available"], false, "{finished}");
    assert!(
        check.get("error").is_none() || check["error"].is_null(),
        "{finished}"
    );
    assert!(
        finished["vmaf_models"]
            .as_array()
            .is_some_and(|models| models.iter().any(|model| model == "vmaf_v0.6.1")),
        "检查后 vmaf_models 应包含最新扫描结果：{finished}"
    );
    assert!(
        finished.get("scan_error").is_none() || finished["scan_error"].is_null(),
        "{finished}"
    );

    // 完成后再次取消 → 409 conflict；再次 POST 可重新启动。
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;
    let response = authed_write(&router, &session, Method::POST, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    // 新一轮先取消，避免后台重复验证拖慢测试。
    let _ = authed_write(&router, &session, Method::DELETE, PATH).await;
    let _ = wait_check(&router, &session, Duration::from_secs(8), check_is_finished).await;
}

#[tokio::test]
async fn vmaf_check_conflict_cancel_and_concurrent_start() {
    let fixtures = Fixtures::new("vmaf-check-cancel", true);
    // 验证子进程持续运行（由取消终止）。
    let script = vmaf_check_script("exec sleep 10", true);
    let tools = fixtures.root().join("slow-tools");
    write_tools_dir(&tools, &script);
    let (router, _app) = state_router_with(&fixtures, Some(&tools));
    let session = login_anonymous(&router).await;

    let response = authed_write(&router, &session, Method::POST, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let started = read_json(response).await;
    assert!(started["check"].is_object(), "{started}");
    assert_eq!(started["check"]["finished"], false, "{started}");

    // 运行中（含刚启动、线程尚未 begin 的窗口）再次 POST → 409 conflict。
    let response = authed_write(&router, &session, Method::POST, PATH).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;

    // 等待运行中快照（total=1、checked=0、other_models 为空）。
    let running = wait_check(&router, &session, Duration::from_secs(8), check_is_running).await;
    assert_eq!(running["check"]["total"], 1, "{running}");
    assert_eq!(running["check"]["cuda_available"], false, "{running}");

    // DELETE 取消 → 202 + cancelled=true；随后的 GET 收敛到 finished+cancelled。
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let cancelled = read_json(response).await;
    assert_eq!(cancelled["check"]["cancelled"], true, "{cancelled}");
    let finished = wait_check(&router, &session, Duration::from_secs(8), check_is_finished).await;
    let check = &finished["check"];
    assert_eq!(check["cancelled"], true, "{finished}");
    assert_eq!(check["running"], false, "{finished}");
    assert!(
        check["other_models"].as_array().is_some_and(Vec::is_empty),
        "取消不得追加其他模型：{finished}"
    );
    assert!(
        check.get("error").is_none() || check["error"].is_null(),
        "{finished}"
    );

    // 已结束后取消 → 409；结束后可重新启动并再次取消。
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;
    let response = authed_write(&router, &session, Method::POST, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let _ = wait_check(&router, &session, Duration::from_secs(8), check_is_finished).await;
}

/// 关闭阶段（`cancel_background_services` → `ToolService::shutdown`）必须等 VMAF 校验子进程
/// 终止后才返回；慢 fake ffmpeg 带 pid 文件，关闭返回时子进程应已不存在。
#[cfg(unix)]
#[tokio::test]
async fn vmaf_check_shutdown_terminates_validation_child_before_returning() {
    struct KillOnDrop(u32);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if Path::new(&format!("/proc/{}", self.0)).exists() {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &format!("-{}", self.0)])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    let fixtures = Fixtures::new("vmaf-check-shutdown", true);
    let pid_file = fixtures.root().join("validation-child.pid");
    let script = vmaf_check_script(
        &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
        true,
    );
    let tools = fixtures.root().join("slow-shutdown-tools");
    write_tools_dir(&tools, &script);
    let (router, app) = state_router_with(&fixtures, Some(&tools));
    let session = login_anonymous(&router).await;

    let response = authed_write(&router, &session, Method::POST, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let started = read_json(response).await;
    assert!(started["check"].is_object(), "{started}");

    // 等待校验子进程启动并写入 pid 文件。
    let wait_start = Instant::now();
    let pid = loop {
        if let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(10),
            "等待 VMAF 校验子进程启动超时"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let _killer = KillOnDrop(pid);
    assert!(
        Path::new(&format!("/proc/{pid}")).exists(),
        "关闭前校验子进程应存活"
    );

    let shutdown_at = Instant::now();
    app.state.cancel_background_services();
    let elapsed = shutdown_at.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "关闭应有界完成（实际 {elapsed:?}）"
    );
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "关闭返回时 VMAF 校验子进程 {pid} 不应仍存活（耗时 {elapsed:?}）"
    );
    let check = app
        .state
        .tools
        .vmaf_model_check_state()
        .expect("关闭后检查状态应保留");
    let snapshot = check.snapshot();
    assert!(snapshot.finished, "关闭后检查应已结束：{snapshot:?}");
    assert!(snapshot.cancelled, "关闭应保留取消标记：{snapshot:?}");
}

// ---------------------------------------------------------------------------
// 错误映射：libvmaf 滤镜缺失 / 未配置 FFmpeg
// ---------------------------------------------------------------------------

#[tokio::test]
async fn vmaf_check_reports_libvmaf_filter_error_in_snapshot() {
    let fixtures = Fixtures::new("vmaf-check-no-libvmaf", true);
    let script = vmaf_check_script("exit 0", false);
    let tools = fixtures.root().join("no-libvmaf-tools");
    write_tools_dir(&tools, &script);
    let (router, _app) = state_router_with(&fixtures, Some(&tools));
    let session = login_anonymous(&router).await;

    // 能力探测本身成功（-filters 可运行），检查线程内发现缺少 libvmaf。
    let response = authed_write(&router, &session, Method::POST, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let finished = wait_check(&router, &session, Duration::from_secs(8), check_is_finished).await;
    let check = &finished["check"];
    assert_eq!(check["finished"], true, "{finished}");
    assert_eq!(check["cancelled"], false, "{finished}");
    assert_eq!(
        check["error"],
        serde_json::json!("当前 FFmpeg 不支持 libvmaf 滤镜"),
        "{finished}"
    );
    assert!(
        check["other_models"].as_array().is_some_and(Vec::is_empty),
        "{finished}"
    );
    assert_eq!(
        finished["scan_error"],
        serde_json::json!("当前 FFmpeg 不支持 libvmaf 滤镜"),
        "扫描/滤镜查询错误应同时暴露在 scan_error：{finished}"
    );
}

#[tokio::test]
async fn vmaf_check_missing_ffmpeg_returns_503_without_starting() {
    let fixtures = Fixtures::new("vmaf-check-no-ffmpeg", true);
    // Quality 功能指向不存在的目录：能力预检失败，不应启动检查线程。
    let missing = fixtures.root().join("missing-ffmpeg-tools");
    let (router, _app) = state_router_with(&fixtures, Some(&missing));
    let session = login_anonymous(&router).await;

    let response = authed_write(&router, &session, Method::POST, PATH).await;
    let body = expect_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;
    let message = body["error"]["message"].as_str().expect("错误消息");
    assert!(
        message.contains("FFmpeg") || message.contains("ffmpeg"),
        "错误消息应指出 FFmpeg 不可用：{message}"
    );
    // 失败不留下半启动状态：check 仍为 null；取消无运行 → 409。
    let state = ok_json(authed_get(&router, &session, PATH).await).await;
    assert!(state["check"].is_null(), "{state}");
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;
}

// ---------------------------------------------------------------------------
// 并发：两个同时到达的 POST 只能启动一轮
// ---------------------------------------------------------------------------

#[tokio::test]
async fn vmaf_check_simultaneous_posts_start_only_one_check() {
    async fn run_post(router: Router, session: SessionCookie) -> Response {
        authed_write(&router, &session, Method::POST, PATH).await
    }

    let fixtures = Fixtures::new("vmaf-check-race", true);
    let script = vmaf_check_script("exec sleep 10", true);
    let tools = fixtures.root().join("race-tools");
    write_tools_dir(&tools, &script);
    let (router, _app) = state_router_with(&fixtures, Some(&tools));
    let session = login_anonymous(&router).await;

    // 两个并发 POST：一个 202、一个 409 conflict。
    let (first, second) = tokio::join!(
        run_post(router.clone(), session.clone()),
        run_post(router.clone(), session.clone())
    );
    let statuses = [first.status(), second.status()];
    let accepted = statuses
        .iter()
        .filter(|s| **s == StatusCode::ACCEPTED)
        .count();
    let conflicts = statuses
        .iter()
        .filter(|s| **s == StatusCode::CONFLICT)
        .count();
    assert_eq!(
        (accepted, conflicts),
        (1, 1),
        "并发启动应恰好一个 202、一个 409：{statuses:?}"
    );
    // 清理：取消运行中的检查。
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let _ = wait_check(&router, &session, Duration::from_secs(8), check_is_finished).await;
}

// ---------------------------------------------------------------------------
// Quality FFmpeg 路径切换：重扫模型并取消活动检查
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ffmpeg_quality_switch_rescans_vmaf_models_and_cancels_active_check() {
    let fixtures = Fixtures::new("vmaf-check-quality-switch", true);
    let quality_a = fixtures.root().join("quality-a");
    let quality_b = fixtures.root().join("quality-b");
    write_tools_dir(
        &quality_a,
        &vmaf_check_script("exit 0", true).replace("vmaf_v0.6.1", "vmaf_quality_a_v0.6.1"),
    );
    // B 的验证刻意慢：用于证明 Quality 切换会取消活动检查。
    write_tools_dir(
        &quality_b,
        &vmaf_check_script("exec sleep 10", true).replace("vmaf_v0.6.1", "vmaf_quality_b_v0.6.2"),
    );
    let a_text = path_text(&quality_a);
    let b_text = path_text(&quality_b);
    let (router, _app) = state_router_with(&fixtures, Some(&quality_a));
    let session = login_anonymous(&router).await;

    // 启动扫描（ToolService 构造时）：先看到 Quality=A 的模型。
    wait_vmaf_models(
        &router,
        &session,
        Duration::from_secs(8),
        &["vmaf_quality_a_v0.6.1"],
        &["vmaf_quality_b_v0.6.2"],
    )
    .await;

    // 只切换 Quality 到 B：路由必须取消旧检查并重扫，不能等进程重启。
    let response = put_ffmpeg_quality(
        &router,
        &session,
        &[a_text.as_str(), b_text.as_str()],
        a_text.as_str(),
        b_text.as_str(),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Quality 切换应成功：{}",
        read_json(response).await
    );
    wait_vmaf_models(
        &router,
        &session,
        Duration::from_secs(8),
        &["vmaf_quality_b_v0.6.2"],
        &["vmaf_quality_a_v0.6.1"],
    )
    .await;

    // 用 B 的慢验证启动检查，确认其处于活动状态。
    let response = authed_write(&router, &session, Method::POST, PATH).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let _ = wait_check(&router, &session, Duration::from_secs(8), check_is_running).await;

    // 活动检查期间把 Quality 切回 A：应取消检查并重扫 A 的模型。
    let response = put_ffmpeg_quality(
        &router,
        &session,
        &[a_text.as_str(), b_text.as_str()],
        a_text.as_str(),
        a_text.as_str(),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Quality 切换回 A 应成功：{}",
        read_json(response).await
    );
    let cancelled = wait_check(&router, &session, Duration::from_secs(8), check_is_finished).await;
    assert_eq!(
        cancelled["check"]["cancelled"], true,
        "Quality 切换应取消活动检查：{cancelled}"
    );
    assert_eq!(
        cancelled["check"]["running"], false,
        "被取消检查应收敛为 finished：{cancelled}"
    );
    assert!(
        cancelled["check"]["other_models"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "取消的检查不得追加部分模型：{cancelled}"
    );
    wait_vmaf_models(
        &router,
        &session,
        Duration::from_secs(8),
        &["vmaf_quality_a_v0.6.1"],
        &["vmaf_quality_b_v0.6.2"],
    )
    .await;
}

// ---------------------------------------------------------------------------
// 重启语义：检查状态仅内存，不落盘
// ---------------------------------------------------------------------------

#[tokio::test]
async fn vmaf_check_state_is_memory_only_after_restart() {
    let fixtures = Fixtures::new("vmaf-check-restart", true);
    let script = vmaf_check_script("exec sleep 10", true);
    let tools = fixtures.root().join("restart-tools");
    write_tools_dir(&tools, &script);
    {
        let (router, app) = state_router_with(&fixtures, Some(&tools));
        let session = login_anonymous(&router).await;
        let response = authed_write(&router, &session, Method::POST, PATH).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let _ = wait_check(&router, &session, Duration::from_secs(8), check_is_running).await;
        // 关闭服务：取消活动检查并释放数据目录锁（模拟进程退出）。
        drop(app);
    }
    // 新 AppState（同一数据目录）→ 检查状态不持久化，check 回到 null。
    let (router, _app) = state_router_with(&fixtures, Some(&tools));
    let session = login_anonymous(&router).await;
    let body = ok_json(authed_get(&router, &session, PATH).await).await;
    assert!(
        body["check"].is_null(),
        "重启后检查状态应丢失（仅内存）：{body}"
    );
    assert!(
        body["vmaf_models"].is_array(),
        "vmaf_models 仍由服务端缓存提供：{body}"
    );
    let response = authed_write(&router, &session, Method::DELETE, PATH).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;
}
