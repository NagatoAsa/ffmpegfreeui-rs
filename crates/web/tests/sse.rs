//! `EventHub` / SSE 单元与集成测试。
//!
//! 覆盖（不依赖真实 HTTP，直接驱动 `EventHub` 与真实 `QueueService`）：
//! - 新订阅者先收 `snapshot`，随后实时事件 id 单调递增；
//! - `Last-Event-ID` 有效区间仅重放缺失事件、无重复；过旧 → `resync {reason:"gap"}` + `snapshot`；
//!   大于最新 / 上一进程 → `resync {reason:"server_restart"}` + `snapshot`；
//! - 默认容量常量 10,000；注入容量 4 验证环形缓冲淘汰；
//! - 进度按任务 100ms 合并（≤10Hz）且保留末值（可注入时钟，无需真实等待）；
//! - 日志事件只发给已订阅任务日志的会话（未订阅会话收 `resync` 且重放不含日志内容）；
//! - 日志订阅引用计数（两会话、重复订阅幂等、退订最后一方才 `close_log_task`、`remove_session`
//!   清理订阅与流）；
//! - 慢订阅者通道满时丢弃并标记，发布者不阻塞，订阅者收到 `resync`；
//! - 订阅时原子取快照 + 注册：并发发布不丢不重。
//!
//! 路由/HTTP 级测试（`GET /events`、`POST/DELETE /tasks/{id}/log`、登出/过期清理）见
//! `tests/log_subscription.rs`。

mod support;

use std::fs;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::preset::{AutoNamingOption, PresetV6};
use ffmpegfreeui_rs_core::queue::log::{LogCategory, LogEntry};
use ffmpegfreeui_rs_core::queue::progress::Progress;
use ffmpegfreeui_rs_core::queue::{QueueEvent, TaskId, TaskState};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_service::api::events::{ErrorEventDto, NoticeEventDto, NoticeLevel};
use ffmpegfreeui_rs_service::api::queue::{
    LogEntryDto, QueueSnapshotDto, TaskDto, TaskFailedDto, TaskProgressDto,
};
use ffmpegfreeui_rs_service::events::{
    BatchFailure, BatchOrigin, BatchOutcome, BatchOutcomeKind, ServiceEvent, ServiceEventBus,
};
use ffmpegfreeui_rs_service::queue::{QueueService, TaskProgressView};
use ffmpegfreeui_rs_web::AppState;
use ffmpegfreeui_rs_web::sse::{
    DEFAULT_EVENT_HUB_CAPACITY, EventHub, EventPump, LogSubscribeResult,
    MAX_TRACKED_PROGRESS_TASKS, SUBSCRIBER_QUEUE_CAPACITY, SseEvent, SseFrame, SseSubscription,
};
use serde_json::{Value, json};
use support::*;

/// 持有一个测试 `AppState`（用于提供真实 `QueueService`）与数据目录锁；Drop 时停止运行时。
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

fn state_app(fixtures: &Fixtures) -> StateApp {
    let bootstrap =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]))
            .expect("启动测试 AppState 失败");
    StateApp {
        state: bootstrap.state,
        _lock: bootstrap.lock,
    }
}

/// 固定快照 provider（纯 `EventHub` 测试不依赖真实队列视图）。
fn fixed_provider() -> Arc<dyn Fn() -> QueueSnapshotDto + Send + Sync> {
    Arc::new(|| QueueSnapshotDto {
        tasks: Vec::new(),
        auto_start: true,
        concurrency: 2,
        generated_at_unix_ms: 42,
    })
}

fn new_hub(queue: Arc<QueueService>, capacity: usize) -> Arc<EventHub> {
    EventHub::new(capacity, fixed_provider(), queue)
}

fn notice(text: &str) -> SseEvent {
    SseEvent::Notice(NoticeEventDto {
        level: NoticeLevel::Info,
        text: text.to_owned(),
        key: None,
    })
}

fn log_entry(seq: u64, text: &str) -> LogEntryDto {
    LogEntryDto {
        seq,
        time: "12:00:00".to_owned(),
        category: "output".to_owned(),
        text: text.to_owned(),
    }
}

fn progress_dto(task_id: &str, percent: f64) -> TaskProgressDto {
    TaskProgressDto {
        id: Some(task_id.to_owned()),
        percent: Some(percent),
        speed: None,
        fps: None,
        bitrate: None,
        size_bytes: None,
        elapsed_ms: Some(0),
        state: Some("running".to_owned()),
    }
}

fn frame_data(frame: &SseFrame) -> Value {
    serde_json::from_str(&frame.data).expect("SSE data 应为合法 JSON")
}

async fn next_frame(sub: &mut SseSubscription) -> SseFrame {
    tokio::time::timeout(Duration::from_secs(5), sub.next_frame())
        .await
        .expect("等待 SSE 帧超时")
        .expect("SSE 流意外结束")
}

async fn try_next_frame(sub: &mut SseSubscription, wait: Duration) -> Option<SseFrame> {
    tokio::time::timeout(wait, sub.next_frame())
        .await
        .ok()
        .flatten()
}

/// 等待一段时间确认没有帧（用于断言无重复/不再重放）。
async fn expect_no_frame(sub: &mut SseSubscription, what: &str) {
    let frame = try_next_frame(sub, Duration::from_millis(120)).await;
    assert!(frame.is_none(), "{what}：不应再收到帧，实际：{frame:?}");
}

