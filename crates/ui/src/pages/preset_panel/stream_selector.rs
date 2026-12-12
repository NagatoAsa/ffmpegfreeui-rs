//! 可视化媒体流选择器（C5）。
//!
//! 事实源：`FFmpegFreeUI/界面 v6 参数面板/Form_v6_媒体流选择器.vb` 与
//! `Form_v6_媒体流选择器.Designer.vb`。本模块提供：
//! - [`StreamProbeState`]：app 后台 ffprobe 线程与 UI 之间的共享快照状态；
//! - [`StreamSelectorState`]：窗口打开/文件/勾选/全选标志/待写回文本；
//! - [`show`]：665×462 模态窗口（顶部三全选、列表、底部打开/重置/确认），
//!   拖放任意位置读取、Esc/关闭取消探测；
//! - 纯函数式写回：按勾选生成 `0:v:0,0:v:1` 并拆成现有 `Vec<String>` 字段。
//!
//! 与 3FUI 的差异（白名单）：
//! - 3FUI 是 WinForms 独立窗体；这里用 `egui::Window`，标题与控件尺寸按 Designer；
//! - 列表底部 title 在深色主题沿用 3FUI 白色 α120；浅色主题改用现有 weak token 保持可读；
//! - 键盘选择/勾选（方向键、Space、Enter/+/-、Tab、整行选中态）未做；双击整行切换已按 3FUI
//!   `ItemDoubleClick` 实现（见 [`pointer_double_click_pos`]）。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use eframe::egui;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::probe::streams::{
    format_stream_item, parse_ffprobe_stream_output, parse_selection, StreamKind,
    StreamSelectorData,
};

use crate::events::UiCommand;
use crate::pages::tools::host;
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;

/// 窗口标题（Designer `Text = "v6 媒体流选择器"`）。
pub const STREAM_SELECTOR_TITLE: &str = "v6 媒体流选择器";
/// 3FUI 窗体 ClientSize（Designer:260）。
pub const STREAM_SELECTOR_SIZE: [f32; 2] = [665.0, 462.0];
/// 3FUI 列表 ClientSize（Designer:98）。
pub const STREAM_SELECTOR_LIST_SIZE: [f32; 2] = [641.0, 378.0];
/// 3FUI 顶部/底部面板高度（Designer:115,195）。
pub const STREAM_SELECTOR_PANEL_HEIGHT: f32 = 30.0;
/// 3FUI 按钮内边距/间距（Designer 10px 分隔）。
pub const STREAM_SELECTOR_BUTTON_GAP: f32 = 10.0;
/// 列表空态文案（3FUI `显示流信息`）。
pub const NO_STREAMS_HINT: &str = "未找到可选择的媒体流";
/// 无输出文案（3FUI `显示流信息`，IndianRed）。
pub const EMPTY_OUTPUT_HINT: &str = "ffprobe 未输出任何信息";
/// 读取提示统一色（`Color.IndianRed`）。
///
/// 3FUI `显示读取提示` 先调用 `显示流信息(空列表)` 生成唯一的 IndianRed 项，再把该项文本换成
/// 「正在读取媒体流…」/失败/超时文案（`Form_v6_媒体流选择器.vb:188-205`），所以 loading/失败/
/// 超时/空输出四类提示都是 IndianRed。浅色主题白名单：3FUI 固定色不随主题变化，IndianRed
/// 在白底对比度约 4.0:1，保持逐字一致而不改弱色 token。
pub const PROBE_HINT_COLOR: egui::Color32 = egui::Color32::from_rgb(205, 92, 92);
/// 读取中提示（3FUI `开始读取`）。
pub const LOADING_HINT: &str = "正在读取媒体流…";
/// 分组固定色（3FUI `Color.CornflowerBlue` / `MediumPurple` / `OliveDrab`）。
pub const VIDEO_GROUP_COLOR: egui::Color32 = egui::Color32::from_rgb(100, 149, 237);
/// 音频分组固定色（MediumPurple）。
pub const AUDIO_GROUP_COLOR: egui::Color32 = egui::Color32::from_rgb(147, 112, 219);
/// 字幕分组固定色（OliveDrab）。
pub const SUBTITLE_GROUP_COLOR: egui::Color32 = egui::Color32::from_rgb(107, 142, 35);

// ---------------------------------------------------------------------------
// 后台探测状态（app 线程写，UI 每帧读）
// ---------------------------------------------------------------------------

/// 一次媒体流探测的快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StreamProbeSnapshot {
    /// 尚未读取任何文件（3FUI 打开时列表为空）。
    #[default]
    Idle,
    /// 正在读取（3FUI 列表首项显示 [`LOADING_HINT`]）。
    Loading,
    /// 读取完成（可能没有任何流）。
    Ready(StreamSelectorData),
    /// ffprobe 成功退出但没有任何输出（3FUI 显示 [`EMPTY_OUTPUT_HINT`]）。
    EmptyOutput,
    /// 读取失败（文案已按 3FUI 逐字生成）。
    Error(String),
    /// 已取消（窗口关闭/换文件；不显示提示）。
    Cancelled,
}

/// app 宿主媒体流探测线程与 UI 之间的共享状态。
#[derive(Debug, Default)]
pub struct StreamProbeState {
    snapshot: Mutex<StreamProbeSnapshot>,
    cancel: AtomicBool,
    /// 后台 ffprobe 子进程 pid（0 = 无进程）；宿主取消时可立即对进程组发 SIGKILL。
    child_pid: AtomicU32,
}

