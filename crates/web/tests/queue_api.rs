//! 队列控制 API 集成测试（`GET /queue`、`POST /queue/actions`、`PUT /queue/order`）。
//!
//! 覆盖：
//! - `GET /queue` → `{snapshot}`：`tasks`/`auto_start`/`concurrency`/`generated_at_unix_ms`
//!   与设置一致；列表 DTO 不包含预设全文（详情才含）；
//! - `POST /queue/actions`：逐 action 以可观测状态验证映射（`start`/`pause`/`resume`/
//!   `stop`/`reset`/`remove`/`cancel_auto_start`/`move_up`/`move_down`/`apply_preset`）；
//!   未知 action / 空 ids → 422 `invalid_request`；未知任务 id 不校验存在性（`{accepted}`）；
//!   `apply_preset` 按名称（内置→用户→社区）或 `preset_json` 预解析，未知名称 404
//!   `preset_not_found`、非法 JSON 422 `invalid_preset`；
//! - `PUT /queue/order`：完整排列校验（缺失/重复/未知 id → 422 `invalid_request`），
//!   合法顺序 → 204 且队列顺序改变；
//! - 所有队列/任务写路由需会话 + CSRF + Origin（认证测试见本文件末尾）。
//!
//! 事件观测：`AppState::bootstrap` 的队列事件泵把 `ServiceEvent::Queue` 应用到
//! `QueueService` 并在批末发布快照，因此本文件全部通过真实 `GET /queue` / `GET /tasks/{id}`
//! 观察引擎处理结果（不使用测试专用 hook）。

mod support;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::io::PresetIo;
use ffmpegfreeui_rs_core::preset::{AutoNamingOption, PresetV6};
use ffmpegfreeui_rs_core::queue::TaskState;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 持有可观察的 `AppState` 与数据目录锁；Drop 时先停止运行中任务，再停后台服务/运行时
/// （避免测试失败时遗留假 ffmpeg 的 sleep 子进程）。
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