/// 入队一个任务（真实 `QueueService` + 假预设；不启动引擎），等待其进入视图后返回 id。
fn enqueue_task(fixtures: &Fixtures, app: &StateApp, name: &str) -> String {
    let input = fixtures.media.join("in").join(name);
    fs::create_dir_all(input.parent().expect("输入父目录")).expect("创建输入目录失败");
    fs::write(&input, b"fake media").expect("写测试输入失败");
    let preset = PresetV6 {
        output_container: "mkv".to_owned(),
        auto_naming_option: AutoNamingOption::Disabled,
        ..PresetV6::default()
    };
    app.state
        .queue
        .submit_preset_batch(vec![input], Arc::new(preset), false, 0);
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

/// 通过真实事件总线注入一条 `QueueEvent::TaskLog`（由 AppState 事件泵写入 `QueueService` 缓存）。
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
            time: std::time::SystemTime::now(),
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

// ---------------------------------------------------------------------------
// 订阅 / 重放 / resync / 容量
// ---------------------------------------------------------------------------

#[tokio::test]
async fn new_subscriber_receives_snapshot_then_live_events_with_increasing_ids() {
    let fixtures = Fixtures::new("sse-snapshot-live", true);
    let app = state_app(&fixtures);
    let hub = new_hub(Arc::clone(&app.state.queue), 16);

    let mut sub = hub.subscribe("s1", None);
    let snapshot = next_frame(&mut sub).await;
    assert_eq!(snapshot.event, "snapshot", "首帧必须是 snapshot");
    assert_eq!(snapshot.id, 0, "空 hub 的快照 id 为最新事件 id 0");
    let data = frame_data(&snapshot);
    assert_eq!(data["auto_start"], true);
    assert_eq!(data["concurrency"], 2);
    assert_eq!(data["generated_at_unix_ms"], 42);
    assert_eq!(
        data["tasks"].as_array().map(Vec::len),
        Some(0),
        "快照 tasks：{data}"
    );

    let id1 = hub.publish(notice("一"));
    let id2 = hub.publish(notice("二"));
    assert_eq!(id1, 1, "发布分配单调 id");
    assert_eq!(id2, 2);
    let live1 = next_frame(&mut sub).await;
    let live2 = next_frame(&mut sub).await;
    assert_eq!(live1.event, "notice");
    assert_eq!(live1.id, 1);
    assert_eq!(frame_data(&live1)["text"], "一");
    assert_eq!(live2.event, "notice");
    assert_eq!(live2.id, 2);
    assert_eq!(frame_data(&live2)["text"], "二");
    assert!(live2.id > live1.id, "实时事件 id 必须递增");
    assert_eq!(hub.latest_event_id(), 2);
    assert_eq!(hub.oldest_event_id(), Some(1));
}

#[tokio::test]
async fn last_event_id_replays_only_missing_events_without_duplicates() {
    let fixtures = Fixtures::new("sse-replay", true);
    let app = state_app(&fixtures);
    let hub = new_hub(Arc::clone(&app.state.queue), 16);
    for index in 1..=5 {
        assert_eq!(hub.publish(notice(&format!("n{index}"))), index);
    }

    // 已见 id=2：只重放 3、4、5（不重发快照、不重发 1/2）。
    let mut sub = hub.subscribe("s", Some(2));
    let mut replayed = Vec::new();
    for _ in 0..3 {
        let frame = next_frame(&mut sub).await;
        assert_eq!(frame.event, "notice", "重放不应包含 snapshot：{frame:?}");
        replayed.push((frame.id, frame_data(&frame)["text"].clone()));
    }
    assert_eq!(
        replayed,
        vec![
            (3, Value::String("n3".to_owned())),
            (4, Value::String("n4".to_owned())),
            (5, Value::String("n5".to_owned())),
        ],
        "仅重放缺失事件且顺序保持"
    );
    expect_no_frame(&mut sub, "重放不得重复已见事件").await;

    // 已见 id == 最新：不重放任何事件，仅接实时。
    let mut at_latest = hub.subscribe("s2", Some(5));
    expect_no_frame(&mut at_latest, "Last-Event-ID 等于最新时无缺失事件").await;
    assert_eq!(hub.publish(notice("n6")), 6);
    let live = next_frame(&mut at_latest).await;
    assert_eq!(live.id, 6);
    assert_eq!(frame_data(&live)["text"], "n6");

    // 显式 Last-Event-ID=0：与无头一致，先发 snapshot 后实时（不重放历史）。
    let mut zero = hub.subscribe("s0", Some(0));
    let snapshot = next_frame(&mut zero).await;
    assert_eq!(snapshot.event, "snapshot", "Last-Event-ID=0 应按首连处理");
    assert_eq!(snapshot.id, 6);
    expect_no_frame(&mut zero, "Last-Event-ID=0 不得重放历史").await;
}

#[tokio::test]
async fn last_event_id_too_old_sends_resync_gap_then_snapshot() {
    let fixtures = Fixtures::new("sse-gap", true);
    let app = state_app(&fixtures);
    let hub = new_hub(Arc::clone(&app.state.queue), 4);
    for index in 1..=6 {
        hub.publish(notice(&format!("n{index}")));
    }
    assert_eq!(hub.oldest_event_id(), Some(3), "容量 4 应淘汰 1、2");
    assert_eq!(hub.latest_event_id(), 6);

    // 已见 id=1：缺失 2..6，但 2 已淘汰 → gap + snapshot，不重放旧事件。
    let mut sub = hub.subscribe("s", Some(1));
    let resync = next_frame(&mut sub).await;
    assert_eq!(resync.event, "resync", "缺口首帧必须是 resync");
    assert_eq!(resync.id, 6);
    assert_eq!(
        frame_data(&resync),
        json!({"reason": "gap"}),
        "缺口原因必须是 gap"
    );
    let snapshot = next_frame(&mut sub).await;
    assert_eq!(snapshot.event, "snapshot", "resync 后必须补快照");
    assert_eq!(snapshot.id, 6);
    expect_no_frame(&mut sub, "gap 后不得重放旧事件").await;

    // 边界：已见 id=2（= 最旧 3 的前一个）→ 完整重放 3..6。
    let mut boundary = hub.subscribe("s2", Some(2));
    let mut ids = Vec::new();
    for _ in 0..4 {
        let frame = next_frame(&mut boundary).await;
        assert_eq!(frame.event, "notice");
        ids.push(frame.id);
    }
    assert_eq!(ids, vec![3, 4, 5, 6], "最旧前一个 id 仍可完整重放");
}

#[tokio::test]
async fn last_event_id_from_previous_process_sends_resync_server_restart() {
    let fixtures = Fixtures::new("sse-restart", true);
    let app = state_app(&fixtures);

    // 新进程（空 hub）：上一进程的 Last-Event-ID（> 最新 0）→ server_restart + snapshot。
    let fresh = new_hub(Arc::clone(&app.state.queue), 8);
    let mut sub = fresh.subscribe("s", Some(7));
    let resync = next_frame(&mut sub).await;
    assert_eq!(resync.event, "resync");
    assert_eq!(resync.id, 0, "空 hub 的 resync 指向当前最新 id 0");
    assert_eq!(
        frame_data(&resync),
        json!({"reason": "server_restart"}),
        "大于最新 id 必须判定为 server_restart"
    );
    let snapshot = next_frame(&mut sub).await;
    assert_eq!(snapshot.event, "snapshot");
    assert_eq!(snapshot.id, 0);
    expect_no_frame(&mut sub, "server_restart 后不得重放").await;

    // 有事件的 hub：Last-Event-ID 大于当前最新（来自更晚的上一进程）→ server_restart。
    for index in 1..=3 {
        fresh.publish(notice(&format!("n{index}")));
    }
    let mut ahead = fresh.subscribe("s2", Some(99));
    let resync = next_frame(&mut ahead).await;
    assert_eq!(resync.event, "resync");
    assert_eq!(resync.id, 3);
    assert_eq!(frame_data(&resync), json!({"reason": "server_restart"}));
    let snapshot = next_frame(&mut ahead).await;
    assert_eq!(snapshot.event, "snapshot");
    assert_eq!(snapshot.id, 3);
}

#[tokio::test]
async fn ring_buffer_default_capacity_is_10000() {
    assert_eq!(
        DEFAULT_EVENT_HUB_CAPACITY, 10_000,
        "EventHub 默认容量常量必须为 10,000"
    );
    let fixtures = Fixtures::new("sse-capacity", true);
    let app = state_app(&fixtures);

    let default_hub = new_hub(Arc::clone(&app.state.queue), DEFAULT_EVENT_HUB_CAPACITY);
    assert_eq!(default_hub.capacity(), 10_000, "构造默认容量为 10,000");
    // 默认容量下发布 10,001 条仅淘汰最旧一条。
    for index in 1..=10_001 {
        default_hub.publish(SseEvent::Notice(NoticeEventDto {
            level: NoticeLevel::Info,
            text: format!("n{index}"),
            key: None,
        }));
    }
    assert_eq!(default_hub.latest_event_id(), 10_001);
    assert_eq!(
        default_hub.oldest_event_id(),
        Some(2),
        "容量 10,000 时第 1 条被淘汰"
    );

    // 注入容量 4：第 5、6 条淘汰 1、2，并触发 gap。
    let small = new_hub(Arc::clone(&app.state.queue), 4);
    assert_eq!(small.capacity(), 4);
    for index in 1..=6 {
        small.publish(notice(&format!("s{index}")));
    }
    assert_eq!(small.oldest_event_id(), Some(3), "容量 4 保留最新 4 条");
    assert_eq!(small.latest_event_id(), 6);
    let mut sub = small.subscribe("s", Some(1));
    let resync = next_frame(&mut sub).await;
    assert_eq!(resync.event, "resync");
    assert_eq!(frame_data(&resync), json!({"reason": "gap"}));
    let snapshot = next_frame(&mut sub).await;
    assert_eq!(snapshot.event, "snapshot");
}

// ---------------------------------------------------------------------------
// 进度节流
// ---------------------------------------------------------------------------

#[tokio::test]
async fn progress_is_coalesced_to_at_most_10hz_and_keeps_latest() {
    let fixtures = Fixtures::new("sse-progress", true);
    let app = state_app(&fixtures);
    let base = Instant::now();
    let clock_state = Arc::new(Mutex::new(base));
    let clock_state_for_hub = Arc::clone(&clock_state);
    let clock = Arc::new(move || *clock_state_for_hub.lock().expect("时钟锁"));
    let hub = EventHub::with_clock(64, fixed_provider(), Arc::clone(&app.state.queue), clock);
    let mut sub = hub.subscribe("s", None);
    let snapshot = next_frame(&mut sub).await;
    assert_eq!(snapshot.event, "snapshot");

    // 20ms 间隔发布进度共 1s（0..980ms），每隔 100ms 触发一次 flush（模拟 pump tick），
    // 最后在 1000ms 再 flush 一次末值。全程使用注入时钟，不真实 sleep。
    let mut last_published = None;
    for step in 0..50u64 {
        let now = base + Duration::from_millis(step * 20);
        *clock_state.lock().expect("时钟锁") = now;
        let percent = u32::try_from(step).unwrap_or(0) as f64;
        hub.publish(SseEvent::Progress(progress_dto("t1", percent)));
        last_published = Some(percent);
        hub.flush_progress(now);
    }
    hub.flush_progress(base + Duration::from_millis(1000));

    let mut progress_frames = Vec::new();
    while let Some(frame) = try_next_frame(&mut sub, Duration::from_millis(50)).await {
        if frame.event == "progress" {
            progress_frames.push(frame);
        }
    }
    assert!(!progress_frames.is_empty(), "必须有进度帧送达");
    assert!(
        progress_frames.len() <= 11,
        "1s 内进度节流应 ≤11 帧（10Hz），实际 {} 帧",
        progress_frames.len()
    );
    let mut previous_id = 0;
    for frame in &progress_frames {
        assert!(frame.id > previous_id, "进度帧 id 必须递增：{frame:?}");
        previous_id = frame.id;
        let data = frame_data(frame);
        assert_eq!(data["id"], "t1");
        assert_eq!(data["state"], "running");
    }
    let last = progress_frames.last().expect("末帧");
    assert_eq!(
        frame_data(last)["percent"].as_f64(),
        last_published,
        "节流必须保留最后一次发布的进度值（末值一致）"
    );
}

// ---------------------------------------------------------------------------
// 日志过滤 / 引用计数 / 会话清理
// ---------------------------------------------------------------------------

#[tokio::test]
async fn log_events_only_delivered_to_subscribed_sessions() {
    let fixtures = Fixtures::new("sse-log-filter", true);
    let app = state_app(&fixtures);
    let task_id = enqueue_task(&fixtures, &app, "filter.mp4");
    let hub = new_hub(Arc::clone(&app.state.queue), 32);

    // 先有一条普通事件（id=1），便于用 Last-Event-ID=1 重放日志事件。
    assert_eq!(hub.publish(notice("pre")), 1);
    let mut a = hub.subscribe("A", None);
    assert_eq!(next_frame(&mut a).await.event, "snapshot");
    let mut b = hub.subscribe("B", None);
    assert_eq!(next_frame(&mut b).await.event, "snapshot");

    // A 订阅日志，B 不订阅。
    let result = hub.subscribe_log("A", &task_id);
    assert!(
        matches!(result, LogSubscribeResult::Subscribed(_)),
        "A 应成功订阅日志：{result:?}"
    );
    assert_eq!(hub.log_subscriber_count(&task_id), 1);

    hub.publish_log(&task_id, vec![log_entry(2, "仅订阅者可见")], 3);
    let log_frame = next_frame(&mut a).await;
    assert_eq!(log_frame.event, "log", "A 应收到日志事件");
    assert_eq!(log_frame.id, 2);
    let data = frame_data(&log_frame);
    assert_eq!(data["task_id"], task_id);
    assert_eq!(data["next_seq"], 3);
    assert_eq!(data["entries"][0]["seq"], 2);
    assert_eq!(data["entries"][0]["text"], "仅订阅者可见");
    assert_eq!(data["entries"][0]["category"], "output");

    // B 未订阅：不收日志内容，改用 resync 提示重取。
    let b_frame = next_frame(&mut b).await;
    assert_eq!(b_frame.event, "resync", "未订阅会话不得收到日志内容");
    assert_eq!(b_frame.id, 2);
    assert_eq!(frame_data(&b_frame), json!({"reason": "gap"}));

    // B 用 Last-Event-ID=1 重连：重放中不得包含日志内容，只给 resync。
    let mut b_replay = hub.subscribe("B", Some(1));
    let replay = next_frame(&mut b_replay).await;
    assert_eq!(replay.event, "resync");
    assert_eq!(replay.id, 2);
    assert_eq!(frame_data(&replay), json!({"reason": "gap"}));
    expect_no_frame(&mut b_replay, "B 的重放不得包含日志内容").await;

    // A 用 Last-Event-ID=1 重连：可重放日志事件。
    let mut a_replay = hub.subscribe("A", Some(1));
    let replay = next_frame(&mut a_replay).await;
    assert_eq!(replay.event, "log");
    assert_eq!(replay.id, 2);
    assert_eq!(frame_data(&replay)["task_id"], task_id);
    assert_eq!(frame_data(&replay)["entries"][0]["text"], "仅订阅者可见");
}

#[tokio::test]
async fn session_not_subscribed_cannot_receive_logs_after_resync() {
    let fixtures = Fixtures::new("sse-log-after-resync", true);
    let app = state_app(&fixtures);
    let task_id = enqueue_task(&fixtures, &app, "after-resync.mp4");
    let hub = new_hub(Arc::clone(&app.state.queue), 32);

    // A 订阅日志使日志事件得以入 hub；B 不订阅。
    let result = hub.subscribe_log("A", &task_id);
    assert!(matches!(result, LogSubscribeResult::Subscribed(_)));
    assert_eq!(hub.publish(notice("pre")), 1);
    hub.publish_log(&task_id, vec![log_entry(1, "第一条")], 2);

    // B 以 Last-Event-ID=1 重连：日志被过滤 → resync（id=2）。
    let mut b = hub.subscribe("B", Some(1));
    let frame = next_frame(&mut b).await;
    assert_eq!(frame.event, "resync");
    assert_eq!(frame.id, 2);
    assert_eq!(frame_data(&frame), json!({"reason": "gap"}));
    assert!(
        !frame.data.contains("第一条"),
        "重放帧不得泄露日志内容：{}",
        frame.data
    );

    // resync 之后的新日志仍不得推给未订阅的 B（继续以 resync 代替内容）。
    hub.publish_log(&task_id, vec![log_entry(2, "第二条秘密")], 3);
    let frame = next_frame(&mut b).await;
    assert_eq!(frame.event, "resync", "未订阅会话始终不得收到日志内容");
    assert_eq!(frame.id, 3);
    assert!(
        !frame.data.contains("第二条秘密"),
        "实时帧不得泄露日志内容：{}",
        frame.data
    );

    // B 明确订阅后才可以收到日志。
    let result = hub.subscribe_log("B", &task_id);
    assert!(matches!(result, LogSubscribeResult::Subscribed(_)));
    hub.publish_log(&task_id, vec![log_entry(3, "订阅后可见")], 4);
    let frame = next_frame(&mut b).await;
    assert_eq!(frame.event, "log");
    assert_eq!(frame.id, 4);
    assert_eq!(frame_data(&frame)["entries"][0]["text"], "订阅后可见");
}

#[tokio::test]
async fn subscription_refcount_two_sessions_close_one_keeps_cache_until_last() {
    let fixtures = Fixtures::new("sse-log-refcount", true);
    let app = state_app(&fixtures);
    let task_id = enqueue_task(&fixtures, &app, "refcount.mp4");
    let hub = new_hub(Arc::clone(&app.state.queue), 32);

    assert!(
        !app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id),
        "未订阅时队列视图不含日志缓存"
    );
    assert!(matches!(
        hub.subscribe_log("A", &task_id),
        LogSubscribeResult::Subscribed(_)
    ));
    assert!(
        app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id),
        "首个订阅者应触发 request_log"
    );
    assert!(matches!(
        hub.subscribe_log("B", &task_id),
        LogSubscribeResult::Subscribed(_)
    ));
    assert_eq!(hub.log_subscriber_count(&task_id), 2);

    hub.unsubscribe_log("A", &task_id);
    assert_eq!(hub.log_subscriber_count(&task_id), 1);
    assert!(
        app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id),
        "仍有 A/B 之一的 B 订阅时不得 close_log_task"
    );

    hub.unsubscribe_log("B", &task_id);
    assert_eq!(hub.log_subscriber_count(&task_id), 0);
    assert!(
        !app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id),
        "最后一个会话退订才 close_log_task 并移除请求缓存"
    );
}

