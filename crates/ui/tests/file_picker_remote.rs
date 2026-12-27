//! `FilePicker` remote behaviour against an installed fake `FileSource`.
//!
//! This integration binary is its own process because the file-source port is a
//! process-global `OnceLock`; the built-in native picker tests run in the `ui` library
//! test process where no port is installed and keep exercising `std::fs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use ffmpegfreeui_rs_ui::file_picker::{FilePicker, FilePickerMode, SelectModifiers};
use ffmpegfreeui_rs_ui::remote::files::{
    DirEntryData, FileSource, file_source, install_file_source,
};
use ffmpegfreeui_rs_ui::theme::Theme;

const ROOT_ONE: &str = "/zzz-remote-one";
const ROOT_TWO: &str = "/zzz-remote-two";

struct FakeSource {
    roots: Vec<PathBuf>,
    entries: HashMap<PathBuf, Vec<DirEntryData>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, PathBuf>>,
    requests: Mutex<Vec<PathBuf>>,
}

impl FakeSource {
    fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl FileSource for FakeSource {
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn request_list(&self, path: &Path) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, path.to_path_buf());
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(path.to_path_buf());
        id
    }

    fn poll_list(&self, id: u64) -> Option<Result<Vec<DirEntryData>, String>> {
        let path = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id)?;
        Some(Ok(self.entries.get(&path).cloned().unwrap_or_default()))
    }

    fn save_supported(&self) -> bool {
        false
    }
}

fn entry(
    parent: &Path,
    name: &str,
    is_dir: bool,
    size: u64,
    modified: Option<u64>,
) -> DirEntryData {
    DirEntryData {
        name: name.to_owned(),
        path: parent.join(name),
        is_dir,
        size_bytes: (!is_dir).then_some(size),
        modified_unix_ms: modified,
    }
}

fn fake() -> Arc<FakeSource> {
    static SOURCE: OnceLock<Arc<FakeSource>> = OnceLock::new();
    SOURCE
        .get_or_init(|| {
            let root_one = PathBuf::from(ROOT_ONE);
            let root_two = PathBuf::from(ROOT_TWO);
            let sub = root_one.join("sub");
            let entries = HashMap::from([
                (
                    root_one.clone(),
                    vec![
                        entry(&root_one, "sub", true, 0, None),
                        entry(&root_one, ".hidden-dir", true, 0, None),
                        entry(&root_one, "clip.MP4", false, 2048, Some(1_700_000_000_000)),
                        entry(&root_one, "notes.txt", false, 4, None),
                        entry(&root_one, "song.mp3", false, 512, Some(1_700_000_000_123)),
                        entry(&root_one, ".hidden.mkv", false, 1, None),
                    ],
                ),
                (
                    sub.clone(),
                    vec![entry(&sub, "nested.mkv", false, 99, None)],
                ),
                (
                    root_two.clone(),
                    vec![entry(&root_two, "other.mkv", false, 10, None)],
                ),
            ]);
            let source = Arc::new(FakeSource {
                roots: vec![root_one, root_two],
                entries,
                next_id: AtomicU64::new(0),
                pending: Mutex::new(HashMap::new()),
                requests: Mutex::new(Vec::new()),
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

fn index_of(picker: &FilePicker, name: &str) -> usize {
    picker
        .entries()
        .iter()
        .position(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("列表里应有 {name}"))
}

/// Run one UI frame of the picker and collect rendered text.
fn run_frame(ctx: &egui::Context, picker: &mut FilePicker, theme: &Theme) -> Vec<String> {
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
    let mut texts = Vec::new();
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, out);
                }
            }
            _ => {}
        }
    }
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut texts);
    }
    output.textures_delta.clear();
    texts
}

fn pump(ctx: &egui::Context, picker: &mut FilePicker, theme: &Theme, frames: usize) -> Vec<String> {
    let mut last = Vec::new();
    for _ in 0..frames {
        last = run_frame(ctx, picker, theme);
    }
    last
}

fn context() -> (egui::Context, Theme) {
    let ctx = egui::Context::default();
    let theme = Theme::dark();
    theme.apply(&ctx, 1.0);
    (ctx, theme)
}

