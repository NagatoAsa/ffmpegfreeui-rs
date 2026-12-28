//! 设置 revision 集成测试（`GET/PATCH /api/v1/settings`）。
//!
//! - 全部请求经完整生产装配 + `build_router`（真实 `require_session`/`require_csrf` 中间件）；
//! - ETag 固定为强 ETag `"<sha256>"`（引号包裹小写十六进制）；`If-Match` 接受带引号或不带
//!   引号；缺 `If-Match` 428 `precondition_required`，格式错误 400 `bad_request`；
//! - 不匹配 409 `settings_revision_conflict` + `details.current_revision`；非白名单字段
//!   422 `settings_field_not_writable` + `details.field`；非法值 422 `invalid_settings_value`
//!   + `details.field`/`details.reason`；请求体结构错误 400 `bad_request`；
//! - 成功写入后 revision 与 ETag 等于新 `Settings.json` 字节 SHA-256，且先写盘再
//!   `reload_settings`（runtime 开关/引擎可见）；reload 失败返回 500 `internal` 但设置已写；
//! - 所有失败均零文件改动（逐字节比较）且 revision 不变。

mod support;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::settings::Settings;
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

fn settings_path(fixtures: &Fixtures) -> std::path::PathBuf {
    fixtures.data.join("Settings.json")
}

fn file_sha256(path: &Path) -> String {
    sha256_hex(&fs::read(path).expect("读取设置文件失败"))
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

#[allow(clippy::too_many_arguments)]
async fn authed_json_with(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    if_match: Option<&str>,
    origin: Option<&str>,
    csrf: Option<&str>,
    body: &str,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("content-type", "application/json");
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    if let Some(csrf) = csrf {
        builder = builder.header("x-csrf-token", csrf);
    }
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

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    if_match: Option<&str>,
    body: &str,
) -> Response {
    authed_json_with(
        router,
        session,
        method,
        uri,
        if_match,
        Some(ORIGIN),
        Some(session.csrf.as_str()),
        body,
    )
    .await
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

/// 当前 `GET /settings` 的 `(body, revision, ETag)`（断言 200）。
async fn current_settings(router: &Router, session: &SessionCookie) -> (Value, String, String) {
    let (status, etag, body) =
        take_json(authed_get(router, session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK, "GET /settings 应成功：{body}");
    let revision = body["revision"]
        .as_str()
        .unwrap_or_else(|| panic!("GET /settings 缺少 revision：{body}"))
        .to_owned();
    let etag = etag.unwrap_or_else(|| panic!("GET /settings 缺少 ETag：{body}"));
    (body, revision, etag)
}

#[tokio::test]
async fn get_settings_returns_etag_matching_revision_and_file_sha256() {
    let fixtures = Fixtures::new("settings-get", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let (status, etag, body) =
        take_json(authed_get(&router, &session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK);
    let revision = body["revision"]
        .as_str()
        .expect("响应应包含 revision 字符串")
        .to_owned();
    assert_eq!(
        revision.len(),
        64,
        "revision 应为 64 位十六进制：{revision}"
    );
    assert!(
        revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "revision 应为小写十六进制：{revision}"
    );
    let expected_sha = file_sha256(&settings_path(&fixtures));
    assert_eq!(
        revision, expected_sha,
        "revision 应等于 Settings.json 字节 SHA-256"
    );
    let expected_etag = format!("\"{revision}\"");
    assert_eq!(
        etag.as_deref(),
        Some(expected_etag.as_str()),
        "ETag 应为带引号的强 ETag：{etag:?}"
    );

    // settings 保持 core `Settings` 既有 JSON 形状，与磁盘文件内容一致。
    let persisted = Settings::from_json(&String::from_utf8_lossy(
        &fs::read(settings_path(&fixtures)).expect("读取设置文件"),
    ))
    .expect("持久化设置可解析");
    assert_eq!(
        body["settings"],
        serde_json::to_value(&persisted).expect("序列化设置"),
        "GET /settings 返回的 settings 应与持久化设置一致"
    );
    assert_eq!(body["settings"]["queue"]["auto_start"], true);
    assert_eq!(body["settings"]["queue"]["self_recovery_enabled"], true);
    // Web 端没有回收站：首次默认设置即彻底删除，且不含已移除的死设置键。
    assert_eq!(
        body["settings"]["behavior"]["failed_output_delete"],
        "permanently"
    );
    let body_text = body.to_string();
    for removed in [
        "reset_panel_on_return",
        "open_standalone_panel_in_preset_manager",
    ] {
        assert!(
            !body_text.contains(removed),
            "GET /settings 不应返回已移除死设置 {removed}：{body_text}"
        );
    }
}

#[tokio::test]
async fn patch_settings_missing_if_match_428() {
    let fixtures = Fixtures::new("settings-missing-if-match", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, _) = current_settings(&router, &session).await;
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");

    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        None,
        &json!({"queue": {"concurrency": 2}}).to_string(),
    )
    .await;
    let body = error_body(
        response,
        StatusCode::PRECONDITION_REQUIRED,
        "precondition_required",
    )
    .await;
    assert!(body["error"]["details"].is_null(), "428 不应附带 details");
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before,
        "缺 If-Match 不得改写设置文件"
    );
    let (_, after, _) = current_settings(&router, &session).await;
    assert_eq!(after, revision, "缺 If-Match 不得改变 revision");
}

#[tokio::test]
async fn patch_settings_stale_revision_409_and_file_unchanged() {
    let fixtures = Fixtures::new("settings-stale", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, _) = current_settings(&router, &session).await;
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");

    let stale = "0".repeat(64);
    assert_ne!(stale, revision);
    let stale_if_match = format!("\"{stale}\"");
    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&stale_if_match),
        &json!({"queue": {"concurrency": 7}}).to_string(),
    )
    .await;
    let body = error_body(response, StatusCode::CONFLICT, "settings_revision_conflict").await;
    assert_eq!(
        body["error"]["details"]["current_revision"], revision,
        "409 details.current_revision 应为当前 revision"
    );
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before,
        "陈旧 revision 不得改写设置文件"
    );
    let (_, after, _) = current_settings(&router, &session).await;
    assert_eq!(after, revision, "409 不得改变 revision");
    let persisted = Settings::from_json(&String::from_utf8_lossy(&before)).expect("设置可解析");
    assert_eq!(persisted.queue.concurrency, 1, "409 不得改内存/持久化设置");
}