#[tokio::test]
async fn unsubscribe_last_calls_close_log_task_and_removes_cache() {
    let fixtures = Fixtures::new("sse-log-unsub", true);
    let app = state_app(&fixtures);
    let task_id = enqueue_task(&fixtures, &app, "unsub.mp4");
    let hub = new_hub(Arc::clone(&app.state.queue), 32);

    assert!(matches!(
        hub.subscribe_log("A", &task_id),
        LogSubscribeResult::Subscribed(_)
    ));
    assert!(
        app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id)
    );

    hub.unsubscribe_log("A", &task_id);
    assert_eq!(hub.log_subscriber_count(&task_id), 0);
    assert!(
        !app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id),
        "最后退订后应移除请求缓存（close_log_task）"
    );
    // 重复退订/未知任务退订幂等（不 panic、不改变状态）。
    hub.unsubscribe_log("A", &task_id);
    hub.unsubscribe_log("B", "missing-task");
    assert_eq!(hub.log_subscriber_count(&task_id), 0);
    assert!(
        !app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id)
    );
}

#[tokio::test]
async fn duplicate_subscribe_is_idempotent_for_cache_and_returns_snapshot() {
    let fixtures = Fixtures::new("sse-log-dup", true);
    let app = state_app(&fixtures);
    let task_id = enqueue_task(&fixtures, &app, "dup.mp4");
    let hub = new_hub(Arc::clone(&app.state.queue), 32);

    inject_task_log(
        &app.state.events,
        &task_id,
        &[
            ("第一行", LogCategory::Output),
            ("第二行", LogCategory::System),
        ],
        1,
        1,
        true,
    );
    wait_log_len(&app, &task_id, 2);

    let first = match hub.subscribe_log("A", &task_id) {
        LogSubscribeResult::Subscribed(dto) => dto,
        other => panic!("首次订阅应成功：{other:?}"),
    };
    assert_eq!(first.next_seq, 3);
    assert_eq!(
        first
            .entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>(),
        vec!["第一行", "第二行"]
    );
    assert_eq!(
        first
            .entries
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![1, 2],
        "会话 seq 从 1 单调分配"
    );
    assert_eq!(
        first.entries[0].category, "output",
        "日志类别映射为契约字符串"
    );

    // 重复订阅：幂等（引用计数仍 1），仍返回相同快照。
    let second = match hub.subscribe_log("A", &task_id) {
        LogSubscribeResult::Subscribed(dto) => dto,
        other => panic!("重复订阅应成功：{other:?}"),
    };
    assert_eq!(second, first, "重复订阅仍返回当前快照");
    assert_eq!(
        hub.log_subscriber_count(&task_id),
        1,
        "重复订阅不得累加引用"
    );
    assert!(
        app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id)
    );

    // 追加日志后再次重复订阅：返回最新快照。
    inject_task_log(
        &app.state.events,
        &task_id,
        &[("第三行", LogCategory::Output)],
        2,
        1,
        false,
    );
    wait_log_len(&app, &task_id, 3);
    let third = match hub.subscribe_log("A", &task_id) {
        LogSubscribeResult::Subscribed(dto) => dto,
        other => panic!("再次订阅应成功：{other:?}"),
    };
    assert_eq!(third.next_seq, 4);
    assert_eq!(third.entries.len(), 3);
    assert_eq!(third.entries[2].text, "第三行");
    assert_eq!(hub.log_subscriber_count(&task_id), 1);
    // 未知任务：404 语义（TaskNotFound），不建立订阅。
    assert_eq!(
        hub.subscribe_log("A", "missing-task"),
        LogSubscribeResult::TaskNotFound
    );
    assert_eq!(hub.log_subscriber_count("missing-task"), 0);
}