#[test]
fn file_picker_remote_uses_installed_source() {
    let fake = fake();
    assert!(file_source().is_some(), "应已安装 FileSource");
    assert!(file_source().is_some_and(|source| source.is_remote()));
    let (ctx, theme) = context();

    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, ROOT_ONE);
    assert!(picker.is_remote());
    assert!(picker.is_loading(), "远程构造应立即发起 /fs/list 请求");
    assert_eq!(picker.current_dir(), Path::new(ROOT_ONE));
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert!(!picker.is_loading());
    assert!(picker.error().is_none(), "{:?}", picker.error());
    assert_eq!(
        names(&picker),
        vec!["sub", "clip.MP4", "notes.txt", "song.mp3"],
        "目录在前、文件在后；隐藏项默认不显示"
    );
    assert!(picker.entries()[0].is_dir);
    let clip = picker
        .entries()
        .iter()
        .find(|entry| entry.name == "clip.MP4")
        .expect("应列出 clip.MP4");
    assert_eq!(clip.size_bytes, 2048);
    let modified = clip
        .modified
        .expect("应映射 modified_unix_ms")
        .duration_since(UNIX_EPOCH)
        .expect("修改时间晚于 epoch");
    assert_eq!(modified.as_millis(), 1_700_000_000_000);

    // 远程目录导航是异步的：activate 后先保留当前目录，轮询到结果后才切换。
    let sub_index = index_of(&picker, "sub");
    assert!(picker.activate(sub_index).is_none());
    assert!(picker.is_loading());
    assert_eq!(
        picker.current_dir(),
        Path::new(ROOT_ONE),
        "加载完成前不得切换到未确认的目录"
    );
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(picker.current_dir(), Path::new("/zzz-remote-one/sub"));
    assert_eq!(names(&picker), vec!["nested.mkv"]);
    picker.go_up();
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(picker.current_dir(), Path::new(ROOT_ONE));

    // 越界/非法路径在客户端拒绝，且不向服务端发请求。
    let before = fake.request_count();
    assert!(!picker.navigate_to("/etc"));
    assert!(
        picker
            .error()
            .is_some_and(|error| error.contains("路径不在允许的媒体根内")),
        "越界应显示中文错误：{:?}",
        picker.error()
    );
    assert!(!picker.navigate_to("/zzz-remote-one/../etc"));
    assert!(
        picker
            .error()
            .is_some_and(|error| error.contains("无效路径")),
        "含 .. 的路径应拒绝：{:?}",
        picker.error()
    );
    assert_eq!(
        fake.request_count(),
        before,
        "客户端拒绝的越界/非法路径不得发起 /fs/list 请求"
    );
    assert_eq!(picker.current_dir(), Path::new(ROOT_ONE));

    // 根内相对路径导航 + 上级。
    assert!(picker.navigate_to("sub"));
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(picker.current_dir(), Path::new("/zzz-remote-one/sub"));
    picker.go_up();
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(picker.current_dir(), Path::new(ROOT_ONE));

    // 多选 + 确认。
    let clip_index = index_of(&picker, "clip.MP4");
    let song_index = index_of(&picker, "song.mp3");
    picker.select(clip_index, SelectModifiers::NONE);
    picker.select(song_index, SelectModifiers::CTRL);
    assert_eq!(picker.selected_count(), 2);
    assert_eq!(picker.selected_total_size(), 2048 + 512);
    let outcome = picker.confirm().expect("多选后应可确认");
    assert_eq!(outcome.mode, FilePickerMode::OpenFiles);
    assert_eq!(
        outcome.paths,
        vec![
            PathBuf::from("/zzz-remote-one/clip.MP4"),
            PathBuf::from("/zzz-remote-one/song.mp3"),
        ]
    );
}

#[test]
fn default_start_dir_uses_roots_on_remote() {
    let fake = fake();
    assert_eq!(fake.roots()[0], PathBuf::from(ROOT_ONE));
    assert_eq!(
        FilePicker::default_start_dir(),
        PathBuf::from(ROOT_ONE),
        "远程默认起始目录应为首个媒体根（不读 cwd/home）"
    );
    assert_ne!(
        FilePicker::default_start_dir(),
        std::env::current_dir().expect("读取测试进程当前目录")
    );
    let (ctx, theme) = context();

    // 空起始目录 → 首个媒体根。
    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "");
    assert_eq!(picker.current_dir(), Path::new(ROOT_ONE));
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert!(
        picker
            .entries()
            .iter()
            .any(|entry| entry.name == "clip.MP4")
    );

    // 给定根内目录 → 使用给定目录。
    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "/zzz-remote-one/sub");
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(picker.current_dir(), Path::new("/zzz-remote-one/sub"));
    assert_eq!(names(&picker), vec!["nested.mkv"]);

    // 给定根外目录 → 回退首个媒体根并说明原因。
    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "/etc");
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(picker.current_dir(), Path::new(ROOT_ONE));
    assert!(
        picker
            .error()
            .is_some_and(|error| error.contains("已回退到 /zzz-remote-one")),
        "回退应有中文说明：{:?}",
        picker.error()
    );
    assert!(
        picker
            .entries()
            .iter()
            .any(|entry| entry.name == "clip.MP4")
    );
}

#[test]
fn with_data_dir_is_ignored_on_remote() {
    let _ = fake();
    let (ctx, theme) = context();
    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, ROOT_ONE).with_data_dir("/data");
    let texts = pump(&ctx, &mut picker, &theme, 3);
    let rendered = texts.concat();
    assert!(
        !rendered.contains("/data"),
        "远程模式不得显示/访问本机数据目录：{rendered}"
    );
    assert!(
        picker
            .entries()
            .iter()
            .any(|entry| entry.name == "clip.MP4"),
        "远程列表仍应正常加载"
    );
    assert!(picker.error().is_none());
}
