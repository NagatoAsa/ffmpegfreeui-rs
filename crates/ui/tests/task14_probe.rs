//! probe page against an installed fake `ProbeBackend` raw backend.
//!
//! This integration binary is its own process so the process-global
//! `ProbeBackend` port does not leak into the native library tests (which keep
//! exercising the local raw-ffprobe page). The state tests drive the real
//! `probe_page::render` with an egui context; the source audit locks the Web
//! projection against local process/thread/FS calls and Web-only UI.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui;
use ffmpegfreeui_rs_core::probe::{MediaInfo, parse_media_info_json};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_ui::events::UiCommand;
use ffmpegfreeui_rs_ui::pages::probe_page::{self, OPEN_FILE_BUTTON_TEXT};
use ffmpegfreeui_rs_ui::remote::probe::{ProbeBackend, ProbeRawData, install_probe_backend};
use ffmpegfreeui_rs_ui::state::AppState;

static SERIAL: Mutex<()> = Mutex::new(());
static NEXT_ROOT: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct FakeProbe {
    next: AtomicU64,
    last: AtomicU64,
    requests: Mutex<Vec<String>>,
    ready: Mutex<Vec<(u64, Result<ProbeRawData, String>)>>,
}

impl FakeProbe {
    fn clear(&self) {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.last.store(0, Ordering::SeqCst);
    }

    fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn last_id(&self) -> u64 {
        self.last.load(Ordering::SeqCst)
    }

    fn complete(&self, request_id: u64, result: Result<ProbeRawData, String>) {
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

    fn probe_raw(&self, path: String) -> u64 {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.last.store(id, Ordering::SeqCst);
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(path);
        id
    }

    fn poll_probe_raw(&self, request_id: u64) -> Option<Result<ProbeRawData, String>> {
        let mut ready = self
            .ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = ready.iter().position(|(id, _)| *id == request_id)?;
        Some(ready.remove(index).1)
    }

    fn clip_preview(&self, _input: String, _timestamp: String) -> u64 {
        0
    }

    fn poll_clip_preview(&self, _request_id: u64) -> Option<Result<Vec<u8>, String>> {
        None
    }
}

static PROBE_HANDLE: OnceLock<Arc<FakeProbe>> = OnceLock::new();

fn setup_probe() -> Arc<FakeProbe> {
    let probe = PROBE_HANDLE
        .get_or_init(|| {
            let probe = Arc::new(FakeProbe::default());
            let _ = install_probe_backend(probe.clone());
            probe
        })
        .clone();
    probe.clear();
    probe_page::reset();
    probe
}

fn fixture_raw() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/probe_media_info.json");
    std::fs::read_to_string(&path).expect("读取 probe_media_info.json 失败")
}

fn fixture_media() -> MediaInfo {
    parse_media_info_json(&fixture_raw()).expect("probe_media_info.json 应可解析")
}

fn fixture_data() -> ProbeRawData {
    ProbeRawData {
        raw: fixture_raw(),
        ffprobe: "/usr/bin/ffprobe".to_owned(),
        elapsed_ms: 12,
    }
}

fn fresh_state() -> AppState {
    let root = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-task14-test-{}-{}",
        std::process::id(),
        NEXT_ROOT.fetch_add(1, Ordering::Relaxed)
    ));
    AppState::new(DataPaths::from_root(root), Settings::default())
}

fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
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
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut texts);
    }
    texts
}

fn render_once(state: &mut AppState, ctx: &egui::Context) -> Vec<String> {
    let (cmd_tx, _cmd_rx) = mpsc::channel::<UiCommand>();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 900.0),
        )),
        ..egui::RawInput::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        probe_page::render(state, ui, &cmd_tx);
    });
    let texts = collect_texts(&output);
    output.textures_delta.clear();
    texts
}