#[tokio::test]
async fn patch_settings_whitelisted_fields_persist_and_return_new_etag() {
    let fixtures = Fixtures::new("settings-whitelisted", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, old_revision, old_etag) = current_settings(&router, &session).await;
    assert_eq!(old_etag, format!("\"{old_revision}\""));

    let patch = json!({
        "queue": {
            "concurrency": 4,
            "auto_start": false,
            "refresh_interval_ms": 2000,
            "log_keep": 1000,
            "progress_log_keep": 300,
            "show_latest_log": false,
            "log_performance": false,
            "processor_affinity": "0, 2,4"
        },
        "behavior": {
            "failed_output_delete": 1,
            "play_finished_sound": false,
            "system_state_while_running": 2,
            "task_name_obfuscation": 2
        }
    });
    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&old_etag),
        &patch.to_string(),
    )
    .await;
    let (status, etag, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "合法 patch 应成功：{body}");
    let new_revision = body["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    assert_ne!(new_revision, old_revision, "成功写入必须返回新 revision");
    let expected_etag = format!("\"{new_revision}\"");
    assert_eq!(
        etag.as_deref(),
        Some(expected_etag.as_str()),
        "成功写入应返回新 ETag"
    );
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(
        new_revision,
        sha256_hex(&bytes),
        "新 revision 应等于新 Settings.json 字节 SHA-256"
    );
    let settings = &body["settings"];
    assert_eq!(settings["queue"]["concurrency"], 4);
    assert_eq!(settings["queue"]["auto_start"], false);
    assert_eq!(settings["queue"]["refresh_interval_ms"], 2000);
    assert_eq!(settings["queue"]["log_keep"], 1000);
    assert_eq!(settings["queue"]["progress_log_keep"], 300);
    assert_eq!(settings["queue"]["show_latest_log"], false);
    assert_eq!(settings["queue"]["log_performance"], false);
    assert_eq!(settings["queue"]["processor_affinity"], "0, 2,4");
    assert_eq!(
        settings["queue"]["self_recovery_enabled"], true,
        "PATCH 不得改动 queue.self_recovery_enabled"
    );
    // 响应行为枚举为 core serde snake_case 字符串（请求为 3FUI 数值）。
    assert_eq!(settings["behavior"]["failed_output_delete"], "permanently");
    assert_eq!(settings["behavior"]["play_finished_sound"], false);
    assert_eq!(
        settings["behavior"]["system_state_while_running"],
        "default"
    );
    assert_eq!(settings["behavior"]["task_name_obfuscation"], "huaqiang");
    for removed in [
        "reset_panel_on_return",
        "open_standalone_panel_in_preset_manager",
    ] {
        assert!(
            !body.to_string().contains(removed),
            "PATCH 响应不应再包含死设置 {removed}"
        );
    }
    let persisted =
        Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("持久化设置可解析");
    assert_eq!(
        body["settings"],
        serde_json::to_value(&persisted).expect("序列化设置"),
        "响应 settings 应与落盘设置一致"
    );

    // 后续 GET 与响应一致（revision/ETag 同步）。
    let (_, again_revision, again_etag) = current_settings(&router, &session).await;
    assert_eq!(again_revision, new_revision);
    assert_eq!(again_etag, expected_etag);
}

