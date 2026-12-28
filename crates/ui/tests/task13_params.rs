//! prepare-page enqueue semantics and remote crop preview against
//! installed fake ports (this integration binary is its own process so the
//! process-global `FileSource` / `PresetBackend` / `ProbeBackend` ports do not
//! leak into the native library tests).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_ui::events::{QueueBatchAddOutcome, QueueBatchOrigin};
use ffmpegfreeui_rs_ui::pages::prepare;
use ffmpegfreeui_rs_ui::pages::preset_panel::filters_dialogs::crop;
use ffmpegfreeui_rs_ui::pages::queue::{
    QueueBatchAddRequest, QueueBridge, QueueUiCommand, QueueUiSnapshot,
};
use ffmpegfreeui_rs_ui::remote::files::{DirEntryData, FileSource, install_file_source};
use ffmpegfreeui_rs_ui::remote::presets::{
    PresetBackend, PresetBackendEvent, install_preset_backend,
};
use ffmpegfreeui_rs_ui::remote::probe::{ProbeBackend, install_probe_backend};
use ffmpegfreeui_rs_ui::state::{AppState, PreparedFile, PresetSource};
use ffmpegfreeui_rs_ui::theme::Theme;

static SERIAL: Mutex<()> = Mutex::new(());
static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);

struct FakeFileSource {
    roots: Vec<PathBuf>,
}

impl FileSource for FakeFileSource {
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn request_list(&self, _path: &Path) -> u64 {
        0
    }

    fn poll_list(&self, _request_id: u64) -> Option<Result<Vec<DirEntryData>, String>> {
        None
    }

    fn save_supported(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct FakePresetBackend {
    events: Mutex<Vec<PresetBackendEvent>>,
    save_calls: AtomicU64,
    overwrite_calls: AtomicU64,
}

impl PresetBackend for FakePresetBackend {
    fn request_list(&self, source: PresetSource) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(PresetBackendEvent::Listed {
                source,
                entries: Vec::new(),
            });
    }

    fn request_load(&self, source: PresetSource, name: &str) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(PresetBackendEvent::Loaded {
                source,
                name: name.to_owned(),
                preset: Box::new(PresetV6::default()),
            });
    }

    fn save_new(&self, name: &str, _preset: &PresetV6, _extra_save_output_location: bool) {
        self.save_calls.fetch_add(1, Ordering::SeqCst);
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(PresetBackendEvent::SavedNew {
                name: name.to_owned(),
            });
    }

    fn overwrite(&self, name: &str, _preset: &PresetV6, _extra_save_output_location: bool) {
        self.overwrite_calls.fetch_add(1, Ordering::SeqCst);
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(PresetBackendEvent::Saved {
                name: name.to_owned(),
            });
    }

    fn delete(&self, _name: &str) {}
    fn rename(&self, _old_name: &str, _new_name: &str) {}
    fn update_note(&self, _name: &str, _note: &str) {}
    fn reorder(&self, _source: PresetSource, _names: &[String]) {}
    fn copy(&self, _source: PresetSource, _name: &str) {}
    fn begin_import(&self) {}
    fn begin_export(&self, _source: PresetSource, _name: &str) {}

    fn take_events(&self) -> Vec<PresetBackendEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect()
    }

    fn supports_browser_io(&self) -> bool {
        true
    }
}

#[derive(Default)]
struct FakeProbe {
    next: AtomicU64,
    requests: Mutex<ClipRequests>,
    ready: Mutex<ReadyResults>,
}

type ClipRequests = Vec<(u64, String, String)>;
type ReadyResults = Vec<(u64, Result<Vec<u8>, String>)>;

impl FakeProbe {
    fn requests(&self) -> Vec<(u64, String, String)> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn complete(&self, request_id: u64, result: Result<Vec<u8>, String>) {
        self.ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((request_id, result));
    }
}

impl ProbeBackend for FakeProbe {
    fn probe(&self, _path: String) -> u64 {
        0
    }

    fn poll(&self, _request_id: u64) -> Option<Result<MediaInfo, String>> {
        None
    }

    fn clip_preview(&self, input: String, timestamp: String) -> u64 {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((id, input, timestamp));
        id
    }

    fn poll_clip_preview(&self, request_id: u64) -> Option<Result<Vec<u8>, String>> {
        let mut ready = self
            .ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = ready.iter().position(|(id, _)| *id == request_id)?;
        Some(ready.remove(index).1)
    }
}

struct FakeBridge {
    requests: Mutex<Vec<QueueBatchAddRequest>>,
}

