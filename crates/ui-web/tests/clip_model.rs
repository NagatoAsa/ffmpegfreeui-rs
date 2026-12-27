//! pure-model tests for crop clip preview and prepare batch requests.
//!
//! The browser fetch transport is thin; the request construction, pending/ready/
//! error/stale state machine, cache-key normalisation and cancellation live in
//! `ui_web::core::preview` and are exercised natively here.

use ffmpegfreeui_rs_ui::events::{AppUiEvent, QueueBatchAddOutcome, QueueBatchOrigin};
use ffmpegfreeui_rs_ui::pages::queue::QueueBatchAddRequest;
use ffmpegfreeui_rs_ui_web::core::preview::{
    ClipBegin, ClipKey, ClipModel, ClipPoll, clip_preview_request, normalize_clip_timestamp,
};
use ffmpegfreeui_rs_ui_web::core::queue::{
    BatchSink, PendingBatch, QueueCache, add_preset_files_request,
};
use serde_json::{Value, json};

fn body_json(request: &ffmpegfreeui_rs_ui_web::core::queue::HttpRequest) -> Value {
    serde_json::from_str(request.body.as_deref().unwrap_or("null")).expect("JSON body")
}

#[test]
fn clip_request_uses_media_path_and_timestamp() {
    // 空/默认 → 10 秒；固定选项映射到秒；自定义值 trim 后原样保留（与桌面/服务端一致）。
    assert_eq!(normalize_clip_timestamp(""), "10");
    assert_eq!(normalize_clip_timestamp("（默认第 10 秒）"), "10");
    assert_eq!(normalize_clip_timestamp("第一帧"), "0");
    assert_eq!(normalize_clip_timestamp("1 分钟"), "60");
    assert_eq!(normalize_clip_timestamp("10 分钟"), "600");
    assert_eq!(normalize_clip_timestamp(" 00:00:07.5 "), "00:00:07.5");

    let request = clip_preview_request("/media/in/示例 视频.mp4", "");
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/presets/clip-preview");
    assert!(
        request.csrf,
        "clip-preview is a mutating POST and needs CSRF"
    );
    assert_eq!(
        body_json(&request),
        json!({
            "input_path": "/media/in/示例 视频.mp4",
            "timestamp": "10",
        })
    );

    let request = clip_preview_request("/media/in/first.mp4", "第一帧");
    assert_eq!(
        body_json(&request),
        json!({
            "input_path": "/media/in/first.mp4",
            "timestamp": "0",
        })
    );
    let request = clip_preview_request("/media/in/custom.mkv", " 00:00:07.5 ");
    assert_eq!(body_json(&request)["timestamp"], "00:00:07.5");
}

#[test]
fn clip_pending_ready_error_stale_state() {
    let mut model = ClipModel::new();

    // Pending → Ready.
    let begin: ClipBegin = model.begin("/media/a.mp4", "");
    let fetch = begin.start.expect("first request must start a fetch");
    assert_eq!(fetch.key, ClipKey::new("/media/a.mp4", "10"));
    assert_eq!(model.poll(begin.call_id), ClipPoll::Pending);
    model.complete(fetch.fetch_id, Ok(vec![1, 2, 3]));
    assert_eq!(model.poll(begin.call_id), ClipPoll::Ready(vec![1, 2, 3]));

    // Pending → Error; a failed result is not cached (retrying starts a new fetch).
    let begin = model.begin("/media/b.mp4", "5");
    let fetch = begin.start.expect("new key starts a fetch");
    assert_eq!(model.poll(begin.call_id), ClipPoll::Pending);
    model.complete(
        fetch.fetch_id,
        Err("HTTP 503 service_unavailable: 无法启动 ffmpeg".to_owned()),
    );
    assert_eq!(
        model.poll(begin.call_id),
        ClipPoll::Error("HTTP 503 service_unavailable: 无法启动 ffmpeg".to_owned())
    );
    let retry = model.begin("/media/b.mp4", "5");
    assert!(
        retry.start.is_some(),
        "a failed clip preview must not be cached as a ready image"
    );

    // Stale result: starting another key supersedes the in-flight fetch; the late
    // completion of the old fetch must be ignored (never applied/cached).
    let stale = model.begin("/media/c.mp4", "1");
    let stale_fetch = stale.start.expect("c starts a fetch");
    let current = model.begin("/media/d.mp4", "1");
    let current_fetch = current.start.expect("d supersedes c");
    assert_ne!(stale_fetch.fetch_id, current_fetch.fetch_id);
    model.complete(stale_fetch.fetch_id, Ok(vec![9, 9, 9]));
    assert_eq!(
        model.poll(stale.call_id),
        ClipPoll::Pending,
        "stale fetch results must be dropped"
    );
    model.complete(current_fetch.fetch_id, Ok(vec![4, 5]));
    assert_eq!(model.poll(current.call_id), ClipPoll::Ready(vec![4, 5]));
    let stale_again = model.begin("/media/c.mp4", "1");
    assert!(
        stale_again.start.is_some(),
        "the stale result must not have populated the cache"
    );
}