impl StreamProbeState {
    /// 新状态（Idle）。
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 演示/测试用：直接以 Ready 数据构造（不启动进程）。
    #[must_use]
    pub fn from_ready(data: StreamSelectorData) -> Arc<Self> {
        Arc::new(Self {
            snapshot: Mutex::new(StreamProbeSnapshot::Ready(data)),
            cancel: AtomicBool::new(false),
            child_pid: AtomicU32::new(0),
        })
    }

    /// 测试/演示用：直接以错误构造。
    #[must_use]
    pub fn from_error(message: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            snapshot: Mutex::new(StreamProbeSnapshot::Error(message.into())),
            cancel: AtomicBool::new(false),
            child_pid: AtomicU32::new(0),
        })
    }

    /// 当前快照。
    #[must_use]
    pub fn snapshot(&self) -> StreamProbeSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 是否已请求取消。
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 开始读取（取消标志复位、快照置 Loading）。
    pub fn begin(&self) {
        self.cancel.store(false, Ordering::SeqCst);
        self.set(StreamProbeSnapshot::Loading);
    }

    /// 成功读取到结果；若已请求取消则不覆盖 Cancelled。
    pub fn ready(&self, data: StreamSelectorData) {
        if !self.cancel_requested() {
            self.set(StreamProbeSnapshot::Ready(data));
        }
    }

    /// ffprobe 成功但没有输出。
    pub fn empty_output(&self) {
        if !self.cancel_requested() {
            self.set(StreamProbeSnapshot::EmptyOutput);
        }
    }

    /// 读取失败。
    pub fn error(&self, message: impl Into<String>) {
        if !self.cancel_requested() {
            self.set(StreamProbeSnapshot::Error(message.into()));
        }
    }

    /// 记录后台 ffprobe 子进程 pid（0 = 无进程）。
    pub fn set_child_pid(&self, pid: u32) {
        self.child_pid.store(pid, Ordering::SeqCst);
    }

    /// 当前后台 ffprobe 子进程 pid（0 = 无进程）。
    #[must_use]
    pub fn child_pid(&self) -> u32 {
        self.child_pid.load(Ordering::SeqCst)
    }

    /// 子进程退出/被回收后清空 pid。
    pub fn clear_child_pid(&self) {
        self.child_pid.store(0, Ordering::SeqCst);
    }

    /// 请求取消（后台轮询线程负责杀进程组；不立即改快照）。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 立即取消（窗口关闭/换文件）：置取消标志并把快照标为 Cancelled。
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.set(StreamProbeSnapshot::Cancelled);
    }

    fn set(&self, snapshot: StreamProbeSnapshot) {
        if let Ok(mut guard) = self.snapshot.lock() {
            *guard = snapshot;
        }
    }
}

/// 当前应显示的单条提示（loading/error/empty output；无提示返回 `None`）。
#[must_use]
pub fn probe_status_text(snapshot: &StreamProbeSnapshot) -> Option<&str> {
    match snapshot {
        StreamProbeSnapshot::Loading => Some(LOADING_HINT),
        StreamProbeSnapshot::EmptyOutput => Some(EMPTY_OUTPUT_HINT),
        StreamProbeSnapshot::Error(message) => Some(message),
        StreamProbeSnapshot::Idle
        | StreamProbeSnapshot::Ready(_)
        | StreamProbeSnapshot::Cancelled => None,
    }
}

// ---------------------------------------------------------------------------
// 选择状态
// ---------------------------------------------------------------------------

/// 一个流类型的当前勾选索引集合。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamSelection {
    /// 视频流索引。
    pub video: HashSet<usize>,
    /// 音频流索引。
    pub audio: HashSet<usize>,
    /// 字幕流索引。
    pub subtitle: HashSet<usize>,
}

impl StreamSelection {
    fn get(&self, kind: StreamKind) -> &HashSet<usize> {
        match kind {
            StreamKind::Video => &self.video,
            StreamKind::Audio => &self.audio,
            StreamKind::Subtitle => &self.subtitle,
        }
    }

    fn get_mut(&mut self, kind: StreamKind) -> &mut HashSet<usize> {
        match kind {
            StreamKind::Video => &mut self.video,
            StreamKind::Audio => &mut self.audio,
            StreamKind::Subtitle => &mut self.subtitle,
        }
    }

    /// 指定类型是否勾选。
    #[must_use]
    pub fn contains(&self, kind: StreamKind, index: usize) -> bool {
        self.get(kind).contains(&index)
    }

    /// 设置某条流的勾选状态。
    pub fn set(&mut self, kind: StreamKind, index: usize, checked: bool) {
        if checked {
            self.get_mut(kind).insert(index);
        } else {
            self.get_mut(kind).remove(&index);
        }
    }

    /// 清空三类勾选。
    pub fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.subtitle.clear();
    }

    fn indices(&self, kind: StreamKind) -> Vec<usize> {
        let mut indices: Vec<usize> = self.get(kind).iter().copied().collect();
        indices.sort_unstable();
        indices
    }
}

