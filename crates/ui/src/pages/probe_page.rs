//! ffprobe 媒体信息页（结构重做）：复刻 3FUI `Form_v6_媒体信息`。
//!
//! 3FUI 结构（`界面 v6 主页面/Form_v6_媒体信息.Designer.vb`，ClientSize 883×645）：
//! - 顶部 `Panel2`（42 高）内一个整宽按钮 `MB_打开文件`（843×32），文案按语义重写：
//!   「调用 ffprobe 直接展示输出信息，可以把文件直接拖到下方区域；此功能不兼容转译模式！」；
//!   跨平台差异：不写 Windows 专属的 `.exe` 后缀，也不再声称逐字对齐上游文案；
//! - 下方 `ModernTextBox1`（3FUI Dock Fill；默认 843×563）承载 ffprobe 的**原始输出**，
//!   带行号；后台逐行 Append（`.vb` 的 `显示媒体信息输出事件`），支持把文件拖到输出区。
//! - （6.6.8 对齐）：页面只有输出文本区一个滚动容器，输出区高度随窗口剩余空间伸缩
//!   不再在页面外层再套一个滚动区域（避免滚轮双滚动跳动）。
//!
//! 原生本实现保留既有调用逻辑（后台线程启动 ffprobe `-show_format -show_streams -show_chapters
//! -of json`，参数由 core 探测命令模块生成）与原始输出内容；
//! 按 3FUI 结构移除了路径输入框、结构化视图/原始输出 Tab、结构化树与摘要按钮。
//! 输出区逐行流式追加（与 3FUI `AppendLine` 一致），JSON 语法高亮为本移植附加（3FUI 用
//! FFmpeg 输出语法高亮器做同类着色）。输出文本可选择，Ctrl+C 复制选中内容，右键菜单保留
//! 「复制全部」（对齐 3FUI `ModernTextBox` 的选择复制；`LinkDetection=True` 的自动链接
//! 识别未实现，白名单记录）。行号按逻辑行只标首行（3FUI `ShowLineNumbers` 语义）。
//!
//! 远端（wasm / 已安装远端 `ProbeBackend`）：页面结构、按钮、提示与文案
//! 完全复用原生（整宽按钮 + 输出区）；按钮经远程 `FilePicker` 选择媒体根内文件，
//! 探测经 `ProbeBackend::probe_raw/poll_probe_raw`（`POST /api/v1/tools/probe/raw`，
//! 缺省 `media_info`），不启动本机 ffprobe/线程；成功显示 ffprobe 原始 stdout 按行输出
//! （行号/高亮/选择/复制/滚动与原生同一输出区），失败按原生通知并在输出区显示
//! `[错误] {message}`。原生未安装远端后端时保持本机 raw ffprobe 输出与既有交互。
//!
//! 路由 id：`probe`；截图模式可用环境变量 `FFMPEGFREEUI_RS_PROBE_FILE` 指定样本。

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use eframe::egui;

use ffmpegfreeui_rs_core::probe::{MediaInfo, parse_media_info_json};

use crate::events::UiCommand;
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
use crate::remote::probe::{ProbeBackend, ProbeRawData};
use crate::state::{AppState, FilePickerOwner};
use crate::theme;
use crate::time::Duration;
use crate::widgets;

/// 媒体信息按钮文案（语义对齐 3FUI `MB_打开文件.Text`；跨平台改写：ffprobe 不带 `.exe`）。
pub const OPEN_FILE_BUTTON_TEXT: &str =
    "调用 ffprobe 直接展示输出信息，可以把文件直接拖到下方区域；此功能不兼容转译模式！";

/// 未安装远端探针适配器时的中性中文错误。
const PROBE_ADAPTER_MISSING_MESSAGE: &str = "探针服务不可用";
/// 远端探测中重绘间隔（非阻塞轮询 `ProbeBackend::poll_probe_raw`）。
const REMOTE_PROBE_REPAINT_INTERVAL: Duration = Duration::from_millis(100);

/// 输出区空态文案（原生与远端共用）。
const OUTPUT_EMPTY_HINT: &str =
    "把文件直接拖到下方区域，或点击上方按钮打开文件；ffprobe 的原始输出会逐行显示在这里。";
/// 输出区运行中文案（原生与远端共用）。
const OUTPUT_RUNNING_HINT: &str = "正在解析…";
/// 输出区错误文案（原生与远端共用）。
const OUTPUT_ERROR_HINT: &str = "解析失败：见上方通知；可重新选择文件。";
/// 输出区悬停文案（原生与远端共用）。
const OUTPUT_HOVER_HINT: &str = "ffprobe 原始输出；可选择文本并按 Ctrl+C 复制，右键可复制全部";

/// 3FUI `Form_v6_媒体信息` ClientSize 883×645 / `ModernTextBox1` 843×563。
const PAGE_MAX_WIDTH: f32 = 883.0;
/// 输出区最小高度（窗口极矮时兜底；正常窗口下输出区吃满按钮下方剩余高度）。
const OUTPUT_HEIGHT_MIN: f32 = 200.0;

/// 输出区高度（页面不再套外层滚动，输出区作为唯一滚动容器占满剩余高度）。
fn output_area_height(available_height: f32) -> f32 {
    (available_height - 2.0).max(OUTPUT_HEIGHT_MIN)
}