#[test]
fn probe_page_wasm_uses_remote_raw_ffprobe_output_and_native_copy() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let probe = setup_probe();
    let mut state = fresh_state();
    let ctx = egui::Context::default();
    let media = fixture_media();
    let data = fixture_data();

    // A path handed in from another page (or the remote picker) starts a raw
    // probe; no local ffprobe is launched.
    probe_page::request_probe("/media/in/sample.mp4");
    let loading_frame = render_once(&mut state, &ctx);
    let loading = probe_page::snapshot();
    assert!(loading.loading, "选中路径后应进入加载态：{loading:?}");
    assert_eq!(loading.path.as_deref(), Some("/media/in/sample.mp4"));
    assert!(loading.error.is_none() && !loading.has_result);
    assert!(loading.raw.is_none() && loading.ffprobe.is_none() && loading.elapsed_ms.is_none());
    assert_eq!(
        probe.requests(),
        vec!["/media/in/sample.mp4".to_owned()],
        "应经 ProbeBackend::probe_raw 发起一次远端 raw 探测"
    );
    assert!(
        loading_frame
            .iter()
            .any(|text| text.contains(OPEN_FILE_BUTTON_TEXT)),
        "应复用原生整宽打开按钮文案：{loading_frame:#?}"
    );
    assert!(
        loading_frame.iter().any(|text| text.contains("正在解析")),
        "加载态应复用原生运行中文案：{loading_frame:#?}"
    );
    for banned in ["Web 端", "当前文件：", "重试", "取消", "正在探测媒体信息"] {
        assert!(
            !loading_frame.iter().any(|text| text.contains(banned)),
            "加载态不得出现 Web 专属/额外控件文案 `{banned}`：{loading_frame:#?}"
        );
    }
    assert!(
        !loading_frame.iter().any(|text| text.starts_with("   1  {")),
        "加载中不应显示旧/空输出内容：{loading_frame:#?}"
    );

    // Complete the remote raw probe with exact ffprobe stdout + DTO metadata.
    let request_id = probe.last_id();
    probe.complete(request_id, Ok(data.clone()));
    let result_frame = render_once(&mut state, &ctx);
    let ready = probe_page::snapshot();
    assert!(
        !ready.loading && ready.error.is_none() && ready.has_result,
        "{ready:?}"
    );
    assert_eq!(
        ready.raw.as_deref(),
        Some(data.raw.as_str()),
        "raw 原文必须原样保存/显示"
    );
    assert_eq!(ready.ffprobe.as_deref(), Some("/usr/bin/ffprobe"));
    assert_eq!(ready.elapsed_ms, Some(12));
    let raw = data.raw.as_str();
    let lines: Vec<&str> = raw.lines().collect();
    assert!(lines.len() >= 20, "fixture 应为多行 ffprobe 原始输出");
    let first_line = lines[0];
    assert!(
        result_frame
            .iter()
            .any(|text| text.starts_with(&format!("   1  {first_line}"))
                && text.contains("\n   2  ")),
        "输出区沿用原生行号+JSON 高亮文本块：{result_frame:#?}"
    );
    assert!(
        result_frame
            .iter()
            .any(|text| text.contains("\"codec_name\"")),
        "输出区应显示 ffprobe 原始 JSON 行：{result_frame:#?}"
    );
    for banned in ["Web 端", "当前文件：", "重试", "取消", "正在探测媒体信息"] {
        assert!(
            !result_frame.iter().any(|text| text.contains(banned)),
            "结果态不得出现 Web 专属/额外控件文案 `{banned}`：{result_frame:#?}"
        );
    }
    let expected_notice = format!(
        "ffprobe 解析完成：/media/in/sample.mp4（{} 条流 / {} 个章节，耗时 12ms；ffprobe：/usr/bin/ffprobe）",
        media.streams.len(),
        media.chapters.len()
    );
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.text == expected_notice),
        "完成通知应与原生格式一致「{expected_notice}」：{:?}",
        state.notifications
    );
    assert_eq!(probe.requests().len(), 1, "完成只对应一次远端请求");
    probe_page::reset();
}