/// 选择器窗口状态（存放于 [`AppState`]）。
#[derive(Debug, Default)]
pub struct StreamSelectorState {
    /// 窗口是否打开。
    pub open: bool,
    /// 当前读取的媒体文件（3FUI 不显示路径，仅用于拖放/重读）。
    pub file_path: Option<PathBuf>,
    /// 当前后台探测状态。
    pub probe: Option<Arc<StreamProbeState>>,
    /// 文件索引（打开时固定传 `"0"`，3FUI `写回` 用）。
    pub file_index: String,
    /// 初始文本解析出的视频已选集合（3FUI `视频已选`；重读文件时复用）。
    pub initial_video: HashSet<usize>,
    /// 初始文本解析出的音频已选集合。
    pub initial_audio: HashSet<usize>,
    /// 初始文本解析出的字幕已选集合。
    pub initial_subtitle: HashSet<usize>,
    /// 初始文本是否 `0:v`/`0:v?` 全选。
    pub video_all: bool,
    /// 初始文本是否 `0:a`/`0:a?` 全选。
    pub audio_all: bool,
    /// 初始文本是否 `0:s`/`0:s?` 全选。
    pub subtitle_all: bool,
    /// 当前列表的勾选状态（用户点击后与初始集合分离，与 3FUI 列表项一致）。
    pub checked: StreamSelection,
    /// Ready 数据是否已应用到当前勾选状态（避免每帧覆盖用户勾选）。
    pub data_applied: bool,
    /// 演示数据是否已注入（`FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO=1` 只注入一次）。
    pub demo_injected: bool,
}

impl StreamSelectorState {
    /// 打开窗口并按当前三个文本框解析已选（3FUI 构造参数）。
    ///
    /// 不传初始媒体文件：3FUI 打开时列表为空，等「打开文件」/拖放后才读取。
    pub fn open_with(
        &mut self,
        file_index: &str,
        video_text: &str,
        audio_text: &str,
        subtitle_text: &str,
    ) {
        self.cancel_probe();
        self.open = true;
        self.file_path = None;
        self.probe = None;
        self.file_index = if file_index.is_empty() {
            "0".to_owned()
        } else {
            file_index.to_owned()
        };
        (self.initial_video, self.video_all) =
            parse_selection(video_text, &self.file_index, StreamKind::Video);
        (self.initial_audio, self.audio_all) =
            parse_selection(audio_text, &self.file_index, StreamKind::Audio);
        (self.initial_subtitle, self.subtitle_all) =
            parse_selection(subtitle_text, &self.file_index, StreamKind::Subtitle);
        self.checked.clear();
        self.data_applied = false;
    }

    /// 截图/演示：打开窗口并注入一份多轨示例数据。
    pub fn open_demo(&mut self) {
        let data = parse_ffprobe_stream_output(DEMO_OUTPUT).unwrap_or_default();
        self.cancel_probe();
        self.open = true;
        self.file_path = Some(PathBuf::from("/media/samples/演示多轨媒体.mkv"));
        self.file_index = "0".to_owned();
        self.initial_video = HashSet::from([0, 1]);
        self.initial_audio = HashSet::from([0]);
        self.initial_subtitle = HashSet::from([0]);
        self.video_all = false;
        self.audio_all = false;
        self.subtitle_all = false;
        self.checked = StreamSelection::default();
        self.apply_initial_selection(&data);
        self.data_applied = true;
        self.probe = Some(StreamProbeState::from_ready(data));
        self.demo_injected = true;
    }

    /// 开始读取指定文件（3FUI `开始读取`）。
    pub fn start_file(&mut self, path: PathBuf, cmd_tx: &Sender<UiCommand>) {
        self.cancel_probe();
        self.file_path = Some(path.clone());
        self.checked.clear();
        self.data_applied = false;
        let Some(host) = host() else {
            self.probe = None;
            let _ = cmd_tx.send(UiCommand::notify("媒体流探测不可用：当前未连接工具运行器"));
            return;
        };
        match host.start_stream_probe(path) {
            Some(probe) => self.probe = Some(probe),
            None => {
                self.probe = None;
                let _ = cmd_tx.send(UiCommand::notify("媒体流探测不可用：当前未连接工具运行器"));
            }
        }
    }

    /// 每帧轮询探测状态；Ready 首次到达时按初始选择勾选（3FUI `显示流信息`）。
    pub fn poll(&mut self) {
        let Some(probe) = self.probe.as_ref() else {
            return;
        };
        let snapshot = probe.snapshot();
        match snapshot {
            StreamProbeSnapshot::Loading => {
                self.checked.clear();
                self.data_applied = false;
            }
            StreamProbeSnapshot::Ready(data) => {
                if !self.data_applied {
                    self.checked.clear();
                    self.apply_initial_selection(&data);
                    self.data_applied = true;
                }
            }
            StreamProbeSnapshot::EmptyOutput
            | StreamProbeSnapshot::Error(_)
            | StreamProbeSnapshot::Cancelled => {
                self.checked.clear();
                self.data_applied = false;
            }
            StreamProbeSnapshot::Idle => {}
        }
    }

    /// 当前探测到的数据（仅 Ready）。
    #[must_use]
    pub fn data(&self) -> Option<StreamSelectorData> {
        match self.probe.as_ref()?.snapshot() {
            StreamProbeSnapshot::Ready(data) => Some(data),
            _ => None,
        }
    }

    /// 当前快照（无探测时为 Idle）。
    #[must_use]
    pub fn snapshot(&self) -> StreamProbeSnapshot {
        self.probe
            .as_ref()
            .map(|probe| probe.snapshot())
            .unwrap_or_default()
    }

