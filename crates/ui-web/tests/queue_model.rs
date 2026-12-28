//! pure queue model tests (native, no wasm): DTO mapping, SSE merge,
//! log seq/gap/resync state machine, command -> HTTP request mapping, batch
//! correlation, error-dialog mapping and the Web performance-counter downgrade.

use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_ui::events::{
    AppUiEvent, QueueBatchAddOutcome, QueueBatchOrigin, UiNoticeLevel,
};
use ffmpegfreeui_rs_ui::pages::queue::{
    QueueBatchAddRequest, QueueFailureUi, QueueLogLevel, QueueTaskState, QueueUiCommand,
};
use ffmpegfreeui_rs_ui::pages::queue_log::performance_counters_visible;
use ffmpegfreeui_rs_ui_web::core::queue::{
    BatchSink, HttpRequest, LogEntryDto, PendingBatch, QueueCache, QueueConnectionState,
    TaskDetailDto, TaskDto, TaskFailureDto, TaskProgressDto, TaskStepDto, add_preset_files_request,
    batch_failure_events, map_task_dto, parse_queue_response, recovery_get_request,
    reload_settings_request, self_recovery_request, snapshot_request,
};
use ffmpegfreeui_rs_ui_web::core::session::LogRefetch;
use serde_json::{Value, json};

fn task_json(id: &str, name: &str, state: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "input": format!("/media/{id}.mp4"),
        "output": format!("/media/{id}.out.mkv"),
        "state": state,
        "progress": { "percent": 0.0 },
        "step_display": "编码",
        "allow_auto_start": false,
        "input_size": 0,
        "elapsed_ms": 0,
        "executing": matches!(state, "running" | "paused"),
    })
}

fn snapshot_event(tasks: &[Value], generated_at_unix_ms: u64) -> String {
    json!({
        "tasks": tasks,
        "auto_start": true,
        "concurrency": 2,
        "generated_at_unix_ms": generated_at_unix_ms,
    })
    .to_string()
}

fn ids(cache: &QueueCache) -> Vec<String> {
    cache
        .snapshot()
        .tasks
        .iter()
        .map(|task| task.id.clone())
        .collect()
}

fn log_entry(seq: u64, text: &str, category: &str) -> LogEntryDto {
    LogEntryDto {
        seq,
        time: format!("00:00:{seq:02}"),
        category: category.to_owned(),
        text: text.to_owned(),
    }
}

fn entries(items: &[(u64, &str, &str)]) -> Vec<LogEntryDto> {
    items
        .iter()
        .map(|(seq, text, category)| log_entry(*seq, text, category))
        .collect()
}

fn body_json(request: &HttpRequest) -> Value {
    serde_json::from_str(request.body.as_deref().expect("request body"))
        .expect("request body must be JSON")
}

#[test]
fn map_task_dto_fields_and_state() {
    let dto = TaskDto {
        id: "t1".to_owned(),
        name: "样例任务.mp4".to_owned(),
        input: "/media/in.mp4".to_owned(),
        output: "/media/out.mp4".to_owned(),
        state: "running".to_owned(),
        progress: TaskProgressDto {
            percent: Some(25.0),
            speed: Some(2.0),
            bitrate: Some(1500.0),
            size_bytes: Some(2 * 1024 * 1024),
            elapsed_ms: Some(90_000),
            ..TaskProgressDto::default()
        },
        step_display: "编码".to_owned(),
        allow_auto_start: true,
        input_size: 8 * 1024 * 1024,
        elapsed_ms: 90_000,
        executing: true,
        command_line_args: Some(vec!["-i".to_owned(), "in.mp4".to_owned()]),
        ..TaskDto::default()
    };
    let task = map_task_dto(&dto, None, None);
    assert_eq!(task.id, "t1");
    assert_eq!(task.name, "样例任务.mp4");
    assert_eq!(task.state, QueueTaskState::Running);
    assert_eq!(task.progress, 0.25);
    assert_eq!(task.speed_text, "200%");
    assert_eq!(task.bitrate_text, "1500 kbps");
    assert_eq!(task.output_size_text, "2 MB");
    assert_eq!(task.estimate_size_text, "8 MB");
    assert_eq!(task.elapsed_text, "1m30s");
    assert_eq!(task.remaining_text, "4m30s");
    assert_eq!(
        task.quality_text, "",
        "quality is not in the Web DTO; never fake it"
    );
    assert!(
        !task.size_over_input,
        "estimated size equal to input is not over"
    );
    assert_eq!(task.output_path.as_deref(), Some("/media/out.mp4"));
    assert_eq!(task.command_line, "ffmpeg -i in.mp4");
    assert!(task.auto_start);
    assert!(task.can_pause && task.can_stop);
    assert!(!task.can_start && !task.can_resume && !task.can_remove && !task.can_reset);
    assert!(!task.can_sort);
    assert!(task.parameter_overview.lines().is_empty());
    assert!(task.failure.is_none());
    assert!(task.latest_log.is_none());

    // Pending tasks: start/remove/sort allowed; no elapsed/ETA/size estimation.
    let pending = TaskDto {
        id: "t2".to_owned(),
        state: "pending".to_owned(),
        input_size: 1024,
        progress: TaskProgressDto {
            percent: Some(0.0),
            ..TaskProgressDto::default()
        },
        ..TaskDto::default()
    };
    let task = map_task_dto(&pending, None, None);
    assert_eq!(task.state, QueueTaskState::Pending);
    assert!(task.can_start && task.can_remove && task.can_sort);
    assert!(!task.can_pause && !task.can_stop && !task.can_reset);
    assert_eq!(task.elapsed_text, "");
    assert_eq!(task.remaining_text, "");
    assert_eq!(task.estimate_size_text, "");

    // Error tasks: mapped failure summary + stop/remove/reset allowed.
    let failed = TaskDto {
        id: "t3".to_owned(),
        state: "error".to_owned(),
        failure: Some(TaskFailureDto::StageExit {
            exit_code: Some(1),
            advice: "请检查输入文件".to_owned(),
            key_log: Some("Error opening input".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        }),
        ..TaskDto::default()
    };
    let task = map_task_dto(&failed, None, None);
    assert_eq!(task.state, QueueTaskState::Error);
    assert!(task.can_stop && task.can_remove && task.can_reset && task.can_sort);
    match task.failure {
        Some(QueueFailureUi::StageExit {
            exit_code,
            advice,
            key_log,
            stage_display,
            is_probe,
        }) => {
            assert_eq!(exit_code, Some(1));
            assert_eq!(advice, "请检查输入文件");
            assert_eq!(key_log.as_deref(), Some("Error opening input"));
            assert_eq!(stage_display, "编码");
            assert!(!is_probe);
        }
        other => panic!("StageExit failure must map to QueueFailureUi::StageExit: {other:?}"),
    }
}

#[test]
fn sse_snapshot_replaces_and_task_updates_merge() {
    let mut cache = QueueCache::new();
    let initial = parse_queue_response(&format!(
        "{{\"snapshot\":{}}}",
        snapshot_event(
            &[
                task_json("a", "任务甲", "pending"),
                task_json("b", "任务乙", "running"),
            ],
            2_000
        )
    ))
    .expect("GET /queue envelope must parse");
    cache.apply_snapshot_dto(initial);
    assert_eq!(ids(&cache), vec!["a", "b"]);
    assert!(cache.is_loaded());
    assert_eq!(cache.connection(), QueueConnectionState::Ready);
    assert!(cache.auto_start());
    assert_eq!(cache.concurrency(), 2);
    assert_eq!(cache.task_count(), 2);
    let snapshot = cache.snapshot();
    assert_eq!(snapshot.effective_stats().total, 2);
    assert_eq!(snapshot.effective_stats().pending, 1);
    assert_eq!(snapshot.effective_stats().running, 1);
    assert!(snapshot.tasks[0].parameter_overview.lines().is_empty());

    // `task` updates merge by id and keep the queue order.
    let outcome = cache.apply_sse_event(
        "task",
        &json!({
            "id": "b",
            "name": "改名后的任务",
            "state": "paused",
            "step_display": "编码",
            "executing": true,
            "progress": { "percent": 40.0 },
        })
        .to_string(),
    );
    assert!(outcome.events.is_empty());
    assert!(outcome.resync.is_empty());
    assert_eq!(ids(&cache), vec!["a", "b"]);
    let snapshot = cache.snapshot();
    assert_eq!(snapshot.tasks[1].name, "改名后的任务");
    assert_eq!(snapshot.tasks[1].state, QueueTaskState::Paused);
    assert_eq!(snapshot.tasks[1].progress, 0.4);
    assert_eq!(cache.task_count(), 2);

    // A `task` event for an unknown id appends it to the queue.
    let outcome = cache.apply_sse_event(
        "task",
        &json!({"id": "c", "name": "新任务", "state": "pending"}).to_string(),
    );
    assert!(outcome.resync.is_empty());
    assert_eq!(ids(&cache), vec!["a", "b", "c"]);

    // An older snapshot must not overwrite newer state.
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(&[task_json("old", "旧任务", "pending")], 1_000),
    );
    assert_eq!(ids(&cache), vec!["a", "b", "c"]);

    // A newer snapshot replaces the queue (removed ids disappear).
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[
                task_json("b", "任务乙", "completed"),
                task_json("d", "新任务丁", "pending"),
            ],
            3_000,
        ),
    );
    assert_eq!(ids(&cache), vec!["b", "d"]);
    assert_eq!(cache.snapshot().tasks[0].state, QueueTaskState::Completed);
    assert_eq!(cache.task_count(), 2);
}