#[test]
fn probe_page_wasm_error_state() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let probe = setup_probe();
    let mut state = fresh_state();
    let ctx = egui::Context::default();

    probe_page::request_probe("/media/in/escape.mp4");
    let _ = render_once(&mut state, &ctx);
    assert!(probe_page::snapshot().loading);
    let request_id = probe.last_id();
    let message = "HTTP 400 path_outside_root: 路径不在允许的媒体根内：/media/in/escape.mp4";
    probe.complete(request_id, Err(message.to_owned()));
    let error_frame = render_once(&mut state, &ctx);

    let error = probe_page::snapshot();
    assert!(!error.loading && !error.has_result, "{error:?}");
    assert_eq!(error.error.as_deref(), Some(message));
    assert_eq!(error.path.as_deref(), Some("/media/in/escape.mp4"));
    assert!(error.raw.is_none() && error.ffprobe.is_none() && error.elapsed_ms.is_none());
    assert!(
        error_frame
            .iter()
            .any(|text| text.contains(&format!("[错误] {message}"))),
        "错误态应在输出区显示原生 `[错误]` 行：{error_frame:#?}"
    );
    for banned in ["Web 端", "重试", "取消", "正在探测媒体信息"] {
        assert!(
            !error_frame.iter().any(|text| text.contains(banned)),
            "错误态不得出现 Web 专属/额外控件文案 `{banned}`：{error_frame:#?}"
        );
    }
    let expected_error = format!("ffprobe 解析失败：{message}");
    assert!(
        state
            .notifications
            .iter()
            .any(|notice| notice.text == expected_error),
        "失败通知应与原生格式一致「{expected_error}」：{:?}",
        state.notifications
    );
    assert!(
        !error_frame
            .iter()
            .any(|text| text.contains("ffprobe 解析失败：")),
        "错误行应为 `[错误] {message}`（不重复拼接失败前缀）：{error_frame:#?}"
    );

    // A fresh probe recovers and clears the error state.
    probe_page::request_probe("/media/in/sample.mp4");
    let loading_frame = render_once(&mut state, &ctx);
    let loading = probe_page::snapshot();
    assert!(
        loading.loading && loading.error.is_none() && !loading.has_result,
        "{loading:?}"
    );
    assert!(
        loading_frame.iter().any(|text| text.contains("正在解析")),
        "重新探测应回到原生加载态：{loading_frame:#?}"
    );
    let retry_id = probe.last_id();
    probe.complete(retry_id, Ok(fixture_data()));
    let recovered_frame = render_once(&mut state, &ctx);
    let recovered = probe_page::snapshot();
    assert!(
        recovered.has_result && recovered.error.is_none(),
        "{recovered:?}"
    );
    assert_eq!(recovered.path.as_deref(), Some("/media/in/sample.mp4"));
    assert!(
        recovered_frame
            .iter()
            .any(|text| text.starts_with("   1  {")),
        "重新探测成功后应显示 raw 输出：{recovered_frame:#?}"
    );
    probe_page::reset();
}

#[test]
fn probe_page_wasm_latest_request_ignores_late_results() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let probe = setup_probe();
    let mut state = fresh_state();
    let ctx = egui::Context::default();

    probe_page::request_probe("/media/in/old.mp4");
    let _ = render_once(&mut state, &ctx);
    let old_id = probe.last_id();
    probe_page::request_probe("/media/in/new.mp4");
    let _ = render_once(&mut state, &ctx);
    let new_id = probe.last_id();
    assert_ne!(old_id, new_id);
    assert_eq!(
        probe.requests(),
        vec![
            "/media/in/old.mp4".to_owned(),
            "/media/in/new.mp4".to_owned()
        ]
    );

    probe.complete(
        old_id,
        Ok(ProbeRawData {
            raw: "{\n  \"stale\": true\n}\n".to_owned(),
            ffprobe: "/old/ffprobe".to_owned(),
            elapsed_ms: 1,
        }),
    );
    let stale_frame = render_once(&mut state, &ctx);
    let stale = probe_page::snapshot();
    assert!(stale.loading, "旧请求结果不得结束新请求：{stale:?}");
    assert_eq!(stale.path.as_deref(), Some("/media/in/new.mp4"));
    assert!(stale.raw.is_none());
    assert!(
        !stale_frame.iter().any(|text| text.contains("stale")),
        "旧请求结果不得显示：{stale_frame:#?}"
    );

    probe.complete(new_id, Ok(fixture_data()));
    let _ = render_once(&mut state, &ctx);
    let ready = probe_page::snapshot();
    assert!(ready.has_result && !ready.loading && ready.error.is_none());
    assert_eq!(ready.path.as_deref(), Some("/media/in/new.mp4"));
    assert_eq!(ready.raw.as_deref(), Some(fixture_raw().as_str()));
    probe_page::reset();
}

