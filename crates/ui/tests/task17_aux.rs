//! queue-auxiliary and desktop-capability downgrade tests (native):
//! fake `BrowserOps` download/copy/dirty-guard calls, Web locate copy/download
//! planning, the task-failed error dialog "查看日志" action, and the absence of
//! desktop quit actions on Web surfaces.

use std::path::PathBuf;
use std::sync::Mutex;

use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_ui::events::{ConfirmAction, ErrorDialog, take_open_task_log};
use ffmpegfreeui_rs_ui::pages::queue::{
    QueueTaskState, QueueTaskUi, QueueUiSnapshot, web_locate_copy_paths, web_locate_downloads,
};
use ffmpegfreeui_rs_ui::remote::browser::{
    BrowserOps, DownloadTarget, FileInputData, download_targets_with, download_task_log_with,
};
use ffmpegfreeui_rs_ui::shell::{nav, overlays};
use ffmpegfreeui_rs_ui::state::{AppState, Page};

#[derive(Default)]
struct FakeBrowserOps {
    downloads: Mutex<Vec<DownloadTarget>>,
}

impl FakeBrowserOps {
    fn downloads(&self) -> Vec<DownloadTarget> {
        self.downloads.lock().unwrap().clone()
    }
}

impl BrowserOps for FakeBrowserOps {
    fn download(&self, url: &str, filename: &str) {
        self.downloads.lock().unwrap().push(DownloadTarget {
            url: url.to_owned(),
            filename: filename.to_owned(),
        });
    }

    fn copy_text(&self, _text: &str) -> bool {
        true
    }

    fn set_dirty_guard(&self, _enabled: bool) {}

    fn open_file_input(&self, _accept: &str, _callback_id: u64) {}

    fn poll_file_input(&self, _callback_id: u64) -> Option<Result<FileInputData, String>> {
        None
    }
}

fn task(id: &str, state: QueueTaskState, output: Option<&str>) -> QueueTaskUi {
    QueueTaskUi {
        id: id.to_owned(),
        name: id.to_owned(),
        state,
        output_path: output.map(str::to_owned),
        ..QueueTaskUi::default()
    }
}

#[test]
fn log_export_uses_download_on_wasm() {
    let ops = FakeBrowserOps::default();
    download_task_log_with(&ops, "abc").unwrap();
    assert_eq!(
        ops.downloads(),
        vec![DownloadTarget {
            url: "/api/v1/tasks/abc/log/export".to_owned(),
            filename: "task-abc-log.txt".to_owned(),
        }],
        "Web log export must download the server text with the task-id file name"
    );
}

#[test]
fn locate_output_download_only_when_inside_media_roots() {
    let mut snapshot = QueueUiSnapshot {
        tasks: vec![
            task("a", QueueTaskState::Completed, Some("/media/out/a.mp4")),
            task("b", QueueTaskState::Completed, Some("/elsewhere/b.mp4")),
            task("c", QueueTaskState::Pending, Some("/media/out/c.mp4")),
            task("d", QueueTaskState::Error, None),
            task("e", QueueTaskState::Completed, Some("/media2/e.mp4")),
        ],
        ..QueueUiSnapshot::default()
    };
    snapshot
        .input_paths
        .insert("a".to_owned(), "/media/in/a.mkv".to_owned());
    snapshot
        .input_paths
        .insert("d".to_owned(), "/media/in/d.mkv".to_owned());
    let ids: Vec<String> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    let roots = vec![PathBuf::from("/media")];

    // Only non-pending outputs inside a media root can be downloaded; outputs
    // outside the roots (including the `/media2` prefix trap) and pending-task
    // outputs are excluded (native locate skips pending outputs too).
    let downloads = web_locate_downloads(&snapshot, &ids, &roots);
    assert_eq!(
        downloads,
        vec![DownloadTarget {
            url: "/api/v1/media?path=%2Fmedia%2Fout%2Fa.mp4".to_owned(),
            filename: "a.mp4".to_owned(),
        }]
    );
    let ops = FakeBrowserOps::default();
    assert_eq!(download_targets_with(&ops, &downloads), 1);
    assert_eq!(ops.downloads(), downloads);
    assert!(
        web_locate_downloads(&snapshot, &ids, &[]).is_empty(),
        "without media roots no output is downloadable"
    );

    // "复制路径" copies output (first) and input paths of selected tasks in
    // queue order, de-duplicated; it does not require a media root.
    let copies = web_locate_copy_paths(&snapshot, &ids);
    assert_eq!(
        copies,
        vec![
            "/media/out/a.mp4",
            "/media/in/a.mkv",
            "/elsewhere/b.mp4",
            "/media/out/c.mp4",
            "/media/in/d.mkv",
            "/media2/e.mp4",
        ]
    );
    let single = web_locate_copy_paths(&snapshot, &["a".to_owned()]);
    assert_eq!(single, vec!["/media/out/a.mp4", "/media/in/a.mkv"]);
    assert!(web_locate_copy_paths(&snapshot, &[]).is_empty());
}

