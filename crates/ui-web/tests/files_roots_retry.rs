//! fix: a picker opened before any media root is available must be able
//! to re-request `/fs/roots` on retry (not only once), and load the first root
//! when the retried fetch succeeds.
//!
//! Separate integration binary: the file-source port is process-global, so the
//! fake below starts with empty roots (the normal `files_model` fake has
//! `/media` from the start).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use ffmpegfreeui_rs_ui::file_picker::{FilePicker, FilePickerMode, REMOTE_NO_ROOTS_ERROR};
use ffmpegfreeui_rs_ui::remote::files::{DirEntryData, FileSource, install_file_source};
use ffmpegfreeui_rs_ui::theme::Theme;
use ffmpegfreeui_rs_ui_web::core::files::ListRequests;

struct RootsFake {
    roots: Mutex<Vec<PathBuf>>,
    /// `request_roots()` call count; the first retry simulates a failed fetch
    /// (still no roots), the second provides `/media`.
    request_roots_calls: Mutex<u64>,
    requests: Mutex<ListRequests>,
    entries: HashMap<PathBuf, Vec<DirEntryData>>,
}

impl RootsFake {
    fn roots_calls(&self) -> u64 {
        *self
            .request_roots_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl FileSource for RootsFake {
    fn roots(&self) -> Vec<PathBuf> {
        self.roots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn request_list(&self, path: &Path) -> u64 {
        let (id, start) = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin(path);
        if start {
            let entries = self.entries.get(path).cloned().unwrap_or_default();
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .complete(id, Ok(entries));
        }
        id
    }

    fn poll_list(&self, id: u64) -> Option<Result<Vec<DirEntryData>, String>> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .poll(id)
    }

    fn save_supported(&self) -> bool {
        false
    }

    fn request_roots(&self) -> bool {
        let mut calls = self
            .request_roots_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *calls += 1;
        if *calls >= 2 {
            *self
                .roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = vec![PathBuf::from("/media")];
        }
        true
    }
}

fn fake() -> Arc<RootsFake> {
    static SOURCE: OnceLock<Arc<RootsFake>> = OnceLock::new();
    SOURCE
        .get_or_init(|| {
            let media = PathBuf::from("/media");
            let entries = HashMap::from([(
                media.clone(),
                vec![DirEntryData {
                    name: "clip.mp4".to_owned(),
                    path: media.join("clip.mp4"),
                    is_dir: false,
                    size_bytes: Some(10),
                    modified_unix_ms: None,
                }],
            )]);
            let source = Arc::new(RootsFake {
                roots: Mutex::new(Vec::new()),
                request_roots_calls: Mutex::new(0),
                requests: Mutex::new(ListRequests::new()),
                entries,
            });
            let _ = install_file_source(source.clone());
            source
        })
        .clone()
}

fn names(picker: &FilePicker) -> Vec<String> {
    picker
        .entries()
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

fn run_frame(ctx: &egui::Context, picker: &mut FilePicker, theme: &Theme) {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 760.0),
        )),
        ..egui::RawInput::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        let _ = picker.show(ui.ctx(), theme);
    });
    output.textures_delta.clear();
}

fn pump(ctx: &egui::Context, picker: &mut FilePicker, theme: &Theme, frames: usize) {
    for _ in 0..frames {
        run_frame(ctx, picker, theme);
    }
}

#[test]
fn picker_without_roots_retries_failed_roots_fetch_and_loads() {
    let fake = fake();
    let ctx = egui::Context::default();
    let theme = Theme::dark();
    theme.apply(&ctx, 1.0);

    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "/media");
    assert!(picker.is_remote());
    assert_eq!(picker.current_dir(), Path::new("/media"));
    assert_eq!(picker.error(), Some(REMOTE_NO_ROOTS_ERROR));
    assert!(picker.entries().is_empty());
    assert!(!picker.confirm_enabled());
    assert!(!picker.is_loading());
    assert_eq!(fake.roots_calls(), 0, "构造本身不得触发显式 roots 重试");

    // Ordinary frames do not hammer /fs/roots while there is no root.
    pump(&ctx, &mut picker, &theme, 2);
    assert_eq!(picker.error(), Some(REMOTE_NO_ROOTS_ERROR));
    assert_eq!(fake.roots_calls(), 0);

    // First explicit retry re-requests roots; the fake fetch still fails (no roots).
    assert!(picker.retry(), "无根状态重试必须重新请求 /fs/roots");
    assert_eq!(fake.roots_calls(), 1);
    pump(&ctx, &mut picker, &theme, 2);
    assert_eq!(
        picker.error(),
        Some(REMOTE_NO_ROOTS_ERROR),
        "重试的 roots 获取失败后仍应显示无根错误并保持可重试"
    );
    assert!(picker.entries().is_empty());
    assert_eq!(fake.roots_calls(), 1);

    // Second explicit retry succeeds; the picker starts at the first media root.
    assert!(picker.retry(), "失败后必须允许再次重试 roots");
    assert_eq!(fake.roots_calls(), 2);
    pump(&ctx, &mut picker, &theme, 3);
    assert!(picker.error().is_none(), "{:?}", picker.error());
    assert_eq!(picker.current_dir(), Path::new("/media"));
    assert_eq!(names(&picker), vec!["clip.mp4"]);
    assert!(!picker.confirm_enabled(), "未选择文件时不可确认");

    // Once loaded there is no error: retry is a no-op and does not request roots again.
    assert!(!picker.retry());
    assert_eq!(fake.roots_calls(), 2);
}
