//! pure browser-model tests (native, no wasm): download target URL and
//! filename, copy failure notice, dirty-guard toggling and the absence of any
//! "don't show again" suppress write from Web notices/error dialogs.

use std::sync::Mutex;

use ffmpegfreeui_rs_ui::events::AppUiEvent;
use ffmpegfreeui_rs_ui::remote::browser::{
    BrowserOps, CopyFeedback, CopyProgress, CopyRequest, DownloadTarget, FileInputData,
    copy_failure_notice, download_failure_notice, download_targets_with, download_task_log_with,
    download_with, media_download_target, set_dirty_guard_with, task_log_export_target,
};
use ffmpegfreeui_rs_ui_web::core::browser::{DirtyGuardSwitch, fallback_copy_element};
use ffmpegfreeui_rs_ui_web::core::queue::QueueCache;
use serde_json::json;

#[derive(Default)]
struct RecordingOps {
    downloads: Mutex<Vec<DownloadTarget>>,
    copies: Mutex<Vec<String>>,
    guards: Mutex<Vec<bool>>,
    copy_succeeds: bool,
}

impl RecordingOps {
    fn downloads(&self) -> Vec<DownloadTarget> {
        self.downloads.lock().unwrap().clone()
    }

    fn copies(&self) -> Vec<String> {
        self.copies.lock().unwrap().clone()
    }

    fn guards(&self) -> Vec<bool> {
        self.guards.lock().unwrap().clone()
    }
}

impl BrowserOps for RecordingOps {
    fn download(&self, url: &str, filename: &str) {
        self.downloads.lock().unwrap().push(DownloadTarget {
            url: url.to_owned(),
            filename: filename.to_owned(),
        });
    }

    fn copy_text(&self, text: &str) -> bool {
        self.copies.lock().unwrap().push(text.to_owned());
        self.copy_succeeds
    }

    fn set_dirty_guard(&self, enabled: bool) {
        self.guards.lock().unwrap().push(enabled);
    }

    fn open_file_input(&self, _accept: &str, _callback_id: u64) {}

    fn poll_file_input(&self, _callback_id: u64) -> Option<Result<FileInputData, String>> {
        None
    }
}

#[test]
fn download_uses_expected_url_and_filename() {
    let log = task_log_export_target("abc");
    assert_eq!(log.url, "/api/v1/tasks/abc/log/export");
    assert_eq!(log.filename, "task-abc-log.txt");

    // `/api/v1/media?path=` carries the percent-encoded absolute media path
    // (unreserved bytes are kept; slashes/spaces are encoded) and uses the
    // output file name for the browser save dialog.
    let media = media_download_target("/media/out/clip 1.mp4");
    assert_eq!(
        media.url,
        "/api/v1/media?path=%2Fmedia%2Fout%2Fclip%201.mp4"
    );
    assert_eq!(media.filename, "clip 1.mp4");
    let unicode = media_download_target("/media/媒体/a.mkv");
    assert_eq!(
        unicode.url,
        "/api/v1/media?path=%2Fmedia%2F%E5%AA%92%E4%BD%93%2Fa.mkv"
    );
    assert_eq!(unicode.filename, "a.mkv");

    let ops = RecordingOps::default();
    download_task_log_with(&ops, "abc").unwrap();
    download_with(&ops, &media).unwrap();
    assert_eq!(ops.downloads(), vec![log.clone(), media.clone()]);

    let targets = vec![log, media];
    assert_eq!(download_targets_with(&ops, &targets), 2);
    assert_eq!(ops.downloads().len(), 4);
}

