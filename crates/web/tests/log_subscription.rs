//! 路由级测试：`GET /events`（SSE、`Last-Event-ID`、帧格式/头）、
//! `POST/DELETE /tasks/{id}/log`（订阅/退订、CSRF/认证）、登出/过期清理、
//! `reset` 标记兼容与端到端日志推送。
//!
//! - SSE 通过 `tower::ServiceExt::oneshot` 建立真实响应体流，按 `\n\n` 解析帧；
//! - 任务日志经真实事件总线（`QueueEvent::TaskLog` → `QueueService` 缓存 → 派生
//!   `ServiceEvent::TaskLog` → `EventPump` → `EventHub`）流动，不依赖真实 ffmpeg 输出；
//! - `reset=true` 的 TaskLog 不当作追加日志推送，而是发送 `resync{gap}` 让客户端重取
//!   `GET /tasks/{id}/log`（冻结 `log` 事件形状无 reset 字段）。

mod support;

use std::fs;
use std::future::poll_fn;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::{Body, BodyDataStream};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::{AutoNamingOption, PresetV6};
use ffmpegfreeui_rs_core::queue::log::{LogCategory, LogEntry};
use ffmpegfreeui_rs_core::queue::{QueueEvent, TaskId, TaskState};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_service::api::events::NoticeEventDto;
use ffmpegfreeui_rs_service::api::queue::TaskFailedDto;
use ffmpegfreeui_rs_service::events::{NoticeLevel, ServiceEvent, ServiceEventBus};
use ffmpegfreeui_rs_web::auth::SESSION_TTL_SECS;
use ffmpegfreeui_rs_web::sse::SseEvent;
use ffmpegfreeui_rs_web::{AppState, AuthService, build_router};
use futures_core::Stream;
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 持有可观察的 `AppState` 与数据目录锁；Drop 时停止运行中任务并停止后台服务/运行时。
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

/// 写入假 ffmpeg/ffprobe，并设置功能目录与自动开始开关（任务日志由测试注入）。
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

