//! 编码队列自恢复集成测试（`GET/PUT /api/v1/queue/recovery`）。
//!
//! - `GET /queue/recovery` → `{enabled, revision}`（enabled 取自当前设置，revision=当前
//!   `Settings.json` 字节 SHA-256）；
//! - `PUT /queue/recovery`：If-Match 规则同设置（缺 428/格式错 400/陈旧 409 零改动）；
//!   成功：保存 `queue.self_recovery_enabled` → `runtime.set_self_recovery` → 返回
//!   `{enabled, revision}` + 新 ETag；
//! - 引擎可观测行为（G10 要求具体断言）：关闭后队列主/备/旧 pending 缓存被删除且内存队列保留，
//!   重新启用后从当前内存队列重建 v3 检查点（`load_journal` 可读回任务）；
//! - runtime 已停止时返回 500 `internal` 但设置已写（details 说明）。

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::queue::{
    JournalLoad, cache, load_journal, queue_backup_path, queue_file_path,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 持有可观察的 `AppState` 与数据目录锁（Drop 时停后台服务/运行时再释放锁）。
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

fn state_router(fixtures: &Fixtures) -> (Router, StateApp) {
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

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn settings_path(fixtures: &Fixtures) -> PathBuf {
    fixtures.data.join("Settings.json")
}

fn file_sha256(path: &Path) -> String {
    sha256_hex(&fs::read(path).expect("读取设置文件失败"))
}

fn write_settings(fixtures: &Fixtures, settings: &Settings) {
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    let text = settings.to_json_pretty().expect("序列化设置失败");
    fs::write(&paths.settings_file, text).expect("写设置文件失败");
}

fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    condition()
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
    if_match: Option<&str>,
    body: &str,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone())
        .header("content-type", "application/json");
    if let Some(if_match) = if_match {
        builder = builder.header("if-match", if_match);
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

async fn take_json(response: Response) -> (StatusCode, Option<String>, Value) {
    let status = response.status();
    let etag = header(&response, "etag").map(str::to_owned);
    let body = read_json(response).await;
    (status, etag, body)
}

async fn error_body(response: Response, expected_status: StatusCode, expected_code: &str) -> Value {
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
async fn queue_recovery_get_returns_enabled_and_revision() {
    let fixtures = Fixtures::new("recovery-get", true);
    // 预写关闭状态：GET 必须读取当前设置，而不是回退默认 true。
    let mut settings = Settings::default();
    settings.queue.self_recovery_enabled = false;
    write_settings(&fixtures, &settings);

    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (status, _etag, body) =
        take_json(authed_get(&router, &session, "/api/v1/queue/recovery").await).await;
    assert_eq!(status, StatusCode::OK, "GET /queue/recovery 应成功：{body}");
    assert_eq!(body["enabled"], false);
    let revision = body["revision"]
        .as_str()
        .expect("响应应包含 revision 字符串");
    assert_eq!(revision.len(), 64);
    assert!(
        revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "revision 应为小写十六进制：{revision}"
    );
    assert_eq!(
        revision,
        file_sha256(&settings_path(&fixtures)),
        "revision 应等于 Settings.json 字节 SHA-256"
    );
}

#[tokio::test]
async fn queue_recovery_put_requires_if_match_conflicts_409() {
    let fixtures = Fixtures::new("recovery-if-match", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (status, _, body) =
        take_json(authed_get(&router, &session, "/api/v1/queue/recovery").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    let r0 = body["revision"].as_str().expect("revision").to_owned();
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    let disable = json!({"enabled": false}).to_string();

    // 缺 If-Match → 428 precondition_required，零改动。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/recovery",
        None,
        &disable,
    )
    .await;
    let _ = error_body(
        response,
        StatusCode::PRECONDITION_REQUIRED,
        "precondition_required",
    )
    .await;
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before
    );

    // 格式错 → 400 bad_request，零改动。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/recovery",
        Some("not-a-hex-revision"),
        &disable,
    )
    .await;
    let _ = error_body(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before
    );

    // 陈旧 If-Match（带引号）→ 409 settings_revision_conflict + details.current_revision。
    let stale = format!("\"{}\"", "0".repeat(64));
    assert_ne!(stale, format!("\"{r0}\""));
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/recovery",
        Some(&stale),
        &disable,
    )
    .await;
    let error = error_body(response, StatusCode::CONFLICT, "settings_revision_conflict").await;
    assert_eq!(error["error"]["details"]["current_revision"], r0);
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before,
        "陈旧 revision 不得改写设置文件"
    );

    // 设置与 GET 均保持不变。
    let (status, _, after) =
        take_json(authed_get(&router, &session, "/api/v1/queue/recovery").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["enabled"], true);
    assert_eq!(after["revision"], r0.as_str());
}

