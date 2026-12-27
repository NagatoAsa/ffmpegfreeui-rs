//! 任务详情/修改/日志集成测试（`PATCH/GET /tasks/{id}`、`GET /tasks/{id}/log`、
//! `GET /tasks/{id}/log/export`）。
//!
//! 覆盖：
//! - `PATCH /tasks/{id}`：`name`（空串透传，展示回退输入文件名）与 `task_auto_start`
//!   互斥可选（都给/都不给 → 422 `invalid_request`）；不存在 → 404 `task_not_found`；
//!   返回更新后的 `TaskDto`；
//! - `GET /tasks/{id}` → `TaskDetailDto`：含预设全文（`QueueView` 预设备注 JSON 还原）与
//!   步骤列表，**不含日志**；不存在 → 404 `task_not_found`；
//! - `GET /tasks/{id}/log?after_seq=` → `{entries, next_seq}`：仅返回 `seq > after_seq`，
//!   `after_seq` 大于最新 → 空 entries 且 `next_seq` 为当前游标；任务不存在 → 404；
//!   非法 `after_seq` → 400 `bad_request`；会话内 `seq` 跨重置保持单调；
//! - `GET /tasks/{id}/log/export`：`text/plain; charset=utf-8` 附件（`Content-Disposition`
//!   文件名 `task-<id>-log.txt`；仅当前内存日志、原始行文本、无末尾换行）；未认证 401；
//!   任务不存在 404；空日志返回空文本附件。
//!
//! 日志由合成 `QueueEvent::TaskLog` 经真实事件总线/队列事件泵进入 `QueueService` 日志缓存
//! （与引擎产出的事件同一路径）；不依赖真实 ffmpeg 输出时序。

mod support;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::{AutoNamingOption, PresetV6};
use ffmpegfreeui_rs_core::queue::log::{LogCategory, LogEntry};
use ffmpegfreeui_rs_core::queue::{QueueEvent, TaskId, TaskState};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_service::events::{ServiceEvent, ServiceEventBus};
use ffmpegfreeui_rs_web::{AppState, AuthService, build_router};
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 持有可观察的 `AppState` 与数据目录锁；Drop 时停止运行中任务并停后台服务/运行时。
struct StateApp {
    state: Arc<AppState>,
    _lock: DataDirLock,
}