#[test]
fn clip_cache_key_and_cancel() {
    let mut model = ClipModel::new();

    // Cache key is (media path, normalised timestamp); empty and "10" share a key.
    let first = model.begin("/media/a.mp4", "");
    let fetch = first.start.expect("first fetch");
    assert_eq!(fetch.key, ClipKey::new("/media/a.mp4", "10"));
    let same = model.begin("/media/a.mp4", "10");
    assert!(
        same.start.is_none(),
        "same normalized key shares the in-flight fetch (no duplicate request)"
    );
    model.complete(fetch.fetch_id, Ok(vec![7, 8]));
    assert_eq!(model.poll(first.call_id), ClipPoll::Ready(vec![7, 8]));
    assert_eq!(model.poll(same.call_id), ClipPoll::Ready(vec![7, 8]));

    // Cached key resolves from cache without starting another fetch.
    let cached = model.begin("/media/a.mp4", "10");
    assert!(cached.start.is_none(), "cached key must not refetch");
    assert_eq!(model.poll(cached.call_id), ClipPoll::Ready(vec![7, 8]));

    // Different timestamp or input is a different key → new fetch.
    let other_time = model.begin("/media/a.mp4", "60");
    let other_time_fetch = other_time.start.expect("different timestamp fetches");
    assert_ne!(other_time_fetch.key, ClipKey::new("/media/a.mp4", "10"));
    let other_input = model.begin("/media/b.mp4", "10");
    let other_input_fetch = other_input.start.expect("different input fetches");
    assert_ne!(other_input_fetch.key, other_time_fetch.key);

    // Cancel the only waiter: the fetch is abandoned, late result is ignored and
    // not cached; a later request starts a fresh fetch.
    let pending = model.begin("/media/e.mp4", "3");
    let pending_fetch = pending.start.expect("e starts a fetch");
    model.cancel(pending.call_id);
    model.complete(pending_fetch.fetch_id, Ok(vec![5, 5]));
    assert_eq!(
        model.poll(pending.call_id),
        ClipPoll::Pending,
        "cancelled requests never deliver a stale result"
    );
    let retry = model.begin("/media/e.mp4", "3");
    assert!(
        retry.start.is_some(),
        "a cancelled pending fetch must not populate the cache"
    );

    // Cancelling one of two waiters on the same fetch keeps the shared fetch alive
    // for the remaining waiter.
    let shared_a = model.begin("/media/f.mp4", "");
    let shared_fetch = shared_a.start.expect("f starts a fetch");
    let shared_b = model.begin("/media/f.mp4", "10");
    assert!(
        shared_b.start.is_none(),
        "same key attaches to the same fetch"
    );
    model.cancel(shared_a.call_id);
    model.complete(shared_fetch.fetch_id, Ok(vec![6]));
    assert_eq!(
        model.poll(shared_a.call_id),
        ClipPoll::Pending,
        "cancelled waiter is ignored"
    );
    assert_eq!(model.poll(shared_b.call_id), ClipPoll::Ready(vec![6]));
}