/// 原生一次成功解析的结果（原始输出 + 解析后的结构，用于完成通知）。
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone)]
struct ProbeOutcome {
    path: PathBuf,
    raw: String,
    media: MediaInfo,
    ffprobe_path: PathBuf,
    elapsed: Duration,
}

/// 原生后台线程结果槽：`None` = 运行中，`Some` = 完成(Ok/Err)。
#[cfg(not(target_arch = "wasm32"))]
type WorkerSlot = Arc<Mutex<Option<Result<ProbeOutcome, String>>>>;

/// 原生逐行输出缓冲（后台线程写、UI 每帧读；与 3FUI `ModernTextBox1.AppendLine` 等价）。
#[cfg(not(target_arch = "wasm32"))]
type LiveLines = Arc<Mutex<Vec<String>>>;

/// 远端在途探测请求（`ProbeBackend::poll` 取结果；请求号用于丢弃迟到/被取代结果）。
struct RemoteProbeRequest {
    call_id: u64,
    path: String,
    backend: Arc<dyn ProbeBackend>,
}

/// 远端一帧渲染所需的只读视图。
struct RemoteView {
    loading: bool,
    error: Option<String>,
    lines: Vec<String>,
}

/// 探针页对外状态快照（e2e/测试诊断；不触发探测）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbePageSnapshot {
    /// 最近一次选择/请求的文件路径。
    pub path: Option<String>,
    /// 是否有在途远端探测。
    pub loading: bool,
    /// 最近一次错误（中文；成功/加载中为 `None`）。
    pub error: Option<String>,
    /// 是否有成功结果。
    pub has_result: bool,
    /// 原始 ffprobe stdout（成功时；未重排/未格式化）。
    pub raw: Option<String>,
    /// 所选功能解析出的 ffprobe 显示路径（成功时）。
    pub ffprobe: Option<String>,
    /// ffprobe 执行耗时（毫秒；成功时）。
    pub elapsed_ms: Option<u64>,
    /// 输出区实际展示的行（成功原始输出行；失败为 `[错误] …`；空态为空）。
    pub output_lines: Vec<String>,
}

/// 页面状态。
#[derive(Default)]
struct ProbePageState {
    /// 原生：后台任务槽（运行中非空）。
    #[cfg(not(target_arch = "wasm32"))]
    worker: Option<WorkerSlot>,
    /// 原生：后台任务开始时间（用于“正在解析”提示）。
    #[cfg(not(target_arch = "wasm32"))]
    worker_started: Option<Instant>,
    /// 原生：最近一次成功结果。
    #[cfg(not(target_arch = "wasm32"))]
    result: Option<ProbeOutcome>,
    /// 原生：最近一次错误。
    #[cfg(not(target_arch = "wasm32"))]
    error: Option<String>,
    /// 原生：已自动加载过的路径（避免重复触发）。
    #[cfg(not(target_arch = "wasm32"))]
    auto_loaded: Option<PathBuf>,
    /// 原生：流式输出行（3FUI 逐行追加；完成后保留最终内容）。
    #[cfg(not(target_arch = "wasm32"))]
    live: Option<LiveLines>,
    /// 原生：无头/容器/强制自研模式下的内置文件选择器。
    #[cfg(not(target_arch = "wasm32"))]
    picker: Option<FilePicker>,
    /// 远端：在途探测请求。
    remote_request: Option<RemoteProbeRequest>,
    /// 远端：成功结果（raw stdout + DTO 元数据）。
    remote_result: Option<ProbeRawData>,
    /// 远端：最近一次错误。
    remote_error: Option<String>,
    /// 远端：最近一次请求路径（e2e/诊断快照）。
    remote_path: Option<String>,
    /// 其它页面/测试带入的待探测路径（下一帧渲染消费）。
    pending_path: Option<String>,
}

fn page_state() -> MutexGuard<'static, ProbePageState> {
    static STATE: OnceLock<Mutex<ProbePageState>> = OnceLock::new();
    let mutex = STATE.get_or_init(|| Mutex::new(ProbePageState::default()));
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 行号文本（3FUI `ShowLineNumbers = True`；从 1 起）。
fn line_number_text(index: usize) -> String {
    format!("{:>4}", index + 1)
}

/// 原生：媒体信息页按「媒体信息」功能解析当前 ffprobe（启动/设置变化后读取运行时路径表）。
#[cfg(not(target_arch = "wasm32"))]
fn probe_path_inputs(state: &AppState) -> FfmpegPaths {
    state.feature_paths(FfmpegFeature::MediaInfo)
}

/// 3FUI `MB_打开文件`：整宽主题按钮（button_bg/hover/pressed + button_border）。
fn open_file_button(ui: &mut egui::Ui, theme: &theme::Theme, width: f32) -> egui::Response {
    let mut style =
        widgets::ButtonStyle::themed(theme, theme.font_body, Some(egui::CornerRadius::same(10)));
    style.text_color = Some(theme.button_text);
    style.stroke = Some(egui::Stroke::new(1.0, theme.button_border));
    widgets::surface_button_centered(ui, OPEN_FILE_BUTTON_TEXT, width, 32.0, style)
}

/// E2E 锚点（仅 `e2e` feature；生产构建不含）。
fn record_probe_anchor(name: &str, rect: egui::Rect) {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::record_control(name, rect);
    }
    #[cfg(not(feature = "e2e"))]
    {
        let _ = (name, rect);
    }
}