#[tokio::test]
async fn remove_session_cleans_subscriptions_and_refcounts() {
    let fixtures = Fixtures::new("sse-log-remove-session", true);
    let app = state_app(&fixtures);
    let task_id = enqueue_task(&fixtures, &app, "remove.mp4");
    let hub = new_hub(Arc::clone(&app.state.queue), 32);

    assert!(matches!(
        hub.subscribe_log("A", &task_id),
        LogSubscribeResult::Subscribed(_)
    ));
    assert!(matches!(
        hub.subscribe_log("B", &task_id),
        LogSubscribeResult::Subscribed(_)
    ));
    let mut stream_a = hub.subscribe("A", None);
    assert_eq!(next_frame(&mut stream_a).await.event, "snapshot");
    let mut stream_b = hub.subscribe("B", None);
    assert_eq!(next_frame(&mut stream_b).await.event, "snapshot");
    assert_eq!(hub.log_subscriber_count(&task_id), 2);
    assert!(
        app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id)
    );

    // 移除 A：仅清理 A 的订阅与流；B 仍在，缓存保留。
    hub.remove_session("A");
    assert_eq!(hub.log_subscriber_count(&task_id), 1);
    assert!(
        hub.session_log_tasks("A").is_empty(),
        "A 的日志订阅应被清理"
    );
    assert!(
        app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id),
        "B 仍订阅时保留缓存"
    );
    let ended = tokio::time::timeout(Duration::from_secs(2), stream_a.next_frame())
        .await
        .expect("A 的流应在 remove_session 后结束");
    assert!(ended.is_none(), "remove_session 必须唤醒/结束其流");

    // 移除 B：最后一方清理并 close_log_task。
    hub.remove_session("B");
    assert_eq!(hub.log_subscriber_count(&task_id), 0);
    assert!(
        !app.state
            .queue
            .snapshot_shared()
            .logs
            .contains_key(&task_id),
        "最后一方移除后 close_log_task 并移除缓存"
    );
    let ended = tokio::time::timeout(Duration::from_secs(2), stream_b.next_frame())
        .await
        .expect("B 的流应在 remove_session 后结束");
    assert!(ended.is_none());
    // 重复移除/未知会话幂等。
    hub.remove_session("A");
    hub.remove_session("missing");
}