#[test]
fn copy_failure_surfaces_notice() {
    let ctx = egui::Context::default();
    let failing = RecordingOps::default();
    let mut feedback = CopyFeedback::default();
    let progress = feedback.begin_with(&ctx, Some(&failing), "ffmpeg -i a");
    assert_eq!(
        progress,
        CopyProgress::Done(Err("复制失败".to_owned())),
        "copy failure must produce a visible notice"
    );
    assert!(!feedback.is_pending());
    assert_eq!(copy_failure_notice(""), "复制失败");
    assert_eq!(copy_failure_notice("权限被拒绝"), "复制失败：权限被拒绝");
    assert_eq!(download_failure_notice("网络错误"), "下载失败：网络错误");
    assert_eq!(failing.copies(), vec!["ffmpeg -i a".to_owned()]);

    // A successful browser copy does not produce a failure notice.
    let ok = RecordingOps {
        copy_succeeds: true,
        ..Default::default()
    };
    assert_eq!(
        feedback.begin_with(&ctx, Some(&ok), "文本"),
        CopyProgress::Done(Ok(()))
    );

    // Without BrowserOps (native/tests) the shared helper keeps the egui copy
    // fallback so native behavior is unchanged.
    let mut fallback = CopyFeedback::default();
    let output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(200.0, 100.0),
            )),
            ..egui::RawInput::default()
        },
        |ui| {
            assert_eq!(
                fallback.begin_with(ui.ctx(), None, "回退"),
                CopyProgress::Done(Ok(()))
            );
        },
    );
    let copied = output.platform_output.commands.iter().any(|command| {
        matches!(
            command,
            egui::OutputCommand::CopyText(text) if text == "回退"
        )
    });
    output.drop_without_applying_deltas();
    assert!(copied, "native fallback must use egui CopyText");
}

/// Fake browser ops whose clipboard write settles asynchronously (like the
/// secure-context `navigator.clipboard.writeText` promise).
#[derive(Default)]
struct AsyncOps {
    pages: Mutex<Vec<String>>,
    ready: Mutex<Option<(u64, Result<(), String>)>>,
}

impl AsyncOps {
    const TICKET: u64 = 7;

    fn complete(&self, result: Result<(), String>) {
        *self.ready.lock().unwrap() = Some((Self::TICKET, result));
    }

    fn pages(&self) -> Vec<String> {
        self.pages.lock().unwrap().clone()
    }
}

impl BrowserOps for AsyncOps {
    fn download(&self, _url: &str, _filename: &str) {}

    fn copy_text(&self, _text: &str) -> bool {
        true
    }

    fn begin_copy(&self, text: &str) -> CopyRequest {
        self.pages.lock().unwrap().push(text.to_owned());
        CopyRequest::Pending(Self::TICKET)
    }

    fn poll_copy_result(&self, ticket: u64) -> Option<Result<(), String>> {
        if ticket != Self::TICKET {
            return None;
        }
        self.ready.lock().unwrap().take().map(|(seen, result)| {
            assert_eq!(seen, Self::TICKET);
            result
        })
    }

    fn set_dirty_guard(&self, _enabled: bool) {}

    fn open_file_input(&self, _accept: &str, _callback_id: u64) {}

    fn poll_file_input(&self, _callback_id: u64) -> Option<Result<FileInputData, String>> {
        None
    }
}

#[test]
fn async_clipboard_reports_success_only_after_confirmation_and_failure_only_failure() {
    let ctx = egui::Context::default();

    // A rejected secure-context clipboard promise: while pending there is no
    // success/failure feedback; settling with Err yields only the failure notice.
    let ops = AsyncOps::default();
    let mut feedback = CopyFeedback::default();
    assert_eq!(
        feedback.begin_with(&ctx, Some(&ops), "多行\n文本"),
        CopyProgress::Pending,
        "an async clipboard write must not report success optimistically"
    );
    assert!(feedback.is_pending());
    assert_eq!(
        feedback.poll_with(Some(&ops)),
        CopyProgress::Pending,
        "no feedback before the promise settles"
    );
    ops.complete(Err("复制失败：剪贴板不可用".to_owned()));
    assert_eq!(
        feedback.poll_with(Some(&ops)),
        CopyProgress::Done(Err("复制失败：剪贴板不可用".to_owned())),
        "failure settles as failure only"
    );
    assert!(!feedback.is_pending());
    assert_eq!(
        feedback.poll_with(Some(&ops)),
        CopyProgress::Pending,
        "a settled request is consumed once"
    );
    assert_eq!(ops.pages(), vec!["多行\n文本".to_owned()]);

    // A resolved promise reports success only when polled after settling.
    let ops = AsyncOps::default();
    let mut feedback = CopyFeedback::default();
    assert_eq!(
        feedback.begin_with(&ctx, Some(&ops), "文本"),
        CopyProgress::Pending
    );
    assert_eq!(
        feedback.poll_with(Some(&ops)),
        CopyProgress::Pending,
        "no success notice before the promise resolves"
    );
    ops.complete(Ok(()));
    assert_eq!(
        feedback.poll_with(Some(&ops)),
        CopyProgress::Done(Ok(())),
        "success is reported only after confirmation"
    );
    assert!(!feedback.is_pending());
}