/// 读取探针页状态快照（e2e/测试诊断）。
#[must_use]
pub fn snapshot() -> ProbePageSnapshot {
    let page = page_state();
    let result = page.remote_result.as_ref();
    let output_lines = if let Some(result) = result {
        result.raw.lines().map(str::to_owned).collect()
    } else if let Some(error) = page.remote_error.as_deref() {
        vec![format!("[错误] {error}")]
    } else {
        Vec::new()
    };
    ProbePageSnapshot {
        path: page.remote_path.clone(),
        loading: page.remote_request.is_some(),
        error: page.remote_error.clone(),
        has_result: result.is_some(),
        raw: result.map(|result| result.raw.clone()),
        ffprobe: result.map(|result| result.ffprobe.clone()),
        elapsed_ms: result.map(|result| result.elapsed_ms),
        output_lines,
    }
}

/// 清空探测页状态（会话结束/测试隔离）。
pub fn reset() {
    let mut page = page_state();
    page.remote_request = None;
    page.remote_result = None;
    page.remote_error = None;
    page.remote_path = None;
    page.pending_path = None;
    #[cfg(not(target_arch = "wasm32"))]
    {
        page.worker = None;
        page.worker_started = None;
        page.result = None;
        page.error = None;
        page.auto_loaded = None;
        page.live = None;
        page.picker = None;
    }
}

/// 从其它页面/测试带入路径：下一帧渲染时开始探测（Web 经远端 `ProbeBackend`；原生走本机）。
pub fn request_probe(path: impl Into<String>) {
    page_state().pending_path = Some(path.into());
}

/// 与原生探针页一致的完成通知（本地解析 raw 统计流/章节；DTO 提供耗时与 ffprobe）。
fn completion_message(path: &str, media: &MediaInfo, data: &ProbeRawData) -> String {
    format!(
        "ffprobe 解析完成：{path}（{} 条流 / {} 个章节，耗时 {}ms；ffprobe：{}）",
        media.streams.len(),
        media.chapters.len(),
        data.elapsed_ms,
        data.ffprobe
    )
}

/// 经 `ProbeBackend::probe_raw` 发起远端 raw 探测（取代旧在途请求；失败/未安装→中文错误）。
fn start_remote_probe(path: String) {
    let backend = crate::remote::probe::probe_backend();
    let mut page = page_state();
    page.pending_path = None;
    page.remote_result = None;
    page.remote_error = None;
    page.remote_path = Some(path.clone());
    match backend {
        Some(backend) => {
            let call_id = backend.probe_raw(path.clone());
            page.remote_request = Some(RemoteProbeRequest {
                call_id,
                path,
                backend,
            });
        }
        None => {
            page.remote_request = None;
            page.remote_error = Some(PROBE_ADAPTER_MISSING_MESSAGE.to_owned());
        }
    }
}

/// 非阻塞轮询在途远端探测；只接受当前请求号的结果（迟到/被取代结果丢弃）。
fn poll_remote_probe(state: &mut AppState) {
    let current = {
        let page = page_state();
        page.remote_request.as_ref().map(|request| {
            (
                request.call_id,
                request.path.clone(),
                Arc::clone(&request.backend),
            )
        })
    };
    let Some((call_id, path, backend)) = current else {
        return;
    };
    let Some(result) = backend.poll_probe_raw(call_id) else {
        return;
    };
    let mut page = page_state();
    let is_current = page
        .remote_request
        .as_ref()
        .is_some_and(|request| request.call_id == call_id && request.path == path);
    if !is_current {
        return;
    }
    page.remote_request = None;
    match result {
        Ok(data) => match parse_media_info_json(&data.raw) {
            Ok(media) => {
                let message = completion_message(&path, &media, &data);
                page.remote_result = Some(data);
                page.remote_error = None;
                drop(page);
                state.info(message);
            }
            Err(error) => {
                let message = format!("解析 ffprobe JSON 失败：{error}");
                page.remote_result = None;
                page.remote_error = Some(message.clone());
                drop(page);
                state.error(format!("ffprobe 解析失败：{message}"));
            }
        },
        Err(message) => {
            page.remote_result = None;
            page.remote_error = Some(message.clone());
            drop(page);
            state.error(format!("ffprobe 解析失败：{message}"));
        }
    }
}

/// Web：打开远程 `FilePicker`（媒体根内异步浏览）；打开选择器时放弃在途探测。
fn open_probe_picker(state: &mut AppState) {
    if state.file_picker.is_some() {
        return;
    }
    {
        let mut page = page_state();
        page.remote_request = None;
    }
    let picker = FilePicker::new(FilePickerMode::OpenFiles, FilePicker::default_start_dir())
        .with_data_dir(state.data.root.clone());
    state.set_file_picker(FilePickerOwner::Probe, picker);
}

/// 显示本页的远程 `FilePicker`，返回确认的媒体路径（只消费 `FilePickerOwner::Probe`）。
fn show_probe_picker(state: &mut AppState, ctx: &egui::Context) -> Option<String> {
    let mut picker = state.take_file_picker(FilePickerOwner::Probe)?;
    match picker.show(ctx, &state.theme) {
        FilePickerAction::Open => {
            state.set_file_picker(FilePickerOwner::Probe, picker);
            None
        }
        FilePickerAction::Cancelled => None,
        FilePickerAction::Confirmed(outcome) => outcome
            .paths
            .into_iter()
            .next()
            .map(|path| path.to_string_lossy().into_owned()),
    }
}