#[tokio::test]
async fn legacy_settings_recycle_bin_and_dead_keys_are_web_effective() {
    let fixtures = Fixtures::new("settings-legacy-web-effective", true);
    fs::create_dir_all(&fixtures.data).expect("创建设置数据目录");
    let old_text = r#"{
        "queue": { "concurrency": 4 },
        "behavior": {
            "failed_output_delete": "recycle_bin",
            "play_finished_sound": false,
            "system_state_while_running": "prevent_display_sleep",
            "reset_panel_on_return": "overview",
            "task_name_obfuscation": "huaqiang",
            "open_standalone_panel_in_preset_manager": true
        }
    }"#;
    fs::write(settings_path(&fixtures), old_text.as_bytes()).expect("写旧设置文件");
    let old_bytes = old_text.as_bytes().to_vec();
    let old_sha = sha256_hex(&old_bytes);

    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (status, etag, body) =
        take_json(authed_get(&router, &session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["revision"].as_str(),
        Some(old_sha.as_str()),
        "加载旧文件不得改变 revision"
    );
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        old_bytes,
        "加载旧设置不得改写文件"
    );
    let settings = &body["settings"];
    // 旧配置为回收站 → Web 按彻底删除显示/处理；死设置键被忽略且其它字段不回退默认。
    assert_eq!(settings["behavior"]["failed_output_delete"], "permanently");
    assert_eq!(settings["behavior"]["play_finished_sound"], false);
    assert_eq!(
        settings["behavior"]["system_state_while_running"],
        "prevent_display_sleep"
    );
    assert_eq!(settings["behavior"]["task_name_obfuscation"], "huaqiang");
    assert_eq!(settings["queue"]["concurrency"], 4);
    for removed in [
        "reset_panel_on_return",
        "open_standalone_panel_in_preset_manager",
    ] {
        assert!(
            !body.to_string().contains(removed),
            "GET /settings 不应返回死设置 {removed}"
        );
    }

    // 任意一次 PATCH 都会把生效值（彻底删除）落盘并丢弃死设置键。
    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&etag.expect("GET 应返回 ETag")),
        &json!({"queue": {"auto_start": false}}).to_string(),
    )
    .await;
    let (status, etag, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "PATCH 应成功：{body}");
    assert_eq!(
        body["settings"]["behavior"]["failed_output_delete"],
        "permanently"
    );
    assert_eq!(body["settings"]["queue"]["auto_start"], false);
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    let persisted_text = String::from_utf8_lossy(&bytes).into_owned();
    for removed in [
        "reset_panel_on_return",
        "open_standalone_panel_in_preset_manager",
        "recycle_bin",
    ] {
        assert!(
            !persisted_text.contains(removed),
            "保存后不应写回 {removed}：{persisted_text}"
        );
    }
    assert!(persisted_text.contains("\"permanently\""));
    let new_revision = body["revision"].as_str().expect("新 revision").to_owned();
    assert_eq!(new_revision, sha256_hex(&bytes));
    assert_eq!(
        body["settings"],
        serde_json::to_value(Settings::from_json(&persisted_text).expect("持久化设置可解析"))
            .expect("序列化设置"),
        "响应 settings 应与落盘设置一致"
    );
    assert_eq!(etag, Some(format!("\"{new_revision}\"")));

    // 旧客户端提交 0（回收站）→ Web 按彻底删除处理并落盘 1，不写回回收站。
    let etag2 = format!("\"{new_revision}\"");
    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&etag2),
        &json!({"behavior": {"failed_output_delete": 0}}).to_string(),
    )
    .await;
    let (status, _, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "PATCH 0 应按彻底删除处理：{body}");
    assert_eq!(
        body["settings"]["behavior"]["failed_output_delete"],
        "permanently"
    );
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    let persisted_text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(persisted_text.contains("\"permanently\""));
    assert!(!persisted_text.contains("\"recycle_bin\""));
}