#[test]
fn sse_progress_updates_without_refetch() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[json!({
                "id": "a",
                "name": "任务甲",
                "state": "running",
                "progress": {
                    "percent": 10.0,
                    "speed": 1.0,
                    "bitrate": 100.0,
                    "size_bytes": 102400,
                    "elapsed_ms": 1000,
                },
                "step_display": "编码",
                "executing": true,
                "elapsed_ms": 1000,
            })],
            1_000,
        ),
    );
    let before = cache.snapshot();
    assert_eq!(before.tasks[0].progress, 0.1);
    assert_eq!(cache.snapshot().tasks[0].elapsed_text, "1s");

    let outcome = cache.apply_sse_event(
        "progress",
        &json!({
            "id": "a",
            "state": "running",
            "percent": 50.0,
            "speed": 2.0,
            "bitrate": 1200.0,
            "size_bytes": 1048576,
            "elapsed_ms": 5000,
        })
        .to_string(),
    );
    assert!(
        outcome.resync.is_empty(),
        "a progress event must update from the cache and never trigger a refetch"
    );
    assert!(outcome.events.is_empty());
    assert_eq!(ids(&cache), vec!["a"]);
    let snapshot = cache.snapshot();
    let task = &snapshot.tasks[0];
    assert_eq!(task.progress, 0.5);
    assert_eq!(task.speed_text, "200%");
    assert_eq!(task.bitrate_text, "1200 kbps");
    assert_eq!(task.output_size_text, "1 MB");
    assert_eq!(task.elapsed_text, "5s");
    assert_eq!(task.remaining_text, "5s");
    assert_eq!(task.estimate_size_text, "2 MB");
    assert!(cache.is_loaded());
    assert_eq!(cache.last_error(), None);

    // Progress for an unknown task is ignored (no refetch, no panic).
    let outcome = cache.apply_sse_event(
        "progress",
        &json!({"id": "ghost", "percent": 90.0}).to_string(),
    );
    assert!(outcome.resync.is_empty());
    assert!(outcome.events.is_empty());
    assert_eq!(cache.task_count(), 1);
}

fn live_task_json(percent: f64, elapsed_ms: u64) -> Value {
    json!({
        "id": "a",
        "name": "任务甲",
        "state": "running",
        "progress": {
            "percent": percent,
            "speed": 2.0,
            "bitrate": 1200.0,
            "size_bytes": 1_048_576,
            "elapsed_ms": elapsed_ms,
        },
        "step_display": "编码",
        "executing": true,
        "elapsed_ms": elapsed_ms,
    })
}