    /// 全选某一类型的当前列表项（3FUI `设置全部(列表项, True)`）。
    pub fn select_all(&mut self, kind: StreamKind) {
        if let Some(data) = self.data() {
            let len = data.group(kind).len();
            let selection = self.checked.get_mut(kind);
            for index in 0..len {
                selection.insert(index);
            }
        }
    }

    /// 重置三类勾选（3FUI `设置全部(全部列表项, False)`）。
    pub fn reset(&mut self) {
        self.checked.clear();
    }

    /// 切换单条流（3FUI 双击列表项）。
    pub fn toggle(&mut self, kind: StreamKind, index: usize) {
        let checked = !self.checked.contains(kind, index);
        self.checked.set(kind, index, checked);
    }

    /// 确认写回：把三类勾选文本写入当前预设字段（3FUI `写回`）。
    ///
    /// 我方字段是 `Vec<String>`，与流控制文本框的逗号分割语义保持一致：
    /// 每个勾选的流是一个元素，文本框 `join(",")` 后与 3FUI 的单个 target.Text 相同。
    pub fn writeback(&self, preset: &mut PresetV6) {
        preset.stream_video_map = selection_vec(&self.file_index, StreamKind::Video, &self.checked);
        preset.stream_audio_map = selection_vec(&self.file_index, StreamKind::Audio, &self.checked);
        preset.stream_subtitle_map =
            selection_vec(&self.file_index, StreamKind::Subtitle, &self.checked);
    }

    /// 关闭窗口并取消正在进行的探测（3FUI `OnFormClosed → 取消读取`）。
    pub fn close(&mut self) {
        self.cancel_probe();
        self.open = false;
        self.probe = None;
    }

    fn cancel_probe(&mut self) {
        if let Some(probe) = self.probe.take() {
            probe.cancel();
        }
        if let Some(host) = host() {
            host.cancel_stream_probe();
        }
    }

    fn apply_initial_selection(&mut self, data: &StreamSelectorData) {
        for kind in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
            let (initial, all) = match kind {
                StreamKind::Video => (&self.initial_video, self.video_all),
                StreamKind::Audio => (&self.initial_audio, self.audio_all),
                StreamKind::Subtitle => (&self.initial_subtitle, self.subtitle_all),
            };
            let selection = self.checked.get_mut(kind);
            for index in 0..data.group(kind).len() {
                if all || initial.contains(&index) {
                    selection.insert(index);
                }
            }
        }
    }
}

fn selection_vec(file_index: &str, kind: StreamKind, checked: &StreamSelection) -> Vec<String> {
    checked
        .indices(kind)
        .into_iter()
        .map(|index| format!("{file_index}:{}:{index}", kind.code()))
        .collect()
}

// ---------------------------------------------------------------------------
// 渲染
// ---------------------------------------------------------------------------

/// 渲染选择器窗口（由 app 每帧调用；未打开时无操作）。
pub fn show(state: &mut AppState, ctx: &egui::Context, cmd_tx: &Sender<UiCommand>) {
    if !state.stream_selector.open {
        return;
    }
    let mut selector = std::mem::take(&mut state.stream_selector);
    selector.poll();

    let theme = state.theme;
    let mut window_open = selector.open;
    let mut confirm = false;
    let mut open_file = false;
    let mut select_all: Option<StreamKind> = None;
    let mut reset = false;

    let window_response = egui::Window::new(STREAM_SELECTOR_TITLE)
        .id(egui::Id::unique("ffmpegfreeui-rs-stream-selector"))
        .open(&mut window_open)
        .collapsible(false)
        .resizable(true)
        .default_size(egui::vec2(STREAM_SELECTOR_SIZE[0], STREAM_SELECTOR_SIZE[1]))
        .min_size(egui::vec2(640.0, 360.0))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .frame(selector_frame(&theme))
        .show(ctx, |ui| {
            ui.set_width(STREAM_SELECTOR_LIST_SIZE[0]);
            ui.spacing_mut().item_spacing.y = 0.0;

            // 顶部面板：三个 100×30「全选」，左对齐、间距 10（Designer:101-180）。
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = STREAM_SELECTOR_BUTTON_GAP;
                if selector_button(ui, "全选视频", 100.0).clicked() {
                    select_all = Some(StreamKind::Video);
                }
                if selector_button(ui, "全选音频", 100.0).clicked() {
                    select_all = Some(StreamKind::Audio);
                }
                if selector_button(ui, "全选字幕", 100.0).clicked() {
                    select_all = Some(StreamKind::Subtitle);
                }
            });

            // 列表：641×378（Designer:89-99）。
            egui::Frame::NONE
                .inner_margin(egui::Margin::ZERO)
                .show(ui, |ui| {
                    ui.set_width(STREAM_SELECTOR_LIST_SIZE[0]);
                    egui::ScrollArea::vertical()
                        .id_salt("ffmpegfreeui-rs-stream-selector-list")
                        .max_height(STREAM_SELECTOR_LIST_SIZE[1])
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            render_list(ui, &mut selector, &theme);
                        });
                });

            // 底部面板：打开文件 / 重置选择（左） + 确认选择（右）。
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = STREAM_SELECTOR_BUTTON_GAP;
                if selector_button(ui, "打开文件", 100.0).clicked() {
                    open_file = true;
                }
                if selector_button(ui, "重置选择", 100.0).clicked() {
                    reset = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let enabled = !matches!(selector.snapshot(), StreamProbeSnapshot::Loading);
                    if ui
                        .add_enabled(enabled, selector_button_widget(&theme, "确认选择", 120.0))
                        .clicked()
                    {
                        confirm = true;
                    }
                });
            });
        });

    // 拖放：窗口任意位置（3FUI 绑定 Me/面板/列表/按钮）。全局拖放处理在 app 中
    // 已因选择器打开而跳过，这里读取首帧原始拖放路径。
    let dropped = if selector.open {
        ctx.input(|input| {
            input
                .raw
                .dropped_files
                .first()
                .map(|file| file.path().to_path_buf())
        })
    } else {
        None
    };

    if let Some(kind) = select_all {
        selector.select_all(kind);
    }
    if reset {
        selector.reset();
    }
    if open_file {
        if let Some(path) = rfd::FileDialog::new().pick_file() {
            selector.start_file(path, cmd_tx);
        }
    }
    if let Some(path) = dropped {
        selector.start_file(path, cmd_tx);
    }
    if confirm {
        selector.writeback(&mut state.preset);
        state.preset_modified = true;
        selector.close();
    } else if !window_open
        || window_response.is_none()
        || ctx.input(|input| input.key_pressed(egui::Key::Escape))
    {
        // Esc / 标题栏 X = 取消并关闭（3FUI `OnFormClosed → 取消读取`）。
        selector.close();
    }

    // 确认/关闭后不再写回旧状态。
    if selector.open {
        state.stream_selector = selector;
    } else {
        state.stream_selector = StreamSelectorState {
            demo_injected: selector.demo_injected,
            ..StreamSelectorState::default()
        };
    }
}