#[tokio::test]
async fn patch_settings_auto_start_reloads_runtime() {
    let fixtures = Fixtures::new("settings-reload-runtime", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;

    // 1) 关闭自动开始 + 日志/提示音开关：检查 runtime 共享开关即时生效（同步可见）。
    let patch = json!({
        "queue": {"auto_start": false, "log_keep": 1000, "log_performance": false},
        "behavior": {"play_finished_sound": false}
    });
    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&format!("\"{r0}\"")),
        &patch.to_string(),
    )
    .await;
    let (status, _, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "第一次 patch 应成功：{body}");
    let r1 = body["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    let queue = {
        let runtime = app.state.runtime.lock().expect("运行时锁");
        let queue = runtime
            .as_ref()
            .expect("服务运行时应在运行")
            .queue()
            .clone();
        assert!(!queue.auto_start_enabled(), "runtime 自动开始开关应已关闭");
        assert_eq!(
            queue.log_keep().load(Ordering::Relaxed),
            1000,
            "runtime 日志保留开关应已重载"
        );
        assert!(
            !queue.log_performance().load(Ordering::Relaxed),
            "runtime 日志性能计数器开关应已重载"
        );
        assert!(
            !queue.play_finished_sound().load(Ordering::Relaxed),
            "runtime 提示音开关应已重载"
        );
        queue.add_command_line_task("设置重载任务", vec!["-version".to_owned()], false);
        queue
    };
    assert!(
        wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
        "任务未出现在队列快照"
    );
    assert!(
        !queue.snapshot()[0].allow_auto_start,
        "自动开始关闭时新任务不应允许自动开始"
    );

    // 2) 重新打开自动开始：引擎可见变化（未处理任务的 allow_auto_start 被置 true）。
    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&format!("\"{r1}\"")),
        &json!({"queue": {"auto_start": true}}).to_string(),
    )
    .await;
    let (status, _, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "第二次 patch 应成功：{body}");
    assert!(
        queue.auto_start_enabled(),
        "runtime 自动开始开关应已重新开启"
    );
    assert!(
        wait_until(
            || queue
                .snapshot()
                .first()
                .is_some_and(|task| task.allow_auto_start),
            Duration::from_secs(3)
        ),
        "设置重载未把自动开始应用到未处理任务（引擎状态未变化）"
    );
}