#[test]
fn probe_page_wasm_does_not_spawn_local_process() {
    const MARKER: &str = "// ===== 原生（非 wasm32）本机 ffprobe 实现 =====";
    let page = include_str!("../src/pages/probe_page.rs");
    let remote = page
        .split(MARKER)
        .next()
        .expect("探针页应保留原生/wasm 分段标记");
    assert_ne!(remote.len(), page.len(), "原生分段标记之后应有本机实现");
    for forbidden in [
        "std::process",
        "std::thread",
        "SystemProcessRunner",
        "ProcessRunner",
        "SpawnSpec",
        "LineEvent",
        "media_info_args",
        "native_picker",
        "std::fs",
        "std::env",
        "rfd::",
        "Command::new",
        "std::time",
    ] {
        assert!(
            !remote.contains(forbidden),
            "Web/公共段不得出现本机运行调用：{forbidden}"
        );
    }
    assert!(
        page.contains("#[cfg(not(target_arch = \"wasm32\"))]"),
        "本机 ffprobe/线程/选择器实现必须仅在非 wasm 目标编译"
    );
    for banned in [
        "WEB_NOTICE",
        "WEB_OPEN_BUTTON_TEXT",
        "Web 端",
        "当前文件：",
        "probe.retry",
        "probe.cancel",
        "正在探测媒体信息",
    ] {
        assert!(
            !page.contains(banned),
            "探针页不得保留 Web 专属徽章/说明/额外控件：`{banned}`"
        );
    }
    for banned in ["重试", "取消"] {
        assert!(
            !remote.contains(banned),
            "远端探针页不得保留非原生额外控件文案：`{banned}`"
        );
    }
    for required in [
        "OPEN_FILE_BUTTON_TEXT",
        "OUTPUT_EMPTY_HINT",
        "OUTPUT_RUNNING_HINT",
        "OUTPUT_ERROR_HINT",
        "OUTPUT_HOVER_HINT",
        "ffprobe 解析完成",
        "ffprobe 解析失败",
        "[错误]",
        "probe.open",
        "probe_raw",
        "poll_probe_raw",
    ] {
        assert!(
            page.contains(required),
            "探针页应复用原生/raw 实现：缺少 `{required}`"
        );
    }
    let mod_source = include_str!("../src/pages/mod.rs");
    assert!(
        mod_source.contains("pub mod probe_page;"),
        "probe_page 模块应在 wasm 目标编译（不能继续被 cfg 掉）"
    );
    assert!(
        mod_source.contains("Page::Probe => probe_page::render(state, ui, cmd_tx)"),
        "wasm 路由应渲染真实探针页"
    );
    assert!(
        !mod_source.contains("Page::Probe | Page::Player | Page::Monitor"),
        "探针页不得再落入 wasm 占位文案分支"
    );
    let probe_web = include_str!("../../ui-web/src/probe.rs");
    assert!(
        probe_web.contains("probe_raw") && probe_web.contains("poll_probe_raw"),
        "浏览器探针后端应实现 raw 请求/轮询"
    );
    assert!(
        !probe_web.contains("FfmpegFeature::PrimaryEncode"),
        "浏览器探针不得硬编码主要编码任务功能"
    );
}