fn selector_frame(theme: &Theme) -> egui::Frame {
    let mut frame = egui::Frame::window(&egui::Style::default());
    frame.fill = theme.modal_card;
    frame.stroke = egui::Stroke::new(1.0, theme.modal_border);
    frame.corner_radius = egui::CornerRadius::same(theme.radius_dialog);
    frame.inner_margin = egui::Margin::same(12);
    frame.shadow = egui::epaint::Shadow {
        offset: [0, 10],
        blur: 26,
        spread: 0,
        color: theme.shadow_modal,
    };
    frame
}

fn render_list(ui: &mut egui::Ui, selector: &mut StreamSelectorState, theme: &Theme) {
    let snapshot = selector.snapshot();
    if let Some(text) = probe_status_text(&snapshot) {
        // 3FUI `显示读取提示` 复用 `显示流信息` 的 IndianRed 首项：
        // 正在读取/失败/超时/空输出四类提示统一 IndianRed（浅色主题白名单）。
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(text)
                    .size(theme.font_body)
                    .color(PROBE_HINT_COLOR),
            );
        });
        return;
    }
    let StreamProbeSnapshot::Ready(data) = snapshot else {
        return;
    };

    let mut row_rects: Vec<(StreamKind, usize, egui::Rect)> = Vec::new();
    for kind in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
        let color = match kind {
            StreamKind::Video => VIDEO_GROUP_COLOR,
            StreamKind::Audio => AUDIO_GROUP_COLOR,
            StreamKind::Subtitle => SUBTITLE_GROUP_COLOR,
        };
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(kind.label())
                    .size(theme.font_body)
                    .strong()
                    .color(color),
            );
        });
        ui.add_space(2.0);
        for (index, info) in data.group(kind).iter().enumerate() {
            let mut checked = selector.checked.contains(kind, index);
            let text = format_stream_item(&selector.file_index, index, kind, info);
            let row = ui.horizontal(|ui| {
                ui.add_space(10.0);
                if widgets::param_checkbox(ui, "", &mut checked).changed() {
                    selector.checked.set(kind, index, checked);
                }
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(&text)
                            .size(theme.font_body)
                            .color(theme.text),
                    );
                    if !info.title.is_empty() {
                        ui.label(
                            egui::RichText::new(&info.title)
                                .size(theme.font_small)
                                .color(title_line_color(theme)),
                        );
                    }
                });
            });
            // 3FUI `ItemDoubleClick`：双击列表项任意位置切换勾选。整行按列表可用宽度计算，
            // 覆盖 checkbox/文本/title 之外的行尾空白（水平 Ui 的 response 只包住内容宽度）。
            let list_rect = ui.max_rect();
            let row_rect = egui::Rect::from_min_max(
                egui::pos2(list_rect.left(), row.response.rect.top()),
                egui::pos2(list_rect.right(), row.response.rect.bottom()),
            );
            row_rects.push((kind, index, row_rect));
        }
    }

    // egui 子 Ui 默认只感知 hover，`row.response.double_clicked()` 永远为 false；且行内
    // checkbox 已感知 click，若再叠加整行 click 交互会在 hit-test 中抢占 checkbox 单击。
    // 因此读取全局双击事件（egui 阈值 `max_double_click_delay`，默认 0.3s），按本帧行矩形判定。
    if let Some(pos) = pointer_double_click_pos(ui) {
        if let Some((kind, index, rect)) = row_rects.iter().find(|(_, _, rect)| rect.contains(pos))
        {
            // 仅当选择器窗口是该点最上层时才切换：避免错误弹窗/通知遮住列表时穿透双击。
            if ui.rect_contains_pointer(*rect) {
                selector.toggle(*kind, *index);
            }
        }
    }

    if data.is_empty() {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(NO_STREAMS_HINT)
                    .size(theme.font_body)
                    .color(theme.text),
            );
        });
    }
}