#[tokio::test]
async fn patch_settings_rejects_non_whitelisted_key_422_without_write() {
    let fixtures = Fixtures::new("settings-not-writable", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, _) = current_settings(&router, &session).await;
    let etag = format!("\"{revision}\"");
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");

    let cases: Vec<(&str, Value, &str)> = vec![
        ("ui.theme", json!({"ui": {"theme": "light"}}), "ui.theme"),
        ("flat ui.theme", json!({"ui.theme": "light"}), "ui.theme"),
        (
            "ffmpeg_versions",
            json!({"ffmpeg_versions": {}}),
            "ffmpeg_versions",
        ),
        (
            "suppressed_notices",
            json!({"suppressed_notices": ["some.key"]}),
            "suppressed_notices",
        ),
        (
            "snoozed_notices",
            json!({"snoozed_notices": {}}),
            "snoozed_notices",
        ),
        (
            "custom_video_encoders",
            json!({"custom_video_encoders": []}),
            "custom_video_encoders",
        ),
        (
            "queue.self_recovery_enabled",
            json!({"queue": {"self_recovery_enabled": false}}),
            "queue.self_recovery_enabled",
        ),
        ("version", json!({"version": 3}), "version"),
        ("unknown top", json!({"unknown": {}}), "unknown"),
        (
            "unknown top with child",
            json!({"unknown": {"x": 1}}),
            "unknown.x",
        ),
        (
            "unknown queue",
            json!({"queue": {"unknown": 1}}),
            "queue.unknown",
        ),
        (
            "unknown behavior",
            json!({"behavior": {"unknown": true}}),
            "behavior.unknown",
        ),
        (
            "removed reset_panel_on_return",
            json!({"behavior": {"reset_panel_on_return": 0}}),
            "behavior.reset_panel_on_return",
        ),
        (
            "removed open_standalone_panel_in_preset_manager",
            json!({"behavior": {"open_standalone_panel_in_preset_manager": false}}),
            "behavior.open_standalone_panel_in_preset_manager",
        ),
        (
            "mixed valid/invalid",
            json!({"queue": {"concurrency": 5}, "ui": {"theme": "light"}}),
            "ui.theme",
        ),
    ];
    for (label, patch, expected_field) in cases {
        let response = authed_json(
            &router,
            &session,
            Method::PATCH,
            "/api/v1/settings",
            Some(&etag),
            &patch.to_string(),
        )
        .await;
        let body = error_body(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "settings_field_not_writable",
        )
        .await;
        assert_eq!(
            body["error"]["details"]["field"], expected_field,
            "{label}: details.field"
        );
        assert_eq!(
            fs::read(settings_path(&fixtures)).expect("读取设置文件"),
            before,
            "{label}: 失败不得写文件"
        );
        let (_, current, _) = current_settings(&router, &session).await;
        assert_eq!(current, revision, "{label}: 失败不得改 revision");
    }
    let persisted = Settings::from_json(&String::from_utf8_lossy(&before)).expect("设置可解析");
    assert_eq!(
        persisted.queue.concurrency, 1,
        "混合合法/非法字段不得部分写入"
    );
}

#[tokio::test]
async fn patch_settings_rejects_invalid_values_422_without_write() {
    let fixtures = Fixtures::new("settings-invalid", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, _) = current_settings(&router, &session).await;
    let etag = format!("\"{revision}\"");
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");

    let cases: Vec<(&str, Value, &str)> = vec![
        (
            "concurrency_0",
            json!({"queue": {"concurrency": 0}}),
            "queue.concurrency",
        ),
        (
            "concurrency_11",
            json!({"queue": {"concurrency": 11}}),
            "queue.concurrency",
        ),
        (
            "concurrency_type",
            json!({"queue": {"concurrency": "3"}}),
            "queue.concurrency",
        ),
        (
            "concurrency_float",
            json!({"queue": {"concurrency": 3.5}}),
            "queue.concurrency",
        ),
        (
            "refresh_123",
            json!({"queue": {"refresh_interval_ms": 123}}),
            "queue.refresh_interval_ms",
        ),
        (
            "log_42",
            json!({"queue": {"log_keep": 42}}),
            "queue.log_keep",
        ),
        (
            "progress_55",
            json!({"queue": {"progress_log_keep": 55}}),
            "queue.progress_log_keep",
        ),
        (
            "auto_start_type",
            json!({"queue": {"auto_start": 1}}),
            "queue.auto_start",
        ),
        (
            "show_latest_log_type",
            json!({"queue": {"show_latest_log": "yes"}}),
            "queue.show_latest_log",
        ),
        (
            "affinity_token",
            json!({"queue": {"processor_affinity": "0,abc"}}),
            "queue.processor_affinity",
        ),
        (
            "affinity_negative",
            json!({"queue": {"processor_affinity": "-1,2"}}),
            "queue.processor_affinity",
        ),
        (
            "failed_output_delete_99",
            json!({"behavior": {"failed_output_delete": 99}}),
            "behavior.failed_output_delete",
        ),
        (
            "system_state_while_running_99",
            json!({"behavior": {"system_state_while_running": 99}}),
            "behavior.system_state_while_running",
        ),
        (
            "task_name_obfuscation_99",
            json!({"behavior": {"task_name_obfuscation": 99}}),
            "behavior.task_name_obfuscation",
        ),
        (
            "play_finished_sound_type",
            json!({"behavior": {"play_finished_sound": "yes"}}),
            "behavior.play_finished_sound",
        ),
        (
            "behavior_enum_string",
            json!({"behavior": {"failed_output_delete": "permanently"}}),
            "behavior.failed_output_delete",
        ),
        (
            "mixed_valid_invalid",
            json!({"queue": {"concurrency": 5, "refresh_interval_ms": 123}}),
            "queue.refresh_interval_ms",
        ),
    ];
    for (label, patch, expected_field) in cases {
        let response = authed_json(
            &router,
            &session,
            Method::PATCH,
            "/api/v1/settings",
            Some(&etag),
            &patch.to_string(),
        )
        .await;
        let body = error_body(
            response,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_settings_value",
        )
        .await;
        assert_eq!(
            body["error"]["details"]["field"], expected_field,
            "{label}: details.field"
        );
        let reason = body["error"]["details"]["reason"]
            .as_str()
            .expect("details.reason 应为字符串");
        assert!(!reason.is_empty(), "{label}: details.reason 不得为空");
        assert_eq!(
            fs::read(settings_path(&fixtures)).expect("读取设置文件"),
            before,
            "{label}: 失败不得写文件"
        );
        let (_, current, _) = current_settings(&router, &session).await;
        assert_eq!(current, revision, "{label}: 失败不得改 revision");
    }
}