// ---------------------------------------------------------------------------
// 慢订阅者 / 订阅原子性
// ---------------------------------------------------------------------------

#[tokio::test]
async fn slow_subscriber_gets_resync_instead_of_blocking_publisher() {
    let fixtures = Fixtures::new("sse-slow", true);
    let app = state_app(&fixtures);
    let hub = new_hub(Arc::clone(&app.state.queue), 1024);
    let mut slow = hub.subscribe("slow", None);
    assert_eq!(next_frame(&mut slow).await.event, "snapshot");

    // 慢订阅者不读：发布者必须在不阻塞的情况下发完超过订阅队列上限的事件。
    let (done_tx, done_rx) = mpsc::channel();
    let hub_pub = Arc::clone(&hub);
    let publisher = std::thread::spawn(move || {
        let count = SUBSCRIBER_QUEUE_CAPACITY.saturating_add(10);
        for index in 0..count {
            hub_pub.publish(notice(&format!("slow-{index}")));
        }
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("慢订阅者不得阻塞发布者");
    publisher.join().expect("发布线程应正常结束");

    let latest = hub.latest_event_id();
    let resync = next_frame(&mut slow).await;
    assert_eq!(
        resync.event, "resync",
        "通道溢出后慢订阅者应收到 resync 而非静默丢弃"
    );
    assert_eq!(resync.id, latest, "resync 指向最新事件 id");
    assert_eq!(frame_data(&resync), json!({"reason": "gap"}));

    // resync 之后发布者继续发布：订阅者恢复接收新事件（id 在 resync 之后递增）。
    let next_id = hub.publish(notice("after-resync"));
    assert_eq!(next_id, latest + 1);
    let frame = next_frame(&mut slow).await;
    assert_eq!(frame.event, "notice");
    assert_eq!(frame.id, next_id);
    assert_eq!(frame_data(&frame)["text"], "after-resync");
}

#[tokio::test]
async fn snapshot_and_live_events_are_atomic_under_concurrent_publish() {
    let fixtures = Fixtures::new("sse-atomic", true);
    let app = state_app(&fixtures);

    // provider 阻塞在快照内部：此时 hub 锁必须仍被持有（发布者无法越过），
    // 直到快照完成并注册订阅者后才释放。
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered_tx = Mutex::new(entered_tx);
    let release_rx = Mutex::new(release_rx);
    let provider: Arc<dyn Fn() -> QueueSnapshotDto + Send + Sync> = Arc::new(move || {
        let _ = entered_tx.lock().expect("entered 锁").send(());
        let _ = release_rx.lock().expect("release 锁").recv();
        QueueSnapshotDto {
            tasks: Vec::new(),
            auto_start: false,
            concurrency: 1,
            generated_at_unix_ms: 7,
        }
    });
    let hub = EventHub::new(64, provider, Arc::clone(&app.state.queue));

    let (sub_tx, sub_rx) = mpsc::channel::<SseSubscription>();
    let hub_sub = Arc::clone(&hub);
    let sub_thread = std::thread::spawn(move || {
        let _ = sub_tx.send(hub_sub.subscribe("s", None));
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("提供快照时应调用 provider");

    // 快照 provider 阻塞期间启动发布线程：它会被 hub 锁挡住，不能先于注册 publish。
    let hub_pub = Arc::clone(&hub);
    let pub_thread = std::thread::spawn(move || {
        // 少于订阅队列上限（64），避免触发慢订阅者溢出 resync；本用例只验证原子性。
        (0..50)
            .map(|index| {
                hub_pub.publish(SseEvent::Notice(NoticeEventDto {
                    level: NoticeLevel::Info,
                    text: format!("n{index}"),
                    key: None,
                }))
            })
            .collect::<Vec<u64>>()
    });
    std::thread::sleep(Duration::from_millis(50));
    release_tx.send(()).expect("释放快照 provider");

    let mut sub = sub_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("subscribe 应返回订阅");
    sub_thread.join().expect("订阅线程应正常结束");
    let snapshot = next_frame(&mut sub).await;
    assert_eq!(snapshot.event, "snapshot");
    assert_eq!(
        snapshot.id, 0,
        "快照与注册原子：provider 执行时最新 id 仍为 0"
    );
    assert_eq!(frame_data(&snapshot)["generated_at_unix_ms"], 7);

    let published = pub_thread.join().expect("发布线程应正常结束");
    assert_eq!(
        published,
        (1..=50).collect::<Vec<u64>>(),
        "并发发布应分配 1..=50"
    );
    let mut live_ids = Vec::new();
    for _ in 0..50 {
        let frame = next_frame(&mut sub).await;
        assert_eq!(frame.event, "notice");
        live_ids.push(frame.id);
    }
    assert_eq!(
        live_ids,
        (1..=50).collect::<Vec<u64>>(),
        "订阅原子性：并发发布不丢不重、id 连续"
    );
    expect_no_frame(&mut sub, "不得重复投递").await;
}

#[tokio::test]
async fn event_pump_converts_service_events_and_queue_snapshot() {
    let fixtures = Fixtures::new("sse-pump", true);
    let app = state_app(&fixtures);
    let task_id = enqueue_task(&fixtures, &app, "pump.mp4");
    let task_view = app
        .state
        .queue
        .snapshot_shared()
        .tasks
        .iter()
        .find(|task| task.dto.id == task_id)
        .cloned()
        .expect("任务应已在视图中");

    // 使用独立总线 + 独立 hub 建立第二个事件泵：只观察本用例发布的事件，顺序确定。
    let hub = new_hub(Arc::clone(&app.state.queue), 16);
    let mut sub = hub.subscribe("s", None);
    let initial = next_frame(&mut sub).await;
    assert_eq!(initial.event, "snapshot");
    assert_eq!(initial.id, 0);
    let bus = ServiceEventBus::new();
    let pump = EventPump::spawn(&bus, Arc::clone(&hub), Arc::clone(&app.state.queue))
        .expect("启动独立 SSE 事件泵");

    let mut expected_id = 0u64;

    // task：TaskUpdated(TaskView) → TaskDto。
    bus.publish(ServiceEvent::TaskUpdated(Box::new(task_view.clone())));
    let frame = next_frame(&mut sub).await;
    expected_id += 1;
    assert_eq!(frame.id, expected_id);
    assert_eq!(frame.event, "task");
    assert_eq!(
        frame_data(&frame),
        serde_json::to_value(&task_view.dto).expect("TaskDto 序列化")
    );

    // progress：TaskProgress → 带 id/state 的 TaskProgressDto（percent ×100、size_kb ×1024）。
    let progress = TaskProgressView {
        task_id: task_id.clone(),
        state: TaskState::Running,
        progress: Progress {
            percent: 0.5,
            speed: 2.0,
            bitrate: 1500.0,
            size_kb: 10,
            ..Progress::default()
        },
        elapsed_ms: 1234,
    };
    bus.publish(ServiceEvent::TaskProgress(progress));
    let frame = next_frame(&mut sub).await;
    expected_id += 1;
    assert_eq!(frame.id, expected_id);
    assert_eq!(frame.event, "progress");
    let data = frame_data(&frame);
    assert_eq!(data["id"], task_id);
    assert_eq!(data["state"], "running");
    assert_eq!(data["percent"].as_f64(), Some(50.0));
    assert_eq!(data["speed"].as_f64(), Some(2.0));
    assert_eq!(data["bitrate"].as_f64(), Some(1500.0));
    assert_eq!(data["size_bytes"].as_u64(), Some(10 * 1024));
    assert_eq!(data["elapsed_ms"].as_u64(), Some(1234));

    // notice。
    bus.publish(ServiceEvent::Notice {
        level: NoticeLevel::Warning,
        text: "注意".to_owned(),
        key: Some("notice.key".to_owned()),
    });
    let frame = next_frame(&mut sub).await;
    expected_id += 1;
    assert_eq!(frame.id, expected_id);
    assert_eq!(frame.event, "notice");
    assert_eq!(
        frame_data(&frame),
        json!({"level": "warning", "text": "注意", "key": "notice.key"})
    );

    // error。
    bus.publish(ServiceEvent::Error {
        title: "错误标题".to_owned(),
        text: "错误正文".to_owned(),
    });
    let frame = next_frame(&mut sub).await;
    expected_id += 1;
    assert_eq!(frame.id, expected_id);
    assert_eq!(frame.event, "error");
    assert_eq!(
        frame_data(&frame),
        serde_json::to_value(ErrorEventDto {
            title: "错误标题".to_owned(),
            text: "错误正文".to_owned(),
        })
        .expect("ErrorEventDto 序列化")
    );

    // batch：仅映射契约字段（origin/kind 不进入 SSE data）。
    bus.publish(ServiceEvent::Batch(BatchOutcome {
        request_id: 7,
        added: 2,
        failures: vec![BatchFailure {
            input: "/media/bad.mp4".to_owned(),
            message: "输入不在媒体根内".to_owned(),
        }],
        origin: BatchOrigin::Queue,
        kind: BatchOutcomeKind::Added { count: 2 },
    }));
    let frame = next_frame(&mut sub).await;
    expected_id += 1;
    assert_eq!(frame.id, expected_id);
    assert_eq!(frame.event, "batch");
    assert_eq!(
        frame_data(&frame),
        json!({
            "request_id": 7,
            "added": 2,
            "failures": [{"input": "/media/bad.mp4", "message": "输入不在媒体根内"}],
        })
    );

    // task_failed：原样透传 TaskFailedDto。
    let failed = TaskFailedDto {
        id: task_id.clone(),
        name: "pump.mp4".to_owned(),
        title: "编码失败（退出码 1）".to_owned(),
        exit_code: Some(1),
        key_log: Some("key log".to_owned()),
        suggestions: vec!["检查输入".to_owned()],
        suppress_key: None,
    };
    bus.publish(ServiceEvent::TaskFailed(failed.clone()));
    let frame = next_frame(&mut sub).await;
    expected_id += 1;
    assert_eq!(frame.id, expected_id);
    assert_eq!(frame.event, "task_failed");
    assert_eq!(
        frame_data(&frame),
        serde_json::to_value(&failed).expect("TaskFailedDto 序列化")
    );

    // QueueLoadFailed 不映射为 SSE 事件（不占 id）。
    bus.publish(ServiceEvent::QueueLoadFailed {
        message: "仅日志".to_owned(),
    });

    // QueueEvent::Snapshot → 全量 QueueSnapshotDto（由 provider 生成），不占额外 id。
    bus.publish(ServiceEvent::Queue(QueueEvent::Snapshot(Vec::new())));
    let frame = next_frame(&mut sub).await;
    expected_id += 1;
    assert_eq!(frame.id, expected_id, "QueueLoadFailed 不得占用事件 id");
    assert_eq!(
        frame.event, "snapshot",
        "QueueEvent::Snapshot 应发布全量 snapshot 事件"
    );
    let data = frame_data(&frame);
    assert_eq!(
        data["generated_at_unix_ms"], 42,
        "snapshot 由 provider 提供"
    );
    assert_eq!(data["concurrency"], 2);
    expect_no_frame(&mut sub, "QueueLoadFailed 与 snapshot 之后无额外事件").await;

    bus.close();
    pump.join();
}

#[tokio::test]
async fn task_events_clear_pending_progress_before_flush() {
    let fixtures = Fixtures::new("sse-progress-terminal", true);
    let app = state_app(&fixtures);
    let base = Instant::now();
    let clock_state = Arc::new(Mutex::new(base));
    let clock_state_for_hub = Arc::clone(&clock_state);
    let clock = Arc::new(move || *clock_state_for_hub.lock().expect("时钟锁"));
    let hub = EventHub::with_clock(64, fixed_provider(), Arc::clone(&app.state.queue), clock);
    let mut sub = hub.subscribe("s", None);
    assert_eq!(next_frame(&mut sub).await.event, "snapshot");

    // 1) 首次进度立即入环；窗口内第二条进入 pending。
    *clock_state.lock().expect("时钟锁") = base;
    let first_id = hub.publish(SseEvent::Progress(progress_dto("t1", 10.0)));
    assert_eq!(first_id, 1);
    let first = next_frame(&mut sub).await;
    assert_eq!(first.event, "progress");
    assert_eq!(frame_data(&first)["percent"].as_f64(), Some(10.0));
    *clock_state.lock().expect("时钟锁") = base + Duration::from_millis(20);
    let pending_id = hub.publish(SseEvent::Progress(progress_dto("t1", 20.0)));
    assert_eq!(pending_id, first_id, "窗口内进度合并且不分配新 id");
    assert!(hub.has_tracked_progress("t1"));

    // 2) Task(completed)：发布前丢弃 pending，终态同时清理 last_progress；
    //    completed 之后即使 flush 也不得再发旧的 running 进度。
    let task = TaskDto {
        id: "t1".to_owned(),
        state: "completed".to_owned(),
        ..TaskDto::default()
    };
    let task_id = hub.publish(SseEvent::Task(Box::new(task)));
    assert_eq!(task_id, 2);
    let frame = next_frame(&mut sub).await;
    assert_eq!(frame.event, "task");
    assert_eq!(frame.id, 2);
    assert_eq!(frame_data(&frame)["id"], "t1");
    assert_eq!(frame_data(&frame)["state"], "completed");
    assert!(
        !hub.has_tracked_progress("t1"),
        "终态 Task 应清理该任务进度跟踪（含 last_progress）"
    );
    hub.flush_progress(base + Duration::from_secs(1));
    expect_no_frame(&mut sub, "completed 之后不得再收到该任务旧 progress").await;

    // 3) TaskFailed 同样丢弃 pending 并清理跟踪。
    *clock_state.lock().expect("时钟锁") = base + Duration::from_secs(2);
    let failed_first = hub.publish(SseEvent::Progress(progress_dto("t2", 30.0)));
    let _ = next_frame(&mut sub).await;
    *clock_state.lock().expect("时钟锁") =
        base + Duration::from_secs(2) + Duration::from_millis(20);
    hub.publish(SseEvent::Progress(progress_dto("t2", 40.0)));
    let failed = TaskFailedDto {
        id: "t2".to_owned(),
        name: "失败任务".to_owned(),
        title: "编码失败（退出码 1）".to_owned(),
        exit_code: Some(1),
        key_log: None,
        suggestions: Vec::new(),
        suppress_key: None,
    };
    let failed_event_id = hub.publish(SseEvent::TaskFailed(failed));
    assert_eq!(failed_event_id, failed_first + 1, "Task 事件后 id 连续");
    let frame = next_frame(&mut sub).await;
    assert_eq!(frame.event, "task_failed");
    assert_eq!(frame_data(&frame)["id"], "t2");
    assert!(!hub.has_tracked_progress("t2"), "TaskFailed 应清理进度跟踪");
    hub.flush_progress(base + Duration::from_secs(3));
    expect_no_frame(&mut sub, "TaskFailed 之后不得再收到该任务旧 progress").await;

    // 4) 非终态 Task 事件也清除 pending，但保留 100ms 节流窗口（last_progress）。
    *clock_state.lock().expect("时钟锁") = base + Duration::from_secs(4);
    let paused_first = hub.publish(SseEvent::Progress(progress_dto("t3", 50.0)));
    let _ = next_frame(&mut sub).await;
    *clock_state.lock().expect("时钟锁") =
        base + Duration::from_secs(4) + Duration::from_millis(20);
    hub.publish(SseEvent::Progress(progress_dto("t3", 60.0)));
    let paused_task = TaskDto {
        id: "t3".to_owned(),
        state: "paused".to_owned(),
        ..TaskDto::default()
    };
    let paused_event_id = hub.publish(SseEvent::Task(Box::new(paused_task)));
    assert_eq!(paused_event_id, paused_first + 1);
    let frame = next_frame(&mut sub).await;
    assert_eq!(frame.event, "task");
    assert_eq!(frame_data(&frame)["state"], "paused");
    hub.flush_progress(base + Duration::from_secs(5));
    expect_no_frame(&mut sub, "Task 事件之后不得再收到该任务旧 progress").await;
    assert!(
        hub.has_tracked_progress("t3"),
        "非终态任务保留 last_progress 节流窗口（受上限/终态/移除清理）"
    );
}

#[tokio::test]
async fn progress_tracking_is_bounded_and_evicts_oldest() {
    let fixtures = Fixtures::new("sse-progress-cap", true);
    let app = state_app(&fixtures);
    let base = Instant::now();
    let clock_state = Arc::new(Mutex::new(base));
    let clock_state_for_hub = Arc::clone(&clock_state);
    let clock = Arc::new(move || *clock_state_for_hub.lock().expect("时钟锁"));
    let hub = EventHub::with_clock(
        MAX_TRACKED_PROGRESS_TASKS + 32,
        fixed_provider(),
        Arc::clone(&app.state.queue),
        clock,
    );

    let total = MAX_TRACKED_PROGRESS_TASKS + 10;
    for index in 0..total {
        *clock_state.lock().expect("时钟锁") =
            base + Duration::from_millis(u64::try_from(index).unwrap_or(0));
        let task_id = format!("task-{index}");
        hub.publish(SseEvent::Progress(progress_dto(
            &task_id,
            f64::from(u32::try_from(index).unwrap_or(0)),
        )));
    }
    assert_eq!(
        hub.tracked_progress_tasks(),
        MAX_TRACKED_PROGRESS_TASKS,
        "last_progress 必须有明确上限（{MAX_TRACKED_PROGRESS_TASKS}），不得随任务数无界增长"
    );
    assert!(
        !hub.has_tracked_progress("task-0"),
        "超出上限时应淘汰最旧任务的进度跟踪"
    );
    assert!(hub.has_tracked_progress(&format!("task-{}", total - 1)));
}

#[tokio::test]
async fn progress_tracking_is_cleaned_on_snapshot_removal_and_terminal_events() {
    let fixtures = Fixtures::new("sse-progress-cleanup", true);
    let app = state_app(&fixtures);
    let hub = new_hub(Arc::clone(&app.state.queue), 64);

    hub.publish(SseEvent::Progress(progress_dto("keep", 1.0)));
    hub.publish(SseEvent::Progress(progress_dto("gone", 2.0)));
    assert_eq!(hub.tracked_progress_tasks(), 2);

    // 任务移除：全量快照中不再存在的任务，清理其 progress 跟踪（含未 flush 的 pending）。
    let snapshot = QueueSnapshotDto {
        tasks: vec![TaskDto {
            id: "keep".to_owned(),
            ..TaskDto::default()
        }],
        auto_start: true,
        concurrency: 1,
        generated_at_unix_ms: 9,
    };
    hub.publish(SseEvent::Snapshot(snapshot));
    assert!(hub.has_tracked_progress("keep"));
    assert!(
        !hub.has_tracked_progress("gone"),
        "从快照移除的任务应清理进度跟踪"
    );
    assert_eq!(hub.tracked_progress_tasks(), 1);

    // 终态 Task：清理剩余条目。
    hub.publish(SseEvent::Task(Box::new(TaskDto {
        id: "keep".to_owned(),
        state: "completed".to_owned(),
        ..TaskDto::default()
    })));
    assert!(
        !hub.has_tracked_progress("keep"),
        "终态 Task 应清理进度跟踪"
    );
    assert_eq!(hub.tracked_progress_tasks(), 0);
}