/// 本帧是否发生主键双击；返回双击释放位置（3FUI `ItemDoubleClick` 判定用）。
///
/// 使用 egui 的双击判定（`max_double_click_delay`，默认 0.3s、`max_click_dist` 默认 6pt），
/// 与平台双击阈值语义一致，且不依赖行内子控件是否感知 click。
fn pointer_double_click_pos(ui: &egui::Ui) -> Option<egui::Pos2> {
    ui.input(|input| {
        input
            .pointer
            .button_double_clicked(egui::PointerButton::Primary)
            .then(|| input.pointer.interact_pos())
            .flatten()
    })
}

fn title_line_color(theme: &Theme) -> egui::Color32 {
    if theme.is_light() {
        theme.text_weak
    } else {
        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 120)
    }
}

fn selector_button(ui: &mut egui::Ui, text: &str, width: f32) -> egui::Response {
    let theme = crate::theme::current(ui.ctx());
    ui.add(selector_button_widget(&theme, text, width))
}

fn selector_button_widget(theme: &Theme, text: &str, width: f32) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text)
            .size(theme.font_button)
            .color(theme.button_text),
    )
    .min_size(egui::vec2(width, STREAM_SELECTOR_PANEL_HEIGHT))
    .fill(theme.button_bg)
    .corner_radius(egui::CornerRadius::same(theme.radius_dialog))
}

// ---------------------------------------------------------------------------
// 演示数据
// ---------------------------------------------------------------------------

/// 截图/手动演示用的多轨 ffprobe 输出（语言/标题/HDR/多音轨/多字幕）。
pub const DEMO_OUTPUT: &str = "\
Input #0, matroska,webm, from '/media/samples/演示多轨媒体.mkv':
  Metadata:
    ENCODER         : Lavf62.12.100
  Duration: 00:42:10.50, start: 0.000000, bitrate: 18250 kb/s
  Stream #0:0(eng): Video: h264 (High), yuv420p(tv, progressive), 1920x1080, 23.98 fps, 24 tbr, 1k tbn
    Metadata:
      title           : 正片 1080p
      encoder         : Lavc62.12.100 libx264
  Stream #0:1(jpn): Video: hevc (Main 10), yuv420p10le(tv, bt2020nc/bt2020/smpte2084), 3840x2160, 59.94 fps, 60 tbr, 1k tbn
    Metadata:
      title           : HDR 演示 2160p
      encoder         : Lavc62.12.100 libx265
  Stream #0:2(chi): Video: av1 (libdav1d), yuv420p, 1280x720, 30 fps, 30 tbr, 1k tbn
    Metadata:
      title           : 低码率预览
      encoder         : Lavc62.12.100 libsvtav1
  Stream #0:3(eng): Audio: aac (LC), 48000 Hz, stereo, fltp, 192 kb/s (default)
    Metadata:
      title           : 英语立体声
      encoder         : Lavc62.12.100 aac
  Stream #0:4(chi): Audio: flac, 96000 Hz, 5.1, s32 (24 bit), 1200 kb/s
    Metadata:
      title           : 国语 5.1 无损
      encoder         : Lavc62.12.100 flac
  Stream #0:5(eng): Subtitle: subrip
    Metadata:
      title           : English SDH
      encoder         : Lavc62.12.100 subrip
  Stream #0:6(chi): Subtitle: ass (ssa)
    Metadata:
      title           : 简体中文
      encoder         : Lavc62.12.100 ass