#[test]
fn stale_snapshots_and_events_do_not_wipe_live_queue_metrics() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(&[live_task_json(50.0, 5_000)], 1_000),
    );
    let live = |cache: &QueueCache| {
        let snapshot = cache.snapshot();
        let task = &snapshot.tasks[0];
        (
            task.progress,
            task.speed_text.clone(),
            task.bitrate_text.clone(),
            task.output_size_text.clone(),
            task.elapsed_text.clone(),
            task.remaining_text.clone(),
            task.estimate_size_text.clone(),
        )
    };
    let expected = (
        0.5_f32,
        "200%".to_owned(),
        "1200 kbps".to_owned(),
        "1 MB".to_owned(),
        "5s".to_owned(),
        "5s".to_owned(),
        "2 MB".to_owned(),
    );
    assert_eq!(live(&cache), expected);

    // A periodic REST snapshot started after the last SSE event still carries
    // the engine summary's stale progress (0%) in its TaskDto. It must not wipe
    // the live progress already received via SSE.
    let start_seq = cache.event_seq();
    let stale_rest = parse_queue_response(&format!(
        "{{\"snapshot\":{}}}",
        snapshot_event(&[live_task_json(0.0, 0)], 2_000)
    ))
    .expect("late queue snapshot");
    cache.apply_snapshot_after_events(stale_rest, start_seq);
    assert_eq!(
        live(&cache),
        expected,
        "stale REST snapshot must keep live percent/效率/大小/码率/时间"
    );

    // The same stale progress can arrive embedded in an SSE snapshot.
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(&[live_task_json(0.0, 0)], 3_000),
    );
    assert_eq!(
        live(&cache),
        expected,
        "stale SSE snapshot must keep live metrics"
    );

    // `task` events are built from the same stale DTO summary.
    cache.apply_sse_event("task", &live_task_json(0.0, 0).to_string());
    assert_eq!(
        live(&cache),
        expected,
        "stale task event must keep live metrics"
    );

    // A progress event that resets its fields to zero (e.g. stage boundary)
    // must not blank the displayed metrics either.
    cache.apply_sse_event(
        "progress",
        &json!({
            "id": "a",
            "state": "running",
            "percent": 0.0,
            "speed": 0.0,
            "bitrate": 0.0,
            "size_bytes": 0,
            "elapsed_ms": 0,
        })
        .to_string(),
    );
    assert_eq!(
        live(&cache),
        expected,
        "zeroed progress event must not blank live metrics"
    );

    // An older task event with nonzero but older values must not replace the
    // newer live speed/bitrate/size either (elapsed_ms is the freshness guard).
    cache.apply_sse_event(
        "task",
        &json!({
            "id": "a",
            "name": "任务甲",
            "state": "running",
            "progress": {
                "percent": 40.0,
                "speed": 5.0,
                "bitrate": 9999.0,
                "size_bytes": 524_288,
                "elapsed_ms": 3_000,
            },
            "step_display": "编码",
            "executing": true,
            "elapsed_ms": 3_000,
        })
        .to_string(),
    );
    assert_eq!(
        live(&cache),
        expected,
        "older nonzero task event must not replace newer live metrics"
    );
}

#[test]
fn queue_progress_resets_only_when_task_returns_to_pending() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(&[live_task_json(50.0, 5_000)], 1_000),
    );
    cache.apply_sse_event(
        "task",
        &json!({
            "id": "a",
            "name": "任务甲",
            "state": "pending",
            "progress": { "percent": 0.0, "speed": 0.0, "bitrate": 0.0, "size_bytes": 0, "elapsed_ms": 0 },
            "step_display": "编码",
            "executing": false,
            "elapsed_ms": 0,
        })
        .to_string(),
    );
    let snapshot = cache.snapshot();
    let task = &snapshot.tasks[0];
    assert_eq!(task.state, QueueTaskState::Pending);
    assert_eq!(task.progress, 0.0);
    assert_eq!(task.speed_text, "");
    assert_eq!(task.bitrate_text, "");
    assert_eq!(task.output_size_text, "");
    assert_eq!(task.elapsed_text, "");
    assert_eq!(task.remaining_text, "");

    // The next run starts from fresh live values, not the previous run's max.
    cache.apply_sse_event(
        "progress",
        &json!({
            "id": "a",
            "state": "running",
            "percent": 10.0,
            "speed": 1.0,
            "bitrate": 100.0,
            "size_bytes": 102_400,
            "elapsed_ms": 1_000,
        })
        .to_string(),
    );
    let snapshot = cache.snapshot();
    let task = &snapshot.tasks[0];
    assert_eq!(task.state, QueueTaskState::Running);
    assert_eq!(task.progress, 0.1);
    assert_eq!(task.speed_text, "100%");
    assert_eq!(task.bitrate_text, "100 kbps");
    assert_eq!(task.elapsed_text, "1s");
}

#[test]
fn snapshot_fetch_overlapping_task_events_keeps_newer_event_state() {
    let mut cache = QueueCache::new();
    cache.apply_snapshot_dto(
        parse_queue_response(&format!(
            "{{\"snapshot\":{}}}",
            snapshot_event(
                &[
                    task_json("a", "任务甲", "pending"),
                    task_json("b", "任务乙", "pending"),
                ],
                1_000
            )
        ))
        .expect("initial queue snapshot"),
    );
    // A periodic GET /queue starts here (before the UI start action).
    let start_seq = cache.event_seq();
    // While that REST fetch is in flight, SSE task/progress events arrive.
    cache.apply_sse_event(
        "task",
        &json!({
            "id": "a",
            "name": "任务甲",
            "state": "running",
            "revision": 1,
            "executing": true,
            "progress": { "percent": 10.0 },
        })
        .to_string(),
    );
    cache.apply_sse_event(
        "progress",
        &json!({"id": "a", "state": "running", "percent": 25.0, "elapsed_ms": 1_000}).to_string(),
    );
    // The older REST snapshot (generated before those events) resolves late.
    let stale_rest = parse_queue_response(&format!(
        "{{\"snapshot\":{}}}",
        snapshot_event(
            &[
                json!({
                    "id": "a",
                    "name": "任务甲",
                    "state": "pending",
                    "revision": 0,
                    "progress": { "percent": 0.0 },
                    "step_display": "编码",
                }),
                json!({
                    "id": "b",
                    "name": "任务乙",
                    "state": "running",
                    "revision": 1,
                    "executing": true,
                    "progress": { "percent": 10.0 },
                    "step_display": "编码",
                }),
            ],
            2_000
        )
    ))
    .expect("late queue snapshot");
    cache.apply_snapshot_after_events(stale_rest, start_seq);
    let snapshot = cache.snapshot();
    let a = snapshot
        .tasks
        .iter()
        .find(|task| task.id == "a")
        .expect("task a");
    assert_eq!(
        a.state,
        QueueTaskState::Running,
        "a late REST snapshot must not revert a task event received while it was in flight"
    );
    assert_eq!(
        a.progress, 0.25,
        "newer SSE progress must survive the late snapshot"
    );
    let b = snapshot
        .tasks
        .iter()
        .find(|task| task.id == "b")
        .expect("task b");
    assert_eq!(
        b.state,
        QueueTaskState::Running,
        "tasks without an in-flight event still take the snapshot state"
    );
    // A task created by an event after the REST fetch started is not dropped.
    let start_seq = cache.event_seq();
    cache.apply_sse_event(
        "task",
        &json!({"id": "c", "name": "新任务", "state": "pending"}).to_string(),
    );
    let stale_rest = parse_queue_response(&format!(
        "{{\"snapshot\":{}}}",
        snapshot_event(
            &[
                task_json("a", "任务甲", "running"),
                task_json("b", "任务乙", "running"),
            ],
            3_000
        )
    ))
    .expect("late queue snapshot");
    cache.apply_snapshot_after_events(stale_rest, start_seq);
    assert_eq!(ids(&cache), vec!["a", "b", "c"]);
}