/// 探针页远端分支：远程选择器 + 异步 raw 探测 + 原生同款输出区。
fn render_remote(state: &mut AppState, ui: &mut egui::Ui) {
    let theme = theme::current(ui.ctx());
    // 1) 其它页面/测试带入的路径。
    let pending = page_state().pending_path.take();
    if let Some(path) = pending {
        start_remote_probe(path);
    }
    // 2) 非阻塞轮询在途探测。
    poll_remote_probe(state);
    let view = {
        let page = page_state();
        let lines = if let Some(result) = page.remote_result.as_ref() {
            result.raw.lines().map(str::to_owned).collect()
        } else if let Some(error) = page.remote_error.as_deref() {
            vec![format!("[错误] {error}")]
        } else {
            Vec::new()
        };
        RemoteView {
            loading: page.remote_request.is_some(),
            error: page.remote_error.clone(),
            lines,
        }
    };

    ui.set_max_width(ui.available_width().min(PAGE_MAX_WIDTH));
    let button_width = ui.available_width();
    let open_button = open_file_button(ui, &theme, button_width);
    record_probe_anchor("probe.open", open_button.rect);
    let open_clicked = open_button.clicked();
    ui.add_space(10.0);
    if view.loading {
        ui.ctx()
            .request_repaint_after(REMOTE_PROBE_REPAINT_INTERVAL);
    }
    let output_height = output_area_height(ui.available_height());
    let output_response = output_box(
        ui,
        &view.lines,
        output_height,
        view.loading,
        view.error.as_deref(),
        &theme,
    );
    record_probe_anchor("probe.output", output_response.rect);

    // 本帧点击（下一帧呈现加载切换；egui 输入事件后重绘）。
    if open_clicked {
        open_probe_picker(state);
        ui.ctx().request_repaint();
    }
    // 远程 FilePicker：确认后开始探测。
    if let Some(path) = show_probe_picker(state, ui.ctx()) {
        start_remote_probe(path);
        ui.ctx().request_repaint();
    }
}

/// 页面入口：浏览器/安装远端 `ProbeBackend` 时走远端结构化探测；否则原生本机 ffprobe。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = cmd_tx;
        render_remote(state, ui);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if crate::remote::probe::probe_backend().is_some() {
            let _ = cmd_tx;
            render_remote(state, ui);
        } else {
            render_local(state, ui, cmd_tx);
        }
    }
}

// ===== 原生（非 wasm32）本机 ffprobe 实现 =====
// 探针页源审计（`task14_probe.rs`）以上方标记为界：公共/远端段不得引用本机进程/线程/文件系统 API。

#[cfg(not(target_arch = "wasm32"))]
use crate::native_picker;
#[cfg(not(target_arch = "wasm32"))]
use crate::time::Instant;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::probe::commands::media_info_args;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::process::{LineEvent, ProcessRunner, SpawnSpec, SystemProcessRunner};
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;

/// 原生页面：渲染本机 ffprobe 媒体信息页（raw 输出；无远端 `ProbeBackend` 时使用）。
#[cfg(not(target_arch = "wasm32"))]
fn render_local(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = theme::current(ui.ctx());
    // 截图模式：用环境变量指定样本文件，首帧自动开始解析（截图前有 2.5s 稳定期）。
    let auto_path = if state.screenshot.is_some() {
        std::env::var_os("FFMPEGFREEUI_RS_PROBE_FILE").map(PathBuf::from)
    } else {
        None
    };
    let dropped_path: Option<PathBuf> = ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .first()
            .map(|file| file.path().to_path_buf())
    });

    let mut page = page_state();
    // 其它页面/测试带入的路径（与拖放/选择器同等处理）。
    let mut requested_path: Option<PathBuf> = page.pending_path.take().map(PathBuf::from);

    // 1) 拖放 / 截图自动加载（3FUI：文件拖到输出区即开始）。
    if let Some(candidate) = dropped_path {
        if candidate.is_file() {
            requested_path = Some(candidate);
        }
    } else if page.worker.is_none()
        && let Some(candidate) = auto_path
        && candidate.is_file()
        && page.auto_loaded.as_deref() != Some(candidate.as_path())
    {
        page.auto_loaded = Some(candidate.clone());
        requested_path = Some(candidate);
    }

    // 2) 轮询后台结果。
    if let Some(worker) = page.worker.as_ref() {
        let finished = worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(result) = finished {
            page.worker = None;
            page.worker_started = None;
            match result {
                Ok(outcome) => {
                    state.info(format!(
                        "ffprobe 解析完成：{}（{} 条流 / {} 个章节，耗时 {:.0}ms；ffprobe：{}）",
                        outcome.path.display(),
                        outcome.media.streams.len(),
                        outcome.media.chapters.len(),
                        outcome.elapsed.as_secs_f64() * 1000.0,
                        outcome.ffprobe_path.display()
                    ));
                    page.error = None;
                    // 用完整 stdout 覆盖流式缓冲（确保与最终内容一致）。
                    if let Some(live) = &page.live
                        && let Ok(mut lines) = live.lock()
                    {
                        *lines = outcome.raw.lines().map(str::to_owned).collect();
                    }
                    page.result = Some(outcome);
                }
                Err(message) => {
                    state.error(format!("ffprobe 解析失败：{message}"));
                    if let Some(live) = &page.live
                        && let Ok(mut lines) = live.lock()
                    {
                        lines.push(format!("[错误] {message}"));
                    }
                    page.error = Some(message);
                }
            }
        }
    }
    let running = page.worker.is_some();
    if running {
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }

    let lines: Vec<String> = page
        .live
        .as_ref()
        .and_then(|live| live.lock().ok().map(|lines| lines.clone()))
        .unwrap_or_default();
    let error = page.error.clone();
    let mut pick_file = false;

    // 页面本身不再套外层滚动（原 `page_scroll` + 内层 `ScrollArea` 双滚动已移除），
    // 只有输出文本区是滚动容器；窗口高度变化时输出区随之伸缩。
    ui.set_max_width(ui.available_width().min(PAGE_MAX_WIDTH));
    // 3FUI `MB_打开文件`：整宽按钮，文案逐字。
    let button_width = ui.available_width();
    let button = open_file_button(ui, &theme, button_width);
    if button.clicked() {
        pick_file = true;
    }
    ui.add_space(10.0);

    // 输出区(3FUI `ModernTextBox1` Dock Fill)作为唯一滚动容器吃满按钮下方剩余高度。
    let output_height = output_area_height(ui.available_height());
    let _ = output_box(ui, &lines, output_height, running, error.as_deref(), &theme);

    // 内置文件选择器：强制自研策略下显示（桌面默认仍用系统原生对话框）。
    if let Some(mut picker) = page.picker.take() {
        match picker.show(ui.ctx(), &theme) {
            FilePickerAction::Open => page.picker = Some(picker),
            FilePickerAction::Cancelled => {}
            FilePickerAction::Confirmed(outcome) => {
                if let Some(path) = outcome.paths.into_iter().next() {
                    requested_path = Some(path);
                }
            }
        }
    }

    // 3) 文件选择：桌面默认系统原生对话框；无头/容器/强制自研模式改用内置选择器。
    if pick_file {
        if !native_picker::system_picker_available() {
            open_internal_probe_picker(state, &mut page);
        } else if let Some(path) = native_picker::pick_file(
            "选择媒体文件",
            &[
                (
                    "媒体文件",
                    &[
                        "mp4", "mkv", "mov", "avi", "flv", "webm", "ts", "m4a", "mp3", "flac",
                        "wav", "aac", "opus", "ogg", "srt", "ass",
                    ],
                ),
                ("所有文件", &["*"]),
            ],
        ) {
            requested_path = Some(path);
        }
    }

    if let Some(path) = requested_path {
        let paths = probe_path_inputs(state);
        start_analysis(&mut page, path, paths);
    }
}