#[test]
fn quit_actions_never_constructed_on_web() {
    // Web-compiled page sources never construct desktop quit actions (native
    // quit handling stays in `app.rs`, which is not compiled for wasm).
    for (name, source) in [
        ("pages/queue.rs", include_str!("../src/pages/queue.rs")),
        (
            "pages/queue_log.rs",
            include_str!("../src/pages/queue_log.rs"),
        ),
        (
            "pages/queue_view_params.rs",
            include_str!("../src/pages/queue_view_params.rs"),
        ),
        ("pages/prepare.rs", include_str!("../src/pages/prepare.rs")),
        ("pages/about.rs", include_str!("../src/pages/about.rs")),
        (
            "pages/settings.rs",
            include_str!("../src/pages/settings.rs"),
        ),
    ] {
        assert!(
            !source.contains("ConfirmAction::Quit"),
            "{name} must not construct desktop quit actions"
        );
    }

    // The Web about shortcuts contain no desktop exit/close semantics.
    for (key, action) in nav::about_shortcuts(true) {
        for forbidden in [
            "退出",
            "关闭窗口",
            "关闭应用",
            "停止服务",
            "停服",
            "结束服务",
        ] {
            assert!(
                !key.contains(forbidden) && !action.contains(forbidden),
                "Web about shortcut must not mention {forbidden}: {key} → {action}"
            );
        }
    }

    // The shared confirmation helper drops quit actions without rendering.
    for action in [ConfirmAction::Quit, ConfirmAction::QuitIgnoreSaveError] {
        assert!(!overlays::confirm_action_allowed(action));
    }
}

fn screen_input(time: f64, events: Vec<egui::Event>) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 700.0),
        )),
        time: Some(time),
        events,
        ..egui::RawInput::default()
    }
}

/// Collect rendered texts and the first text matching `needle` (with its rect).
fn collect_texts_with_rect(
    output: &egui::FullOutput,
) -> (
    Vec<String>,
    Option<egui::Rect>,
    Option<egui::Rect>,
    Option<egui::Rect>,
) {
    fn walk(
        shape: &egui::Shape,
        texts: &mut Vec<String>,
        confirm: &mut Option<egui::Rect>,
        view_log: &mut Option<egui::Rect>,
        forbidden: &mut Option<egui::Rect>,
    ) {
        match shape {
            egui::Shape::Text(text) => {
                let value = text.galley.text().to_owned();
                let rect = text.galley.rect.translate(text.pos.to_vec2());
                if value == "确定" {
                    *confirm = Some(rect);
                } else if value == "查看日志" {
                    *view_log = Some(rect);
                } else if value.contains("不再提示") {
                    *forbidden = Some(rect);
                }
                texts.push(value);
            }
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, texts, confirm, view_log, forbidden);
                }
            }
            _ => {}
        }
    }
    let mut texts = Vec::new();
    let mut confirm = None;
    let mut view_log = None;
    let mut forbidden = None;
    for clipped in &output.shapes {
        walk(
            &clipped.shape,
            &mut texts,
            &mut confirm,
            &mut view_log,
            &mut forbidden,
        );
    }
    (texts, confirm, view_log, forbidden)
}