#[test]
fn sse_log_merges_seq_and_resyncs_after_gap() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[json!({
                "id": "a",
                "name": "任务甲",
                "state": "running",
                "step_display": "编码",
                "executing": true,
                "progress": { "percent": 10.0 },
            })],
            1_000,
        ),
    );
    assert!(cache.subscribe_log("a"));
    // Initial POST /tasks/a/log response sets the seq cursor.
    cache.apply_log_payload(
        "a",
        &entries(&[(1, "第一行", "output"), (2, "第二行", "progress")]),
        3,
    );
    let log = cache.snapshot().logs.get("a").cloned().expect("log exists");
    assert_eq!(log.entries.len(), 2);
    assert_eq!(log.entries[0].text, "第一行");
    assert_eq!(log.entries[1].level, QueueLogLevel::Progress);
    assert_eq!(
        log.entries[1].stage, "编码",
        "log entries derive their stage from the task's current step_display"
    );
    let version = log.version;

    // Contiguous SSE log entry merges and advances the cursor without refetch.
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [{"seq": 3, "time": "00:00:03", "category": "output", "text": "第三行"}],
            "next_seq": 4,
        })
        .to_string(),
    );
    assert!(outcome.resync.is_empty());
    assert!(outcome.events.is_empty());
    let log = cache.snapshot().logs.get("a").cloned().expect("log exists");
    assert_eq!(
        log.entries
            .iter()
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>(),
        vec!["第一行", "第二行", "第三行"]
    );
    assert!(log.version > version, "new entries bump the log version");

    // Duplicate seq is deduplicated (no version bump, content kept).
    let version = log.version;
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [{"seq": 3, "time": "", "category": "output", "text": "重复"}],
            "next_seq": 4,
        })
        .to_string(),
    );
    assert!(outcome.resync.is_empty());
    let log = cache.snapshot().logs.get("a").cloned().expect("log exists");
    assert_eq!(log.entries.len(), 3);
    assert_eq!(log.entries[2].text, "第三行");
    assert_eq!(log.version, version);

    // Gap: expected seq 4 but the event jumps to 7/8 -> merge + after_seq resync
    // from the last contiguous seq (3).
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [
                {"seq": 7, "time": "00:00:07", "category": "output", "text": "第七行"},
                {"seq": 8, "time": "00:00:08", "category": "output", "text": "第八行"},
            ],
            "next_seq": 9,
        })
        .to_string(),
    );
    assert!(
        !outcome.resync.fetch_snapshot,
        "a log gap only refetches the log"
    );
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 3,
        }]
    );
    let log = cache.snapshot().logs.get("a").cloned().expect("log exists");
    assert_eq!(log.entries.len(), 5);

    // GET /tasks/a/log?after_seq=3 fills 4..6 and dedupes the already merged 7/8.
    cache.apply_log_payload(
        "a",
        &entries(&[
            (4, "第四行", "output"),
            (5, "第五行", "output"),
            (6, "第六行", "output"),
            (7, "第七行", "output"),
            (8, "第八行", "output"),
        ]),
        9,
    );
    let log = cache.snapshot().logs.get("a").cloned().expect("log exists");
    assert_eq!(
        log.entries
            .iter()
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>(),
        vec![
            "第一行",
            "第二行",
            "第三行",
            "第四行",
            "第五行",
            "第六行",
            "第七行",
            "第八行"
        ]
    );

    // Log SSE for a task that is not subscribed is ignored.
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "ghost",
            "entries": [{"seq": 1, "time": "", "category": "output", "text": "忽略"}],
            "next_seq": 2,
        })
        .to_string(),
    );
    assert!(outcome.resync.is_empty());
    assert!(!cache.snapshot().logs.contains_key("ghost"));
}

#[test]
fn sse_resync_refetches_queue_and_logs() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[
                task_json("a", "任务甲", "running"),
                task_json("b", "任务乙", "running"),
            ],
            1_000,
        ),
    );
    assert!(cache.subscribe_log("a"));
    assert!(cache.subscribe_log("b"));
    cache.apply_log_payload(
        "a",
        &entries(&[
            (1, "一", "output"),
            (2, "二", "output"),
            (3, "三", "output"),
        ]),
        4,
    );
    cache.apply_log_payload("b", &[], 1);

    let outcome = cache.apply_sse_event("resync", r#"{"reason":"gap"}"#);
    assert!(outcome.resync.fetch_snapshot);
    assert_eq!(
        outcome.resync.log_requests,
        vec![
            LogRefetch {
                task_id: "a".to_owned(),
                after_seq: 3,
            },
            LogRefetch {
                task_id: "b".to_owned(),
                after_seq: 0,
            },
        ]
    );
    assert!(outcome.events.is_empty());

    // The refetched snapshot replaces queue state, keeps open logs for tasks
    // that still exist and prunes removed tasks' logs.
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(&[task_json("a", "任务甲", "completed")], 2_000),
    );
    let snapshot = cache.snapshot();
    assert_eq!(snapshot.tasks.len(), 1);
    assert_eq!(snapshot.tasks[0].state, QueueTaskState::Completed);
    assert!(snapshot.logs.contains_key("a"));
    assert!(!snapshot.logs.contains_key("b"));

    // No open logs -> resync only fetches the queue snapshot.
    cache.clear_log_subscriptions();
    let outcome = cache.apply_sse_event("resync", r#"{"reason":"server_restart"}"#);
    assert!(outcome.resync.fetch_snapshot);
    assert!(outcome.resync.log_requests.is_empty());
}