/// 原生：无头/容器/强制自研模式：打开内置文件选择器选择媒体文件。
#[cfg(not(target_arch = "wasm32"))]
fn open_internal_probe_picker(state: &AppState, page: &mut ProbePageState) {
    if page.picker.is_some() {
        return;
    }
    page.picker = Some(
        FilePicker::new(FilePickerMode::OpenFiles, FilePicker::default_start_dir())
            .with_data_dir(state.data.root.clone()),
    );
}

/// 3FUI `ModernTextBox1` 等价输出区：单块只读文本 + 行号 + 内部滚动 + 右键复制。
///
/// 原生与远端 raw ffprobe 输出共用同一输出区、文案、行号/高亮/选择/复制与滚动行为
/// （`stick_to_bottom(true)`，与原生流式追加完成后保持底部一致）。
fn output_box(
    ui: &mut egui::Ui,
    lines: &[String],
    height: f32,
    running: bool,
    error: Option<&str>,
    theme: &theme::Theme,
) -> egui::Response {
    let texts = crate::components::output_area::OutputAreaTexts {
        empty_hint: OUTPUT_EMPTY_HINT,
        running_hint: OUTPUT_RUNNING_HINT,
        error_hint: OUTPUT_ERROR_HINT,
        hover_hint: OUTPUT_HOVER_HINT,
        copy_all_label: "复制全部",
        copy_all_e2e_anchor: Some("probe.copy_all"),
    };
    crate::components::output_area::show(
        ui,
        lines,
        height,
        running,
        error.is_some(),
        "probe-output-scroll",
        theme,
        texts,
        output_layout_job,
    )
}

/// 把逐行输出拼成一个 `LayoutJob`：每逻辑行 `行号 + 两个空格 + JSON 着色文本`。
///
/// 只给逻辑行首加行号；egui 自动换行后的续行不再重复行号（3FUI `ShowLineNumbers` 语义）。
fn output_layout_job(lines: &[String], theme: &theme::Theme) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::monospace(theme.font_mono);
    for (index, line) in lines.iter().enumerate() {
        job.append(
            &format!("{}  ", line_number_text(index)),
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: theme.line_number,
                ..Default::default()
            },
        );
        append_json_highlighted(&mut job, line, theme);
        job.append(
            "\n",
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: theme.text,
                ..Default::default()
            },
        );
    }
    job
}