#[test]
fn error_dialog_view_log_action_switches_to_queue_log_without_suppress_write() {
    let ctx = egui::Context::default();
    let root =
        std::env::temp_dir().join(format!("ffmpegfreeui-rs-task17-aux-{}", std::process::id()));
    let mut settings = Settings::default();
    settings.ui.animations = false;
    let mut state = AppState::new(DataPaths::from_root(root), settings);
    overlays::apply_theme(&ctx, &mut state);

    // A plain error dialog keeps the single native "确定" action and has no
    // "don't show again" write. (egui modal areas settle over the first frames.)
    state.error_dialog = Some(ErrorDialog::new("恢复失败", "恢复编码队列失败：坏文件"));
    let mut texts = Vec::new();
    let mut view_log_rect = None;
    for frame in 0..4 {
        let output = ctx.run_ui(screen_input(frame as f64 * 0.2, Vec::new()), |ui| {
            let changed = overlays::show_error_dialogs(ui.ctx(), &mut state);
            assert!(!changed, "plain error dialog must not write settings");
        });
        let (current, _confirm, view_log, forbidden) = collect_texts_with_rect(&output);
        output.drop_without_applying_deltas();
        texts = current;
        view_log_rect = view_log;
        assert!(forbidden.is_none(), "no don't-show-again action: {texts:?}");
    }
    assert!(
        texts.iter().any(|text| text == "恢复失败"),
        "plain error dialog must render its title: {texts:?}"
    );
    assert!(texts.iter().any(|text| text == "确定"));
    assert!(
        view_log_rect.is_none(),
        "plain error dialog has no view-log action: {texts:?}"
    );
    state.error_dialog = None;
    let output = ctx.run_ui(screen_input(1.0, Vec::new()), |ui| {
        let _ = overlays::show_error_dialogs(ui.ctx(), &mut state);
    });
    output.drop_without_applying_deltas();

    // A task-failed dialog carries the task id and offers "查看日志"; clicking
    // it closes the modal, switches to the queue page and requests its log.
    state.error_dialog = Some(
        ErrorDialog::new(
            "任务失败 · 样例.mp4",
            "退出码：1\n关键日志：Error opening input",
        )
        .with_task_id("task-failed-1"),
    );
    assert!(
        state.settings.suppressed_notices.is_empty(),
        "no suppress write before the action"
    );
    let mut view_log_rect = None;
    for frame in 3..7 {
        let output = ctx.run_ui(screen_input(frame as f64 * 0.2, Vec::new()), |ui| {
            let changed = overlays::show_error_dialogs(ui.ctx(), &mut state);
            assert!(!changed, "task-failed dialog must not write settings");
        });
        let (current, _confirm, view_log, forbidden) = collect_texts_with_rect(&output);
        output.drop_without_applying_deltas();
        texts = current;
        view_log_rect = view_log;
        assert!(forbidden.is_none(), "no don't-show-again action: {texts:?}");
    }
    assert!(texts.iter().any(|text| text == "确定"));
    assert!(
        texts.iter().any(|text| text == "查看日志"),
        "task-failed dialog must offer 查看日志: {texts:?}"
    );
    let center = view_log_rect
        .expect("task-failed dialog renders 查看日志")
        .center();
    let output = ctx.run_ui(
        screen_input(2.0, vec![egui::Event::PointerMoved(center)]),
        |ui| {
            let _ = overlays::show_error_dialogs(ui.ctx(), &mut state);
        },
    );
    output.drop_without_applying_deltas();
    let output = ctx.run_ui(
        screen_input(
            2.2,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        ),
        |ui| {
            let _ = overlays::show_error_dialogs(ui.ctx(), &mut state);
        },
    );
    output.drop_without_applying_deltas();
    let output = ctx.run_ui(
        screen_input(
            2.4,
            vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        ),
        |ui| {
            let _ = overlays::show_error_dialogs(ui.ctx(), &mut state);
        },
    );
    output.drop_without_applying_deltas();
    assert!(state.error_dialog.is_none(), "查看日志 closes the modal");
    assert_eq!(
        state.page,
        Page::Queue,
        "查看日志 switches to the queue page"
    );
    assert_eq!(
        take_open_task_log().as_deref(),
        Some("task-failed-1"),
        "查看日志 requests the failed task's log"
    );
    assert!(
        state.settings.suppressed_notices.is_empty(),
        "查看日志 must not write suppress settings"
    );
}
