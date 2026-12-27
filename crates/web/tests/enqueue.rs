//! `POST /api/v1/queue/files` 入队集成测试。
//!
//! 覆盖：
//! - 预设名（内置 → 用户 → 社区解析）/ 未保存 `preset_json`（经 `PresetIo::from_str_3fui`
//!   规范化，不写盘）严格二选一；`preset` 不存在 404 `preset_not_found`；非法 JSON 422
//!   `invalid_preset`；
//! - 输入逐项经 `MediaRoots::resolve_input`（根外/符号链接逃逸 400 `path_outside_root`；
//!   缺失/非法 400 `invalid_path`）；`output_dir` 必须为根内已存在目录；
//! - 输出根预校验：对每个输入以 core `compute_output_path` 计算最终输出并经
//!   `OutputRoots::validate_output`；任一越界 → 400 `output_out_of_root`（消息以
//!   `OUTPUT_OUT_OF_ROOT_MESSAGE：<路径>` 开头）且**零任务入队**、零 Batch 事件；
//! - 批级 `output_dir` 只覆盖本批共享预设快照的 `output_location`（canonical 目录）并设
//!   `runtime_use_output_location=true`，不写预设/不创建目录、不改已保存预设；
//! - 命名预设（内置/用户/社区）读取后按 Web 运行时语义启用其保存的输出位置
//!   （`runtime_use_output_location = !output_location.trim().is_empty()`）；根外已存在目录 →
//!   400；`preset_json` 保留 `output_location` 原值且不启用运行时标志（机器名不匹配/目录
//!   缺失时回退输入目录，可入队）；
//! - `allow_auto_start` 透传；`request_id` 由 `QueueService` 生成；批次结果经
//!   `ServiceEvent::Batch`（`batch` SSE 数据源）发布且与响应 `request_id` 一致；
//! - 全部校验通过后才提交一次批次（全有或全无）；共享同一 `Arc<PresetV6>`。

mod support;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::command::output::compute_output_path;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::io::PresetIo;
use ffmpegfreeui_rs_core::preset::{AutoNamingOption, PresetV6};
use ffmpegfreeui_rs_core::queue::{OUTPUT_OUT_OF_ROOT_MESSAGE, TaskState, TaskSummary};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_service::events::{BatchOrigin, BatchOutcomeKind, ServiceEvent};
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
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

fn write_settings(fixtures: &Fixtures, settings: &Settings) {
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    let text = settings.to_json_pretty().expect("序列化设置失败");
    fs::write(&paths.settings_file, text).expect("写设置文件失败");
}

/// 写可执行测试文件（Unix 设 0755；Windows 仅写文件；测试不依赖 Windows 上执行脚本）。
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

/// 受控设置：把 PrimaryEncode 功能指向临时假 ffmpeg/ffprobe（快速退出，避免真实 ffmpeg）。
fn write_fake_tools(fixtures: &Fixtures) {
    let tool_dir = fixtures.root().join("fake-tools");
    write_executable(&tool_dir.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
    write_executable(&tool_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&dir_text));
    settings.ffmpeg_versions.add_custom_dir(&dir_text);
    write_settings(fixtures, &settings);
}

fn enqueue_preset(container: &str) -> PresetV6 {
    PresetV6 {
        preset_note: "入队测试".to_owned(),
        output_container: container.to_owned(),
        auto_naming_option: AutoNamingOption::Disabled,
        ..PresetV6::default()
    }
}

fn preset_json_string(preset: &PresetV6) -> String {
    PresetIo::to_json_pretty(preset)
}

fn preset_value(preset: &PresetV6) -> Value {
    serde_json::to_value(preset).expect("序列化测试预设失败")
}

fn media_file(fixtures: &Fixtures, relative: &str) -> PathBuf {
    let path = fixtures.media.join(relative);
    fs::create_dir_all(path.parent().expect("输入父目录")).expect("创建媒体输入目录失败");
    fs::write(&path, b"fake media").expect("写测试媒体文件失败");
    path
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|error| panic!("规范化路径失败 {path:?}：{error}"))
}

fn user_preset_path(fixtures: &Fixtures, name: &str) -> PathBuf {
    fixtures
        .data
        .join("Preset_v6")
        .join("User")
        .join(format!("{name}.json"))
}

fn community_preset_path(fixtures: &Fixtures, name: &str) -> PathBuf {
    fixtures
        .data
        .join("Preset_v6")
        .join("Community")
        .join(format!("{name}.json"))
}

fn collect_tree(root: &Path, current: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    for entry in entries {
        let entry = entry.expect("读取预设树目录项失败");
        let path = entry.path();
        if path.is_dir() {
            collect_tree(root, &path, out);
        } else if path.is_file() {
            let relative = path
                .strip_prefix(root)
                .expect("相对路径")
                .to_string_lossy()
                .into_owned();
            out.insert(relative, fs::read(&path).expect("读取预设文件失败"));
        }
    }
}