";

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_state() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join("ffmpegfreeui-rs-stream-selector-ui-test"),
            ),
            Settings::default(),
        )
    }

    #[test]
    fn opens_with_selection_text_without_auto_probe() {
        let mut selector = StreamSelectorState::default();
        selector.open_with("0", "0:v:0,0:v:2", "0:a", "0:s?");
        assert!(selector.open);
        assert!(selector.file_path.is_none());
        assert!(selector.probe.is_none());
        assert_eq!(selector.initial_video, HashSet::from([0, 2]));
        assert!(!selector.video_all);
        assert!(selector.audio_all);
        assert!(selector.subtitle_all);
        assert_eq!(selector.file_index, "0");
    }

    #[test]
    fn applies_initial_selection_on_ready_and_keeps_user_checks() {
        let mut selector = StreamSelectorState::default();
        selector.open_with("0", "0:v:1", "", "0:s");
        selector.probe = Some(StreamProbeState::from_ready(
            parse_ffprobe_stream_output(DEMO_OUTPUT).unwrap(),
        ));
        selector.poll();
        assert!(selector.data_applied);
        assert!(selector.checked.contains(StreamKind::Video, 1));
        assert!(!selector.checked.contains(StreamKind::Video, 0));
        assert!(selector.checked.contains(StreamKind::Subtitle, 0));
        assert!(selector.checked.contains(StreamKind::Subtitle, 1));
        // 用户取消一条后，再次 poll 不应被初始选择覆盖。
        selector.checked.set(StreamKind::Video, 1, false);
        selector.checked.set(StreamKind::Video, 2, true);
        selector.poll();
        assert!(!selector.checked.contains(StreamKind::Video, 1));
        assert!(selector.checked.contains(StreamKind::Video, 2));
    }

    #[test]
    fn select_all_and_reset_like_3fui() {
        let mut selector = StreamSelectorState::default();
        selector.open_with("0", "", "", "");
        selector.probe = Some(StreamProbeState::from_ready(
            parse_ffprobe_stream_output(DEMO_OUTPUT).unwrap(),
        ));
        selector.poll();
        assert!(selector.checked.video.is_empty());
        selector.select_all(StreamKind::Video);
        assert_eq!(selector.checked.video.len(), 3);
        selector.select_all(StreamKind::Audio);
        assert_eq!(selector.checked.audio.len(), 2);
        selector.reset();
        assert!(selector.checked.video.is_empty());
        assert!(selector.checked.audio.is_empty());
        assert!(selector.checked.subtitle.is_empty());
    }

    #[test]
    fn writeback_splits_into_vec_entries_like_text_field() {
        let mut selector = StreamSelectorState::default();
        selector.open_with("0", "0:v", "0:a", "");
        selector.probe = Some(StreamProbeState::from_ready(
            parse_ffprobe_stream_output(DEMO_OUTPUT).unwrap(),
        ));
        selector.poll();
        selector.checked.set(StreamKind::Video, 2, false);
        selector.checked.set(StreamKind::Subtitle, 1, true);
        let mut preset = PresetV6::default();
        selector.writeback(&mut preset);
        assert_eq!(
            preset.stream_video_map,
            vec!["0:v:0".to_owned(), "0:v:1".to_owned()]
        );
        assert_eq!(
            preset.stream_audio_map,
            vec!["0:a:0".to_owned(), "0:a:1".to_owned()]
        );
        assert_eq!(preset.stream_subtitle_map, vec!["0:s:1".to_owned()]);
        // 空选择写回空 Vec（文本框显示空字符串）。
        selector.reset();
        selector.writeback(&mut preset);
        assert!(preset.stream_video_map.is_empty());
        assert!(preset.stream_audio_map.is_empty());
        assert!(preset.stream_subtitle_map.is_empty());
    }

    #[test]
    fn status_texts_are_verbatim() {
        assert_eq!(
            probe_status_text(&StreamProbeSnapshot::Loading),
            Some(LOADING_HINT)
        );
        assert_eq!(LOADING_HINT, "正在读取媒体流…");
        assert_eq!(
            probe_status_text(&StreamProbeSnapshot::EmptyOutput),
            Some(EMPTY_OUTPUT_HINT)
        );
        assert_eq!(EMPTY_OUTPUT_HINT, "ffprobe 未输出任何信息");
        assert_eq!(
            probe_status_text(&StreamProbeSnapshot::Error("读取媒体流超时".to_owned())),
            Some("读取媒体流超时")
        );
        assert_eq!(
            probe_status_text(&StreamProbeSnapshot::Ready(StreamSelectorData::default())),
            None
        );
        assert_eq!(NO_STREAMS_HINT, "未找到可选择的媒体流");
    }

    #[test]
    fn window_renders_with_demo_and_empty_states() {
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let mut state = test_state();
        state.stream_selector.open_demo();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 960.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                show(&mut state, ui.ctx(), &cmd_tx);
            });
            output.textures_delta.clear();
        }
        assert!(state.stream_selector.open, "演示窗口应保持打开");
    }

    #[test]
    fn light_theme_renders_with_readable_tokens() {
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let mut state = test_state();
        state.theme = Theme::light();
        state.stream_selector.open_demo();
        assert_eq!(
            title_line_color(&state.theme),
            state.theme.text_weak,
            "浅色主题副行应使用现有 weak token"
        );
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 960.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            show(&mut state, ui.ctx(), &cmd_tx);
        });
        output.textures_delta.clear();
        assert!(state.stream_selector.open);
    }

    #[test]
    fn error_empty_and_timeout_states_render() {
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        for snapshot in [
            StreamProbeSnapshot::Loading,
            StreamProbeSnapshot::EmptyOutput,
            StreamProbeSnapshot::Error("读取媒体流超时".to_owned()),
            StreamProbeSnapshot::Error("读取媒体流失败：boom".to_owned()),
            StreamProbeSnapshot::Cancelled,
            StreamProbeSnapshot::Ready(StreamSelectorData::default()),
        ] {
            let mut state = test_state();
            state.stream_selector.open = true;
            state.stream_selector.file_index = "0".to_owned();
            let probe = StreamProbeState::new();
            probe.set(snapshot);
            state.stream_selector.probe = Some(probe);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 960.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                show(&mut state, ui.ctx(), &cmd_tx);
            });
            output.textures_delta.clear();
        }
    }

    /// 运行一帧选择器窗口（测试注入事件用）。
    fn run_show(
        ctx: &egui::Context,
        state: &mut AppState,
        events: Vec<egui::Event>,
        time: f64,
    ) -> egui::FullOutput {
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 960.0),
                )),
                time: Some(time),
                events,
                ..egui::RawInput::default()
            },
            |ui| show(state, ui.ctx(), &cmd_tx),
        );
        output.textures_delta.clear();
        output
    }

    /// 收集本帧文本 shape（文本、左上角、首个 section 颜色），用于真实 UI 断言。
    fn text_shapes(output: &egui::FullOutput) -> Vec<(String, egui::Pos2, egui::Color32)> {
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2, egui::Color32)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let color = text
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|section| section.format.color)
                        .unwrap_or(text.fallback_color);
                    out.push((text.galley.text().to_owned(), text.pos, color));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    /// 主键按下+抬起事件（同一位置，模拟一次 click）。
    fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn double_click_row_toggles_checkbox() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        state.stream_selector.open_demo();
        // 首帧建窗并稳定滚动布局，次帧取行文本的真实屏幕坐标。
        run_show(&ctx, &mut state, Vec::new(), 1.0);
        let output = run_show(&ctx, &mut state, Vec::new(), 1.1);
        let (_, text_pos, _) = text_shapes(&output)
            .into_iter()
            .find(|(text, _, _)| text.starts_with("0:v:2"))
            .expect("应绘制第三条视频流行文本");
        let click = text_pos + egui::vec2(8.0, 6.0);

        assert!(
            !state.stream_selector.checked.contains(StreamKind::Video, 2),
            "演示数据初始只勾选视频 0/1"
        );
        // 第一击不切换（3FUI 单击列表项不改变勾选）。
        run_show(&ctx, &mut state, click_events(click), 2.0);
        assert!(
            !state.stream_selector.checked.contains(StreamKind::Video, 2),
            "单击行不应切换勾选"
        );
        // 第二次点击（间隔 0.1s）触发双击 → 切换勾选。
        run_show(&ctx, &mut state, click_events(click), 2.1);
        assert!(
            state.stream_selector.checked.contains(StreamKind::Video, 2),
            "双击行应勾选该流"
        );
        // 再双击一次 → 取消勾选。
        run_show(&ctx, &mut state, click_events(click), 3.0);
        run_show(&ctx, &mut state, click_events(click), 3.1);
        assert!(
            !state.stream_selector.checked.contains(StreamKind::Video, 2),
            "再次双击行应取消勾选"
        );
    }

    #[test]
    fn probe_status_hints_are_indian_red_in_dark_and_light_themes() {
        assert_eq!(PROBE_HINT_COLOR, egui::Color32::from_rgb(205, 92, 92));
        for theme in [Theme::dark(), Theme::light()] {
            for (snapshot, expected) in [
                (StreamProbeSnapshot::Loading, LOADING_HINT),
                (StreamProbeSnapshot::EmptyOutput, EMPTY_OUTPUT_HINT),
                (
                    StreamProbeSnapshot::Error("读取媒体流超时".to_owned()),
                    "读取媒体流超时",
                ),
                (
                    StreamProbeSnapshot::Error("读取媒体流失败：boom".to_owned()),
                    "读取媒体流失败：boom",
                ),
            ] {
                let ctx = egui::Context::default();
                let mut state = test_state();
                state.theme = theme;
                state.stream_selector.open = true;
                state.stream_selector.file_index = "0".to_owned();
                let probe = StreamProbeState::new();
                probe.set(snapshot);
                state.stream_selector.probe = Some(probe);
                // 首帧建窗（Window 首帧不绘制内容），次帧检查提示颜色。
                run_show(&ctx, &mut state, Vec::new(), 1.0);
                let output = run_show(&ctx, &mut state, Vec::new(), 1.1);
                let (_, _, color) = text_shapes(&output)
                    .into_iter()
                    .find(|(text, _, _)| text == expected)
                    .unwrap_or_else(|| panic!("未绘制提示「{expected}」"));
                assert_eq!(
                    color,
                    PROBE_HINT_COLOR,
                    "「{expected}」应统一为 IndianRed（浅色主题={:?}）",
                    theme.is_light()
                );
            }
        }
    }

    #[test]
    fn escape_closes_window_and_cancels_probe() {
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let mut state = test_state();
        state.stream_selector.open_with("0", "", "", "");
        let probe = StreamProbeState::new();
        probe.begin();
        state.stream_selector.probe = Some(Arc::clone(&probe));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 960.0));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..egui::RawInput::default()
            },
            |ui| show(&mut state, ui.ctx(), &cmd_tx),
        );
        output.textures_delta.clear();
        assert!(state.stream_selector.open);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: Some(egui::Key::Escape),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::default(),
                }],
                ..egui::RawInput::default()
            },
            |ui| show(&mut state, ui.ctx(), &cmd_tx),
        );
        output.textures_delta.clear();
        assert!(!state.stream_selector.open, "Esc 应关闭窗口");
        assert!(probe.cancel_requested(), "Esc 应取消探测");
        assert_eq!(probe.snapshot(), StreamProbeSnapshot::Cancelled);
    }

    #[test]
    fn close_cancels_probe() {
        let mut selector = StreamSelectorState::default();
        selector.open_with("0", "", "", "");
        let probe = StreamProbeState::new();
        probe.begin();
        selector.probe = Some(Arc::clone(&probe));
        selector.close();
        assert!(!selector.open);
        assert!(probe.cancel_requested());
        assert_eq!(probe.snapshot(), StreamProbeSnapshot::Cancelled);
    }

    #[test]
    fn demo_data_has_languages_titles_and_three_kinds() {
        let data = parse_ffprobe_stream_output(DEMO_OUTPUT).expect("演示输出可解析");
        assert_eq!(data.video.len(), 3);
        assert_eq!(data.audio.len(), 2);
        assert_eq!(data.subtitle.len(), 2);
        assert!(data
            .video
            .iter()
            .any(|stream| stream.title == "HDR 演示 2160p"));
        assert!(data.audio.iter().any(|stream| stream.language == "chi"));
        assert!(data
            .subtitle
            .iter()
            .any(|stream| stream.title == "English SDH"));
    }
}