#[test]
fn failed_log_gap_refetch_keeps_earliest_missing_cursor_across_resyncs() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[json!({
                "id": "a",
                "name": "任务甲",
                "state": "running",
                "step_display": "编码",
                "executing": true,
                "progress": { "percent": 10.0 },
            })],
            1_000,
        ),
    );
    assert!(cache.subscribe_log("a"));
    cache.apply_log_payload(
        "a",
        &entries(&[
            (1, "一", "output"),
            (2, "二", "output"),
            (3, "三", "output"),
        ]),
        4,
    );

    // Gap: expected seq 4, event jumps to 7/8 -> refetch from cursor 3.
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [
                {"seq": 7, "time": "", "category": "output", "text": "七"},
                {"seq": 8, "time": "", "category": "output", "text": "八"},
            ],
            "next_seq": 9,
        })
        .to_string(),
    );
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 3,
        }]
    );

    // Fault injection: GET /tasks/a/log?after_seq=3 fails (the bridge merges
    // nothing). A later resync must still refetch from the earliest missing
    // cursor 3, not from max(last_entry_seq=8, next_seq-1=8)=8.
    let outcome = cache.apply_sse_event("resync", r#"{"reason":"gap"}"#);
    assert!(outcome.resync.fetch_snapshot);
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 3,
        }],
        "a failed gap fill must not advance the resync cursor past the old gap"
    );
    // A second failed attempt + resync still keeps the minimum cursor.
    let outcome = cache.apply_sse_event("resync", r#"{"reason":"server_restart"}"#);
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 3,
        }]
    );
    // A duplicate/retry SSE log event while the gap is pending also retries 3.
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [{"seq": 8, "time": "", "category": "output", "text": "重复"}],
            "next_seq": 9,
        })
        .to_string(),
    );
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 3,
        }]
    );

    // A partial refetch fills 4/5 but not 6: the cursor advances only to the
    // smallest still-missing sequence minus one (4+1=5 -> after_seq=5).
    cache.apply_log_payload(
        "a",
        &entries(&[(4, "四", "output"), (5, "五", "output")]),
        9,
    );
    let outcome = cache.apply_sse_event("resync", r#"{"reason":"gap"}"#);
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 5,
        }],
        "a partial gap fill must keep the cursor at the smallest missing sequence"
    );

    // A complete refetch clears the pending gap; later resyncs resume at the
    // last cached sequence (8).
    cache.apply_log_payload(
        "a",
        &entries(&[
            (6, "六", "output"),
            (7, "七", "output"),
            (8, "八", "output"),
        ]),
        9,
    );
    let outcome = cache.apply_sse_event("resync", r#"{"reason":"gap"}"#);
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 8,
        }]
    );
    let log = cache.snapshot().logs.get("a").cloned().expect("log a");
    assert_eq!(log.entries.len(), 8);
}

#[test]
fn trimmed_log_baseline_never_sticks_at_zero_and_limits_refetch() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[json!({
                "id": "a",
                "name": "任务甲",
                "state": "running",
                "step_display": "编码",
                "executing": true,
                "progress": { "percent": 10.0 },
            })],
            1_000,
        ),
    );
    assert!(cache.subscribe_log("a"));

    // The server already trimmed the old prefix: the initial snapshot's first
    // retained entry is seq 101 (not 1), next_seq = 111.
    let initial: Vec<(u64, String)> = (101..=110).map(|seq| (seq, format!("行 {seq}"))).collect();
    let initial_entries: Vec<LogEntryDto> = initial
        .iter()
        .map(|(seq, text)| log_entry(*seq, text, "output"))
        .collect();
    cache.apply_log_payload("a", &initial_entries, 111);
    assert_eq!(cache.snapshot().logs["a"].entries.len(), 10);

    // Normal incremental SSE events above the trimmed baseline: no refetch at
    // all (the trimmed prefix must not look like a `seq 1` gap).
    for seq in 111..=113 {
        let outcome = cache.apply_sse_event(
            "log",
            &json!({
                "task_id": "a",
                "entries": [{"seq": seq, "time": "", "category": "output", "text": format!("行 {seq}")}],
                "next_seq": seq + 1,
            })
            .to_string(),
        );
        assert!(
            outcome.resync.log_requests.is_empty(),
            "trimmed baseline: seq {seq} must only advance the cursor"
        );
    }

    // A real gap above the baseline refetches from the last contiguous cached
    // seq (113), never from 0.
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [{"seq": 120, "time": "", "category": "output", "text": "行 120"}],
            "next_seq": 121,
        })
        .to_string(),
    );
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 113,
        }]
    );

    // The gap-fill response is also trimmed by the server (first retained entry
    // is now 201): accept the new baseline once and clear the pending cursor.
    cache.apply_log_payload(
        "a",
        &entries(&[(201, "行 201", "output"), (202, "行 202", "output")]),
        203,
    );

    // Multiple later SSE events must not trigger repeated full refetches.
    for seq in 203..=205 {
        let outcome = cache.apply_sse_event(
            "log",
            &json!({
                "task_id": "a",
                "entries": [{"seq": seq, "time": "", "category": "output", "text": format!("行 {seq}")}],
                "next_seq": seq + 1,
            })
            .to_string(),
        );
        assert!(
            outcome.resync.log_requests.is_empty(),
            "trimmed refetch is accepted once; later seq {seq} must not refetch"
        );
    }

    // A later genuine gap uses the last confirmed seq (205), not the old
    // trimmed prefix/baseline.
    let outcome = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [{"seq": 210, "time": "", "category": "output", "text": "行 210"}],
            "next_seq": 211,
        })
        .to_string(),
    );
    assert_eq!(
        outcome.resync.log_requests,
        vec![LogRefetch {
            task_id: "a".to_owned(),
            after_seq: 205,
        }],
        "after a trimmed refetch the cursor continues from the confirmed incremental seq"
    );

    // Same rule when the first retained line arrives directly via SSE (before
    // any snapshot response) and the server trimmed the prefix: the first event
    // sets the baseline, and a later gap does not fall back to cursor 0.
    assert!(cache.subscribe_log("b"));
    let first = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "b",
            "entries": [
                {"seq": 301, "time": "", "category": "output", "text": "行 301"},
                {"seq": 302, "time": "", "category": "output", "text": "行 302"},
            ],
            "next_seq": 303,
        })
        .to_string(),
    );
    assert!(
        first.resync.log_requests.is_empty(),
        "a trimmed first SSE log event is a baseline, not a refetch"
    );
    let gap = cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "b",
            "entries": [{"seq": 310, "time": "", "category": "output", "text": "行 310"}],
            "next_seq": 311,
        })
        .to_string(),
    );
    assert_eq!(
        gap.resync.log_requests,
        vec![LogRefetch {
            task_id: "b".to_owned(),
            after_seq: 302,
        }],
        "after a trimmed first SSE event the gap cursor starts at the retained baseline"
    );
}