fn preset_tree(fixtures: &Fixtures) -> BTreeMap<String, Vec<u8>> {
    let root = fixtures.data.join("Preset_v6");
    let mut out = BTreeMap::new();
    collect_tree(&root, &root, &mut out);
    out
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

fn error_message(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or("")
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
) -> Response {
    authed_raw(router, session, method, uri, body.to_string().into_bytes()).await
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

async fn enqueue(router: &Router, session: &SessionCookie, body: &Value) -> Response {
    authed_json(router, session, Method::POST, "/api/v1/queue/files", body).await
}

async fn create_user(
    router: &Router,
    session: &SessionCookie,
    name: &str,
    preset: &PresetV6,
    extra_save_output_location: Option<bool>,
) -> String {
    let mut body = json!({ "name": name, "preset": preset_value(preset) });
    if let Some(extra) = extra_save_output_location {
        body["extra_save_output_location"] = json!(extra);
    }
    let response = authed_json(router, session, Method::POST, "/api/v1/presets/user", &body).await;
    let (status, value) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "创建用户预设应成功：{value}");
    value["name"]
        .as_str()
        .unwrap_or_else(|| panic!("创建预设响应缺少 name：{value}"))
        .to_owned()
}

fn tasks(app: &StateApp) -> Vec<TaskSummary> {
    app.state.queue.queue().snapshot()
}

fn wait_for_tasks(app: &StateApp, count: usize) -> Vec<TaskSummary> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = tasks(app);
        if snapshot.len() == count {
            return snapshot;
        }
        if Instant::now() >= deadline {
            panic!(
                "等待任务数 {count} 超时；当前 {} 个任务（状态：{:?}）",
                snapshot.len(),
                snapshot.iter().map(|task| task.state).collect::<Vec<_>>()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 等待指定 `request_id` 的 `ServiceEvent::Batch`（不依赖直接命名 crossbeam 接收端类型）。
macro_rules! wait_for_batch {
    ($events:expr, $request_id:expr) => {{
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut found = None;
        while Instant::now() < deadline {
            for event in $events.try_iter() {
                if let ServiceEvent::Batch(outcome) = event
                    && outcome.request_id == $request_id
                {
                    found = Some(outcome);
                }
            }
            if found.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        found.unwrap_or_else(|| panic!("等待 request_id={} 的 Batch 事件超时", $request_id))
    }};
}

/// 断言一段时间内没有 Batch 事件（校验失败必须零任务/零批次事件）。
macro_rules! assert_no_batch {
    ($events:expr) => {{
        std::thread::sleep(Duration::from_millis(150));
        let batches: Vec<_> = $events
            .try_iter()
            .filter_map(|event| match event {
                ServiceEvent::Batch(outcome) => Some(outcome),
                _ => None,
            })
            .collect();
        assert!(
            batches.is_empty(),
            "校验失败不得发布 Batch 事件：{batches:?}"
        );
    }};
}

async fn expect_202(router: &Router, session: &SessionCookie, body: &Value) -> u64 {
    let response = enqueue(router, session, body).await;
    assert_eq!(
        header(&response, "cache-control"),
        Some("no-store"),
        "202 响应应带 Cache-Control: no-store"
    );
    assert!(
        header(&response, "content-type")
            .unwrap_or("")
            .starts_with("application/json"),
        "202 响应应为 application/json"
    );
    let (status, value) = take_json(response).await;
    assert_eq!(status, StatusCode::ACCEPTED, "入队应 202：{value}");
    value["request_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("202 响应缺少 request_id：{value}"))
}

fn expect_error(status: StatusCode, body: &Value, expected_status: StatusCode, code: &str) {
    assert_eq!(status, expected_status, "错误状态不符：{body}");
    assert_eq!(error_code(body), code, "错误码不符：{body}");
}

#[tokio::test]
async fn enqueue_with_preset_name_adds_batch_and_returns_request_id() {
    let fixtures = Fixtures::new("enqueue-name", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let input = media_file(&fixtures, "in/clip.mp4");
    let canonical_input = canonical(&input);
    let mut preset = enqueue_preset("mkv");
    preset.preset_note = "命名预设".to_owned();
    assert_eq!(
        create_user(&router, &session, "named-preset", &preset, None).await,
        "named-preset"
    );

    let events = app.state.events.subscribe();
    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset": "named-preset",
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    assert!(
        request_id >= 1,
        "request_id 应由 service 生成（从 1 起）：{request_id}"
    );

    let batch = wait_for_batch!(events, request_id);
    assert_eq!(batch.added, 1, "批次应加入 1 个任务：{batch:?}");
    assert!(batch.failures.is_empty(), "不应有失败项：{batch:?}");
    assert_eq!(batch.origin, BatchOrigin::Queue);
    assert!(matches!(batch.kind, BatchOutcomeKind::Added { count: 1 }));

    let snapshot = wait_for_tasks(&app, 1);
    let task = &snapshot[0];
    assert_eq!(task.input, canonical_input);
    assert_eq!(task.name, "clip.mp4");
    assert_eq!(
        task.state,
        TaskState::Pending,
        "allow_auto_start=false 不得自动开始"
    );
    assert!(
        !task.allow_auto_start,
        "allow_auto_start=false 应透传到任务"
    );
    let task_preset = task.preset.as_ref().expect("任务应共享预设快照");
    assert_eq!(task_preset.preset_note, "命名预设");
    assert_eq!(task_preset.output_container, "mkv");
    assert_eq!(task_preset.output_location, "");
    assert!(!task_preset.runtime_use_output_location);
}

#[tokio::test]
async fn enqueue_with_unsaved_preset_json_does_not_write_preset() {
    let fixtures = Fixtures::new("enqueue-unsaved", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = media_file(&fixtures, "in/clip.mp4");

    let before = preset_tree(&fixtures);
    assert!(
        !before.keys().any(|key| key.starts_with("User")),
        "初始不应有用户预设"
    );

    let mut preset = enqueue_preset("mkv");
    preset.preset_note = "未保存预设".to_owned();
    let events = app.state.events.subscribe();
    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset_json": preset_json_string(&preset),
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let _batch = wait_for_batch!(events, request_id);
    let snapshot = wait_for_tasks(&app, 1);
    let task_preset = snapshot[0].preset.as_ref().expect("任务应共享预设快照");
    assert_eq!(task_preset.preset_note, "未保存预设");
    assert_eq!(task_preset.output_container, "mkv");
    assert!(task_preset.output_location.is_empty());
    assert!(
        !task_preset.runtime_use_output_location,
        "preset_json 的 runtime_use_output_location 保持 false"
    );
    assert_eq!(
        preset_tree(&fixtures),
        before,
        "未保存 preset_json 入队不得写入任何预设/排序文件"
    );
}

#[tokio::test]
async fn enqueue_requires_exactly_one_of_preset_or_preset_json() {
    let fixtures = Fixtures::new("enqueue-exactly-one", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = media_file(&fixtures, "in/clip.mp4");
    let preset_json = preset_json_string(&enqueue_preset("mkv"));
    let events = app.state.events.subscribe();

    let cases = [
        json!({ "inputs": [input.to_string_lossy()] }),
        json!({ "preset": null, "preset_json": null, "inputs": [input.to_string_lossy()] }),
        json!({
            "preset": "named-preset",
            "preset_json": preset_json,
            "inputs": [input.to_string_lossy()],
        }),
    ];
    for body in cases {
        let response = enqueue(&router, &session, &body).await;
        let (status, error) = take_json(response).await;
        expect_error(
            status,
            &error,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        );
        assert!(
            tasks(&app).is_empty(),
            "二选一校验失败不得入队任务：{}",
            body
        );
    }
    assert_no_batch!(events);
}

#[tokio::test]
async fn enqueue_rejects_input_outside_media_root_and_adds_none() {
    let fixtures = Fixtures::new("enqueue-input-outside", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let outside_dir = fixtures.root().join("outside");
    fs::create_dir_all(&outside_dir).expect("创建根外目录");
    let outside_file = outside_dir.join("evil.mp4");
    fs::write(&outside_file, b"outside").expect("写根外文件");
    let outside_text = outside_file.to_string_lossy().into_owned();
    let missing_inside = fixtures.media.join("missing.mp4");
    let preset_json = preset_json_string(&enqueue_preset("mkv"));
    let events = app.state.events.subscribe();

    // 根外已存在输入 → 400 path_outside_root（消息含路径）。
    let response = enqueue(
        &router,
        &session,
        &json!({ "preset_json": preset_json, "inputs": [outside_text], "allow_auto_start": false }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(status, &error, StatusCode::BAD_REQUEST, "path_outside_root");
    assert!(
        error_message(&error).contains(&outside_text),
        "越界输入消息应含路径：{error}"
    );

    // 根内缺失 → 400 invalid_path；`..`/空串 → 400 invalid_path。
    for raw in [
        missing_inside.to_string_lossy().into_owned(),
        fixtures
            .media
            .join("..")
            .join("escape.mp4")
            .to_string_lossy()
            .into_owned(),
        "../escape.mp4".to_owned(),
        String::new(),
    ] {
        let response = enqueue(
            &router,
            &session,
            &json!({ "preset_json": preset_json, "inputs": [raw], "allow_auto_start": false }),
        )
        .await;
        let (status, error) = take_json(response).await;
        expect_error(status, &error, StatusCode::BAD_REQUEST, "invalid_path");
    }

    assert!(tasks(&app).is_empty(), "输入校验失败必须零任务入队");
    assert_no_batch!(events);
}

#[cfg(unix)]
#[tokio::test]
async fn enqueue_rejects_symlink_escape_input() {
    let fixtures = Fixtures::new("enqueue-symlink-input", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let outside_file = fixtures.root().join("outside-symlink-target.mp4");
    fs::write(&outside_file, b"outside").expect("写根外目标文件");
    let link = fixtures.media.join("escape.mp4");
    std::os::unix::fs::symlink(&outside_file, &link).expect("创建符号链接失败");
    let preset_json = preset_json_string(&enqueue_preset("mkv"));
    let events = app.state.events.subscribe();

    let response = enqueue(
        &router,
        &session,
        &json!({
            "preset_json": preset_json,
            "inputs": [link.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(status, &error, StatusCode::BAD_REQUEST, "path_outside_root");
    assert!(
        error_message(&error).contains(&link.to_string_lossy().into_owned()),
        "符号链接逃逸消息应含输入路径：{error}"
    );
    assert!(tasks(&app).is_empty(), "符号链接逃逸输入必须零任务入队");
    assert_no_batch!(events);
}

#[tokio::test]
async fn enqueue_output_dir_override_changes_only_batch_task_output_and_not_saved_preset() {
    let fixtures = Fixtures::new("enqueue-override", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let input = media_file(&fixtures, "in/clip.mp4");
    let canonical_input = canonical(&input);
    let out_a = fixtures.media.join("out_a");
    let out_b = fixtures.media.join("out_b");
    fs::create_dir_all(&out_a).expect("创建 out_a");
    fs::create_dir_all(&out_b).expect("创建 out_b");
    let out_a_text = canonical(&out_a).to_string_lossy().into_owned();
    let out_b_text = canonical(&out_b).to_string_lossy().into_owned();

    let mut preset = enqueue_preset("mkv");
    preset.preset_note = "覆盖源".to_owned();
    preset.output_location = out_a_text.clone();
    preset.machine_name = "OTHER-MACHINE".to_owned();
    assert_eq!(
        create_user(&router, &session, "override-source", &preset, Some(true)).await,
        "override-source"
    );
    let saved_path = user_preset_path(&fixtures, "override-source");
    let saved_before = fs::read(&saved_path).expect("读取保存的预设");
    let tree_before = preset_tree(&fixtures);
    let events = app.state.events.subscribe();

    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset": "override-source",
            "inputs": [input.to_string_lossy()],
            "output_dir": out_b_text,
            "allow_auto_start": false,
        }),
    )
    .await;
    let _batch = wait_for_batch!(events, request_id);
    let snapshot = wait_for_tasks(&app, 1);
    let task = &snapshot[0];
    let task_preset = task.preset.as_ref().expect("任务应共享预设快照");

    // 批级覆盖：canonical 输出目录 + runtime 标志；不设 extra_save_output_location。
    assert_eq!(
        task_preset.output_location, out_b_text,
        "任务预设输出位置应为覆盖目录"
    );
    assert!(
        task_preset.runtime_use_output_location,
        "批级覆盖应启用运行时输出位置"
    );
    assert!(
        !task_preset.extra_save_output_location,
        "批级覆盖不得设置 extra_save_output_location"
    );
    assert_eq!(task_preset.machine_name, "OTHER-MACHINE");
    assert_eq!(task_preset.preset_note, "覆盖源");

    // 最终输出（自动命名与引擎一致）落在覆盖目录内。
    let expected_output = compute_output_path(
        task_preset,
        &canonical_input,
        &HashSet::new(),
        SystemTime::now(),
    );
    assert_eq!(
        expected_output,
        canonical(&out_b).join("clip.mkv"),
        "覆盖后最终输出应为 <output_dir>/clip.mkv"
    );
    assert!(!expected_output.exists(), "入队预校验不得创建输出文件");

    // 已保存预设与磁盘文件不变；原输出位置仍为 out_a。
    assert_eq!(
        fs::read(&saved_path).expect("读取保存的预设"),
        saved_before,
        "批级覆盖不得改写已保存预设备注/文件"
    );
    assert_eq!(
        preset_tree(&fixtures),
        tree_before,
        "入队不得写入任何预设文件"
    );
    let response = authed_get(&router, &session, "/api/v1/presets/user/override-source").await;
    let (status, detail) = take_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail["preset"]["输出位置"], out_a_text,
        "已保存预设应保留原输出位置"
    );
    assert_eq!(snapshot.len(), 1, "仅本批一个任务");
}

#[tokio::test]
async fn enqueue_override_must_exist_inside_root() {
    let fixtures = Fixtures::new("enqueue-override-invalid", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let input = media_file(&fixtures, "in/clip.mp4");
    let preset_json = preset_json_string(&enqueue_preset("mkv"));
    let outside_dir = fixtures.root().join("outside-out");
    fs::create_dir_all(&outside_dir).expect("创建根外目录");
    let outside_text = outside_dir.to_string_lossy().into_owned();
    let missing_dir = fixtures.media.join("no-such-dir");
    let missing_text = missing_dir.to_string_lossy().into_owned();
    let file_not_dir = media_file(&fixtures, "not-a-dir.txt");
    let file_text = file_not_dir.to_string_lossy().into_owned();
    let events = app.state.events.subscribe();

    // 根外已存在目录 → 400 path_outside_root。
    let response = enqueue(
        &router,
        &session,
        &json!({
            "preset_json": preset_json,
            "inputs": [input.to_string_lossy()],
            "output_dir": outside_text,
            "allow_auto_start": false,
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(status, &error, StatusCode::BAD_REQUEST, "path_outside_root");
    assert!(
        error_message(&error).contains(&outside_text),
        "覆盖目录越界消息应含路径：{error}"
    );

    // 根内不存在目录 → 400 invalid_path，且不创建目录。
    let response = enqueue(
        &router,
        &session,
        &json!({
            "preset_json": preset_json,
            "inputs": [input.to_string_lossy()],
            "output_dir": missing_text,
            "allow_auto_start": false,
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(status, &error, StatusCode::BAD_REQUEST, "invalid_path");
    assert!(!missing_dir.exists(), "不得创建 output_dir 目录");

    // 根内普通文件 → 400 invalid_path。
    let response = enqueue(
        &router,
        &session,
        &json!({
            "preset_json": preset_json,
            "inputs": [input.to_string_lossy()],
            "output_dir": file_text,
            "allow_auto_start": false,
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(status, &error, StatusCode::BAD_REQUEST, "invalid_path");

    // 根内符号链接指向根外目录 → 400 path_outside_root（canonicalize 后越界）。
    #[cfg(unix)]
    {
        let link = fixtures.media.join("out-link");
        std::os::unix::fs::symlink(&outside_dir, &link).expect("创建输出目录符号链接");
        let response = enqueue(
            &router,
            &session,
            &json!({
                "preset_json": preset_json,
                "inputs": [input.to_string_lossy()],
                "output_dir": link.to_string_lossy(),
                "allow_auto_start": false,
            }),
        )
        .await;
        let (status, error) = take_json(response).await;
        expect_error(status, &error, StatusCode::BAD_REQUEST, "path_outside_root");
    }

    assert!(tasks(&app).is_empty(), "非法 output_dir 必须零任务入队");
    assert_no_batch!(events);
}

#[tokio::test]
async fn enqueue_rejects_preset_output_location_outside_roots_with_400_and_zero_tasks() {
    let fixtures = Fixtures::new("enqueue-output-root", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let input = media_file(&fixtures, "in/clip.mp4");
    let outside_out = fixtures.root().join("outside-out");
    fs::create_dir_all(&outside_out).expect("创建根外输出目录");
    let outside_text = canonical(&outside_out).to_string_lossy().into_owned();
    let existing_output = outside_out.join("clip.mkv");
    fs::write(&existing_output, b"KEEP").expect("写根外既有文件");

    let mut preset = enqueue_preset("mkv");
    preset.preset_note = "根外输出".to_owned();
    preset.output_location = outside_text.clone();
    // 机器名故意不匹配：只有“选中预设即启用运行时输出位置”才会使用该根外位置。
    preset.machine_name = "OTHER-MACHINE".to_owned();
    assert_eq!(
        create_user(&router, &session, "reject-outside", &preset, Some(true)).await,
        "reject-outside"
    );
    let saved_path = user_preset_path(&fixtures, "reject-outside");
    let saved_before = fs::read(&saved_path).expect("读取保存的预设");
    let events = app.state.events.subscribe();

    let response = enqueue(
        &router,
        &session,
        &json!({
            "preset": "reject-outside",
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(
        status,
        &error,
        StatusCode::BAD_REQUEST,
        "output_out_of_root",
    );
    let message = error_message(&error);
    assert!(
        message.starts_with(OUTPUT_OUT_OF_ROOT_MESSAGE),
        "越界输出消息必须以统一前缀开头：{error}"
    );
    assert!(
        message.contains(&outside_text)
            && message.contains(&existing_output.to_string_lossy().into_owned()),
        "越界输出消息应含最终输出路径：{error}"
    );

    assert!(tasks(&app).is_empty(), "根外输出预校验失败必须零任务入队");
    assert_no_batch!(events);
    assert_eq!(
        fs::read(&existing_output).expect("读取根外既有文件"),
        b"KEEP",
        "拒绝不得改写/删除既有文件"
    );
    assert_eq!(
        fs::read(&saved_path).expect("读取保存的预设"),
        saved_before,
        "拒绝不得改写已保存预设"
    );
}

#[tokio::test]
async fn enqueue_allows_outside_saved_location_when_not_runtime_usable() {
    let fixtures = Fixtures::new("enqueue-outside-unused", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let input = media_file(&fixtures, "in/clip.mp4");
    let canonical_input = canonical(&input);
    let outside_out = fixtures.root().join("outside-out");
    fs::create_dir_all(&outside_out).expect("创建根外输出目录");
    let outside_text = canonical(&outside_out).to_string_lossy().into_owned();

    let mut preset = enqueue_preset("mkv");
    preset.preset_note = "未启用输出位置".to_owned();
    preset.output_location = outside_text.clone();
    preset.machine_name = "definitely-not-this-machine".to_owned();
    let before_tree = preset_tree(&fixtures);
    let events = app.state.events.subscribe();

    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset_json": preset_json_string(&preset),
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let _batch = wait_for_batch!(events, request_id);
    let snapshot = wait_for_tasks(&app, 1);
    let task_preset = snapshot[0].preset.as_ref().expect("任务应共享预设快照");
    assert_eq!(
        task_preset.output_location, outside_text,
        "output_location 应原样保留"
    );
    assert_eq!(task_preset.machine_name, "definitely-not-this-machine");
    assert!(
        !task_preset.runtime_use_output_location,
        "preset_json 不得被注入 runtime_use_output_location"
    );
    let expected = compute_output_path(
        task_preset,
        &canonical_input,
        &HashSet::new(),
        SystemTime::now(),
    );
    assert_eq!(
        expected,
        canonical_input.with_extension("mkv"),
        "未启用/不可用的输出位置应回退输入目录：{expected:?}"
    );
    assert!(
        expected.starts_with(canonical(&fixtures.media)),
        "回退输出必须位于媒体根内：{expected:?}"
    );
    assert!(!outside_out.join("clip.mkv").exists(), "不得写入根外目录");
    assert_eq!(
        preset_tree(&fixtures),
        before_tree,
        "preset_json 入队不得写预设"
    );
}

#[tokio::test]
async fn enqueue_preset_with_outside_location_is_preserved_not_rewritten() {
    let fixtures = Fixtures::new("enqueue-outside-preserved", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let input = media_file(&fixtures, "in/clip.mp4");
    let canonical_input = canonical(&input);
    let outside_missing = fixtures.root().join("outside-missing");
    assert!(!outside_missing.exists());
    let outside_text = outside_missing.to_string_lossy().into_owned();

    let mut preset = enqueue_preset("mkv");
    preset.preset_note = "保留根外位置".to_owned();
    preset.output_location = outside_text.clone();
    preset.machine_name = "OTHER-MACHINE".to_owned();
    assert_eq!(
        create_user(&router, &session, "preserve-outside", &preset, Some(true)).await,
        "preserve-outside"
    );
    let saved_path = user_preset_path(&fixtures, "preserve-outside");
    let saved_before = fs::read(&saved_path).expect("读取保存的预设");
    let tree_before = preset_tree(&fixtures);
    let events = app.state.events.subscribe();

    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset": "preserve-outside",
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let _batch = wait_for_batch!(events, request_id);
    let snapshot = wait_for_tasks(&app, 1);
    let task_preset = snapshot[0].preset.as_ref().expect("任务应共享预设快照");
    assert_eq!(
        task_preset.output_location, outside_text,
        "根外 output_location 应保留（不得改写/清空）"
    );
    assert_eq!(task_preset.machine_name, "OTHER-MACHINE");
    assert!(
        task_preset.runtime_use_output_location,
        "命名预设按运行时语义启用保存的输出位置"
    );
    assert!(!task_preset.extra_save_output_location);
    let expected = compute_output_path(
        task_preset,
        &canonical_input,
        &HashSet::new(),
        SystemTime::now(),
    );
    assert_eq!(
        expected,
        canonical_input.with_extension("mkv"),
        "输出位置目录不存在时应回退输入目录（不创建根外目录）"
    );
    assert!(!outside_missing.exists(), "不得创建根外输出目录");
    assert_eq!(
        fs::read(&saved_path).expect("读取保存的预设"),
        saved_before,
        "入队不得改写已保存预设"
    );
    assert_eq!(preset_tree(&fixtures), tree_before, "入队不得写入预设文件");
    let response = authed_get(&router, &session, "/api/v1/presets/user/preserve-outside").await;
    let (status, detail) = take_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["preset"]["输出位置"], outside_text);
}

#[tokio::test]
async fn enqueue_invalid_preset_json_422() {
    let fixtures = Fixtures::new("enqueue-invalid-json", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = media_file(&fixtures, "in/clip.mp4");
    let tree_before = preset_tree(&fixtures);
    let events = app.state.events.subscribe();

    for preset_json in [
        "{not json".to_owned(),
        "[]".to_owned(),
        String::new(),
        "{\"输出容器\":{\"bad\":1}}".to_owned(),
    ] {
        let response = enqueue(
            &router,
            &session,
            &json!({
                "preset_json": preset_json,
                "inputs": [input.to_string_lossy()],
                "allow_auto_start": false,
            }),
        )
        .await;
        let (status, error) = take_json(response).await;
        expect_error(
            status,
            &error,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_preset",
        );
    }

    // 字段类型错误（请求形状）→ 422 invalid_request。
    let response = enqueue(
        &router,
        &session,
        &json!({
            "preset_json": 123,
            "inputs": [input.to_string_lossy()],
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(
        status,
        &error,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    );

    assert!(tasks(&app).is_empty(), "非法 preset_json 必须零任务入队");
    assert_no_batch!(events);
    assert_eq!(preset_tree(&fixtures), tree_before, "失败入队不得写预设");
}

#[tokio::test]
async fn enqueue_batch_validation_is_all_or_nothing() {
    let fixtures = Fixtures::new("enqueue-all-or-nothing", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let first = media_file(&fixtures, "in/first.mp4");
    let second = media_file(&fixtures, "in/second.mp4");
    let outside_file = fixtures.root().join("outside.mp4");
    fs::write(&outside_file, b"outside").expect("写根外文件");
    let missing_inside = fixtures.media.join("missing.mp4");
    let outside_dir = fixtures.root().join("outside-out");
    fs::create_dir_all(&outside_dir).expect("创建根外目录");
    let preset_json = preset_json_string(&enqueue_preset("mkv"));
    let events = app.state.events.subscribe();

    let failed_bodies = [
        json!({
            "preset_json": preset_json,
            "inputs": [first.to_string_lossy(), outside_file.to_string_lossy()],
            "allow_auto_start": false,
        }),
        json!({
            "preset_json": preset_json,
            "inputs": [first.to_string_lossy(), missing_inside.to_string_lossy()],
            "allow_auto_start": false,
        }),
        json!({
            "preset_json": preset_json,
            "inputs": [first.to_string_lossy(), second.to_string_lossy()],
            "output_dir": outside_dir.to_string_lossy(),
            "allow_auto_start": false,
        }),
    ];
    for body in failed_bodies {
        let response = enqueue(&router, &session, &body).await;
        let (status, error) = take_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "批校验应整体失败：{error}");
        assert!(
            matches!(error_code(&error), "path_outside_root" | "invalid_path"),
            "错误码：{error}"
        );
        assert!(tasks(&app).is_empty(), "校验失败批次不得残留任何任务");
    }
    assert_no_batch!(events);

    // 全部通过后整批一次入队。
    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset_json": preset_json,
            "inputs": [first.to_string_lossy(), second.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let batch = wait_for_batch!(events, request_id);
    assert_eq!(batch.added, 2);
    let snapshot = wait_for_tasks(&app, 2);
    let inputs: HashSet<PathBuf> = snapshot.iter().map(|task| task.input.clone()).collect();
    let expected: HashSet<PathBuf> = [canonical(&first), canonical(&second)]
        .into_iter()
        .collect();
    assert_eq!(inputs, expected, "整批两个输入都应入队");
}

#[tokio::test]
async fn enqueue_results_published_on_batch_event() {
    let fixtures = Fixtures::new("enqueue-batch-event", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let dir = fixtures.media.join("batchdir");
    fs::create_dir_all(&dir).expect("创建目录输入");
    let one = dir.join("one.mp4");
    let two = dir.join("two.mp4");
    fs::write(&one, b"one").expect("写 one.mp4");
    fs::write(&two, b"two").expect("写 two.mp4");
    let mut preset = enqueue_preset("mkv");
    preset.preset_note = "批处理事件".to_owned();
    let events = app.state.events.subscribe();

    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset_json": preset_json_string(&preset),
            "inputs": [dir.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let batch = wait_for_batch!(events, request_id);
    assert_eq!(
        batch.request_id, request_id,
        "Batch 事件 request_id 应与响应一致"
    );
    assert_eq!(batch.added, 2, "目录输入应展开为 2 个任务：{batch:?}");
    assert!(batch.failures.is_empty(), "不应有失败项：{batch:?}");
    assert_eq!(batch.origin, BatchOrigin::Queue);
    assert!(matches!(batch.kind, BatchOutcomeKind::Added { count: 2 }));

    let snapshot = wait_for_tasks(&app, 2);
    let inputs: HashSet<PathBuf> = snapshot.iter().map(|task| task.input.clone()).collect();
    let expected: HashSet<PathBuf> = [canonical(&one), canonical(&two)].into_iter().collect();
    assert_eq!(inputs, expected, "目录展开后的任务输入");
    for task in &snapshot {
        assert_eq!(task.state, TaskState::Pending);
        assert!(!task.allow_auto_start);
        assert_eq!(
            task.preset.as_ref().expect("预设").preset_note,
            "批处理事件"
        );
    }
    let p0 = snapshot[0].preset.as_ref().expect("预设 0");
    let p1 = snapshot[1].preset.as_ref().expect("预设 1");
    assert!(
        Arc::ptr_eq(p0, p1),
        "同批任务必须共享同一个 Arc<PresetV6> 快照"
    );
}

#[tokio::test]
async fn enqueue_allow_auto_start_flag_is_passed() {
    let fixtures = Fixtures::new("enqueue-auto-start", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let first = media_file(&fixtures, "in/first.mp4");
    let second = media_file(&fixtures, "in/second.mp4");
    let preset_json = preset_json_string(&enqueue_preset("mkv"));
    let events = app.state.events.subscribe();

    let first_request = expect_202(
        &router,
        &session,
        &json!({
            "preset_json": preset_json,
            "inputs": [first.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let _ = wait_for_batch!(events, first_request);
    let snapshot = wait_for_tasks(&app, 1);
    assert!(!snapshot[0].allow_auto_start, "显式 false 应透传");
    assert_eq!(snapshot[0].state, TaskState::Pending);

    // 省略 allow_auto_start 默认 true（全局自动开始默认开启）；受控假 ffmpeg 不会阻塞。
    let second_request = expect_202(
        &router,
        &session,
        &json!({
            "preset_json": preset_json,
            "inputs": [second.to_string_lossy()],
        }),
    )
    .await;
    assert!(
        second_request > first_request,
        "request_id 应单调递增：{first_request} → {second_request}"
    );
    let _ = wait_for_batch!(events, second_request);
    let snapshot = wait_for_tasks(&app, 2);
    let canonical_second = canonical(&second);
    let second_task = snapshot
        .iter()
        .find(|task| task.input == canonical_second)
        .unwrap_or_else(|| panic!("未找到第二个任务：{snapshot:?}"));
    assert!(
        second_task.allow_auto_start,
        "缺省 allow_auto_start 应为 true 并透传到任务"
    );
}

#[tokio::test]
async fn enqueue_preset_resolution_order_is_builtin_user_community() {
    let fixtures = Fixtures::new("enqueue-resolution", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let input = media_file(&fixtures, "in/clip.mp4");

    // 内置 RTX50 AV1：用户/社区同名时仍优先内置（内置默认无输出后缀 → 批次失败、零任务）。
    let mut user_same_as_builtin = enqueue_preset("mkv");
    user_same_as_builtin.preset_note = "用户同名".to_owned();
    create_user(&router, &session, "RTX50 AV1", &user_same_as_builtin, None).await;
    let community_path = community_preset_path(&fixtures, "RTX50 AV1");
    fs::create_dir_all(community_path.parent().expect("社区目录")).expect("创建社区目录");
    let mut community_same_as_builtin = enqueue_preset("avi");
    community_same_as_builtin.preset_note = "社区同名".to_owned();
    fs::write(
        &community_path,
        PresetIo::to_json_pretty(&community_same_as_builtin),
    )
    .expect("写社区同名预设");

    let events = app.state.events.subscribe();
    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset": "RTX50 AV1",
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let batch = wait_for_batch!(events, request_id);
    assert_eq!(
        batch.added, 0,
        "内置预设（默认无输出后缀）应优先于同名用户/社区预设"
    );
    assert!(
        !batch.failures.is_empty() && batch.failures[0].message.contains("输出后缀"),
        "内置预设应触发缺输出后缀的批次失败：{batch:?}"
    );
    assert!(tasks(&app).is_empty());

    // 无内置同名时：用户优先于社区。
    let mut user_preset = enqueue_preset("mkv");
    user_preset.preset_note = "用户版".to_owned();
    create_user(&router, &session, "same-name", &user_preset, None).await;
    let community_path = community_preset_path(&fixtures, "same-name");
    fs::create_dir_all(community_path.parent().expect("社区目录")).expect("创建社区目录");
    let mut community_preset = enqueue_preset("avi");
    community_preset.preset_note = "社区版".to_owned();
    fs::write(&community_path, PresetIo::to_json_pretty(&community_preset)).expect("写社区预设");

    let events = app.state.events.subscribe();
    let request_id = expect_202(
        &router,
        &session,
        &json!({
            "preset": "same-name",
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let _batch = wait_for_batch!(events, request_id);
    let snapshot = wait_for_tasks(&app, 1);
    let task_preset = snapshot[0].preset.as_ref().expect("预设");
    assert_eq!(
        task_preset.preset_note, "用户版",
        "用户预设应优先于社区预设"
    );
    assert_eq!(task_preset.output_container, "mkv");

    // 不存在 → 404 preset_not_found，零任务。
    let response = enqueue(
        &router,
        &session,
        &json!({
            "preset": "no-such-preset",
            "inputs": [input.to_string_lossy()],
            "allow_auto_start": false,
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    expect_error(status, &error, StatusCode::NOT_FOUND, "preset_not_found");
    assert_eq!(tasks(&app).len(), 1, "未知预设不得新增任务");
}

#[tokio::test]
async fn concurrent_enqueue_requests_each_validate_and_return_distinct_request_ids() {
    let fixtures = Fixtures::new("enqueue-concurrent", true);
    write_fake_tools(&fixtures);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let valid_input = media_file(&fixtures, "in/valid.mp4");
    let outside_dir = fixtures.root().join("outside-concurrent");
    fs::create_dir_all(&outside_dir).expect("创建根外目录");
    let outside_input = outside_dir.join("evil.mp4");
    fs::write(&outside_input, b"outside").expect("写根外文件");
    let preset_json = preset_json_string(&enqueue_preset("mkv"));
    let events = app.state.events.subscribe();

    let valid_body = json!({
        "preset_json": preset_json,
        "inputs": [valid_input.to_string_lossy()],
        "allow_auto_start": false,
    });
    let invalid_body = json!({
        "preset_json": preset_json,
        "inputs": [outside_input.to_string_lossy()],
        "allow_auto_start": false,
    });
    let router_valid = router.clone();
    let router_invalid = router.clone();
    let session_valid = session.clone();
    let session_invalid = session.clone();
    let (valid_response, invalid_response) = tokio::join!(
        enqueue(&router_valid, &session_valid, &valid_body),
        enqueue(&router_invalid, &session_invalid, &invalid_body),
    );

    let (valid_status, valid_json) = take_json(valid_response).await;
    let (invalid_status, invalid_json) = take_json(invalid_response).await;
    assert_eq!(
        valid_status,
        StatusCode::ACCEPTED,
        "并发有效请求应 202：{valid_json}"
    );
    let valid_request_id = valid_json["request_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("有效请求缺少 request_id：{valid_json}"));
    assert!(valid_request_id >= 1);
    expect_error(
        invalid_status,
        &invalid_json,
        StatusCode::BAD_REQUEST,
        "path_outside_root",
    );

    let batch = wait_for_batch!(events, valid_request_id);
    assert_eq!(batch.added, 1, "只有有效请求进入队列：{batch:?}");
    assert!(batch.failures.is_empty(), "{batch:?}");
    let snapshot = wait_for_tasks(&app, 1);
    assert_eq!(snapshot[0].input, canonical(&valid_input));
    assert!(
        snapshot
            .iter()
            .all(|task| task.input != canonical(&outside_input)),
        "越界请求不得入队任务"
    );
}