impl Drop for StateApp {
    fn drop(&mut self) {
        let running: Vec<String> = self
            .state
            .queue
            .queue()
            .snapshot()
            .iter()
            .filter(|task| matches!(task.state, TaskState::Running | TaskState::Paused))
            .map(|task| task.id.as_str().to_owned())
            .collect();
        if !running.is_empty() {
            self.state.queue.stop_tasks(&running);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline
                && self.state.queue.queue().snapshot().iter().any(|task| {
                    matches!(task.state, TaskState::Running | TaskState::Paused) || task.executing
                })
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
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

/// 密码认证模式完整装配（显式测试密码 + 低成本 Argon2），保留可观察 `AppState`。
fn password_state_router(fixtures: &Fixtures) -> (Router, StateApp) {
    let mut config = fixtures.config();
    config.no_auth = false;
    let password = TEST_PASSWORD.to_owned();
    let bootstrap = AppState::bootstrap_with_media_roots_and_auth(
        config,
        Some(vec![fixtures.media.clone()]),
        move |config, data| {
            AuthService::with_password(config, data, &password, fast_argon2_params())
        },
    )
    .expect("启动密码认证模式测试 AppState 失败");
    let state = bootstrap.state;
    let app = StateApp {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), app)
}

fn write_executable(path: &Path, content: &[u8]) {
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

fn prepare_environment(fixtures: &Fixtures, auto_start: bool, fake_ffmpeg: &str) {
    let tool_dir = fixtures.root().join("fake-tools");
    write_executable(&tool_dir.join("ffmpeg"), fake_ffmpeg.as_bytes());
    write_executable(&tool_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings.queue.auto_start = auto_start;
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&dir_text));
    settings.ffmpeg_versions.add_custom_dir(&dir_text);
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    let text = settings.to_json_pretty().expect("序列化测试设置失败");
    fs::write(&paths.settings_file, text).expect("写设置文件失败");
}

fn preset_with_note(note: &str) -> PresetV6 {
    PresetV6 {
        preset_note: note.to_owned(),
        output_container: "mkv".to_owned(),
        auto_naming_option: AutoNamingOption::Disabled,
        ..PresetV6::default()
    }
}

fn submit_tasks(
    fixtures: &Fixtures,
    app: &StateApp,
    names: &[&str],
    note: &str,
    allow_auto_start: bool,
) {
    let mut inputs = Vec::with_capacity(names.len());
    for name in names {
        let path = fixtures.media.join("in").join(name);
        fs::create_dir_all(path.parent().expect("输入父目录")).expect("创建输入目录失败");
        fs::write(&path, b"fake media").expect("写测试输入失败");
        inputs.push(path);
    }
    app.state.queue.submit_preset_batch(
        inputs,
        Arc::new(preset_with_note(note)),
        allow_auto_start,
        0,
    );
}

/// 发布一条 `QueueEvent::TaskLog`（经真实事件总线 → 队列事件泵 → `QueueService` 日志缓存）。
fn publish_log(
    events: &ServiceEventBus,
    task_id: &str,
    entries: &[(&str, LogCategory)],
    version: u64,
    structure_version: u64,
    reset: bool,
) {
    let entries: Vec<LogEntry> = entries
        .iter()
        .enumerate()
        .map(|(index, (text, category))| LogEntry {
            seq: u64::try_from(index + 1).unwrap_or(u64::MAX),
            time: SystemTime::now(),
            stage: String::new(),
            text: (*text).to_owned(),
            category: *category,
            is_error: *category == LogCategory::Error,
        })
        .collect();
    events.publish(ServiceEvent::Queue(QueueEvent::TaskLog {
        id: TaskId::from_string(task_id),
        entries,
        version,
        structure_version,
        reset,
        latest_progress: None,
    }));
}

async fn take_json(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = read_bytes(response).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "响应体不是 JSON（{error}）：{}",
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, value)
}

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

async fn authed_raw(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: Vec<u8>,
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
        .oneshot(builder.body(Body::from(body)).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = authed_raw(router, session, method, uri, body.to_string().into_bytes()).await;
    take_json(response).await
}

async fn get_json(router: &Router, session: &SessionCookie, uri: &str) -> (StatusCode, Value) {
    let response = send_authed(
        router,
        session,
        Method::GET,
        uri,
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    take_json(response).await
}

async fn snapshot(router: &Router, session: &SessionCookie) -> Value {
    let (status, body) = get_json(router, session, "/api/v1/queue").await;
    assert_eq!(status, StatusCode::OK, "GET /queue 应 200：{body}");
    body.get("snapshot")
        .cloned()
        .unwrap_or_else(|| panic!("GET /queue 响应缺少 snapshot：{body}"))
}

async fn wait_snapshot(
    router: &Router,
    session: &SessionCookie,
    what: &str,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = snapshot(router, session).await;
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "等待超时：{what}；当前快照：{snapshot}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn find_task<'a>(snapshot: &'a Value, id: &str) -> Option<&'a Value> {
    snapshot["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["id"] == id))
}

fn task_id_by_name(snapshot: &Value, name: &str) -> String {
    snapshot["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|task| task["name"] == name))
        .and_then(|task| task["id"].as_str())
        .unwrap_or_else(|| panic!("快照中找不到任务 {name}：{snapshot}"))
        .to_owned()
}

/// 轮询任务日志路由直到条件满足（`GET /tasks/{id}/log`）。
async fn wait_log(
    router: &Router,
    session: &SessionCookie,
    id: &str,
    what: &str,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let uri = format!("/api/v1/tasks/{id}/log");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, body) = get_json(router, session, &uri).await;
        if status == StatusCode::OK && predicate(&body) {
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "等待超时：{what}（状态 {status}）；当前响应：{body}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// 轮询任务详情路由直到条件满足（`GET /tasks/{id}`）。
async fn wait_detail(
    router: &Router,
    session: &SessionCookie,
    id: &str,
    what: &str,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let uri = format!("/api/v1/tasks/{id}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, body) = get_json(router, session, &uri).await;
        if status == StatusCode::OK && predicate(&body) {
            return body;
        }
        assert!(
            Instant::now() < deadline,
            "等待超时：{what}（状态 {status}）；当前响应：{body}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

// ---------------------------------------------------------------------------
// PATCH /tasks/{id}
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rename_task_and_set_task_auto_start() {
    let fixtures = Fixtures::new("tasks-patch", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    submit_tasks(&fixtures, &app, &["clip.mp4"], "补丁测试预设", false);
    let snap = wait_snapshot(&router, &session, "任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 1)
    })
    .await;
    let id = task_id_by_name(&snap, "clip.mp4");
    let uri = format!("/api/v1/tasks/{id}");

    // 重命名：返回更新后的 TaskDto（列表 DTO 不含预设），快照可见新名称。
    let (status, body) = authed_json(
        &router,
        &session,
        Method::PATCH,
        &uri,
        &json!({"name": "新任务名"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "重命名应 200：{body}");
    assert_eq!(body["id"].as_str(), Some(id.as_str()), "{body}");
    assert_eq!(body["name"].as_str(), Some("新任务名"), "{body}");
    assert!(body.get("preset").is_none(), "TaskDto 不得包含预设：{body}");
    wait_snapshot(&router, &session, "重命名进入快照", |snapshot| {
        find_task(snapshot, &id).is_some_and(|task| task["name"] == "新任务名")
    })
    .await;

    // 空名透传：引擎接受空串（3FUI 标签编辑允许空名），展示回退输入文件名，不报 422。
    let (status, body) =
        authed_json(&router, &session, Method::PATCH, &uri, &json!({"name": ""})).await;
    assert_eq!(status, StatusCode::OK, "空名应透传并 200：{body}");
    assert_eq!(body["id"].as_str(), Some(id.as_str()), "{body}");
    assert_eq!(
        body["name"].as_str(),
        Some("clip.mp4"),
        "空名的展示回退为输入文件名：{body}"
    );
    let snap = wait_snapshot(&router, &session, "空名回退进入快照", |snapshot| {
        find_task(snapshot, &id).is_some_and(|task| task["name"] == "clip.mp4")
    })
    .await;
    assert_ne!(
        find_task(&snap, &id).map(|task| task["name"].clone()),
        Some(json!("新任务名")),
        "旧名称必须已被清空"
    );

    // 互斥可选：同时给或都不给 → 422 invalid_request，任务不变。
    let (status, error) = authed_json(
        &router,
        &session,
        Method::PATCH,
        &uri,
        &json!({"name": "不应生效", "task_auto_start": true}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "同时给 name/task_auto_start 应 422：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request", "{error}");
    let (status, error) = authed_json(&router, &session, Method::PATCH, &uri, &json!({})).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "都不给应 422：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request", "{error}");
    let snap = snapshot(&router, &session).await;
    let task = find_task(&snap, &id).expect("任务仍在队列");
    assert_eq!(task["name"].as_str(), Some("clip.mp4"), "失败补丁不得改名");
    assert_eq!(
        task["allow_auto_start"].as_bool(),
        Some(false),
        "失败补丁不得改自动开始"
    );

    // 单任务自动开始：true → 快照 true；false → false（全局 auto_start=false，任务保持 pending）。
    let (status, body) = authed_json(
        &router,
        &session,
        Method::PATCH,
        &uri,
        &json!({"task_auto_start": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "设置自动开始应 200：{body}");
    assert_eq!(body["allow_auto_start"].as_bool(), Some(true), "{body}");
    assert_eq!(body["id"].as_str(), Some(id.as_str()), "{body}");
    wait_snapshot(
        &router,
        &session,
        "task_auto_start=true 进入快照",
        |snapshot| {
            find_task(snapshot, &id)
                .is_some_and(|task| task["allow_auto_start"] == true && task["state"] == "pending")
        },
    )
    .await;

    let (status, body) = authed_json(
        &router,
        &session,
        Method::PATCH,
        &uri,
        &json!({"task_auto_start": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "关闭自动开始应 200：{body}");
    assert_eq!(body["allow_auto_start"].as_bool(), Some(false), "{body}");
    wait_snapshot(
        &router,
        &session,
        "task_auto_start=false 进入快照",
        |snapshot| {
            find_task(snapshot, &id)
                .is_some_and(|task| task["allow_auto_start"] == false && task["state"] == "pending")
        },
    )
    .await;
}

#[tokio::test]
async fn patch_task_unknown_id_404() {
    let fixtures = Fixtures::new("tasks-patch-missing", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    for body in [
        json!({"name": "x"}),
        json!({"task_auto_start": true}),
        json!({"name": ""}),
    ] {
        let (status, error) = authed_json(
            &router,
            &session,
            Method::PATCH,
            "/api/v1/tasks/missing-task",
            &body,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "不存在的任务应 404：{body} → {error}"
        );
        assert_eq!(error_code(&error), "task_not_found", "{error}");
    }
}

// ---------------------------------------------------------------------------
// GET /tasks/{id}
// ---------------------------------------------------------------------------

#[tokio::test]
async fn task_detail_unknown_id_404() {
    let fixtures = Fixtures::new("tasks-detail-missing", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let (status, error) = get_json(&router, &session, "/api/v1/tasks/missing-task").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "未知任务详情应 404：{error}");
    assert_eq!(error_code(&error), "task_not_found", "{error}");
}

/// 开始带假 ffmpeg 的预设任务后：
/// - 详情含 `task`（列表 DTO，不含 preset）、`preset`（完整预设，中文键）与 `steps`
///   （步骤列表非空，含 `index/display/state/command`）；
/// - 日志缓存中确有该任务的日志（标记文本），但详情 JSON 完全不含日志字段/文本。
#[cfg(unix)]
#[tokio::test]
async fn task_detail_includes_preset_and_steps_excludes_logs() {
    let fixtures = Fixtures::new("tasks-detail", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nsleep 30\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    const NOTE: &str = "详情预设备注-完整预设";
    submit_tasks(&fixtures, &app, &["clip.mp4"], NOTE, false);
    let snap = wait_snapshot(&router, &session, "任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 1)
    })
    .await;
    let id = task_id_by_name(&snap, "clip.mp4");

    const MARKER: &str = "仅存在于日志缓存的标记-ABSENT-IN-DETAIL";

    // 手动开始（全局 auto_start=false），等待引擎生成步骤（假 ffmpeg 长睡保持 running）。
    let (status, body) = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/queue/actions",
        &json!({"action": "start", "ids": [id]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start 应 200：{body}");
    assert_eq!(body["accepted"].as_u64(), Some(1), "{body}");

    wait_detail(
        &router,
        &session,
        &id,
        "步骤生成且任务运行中",
        |detail| {
            detail["task"]["state"] == "running"
                && detail["steps"]
                    .as_array()
                    .is_some_and(|steps| !steps.is_empty())
        },
    )
    .await;

    // 开始会清空任务日志并重置日志事件：必须等任务进入 running（开始阶段的重置日志事件已
    // 处理完）后再写入 MARKER，并先确认它确在当前内存日志中，随后才读详情断言不含日志。
    const MARKER_VERSION: u64 = 2;
    publish_log(
        &app.state.events,
        &id,
        &[(MARKER, LogCategory::Output)],
        MARKER_VERSION,
        MARKER_VERSION,
        true,
    );
    wait_log(&router, &session, &id, "日志进入内存缓存", |body| {
        body["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry["text"] == MARKER))
    })
    .await;

    // 重新读取详情（MARKER 在内存日志缓存中、任务仍在队列且运行中）。
    let (status, detail) = get_json(&router, &session, &format!("/api/v1/tasks/{id}")).await;
    assert_eq!(status, StatusCode::OK, "任务详情应 200：{detail}");
    assert_eq!(
        detail["task"]["id"].as_str(),
        Some(id.as_str()),
        "详情任务 id：{detail}"
    );
    assert_eq!(
        detail["task"]["name"].as_str(),
        Some("clip.mp4"),
        "详情任务名：{detail}"
    );
    assert_eq!(
        detail["task"]["state"].as_str(),
        Some("running"),
        "详情任务状态：{detail}"
    );
    assert!(
        detail["task"].get("preset").is_none(),
        "TaskDto 不含预设全文：{detail}"
    );

    let preset = &detail["preset"];
    assert!(preset.is_object(), "详情应包含预设全文：{detail}");
    assert_eq!(
        preset["预设备注"].as_str(),
        Some(NOTE),
        "详情预设应还原任务预设备注：{detail}"
    );
    assert_eq!(
        preset["输出容器"].as_str(),
        Some("mkv"),
        "详情预设应包含其他字段：{detail}"
    );

    let steps = detail["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("详情 steps 应为数组：{detail}"));
    assert!(!steps.is_empty(), "任务开始后应有步骤：{detail}");
    assert_eq!(
        detail["task"]["step_count"].as_u64(),
        Some(steps.len() as u64),
        "step_count 应与 steps 数量一致：{detail}"
    );
    let first = &steps[0];
    assert_eq!(first["index"].as_u64(), Some(0), "{first}");
    assert!(
        first["display"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "步骤显示名非空：{first}"
    );
    assert!(
        first["state"].as_str().is_some_and(|text| !text.is_empty()),
        "步骤状态非空：{first}"
    );
    let command = first["command"]
        .as_str()
        .unwrap_or_else(|| panic!("步骤命令行应为字符串：{first}"));
    assert!(!command.is_empty(), "步骤命令非空：{first}");
    assert!(
        command.contains("ffmpeg"),
        "步骤命令应实际指向假 ffmpeg：{command}"
    );

    // 详情排除日志：日志当前存在（上方 wait_log 已验证），但详情无日志字段/文本。
    let serialized = detail.to_string();
    assert!(
        !serialized.contains(MARKER),
        "任务详情不得包含日志文本：{detail}"
    );
    for key in ["entries", "logs", "log", "log_entries"] {
        assert!(
            detail.get(key).is_none(),
            "任务详情不得包含日志字段 {key}：{detail}"
        );
    }

    // 清理：停止假 ffmpeg 长任务（AppState Drop 兜底）。
    let (status, body) = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/queue/actions",
        &json!({"action": "stop", "ids": [id]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "stop 应 200：{body}");
    wait_snapshot(&router, &session, "任务已停止", |snapshot| {
        find_task(snapshot, &id).is_some_and(|task| {
            task["state"] == "stopped" && task["executing"].as_bool() == Some(false)
        })
    })
    .await;
}

// ---------------------------------------------------------------------------
// GET /tasks/{id}/log?after_seq=
// ---------------------------------------------------------------------------

#[tokio::test]
async fn log_snapshot_after_seq_filters_and_next_seq() {
    let fixtures = Fixtures::new("tasks-log-snapshot", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    submit_tasks(&fixtures, &app, &["clip.mp4"], "日志测试预设", false);
    let snap = wait_snapshot(&router, &session, "任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 1)
    })
    .await;
    let id = task_id_by_name(&snap, "clip.mp4");

    // 任务存在但尚无日志：空 entries、next_seq=1。
    let (status, body) = get_json(&router, &session, &format!("/api/v1/tasks/{id}/log")).await;
    assert_eq!(status, StatusCode::OK, "空日志快照应 200：{body}");
    assert_eq!(
        body,
        json!({"entries": [], "next_seq": 1}),
        "尚无日志的任务应返回空 entries 与 next_seq=1"
    );

    // 1) 重置式全量日志（3 条）：会话 seq 1..3，next_seq=4。
    publish_log(
        &app.state.events,
        &id,
        &[
            ("第一行", LogCategory::Output),
            ("系统行", LogCategory::System),
            ("错误行", LogCategory::Error),
        ],
        1,
        1,
        true,
    );
    let body = wait_log(&router, &session, &id, "三条日志进入缓存", |body| {
        body["entries"]
            .as_array()
            .is_some_and(|entries| entries.len() == 3)
    })
    .await;
    assert_eq!(body["next_seq"].as_u64(), Some(4), "{body}");
    let entries = body["entries"].as_array().expect("entries 数组");
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["seq"].as_u64().unwrap_or(0))
            .collect::<Vec<_>>(),
        vec![1, 2, 3],
        "会话 seq 应从 1 单调分配：{body}"
    );
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["text"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        vec!["第一行", "系统行", "错误行"],
        "{body}"
    );
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["category"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        vec!["output", "system", "error"],
        "日志类别映射：{body}"
    );
    for entry in entries {
        let time = entry["time"].as_str().unwrap_or("");
        assert_eq!(time.len(), 8, "time 应为 HH:MM:SS：{entry}");
        assert_eq!(time.as_bytes()[2], b':', "time 应为 HH:MM:SS：{entry}");
        assert_eq!(time.as_bytes()[5], b':', "time 应为 HH:MM:SS：{entry}");
    }

    // 2) 追加一条（同 structure_version，reset=false）：seq=4，next_seq=5。
    publish_log(
        &app.state.events,
        &id,
        &[("第四行", LogCategory::Output)],
        2,
        1,
        false,
    );
    let body = wait_log(
        &router,
        &session,
        &id,
        "第四条日志进入缓存",
        |body| {
            body["entries"]
                .as_array()
                .is_some_and(|entries| entries.len() == 4)
        },
    )
    .await;
    assert_eq!(body["next_seq"].as_u64(), Some(5), "{body}");
    assert_eq!(
        body["entries"][3]["seq"].as_u64(),
        Some(4),
        "追加日志应获得 seq=4：{body}"
    );

    // 3) after_seq 过滤：仅返回 seq > after_seq。
    let (status, body) = get_json(
        &router,
        &session,
        &format!("/api/v1/tasks/{id}/log?after_seq=2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["entries"].as_array().map(|entries| entries
            .iter()
            .map(|entry| entry["seq"].as_u64().unwrap_or(0))
            .collect::<Vec<_>>()),
        Some(vec![3, 4]),
        "after_seq=2 只应返回 seq 3、4：{body}"
    );
    assert_eq!(body["next_seq"].as_u64(), Some(5), "{body}");

    // 4) after_seq 等于最新（4）或大于最新（999）→ 空 entries，next_seq=当前游标。
    for after in [4u64, 999] {
        let (status, body) = get_json(
            &router,
            &session,
            &format!("/api/v1/tasks/{id}/log?after_seq={after}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"entries": [], "next_seq": 5}),
            "after_seq={after} 应返回空 entries 且 next_seq=5：{body}"
        );
    }

    // 5) after_seq=0 / 缺省 → 全部条目。
    let (status, body) = get_json(
        &router,
        &session,
        &format!("/api/v1/tasks/{id}/log?after_seq=0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entries"].as_array().map(Vec::len), Some(4), "{body}");
    assert_eq!(body["next_seq"].as_u64(), Some(5), "{body}");
    let (status, body) = get_json(&router, &session, &format!("/api/v1/tasks/{id}/log")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["entries"].as_array().map(Vec::len), Some(4), "{body}");

    // 6) 非法 after_seq → 统一 JSON 错误 400 bad_request（不返回纯文本）。
    for query in ["after_seq=abc", "after_seq=-1", "after_seq=1.5"] {
        let (status, error) = get_json(
            &router,
            &session,
            &format!("/api/v1/tasks/{id}/log?{query}"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "非法 {query} 应 400 JSON 错误：{error}"
        );
        assert_eq!(error_code(&error), "bad_request", "{query}：{error}");
    }

    // 7) 任务不存在 → 404 task_not_found。
    let (status, error) = get_json(&router, &session, "/api/v1/tasks/missing-task/log").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "未知任务日志应 404：{error}");
    assert_eq!(error_code(&error), "task_not_found", "{error}");

    // 8) 重置（structure_version 变化、reset=true）：旧缓存清空、seq 继续单调（5），next_seq=6。
    publish_log(
        &app.state.events,
        &id,
        &[("重建后的唯一行", LogCategory::Output)],
        3,
        2,
        true,
    );
    let body = wait_log(&router, &session, &id, "重置日志进入缓存", |body| {
        body["entries"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1)
    })
    .await;
    assert_eq!(
        body["entries"][0]["seq"].as_u64(),
        Some(5),
        "重置后会话 seq 保持单调：{body}"
    );
    assert_eq!(body["next_seq"].as_u64(), Some(6), "{body}");
    assert_eq!(
        body["entries"][0]["text"].as_str(),
        Some("重建后的唯一行"),
        "{body}"
    );
    let (status, body) = get_json(
        &router,
        &session,
        &format!("/api/v1/tasks/{id}/log?after_seq=4"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries = body["entries"].as_array().expect("entries 数组");
    assert_eq!(entries.len(), 1, "重置后 after_seq=4 应返回 seq=5：{body}");
    assert_eq!(entries[0]["seq"].as_u64(), Some(5), "{body}");
    assert_eq!(
        entries[0]["text"].as_str(),
        Some("重建后的唯一行"),
        "{body}"
    );
    assert_eq!(body["next_seq"].as_u64(), Some(6), "{body}");
}

// ---------------------------------------------------------------------------
// GET /tasks/{id}/log/export
// ---------------------------------------------------------------------------

#[tokio::test]
async fn log_export_returns_attachment_and_requires_auth() {
    let fixtures = Fixtures::new("tasks-log-export", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = password_state_router(&fixtures);
    let peer = "127.0.0.1".parse().expect("解析回环测试地址失败");
    let session = login_password_ok(&router, TEST_PASSWORD, peer).await;

    submit_tasks(&fixtures, &app, &["clip.mp4"], "导出测试预设", false);
    let snap = wait_snapshot(&router, &session, "任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 1)
    })
    .await;
    let id = task_id_by_name(&snap, "clip.mp4");
    let export_uri = format!("/api/v1/tasks/{id}/log/export");

    // 1) 未认证 → 401 unauthenticated（导出路由需会话）。
    let response = send(
        &router,
        Method::GET,
        &export_uri,
        &[("host", HOST)],
        Body::empty(),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "未认证导出应 401：{error}"
    );
    assert_eq!(error_code(&error), "unauthenticated", "{error}");

    // 2) 当前内存日志为 2 行（中文 + 空格）；导出为原始行文本、无末尾换行。
    publish_log(
        &app.state.events,
        &id,
        &[
            ("第一行", LogCategory::Output),
            ("second line", LogCategory::System),
        ],
        1,
        1,
        true,
    );
    wait_log(&router, &session, &id, "两条日志进入缓存", |body| {
        body["entries"]
            .as_array()
            .is_some_and(|entries| entries.len() == 2)
    })
    .await;
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        &export_uri,
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "导出应 200");
    assert_eq!(
        header(&response, "content-type"),
        Some("text/plain; charset=utf-8"),
        "导出应为 text/plain; charset=utf-8"
    );
    assert_eq!(
        header(&response, "cache-control"),
        Some("no-store"),
        "导出应带 Cache-Control: no-store"
    );
    let disposition = header(&response, "content-disposition")
        .unwrap_or_else(|| panic!("导出响应缺少 Content-Disposition"));
    let expected_disposition =
        format!("attachment; filename=\"task-{id}-log.txt\"; filename*=UTF-8''task-{id}-log.txt");
    assert_eq!(
        disposition, expected_disposition,
        "Content-Disposition 文件名应为 task-<id>-log.txt"
    );
    let bytes = read_bytes(response).await;
    assert_eq!(
        String::from_utf8(bytes).expect("导出应为 UTF-8 文本"),
        "第一行\nsecond line",
        "导出应为当前日志原始行、行间换行、无末尾换行"
    );

    // 3) 不存在的任务 → 404 task_not_found。
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        "/api/v1/tasks/missing-task/log/export",
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "未知任务导出应 404：{error}");
    assert_eq!(error_code(&error), "task_not_found", "{error}");

    // 4) 空日志的任务 → 200 空文本附件（仍带附件头）。
    submit_tasks(&fixtures, &app, &["empty.mp4"], "导出测试预设", false);
    let snap = wait_snapshot(&router, &session, "第二个任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 2)
    })
    .await;
    let empty_id = task_id_by_name(&snap, "empty.mp4");
    let empty_uri = format!("/api/v1/tasks/{empty_id}/log/export");
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        &empty_uri,
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "空日志导出应 200");
    assert_eq!(
        header(&response, "content-type"),
        Some("text/plain; charset=utf-8")
    );
    let empty_disposition = format!(
        "attachment; filename=\"task-{empty_id}-log.txt\"; filename*=UTF-8''task-{empty_id}-log.txt"
    );
    assert_eq!(
        header(&response, "content-disposition"),
        Some(empty_disposition.as_str())
    );
    assert!(read_bytes(response).await.is_empty(), "空日志应导出空文本");

    // 5) 仅内存：重置日志缓存后导出只包含重建后的当前内容（旧行不保留）。
    publish_log(
        &app.state.events,
        &id,
        &[("覆盖后的内存日志", LogCategory::Output)],
        2,
        2,
        true,
    );
    wait_log(&router, &session, &id, "重置日志进入缓存", |body| {
        body["entries"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1 && entries[0]["text"] == "覆盖后的内存日志")
    })
    .await;
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        &export_uri,
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = read_bytes(response).await;
    assert_eq!(
        String::from_utf8(bytes).expect("导出应为 UTF-8 文本"),
        "覆盖后的内存日志",
        "导出应只读当前内存日志缓存"
    );
}