#[test]
fn fallback_copy_uses_textarea_and_preserves_multiline_paths() {
    // The non-secure fallback must copy multi-line paths / command lines / logs
    // verbatim; `<input type=text>` would strip every newline while still
    // reporting success.
    let text = "/media/out/a.mp4\n/media/in/a.mkv\nffmpeg -i in \\\n -c:v libx264";
    let element = fallback_copy_element(text);
    assert_eq!(element.tag, "textarea");
    assert_eq!(element.value, text);
    assert_eq!(element.value.matches('\n').count(), 3);
}

#[test]
fn dirty_guard_toggle() {
    let ops = RecordingOps::default();
    let mut last: Option<bool> = None;
    assert!(set_dirty_guard_with(&ops, &mut last, true));
    assert!(!set_dirty_guard_with(&ops, &mut last, true));
    assert!(set_dirty_guard_with(&ops, &mut last, false));
    assert!(!set_dirty_guard_with(&ops, &mut last, false));
    assert_eq!(ops.guards(), vec![true, false]);
    assert_eq!(last, Some(false));

    // The DOM adapter's pure switch follows the same transition semantics.
    let mut switch = DirtyGuardSwitch::default();
    assert_eq!(switch.set(true), Some(true));
    assert_eq!(switch.set(true), None);
    assert_eq!(switch.set(false), Some(false));
    assert_eq!(switch.set(false), None);
}

#[test]
fn web_notice_ignores_server_suppress_key() {
    let mut cache = QueueCache::new();
    let outcome = cache.apply_sse_event(
        "notice",
        &json!({
            "level": "info",
            "text": "提示",
            "key": "notice.demo",
        })
        .to_string(),
    );
    match &outcome.events[0] {
        AppUiEvent::Notice { text, .. } => assert_eq!(text, "提示"),
        other => panic!("notice must map to a plain notification, got {other:?}"),
    }
}

#[test]
fn task_failed_dialog_carries_task_id_for_view_log() {
    let mut cache = QueueCache::new();
    let failed = cache.apply_sse_event(
        "task_failed",
        &json!({"id": "t1", "name": "样例.mp4", "title": "任务失败", "suggestions": []})
            .to_string(),
    );
    match &failed.events[0] {
        AppUiEvent::ShowErrorDialog {
            title,
            message,
            task_id,
        } => {
            assert_eq!(title, "任务失败 · 样例.mp4");
            assert!(!message.trim().is_empty());
            assert_eq!(
                task_id.as_deref(),
                Some("t1"),
                "task_failed must carry the task id for the 查看日志 action"
            );
        }
        other => panic!("task_failed must map to an error dialog, got {other:?}"),
    }

    let error = cache.apply_sse_event(
        "error",
        &json!({"title": "队列错误", "text": "详情"}).to_string(),
    );
    match &error.events[0] {
        AppUiEvent::ShowErrorDialog {
            title,
            message,
            task_id,
        } => {
            assert_eq!(title, "队列错误");
            assert_eq!(message, "详情");
            assert_eq!(task_id.as_deref(), None, "generic errors have no task log");
        }
        other => panic!("error must map to an error dialog, got {other:?}"),
    }
}