#[tokio::test]
async fn patch_settings_unknown_json_structure_400() {
    let fixtures = Fixtures::new("settings-structure", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, _) = current_settings(&router, &session).await;
    let etag = format!("\"{revision}\"");
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");

    let cases: Vec<(&str, &str, &str)> = vec![
        ("top array", "[1,2,3]", "bad_request"),
        ("top string", "\"text\"", "bad_request"),
        ("top null", "null", "bad_request"),
        ("queue array", r#"{"queue": []}"#, "bad_request"),
        ("queue null", r#"{"queue": null}"#, "bad_request"),
        ("behavior scalar", r#"{"behavior": 3}"#, "bad_request"),
        ("invalid json", "{not json", "invalid_json"),
    ];
    for (label, raw_body, expected_code) in cases {
        let response = authed_json(
            &router,
            &session,
            Method::PATCH,
            "/api/v1/settings",
            Some(&etag),
            raw_body,
        )
        .await;
        let _ = error_body(response, StatusCode::BAD_REQUEST, expected_code).await;
        assert_eq!(
            fs::read(settings_path(&fixtures)).expect("读取设置文件"),
            before,
            "{label}: 结构错误不得写文件"
        );
    }
    let (_, current, _) = current_settings(&router, &session).await;
    assert_eq!(current, revision, "结构错误不得改 revision");
}

#[tokio::test]
async fn patch_settings_concurrent_second_write_conflicts() {
    let fixtures = Fixtures::new("settings-second-write", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;

    // 第一个请求（不带引号的 If-Match）成功。
    let first = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&r0),
        &json!({"queue": {"concurrency": 2}}).to_string(),
    )
    .await;
    let (status, etag, body) = take_json(first).await;
    assert_eq!(status, StatusCode::OK, "第一个写入应成功：{body}");
    let r1 = body["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    assert_ne!(r1, r0);
    let expected_etag = format!("\"{r1}\"");
    assert_eq!(etag.as_deref(), Some(expected_etag.as_str()));
    let bytes_after_first = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(r1, sha256_hex(&bytes_after_first));

    // 第二个顺序请求仍携带旧 ETag：必须 409 且不再改文件。
    let second = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&r0),
        &json!({"queue": {"concurrency": 3}}).to_string(),
    )
    .await;
    let body = error_body(second, StatusCode::CONFLICT, "settings_revision_conflict").await;
    assert_eq!(body["error"]["details"]["current_revision"], r1);
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        bytes_after_first,
        "第二个写入冲突后文件应保持第一次写入的结果"
    );
    let persisted =
        Settings::from_json(&String::from_utf8_lossy(&bytes_after_first)).expect("设置可解析");
    assert_eq!(persisted.queue.concurrency, 2, "第二次写入不得生效");
    let (_, r_after, etag_after) = current_settings(&router, &session).await;
    assert_eq!(r_after, r1);
    assert_eq!(etag_after, expected_etag);
}