#[test]
fn command_to_request_covers_all_queue_ui_commands() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[
                task_json("a", "任务甲", "pending"),
                task_json("b", "任务乙", "pending"),
            ],
            1_000,
        ),
    );
    assert!(cache.subscribe_log("a"));

    // Basic queue actions -> POST /queue/actions {action, ids}.
    for (action, command) in [
        ("start", QueueUiCommand::Start(vec!["a".to_owned()])),
        ("pause", QueueUiCommand::Pause(vec!["a".to_owned()])),
        ("resume", QueueUiCommand::Resume(vec!["a".to_owned()])),
        ("stop", QueueUiCommand::Stop(vec!["a".to_owned()])),
        ("remove", QueueUiCommand::Remove(vec!["a".to_owned()])),
        ("reset", QueueUiCommand::Reset(vec!["a".to_owned()])),
    ] {
        let requests = cache.command_to_request(command);
        assert_eq!(requests.len(), 1, "{action}");
        let request = &requests[0];
        assert_eq!(request.method, "POST", "{action}");
        assert_eq!(request.path, "/api/v1/queue/actions", "{action}");
        assert!(request.csrf, "{action} is a mutation and must carry CSRF");
        assert!(request.if_match.is_none());
        let body = body_json(request);
        assert_eq!(body["action"], action);
        assert_eq!(body["ids"], json!(["a"]));
    }

    // ApplyPreset -> apply_preset action with preset_json.
    let request = &cache.command_to_request(QueueUiCommand::ApplyPreset {
        ids: vec!["a".to_owned()],
        preset_json: "{\"p\":1}".to_owned(),
    })[0];
    assert_eq!(request.path, "/api/v1/queue/actions");
    let body = body_json(request);
    assert_eq!(body["action"], "apply_preset");
    assert_eq!(body["ids"], json!(["a"]));
    assert_eq!(body["preset"]["preset_json"], "{\"p\":1}");
    assert!(body["preset"].get("name").is_none());

    // SetAutoStart -> PATCH /tasks/{id} {task_auto_start}.
    let request = &cache.command_to_request(QueueUiCommand::SetAutoStart {
        id: "a".to_owned(),
        enabled: false,
    })[0];
    assert_eq!(request.method, "PATCH");
    assert_eq!(request.path, "/api/v1/tasks/a");
    assert!(request.csrf);
    assert_eq!(body_json(request), json!({"task_auto_start": false}));

    // Rename -> PATCH /tasks/{id} {name}.
    let request = &cache.command_to_request(QueueUiCommand::Rename {
        id: "a".to_owned(),
        name: "新名称".to_owned(),
    })[0];
    assert_eq!(request.method, "PATCH");
    assert_eq!(request.path, "/api/v1/tasks/a");
    assert_eq!(body_json(request), json!({"name": "新名称"}));

    // Reorder -> PUT /queue/order with the recomputed complete order.
    let request = &cache.command_to_request(QueueUiCommand::Reorder {
        id: "b".to_owned(),
        to_index: 0,
    })[0];
    assert_eq!(request.method, "PUT");
    assert_eq!(request.path, "/api/v1/queue/order");
    assert!(request.csrf);
    assert_eq!(body_json(request), json!({"ids": ["b", "a"]}));
    assert!(
        cache
            .command_to_request(QueueUiCommand::Reorder {
                id: "ghost".to_owned(),
                to_index: 0,
            })
            .is_empty(),
        "reordering an unknown id must not send a partial order"
    );
    let request = &cache.command_to_request(QueueUiCommand::ReorderAll(vec![
        "a".to_owned(),
        "b".to_owned(),
    ]))[0];
    assert_eq!(request.method, "PUT");
    assert_eq!(request.path, "/api/v1/queue/order");
    assert_eq!(body_json(request), json!({"ids": ["a", "b"]}));

    // Legacy AddPresetFiles -> POST /queue/files with preset_json + inputs.
    let request = &cache.command_to_request(QueueUiCommand::AddPresetFiles {
        paths: vec!["/media/a.mp4".to_owned()],
        preset_json: "{\"p\":2}".to_owned(),
    })[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/queue/files");
    assert!(request.csrf);
    let body = body_json(request);
    assert_eq!(body["preset_json"], "{\"p\":2}");
    assert_eq!(body["inputs"], json!(["/media/a.mp4"]));
    assert_eq!(body["allow_auto_start"], true);

    // Log subscribe/unsubscribe/close.
    let request = &cache.command_to_request(QueueUiCommand::RequestLog("a".to_owned()))[0];
    assert_eq!(
        (request.method, request.path.as_str(), request.csrf),
        ("POST", "/api/v1/tasks/a/log", true)
    );
    let request = &cache.command_to_request(QueueUiCommand::CloseLogTask("a".to_owned()))[0];
    assert_eq!(
        (request.method, request.path.as_str(), request.csrf),
        ("DELETE", "/api/v1/tasks/a/log", true)
    );
    let requests = cache.command_to_request(QueueUiCommand::CloseLog);
    assert_eq!(requests.len(), 1);
    assert_eq!(
        (requests[0].method, requests[0].path.as_str()),
        ("DELETE", "/api/v1/tasks/a/log")
    );

    // Direct local file add is not supported on the Web (the UI shows a notice).
    assert!(
        cache
            .command_to_request(QueueUiCommand::AddFiles {
                paths: vec!["/local/a.mp4".to_owned()],
            })
            .is_empty()
    );

    // Bridge-level operations not represented by QueueUiCommand.
    let request = snapshot_request();
    assert_eq!(
        (request.method, request.path.as_str(), request.csrf),
        ("GET", "/api/v1/queue", false)
    );
    let request = reload_settings_request();
    assert_eq!(
        (request.method, request.path.as_str(), request.csrf),
        ("GET", "/api/v1/queue", false)
    );
    let request = recovery_get_request();
    assert_eq!(
        (request.method, request.path.as_str(), request.csrf),
        ("GET", "/api/v1/queue/recovery", false)
    );
    let request = self_recovery_request(true, Some("rev-1"));
    assert_eq!(
        (request.method, request.path.as_str(), request.csrf),
        ("PUT", "/api/v1/queue/recovery", true)
    );
    assert_eq!(request.if_match.as_deref(), Some("rev-1"));
    assert_eq!(body_json(&request), json!({"enabled": true}));
    let request = self_recovery_request(false, None);
    assert!(request.if_match.is_none());
    assert_eq!(body_json(&request), json!({"enabled": false}));
}

#[test]
fn add_preset_files_posts_preset_json_and_paths() {
    let request = QueueBatchAddRequest::new(
        vec!["/media/一.mp4".to_owned(), "/media/二.mkv".to_owned()],
        "{\"preset\":1}".to_owned(),
        QueueBatchOrigin::Prepare,
        true,
    )
    .with_request_id(42);
    let http = add_preset_files_request(&request);
    assert_eq!(http.method, "POST");
    assert_eq!(http.path, "/api/v1/queue/files");
    assert!(http.csrf);
    let body = body_json(&http);
    assert_eq!(body["preset_json"], "{\"preset\":1}");
    assert_eq!(
        body["inputs"],
        json!(["/media/一.mp4", "/media/二.mkv"]),
        "media-root input paths are sent unchanged"
    );
    assert_eq!(body["allow_auto_start"], true);
    assert!(
        body.get("preset").is_none(),
        "the UI request only carries preset_json; never send both preset and preset_json"
    );
    assert_eq!(
        body.get("output_dir"),
        None,
        "QueueBatchAddRequest has no output_dir override"
    );

    let cache = QueueCache::new();
    let requests = cache.command_to_request(QueueUiCommand::AddPresetFiles {
        paths: request.paths.clone(),
        preset_json: request.preset_json.clone(),
    });
    assert_eq!(requests, vec![http]);
}