impl FakeBridge {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<QueueBatchAddRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl QueueBridge for FakeBridge {
    fn snapshot(&self) -> QueueUiSnapshot {
        QueueUiSnapshot::default()
    }

    fn send(&self, _command: QueueUiCommand) {}

    fn add_preset_files(&self, request: QueueBatchAddRequest) {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
    }
}

fn ensure_ports() -> Arc<FakePresetBackend> {
    static FILE_SOURCE: OnceLock<()> = OnceLock::new();
    static PRESET_BACKEND: OnceLock<Arc<FakePresetBackend>> = OnceLock::new();
    FILE_SOURCE.get_or_init(|| {
        let _ = install_file_source(Arc::new(FakeFileSource {
            roots: vec![PathBuf::from("/media")],
        }));
    });
    let backend = PRESET_BACKEND.get_or_init(|| {
        let backend = Arc::new(FakePresetBackend::default());
        let _ = install_preset_backend(backend.clone());
        backend
    });
    Arc::clone(backend)
}

static PROBE_HANDLE: OnceLock<Arc<FakeProbe>> = OnceLock::new();

fn setup_ports() -> (Arc<FakePresetBackend>, Arc<FakeProbe>) {
    let preset = ensure_ports();
    let probe = PROBE_HANDLE
        .get_or_init(|| {
            let probe = Arc::new(FakeProbe::default());
            let _ = install_probe_backend(probe.clone());
            probe
        })
        .clone();
    (preset, probe)
}

fn fresh_state() -> AppState {
    let root = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-task13-test-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    AppState::new(DataPaths::from_root(root), Settings::default())
}

fn prepared(path: &str) -> PreparedFile {
    PreparedFile::from_path(PathBuf::from(path))
}

fn sample_preset() -> PresetV6 {
    PresetV6 {
        output_container: "mkv".to_owned(),
        video_encoder_codec: "libsvtav1".to_owned(),
        ..PresetV6::default()
    }
}

#[test]
fn prepare_rejects_outside_media_path_locally_and_by_server() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_preset_backend, _probe) = setup_ports();
    let bridge = FakeBridge::new();
    let mut state = fresh_state();
    state.preset = sample_preset();
    state.prepared_files = vec![prepared("/etc/passwd")];

    // Local media-root rejection: no request is submitted and no pending is left behind.
    let error =
        prepare::enqueue_prepared_paths(&mut state, &bridge, vec!["/etc/passwd".to_owned()])
            .expect_err("媒体根外路径必须在本地被拒绝");
    assert!(
        error.contains("路径不在允许的媒体根内") && error.contains("/etc/passwd"),
        "{error}"
    );
    assert!(bridge.requests().is_empty(), "越界路径不得提交到服务端");
    assert!(!state.prepare_join_pending(), "拒绝后不得残留 pending");

    // `..` traversal is rejected even if it textually starts with a media root.
    let error = prepare::enqueue_prepared_paths(
        &mut state,
        &bridge,
        vec!["/media/../etc/passwd".to_owned()],
    )
    .expect_err("含 .. 的路径必须在本地被拒绝");
    assert!(error.contains("路径不在允许的媒体根内"), "{error}");
    assert!(bridge.requests().is_empty());

    // Valid media-root path proceeds.
    let request_id =
        prepare::enqueue_prepared_paths(&mut state, &bridge, vec!["/media/in/a.mp4".to_owned()])
            .expect("媒体根内路径应可入队");
    let requests = bridge.requests();
    assert_eq!(requests.len(), 1, "只有合法路径提交一次");
    assert_eq!(requests[0].paths, vec!["/media/in/a.mp4".to_owned()]);
    assert!(
        requests[0].preset_name.is_none(),
        "未保存/未命名预设以 preset_json 入队"
    );
    assert!(
        requests[0].allow_auto_start,
        "准备页入队应允许自动开始（全局 queue.auto_start 开启时启动队列）"
    );
    assert_eq!(
        serde_json::from_str::<PresetV6>(&requests[0].preset_json).expect("预设 JSON"),
        state.preset
    );

    // Server-side rejection (e.g. symlink escape detected by canonicalize) is
    // surfaced as a Chinese failure detail; the prepare list is preserved.
    let failure = QueueBatchAddOutcome::Failed {
        message: "HTTP 400 path_outside_root: 路径不在允许的媒体根内：/media/escape.mp4".to_owned(),
    };
    let completion =
        state.complete_batch_add(request_id, QueueBatchOrigin::Prepare, failure.clone());
    let tip = match completion {
        ffmpegfreeui_rs_ui::state::BatchAddCompletion::Notice(tip) => tip,
        other => panic!("服务端拒绝应产生可见通知：{other:?}"),
    };
    assert_eq!(
        tip.level,
        ffmpegfreeui_rs_ui::events::NotificationLevel::Error
    );
    assert!(
        tip.text.contains("路径不在允许的媒体根内") && tip.text.contains("/media/escape.mp4"),
        "{}",
        tip.text
    );
    assert!(!state.prepare_join_pending());
}