/// 原生：启动后台 ffprobe 线程（清空上一轮输出与错误）。
#[cfg(not(target_arch = "wasm32"))]
fn start_analysis(page: &mut ProbePageState, path: PathBuf, paths: FfmpegPaths) {
    let slot: WorkerSlot = Arc::new(Mutex::new(None));
    let live: LiveLines = Arc::new(Mutex::new(Vec::new()));
    let thread_slot = Arc::clone(&slot);
    let thread_live = Arc::clone(&live);
    page.worker = Some(slot);
    page.worker_started = Some(Instant::now());
    page.result = None;
    page.error = None;
    page.live = Some(live);
    let task_path = path.clone();
    let spawned = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-ffprobe-page".to_string())
        .spawn(move || {
            let started = Instant::now();
            let result = run_ffprobe(task_path.clone(), paths, Arc::clone(&thread_live)).map(
                |(raw, media, ffprobe_path)| ProbeOutcome {
                    path: task_path,
                    raw,
                    media,
                    ffprobe_path,
                    elapsed: started.elapsed(),
                },
            );
            if let Ok(mut slot) = thread_slot.lock() {
                *slot = Some(result);
            }
        });
    if spawned.is_err() {
        page.worker = None;
        page.worker_started = None;
        page.error = Some("无法创建后台解析线程（请重试）".to_string());
    }
}