/// 入队一个任务并等待其进入队列视图（不启动引擎）。
fn enqueue_task(fixtures: &Fixtures, app: &StateApp, name: &str) -> String {
    let input = fixtures.media.join("in").join(name);
    fs::create_dir_all(input.parent().expect("输入父目录")).expect("创建输入目录失败");
    fs::write(&input, b"fake media").expect("写测试输入失败");
    app.state.queue.submit_preset_batch(
        vec![input],
        Arc::new(preset_with_note("日志测试预设")),
        false,
        0,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(task) = app
            .state
            .queue
            .snapshot_shared()
            .tasks
            .iter()
            .find(|task| task.dto.name == name)
        {
            return task.dto.id.clone();
        }
        assert!(Instant::now() < deadline, "等待任务入队超时：{name}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 通过真实事件总线注入 `QueueEvent::TaskLog`（经 AppState 事件泵写入 `QueueService` 缓存）。
fn inject_task_log(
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

fn wait_log_len(app: &StateApp, task_id: &str, expected_len: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some((entries, _)) = app.state.queue.log_snapshot(task_id, None)
            && entries.len() == expected_len
        {
            return;
        }
        assert!(Instant::now() < deadline, "等待日志进入队列缓存超时");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_log_contains(app: &StateApp, task_id: &str, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some((entries, _)) = app.state.queue.log_snapshot(task_id, None)
            && entries.iter().any(|entry| entry.text == marker)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待日志标记进入缓存超时：{marker}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_task_running(app: &StateApp, task_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(task) = app
            .state
            .queue
            .snapshot_shared()
            .tasks
            .iter()
            .find(|task| task.dto.id == task_id)
            && task.dto.state == "running"
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待任务进入 running 超时：{task_id}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 原始 SSE 响应体读取与帧解析
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct SseFrameOwned {
    id: Option<u64>,
    event: Option<String>,
    data: Option<String>,
    retry: Option<u64>,
}

impl SseFrameOwned {
    fn json(&self) -> Value {
        serde_json::from_str(self.data.as_deref().unwrap_or(""))
            .unwrap_or_else(|error| panic!("SSE data 不是合法 JSON（{error}）：{:?}", self.data))
    }
}

struct SseReader {
    body: Pin<Box<BodyDataStream>>,
    buffer: String,
    eof: bool,
}

impl SseReader {
    fn new(response: Response) -> Self {
        Self {
            body: Box::pin(response.into_body().into_data_stream()),
            buffer: String::new(),
            eof: false,
        }
    }

    async fn next_frame(&mut self) -> Option<SseFrameOwned> {
        loop {
            if let Some(index) = self.buffer.find("\n\n") {
                let raw = self.buffer[..index].to_owned();
                self.buffer.drain(..index + 2);
                if raw.trim().is_empty() {
                    continue;
                }
                return Some(parse_frame(raw));
            }
            if self.eof {
                return None;
            }
            match poll_fn(|cx| self.body.as_mut().poll_next(cx)).await {
                Some(Ok(bytes)) => {
                    self.buffer.push_str(&String::from_utf8_lossy(&bytes));
                }
                Some(Err(error)) => panic!("读取 SSE 响应体失败：{error}"),
                None => {
                    self.eof = true;
                    if self.buffer.trim().is_empty() {
                        return None;
                    }
                }
            }
        }
    }
}

fn parse_frame(raw: String) -> SseFrameOwned {
    let mut id = None;
    let mut event = None;
    let mut data = None;
    let mut retry = None;
    for line in raw.lines() {
        if let Some(value) = line.strip_prefix("id: ") {
            id = value.trim().parse::<u64>().ok();
        } else if let Some(value) = line.strip_prefix("event: ") {
            event = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("data: ") {
            data = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("retry: ") {
            retry = value.trim().parse::<u64>().ok();
        }
    }
    SseFrameOwned {
        id,
        event,
        data,
        retry,
    }
}

async fn open_events(
    router: &Router,
    session: &SessionCookie,
    last_event_id: Option<u64>,
) -> Response {
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/events")
        .header("cookie", session.cookie.clone())
        .header("host", HOST);
    if let Some(id) = last_event_id {
        builder = builder.header("last-event-id", id.to_string());
    }
    router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

async fn next_frame(reader: &mut SseReader) -> SseFrameOwned {
    tokio::time::timeout(Duration::from_secs(5), reader.next_frame())
        .await
        .expect("等待 SSE 帧超时")
        .expect("SSE 流意外结束")
}

async fn next_event_named(reader: &mut SseReader, event: &str) -> SseFrameOwned {
    for _ in 0..200 {
        let frame = next_frame(reader).await;
        if frame.event.as_deref() == Some(event) {
            return frame;
        }
    }
    panic!("等待 SSE 事件 {event} 超时");
}

async fn expect_stream_end(reader: &mut SseReader) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "等待 SSE 流结束超时");
        match tokio::time::timeout(remaining, reader.next_frame()).await {
            Ok(None) => return,
            Ok(Some(_)) => continue,
            Err(_) => panic!("等待 SSE 流结束超时"),
        }
    }
}

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone())
        .header("content-type", "application/json");
    let response = router
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_string()))
                .expect("构造测试请求失败"),
        )
        .await
        .expect("路由服务返回错误");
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

async fn post_subscribe_log(router: &Router, session: &SessionCookie, id: &str) -> Response {
    send_authed(
        router,
        session,
        Method::POST,
        &format!("/api/v1/tasks/{id}/log"),
        HOST,
        Some(ORIGIN),
        Some(&session.csrf),
        Body::empty(),
    )
    .await
}

async fn delete_subscribe_log(router: &Router, session: &SessionCookie, id: &str) -> Response {
    send_authed(
        router,
        session,
        Method::DELETE,
        &format!("/api/v1/tasks/{id}/log"),
        HOST,
        Some(ORIGIN),
        Some(&session.csrf),
        Body::empty(),
    )
    .await
}

// ---------------------------------------------------------------------------
// 认证 / SSE 帧格式 / 实时事件
// ---------------------------------------------------------------------------

#[tokio::test]
async fn events_requires_auth() {
    let fixtures = Fixtures::new("log-events-auth", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, _app) = password_state_router(&fixtures);

    // 无 Cookie：401 统一 JSON 错误（不得建立 SSE 流）。
    let response = get(&router, "/api/v1/events").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], "unauthenticated");

    // 无效/过期 Cookie：401。
    let response = send(
        &router,
        Method::GET,
        "/api/v1/events",
        &[("cookie", "ffmpegfreeui_session=invalid"), ("host", HOST)],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // 有效会话：200 text/event-stream。
    let session = login_password_ok(&router, TEST_PASSWORD, IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let response = open_events(&router, &session, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        header(&response, "content-type")
            .is_some_and(|value| value.starts_with("text/event-stream")),
        "SSE Content-Type：{:?}",
        header(&response, "content-type")
    );
}

#[tokio::test]
async fn events_stream_emits_snapshot_first_with_sse_framing() {
    let fixtures = Fixtures::new("log-events-framing", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let response = open_events(&router, &session, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "cache-control"),
        Some("no-cache"),
        "SSE 不得被缓存（Cache-Control: no-cache）"
    );
    assert_eq!(
        header(&response, "x-accel-buffering"),
        Some("no"),
        "反代不得缓冲 SSE（X-Accel-Buffering: no）"
    );
    assert_eq!(
        header(&response, "x-content-type-options"),
        Some("nosniff"),
        "全局安全头仍生效"
    );
    let mut reader = SseReader::new(response);

    // 首帧 snapshot（id/event/data/retry 帧格式）。
    let snapshot = next_frame(&mut reader).await;
    assert_eq!(
        snapshot.event.as_deref(),
        Some("snapshot"),
        "首帧必须是 snapshot"
    );
    assert!(snapshot.id.is_some(), "snapshot 帧应带 id");
    assert_eq!(snapshot.retry, Some(3000), "snapshot 帧应设置 retry: 3000");
    let data = snapshot.json();
    assert!(data["tasks"].is_array(), "snapshot tasks：{data}");
    assert!(data["auto_start"].is_boolean(), "{data}");
    assert!(data["concurrency"].is_u64(), "{data}");
    assert!(data["generated_at_unix_ms"].is_u64(), "{data}");

    // 实时事件经 EventPump 转换发布：id 递增、event/data 形状符合契约。
    app.state.events.publish(ServiceEvent::Notice {
        level: NoticeLevel::Info,
        text: "实时通知".to_owned(),
        key: None,
    });
    let notice = next_event_named(&mut reader, "notice").await;
    let snapshot_id = snapshot.id.expect("snapshot id");
    assert!(
        notice.id.is_some_and(|id| id > snapshot_id),
        "实时事件 id 必须递增：snapshot={snapshot_id}, notice={notice:?}"
    );
    assert_eq!(notice.json()["level"], "info");
    assert_eq!(notice.json()["text"], "实时通知");
    assert!(
        notice.json().get("key").is_none(),
        "无 key 时应省略：{notice:?}"
    );
}

#[tokio::test]
async fn events_stream_replays_missing_events_with_last_event_id() {
    let fixtures = Fixtures::new("log-events-replay", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    let snapshot = next_frame(&mut reader).await;
    assert_eq!(snapshot.event.as_deref(), Some("snapshot"));

    app.state.hub.publish(SseEvent::Notice(
        ffmpegfreeui_rs_service::api::events::NoticeEventDto {
            level: NoticeLevel::Info,
            text: "first".to_owned(),
            key: None,
        },
    ));
    let first = next_event_named(&mut reader, "notice").await;
    assert_eq!(first.json()["text"], "first");
    let first_id = first.id.expect("first id");

    // 断开连接：SSE 连接断开不自动退订（此用例未订阅日志），但连接资源应清理。
    drop(reader);

    let second_id = app.state.hub.publish(SseEvent::Notice(
        ffmpegfreeui_rs_service::api::events::NoticeEventDto {
            level: NoticeLevel::Info,
            text: "second".to_owned(),
            key: None,
        },
    ));
    assert!(second_id > first_id);

    // 携带 Last-Event-ID 重连：仅重放缺失事件（不重发快照/已见事件）。
    let response = open_events(&router, &session, Some(first_id)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut replayed = SseReader::new(response);
    let mut frames = Vec::new();
    loop {
        let frame = next_frame(&mut replayed).await;
        let is_second =
            frame.event.as_deref() == Some("notice") && frame.json()["text"] == "second";
        if is_second {
            assert_eq!(frame.id, Some(second_id), "重放事件应保留原 id");
            break;
        }
        frames.push(frame);
        assert!(frames.len() < 50, "重放事件过多：{frames:?}");
    }
    for frame in &frames {
        assert_ne!(
            frame.event.as_deref(),
            Some("snapshot"),
            "有效 Last-Event-ID 重连不得再发 snapshot：{frame:?}"
        );
        if frame.event.as_deref() == Some("notice") {
            assert_ne!(frame.json()["text"], "first", "不得重复已见事件：{frame:?}");
        }
    }
}

#[tokio::test]
async fn events_stream_unknown_last_event_id_sends_resync_server_restart() {
    let fixtures = Fixtures::new("log-events-restart", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let response = open_events(&router, &session, Some(9_999_999)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut reader = SseReader::new(response);
    let resync = next_event_named(&mut reader, "resync").await;
    assert_eq!(resync.json(), json!({"reason": "server_restart"}));
    let snapshot = next_event_named(&mut reader, "snapshot").await;
    assert!(snapshot.id.is_some());
}

// ---------------------------------------------------------------------------
// 日志订阅 / 退订路由
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_log_subscribe_returns_initial_entries_and_delete_unsubscribes() {
    let fixtures = Fixtures::new("log-subscribe-route", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let id = enqueue_task(&fixtures, &app, "clip.mp4");

    inject_task_log(
        &app.state.events,
        &id,
        &[
            ("第一行", LogCategory::Output),
            ("系统行", LogCategory::System),
        ],
        1,
        1,
        true,
    );
    wait_log_len(&app, &id, 2);

    // 首次订阅：返回初始 `{entries, next_seq}`，并调用 request_log（视图含日志缓存）。
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["next_seq"], 3, "初始快照 next_seq：{body}");
    assert_eq!(
        body["entries"].as_array().map(|entries| entries
            .iter()
            .map(|entry| entry["text"].clone())
            .collect::<Vec<_>>()),
        Some(vec![json!("第一行"), json!("系统行")]),
        "初始 entries：{body}"
    );
    assert_eq!(
        body["entries"].as_array().map(|entries| entries
            .iter()
            .map(|entry| entry["seq"].clone())
            .collect::<Vec<_>>()),
        Some(vec![json!(1), json!(2)]),
        "会话 seq：{body}"
    );
    assert_eq!(
        body["entries"][0]["category"], "output",
        "日志类别映射：{body}"
    );
    assert_eq!(app.state.hub.log_subscriber_count(&id), 1);
    assert!(
        app.state.queue.snapshot_shared().logs.contains_key(&id),
        "订阅后 request_log 使视图含日志缓存"
    );

    // 重复订阅幂等：仍返回快照且引用计数不累加。
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    let duplicate = read_json(response).await;
    assert_eq!(duplicate, body, "重复订阅应返回同一快照");
    assert_eq!(app.state.hub.log_subscriber_count(&id), 1, "重复订阅幂等");

    // DELETE 退订：204，最后一方触发 close_log_task 并移除请求缓存。
    let response = delete_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(app.state.hub.log_subscriber_count(&id), 0);
    assert!(
        !app.state.queue.snapshot_shared().logs.contains_key(&id),
        "退订最后一方后移除日志请求缓存"
    );
    // 重复 DELETE 幂等；未知任务 DELETE 亦 204。
    let response = delete_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = delete_subscribe_log(&router, &session, "missing-task").await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // 未知任务 POST → 404 task_not_found。
    let response = post_subscribe_log(&router, &session, "missing-task").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], "task_not_found");

    // 写路由需 CSRF：缺失 → 403 csrf_failed；未认证 → 401。
    let uri = format!("/api/v1/tasks/{id}/log");
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        &uri,
        HOST,
        Some(ORIGIN),
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], "csrf_failed");

    let response = send(
        &router,
        Method::POST,
        &uri,
        &[("host", HOST)],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn log_events_end_to_end_after_enqueue_and_run() {
    let fixtures = Fixtures::new("log-events-e2e", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nsleep 30\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let id = enqueue_task(&fixtures, &app, "clip.mp4");

    // 真实启动任务（假 ffmpeg 长睡保持 running），满足入队→运行路径。
    let (status, body) = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/queue/actions",
        &json!({"action": "start", "ids": [id]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start 应 200：{body}");
    wait_task_running(&app, &id);

    // 建立 SSE 并订阅日志。
    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.state.hub.log_subscriber_count(&id), 1);

    // 先注入一次 reset（结构版本 2；SSE 侧应为 resync，而非追加日志）。
    inject_task_log(
        &app.state.events,
        &id,
        &[("初始日志", LogCategory::Output)],
        2,
        2,
        true,
    );
    wait_log_contains(&app, &id, "初始日志");
    let _ = next_event_named(&mut reader, "resync").await;

    // 再追加一条（同 structure_version、reset=false）：事件泵应作为 SSE `log` 下发。
    const MARKER: &str = "端到端日志标记-E2E";
    inject_task_log(
        &app.state.events,
        &id,
        &[(MARKER, LogCategory::Output)],
        3,
        2,
        false,
    );
    wait_log_contains(&app, &id, MARKER);

    let log_frame = next_event_named(&mut reader, "log").await;
    let data = log_frame.json();
    assert_eq!(data["task_id"], id, "log 事件 task_id：{data}");
    assert!(
        data["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry["text"] == MARKER)),
        "log 事件应携带追加条目：{data}"
    );
    let entry = data["entries"]
        .as_array()
        .and_then(|entries| entries.iter().find(|entry| entry["text"] == MARKER))
        .expect("找到标记条目");
    assert!(
        entry["seq"].as_u64().is_some_and(|seq| seq > 0),
        "条目应有会话 seq：{entry}"
    );
    assert!(
        data["next_seq"]
            .as_u64()
            .is_some_and(|next| { entry["seq"].as_u64().is_some_and(|seq| next > seq) }),
        "next_seq 应大于条目 seq：{data}"
    );

    // 清理：停止假 ffmpeg 任务。
    let (status, body) = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/queue/actions",
        &json!({"action": "stop", "ids": [id]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "stop 应 200：{body}");
}

#[tokio::test]
async fn task_failed_event_contains_exit_code_key_log_and_suggestions() {
    let fixtures = Fixtures::new("log-task-failed", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    let snapshot = next_frame(&mut reader).await;
    assert_eq!(snapshot.event.as_deref(), Some("snapshot"));

    let dto = TaskFailedDto {
        id: "task-failed-1".to_owned(),
        name: "失败任务".to_owned(),
        title: "编码失败（退出码 1）".to_owned(),
        exit_code: Some(1),
        key_log: Some("Invalid data found when processing input".to_owned()),
        suggestions: vec!["检查输入文件是否损坏".to_owned()],
        suppress_key: None,
    };
    app.state
        .events
        .publish(ServiceEvent::TaskFailed(dto.clone()));

    let frame = next_event_named(&mut reader, "task_failed").await;
    assert!(
        frame.id.is_some_and(|id| id > snapshot.id.unwrap_or(0)),
        "task_failed 事件应带递增 id：{frame:?}"
    );
    let data = frame.json();
    assert_eq!(data["id"], "task-failed-1");
    assert_eq!(data["name"], "失败任务");
    assert_eq!(data["title"], "编码失败（退出码 1）");
    assert_eq!(data["exit_code"], 1);
    assert_eq!(data["key_log"], "Invalid data found when processing input");
    assert_eq!(data["suggestions"], json!(["检查输入文件是否损坏"]));
    assert!(
        data.get("suppress_key").is_none(),
        "无 suppress_key 时省略：{data}"
    );
    assert_eq!(data, serde_json::to_value(&dto).expect("序列化 DTO"));
}

#[tokio::test]
async fn batch_event_from_enqueue_is_delivered_over_sse() {
    let fixtures = Fixtures::new("log-batch-sse", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    let snapshot = next_frame(&mut reader).await;
    assert_eq!(snapshot.event.as_deref(), Some("snapshot"));

    // 真实批量入队路径：submit_preset_batch → worker → ServiceEvent::Batch → SSE。
    let input = fixtures.media.join("in").join("batch.mp4");
    fs::create_dir_all(input.parent().expect("输入父目录")).expect("创建输入目录失败");
    fs::write(&input, b"fake media").expect("写测试输入失败");
    let request_id = app.state.queue.submit_preset_batch(
        vec![input],
        Arc::new(preset_with_note("批次 SSE 测试")),
        false,
        0,
    );
    let frame = next_event_named(&mut reader, "batch").await;
    assert!(
        frame.id.is_some_and(|id| id > snapshot.id.unwrap_or(0)),
        "batch 事件应带递增 id：{frame:?}"
    );
    let data = frame.json();
    assert_eq!(data["request_id"], request_id, "batch request_id：{data}");
    assert_eq!(data["added"], 1, "应加入 1 个任务：{data}");
    assert_eq!(
        data["failures"].as_array().map(Vec::len),
        Some(0),
        "成功批次无 failures：{data}"
    );
}

#[tokio::test]
async fn logout_removes_session_log_subscriptions() {
    let fixtures = Fixtures::new("log-logout", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = password_state_router(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let id = enqueue_task(&fixtures, &app, "clip.mp4");
    inject_task_log(
        &app.state.events,
        &id,
        &[("退出前日志", LogCategory::Output)],
        1,
        1,
        true,
    );
    wait_log_len(&app, &id, 1);

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.state.hub.log_subscriber_count(&id), 1);
    assert!(app.state.queue.snapshot_shared().logs.contains_key(&id));

    // 登出：移除会话日志订阅/引用计数、关闭其 SSE 流，并清 Cookie。
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        HOST,
        Some(ORIGIN),
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        app.state.hub.log_subscriber_count(&id),
        0,
        "登出必须清理会话日志订阅"
    );
    assert!(
        !app.state.queue.snapshot_shared().logs.contains_key(&id),
        "登出使最后订阅者离开 → close_log_task"
    );
    expect_stream_end(&mut reader).await;

    // 旧 Cookie 已失效：随后访问 SSE 为 401。
    let response = open_events(&router, &session, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn expired_session_cleanup_removes_log_subscriptions_and_ends_streams() {
    let fixtures = Fixtures::new("log-expire", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = password_state_router(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let id = enqueue_task(&fixtures, &app, "clip.mp4");
    inject_task_log(
        &app.state.events,
        &id,
        &[("过期前日志", LogCategory::Output)],
        1,
        1,
        true,
    );
    wait_log_len(&app, &id, 1);

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.state.hub.log_subscriber_count(&id), 1);

    // 会话过期清理：Auth 会话 + EventHub 日志订阅/流一并清理。
    let after_expiry = SystemTime::now() + Duration::from_secs(SESSION_TTL_SECS.saturating_add(60));
    app.state.cleanup_expired_sessions(after_expiry);

    assert_eq!(app.state.hub.log_subscriber_count(&id), 0);
    assert!(
        !app.state.queue.snapshot_shared().logs.contains_key(&id),
        "过期清理使最后订阅者离开 → close_log_task"
    );
    expect_stream_end(&mut reader).await;
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        "/api/v1/auth/session",
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "过期会话应被拒绝"
    );
}

#[tokio::test]
async fn log_reset_event_sends_resync_instead_of_append() {
    let fixtures = Fixtures::new("log-reset-sse", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let id = enqueue_task(&fixtures, &app, "clip.mp4");

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);

    // reset=true：全量重建日志；冻结 SSE `log` 形状无 reset 字段 → 发送 resync(gap) 让客户端重取。
    inject_task_log(
        &app.state.events,
        &id,
        &[
            ("重建后的全量日志", LogCategory::Output),
            ("第二行", LogCategory::System),
        ],
        2,
        2,
        true,
    );
    let resync = next_event_named(&mut reader, "resync").await;
    assert_eq!(
        resync.json(),
        json!({"reason": "gap"}),
        "reset 应以 resync(gap) 通知重同步"
    );

    // resync 后客户端重取：GET /tasks/{id}/log 返回重建后的全量内容。
    wait_log_len(&app, &id, 2);
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        &format!("/api/v1/tasks/{id}/log"),
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(
        body["entries"].as_array().map(|entries| entries
            .iter()
            .map(|entry| entry["text"].clone())
            .collect::<Vec<_>>()),
        Some(vec![json!("重建后的全量日志"), json!("第二行")]),
        "重取应得到重建内容：{body}"
    );

    // reset 不能被当作追加日志事件推送：随后发布普通通知，在收到通知前不得出现 log 事件。
    app.state.events.publish(ServiceEvent::Notice {
        level: NoticeLevel::Info,
        text: "reset 后通知".to_owned(),
        key: None,
    });
    let mut seen = Vec::new();
    loop {
        let frame = next_frame(&mut reader).await;
        if frame.event.as_deref() == Some("notice") && frame.json()["text"] == "reset 后通知" {
            break;
        }
        seen.push(frame.event);
        assert!(seen.len() < 50, "reset 后事件过多：{seen:?}");
    }
    assert!(
        !seen.iter().any(|event| event.as_deref() == Some("log")),
        "reset=true 不得作为追加 log 事件发送（应重同步）：{seen:?}"
    );
}

#[tokio::test]
async fn sse_disconnect_keeps_log_subscription_until_delete() {
    let fixtures = Fixtures::new("log-disconnect", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let id = enqueue_task(&fixtures, &app, "disc.mp4");
    inject_task_log(
        &app.state.events,
        &id,
        &[("断线前日志", LogCategory::Output)],
        1,
        1,
        true,
    );
    wait_log_len(&app, &id, 1);

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(app.state.hub.log_subscriber_count(&id), 1);

    // 断开 SSE（模拟刷新）：日志订阅保留，连接资源随下一次发布/连接结束清理。
    drop(reader);
    app.state.events.publish(ServiceEvent::Notice {
        level: NoticeLevel::Info,
        text: "断线后事件".to_owned(),
        key: None,
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        app.state.hub.log_subscriber_count(&id),
        1,
        "SSE 连接断开不得自动退订日志"
    );
    assert!(
        app.state.queue.snapshot_shared().logs.contains_key(&id),
        "断线后日志请求缓存保留"
    );

    // 刷新后重连并重复订阅：幂等仍返回初始快照（不累加引用）。
    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(
        body["entries"][0]["text"], "断线前日志",
        "重连/重复订阅应返回初始快照：{body}"
    );
    assert_eq!(
        app.state.hub.log_subscriber_count(&id),
        1,
        "重连后重复订阅幂等"
    );

    // 只有显式 DELETE 才退订。
    let response = delete_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(app.state.hub.log_subscriber_count(&id), 0);
    assert!(!app.state.queue.snapshot_shared().logs.contains_key(&id));
}

#[tokio::test]
async fn begin_shutdown_ends_sse_streams() {
    let fixtures = Fixtures::new("log-shutdown", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );

    // 优雅关闭阶段 2：置关闭通知后全部 SSE 流结束。
    app.state.begin_shutdown();
    assert!(app.state.is_shutting_down());
    expect_stream_end(&mut reader).await;
}

#[tokio::test]
async fn restart_starts_with_empty_logs_and_resyncs_old_last_event_id() {
    let fixtures = Fixtures::new("log-restart", true);
    prepare_environment(&fixtures, false, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let id = enqueue_task(&fixtures, &app, "restart.mp4");
    inject_task_log(
        &app.state.events,
        &id,
        &[("重启前日志", LogCategory::Output)],
        1,
        1,
        true,
    );
    wait_log_len(&app, &id, 1);
    let response = open_events(&router, &session, None).await;
    let mut reader = SseReader::new(response);
    assert_eq!(
        next_frame(&mut reader).await.event.as_deref(),
        Some("snapshot")
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(reader);

    // 推进旧进程事件 id，确保它大于新进程启动后的事件 id（模拟上一进程的 Last-Event-ID）。
    for index in 0..600 {
        app.state.hub.publish(SseEvent::Notice(NoticeEventDto {
            level: NoticeLevel::Info,
            text: format!("旧进程 {index}"),
            key: None,
        }));
    }
    let old_last_id = app.state.hub.latest_event_id();
    assert!(old_last_id > 600, "旧进程事件 id 应已推进：{old_last_id}");
    app.state.save_now().expect("保存队列失败");
    drop(app);
    drop(router);

    // 重启：同一数据目录；队列恢复，日志仅内存 → 为空；新 hub 从空开始。
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if app
            .state
            .queue
            .snapshot_shared()
            .tasks
            .iter()
            .any(|task| task.dto.id == id)
        {
            break;
        }
        assert!(Instant::now() < deadline, "重启后队列应恢复任务：{id}");
        std::thread::sleep(Duration::from_millis(10));
    }
    let new_latest = app.state.hub.latest_event_id();
    assert!(
        old_last_id > new_latest,
        "旧进程 Last-Event-ID 应大于新进程最新 id：old={old_last_id}, new={new_latest}"
    );

    // 重启后日志缓存为空（仅内存），订阅返回空快照。
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        &format!("/api/v1/tasks/{id}/log"),
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(
        body,
        json!({"entries": [], "next_seq": 1}),
        "重启后日志仅内存应为空：{body}"
    );
    let response = post_subscribe_log(&router, &session, &id).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(
        body,
        json!({"entries": [], "next_seq": 1}),
        "重启后订阅日志应返回空快照：{body}"
    );

    // 旧进程 Last-Event-ID 重连：resync(server_restart) + 新快照。
    let response = open_events(&router, &session, Some(old_last_id)).await;
    let mut reader = SseReader::new(response);
    let resync = next_frame(&mut reader).await;
    assert_eq!(
        resync.event.as_deref(),
        Some("resync"),
        "旧进程 Last-Event-ID 应触发 resync：{resync:?}"
    );
    assert_eq!(
        resync.json(),
        json!({"reason": "server_restart"}),
        "跨进程/重启必须为 server_restart"
    );
    let snapshot = next_frame(&mut reader).await;
    assert_eq!(snapshot.event.as_deref(), Some("snapshot"));
}