#[test]
fn queue_files_request_uses_preset_name_or_json_and_allow_auto_start() {
    // Saved preset: sends only `preset` (name) and the batch-level allow_auto_start.
    let saved = QueueBatchAddRequest::new(
        vec!["/media/一.mp4".to_owned()],
        "{\"preset\":1}".to_owned(),
        QueueBatchOrigin::Prepare,
        true,
    )
    .with_request_id(7)
    .with_preset_name("我的预设")
    .with_allow_auto_start(false);
    let http = add_preset_files_request(&saved);
    assert_eq!(http.method, "POST");
    assert_eq!(http.path, "/api/v1/queue/files");
    let body = body_json(&http);
    assert_eq!(body["preset"], "我的预设");
    assert_eq!(body["allow_auto_start"], false);
    assert_eq!(body["inputs"], json!(["/media/一.mp4"]));
    assert!(
        body.get("preset_json").is_none(),
        "preset name and preset_json are mutually exclusive on the server"
    );

    // Unsaved/new preset: sends only `preset_json`, still never saves server-side.
    let unsaved = QueueBatchAddRequest::new(
        vec!["/media/二.mkv".to_owned()],
        "{\"preset\":2}".to_owned(),
        QueueBatchOrigin::Prepare,
        true,
    )
    .with_allow_auto_start(true);
    let http = add_preset_files_request(&unsaved);
    let body = body_json(&http);
    assert_eq!(body["preset_json"], "{\"preset\":2}");
    assert!(body.get("preset").is_none());
    assert_eq!(body["allow_auto_start"], true);
}

#[test]
fn batch_failures_show_each_failure_detail() {
    // Server batch SSE with multiple per-input failures → the UI Failed outcome
    // keeps every input/reason so the prepare page can show success/failure details.
    let mut cache = QueueCache::new();
    let pending = PendingBatch {
        sink: BatchSink::Ui {
            request_id: 88,
            origin: QueueBatchOrigin::Prepare,
        },
        check_missing: true,
        first_input: "/media/a.mp4".to_owned(),
    };
    assert!(cache.register_batch_response(501, pending).is_empty());
    let outcome = cache.apply_sse_event(
        "batch",
        &json!({
            "request_id": 501,
            "added": 0,
            "failures": [
                {"input": "/media/a.mp4", "message": "预设无效"},
                {"input": "/media/b.mp4", "message": "路径不在允许的媒体根内：/media/escape.mp4"},
            ],
        })
        .to_string(),
    );
    match &outcome.events[0] {
        AppUiEvent::QueueBatchAddFinished {
            request_id,
            origin,
            outcome: QueueBatchAddOutcome::Failed { message },
        } => {
            assert_eq!(*request_id, 88);
            assert_eq!(*origin, QueueBatchOrigin::Prepare);
            assert!(message.contains("/media/a.mp4：预设无效"), "{message}");
            assert!(
                message.contains("/media/b.mp4：路径不在允许的媒体根内：/media/escape.mp4"),
                "{message}"
            );
        }
        other => panic!("expected a Failed batch outcome, got {other:?}"),
    }

    // Server-side validation rejection (HTTP 400) is surfaced as a Chinese Failed
    // outcome carrying the server message (never a silent failure).
    let http_events = ffmpegfreeui_rs_ui_web::core::queue::batch_failure_events(
        &BatchSink::Ui {
            request_id: 89,
            origin: QueueBatchOrigin::Prepare,
        },
        "HTTP 400 path_outside_root: 路径不在允许的媒体根内：/media/escape.mp4",
        Some("/media/escape.mp4"),
    );
    match &http_events[0] {
        AppUiEvent::QueueBatchAddFinished {
            outcome: QueueBatchAddOutcome::Failed { message },
            ..
        } => {
            assert!(message.contains("path_outside_root"), "{message}");
            assert!(message.contains("路径不在允许的媒体根内"), "{message}");
        }
        other => panic!("expected a Failed batch outcome, got {other:?}"),
    }
}