#[tokio::test]
async fn patch_settings_malformed_if_match_400() {
    let fixtures = Fixtures::new("settings-malformed-if-match", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, _) = current_settings(&router, &session).await;
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    let quoted = format!("\"{revision}\"");

    let cases: Vec<(&str, String)> = vec![
        ("empty", String::new()),
        ("short", "abc".to_owned()),
        ("non-hex", "z".repeat(64)),
        ("weak", format!("W/{quoted}")),
        ("wildcard", "*".to_owned()),
        ("unbalanced quote", format!("\"{revision}")),
        ("single quote", format!("'{revision}'")),
        ("two values", format!("{quoted}, {quoted}")),
    ];
    for (label, value) in cases {
        let response = authed_json(
            &router,
            &session,
            Method::PATCH,
            "/api/v1/settings",
            Some(&value),
            &json!({"queue": {"concurrency": 2}}).to_string(),
        )
        .await;
        let body = error_body(response, StatusCode::BAD_REQUEST, "bad_request").await;
        assert_eq!(body["error"]["code"], "bad_request", "{label}");
        assert_eq!(
            fs::read(settings_path(&fixtures)).expect("读取设置文件"),
            before,
            "{label}: 格式错误不得写文件"
        );
    }
    let (_, current, _) = current_settings(&router, &session).await;
    assert_eq!(current, revision, "格式错误不得改 revision");
}

#[tokio::test]
async fn patch_settings_reload_failure_returns_500_but_settings_written() {
    let fixtures = Fixtures::new("settings-reload-failure", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, etag0) = current_settings(&router, &session).await;

    // 模拟运行时已停止（reload 失败）：设置写入仍必须成功落盘并返回 500 说明。
    assert!(
        app.state.shutdown_runtime().is_some(),
        "应先停止服务运行时以触发 reload 失败"
    );
    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&etag0),
        &json!({"queue": {"auto_start": false}}).to_string(),
    )
    .await;
    let body = error_body(response, StatusCode::INTERNAL_SERVER_ERROR, "internal").await;
    let details = &body["error"]["details"];
    assert_eq!(
        details["settings_written"], true,
        "details 应说明设置已写入"
    );
    assert_eq!(
        details["operation"], "reload_settings",
        "details 应说明失败的操作"
    );
    let details_revision = details["revision"]
        .as_str()
        .expect("details.revision 应为字符串")
        .to_owned();
    assert_ne!(details_revision, r0, "details.revision 应为新 revision");
    assert!(
        details["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "details 应包含运行时错误说明"
    );

    // 设置确实已写盘且新 revision 与文件一致；GET 仍可读到新设置。
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(details_revision, sha256_hex(&bytes));
    let persisted = Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("设置可解析");
    assert!(
        !persisted.queue.auto_start,
        "reload 失败时设置仍必须已写入磁盘"
    );
    let (status, etag, body) =
        take_json(authed_get(&router, &session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["revision"], details_revision.as_str());
    assert_eq!(body["settings"]["queue"]["auto_start"], false);
    let expected_etag = format!("\"{details_revision}\"");
    assert_eq!(etag.as_deref(), Some(expected_etag.as_str()));
}

#[tokio::test]
async fn patch_settings_write_failure_returns_500_and_keeps_revision() {
    let fixtures = Fixtures::new("settings-write-failure", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, etag) = current_settings(&router, &session).await;

    // 以目录占位 Settings.json：原子写 rename 失败（与 service IO 失败测试同法，root 下也可复现）。
    let path = settings_path(&fixtures);
    fs::remove_file(&path).expect("移除设置文件");
    fs::create_dir(&path).expect("目录占位");

    let response = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/settings",
        Some(&etag),
        &json!({"queue": {"concurrency": 7}}).to_string(),
    )
    .await;
    let error = error_body(response, StatusCode::INTERNAL_SERVER_ERROR, "internal").await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "写盘失败应返回非空中文错误消息：{error}"
    );
    assert!(
        error["error"]["details"].is_null(),
        "写盘失败不得向客户端暴露内部路径/IO 细节：{error}"
    );
    assert!(path.is_dir(), "写盘失败后不得留下部分写入的设置文件");

    // 设置与 revision 保持不变（内存设置/revision 未被提交；GET 仍返回旧值）。
    let (status, etag_after, body) =
        take_json(authed_get(&router, &session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["revision"],
        revision.as_str(),
        "写失败后 revision 不得变化"
    );
    assert_eq!(body["settings"]["queue"]["concurrency"], 1);
    assert_eq!(etag_after.as_deref(), Some(etag.as_str()));
}