#[test]
fn log_subscription_refcount_and_after_seq() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(&[task_json("a", "任务甲", "running")], 1_000),
    );
    assert_eq!(cache.active_log_count(), 0);
    assert!(
        cache.subscribe_log("a"),
        "the first reference subscribes on the server"
    );
    assert!(
        !cache.subscribe_log("a"),
        "a second reference reuses the existing subscription"
    );
    assert_eq!(cache.active_log_count(), 1);
    let snapshot = cache.snapshot();
    assert!(
        snapshot.logs.contains_key("a"),
        "an empty placeholder distinguishes loading from no-log"
    );
    assert!(snapshot.logs["a"].entries.is_empty());

    cache.apply_log_payload(
        "a",
        &entries(&[
            (1, "一", "output"),
            (2, "二", "output"),
            (3, "三", "output"),
        ]),
        4,
    );
    let states = cache.open_log_states();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].task_id, "a");
    assert_eq!(states[0].last_entry_seq, 3);
    assert_eq!(states[0].next_seq, 4);
    assert_eq!(states[0].after_seq(), 3);

    // A live SSE entry advances next_seq; the resync after_seq then resumes
    // from the last seen seq.
    cache.apply_sse_event(
        "log",
        &json!({
            "task_id": "a",
            "entries": [{"seq": 4, "time": "", "category": "output", "text": "四"}],
            "next_seq": 5,
        })
        .to_string(),
    );
    let states = cache.open_log_states();
    assert_eq!(states[0].last_entry_seq, 4);
    assert_eq!(states[0].next_seq, 5);
    assert_eq!(states[0].after_seq(), 4);

    // Releasing one reference keeps the log; the last release unsubscribes.
    assert!(!cache.unsubscribe_log("a"));
    assert!(cache.snapshot().logs.contains_key("a"));
    assert!(cache.unsubscribe_log("a"));
    assert!(!cache.snapshot().logs.contains_key("a"));
    assert!(cache.open_log_states().is_empty());
    assert!(!cache.unsubscribe_log("a"), "extra releases are no-ops");

    // Closing the whole log window returns every still-open task id.
    assert!(cache.subscribe_log("b"));
    cache.apply_log_payload("b", &[], 1);
    assert_eq!(cache.close_all_logs(), vec!["b".to_owned()]);
    assert!(cache.open_log_states().is_empty());
    assert!(!cache.snapshot().logs.contains_key("b"));
}

#[test]
fn task_failed_event_maps_to_error_dialog_fields() {
    let mut cache = QueueCache::new();
    let outcome = cache.apply_sse_event(
        "task_failed",
        &json!({
            "id": "t1",
            "name": "样例.mp4",
            "title": "编码失败（退出码 1）",
            "exit_code": 1,
            "key_log": "Error opening input file",
            "suggestions": ["请检查输入文件是否存在", "请确认编码器可用"],
            "suppress_key": "task_failed.test",
        })
        .to_string(),
    );
    assert_eq!(outcome.events.len(), 1);
    match &outcome.events[0] {
        AppUiEvent::ShowErrorDialog {
            title,
            message,
            task_id,
        } => {
            assert_eq!(task_id.as_deref(), Some("t1"));
            assert!(
                title.contains("编码失败（退出码 1）"),
                "title must keep the server failure title: {title}"
            );
            assert!(
                title.contains("样例.mp4"),
                "title must identify the failed task: {title}"
            );
            assert!(
                message.contains("退出码：1"),
                "message must show the exit code: {message}"
            );
            assert!(
                message.contains("关键日志：Error opening input file"),
                "message must show the key log: {message}"
            );
            assert!(
                message.contains("请检查输入文件是否存在") && message.contains("请确认编码器可用"),
                "message must list every suggestion: {message}"
            );
        }
        other => panic!("task_failed must map to an error dialog, got {other:?}"),
    }
    assert!(outcome.resync.is_empty());

    // Without optional fields the dialog is still readable (never empty).
    let minimal = cache.apply_sse_event(
        "task_failed",
        &json!({"id": "t2", "name": "", "title": "任务失败", "suggestions": []}).to_string(),
    );
    match &minimal.events[0] {
        AppUiEvent::ShowErrorDialog {
            title,
            message,
            task_id,
        } => {
            assert_eq!(title, "任务失败");
            assert!(!message.trim().is_empty());
            assert_eq!(task_id.as_deref(), Some("t2"));
        }
        other => panic!("task_failed must map to an error dialog, got {other:?}"),
    }

    // `notice` -> notification with the matching level; `error` -> error dialog.
    let notice = cache.apply_sse_event(
        "notice",
        &json!({"level": "warning", "text": "磁盘空间不足"}).to_string(),
    );
    assert!(matches!(
        &notice.events[0],
        AppUiEvent::Notice {
            level: UiNoticeLevel::Warning,
            text,
        } if text == "磁盘空间不足"
    ));
    let error = cache.apply_sse_event(
        "error",
        &json!({"title": "队列错误", "text": "详情"}).to_string(),
    );
    assert!(matches!(
        &error.events[0],
        AppUiEvent::ShowErrorDialog { title, message, task_id }
            if title == "队列错误" && message == "详情" && task_id.is_none()
    ));

    // Unknown and malformed events are ignored without panic.
    let unknown = cache.apply_sse_event("mystery", "{}");
    assert!(unknown.events.is_empty() && unknown.resync.is_empty());
    let malformed = cache.apply_sse_event("task", "not json");
    assert!(malformed.events.is_empty() && malformed.resync.is_empty());
}