#[tokio::test]
async fn queue_recovery_put_updates_settings_revision_and_engine() {
    let fixtures = Fixtures::new("recovery-engine", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    // 先制造队列缓存（主/备 + 旧 pending 位置），供关闭自恢复时观察删除。
    let paths = DataPaths::from_root(&fixtures.data);
    let queue_path = queue_file_path(&paths);
    let backup_path = queue_backup_path(&queue_path);
    let pending_paths = cache::legacy_pending_cache_paths(&paths);
    let mut cache_paths = vec![queue_path.clone(), backup_path.clone()];
    cache_paths.extend(pending_paths.iter().cloned());
    let queue = {
        let runtime = app.state.runtime.lock().expect("运行时锁");
        runtime
            .as_ref()
            .expect("服务运行时应在运行")
            .queue()
            .clone()
    };
    queue.add_command_line_task("恢复测试任务", vec!["-version".to_owned()], false);
    assert!(
        wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
        "任务未出现在队列快照"
    );
    app.state.save_now().expect("初始保存应成功");
    assert!(
        queue_path.is_file() && backup_path.is_file(),
        "初始保存应写队列主/备缓存：{} / {}",
        queue_path.display(),
        backup_path.display()
    );
    for pending in &pending_paths {
        fs::create_dir_all(pending.parent().expect("父目录")).expect("创建旧缓存目录");
        fs::write(pending, b"legacy pending").expect("写旧 pending");
    }

    // 初始设置（GET /settings 提供 ETag；与 /queue/recovery 的 revision 同源）。
    let (status, etag0, settings_body) =
        take_json(authed_get(&router, &session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK);
    let etag0 = etag0.expect("GET /settings 应返回 ETag");
    let r0 = settings_body["revision"]
        .as_str()
        .expect("revision")
        .to_owned();
    assert_eq!(
        settings_body["settings"]["queue"]["self_recovery_enabled"],
        true
    );

    // 关闭自恢复（带引号 ETag 作 If-Match）：保存 → 下发 SetSelfRecovery → 新 revision/ETag。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/recovery",
        Some(&etag0),
        &json!({"enabled": false}).to_string(),
    )
    .await;
    let (status, etag1, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "关闭自恢复应成功：{body}");
    assert_eq!(body["enabled"], false);
    let r1 = body["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    assert_ne!(r1, r0, "保存自恢复开关必须产生新 revision");
    let expected_etag1 = format!("\"{r1}\"");
    assert_eq!(
        etag1.as_deref(),
        Some(expected_etag1.as_str()),
        "关闭自恢复应返回新 ETag"
    );
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(
        r1,
        sha256_hex(&bytes),
        "新 revision 应等于新 Settings.json 字节 SHA-256"
    );
    let persisted = Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("设置可解析");
    assert!(
        !persisted.queue.self_recovery_enabled,
        "Settings.json 的 queue.self_recovery_enabled 应为 false"
    );
    let (status, _, recovery) =
        take_json(authed_get(&router, &session, "/api/v1/queue/recovery").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(recovery["enabled"], false);
    assert_eq!(recovery["revision"], r1.as_str());

    // 引擎可观测行为：关闭后删除主/备/旧 pending 缓存，但保留内存队列。
    assert!(
        wait_until(
            || cache_paths.iter().all(|path| !path.exists()),
            Duration::from_secs(5)
        ),
        "关闭自恢复应删除全部队列缓存（引擎未收到 SetSelfRecovery 或删除未完成）"
    );
    assert_eq!(
        queue.snapshot().len(),
        1,
        "关闭自恢复只停写/删缓存，必须保留内存队列"
    );
    app.state
        .save_now()
        .expect("关闭状态立即保存应成功（不重建缓存）");
    assert!(
        cache_paths.iter().all(|path| !path.exists()),
        "关闭状态下保存不得重建队列缓存"
    );

    // 重新启用（不带引号 revision 作 If-Match）：从当前内存队列重建 v3 检查点。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/recovery",
        Some(&r1),
        &json!({"enabled": true}).to_string(),
    )
    .await;
    let (status, etag2, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "重新启用应成功：{body}");
    assert_eq!(body["enabled"], true);
    let r2 = body["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    assert_ne!(r2, r1);
    let expected_etag2 = format!("\"{r2}\"");
    assert_eq!(etag2.as_deref(), Some(expected_etag2.as_str()));
    let bytes2 = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(r2, sha256_hex(&bytes2));
    let persisted2 = Settings::from_json(&String::from_utf8_lossy(&bytes2)).expect("设置可解析");
    assert!(
        persisted2.queue.self_recovery_enabled,
        "Settings.json 的 queue.self_recovery_enabled 应为 true"
    );
    assert!(
        wait_until(
            || matches!(
                load_journal(&queue_path),
                JournalLoad::Loaded(ref loaded)
                    if !loaded.needs_repair
                        && loaded.file.tasks.len() == 1
                        && loaded.file.tasks[0].name == "恢复测试任务"
            ),
            Duration::from_secs(5)
        ),
        "重新启用应从当前内存队列重建完整检查点（引擎未收到 SetSelfRecovery 或未重建）"
    );
    let (status, _, recovery2) =
        take_json(authed_get(&router, &session, "/api/v1/queue/recovery").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(recovery2["enabled"], true);
    assert_eq!(recovery2["revision"], r2.as_str());
}

#[tokio::test]
async fn queue_recovery_put_runtime_failure_returns_500_but_settings_written() {
    let fixtures = Fixtures::new("recovery-runtime-failure", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (status, etag0, body) =
        take_json(authed_get(&router, &session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK);
    let etag0 = etag0.expect("GET /settings 应返回 ETag");
    let r0 = body["revision"].as_str().expect("revision").to_owned();
    assert!(
        app.state.shutdown_runtime().is_some(),
        "应先停止服务运行时以触发 set_self_recovery 失败"
    );
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/recovery",
        Some(&etag0),
        &json!({"enabled": false}).to_string(),
    )
    .await;
    let error = error_body(response, StatusCode::INTERNAL_SERVER_ERROR, "internal").await;
    let details = &error["error"]["details"];
    assert_eq!(
        details["settings_written"], true,
        "details 应说明设置已写入"
    );
    assert_eq!(
        details["operation"], "set_self_recovery",
        "details 应说明失败的操作"
    );
    let revision = details["revision"].as_str().expect("details.revision");
    assert_ne!(revision, r0);
    assert!(
        details["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "details 应包含运行时错误说明"
    );
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(revision, sha256_hex(&bytes));
    let persisted = Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("设置可解析");
    assert!(
        !persisted.queue.self_recovery_enabled,
        "运行时应用失败时设置仍必须已写入磁盘"
    );
    let (status, _, recovery) =
        take_json(authed_get(&router, &session, "/api/v1/queue/recovery").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(recovery["enabled"], false);
    assert_eq!(recovery["revision"], revision);
}