#[tokio::test]
async fn write_routes_require_session_csrf_and_origin() {
    let fixtures = Fixtures::new("settings-write-security", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, revision, etag) = current_settings(&router, &session).await;
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");

    // 新路由均需会话：GET/PATCH 无 Cookie → 401 unauthenticated。
    for (method, uri) in [
        (Method::GET, "/api/v1/settings"),
        (Method::GET, "/api/v1/ffmpeg"),
        (Method::GET, "/api/v1/ffmpeg/capabilities"),
        (Method::GET, "/api/v1/queue/recovery"),
    ] {
        let response = send(&router, method, uri, &[("host", HOST)], Body::empty()).await;
        let _ = error_body(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;
    }
    let response = send(
        &router,
        Method::PATCH,
        "/api/v1/settings",
        &[
            ("host", HOST),
            ("content-type", "application/json"),
            ("x-csrf-token", session.csrf.as_str()),
            ("if-match", etag.as_str()),
        ],
        Body::from(json!({"queue": {"concurrency": 2}}).to_string()),
    )
    .await;
    let _ = error_body(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;

    // 所有写路由（含 POST /ffmpeg/scan）缺失/错误 CSRF 或非法 Origin → 403，零改动。
    let writes: Vec<(&str, Method, &str, Option<&str>, String)> = vec![
        (
            "patch settings",
            Method::PATCH,
            "/api/v1/settings",
            Some(etag.as_str()),
            json!({"queue": {"concurrency": 4}}).to_string(),
        ),
        (
            "scan",
            Method::POST,
            "/api/v1/ffmpeg/scan",
            None,
            json!({"directories": []}).to_string(),
        ),
        (
            "put versions",
            Method::PUT,
            "/api/v1/ffmpeg/versions",
            Some(etag.as_str()),
            json!({"custom_dirs": [], "feature_assignments": {}}).to_string(),
        ),
        (
            "put recovery",
            Method::PUT,
            "/api/v1/queue/recovery",
            Some(etag.as_str()),
            json!({"enabled": false}).to_string(),
        ),
    ];
    for (label, method, uri, if_match, body) in writes {
        // 1) 缺 CSRF（Origin 合法）→ 403 csrf_failed。
        let response = authed_json_with(
            &router,
            &session,
            method.clone(),
            uri,
            if_match,
            Some(ORIGIN),
            None,
            &body,
        )
        .await;
        let _ = error_body(response, StatusCode::FORBIDDEN, "csrf_failed").await;
        // 2) 错误 CSRF → 403 csrf_failed。
        let response = authed_json_with(
            &router,
            &session,
            method.clone(),
            uri,
            if_match,
            Some(ORIGIN),
            Some("wrong-token-value"),
            &body,
        )
        .await;
        let _ = error_body(response, StatusCode::FORBIDDEN, "csrf_failed").await;
        // 3) 合法 CSRF + 非法 Origin → 403 origin_not_allowed。
        let response = authed_json_with(
            &router,
            &session,
            method,
            uri,
            if_match,
            Some("http://evil.test"),
            Some(session.csrf.as_str()),
            &body,
        )
        .await;
        let _ = error_body(response, StatusCode::FORBIDDEN, "origin_not_allowed").await;
        assert_eq!(
            fs::read(settings_path(&fixtures)).expect("读取设置文件"),
            before,
            "{label}: 被拒绝的写请求不得写文件"
        );
    }
    let (_, after, _) = current_settings(&router, &session).await;
    assert_eq!(after, revision, "被拒绝的写请求不得改 revision");
}