/// 受控设置 + 假 ffmpeg/ffprobe：队列自动开始/并发与 PrimaryEncode 功能路径可控。
fn prepare_environment(fixtures: &Fixtures, auto_start: bool, concurrency: u32, fake_ffmpeg: &str) {
    let tool_dir = fixtures.root().join("fake-tools");
    write_executable(&tool_dir.join("ffmpeg"), fake_ffmpeg.as_bytes());
    write_executable(&tool_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings.queue.auto_start = auto_start;
    settings.queue.concurrency = concurrency;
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

/// 直接经 `QueueService::submit_preset_batch`（`POST /queue/files` 的同一服务入口）入队
/// 待处理任务；测试聚焦路由，不重复入队校验。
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

fn write_user_preset(fixtures: &Fixtures, name: &str, preset: &PresetV6) {
    let dir = fixtures.data.join("Preset_v6").join("User");
    fs::create_dir_all(&dir).expect("创建用户预设目录失败");
    fs::write(
        dir.join(format!("{name}.json")),
        PresetIo::to_json_pretty(preset),
    )
    .expect("写用户预设失败");
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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

fn task_ids(snapshot: &Value) -> Vec<String> {
    snapshot["tasks"]
        .as_array()
        .map(|tasks| {
            tasks
                .iter()
                .map(|task| {
                    task["id"]
                        .as_str()
                        .unwrap_or_else(|| panic!("任务缺少 id：{task}"))
                        .to_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn post_action(
    router: &Router,
    session: &SessionCookie,
    body: &Value,
) -> (StatusCode, Value) {
    authed_json(router, session, Method::POST, "/api/v1/queue/actions", body).await
}

/// 发送仅含 `action`/`ids` 的动作并断言 200 `{accepted}`（唯一字段）。
async fn expect_action_accepted(
    router: &Router,
    session: &SessionCookie,
    action: &str,
    ids: &[&str],
    accepted: usize,
) {
    let (status, body) = post_action(router, session, &json!({"action": action, "ids": ids})).await;
    assert_eq!(status, StatusCode::OK, "动作 {action} 应 200：{body}");
    assert_eq!(
        body["accepted"].as_u64(),
        Some(accepted as u64),
        "动作 {action} accepted 不符：{body}"
    );
    assert_eq!(
        body.as_object().map(|object| object.len()),
        Some(1),
        "动作 {action} 响应只应包含 accepted：{body}"
    );
}

// ---------------------------------------------------------------------------
// GET /queue
// ---------------------------------------------------------------------------

#[tokio::test]
async fn get_queue_returns_snapshot_with_tasks_and_settings() {
    let fixtures = Fixtures::new("queue-snapshot", true);
    prepare_environment(&fixtures, false, 3, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    const SECRET_NOTE: &str = "仅详情可见的预设私有备注-ZZZ-不进入列表";
    submit_tasks(&fixtures, &app, &["one.mp4", "two.mp4"], SECRET_NOTE, false);

    let before_ms = now_ms();
    let snapshot = wait_snapshot(
        &router,
        &session,
        "两个任务出现在 GET /queue",
        |snapshot| {
            snapshot["tasks"]
                .as_array()
                .is_some_and(|tasks| tasks.len() == 2)
        },
    )
    .await;
    let after_ms = now_ms();

    assert_eq!(
        snapshot["tasks"].as_array().map(Vec::len),
        Some(2),
        "快照应包含 2 个任务：{snapshot}"
    );
    assert_eq!(
        snapshot["auto_start"].as_bool(),
        Some(false),
        "auto_start 应反映设置（false）"
    );
    assert_eq!(
        snapshot["concurrency"].as_u64(),
        Some(3),
        "concurrency 应反映设置（3）"
    );
    let generated = snapshot["generated_at_unix_ms"]
        .as_u64()
        .unwrap_or_else(|| panic!("缺少 generated_at_unix_ms：{snapshot}"));
    assert!(
        generated >= before_ms && generated <= after_ms,
        "generated_at_unix_ms 应在请求区间内：{generated} not in [{before_ms}, {after_ms}]"
    );

    let tasks = snapshot["tasks"].as_array().expect("tasks 数组");
    assert_eq!(
        tasks
            .iter()
            .map(|task| task["name"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        vec!["one.mp4", "two.mp4"],
        "任务顺序应与入队顺序一致"
    );
    for task in tasks {
        assert_eq!(
            task["state"].as_str(),
            Some("pending"),
            "auto_start=false 时任务应保持未处理"
        );
        assert!(
            task.get("preset").is_none(),
            "列表 DTO 不得包含预设全文：{task}"
        );
        assert!(
            task.get("preset_json").is_none(),
            "列表 DTO 不得包含预设 JSON：{task}"
        );
    }

    // 原始响应：`{snapshot}` 包装、JSON 内容类型、no-store、且不含预设备注全文。
    let response = send_authed(
        &router,
        &session,
        Method::GET,
        "/api/v1/queue",
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header(&response, "cache-control"),
        Some("no-store"),
        "GET /queue 应带 Cache-Control: no-store"
    );
    assert!(
        header(&response, "content-type")
            .unwrap_or("")
            .starts_with("application/json"),
        "GET /queue 应为 application/json"
    );
    let (_, body) = take_json(response).await;
    let keys: Vec<&str> = body
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        vec!["snapshot"],
        "GET /queue 顶层仅应有 snapshot：{body}"
    );
    assert!(
        !body.to_string().contains(SECRET_NOTE),
        "GET /queue 不得返回预设全文/备注：{body}"
    );
}

// ---------------------------------------------------------------------------
// POST /queue/actions
// ---------------------------------------------------------------------------

/// 逐 action 的可观测映射证据（真实引擎 + 假 ffmpeg）：
/// - `cancel_auto_start`：待处理任务 `allow_auto_start` true → false；
/// - `move_up`/`move_down`：队列顺序交换（运行中任务位置不变）；
/// - `apply_preset`：任务详情中预设被替换（按名称解析）；
/// - `start` → running、`pause` → paused、`resume` → running、`stop` → stopped、
///   `reset` → pending、`remove`：任务从快照消失；
/// - 清理：停止/移除占用槽的运行任务。
#[cfg(unix)]
#[tokio::test]
async fn queue_actions_map_to_expected_commands() {
    let fixtures = Fixtures::new("queue-actions", true);
    // 全局自动开始 = true、并发 1；假 ffmpeg 长睡，任务在测试期间保持运行。
    prepare_environment(&fixtures, true, 1, "#!/bin/sh\nsleep 30\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    // R：入队后自动开始，占住唯一并发槽；后续批次因「有调度中任务」不会自动开始。
    submit_tasks(&fixtures, &app, &["r.mp4"], "动作测试预设", true);
    let snap = wait_snapshot(&router, &session, "R 自动开始运行", |snapshot| {
        snapshot["tasks"].as_array().is_some_and(|tasks| {
            tasks.len() == 1 && tasks[0]["name"] == "r.mp4" && tasks[0]["state"] == "running"
        })
    })
    .await;
    let r_id = task_id_by_name(&snap, "r.mp4");

    submit_tasks(
        &fixtures,
        &app,
        &["a.mp4", "b.mp4", "c.mp4"],
        "动作测试预设",
        true,
    );
    let snap = wait_snapshot(
        &router,
        &session,
        "A/B/C 待处理且允许自动开始",
        |snapshot| {
            let Some(tasks) = snapshot["tasks"].as_array() else {
                return false;
            };
            tasks.len() == 4
                && tasks[1]["name"] == "a.mp4"
                && tasks[2]["name"] == "b.mp4"
                && tasks[3]["name"] == "c.mp4"
                && tasks[1..].iter().all(|task| {
                    task["state"] == "pending" && task["allow_auto_start"].as_bool() == Some(true)
                })
        },
    )
    .await;
    let a_id = task_id_by_name(&snap, "a.mp4");
    let b_id = task_id_by_name(&snap, "b.mp4");
    let c_id = task_id_by_name(&snap, "c.mp4");
    assert_eq!(
        task_ids(&snap),
        vec![r_id.clone(), a_id.clone(), b_id.clone(), c_id.clone()],
        "初始顺序应为入队顺序 R,A,B,C"
    );

    // 1) cancel_auto_start：B 的 allow_auto_start true → false（A/C 不受影响）。
    expect_action_accepted(&router, &session, "cancel_auto_start", &[&b_id], 1).await;
    wait_snapshot(&router, &session, "cancel_auto_start 生效", |snapshot| {
        find_task(snapshot, &b_id).is_some_and(|task| task["allow_auto_start"] == false)
            && find_task(snapshot, &a_id).is_some_and(|task| task["allow_auto_start"] == true)
            && find_task(snapshot, &c_id).is_some_and(|task| task["allow_auto_start"] == true)
    })
    .await;

    // 2) move_up C：R,A,B,C → R,A,C,B；move_down C：回到 R,A,B,C。
    expect_action_accepted(&router, &session, "move_up", &[&c_id], 1).await;
    wait_snapshot(&router, &session, "move_up 交换顺序", |snapshot| {
        task_ids(snapshot) == vec![r_id.clone(), a_id.clone(), c_id.clone(), b_id.clone()]
    })
    .await;
    expect_action_accepted(&router, &session, "move_down", &[&c_id], 1).await;
    wait_snapshot(&router, &session, "move_down 恢复顺序", |snapshot| {
        task_ids(snapshot) == vec![r_id.clone(), a_id.clone(), b_id.clone(), c_id.clone()]
    })
    .await;

    // 3) apply_preset（按名称）：C 的预设替换为 "apply-target"。
    write_user_preset(&fixtures, "apply-target", &preset_with_note("应用到任务"));
    let (status, body) = post_action(
        &router,
        &session,
        &json!({"action": "apply_preset", "ids": [c_id], "preset": {"name": "apply-target"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "apply_preset 应 200：{body}");
    assert_eq!(body["accepted"].as_u64(), Some(1), "{body}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, detail) = get_json(&router, &session, &format!("/api/v1/tasks/{c_id}")).await;
        if status == StatusCode::OK && detail["preset"]["预设备注"].as_str() == Some("应用到任务")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "apply_preset 未在超时内生效（状态 {status}）：{detail}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 4) remove C：从快照消失（可移除状态由引擎判定）。
    expect_action_accepted(&router, &session, "remove", &[&c_id], 1).await;
    wait_snapshot(&router, &session, "remove C 生效", |snapshot| {
        task_ids(snapshot) == vec![r_id.clone(), a_id.clone(), b_id.clone()]
    })
    .await;

    // 5) start → running、pause → paused、resume → running、stop → stopped、reset → pending。
    expect_action_accepted(&router, &session, "start", &[&a_id], 1).await;
    wait_snapshot(&router, &session, "start 后 running", |snapshot| {
        find_task(snapshot, &a_id).is_some_and(|task| {
            task["state"] == "running" && task["executing"].as_bool() == Some(true)
        })
    })
    .await;

    expect_action_accepted(&router, &session, "pause", &[&a_id], 1).await;
    wait_snapshot(&router, &session, "pause 后 paused", |snapshot| {
        find_task(snapshot, &a_id).is_some_and(|task| task["state"] == "paused")
    })
    .await;

    expect_action_accepted(&router, &session, "resume", &[&a_id], 1).await;
    wait_snapshot(&router, &session, "resume 后 running", |snapshot| {
        find_task(snapshot, &a_id).is_some_and(|task| task["state"] == "running")
    })
    .await;

    expect_action_accepted(&router, &session, "stop", &[&a_id], 1).await;
    wait_snapshot(
        &router,
        &session,
        "stop 后 stopped 且不再执行",
        |snapshot| {
            find_task(snapshot, &a_id).is_some_and(|task| {
                task["state"] == "stopped" && task["executing"].as_bool() == Some(false)
            })
        },
    )
    .await;

    expect_action_accepted(&router, &session, "reset", &[&a_id], 1).await;
    wait_snapshot(&router, &session, "reset 后 pending", |snapshot| {
        find_task(snapshot, &a_id).is_some_and(|task| task["state"] == "pending")
    })
    .await;

    // 6) remove A/B：移除剩余待处理任务，确保停止 R 时无待自动开始任务。
    expect_action_accepted(&router, &session, "remove", &[&a_id, &b_id], 2).await;
    wait_snapshot(&router, &session, "remove A/B 生效", |snapshot| {
        task_ids(snapshot) == vec![r_id.clone()]
    })
    .await;

    // 7) 清理 R：stop → stopped，remove → 空队列。
    expect_action_accepted(&router, &session, "stop", &[&r_id], 1).await;
    wait_snapshot(&router, &session, "stop R 生效", |snapshot| {
        find_task(snapshot, &r_id).is_some_and(|task| {
            task["state"] == "stopped" && task["executing"].as_bool() == Some(false)
        })
    })
    .await;
    expect_action_accepted(&router, &session, "remove", &[&r_id], 1).await;
    wait_snapshot(&router, &session, "队列清空", |snapshot| {
        snapshot["tasks"].as_array().is_some_and(Vec::is_empty)
    })
    .await;
}

#[tokio::test]
async fn queue_action_unknown_action_422() {
    let fixtures = Fixtures::new("queue-unknown-action", true);
    prepare_environment(&fixtures, false, 1, "#!/bin/sh\nexit 0\n");
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let cases = [
        json!({"action": "explode", "ids": ["x"]}),
        json!({"action": "START", "ids": ["x"]}),
        json!({"action": "start "}),
        json!({"ids": ["x"]}),
    ];
    for body in cases {
        let (status, error) = post_action(&router, &session, &body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "未知/缺失 action 应 422：{body} → {error}"
        );
        assert_eq!(
            error_code(&error),
            "invalid_request",
            "未知/缺失 action 错误码：{error}"
        );
    }
}

#[tokio::test]
async fn queue_action_empty_ids_422_for_id_actions() {
    let fixtures = Fixtures::new("queue-empty-ids", true);
    prepare_environment(&fixtures, false, 1, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    submit_tasks(&fixtures, &app, &["keep.mp4"], "原始预设备注", false);
    let snap = wait_snapshot(&router, &session, "任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 1)
    })
    .await;
    let id = task_id_by_name(&snap, "keep.mp4");

    // 10 个 action 全部需要非空 ids：空 ids → 422 invalid_request，且任务不受影响。
    for action in [
        "start",
        "pause",
        "resume",
        "stop",
        "reset",
        "remove",
        "cancel_auto_start",
        "move_up",
        "move_down",
        "apply_preset",
    ] {
        let body = json!({
            "action": action,
            "ids": [],
            // 故意使用非法 preset_json：若先解析预设会得到 422 invalid_preset；
            // 断言 422 invalid_request 证明「空 ids 校验先于预设解析」。
            "preset": {"preset_json": "{invalid-preset-json"},
        });
        let (status, error) = post_action(&router, &session, &body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "action {action} 空 ids 应 422：{error}"
        );
        assert_eq!(
            error_code(&error),
            "invalid_request",
            "action {action} 空 ids 错误码：{error}"
        );
    }
    let snap = snapshot(&router, &session).await;
    assert_eq!(task_ids(&snap), vec![id.clone()], "空 ids 失败不得改变队列");
    assert_eq!(
        find_task(&snap, &id).map(|task| task["state"].clone()),
        Some(json!("pending")),
        "空 ids 失败不得改变任务状态"
    );

    // move_up/move_down 仅支持单个任务 id（多选排序应走 PUT /queue/order）。
    for action in ["move_up", "move_down"] {
        let body = json!({"action": action, "ids": [id, "second-id"]});
        let (status, error) = post_action(&router, &session, &body).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "action {action} 多 id 应 422：{error}"
        );
        assert_eq!(error_code(&error), "invalid_request");
    }

    // 未知任务 id：不校验存在性，返回 {accepted: ids.len()}，随后快照保持原样。
    expect_action_accepted(&router, &session, "start", &["missing-task-id"], 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let snap = snapshot(&router, &session).await;
    assert_eq!(task_ids(&snap), vec![id], "未知 id 动作不得新增/移除任务");
}

#[tokio::test]
async fn apply_preset_by_name_and_by_json() {
    let fixtures = Fixtures::new("queue-apply-preset", true);
    prepare_environment(&fixtures, false, 1, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    submit_tasks(&fixtures, &app, &["a.mp4", "b.mp4"], "原始预设备注", false);
    let snap = wait_snapshot(&router, &session, "两个任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 2)
    })
    .await;
    let a_id = task_id_by_name(&snap, "a.mp4");
    let b_id = task_id_by_name(&snap, "b.mp4");

    // 按名称：写入用户预设并应用（内置→用户→社区解析）。
    write_user_preset(&fixtures, "apply-target", &preset_with_note("来自名称预设"));
    let (status, body) = post_action(
        &router,
        &session,
        &json!({"action": "apply_preset", "ids": [a_id], "preset": {"name": "apply-target"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "按名称 apply_preset 应 200：{body}");
    assert_eq!(body["accepted"].as_u64(), Some(1), "{body}");

    // 按 preset_json：未保存预设在内存中解析并应用（不写盘、不改其他任务）。
    let json_preset = preset_with_note("来自JSON预设");
    let (status, body) = post_action(
        &router,
        &session,
        &json!({
            "action": "apply_preset",
            "ids": [b_id],
            "preset": {"preset_json": PresetIo::to_json_pretty(&json_preset)},
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "按 JSON apply_preset 应 200：{body}"
    );
    assert_eq!(body["accepted"].as_u64(), Some(1), "{body}");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status_a, detail_a) =
            get_json(&router, &session, &format!("/api/v1/tasks/{a_id}")).await;
        let (status_b, detail_b) =
            get_json(&router, &session, &format!("/api/v1/tasks/{b_id}")).await;
        let a_ok = status_a == StatusCode::OK
            && detail_a["preset"]["预设备注"].as_str() == Some("来自名称预设")
            && detail_a["preset"]["输出容器"].as_str() == Some("mkv");
        let b_ok = status_b == StatusCode::OK
            && detail_b["preset"]["预设备注"].as_str() == Some("来自JSON预设")
            && detail_b["preset"]["输出容器"].as_str() == Some("mkv");
        if a_ok && b_ok {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "apply_preset 未在超时内生效：A（{status_a}）={detail_a}；B（{status_b}）={detail_b}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 应用预设只替换任务预设快照：数量/顺序/状态/名称不变。
    let snap = wait_snapshot(&router, &session, "任务仍为 pending", |snapshot| {
        let Some(tasks) = snapshot["tasks"].as_array() else {
            return false;
        };
        tasks.len() == 2
            && tasks[0]["name"] == "a.mp4"
            && tasks[1]["name"] == "b.mp4"
            && tasks.iter().all(|task| task["state"] == "pending")
    })
    .await;
    assert_eq!(task_ids(&snap), vec![a_id, b_id]);
    assert!(
        !snap.to_string().contains("来自名称预设") && !snap.to_string().contains("来自JSON预设"),
        "列表快照不应包含预设备注：{snap}"
    );
}

#[tokio::test]
async fn apply_preset_unknown_name_404() {
    let fixtures = Fixtures::new("queue-apply-unknown", true);
    prepare_environment(&fixtures, false, 1, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    submit_tasks(&fixtures, &app, &["clip.mp4"], "原始预设备注", false);
    let snap = wait_snapshot(&router, &session, "任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 1)
    })
    .await;
    let id = task_id_by_name(&snap, "clip.mp4");

    // 未知预设名（内置/用户/社区均不存在）→ 404 preset_not_found。
    let (status, error) = post_action(
        &router,
        &session,
        &json!({"action": "apply_preset", "ids": [id], "preset": {"name": "不存在的预设"}}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "未知预设名应 404：{error}");
    assert_eq!(error_code(&error), "preset_not_found", "{error}");

    // 既有名称又给 JSON → 422 invalid_request（严格二选一）。
    let (status, error) = post_action(
        &router,
        &session,
        &json!({
            "action": "apply_preset",
            "ids": [id],
            "preset": {
                "name": "apply-target",
                "preset_json": PresetIo::to_json_pretty(&preset_with_note("同时提供")),
            },
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "同时给 name/preset_json 应 422：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request");

    // 两者都不给 → 422 invalid_request。
    let (status, error) = post_action(
        &router,
        &session,
        &json!({"action": "apply_preset", "ids": [id], "preset": {}}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "缺失 preset 应 422：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request");

    // 非法 preset_json → 422 invalid_preset（消息含解析原因）。
    let (status, error) = post_action(
        &router,
        &session,
        &json!({
            "action": "apply_preset",
            "ids": [id],
            "preset": {"preset_json": "{not-json"},
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "非法预设 JSON 应 422：{error}"
    );
    assert_eq!(error_code(&error), "invalid_preset", "{error}");

    // 所有失败均不得替换任务预设。
    let (status, detail) = get_json(&router, &session, &format!("/api/v1/tasks/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["preset"]["预设备注"].as_str(),
        Some("原始预设备注"),
        "失败的应用预设不得修改任务：{detail}"
    );
}

// ---------------------------------------------------------------------------
// PUT /queue/order
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reorder_requires_full_permutation() {
    let fixtures = Fixtures::new("queue-order", true);
    prepare_environment(&fixtures, false, 1, "#!/bin/sh\nexit 0\n");
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    submit_tasks(
        &fixtures,
        &app,
        &["a.mp4", "b.mp4", "c.mp4"],
        "排序测试预设",
        false,
    );
    let snap = wait_snapshot(&router, &session, "三个任务入队", |snapshot| {
        snapshot["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.len() == 3)
    })
    .await;
    let a_id = task_id_by_name(&snap, "a.mp4");
    let b_id = task_id_by_name(&snap, "b.mp4");
    let c_id = task_id_by_name(&snap, "c.mp4");
    let original = vec![a_id.clone(), b_id.clone(), c_id.clone()];
    assert_eq!(task_ids(&snap), original);

    let invalid_cases = [
        ("缺少一个 id", json!({"ids": [a_id, b_id]})),
        ("重复 id", json!({"ids": [a_id, a_id, b_id]})),
        (
            "未知 id 顶替",
            json!({"ids": [a_id, b_id, "missing-task-id"]}),
        ),
        (
            "多出未知 id",
            json!({"ids": [a_id, b_id, c_id, "missing-task-id"]}),
        ),
        ("空顺序", json!({"ids": []})),
    ];
    for (what, body) in invalid_cases {
        let response = authed_raw(
            &router,
            &session,
            Method::PUT,
            "/api/v1/queue/order",
            body.to_string().into_bytes(),
        )
        .await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{what} 应 422：{error}"
        );
        assert_eq!(error_code(&error), "invalid_request", "{what}：{error}");
    }
    // 非法顺序一次都不得改变队列。
    let snap = snapshot(&router, &session).await;
    assert_eq!(task_ids(&snap), original, "非法排序不得改变队列顺序");

    // 合法完整排列 → 204 空体，队列顺序改变。
    let reordered = json!({"ids": [c_id, a_id, b_id]});
    let response = authed_raw(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/order",
        reordered.to_string().into_bytes(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(
        read_bytes(response).await.is_empty(),
        "PUT /queue/order 204 响应应为空体"
    );
    wait_snapshot(&router, &session, "重排生效", |snapshot| {
        task_ids(snapshot) == vec![c_id.clone(), a_id.clone(), b_id.clone()]
    })
    .await;

    // 当前顺序本身也是合法完整排列。
    let response = authed_raw(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/order",
        json!({"ids": [c_id, a_id, b_id]}).to_string().into_bytes(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(
        read_bytes(response).await.is_empty(),
        "幂等完整顺序也应 204 空体"
    );
}

// ---------------------------------------------------------------------------
// 认证 / CSRF / Origin
// ---------------------------------------------------------------------------

#[tokio::test]
async fn queue_routes_require_auth_and_csrf_for_mutations() {
    let fixtures = Fixtures::new("queue-auth-csrf", true);
    prepare_environment(&fixtures, false, 1, "#!/bin/sh\nexit 0\n");
    let (router, _app) = password_router_app(&fixtures);
    let peer = "127.0.0.1".parse().expect("解析回环测试地址失败");

    let read_uris = [
        "/api/v1/queue",
        "/api/v1/tasks/some-task",
        "/api/v1/tasks/some-task/log",
        "/api/v1/tasks/some-task/log/export",
    ];
    let write_routes = [
        (
            Method::POST,
            "/api/v1/queue/actions",
            json!({"action": "remove", "ids": ["unknown-id"]}),
        ),
        (Method::PUT, "/api/v1/queue/order", json!({"ids": []})),
        (
            Method::PATCH,
            "/api/v1/tasks/some-task",
            json!({"task_auto_start": true}),
        ),
    ];

    // 1) 未认证（无 Cookie）：所有读/写路由均 401 unauthenticated。
    for uri in read_uris {
        let response = send(&router, Method::GET, uri, &[("host", HOST)], Body::empty()).await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "未认证 GET {uri} 应 401：{error}"
        );
        assert_eq!(error_code(&error), "unauthenticated", "{uri}：{error}");
    }
    for (method, uri, body) in &write_routes {
        let response = send(
            &router,
            method.clone(),
            uri,
            &[("host", HOST), ("content-type", "application/json")],
            Body::from(body.to_string()),
        )
        .await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "未认证 {method} {uri} 应 401：{error}"
        );
        assert_eq!(error_code(&error), "unauthenticated", "{uri}：{error}");
    }

    // 2) 登录后：GET 读路由带 Cookie 可用；写路由缺 CSRF → 403 csrf_failed。
    let session = login_password_ok(&router, TEST_PASSWORD, peer).await;
    for uri in read_uris {
        let (status, body) = get_json(&router, &session, uri).await;
        if uri == "/api/v1/queue" {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(body.get("snapshot").is_some(), "{body}");
        } else {
            // 未知任务：已通过认证/CSRF 前检查，返回 404 task_not_found。
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}：{body}");
            assert_eq!(error_code(&body), "task_not_found", "{uri}：{body}");
        }
    }
    for (method, uri, body) in &write_routes {
        let response = send_authed(
            &router,
            &session,
            method.clone(),
            uri,
            HOST,
            Some(ORIGIN),
            None,
            Body::from(body.to_string()),
        )
        .await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "缺 CSRF {method} {uri} 应 403：{error}"
        );
        assert_eq!(error_code(&error), "csrf_failed", "{uri}：{error}");
    }

    // 3) 有效 CSRF 但 Origin 不匹配 → 403 origin_not_allowed。
    for (method, uri, body) in &write_routes {
        let response = send_authed(
            &router,
            &session,
            method.clone(),
            uri,
            HOST,
            Some("http://evil.test"),
            Some(&session.csrf),
            Body::from(body.to_string()),
        )
        .await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "错误 Origin {method} {uri} 应 403：{error}"
        );
        assert_eq!(error_code(&error), "origin_not_allowed", "{uri}：{error}");
    }

    // 4) 有效 Cookie+CSRF+Origin：写路由放行并返回业务结果（未知任务 id 不校验存在性）。
    let (status, body) = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/queue/actions",
        &json!({"action": "remove", "ids": ["unknown-id"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "合法写请求应放行：{body}");
    assert_eq!(body["accepted"].as_u64(), Some(1), "{body}");

    let response = authed_raw(
        &router,
        &session,
        Method::PUT,
        "/api/v1/queue/order",
        json!({"ids": []}).to_string().into_bytes(),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "空队列完整顺序应 204"
    );
    assert!(read_bytes(response).await.is_empty());

    let (status, body) = authed_json(
        &router,
        &session,
        Method::PATCH,
        "/api/v1/tasks/some-task",
        &json!({"task_auto_start": true}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "合法 PATCH 未知任务应 404：{body}"
    );
    assert_eq!(error_code(&body), "task_not_found", "{body}");
}