#[test]
fn unsaved_preset_enqueue_does_not_call_save() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (preset_backend, _probe) = setup_ports();
    let bridge = FakeBridge::new();
    let mut state = fresh_state();
    state.preset = sample_preset();
    state.selected_preset_name = Some("我的预设".to_owned());
    state.preset_modified = true;
    state.prepared_files = vec![prepared("/media/in/a.mp4")];
    let saves_before = preset_backend.save_calls.load(Ordering::SeqCst);
    let overwrites_before = preset_backend.overwrite_calls.load(Ordering::SeqCst);

    let request_id =
        prepare::enqueue_prepared_paths(&mut state, &bridge, vec!["/media/in/a.mp4".to_owned()])
            .expect("未保存预设应以 preset_json 入队");
    let request = bridge.requests().remove(0);
    assert_eq!(request.preset_name, None, "未保存修改不得用旧预设名");
    assert!(
        request.allow_auto_start,
        "无 UI 控件时按默认允许自动开始（由全局开关决定）"
    );
    assert_eq!(
        serde_json::from_str::<PresetV6>(&request.preset_json).expect("预设 JSON"),
        state.preset
    );
    assert_eq!(
        preset_backend.save_calls.load(Ordering::SeqCst),
        saves_before,
        "入队不得调用保存新预设"
    );
    assert_eq!(
        preset_backend.overwrite_calls.load(Ordering::SeqCst),
        overwrites_before,
        "入队不得调用覆盖保存"
    );
    assert!(
        preset_backend.take_events().is_empty(),
        "入队不得产生保存事件"
    );
    assert!(state.preset_modified, "入队不得清除未保存标记");
    assert!(
        state.selected_preset_name.is_some(),
        "入队不得改变当前预设名称"
    );
    let _ = state.complete_batch_add(
        request_id,
        QueueBatchOrigin::Prepare,
        QueueBatchAddOutcome::Failed {
            message: "HTTP 400 invalid_preset: 预设 JSON 解析失败".to_owned(),
        },
    );
}

#[test]
fn crop_dialog_uses_remote_clip_backend() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (_preset_backend, probe) = setup_ports();

    #[derive(Debug)]
    struct DroppedPath(PathBuf);
    impl egui::DroppedFile for DroppedPath {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("unused".to_owned())
        }
    }

    let ctx = egui::Context::default();
    Theme::dark().apply(&ctx, 1.0);
    let mut preset = PresetV6::default();
    let mut close = false;
    let tmp = std::env::temp_dir();

    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 700.0),
        )),
        ..Default::default()
    };
    input
        .dropped_files
        .push(Arc::new(DroppedPath(PathBuf::from("/media/in/clip.mp4"))));
    let mut output = ctx.run_ui(input, |ui| {
        crop::show(ui, &mut preset, &mut close, None, &tmp);
    });
    output.textures_delta.clear();

    let requests = probe.requests();
    assert_eq!(requests.len(), 1, "拖入媒体应发起 clip-preview 请求");
    assert_eq!(requests[0].1, "/media/in/clip.mp4");
    assert_eq!(requests[0].2, "10", "空时间戳按桌面语义为 10 秒");
    let loading = crop::preview_snapshot(&ctx);
    assert!(loading.loading, "等待远端 PNG 时应显示加载中");
    assert!(!loading.has_image);

    // Fake PNG from the server.
    let image = image::RgbaImage::from_pixel(6, 5, image::Rgba([200, 100, 50, 255]));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image)
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("PNG 编码");
    probe.complete(requests[0].0, Ok(bytes));

    let mut output = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        },
        |ui| {
            crop::show(ui, &mut preset, &mut close, None, &tmp);
        },
    );
    output.textures_delta.clear();
    let ready = crop::preview_snapshot(&ctx);
    assert!(!ready.loading);
    assert!(ready.has_image, "应显示远端返回的 PNG");
    assert_eq!((ready.width, ready.height), (6, 5));
    assert!(ready.error.is_none(), "{:?}", ready.error);
    assert!(
        ready
            .source
            .as_deref()
            .is_some_and(|source| source.contains("/media/in/clip.mp4")),
        "{:?}",
        ready.source
    );
}