/// 原生：后台执行 ffprobe：逐行推入 `live`，返回 （原始输出, MediaInfo, ffprobe 路径）。
#[cfg(not(target_arch = "wasm32"))]
fn run_ffprobe(
    path: PathBuf,
    paths: FfmpegPaths,
    live: LiveLines,
) -> Result<(String, MediaInfo, PathBuf), String> {
    // 后台线程启动时已快照 MediaInfo 功能的 ffprobe 路径（探测中途设置变化不影响本次）。
    let ffprobe = paths.ffprobe;
    let runner = SystemProcessRunner;
    let spec = SpawnSpec {
        program: ffprobe.clone(),
        argv: media_info_args(&path),
        cwd: None,
        extra_redirect_progress: false,
    };
    let mut child = runner
        .spawn(spec)
        .map_err(|error| format!("启动 ffprobe 失败：{error}"))?;

    let push_line = |live: &LiveLines, text: &str| {
        if let Ok(mut lines) = live.lock() {
            lines.push(text.to_owned());
        }
    };

    let mut raw = String::new();
    let mut stderr = String::new();
    loop {
        match child
            .stdout_lines()
            .recv_timeout(Duration::from_millis(100))
        {
            Ok(LineEvent::Line(text)) | Ok(LineEvent::Truncated { text, .. }) => {
                push_line(&live, &text);
                raw.push_str(&text);
                raw.push('\n');
            }
            Ok(LineEvent::Error(message)) => {
                return Err(format!("读取 ffprobe 输出失败：{message}"));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    while let Ok(event) = child.stdout_lines().try_recv() {
                        if let LineEvent::Line(text) | LineEvent::Truncated { text, .. } = event {
                            push_line(&live, &text);
                            raw.push_str(&text);
                            raw.push('\n');
                        }
                    }
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    while let Ok(event) = child.stderr_events().try_recv() {
        if let LineEvent::Line(text) | LineEvent::Truncated { text, .. } = event {
            push_line(&live, &text);
            stderr.push_str(&text);
            stderr.push('\n');
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("等待 ffprobe 失败：{error}"))?;
    if !status.success() {
        let message = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("ffprobe 退出码非 0");
        return Err(message.trim().to_string());
    }
    let media = parse_media_info_json(&raw).map_err(|error| error.to_string())?;
    Ok((raw, media, ffprobe))
}

/// JSON 行语法高亮（键/字符串值/数字/布尔/标点分色；单行测试用）。
#[cfg(test)]
fn json_highlight_job(line: &str, theme: &theme::Theme) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    append_json_highlighted(&mut job, line, theme);
    job
}

/// 把一行 JSON 的着色片段追加到已有 `LayoutJob`（供单行测试与整块输出复用）。
fn append_json_highlighted(job: &mut egui::text::LayoutJob, line: &str, theme: &theme::Theme) {
    let font = egui::FontId::monospace(theme.font_mono);
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' {
            let start = index;
            index += 1;
            while index < chars.len() {
                if chars[index] == '\\' {
                    index += 2;
                    continue;
                }
                if chars[index] == '"' {
                    index += 1;
                    break;
                }
                index += 1;
            }
            let token: String = chars[start..index.min(chars.len())].iter().collect();
            // 判断是否为键：字符串后跳过空白遇到 ':'。
            let mut lookahead = index;
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            let is_key = lookahead < chars.len() && chars[lookahead] == ':';
            job.append(
                &token,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: if is_key {
                        theme.completed
                    } else {
                        theme.success
                    },
                    ..Default::default()
                },
            );
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '-' && index + 1 < chars.len() && chars[index + 1].is_ascii_digit())
        {
            let start = index;
            while index < chars.len()
                && (chars[index].is_ascii_digit()
                    || matches!(chars[index], '.' | '-' | '+' | 'e' | 'E'))
            {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            job.append(
                &token,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: theme.warning,
                    ..Default::default()
                },
            );
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_alphabetic() {
                index += 1;
            }
            let word: String = chars[start..index].iter().collect();
            let color = match word.as_str() {
                "true" | "false" | "null" => theme.paused,
                _ => theme.text,
            };
            job.append(
                &word,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color,
                    ..Default::default()
                },
            );
            continue;
        }
        let mut text = String::new();
        text.push(ch);
        job.append(
            &text,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: theme.text_secondary,
                ..Default::default()
            },
        );
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fixture_raw() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/probe_media_info.json");
        std::fs::read_to_string(&path).expect("读取 probe_media_info.json 失败")
    }

    #[test]
    fn internal_probe_picker_opens_builtin_picker() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-probe-picker-{}",
            std::process::id()
        ));
        let state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(root.clone()),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        let mut page = ProbePageState::default();
        open_internal_probe_picker(&state, &mut page);
        assert!(
            page.picker
                .as_ref()
                .is_some_and(|picker| !picker.is_save_mode())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn output_area_fills_remaining_height() {
        // 页面只有输出区一个滚动容器；输出区高度吃满按钮下方剩余空间，
        // 不再固定 Designer 的 563 高，也不依赖外层页面滚动。
        assert_eq!(output_area_height(120.0), OUTPUT_HEIGHT_MIN);
        assert_eq!(output_area_height(300.0), 298.0);
        assert!(output_area_height(900.0) > 800.0);
    }

    #[test]
    fn line_numbers_start_at_one_and_are_padded() {
        assert_eq!(line_number_text(0), "   1");
        assert_eq!(line_number_text(9), "  10");
        assert_eq!(line_number_text(999), "1000");
    }

    #[test]
    fn media_info_args_keep_original_ffprobe_call() {
        // 3FUI 媒体信息页的调用逻辑保留：仍以 JSON 模式调用 ffprobe（结构化解析依赖它）。
        let args = media_info_args(Path::new("/tmp/sample.mkv"));
        assert!(args.iter().any(|arg| arg == "-show_format"));
        assert!(args.iter().any(|arg| arg == "-show_streams"));
        assert!(args.iter().any(|arg| arg == "-show_chapters"));
        assert!(args.iter().any(|arg| arg == "json"));
    }

    #[test]
    fn json_highlight_colors_keys_values_and_numbers() {
        let theme = theme::Theme::dark();
        let job = json_highlight_job("    \"codec_name\": \"av1\",", &theme);
        assert!(job.sections.len() >= 3, "应有键/值/标点多个着色段");
        assert!(
            job.sections
                .iter()
                .any(|section| section.format.color == theme.completed)
        );
        assert!(
            job.sections
                .iter()
                .any(|section| section.format.color == theme.success)
        );
        let job = json_highlight_job("  \"duration\": \"3.023000\",", &theme);
        assert!(
            job.sections
                .iter()
                .any(|section| section.format.color == theme.success)
        );
        let empty = json_highlight_job("", &theme);
        assert!(empty.sections.is_empty());
    }

    #[test]
    fn output_layout_has_line_number_only_at_logical_line_start() {
        let theme = theme::Theme::dark();
        let long = "x".repeat(4000);
        let job = output_layout_job(&[long.clone(), "second".to_owned()], &theme);
        assert!(
            job.text.starts_with("   1  "),
            "首行应有行号：{:?}",
            &job.text[..20]
        );
        assert!(job.text.contains("\n   2  second\n"), "第二逻辑行应有行号");
        assert_eq!(
            job.text.matches("   1  ").count(),
            1,
            "长行换行后不得重复行号"
        );
    }

    #[test]
    fn output_text_supports_selection_and_copy() {
        // 3FUI `ModernTextBox`(LakeUI ModernTextBox.vb:1540-1544)支持选择 + Ctrl+C；
        // 回归：不能退回「只能右键复制全部」的不可选标签。
        let theme = theme::Theme::dark();
        let lines: Vec<String> = vec![
            "{".to_owned(),
            "  \"streams\": [{".to_owned(),
            "    \"codec_name\": \"av1\"".to_owned(),
            "  }]".to_owned(),
            "}".to_owned(),
        ];
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0));
        let run = |events: Vec<egui::Event>, time: f64| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = output_box(ui, &lines, 563.0, false, None, &theme);
            });
            output.textures_delta.clear();
            output
        };
        // 首帧建立控件矩形；随后在输出区拖选，再发 Copy。
        let _ = run(Vec::new(), 0.0);
        let start = egui::pos2(30.0, 20.0);
        let end = egui::pos2(420.0, 100.0);
        let _ = run(
            vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            0.1,
        );
        let _ = run(
            vec![
                egui::Event::PointerMoved(end),
                egui::Event::PointerButton {
                    pos: end,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            0.2,
        );
        let output = run(vec![egui::Event::Copy], 0.3);
        let copied = output
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            });
        let copied = copied.expect("拖选后 Ctrl+C 应产生 CopyText 命令");
        assert!(
            !copied.trim().is_empty() && copied.contains("streams"),
            "CopyText 应包含选中的 ffprobe 输出：{copied:?}"
        );
    }

    /// 3FUI 结构断言：整宽说明按钮 + 单块输出区；不再有路径框/Tab/结构化树。
    #[test]
    fn render_matches_3fui_single_output_structure() {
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
            for shape in &output.shapes {
                walk(&shape.shape, &mut texts);
            }
            texts
        }

        let root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-probe-test-{}", std::process::id()));
        let mut state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        // 空态：按钮文案 + 拖放提示，不应出现旧结构。
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input.clone(), |ui| {
            render(&mut state, ui, &cmd_tx);
        });
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(
            texts.iter().any(|text| text == OPEN_FILE_BUTTON_TEXT),
            "应渲染媒体信息整宽按钮文案：{texts:#?}"
        );
        // 跨平台措辞——Linux 不写 ffprobe.exe；文案语义不变。
        assert!(OPEN_FILE_BUTTON_TEXT.contains("ffprobe"));
        assert!(!OPEN_FILE_BUTTON_TEXT.contains(".exe"));
        assert!(OPEN_FILE_BUTTON_TEXT.contains("不兼容转译模式"));
        for old in [
            "结构化视图",
            "原始输出（JSON + 高亮）",
            "选择媒体文件",
            "解析",
            "清空",
            "使用说明",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(old)),
                "旧结构控件「{old}」应已移除：{texts:#?}"
            );
        }

        // 有结果：原始输出逐行显示（含行号 1）且不再有结构树字段分组。
        let raw = fixture_raw();
        let media = parse_media_info_json(&raw).expect("fixture 可解析");
        {
            let mut page = page_state();
            page.result = Some(ProbeOutcome {
                path: PathBuf::from("/tmp/sample.mkv"),
                raw: raw.clone(),
                media,
                ffprobe_path: PathBuf::from("/usr/bin/ffprobe"),
                elapsed: Duration::from_millis(12),
            });
            page.live = Some(Arc::new(Mutex::new(
                raw.lines().map(str::to_owned).collect(),
            )));
            page.error = None;
        }
        let mut output = ctx.run_ui(input, |ui| {
            render(&mut state, ui, &cmd_tx);
        });
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("   1  {") && text.contains("\n   2  ")),
            "应显示行号 1/2（行号与 JSON 同一可选文本块）：{texts:#?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("\"codec_long_name\"")),
            "应显示 ffprobe 原始 JSON 输出：{texts:#?}"
        );
        for old in [
            "容器格式",
            "视频流（",
            "章节（",
            "复制结构化摘要",
            "复制 ffprobe 命令",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(old)),
                "结构化树/摘要控件「{old}」应已移除：{texts:#?}"
            );
        }

        // 清理静态状态，避免影响其他测试。
        let mut page = page_state();
        page.result = None;
        page.live = None;
        page.error = None;
    }

    #[test]
    fn media_info_uses_media_info_feature() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-probe-feature-test-{}-{}",
            std::process::id(),
            line!()
        ));
        let mut state = AppState::new(DataPaths::from_root(root.join("data")), Settings::default());
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::MediaInfo, Some("/media/ffmpeg"));
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/primary/ffmpeg"));
        let paths = probe_path_inputs(&state);
        assert_eq!(
            paths.ffprobe,
            PathBuf::from("/media/ffmpeg/ffprobe"),
            "媒体信息页必须使用「媒体信息」功能的 ffprobe"
        );
        assert_eq!(paths.ffmpeg, PathBuf::from("/media/ffmpeg/ffmpeg"));
        assert_ne!(
            paths.ffprobe,
            PathBuf::from("/primary/ffmpeg/ffprobe"),
            "不得回退到主要编码任务的 ffprobe"
        );
    }

    /// 媒体信息页整宽「打开文件」按钮：保持尺寸/描边不变，背景按主题
    /// button_bg/hover/pressed 切换（不再被固定 `.fill(theme.button_bg)` 覆盖）。
    #[test]
    fn open_file_button_has_hover_and_pressed_surface() {
        fn rect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
            fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
                match shape {
                    egui::Shape::Rect(rect) => out.push(rect.clone()),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut shapes = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut shapes);
            }
            shapes
        }
        for mut theme in [theme::Theme::dark(), theme::Theme::light()] {
            let ctx = egui::Context::default();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let input = |events| egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input(Vec::new()), |ui| {
                rect = open_file_button(ui, &theme, 300.0).rect;
            });
            output.textures_delta.clear();
            let has_fill = |output: &egui::FullOutput, fill| {
                rect_shapes(output)
                    .iter()
                    .any(|shape| shape.rect == rect && shape.fill == fill)
            };
            assert!(
                has_fill(&output, theme.button_bg),
                "打开文件按钮常态应为 button_bg"
            );
            let center = rect.center();
            let mut output = ctx.run_ui(input(vec![egui::Event::PointerMoved(center)]), |ui| {
                let _ = open_file_button(ui, &theme, 300.0);
            });
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_bg_hover),
                "打开文件按钮 hover 应为 button_bg_hover"
            );
            let mut output = ctx.run_ui(
                input(vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]),
                |ui| {
                    let _ = open_file_button(ui, &theme, 300.0);
                },
            );
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_bg_pressed),
                "打开文件按钮 pressed 应为 button_bg_pressed"
            );
        }
    }

    /// 回归：探针页整宽「打开文件」按钮标签应水平居中。
    ///
    /// 旧实现 `surface_button` 在纵向布局下将标签左对齐；与 v0.11.0 截图/视觉不符。
    #[test]
    fn open_file_button_label_is_centered() {
        fn text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
                match shape {
                    egui::Shape::Text(text) => out.push((
                        text.galley.text().to_owned(),
                        text.galley.rect.translate(text.pos.to_vec2()),
                    )),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut rects = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut rects);
            }
            rects
        }
        for theme in [theme::Theme::dark(), theme::Theme::light()] {
            let ctx = egui::Context::default();
            theme.apply(&ctx, 1.0);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 600.0),
                )),
                ..Default::default()
            };
            let mut button_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui| {
                button_rect = open_file_button(ui, &theme, 883.0).rect;
            });
            output.textures_delta.clear();
            let label = text_rects(&output)
                .into_iter()
                .find(|(text, _)| text == OPEN_FILE_BUTTON_TEXT)
                .map(|(_, rect)| rect)
                .expect("探针打开文件按钮应绘制提示标签");
            assert!(
                (label.center().x - button_rect.center().x).abs() <= 1.5,
                "探针打开文件按钮标签应居中：label={label:?} button={button_rect:?}"
            );
        }
    }
}