#[test]
fn batch_results_correlate_with_request_id_and_buffer_early_events() {
    let mut cache = QueueCache::new();
    let pending = PendingBatch {
        sink: BatchSink::Ui {
            request_id: 42,
            origin: QueueBatchOrigin::Prepare,
        },
        check_missing: true,
        first_input: "/media/missing.mp4".to_owned(),
    };
    // HTTP 202 registers the server request id; no result yet.
    assert!(cache.register_batch_response(7, pending).is_empty());
    let outcome = cache.apply_sse_event(
        "batch",
        &json!({
            "request_id": 7,
            "added": 0,
            "failures": [{"input": "/media/missing.mp4", "message": "找不到文件"}],
        })
        .to_string(),
    );
    assert_eq!(
        outcome.events,
        vec![AppUiEvent::QueueBatchAddFinished {
            request_id: 42,
            origin: QueueBatchOrigin::Prepare,
            outcome: QueueBatchAddOutcome::MissingFile {
                path: "/media/missing.mp4".to_owned(),
            },
        }]
    );

    // The SSE event can beat the HTTP 202: buffer it, then deliver on response.
    let early = cache.apply_sse_event(
        "batch",
        &json!({"request_id": 9, "added": 2, "failures": []}).to_string(),
    );
    assert!(early.events.is_empty());
    let events = cache.register_batch_response(
        9,
        PendingBatch {
            sink: BatchSink::Ui {
                request_id: 43,
                origin: QueueBatchOrigin::Queue,
            },
            check_missing: false,
            first_input: String::new(),
        },
    );
    assert_eq!(
        events,
        vec![AppUiEvent::QueueBatchAddFinished {
            request_id: 43,
            origin: QueueBatchOrigin::Queue,
            outcome: QueueBatchAddOutcome::Added { count: 2 },
        }]
    );

    // Legacy/direct batch (no UI pending) surfaces a notice instead.
    assert!(
        cache
            .register_batch_response(
                11,
                PendingBatch {
                    sink: BatchSink::Direct,
                    check_missing: false,
                    first_input: "/media/x.mp4".to_owned(),
                },
            )
            .is_empty()
    );
    let outcome = cache.apply_sse_event(
        "batch",
        &json!({
            "request_id": 11,
            "added": 0,
            "failures": [{"input": "/media/x.mp4", "message": "预设无效"}],
        })
        .to_string(),
    );
    assert!(matches!(
        &outcome.events[0],
        AppUiEvent::Notice {
            level: UiNoticeLevel::Warning,
            text,
        } if text.contains("加入编码队列失败") && text.contains("预设无效")
    ));

    // HTTP-level batch failures map through the same UI outcome/notice paths.
    let ui_events = batch_failure_events(
        &BatchSink::Ui {
            request_id: 44,
            origin: QueueBatchOrigin::Prepare,
        },
        "HTTP 400 invalid_path: 路径不存在",
        Some("/media/x.mp4"),
    );
    assert_eq!(
        ui_events,
        vec![AppUiEvent::QueueBatchAddFinished {
            request_id: 44,
            origin: QueueBatchOrigin::Prepare,
            outcome: QueueBatchAddOutcome::Failed {
                message: "HTTP 400 invalid_path: 路径不存在".to_owned(),
            },
        }]
    );
    let direct_events = batch_failure_events(&BatchSink::Direct, "网络错误", Some("/media/x.mp4"));
    assert!(matches!(
        &direct_events[0],
        AppUiEvent::Notice {
            level: UiNoticeLevel::Warning,
            text,
        } if text.contains("加入编码队列失败")
            && text.contains("/media/x.mp4")
            && text.contains("网络错误")
    ));
}

#[test]
fn task_detail_populates_overview_command_line_and_presets() {
    let mut cache = QueueCache::new();
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[
                task_json("a", "任务甲", "pending"),
                task_json("b", "任务乙", "pending"),
            ],
            1_000,
        ),
    );
    assert!(cache.begin_task_detail("a"));
    assert!(
        !cache.begin_task_detail("a"),
        "an in-flight detail fetch is deduplicated"
    );
    let (_, preset) = builtin_presets()
        .into_iter()
        .find(|(name, _)| name.contains("SVT-AV1"))
        .expect("a builtin SVT-AV1 preset");
    cache.apply_task_detail(TaskDetailDto {
        task: TaskDto {
            id: "a".to_owned(),
            name: "任务甲".to_owned(),
            input: "/media/a.mp4".to_owned(),
            output: "/media/a.out.mkv".to_owned(),
            state: "pending".to_owned(),
            ..TaskDto::default()
        },
        preset: Some(preset),
        steps: Vec::new(),
    });
    let snapshot = cache.snapshot();
    let task = &snapshot.tasks[0];
    assert!(
        !task.parameter_overview.lines().is_empty() || !task.parameter_overview.fallback.is_empty(),
        "GET /tasks/{{id}} preset must produce a local overview document"
    );
    assert!(
        !task.command_line.trim().is_empty(),
        "GET /tasks/{{id}} preset must produce a local command preview"
    );
    assert!(
        snapshot.presets.contains_key("a"),
        "the presets map is backfilled for queue helpers"
    );
    assert!(
        serde_json::from_str::<ffmpegfreeui_rs_core::preset::PresetV6>(&snapshot.presets["a"])
            .is_ok(),
        "snapshot.presets stores the serialized PresetV6 JSON"
    );
    assert!(
        !cache.begin_task_detail("a"),
        "a fetched task is not fetched again"
    );

    // Step commands from the detail become the actual command line snapshot.
    assert!(cache.begin_task_detail("b"));
    cache.apply_task_detail(TaskDetailDto {
        task: TaskDto {
            id: "b".to_owned(),
            name: "任务乙".to_owned(),
            input: "/media/b.mp4".to_owned(),
            output: "/media/b.out.mkv".to_owned(),
            state: "running".to_owned(),
            ..TaskDto::default()
        },
        preset: None,
        steps: vec![TaskStepDto {
            index: 0,
            display: "编码".to_owned(),
            state: "running".to_owned(),
            command: "ffmpeg -i /media/b.mp4 /media/b.out.mkv".to_owned(),
        }],
    });
    let snapshot = cache.snapshot();
    let task_b = snapshot
        .tasks
        .iter()
        .find(|task| task.id == "b")
        .expect("task b");
    assert_eq!(
        task_b.command_line,
        "ffmpeg -i /media/b.mp4 /media/b.out.mkv"
    );

    // Cancelling a pending detail fetch (e.g. HTTP failure) allows a retry.
    // Task a stays present across a newer snapshot, so its cached detail and
    // preset survive the snapshot replacement.
    cache.apply_sse_event(
        "snapshot",
        &snapshot_event(
            &[
                task_json("a", "任务甲", "pending"),
                task_json("b", "任务乙", "running"),
                task_json("c", "任务丙", "pending"),
            ],
            2_000,
        ),
    );
    assert!(cache.snapshot().presets.contains_key("a"));
    assert!(cache.begin_task_detail("c"));
    cache.cancel_task_detail("c");
    assert!(cache.begin_task_detail("c"));
    cache.cancel_task_detail("c");
}

#[test]
fn perf_counters_hidden_on_web() {
    assert!(
        !performance_counters_visible(true, true),
        "Web must always hide the performance counter row"
    );
    assert!(!performance_counters_visible(false, true));
    assert!(
        performance_counters_visible(true, false),
        "native keeps honoring queue.log_performance"
    );
    assert!(!performance_counters_visible(false, false));
}
