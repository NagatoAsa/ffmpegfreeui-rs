//! 可视化媒体流选择器。
//!
//! 事实源：`FFmpegFreeUI/界面 v6 参数面板/Form_v6_媒体流选择器.vb` 与
//! `Form_v6_媒体流选择器.Designer.vb`。本模块提供：
//! - [`StreamProbeState`]：app 后台 ffprobe 线程与 UI 之间的共享快照状态；
//! - [`StreamSelectorState`]：窗口打开/文件/勾选/列表选择/全选标志/待写回文本；
//! - [`show`]：665×462 模态窗口（顶部三全选、列表、底部打开/重置/确认），
//!   拖放任意位置读取、Esc/关闭取消探测；
//! - 纯函数式写回：按勾选生成 `0:v:0,0:v:1` 并拆成现有 `Vec<String>` 字段。
//!
//! 选择（高亮）与勾选分离（3FUI：`ListView.SelectedItems` ↔ `ListItem.Checked`）：
//! [`StreamRowSelection`] 保存多行选中 + Shift 锚点，[`StreamSelection`] 保存每类已勾选的流
//! 索引。勾选决定写回，选择只决定高亮与键盘快捷键的作用范围。
//!
//! 鼠标（3FUI `UltraDetailListView.处理点击选择/OnMouseUp/ItemDoubleClick/拖选`）：
//! - 单击行体：单选该行；Ctrl+单击：切换该行；Shift+单击：选中锚点到该行的区间（Ctrl+Shift
//!   并入原选择，锚点不移动）；Shift 但无锚点时按单击处理；
//! - 单击行内 checkbox 只切换该行勾选，不改变选择（上游 `命中项复选框` 分支提前返回，只调
//!   `Focus`）；双击行切换该行勾选(`ItemDoubleClick`)；
//! - 拖选（`DragSelectZoneRatio = 1F`：整行宽度都是拖选区）：按下行 → 当前指针行形成连续区间，
//!   越过约 4px 阈值后生效；Ctrl+拖选并入按下前选择；拖选只改选择、不改勾选与锚点；
//! - 空区单击清空选中（上游列表 `处理点击选择(hitRow < 0)`），锚点保持；点击行间空隙/分组标题
//!   不清空（上游点在分组标题上也不清空，只折叠分组）。
//!
//! 键盘（独立实现，行为依据 3FUI `UltraDetailListView1_PreviewKeyDown/KeyDown` 与
//! `LakeUI/UltraDetailListView.OnKeyDown/ProcessCmdKey`）：
//! - 整个列表是一个键盘焦点停靠点（WinForms 里就是 ListView 控件本身）：Tab 进入列表后，再按
//!   Tab 不移动焦点，而是切换所有选中行的勾选（`PreviewKeyDown` 把 Tab 标成 `IsInputKey`，
//!   `KeyDown` 对每个 `Selected` 项 `Checked = Not Checked`）；Shift+Tab 因 `Modifiers <> None`
//!   不被吞掉，仍按焦点链离开列表（回到顶部按钮）；
//! - ↑/↓、PageUp/PageDown、Home/End 跨三组连续移动当前行（跳过空组；首尾不环绕；Home/End 为
//!   整个列表首尾，与 WinForms ListView 一致），移动后自动滚到可见区域；
//! - 导航基准与上游 `_selectionAnchor` 一致：无修饰与 Shift+方向键都从**锚点**移动
//!   （3FUI `键盘导航` 用 `_selectionAnchor` 作当前行；Shift+单击不移动锚点，故随后的方向键从
//!   原锚点继续）；无修饰把选择收敛到目标行并移动锚点，Shift 扩展为“锚点→目标行”且锚点不动；
//! - Ctrl+↑/↓：只移动当前行（焦点）、不改变选择与锚点，基准取当前行以便连续移动
//!   （本项目扩展；WinForms ListView 基类行为，见下方“不确定处”）；
//! - Ctrl+A：全选所有行（`ProcessCmdKey` 的 `Keys.A Or Keys.Control` → `SelectAll`），只改选择、
//!   不动勾选与锚点；
//! - Enter/`=`/`+` 勾选所有选中行，Delete/`-` 取消勾选所有选中行（3FUI `KeyDown`：
//!   Enter/Oemplus/Add → `Checked = True`，Delete/OemMinus/Subtract → `Checked = False`）；
//! - Space 把选中行统一设成“首个选中行勾选态的相反值”（`UltraDetailListView.OnKeyDown` 的
//!   `Checked = Not items(0).Checked`），不是逐行翻转；行 checkbox 只是鼠标控件、不获得键盘
//!   焦点，所以 Space/Enter 不会触发 egui 的键盘假点击造成二次切换；
//! - 行视觉：选中 = 整行填充；当前行 = 描边；列表持有键盘焦点时当前行描边用强调色（WinForms
//!   焦点矩形，必要的焦点绘制）。
//!
//! 与 3FUI 的差异（白名单）：
//! - 3FUI 是 WinForms 独立窗体；这里用 `egui::Window`，标题与控件尺寸按 Designer；
//! - 列表底部 title 在深色主题沿用 3FUI 白色 α120；浅色主题改用现有 weak token 保持可读；
//! - 3FUI 的列表是 WinForms 控件句柄（天然只有一个焦点停靠点）；这里用一个覆盖列表可视区的
//!   不可交互焦点 widget 代表控件句柄，行 checkbox 不可聚焦，因此 Tab/Shift+Tab/Space 语义与
//!   上游一致，但焦点描边是本项目自绘（egui 无 WinForms 焦点矩形）；
//! - Ctrl/Alt+Tab：上游不把它当输入键、按对话框导航交给下一个控件；egui 里列表之后的下一个控件
//!   尚未创建，这里保持焦点在列表（不会误触发勾选）；
//! - 3FUI `KeyDown` 要求 `e.Modifiers = Keys.None`，即美式键盘上 Shift+`=` 打出的 `+` 会被忽略；
//!   这里额外接受 Shift 修饰的 Plus/Equals 作为“勾选”，否则多数布局无法键入 `+`（推断的必要
//!   偏差；依据：上游只按 KeyCode 白名单判定，Shift 组合会被 `Modifiers <> None` 挡掉）；
//! - 双击整行切换已按 3FUI `ItemDoubleClick` 实现（见 [`pointer_double_click_pos`]）；
//! - 鼠标拖选没有实现上游的“拖出可视区自动滚动（`自动滚动框选`）”，只在当前已渲染的行内成区间；
//!   拖选判定用垂直区间（行等宽）而不是上游的二维橡皮筋矩形；拖拽阈值取 4 逻辑点（WinForms
//!   `DragThreshold` 取系统拖拽尺寸，约 4~5 点）；
//! - Ctrl+Shift+方向键：上游 `ProcessCmdKey` 不匹配该组合（落到基类，行为未知），这里**不处理**
//!   （选择与当前行保持不变、按键不被消费），与上游差异登记于此；
//!
//! 不确定处（依据 + 置信度）：
//! - Ctrl+↑/↓ 只移动当前行、不改变选择：上游 `ProcessCmdKey` 只吞 `Shift` 组合，Ctrl+方向键
//!   落到 WinForms ListView 基类（基类语义为移动焦点但不改选择）；依据为 WinForms 文档与
//!   LakeUI 未吞键的代码结构，置信度中；
//! - Ctrl+Shift+单击把区间并入原选择：`处理点击选择` 的 `shiftHeld AndAlso _selectionAnchor >= 0`
//!   分支内 `ctrlHeld` 时用 `combined` 并入；置信度高；
//! - Shift+方向键不移动锚点：`键盘导航` 的 shift 分支只 `设置选中集合(构建项范围(anchor, idx))`
//!   而不写 `_selectionAnchor`；置信度高；
//! - 单击行内 checkbox 不改变选择、但让列表获得焦点：`OnMouseDown` 的 `命中项复选框` 分支提前
//!   `Return` 并调用 `Focus`；置信度高；
//! - 拖选阈值/判定：上游 `DragThreshold` 取系统拖拽尺寸、橡皮筋为二维矩形；这里用 4 逻辑点 +
//!   垂直区间近似（行等宽，x 方向不影响命中），置信度中；
//! - 空区判定：上游按命中行 `< 0` 清空；egui 布局有分组标题/行间距，这里把“首个分组标题顶 →
//!   末行底”视为内容块，块外且非滚动条区域才算空区（避免点分组标题清空），置信度中；
//! - 拖选自动滚动未实现（见差异白名单），拖出可视区时区间止于当前已渲染的最后一行；置信度高。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use eframe::egui;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::probe::streams::{
    StreamKind, StreamSelectorData, format_stream_item, parse_ffprobe_stream_output,
    parse_selection,
};

use crate::events::UiCommand;
use crate::pages::tools::host;
use crate::state::AppState;
#[cfg(target_arch = "wasm32")]
use crate::state::FilePickerOwner;
use crate::theme::Theme;
use crate::widgets;

/// 窗口标题（Designer `Text = "v6 媒体流选择器"`）。
pub const STREAM_SELECTOR_TITLE: &str = "v6 媒体流选择器";
/// 3FUI 窗体 ClientSize(Designer:260)。
pub const STREAM_SELECTOR_SIZE: [f32; 2] = [665.0, 462.0];
/// 3FUI 列表 ClientSize(Designer:98)。
pub const STREAM_SELECTOR_LIST_SIZE: [f32; 2] = [641.0, 378.0];
/// 3FUI 顶部/底部面板高度(Designer:115,195)。
pub const STREAM_SELECTOR_PANEL_HEIGHT: f32 = 30.0;
/// 3FUI 按钮内边距/间距（Designer 10px 分隔）。
pub const STREAM_SELECTOR_BUTTON_GAP: f32 = 10.0;
/// 列表空态文案（3FUI `显示流信息`）。
pub const NO_STREAMS_HINT: &str = "未找到可选择的媒体流";
/// 无输出文案（3FUI `显示流信息`，IndianRed）。
pub const EMPTY_OUTPUT_HINT: &str = "ffprobe 未输出任何信息";
/// 读取提示统一色(`Color.IndianRed`)。
///
/// 3FUI `显示读取提示` 先调用 `显示流信息（空列表）` 生成唯一的 IndianRed 项，再把该项文本换成
/// 「正在读取媒体流…」/失败/超时文案（`Form_v6_媒体流选择器.vb:188-205`），所以 loading/失败/
/// 超时/空输出四类提示都是 IndianRed。浅色主题白名单：3FUI 固定色不随主题变化，IndianRed
/// 在白底对比度约 4.0:1，保持逐字一致而不改弱色 token。
pub const PROBE_HINT_COLOR: egui::Color32 = egui::Color32::from_rgb(205, 92, 92);
/// 读取中提示（3FUI `开始读取`）。
pub const LOADING_HINT: &str = "正在读取媒体流…";
/// 分组固定色(3FUI `Color.CornflowerBlue` / `MediumPurple` / `OliveDrab`)。
pub const VIDEO_GROUP_COLOR: egui::Color32 = egui::Color32::from_rgb(100, 149, 237);
/// 音频分组固定色(MediumPurple)。
pub const AUDIO_GROUP_COLOR: egui::Color32 = egui::Color32::from_rgb(147, 112, 219);
/// 字幕分组固定色(OliveDrab)。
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
    /// 新状态(Idle)。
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

// ---------------------------------------------------------------------------
// 选择/键盘导航/勾选（纯函数，便于单测）
// ---------------------------------------------------------------------------

/// 列表中的一行：`kind` 组内第 `index` 条流。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamRow {
    /// 流类型（视频/音频/字幕）。
    pub kind: StreamKind,
    /// 组内序号（0 起，与列表文本 `0:v:<index>` 一致）。
    pub index: usize,
}

/// 列表键盘导航动作（方向键/PageUp/PageDown/Home/End）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamNavAction {
    /// ↑：上一行；首行保持不动；无当前行时取首行（3FUI 列表控制行为）。
    Up,
    /// ↓：下一行；末行保持不动；无当前行时取首行。
    Down,
    /// PageUp：向上移动一屏（`page` 行），无当前行时取首行。
    PageUp {
        /// 一屏行数（至少按 1 处理）。
        page: usize,
    },
    /// PageDown：向下移动一屏（`page` 行），无当前行时取首行。
    PageDown {
        /// 一屏行数（至少按 1 处理）。
        page: usize,
    },
    /// Home：整个列表首行。
    Home,
    /// End：整个列表末行。
    End,
}

/// 行勾选动作（Space/Enter/+/-/Delete/Tab 的纯状态转换，作用于所有选中行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamRowAction {
    /// Space：把选中行统一设成“首个选中行勾选态的相反值”
    /// （3FUI `UltraDetailListView.OnKeyDown`：`Checked = Not items(0).Checked`）。
    Toggle,
    /// Enter/`=`/`+`：勾选所有选中行（3FUI 窗体 `KeyDown`）。
    Check,
    /// Delete/`-`：取消勾选所有选中行。
    Uncheck,
    /// Tab：逐行切换所有选中行的勾选（3FUI 窗体 `KeyDown`）。
    ToggleEach,
}

/// 列表选择（高亮）状态：多行选中 + Shift 锚点（对应 3FUI `ListView.SelectedItems` 与
/// `_selectionAnchor`）。
///
/// 与勾选状态 [`StreamSelection`] 分离：勾选决定写回，选择只决定行高亮与快捷键作用范围。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamRowSelection {
    /// 已选中的行(3FUI `Selected`)。
    pub rows: HashSet<StreamRow>,
    /// Shift 范围选择的锚点（最近一次无 Shift 的单击/导航落点）。
    pub anchor: Option<StreamRow>,
}

impl StreamRowSelection {
    /// 行是否处于选中态。
    #[must_use]
    pub fn contains(&self, row: StreamRow) -> bool {
        self.rows.contains(&row)
    }

    /// 清空选择与锚点。
    pub fn clear(&mut self) {
        self.rows.clear();
        self.anchor = None;
    }

    /// 数据重读后收敛到仍存在的行（失效行丢弃；锚点失效置空）。
    pub fn clamp(&mut self, data: &StreamSelectorData) {
        self.rows.retain(|row| row_position(data, *row).is_some());
        if self
            .anchor
            .is_some_and(|anchor| row_position(data, anchor).is_none())
        {
            self.anchor = None;
        }
    }
}

/// 单击/键盘导航时的修饰键（对齐 3FUI `Control.ModifierKeys`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamRowModifiers {
    /// Ctrl（macOS 上为 ⌘）。
    pub ctrl: bool,
    /// Shift。
    pub shift: bool,
}

impl StreamRowModifiers {
    /// 无修饰键。
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
    };

    /// 从 egui 修饰键状态转换。
    #[must_use]
    pub fn from_egui(modifiers: egui::Modifiers) -> Self {
        Self {
            ctrl: modifiers.ctrl || modifiers.command,
            shift: modifiers.shift,
        }
    }
}

/// 依次枚举三组中的每一行（顺序：视频 → 音频 → 字幕，空组自然跳过）。
#[must_use]
pub fn stream_rows(data: &StreamSelectorData) -> Vec<StreamRow> {
    let mut rows = Vec::with_capacity(data.stream_count());
    for kind in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
        rows.extend((0..data.group(kind).len()).map(|index| StreamRow { kind, index }));
    }
    rows
}

/// 指定行在跨组连续序列中的位置；行不存在（组变短/索引越界）返回 `None`。
#[must_use]
pub fn row_position(data: &StreamSelectorData, row: StreamRow) -> Option<usize> {
    if row.index >= data.group(row.kind).len() {
        return None;
    }
    let mut position = 0;
    for kind in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
        if kind == row.kind {
            return Some(position + row.index);
        }
        position += data.group(kind).len();
    }
    None
}

/// 按跨组连续位置取行；越界返回 `None`。
#[must_use]
pub fn row_at(data: &StreamSelectorData, position: usize) -> Option<StreamRow> {
    let mut remaining = position;
    for kind in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
        let len = data.group(kind).len();
        if remaining < len {
            return Some(StreamRow {
                kind,
                index: remaining,
            });
        }
        remaining -= len;
    }
    None
}

/// 数据重读后把当前行收敛到仍存在的行；失效行返回 `None`。
#[must_use]
pub fn clamp_row(data: &StreamSelectorData, current: Option<StreamRow>) -> Option<StreamRow> {
    current.filter(|row| row_position(data, *row).is_some())
}

/// 纯导航：返回移动后的当前行；空列表返回 `None`。
///
/// 语义对齐 3FUI `UltraDetailListView.键盘导航/键盘导航至边缘`：首尾不环绕、Home/End 为整个
/// 列表首尾、跨组连续移动；无当前行时任何导航键都落到列表首行（End 落到末行）。
#[must_use]
pub fn navigate(
    data: &StreamSelectorData,
    current: Option<StreamRow>,
    action: StreamNavAction,
) -> Option<StreamRow> {
    let count = data.stream_count();
    if count == 0 {
        return None;
    }
    let last = count - 1;
    let position = current.and_then(|row| row_position(data, row));
    let target = match action {
        StreamNavAction::Up => position.map_or(0, |position| position.saturating_sub(1)),
        StreamNavAction::Down => position.map_or(0, |position| (position + 1).min(last)),
        StreamNavAction::PageUp { page } => {
            position.map_or(0, |position| position.saturating_sub(page.max(1)))
        }
        StreamNavAction::PageDown { page } => {
            position.map_or(0, |position| (position + page.max(1)).min(last))
        }
        StreamNavAction::Home => 0,
        StreamNavAction::End => last,
    };
    row_at(data, target)
}

/// 跨组连续序列上从 `a` 到 `b`（含两端）的所有行；任一端失效返回空。
#[must_use]
pub fn row_range(data: &StreamSelectorData, a: StreamRow, b: StreamRow) -> Vec<StreamRow> {
    let (Some(from), Some(to)) = (row_position(data, a), row_position(data, b)) else {
        return Vec::new();
    };
    let (start, end) = if from <= to { (from, to) } else { (to, from) };
    (start..=end)
        .filter_map(|position| row_at(data, position))
        .collect()
}

/// 单击一行（3FUI `UltraDetailListView.处理点击选择`），返回新的键盘当前行。
///
/// - 无修饰：只选中该行，锚点移到该行；
/// - Ctrl：切换该行选中态，锚点移到该行；
/// - Shift（锚点存在）：选中“锚点→该行”区间，Ctrl+Shift 时并入原选择，锚点不移动；
/// - Shift 但锚点失效：按无修饰处理。
pub fn click_row_selection(
    data: &StreamSelectorData,
    selection: &mut StreamRowSelection,
    current: Option<StreamRow>,
    row: StreamRow,
    modifiers: StreamRowModifiers,
) -> Option<StreamRow> {
    if row_position(data, row).is_none() {
        return current;
    }
    let anchor = selection
        .anchor
        .filter(|anchor| row_position(data, *anchor).is_some());
    if modifiers.shift
        && let Some(anchor) = anchor
    {
        let range = row_range(data, anchor, row);
        if modifiers.ctrl {
            selection.rows.extend(range);
        } else {
            selection.rows = range.into_iter().collect();
        }
        return Some(row);
    }
    if modifiers.ctrl {
        if !selection.rows.remove(&row) {
            selection.rows.insert(row);
        }
        selection.anchor = Some(row);
        return Some(row);
    }
    selection.rows.clear();
    selection.rows.insert(row);
    selection.anchor = Some(row);
    Some(row)
}

/// 键盘导航 + 选择更新（3FUI `ProcessCmdKey` / `键盘导航`），返回新的当前行。
///
/// 导航基准对齐上游 `_selectionAnchor`：无修饰与 Shift 导航都从**锚点**移动（Shift+单击后锚点
/// 不移动，因此下一次方向键从原锚点继续，选择收敛为“锚点→新行”区间）。锚点失效时回退到当前行。
///
/// - 无修饰：移动基准并把选择收敛到目标行，锚点跟随目标行；
/// - Shift：把选择扩展为“锚点→目标行”区间，锚点不移动；
/// - Ctrl+方向键：本项目扩展（上游 `ProcessCmdKey` 不拦截），只移动当前行、不改变选择与锚点，
///   基准取当前行（焦点），便于连续移动。
pub fn apply_nav_selection(
    data: &StreamSelectorData,
    selection: &mut StreamRowSelection,
    current: Option<StreamRow>,
    action: StreamNavAction,
    modifiers: StreamRowModifiers,
) -> Option<StreamRow> {
    let anchor = selection
        .anchor
        .filter(|anchor| row_position(data, *anchor).is_some());
    let ctrl_only = modifiers.ctrl && !modifiers.shift;
    // Ctrl+↑/↓ 只移动焦点：从当前行继续；其余（含 Shift）以上游锚点为基准。
    let base = if ctrl_only {
        current.or(anchor)
    } else {
        anchor.or(current)
    };
    let Some(target) = navigate(data, base, action) else {
        selection.clear();
        return None;
    };
    if ctrl_only {
        return Some(target);
    }
    if modifiers.shift
        && let Some(anchor) = anchor
    {
        selection.rows = row_range(data, anchor, target).into_iter().collect();
        return Some(target);
    }
    selection.rows.clear();
    selection.rows.insert(target);
    selection.anchor = Some(target);
    Some(target)
}

/// 选中行按跨组顺序返回（忽略数据中已不存在的行）。
#[must_use]
pub fn selected_in_order(
    data: &StreamSelectorData,
    selection: &StreamRowSelection,
) -> Vec<StreamRow> {
    stream_rows(data)
        .into_iter()
        .filter(|row| selection.contains(*row))
        .collect()
}

/// 对所有选中行应用 [`StreamRowAction`]，返回受影响的行数。
///
/// 没有选中行时不做任何事（3FUI 快捷键只遍历 `Selected` 项）；数据中已不存在的行被忽略。
pub fn apply_row_action(
    data: &StreamSelectorData,
    selection: &StreamRowSelection,
    checked: &mut StreamSelection,
    action: StreamRowAction,
) -> usize {
    let selected = selected_in_order(data, selection);
    let Some(first) = selected.first().copied() else {
        return 0;
    };
    // Space 的批量目标值取“首个选中行”的相反值（与上游 `items(0)` 一致）。
    let bulk_value = !checked.contains(first.kind, first.index);
    for row in &selected {
        let value = match action {
            StreamRowAction::Toggle => bulk_value,
            StreamRowAction::Check => true,
            StreamRowAction::Uncheck => false,
            StreamRowAction::ToggleEach => !checked.contains(row.kind, row.index),
        };
        checked.set(row.kind, row.index, value);
    }
    selected.len()
}

/// 选择器窗口状态（存放于 [`AppState`]）。
#[derive(Debug, Default)]
pub struct StreamSelectorState {
    /// 当前选择器读取媒体流使用的 FFmpeg 功能（默认主要编码任务；
    /// 混流等调用方显式传入对应功能）。
    pub feature: FfmpegFeature,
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
    /// 列表选择（高亮）状态：多行选中 + Shift 锚点（与勾选态分离，见 [`StreamRowSelection`]）。
    pub row_selection: StreamRowSelection,
    /// 键盘当前行（WinForms ListView 的 focused item）：`None` = 尚未点击/Tab 聚焦任何行
    /// （打开时无高亮，与 3FUI 列表一致）。
    pub current_row: Option<StreamRow>,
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
        self.open_with_for_feature(
            FfmpegFeature::PrimaryEncode,
            file_index,
            video_text,
            audio_text,
            subtitle_text,
        );
    }

    /// 按指定功能打开窗口（混流等工具显式传功能；默认媒体流选择器使用主要编码任务）。
    pub fn open_with_for_feature(
        &mut self,
        feature: FfmpegFeature,
        file_index: &str,
        video_text: &str,
        audio_text: &str,
        subtitle_text: &str,
    ) {
        self.cancel_probe();
        self.open = true;
        self.feature = feature;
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
        self.row_selection.clear();
        self.current_row = None;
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
        self.row_selection.clear();
        self.current_row = None;
        self.apply_initial_selection(&data);
        self.data_applied = true;
        self.probe = Some(StreamProbeState::from_ready(data));
        self.demo_injected = true;
    }

    /// 开始读取指定文件（3FUI `开始读取`）。
    pub fn start_file(&mut self, path: PathBuf, cmd_tx: &Sender<UiCommand>) {
        self.start_file_with_anchor(path, cmd_tx, None);
    }

    /// 同 [`Self::start_file`]，额外携带触发控件矩形（「打开文件」按钮）：探测不可用的提示
    /// 用它做 ExFloatingTip 锚定。拖放/无 UI 触发(`None`)时退回无锚点通知。
    pub fn start_file_with_anchor(
        &mut self,
        path: PathBuf,
        cmd_tx: &Sender<UiCommand>,
        anchor: Option<egui::Rect>,
    ) {
        self.cancel_probe();
        self.file_path = Some(path.clone());
        self.checked.clear();
        self.row_selection.clear();
        self.current_row = None;
        self.data_applied = false;
        let notice = |cmd_tx: &Sender<UiCommand>, text: &str| {
            let _ = cmd_tx.send(probe_unavailable_command(anchor, text));
        };
        let Some(host) = host() else {
            self.probe = None;
            notice(cmd_tx, "媒体流探测不可用：当前未连接工具运行器");
            return;
        };
        match host.start_stream_probe(self.feature, path) {
            Some(probe) => self.probe = Some(probe),
            None => {
                self.probe = None;
                notice(cmd_tx, "媒体流探测不可用：当前未连接工具运行器");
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
                self.row_selection.clear();
                self.current_row = None;
                self.data_applied = false;
            }
            StreamProbeSnapshot::Ready(data) => {
                if !self.data_applied {
                    self.checked.clear();
                    self.apply_initial_selection(&data);
                    // 3FUI `显示流信息` 重建列表项：新项没有选中/焦点。
                    self.row_selection.clear();
                    self.current_row = None;
                    self.data_applied = true;
                }
                // 重读文件后行数可能变少：把选择/当前行收敛到仍存在的行。
                self.row_selection.clamp(&data);
                self.current_row = clamp_row(&data, self.current_row);
            }
            StreamProbeSnapshot::EmptyOutput
            | StreamProbeSnapshot::Error(_)
            | StreamProbeSnapshot::Cancelled => {
                self.checked.clear();
                self.row_selection.clear();
                self.current_row = None;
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

    /// 全选某一类型的当前列表项（3FUI `设置全部（列表项, True）`）。
    pub fn select_all(&mut self, kind: StreamKind) {
        if let Some(data) = self.data() {
            let len = data.group(kind).len();
            let selection = self.checked.get_mut(kind);
            for index in 0..len {
                selection.insert(index);
            }
        }
    }

    /// 重置三类勾选（3FUI `设置全部（全部列表项, False）`）。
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

/// 「媒体流探测不可用」通知命令：有触发控件（「打开文件」按钮）时带锚点，拖放/无 UI 触发时
/// 退回无锚点通知（ExFloatingTip 默认位置）。
fn probe_unavailable_command(anchor: Option<egui::Rect>, text: &str) -> UiCommand {
    match anchor {
        Some(rect) => {
            UiCommand::notify_with_anchor(crate::events::NotificationLevel::Info, rect, text)
        }
        None => UiCommand::notify(text),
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

/// 取走属于流选择器浮窗的 FilePicker（不消费准备页等其他页面的请求）。
#[cfg(target_arch = "wasm32")]
fn take_selector_picker(state: &mut AppState) -> Option<crate::file_picker::FilePicker> {
    state.take_file_picker(FilePickerOwner::StreamSelector)
}

/// 渲染选择器窗口（由 app 每帧调用；未打开时无操作）。
pub fn show(state: &mut AppState, ctx: &egui::Context, cmd_tx: &Sender<UiCommand>) {
    if !state.stream_selector.open {
        return;
    }
    let web_block = crate::pages::tools::action_disabled_reason(state);
    let web_reason = web_block.clone().unwrap_or_default();
    let mut selector = std::mem::take(&mut state.stream_selector);
    selector.poll();

    let theme = state.theme;
    let mut window_open = selector.open;
    let mut confirm = false;
    let mut open_file = false;
    let mut open_file_anchor: Option<egui::Rect> = None;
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

            // 顶部面板：三个 100×30「全选」，左对齐、间距 10(Designer:101-180)。
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = STREAM_SELECTOR_BUTTON_GAP;
                let all_video = selector_button(ui, "全选视频", 100.0);
                crate::pages::tools::record_anchor(all_video.rect, "param.stream.select_all_video");
                if all_video.clicked() {
                    select_all = Some(StreamKind::Video);
                }
                let all_audio = selector_button(ui, "全选音频", 100.0);
                crate::pages::tools::record_anchor(all_audio.rect, "param.stream.select_all_audio");
                if all_audio.clicked() {
                    select_all = Some(StreamKind::Audio);
                }
                let all_subtitle = selector_button(ui, "全选字幕", 100.0);
                crate::pages::tools::record_anchor(
                    all_subtitle.rect,
                    "param.stream.select_all_subtitle",
                );
                if all_subtitle.clicked() {
                    select_all = Some(StreamKind::Subtitle);
                }
            });

            // 列表：641×378(Designer:89-99)。
            egui::Frame::NONE
                .inner_margin(egui::Margin::ZERO)
                .show(ui, |ui| {
                    ui.set_width(STREAM_SELECTOR_LIST_SIZE[0]);
                    let selector_scroll = egui::ScrollArea::vertical()
                        .id_salt("ffmpegfreeui-rs-stream-selector-list")
                        .max_height(STREAM_SELECTOR_LIST_SIZE[1])
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            render_list(ui, &mut selector, &theme);
                        });
                    crate::wheel::record_scroll_target(
                        ui,
                        &selector_scroll,
                        crate::wheel::TargetKind::Rows,
                        theme.table_row_height,
                    );
                });

            // 底部面板：打开文件 / 重置选择（左） + 确认选择（右）。
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = STREAM_SELECTOR_BUTTON_GAP;
                let open_file_button = ui
                    .add_enabled_ui(web_block.is_none(), |ui| {
                        selector_button(ui, "打开文件", 100.0)
                    })
                    .inner
                    .on_disabled_hover_text(web_reason.as_str());
                crate::pages::tools::record_anchor(
                    open_file_button.rect,
                    "tools.stream_selector.open",
                );
                crate::pages::tools::record_anchor(open_file_button.rect, "param.stream.open");
                if open_file_button.clicked() && web_block.is_none() {
                    open_file = true;
                    open_file_anchor = Some(open_file_button.rect);
                }
                let reset_button = selector_button(ui, "重置选择", 100.0);
                crate::pages::tools::record_anchor(reset_button.rect, "param.stream.reset");
                if reset_button.clicked() {
                    reset = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let enabled = !matches!(selector.snapshot(), StreamProbeSnapshot::Loading);
                    let response = selector_button_enabled(ui, &theme, "确认选择", 120.0, enabled);
                    crate::pages::tools::record_anchor(response.rect, "param.stream.confirm");
                    if response.clicked() {
                        confirm = true;
                    }
                });
                if web_block.is_some() {
                    widgets::wrapped_label(ui, web_reason.clone(), theme.error, theme.font_small);
                }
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
    // Web: the native picker is unavailable; browse server media roots with the
    // shared FilePicker and feed the selected path to `start_stream_probe`.
    #[cfg(target_arch = "wasm32")]
    if open_file && state.file_picker.is_none() {
        state.set_file_picker(
            FilePickerOwner::StreamSelector,
            crate::file_picker::FilePicker::new(
                crate::file_picker::FilePickerMode::OpenFiles,
                crate::file_picker::FilePicker::default_start_dir(),
            ),
        );
    }
    if let Some(paths) = crate::native_picker::pick_paths(
        ctx,
        egui::Id::unique("stream-selector-open"),
        crate::native_picker::FallbackPickKind::File,
        "选择媒体文件",
        &[],
        None,
        None,
        open_file,
    ) && let Some(path) = paths.into_iter().next()
    {
        selector.start_file_with_anchor(path, cmd_tx, open_file_anchor);
    }
    #[cfg(target_arch = "wasm32")]
    if let Some(mut picker) = take_selector_picker(state) {
        match picker.show(ctx, &state.theme) {
            crate::file_picker::FilePickerAction::Open => {
                state.set_file_picker(FilePickerOwner::StreamSelector, picker);
            }
            crate::file_picker::FilePickerAction::Cancelled => {}
            crate::file_picker::FilePickerAction::Confirmed(outcome) => {
                if let Some(path) = outcome.paths.into_iter().next() {
                    selector.start_file_with_anchor(path, cmd_tx, open_file_anchor);
                }
            }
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

/// 列表整体作为一个键盘焦点停靠点时的 widget id。
///
/// 3FUI 里整个 `UltraDetailListView` 就是一个 WinForms 控件、天然只有一个焦点停靠点；egui 没有
/// 控件句柄，这里用一个覆盖列表可视区、不可交互（不抢行/checkbox 鼠标命中）但可获得 Tab 焦点的
/// widget 代表它。行 checkbox 是纯鼠标控件，不参与键盘焦点，避免 Space/Enter 触发 egui 的
/// “焦点控件假点击”而与列表批量切换重复。
fn list_focus_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-stream-selector-list-focus")
}

fn render_list(ui: &mut egui::Ui, selector: &mut StreamSelectorState, theme: &Theme) {
    let snapshot = selector.snapshot();

    // Tab/Shift+Tab 必须在焦点 widget 注册前处理(3FUI `PreviewKeyDown` + `KeyDown`)：
    // 无修饰 Tab 由列表吞掉并切换选中行勾选；Shift+Tab 让焦点按链离开列表。
    handle_list_tab(ui, selector, &snapshot);

    // 列表焦点 widget：覆盖列表可视区（不占用布局、不参与点击命中）。
    let list_focus = ui.interact(
        ui.clip_rect(),
        list_focus_id(),
        egui::Sense::focusable_noninteractive(),
    );
    // Tab/方向键由列表自己消费，禁止 egui 用它们做空间焦点移动。
    lock_list_keys(ui, list_focus.id);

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

    let mut rows: Vec<ListRowLayout> = Vec::new();
    let mut header_rects: Vec<egui::Rect> = Vec::new();
    for kind in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
        let color = match kind {
            StreamKind::Video => VIDEO_GROUP_COLOR,
            StreamKind::Audio => AUDIO_GROUP_COLOR,
            StreamKind::Subtitle => SUBTITLE_GROUP_COLOR,
        };
        ui.add_space(6.0);
        let header = ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(kind.label())
                    .size(theme.font_body)
                    .strong()
                    .color(color),
            );
        });
        header_rects.push(header.response.rect);
        ui.add_space(2.0);
        for (index, info) in data.group(kind).iter().enumerate() {
            let current = StreamRow { kind, index };
            // 先占一个 Shape 位置，布局完成后再填整行高亮：形状位于行内容之前，绘制在文字下层。
            let background = ui.painter().add(egui::Shape::Noop);
            let mut checked = selector.checked.contains(kind, index);
            let text = format_stream_item(&selector.file_index, index, kind, info);
            let mut checkbox = None;
            let row = ui
                .push_id(
                    ("ffmpegfreeui-rs-stream-selector-row", kind.code(), index),
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            checkbox = Some(widgets::param_checkbox(ui, "", &mut checked));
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
                        })
                        .response
                    },
                )
                .inner;
            let checkbox = checkbox.expect("stream selector row always creates a checkbox");
            // 行 checkbox 只响应鼠标：键盘焦点由列表 widget 统一承担（见 [`list_focus_id`]）。
            ui.ctx()
                .memory_mut(|memory| memory.ignore_focus(checkbox.id));
            if checkbox.changed() {
                selector.checked.set(kind, index, checked);
            }
            // 3FUI `ItemDoubleClick`：双击列表项任意位置切换勾选。整行按列表可用宽度计算，
            // 覆盖 checkbox/文本/title 之外的行尾空白（水平 Ui 的 response 只包住内容宽度）。
            let list_rect = ui.max_rect();
            let row_rect = egui::Rect::from_min_max(
                egui::pos2(list_rect.left(), row.rect.top()),
                egui::pos2(list_rect.right(), row.rect.bottom()),
            );
            rows.push(ListRowLayout {
                row: current,
                rect: row_rect,
                checkbox_rect: checkbox_box_rect(theme, checkbox.rect),
                background,
            });
        }
    }

    // 列表内容块与空区判定参数：内容块 = 首个分组标题顶 → 末行底；
    // 右侧滚动条占位不算空区（上游滚动条点击不改变选择）。
    let viewport = ui.clip_rect();
    let content_top = header_rects
        .first()
        .map(|rect| rect.top())
        .or_else(|| rows.first().map(|layout| layout.rect.top()))
        .unwrap_or(viewport.top());
    let content_bottom = rows
        .last()
        .map(|layout| layout.rect.bottom())
        .unwrap_or(viewport.bottom());
    let scroll = ui.style().spacing.scroll;
    let scrollbar_zone = scroll.bar_width + scroll.bar_inner_margin + scroll.bar_outer_margin;

    // ---- 鼠标拖选(3FUI `DragSelectZoneRatio = 1F`)----
    let drag_id = drag_select_id();
    let mut drag: Option<DragSelectState> = ui.ctx().data(|data| data.get_temp(drag_id));
    // 本帧释放时是否刚结束一次拖选（拖选结束不再触发单击/双击选择语义）。
    let mut released_drag = false;
    let pressed = ui.input(|input| input.pointer.button_pressed(egui::PointerButton::Primary));
    if pressed {
        let pos = ui.input(|input| input.pointer.interact_pos());
        if let Some(pos) = pos
            && viewport.contains(pos)
            && pos.x < viewport.right() - scrollbar_zone
            && let Some(layout) = rows.iter().find(|layout| layout.rect.contains(pos))
        {
            // 行内 checkbox 属于勾选控件：按下不启动拖选（上游 checkbox 分支提前返回）。
            if !layout.checkbox_rect.contains(pos) {
                let modifiers = ui.input(|input| input.modifiers);
                drag = Some(DragSelectState {
                    start: layout.row,
                    press_pos: pos,
                    additive: modifiers.ctrl || modifiers.command,
                    base: selector.row_selection.rows.clone(),
                    active: false,
                });
            }
        }
    }
    if let Some(mut active_drag) = drag {
        let pointer_down =
            ui.input(|input| input.pointer.button_down(egui::PointerButton::Primary));
        let pointer = ui.input(|input| input.pointer.interact_pos());
        if !pointer_down {
            // 释放：结束拖选；越过阈值时本帧不执行单击选择。
            released_drag = active_drag.active;
            ui.ctx()
                .data_mut(|data| data.remove::<DragSelectState>(drag_id));
        } else {
            if let Some(pointer) = pointer {
                let moved = (pointer - active_drag.press_pos).length();
                if moved > DRAG_SELECT_THRESHOLD {
                    active_drag.active = true;
                }
                if active_drag.active {
                    let range = drag_select_range(&data, &rows, active_drag.press_pos.y, pointer.y);
                    if !range.is_empty() {
                        selector.current_row =
                            apply_drag_selection(&mut selector.row_selection, &active_drag, range);
                    }
                    // 拖选期间焦点固定在列表，释放后键盘选择继续可用。
                    ui.ctx()
                        .memory_mut(|memory| memory.request_focus(list_focus.id));
                }
            }
            ui.ctx()
                .data_mut(|data| data.insert_temp(drag_id, active_drag));
        }
    }

    // 鼠标单击（3FUI `处理点击选择`）：行体更新选择/当前行，行内 checkbox 只切换勾选，
    // 空区单击清空选中。使用全局指针事件按行矩形判定，避免整行 click 交互抢占 checkbox 单击。
    if !released_drag && let Some(pos) = pointer_click_pos(ui) {
        let modifiers = StreamRowModifiers::from_egui(ui.input(|input| input.modifiers));
        if let Some(layout) = rows
            .iter()
            .find(|layout| layout.rect.contains(pos) && ui.rect_contains_pointer(layout.rect))
        {
            if !layout.checkbox_rect.contains(pos) {
                selector.current_row = click_row_selection(
                    &data,
                    &mut selector.row_selection,
                    selector.current_row,
                    layout.row,
                    modifiers,
                );
            }
            // 3FUI checkbox 分支也会 `Focus`：点击行/checkbox 后键盘落到列表。
            ui.ctx()
                .memory_mut(|memory| memory.request_focus(list_focus.id));
        } else if is_blank_list_click(viewport, content_top, content_bottom, scrollbar_zone, pos) {
            // 上游 `处理点击选择(hitRow < 0)`：空区单击清空选中；`_selectionAnchor` 保持不变。
            selector.row_selection.rows.clear();
            selector.current_row = None;
            ui.ctx()
                .memory_mut(|memory| memory.request_focus(list_focus.id));
        }
    }

    // 双击整行切换勾选（3FUI `ItemDoubleClick`；拖选结束不触发）。
    if !released_drag
        && let Some(pos) = pointer_double_click_pos(ui)
        && let Some(layout) = rows.iter().find(|layout| layout.rect.contains(pos))
    {
        // 仅当选择器窗口是该点最上层时才切换：避免错误弹窗/通知遮住列表时穿透双击。
        if ui.rect_contains_pointer(layout.rect) {
            selector.toggle(layout.row.kind, layout.row.index);
        }
    }

    // 键盘只在列表持有焦点时生效（3FUI 焦点在 ListView 上时才响应 KeyDown）。
    // 注意：单击行会在本帧稍早请求焦点，因此这里重新查询而不是用帧首状态。
    let list_focused = ui.ctx().memory(|memory| memory.has_focus(list_focus.id));
    if list_focused {
        handle_list_keys(ui, &data, selector, &rows);
    }

    paint_rows(ui, selector, theme, &rows);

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

/// 一行在布局后得到的屏幕矩形、checkbox 方框矩形与行背景占位 shape。
#[derive(Clone, Copy)]
struct ListRowLayout {
    row: StreamRow,
    rect: egui::Rect,
    checkbox_rect: egui::Rect,
    background: egui::layers::ShapeIdx,
}

/// 拖选生效阈值（逻辑点；上游 `DragThreshold` 取系统拖拽尺寸，WinForms 默认约 4）。
const DRAG_SELECT_THRESHOLD: f32 = 4.0;

/// 进行中的鼠标拖选（3FUI `DragSelectZoneRatio = 1F`：整行宽度都是拖选区）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct DragSelectState {
    /// 按下点所在行（拖选区间起点）。
    start: StreamRow,
    /// 按下点坐标（判断拖拽阈值与垂直区间）。
    press_pos: egui::Pos2,
    /// Ctrl 拖选：并入按下前已选中的行（上游 `_dragCtrlHeld` + `_dragPreSelectedIndices`）。
    additive: bool,
    /// 按下前的已选中行快照（仅 Ctrl 拖选使用）。
    base: HashSet<StreamRow>,
    /// 是否已越过拖拽阈值（未越过时保持单击语义，不改变选择）。
    active: bool,
}

/// 拖选状态在 egui 临时数据里的 key（窗口关闭/重开自然失效）。
fn drag_select_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-stream-selector-drag-select")
}

/// 拖选命中的行区间：行等宽，按按下点到当前指针的垂直区间判定（上游用橡皮筋矩形与行求交）。
///
/// 返回跨组连续区间（含按下行与指针所在行）；指针落在行间空隙时按相邻行处理。
#[must_use]
fn drag_select_range(
    data: &StreamSelectorData,
    rows: &[ListRowLayout],
    press_y: f32,
    pointer_y: f32,
) -> Vec<StreamRow> {
    let (top, bottom) = if press_y <= pointer_y {
        (press_y, pointer_y)
    } else {
        (pointer_y, press_y)
    };
    let hits: Vec<StreamRow> = rows
        .iter()
        .filter(|layout| layout.rect.bottom() >= top && layout.rect.top() <= bottom)
        .map(|layout| layout.row)
        .collect();
    let (Some(first), Some(last)) = (hits.first().copied(), hits.last().copied()) else {
        return Vec::new();
    };
    row_range(data, first, last)
}

/// 应用拖选结果：Ctrl 拖选并入按下前选择，否则替换；锚点保持不变（上游 `设置选中集合` 不改
/// `_selectionAnchor`）。返回拖选区间末端行（作为当前行）。
fn apply_drag_selection(
    selection: &mut StreamRowSelection,
    drag: &DragSelectState,
    range: Vec<StreamRow>,
) -> Option<StreamRow> {
    let mut rows: HashSet<StreamRow> = if drag.additive {
        drag.base.clone()
    } else {
        HashSet::new()
    };
    rows.extend(range.iter().copied());
    selection.rows = rows;
    range.last().copied()
}

/// 空区单击判定（上游 `处理点击选择(hitRow < 0)`：清空选中）。行内容块之外、非滚动条区域才算空区；
/// 行间空隙与分组标题属于内容块，不触发清空（上游点在分组标题上也不清空）。
fn is_blank_list_click(
    viewport: egui::Rect,
    content_top: f32,
    content_bottom: f32,
    scrollbar_zone: f32,
    pos: egui::Pos2,
) -> bool {
    viewport.contains(pos)
        && pos.x < viewport.right() - scrollbar_zone
        && (pos.y < content_top || pos.y > content_bottom)
}

/// Tab / Shift+Tab(3FUI `UltraDetailListView1_PreviewKeyDown` + `KeyDown`)。
///
/// - Tab：上游把 Tab 标成输入键，`KeyDown` 对所有 `Selected` 项 `Checked = Not Checked`，焦点停在
///   列表；这里同时取消 egui 原生的 Tab 焦点移动（焦点锁在获得焦点的下一帧才生效，这里兜底）；
/// - Shift+Tab：上游 `e.Modifiers <> Keys.None` → 不吞键，Tab 按对话框导航键离开列表；焦点锁会
///   一并吞掉 Shift+Tab，所以这里显式让焦点按链回到前一个控件；
/// - 其它修饰(Ctrl/Alt+Tab)：上游同样不吞键（交给对话框导航）；这里没有可预知的下一控件，保持
///   焦点在列表（模块头记为差异），至少不能误触发勾选切换。
fn handle_list_tab(
    ui: &egui::Ui,
    selector: &mut StreamSelectorState,
    snapshot: &StreamProbeSnapshot,
) {
    if !ui.input(|input| input.key_pressed(egui::Key::Tab)) {
        return;
    }
    if !ui.ctx().memory(|memory| memory.has_focus(list_focus_id())) {
        return;
    }
    let modifiers = ui.input(|input| input.modifiers);
    if modifiers.shift_only() {
        ui.input_mut(|input| {
            input.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab);
        });
        ui.ctx()
            .memory_mut(|memory| memory.move_focus(egui::FocusDirection::Previous));
        return;
    }
    if modifiers.any() {
        // Ctrl/Alt+Tab：上游不把 Tab 当输入键、交给对话框导航；这里没有可预知的下一控件，保持焦点
        // 在列表（模块头记为差异），至少不能误触发勾选切换。
        ui.ctx()
            .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
        return;
    }
    ui.input_mut(|input| {
        input.consume_key(egui::Modifiers::NONE, egui::Key::Tab);
    });
    ui.ctx()
        .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    if let StreamProbeSnapshot::Ready(data) = snapshot {
        apply_row_action(
            data,
            &selector.row_selection,
            &mut selector.checked,
            StreamRowAction::ToggleEach,
        );
    }
}

/// 列表持有键盘焦点时的按键处理（3FUI `UltraDetailListView.OnKeyDown/ProcessCmdKey` 与窗体
/// `KeyDown`）：Space 批量切换、方向键导航、选中行勾选快捷键。
fn handle_list_keys(
    ui: &mut egui::Ui,
    data: &StreamSelectorData,
    selector: &mut StreamSelectorState,
    rows: &[ListRowLayout],
) {
    let modifiers = ui.input(|input| input.modifiers);
    let mods = StreamRowModifiers::from_egui(modifiers);
    // Alt 组合留给平台/菜单（WinForms 里 Alt+方向键也不进列表）。
    if modifiers.alt {
        return;
    }
    // Ctrl+A：全选所有行（3FUI `ProcessCmdKey`：`Keys.A Or Keys.Control` → `SelectAll`）。
    // 只改选择（选中全部流），不动勾选态；上游 `SelectAll` 也不改 `_selectionAnchor`。
    if mods.ctrl
        && !mods.shift
        && ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::A))
    {
        selector.row_selection.rows = stream_rows(data).into_iter().collect();
        return;
    }
    // Space：上游控制类 `OnKeyDown` 的批量切换，不移动焦点、与方向键无关。
    if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Space)) {
        apply_row_action(
            data,
            &selector.row_selection,
            &mut selector.checked,
            StreamRowAction::Toggle,
        );
        return;
    }

    let page = visible_page_rows(ui, rows);
    let ctrl_only = mods.ctrl && !mods.shift;
    let nav_modifiers = if ctrl_only {
        egui::Modifiers::CTRL
    } else if mods.shift {
        egui::Modifiers::SHIFT
    } else {
        egui::Modifiers::NONE
    };
    let mut nav = ui.input_mut(|input| consume_nav_action(input, nav_modifiers, page));
    if ctrl_only {
        // Ctrl+PageUp/Home/… 上游未接管；只保留 Ctrl+↑/↓ 的“移动焦点不改选择”。
        nav = nav.filter(|action| matches!(action, StreamNavAction::Up | StreamNavAction::Down));
    }
    if let Some(action) = nav {
        selector.current_row = apply_nav_selection(
            data,
            &mut selector.row_selection,
            selector.current_row,
            action,
            mods,
        );
        if let Some(target) = selector.current_row
            && let Some(layout) = rows.iter().find(|layout| layout.row == target)
        {
            ui.scroll_to_rect(layout.rect, None);
        }
        // 键已被列表消费：取消 egui 的空间焦点移动（防止焦点锁生效前方向键跳控件）。
        ui.ctx()
            .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    }

    if let Some(action) = ui.input_mut(|input| consume_row_action(input, mods.shift)) {
        apply_row_action(data, &selector.row_selection, &mut selector.checked, action);
    }
}

/// 行视觉（必要的绘制）：选中行整行填充；当前行弱描边（不随键盘焦点变成焦点环）。
fn paint_rows(
    ui: &egui::Ui,
    selector: &StreamSelectorState,
    theme: &Theme,
    rows: &[ListRowLayout],
) {
    let corner = egui::CornerRadius::same(theme.radius_dialog);
    for layout in rows {
        if selector.row_selection.contains(layout.row) {
            ui.painter().set(
                layout.background,
                egui::Shape::rect_filled(layout.rect, corner, theme.selected),
            );
        }
    }
    let Some(current) = selector.current_row else {
        return;
    };
    let Some(layout) = rows.iter().find(|layout| layout.row == current) else {
        return;
    };
    ui.painter().rect_stroke(
        layout.rect,
        corner,
        current_row_stroke(theme),
        egui::StrokeKind::Inside,
    );
}

/// 当前行描边：始终用弱色区分当前行，不绘制键盘焦点矩形。
fn current_row_stroke(theme: &Theme) -> egui::Stroke {
    egui::Stroke::new(1.0, theme.text_weak)
}

/// `widgets::param_checkbox` 内部方框的矩形（与 `widgets.rs` 一致：左侧、垂直居中、边长
/// `theme.checkbox_size`）；用于区分“点击 checkbox”和“点击行体”。
fn checkbox_box_rect(theme: &Theme, response_rect: egui::Rect) -> egui::Rect {
    let size = theme.checkbox_size;
    egui::Rect::from_min_size(
        egui::pos2(response_rect.left(), response_rect.center().y - size * 0.5),
        egui::vec2(size, size),
    )
}

/// 读取本帧主键单击释放位置（单击行更新当前行用；双击由 [`pointer_double_click_pos`] 处理）。
fn pointer_click_pos(ui: &egui::Ui) -> Option<egui::Pos2> {
    ui.input(|input| {
        input
            .pointer
            .button_clicked(egui::PointerButton::Primary)
            .then(|| input.pointer.interact_pos())
            .flatten()
    })
}

/// 本帧列表完整可见的行数（PageUp/PageDown 的一屏步长，对齐 3FUI `估算可见行数`），至少为 1。
fn visible_page_rows(ui: &egui::Ui, rows: &[ListRowLayout]) -> usize {
    let clip = ui.clip_rect();
    rows.iter()
        .filter(|layout| clip.contains_rect(layout.rect))
        .count()
        .max(1)
}

/// 消费导航键（↑/↓/PageUp/PageDown/Home/End），返回对应动作。
///
/// `modifiers` 只用于匹配“该组合键确实被按下”；选择语义由 [`apply_nav_selection`] 决定。
fn consume_nav_action(
    input: &mut egui::InputState,
    modifiers: egui::Modifiers,
    page: usize,
) -> Option<StreamNavAction> {
    if input.consume_key(modifiers, egui::Key::ArrowUp) {
        Some(StreamNavAction::Up)
    } else if input.consume_key(modifiers, egui::Key::ArrowDown) {
        Some(StreamNavAction::Down)
    } else if input.consume_key(modifiers, egui::Key::PageUp) {
        Some(StreamNavAction::PageUp { page })
    } else if input.consume_key(modifiers, egui::Key::PageDown) {
        Some(StreamNavAction::PageDown { page })
    } else if input.consume_key(modifiers, egui::Key::Home) {
        Some(StreamNavAction::Home)
    } else if input.consume_key(modifiers, egui::Key::End) {
        Some(StreamNavAction::End)
    } else {
        None
    }
}

/// 消费勾选快捷键（3FUI 窗体 `KeyDown`）：Enter/`=`/`+` → 勾选；Delete/`-` → 取消勾选。
///
/// Space 不在此处理：它由 [`handle_list_keys`] 按上游控制类的批量语义单独处理。上游要求
/// `e.Modifiers = Keys.None`；这里额外放行 Shift 修饰的 Plus/Equals，否则美式等布局上无法输入
/// `+`（见模块头“与 3FUI 的差异”）。
fn consume_row_action(input: &mut egui::InputState, shift: bool) -> Option<StreamRowAction> {
    if shift {
        if input.consume_key(egui::Modifiers::SHIFT, egui::Key::Plus)
            || input.consume_key(egui::Modifiers::SHIFT, egui::Key::Equals)
        {
            return Some(StreamRowAction::Check);
        }
        return None;
    }
    if input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
        || input.consume_key(egui::Modifiers::NONE, egui::Key::Plus)
        || input.consume_key(egui::Modifiers::NONE, egui::Key::Equals)
    {
        Some(StreamRowAction::Check)
    } else if input.consume_key(egui::Modifiers::NONE, egui::Key::Minus)
        || input.consume_key(egui::Modifiers::NONE, egui::Key::Delete)
    {
        Some(StreamRowAction::Uncheck)
    } else {
        None
    }
}

/// 让聚焦控件独占方向键（egui 默认会用方向键做空间焦点移动）。
fn lock_arrow_keys(ui: &egui::Ui, id: egui::Id) {
    ui.ctx().memory_mut(|memory| {
        memory.set_focus_lock_filter(
            id,
            egui::EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..egui::EventFilter::default()
            },
        );
    });
}

/// 列表焦点 widget 独占 Tab 与方向键（3FUI `PreviewKeyDown` 把勾选快捷键标成输入键；方向键由
/// 列表导航消费），任何情况下都不让 egui 用它们切换控件焦点。Shift+Tab 在 [`handle_list_tab`]
/// 里显式按焦点链后退。
fn lock_list_keys(ui: &egui::Ui, id: egui::Id) {
    ui.ctx().memory_mut(|memory| {
        memory.set_focus_lock_filter(
            id,
            egui::EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                ..egui::EventFilter::default()
            },
        );
    });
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
    selector_button_enabled(ui, &theme, text, width, true)
}

fn selector_button_enabled(
    ui: &mut egui::Ui,
    theme: &Theme,
    text: &str,
    width: f32,
    enabled: bool,
) -> egui::Response {
    let mut style = widgets::ButtonStyle::themed(
        theme,
        theme.font_button,
        Some(egui::CornerRadius::same(theme.radius_dialog)),
    );
    style.text_color = Some(theme.button_text);
    let response = widgets::surface_button_enabled(
        ui,
        text,
        width,
        STREAM_SELECTOR_PANEL_HEIGHT,
        style,
        enabled,
    );
    // 上游只有列表处理方向键；按钮获得焦点时方向键不应触发 egui 空间焦点移动。
    lock_arrow_keys(ui, response.id);
    response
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
        click_events_with(pos, egui::Modifiers::NONE)
    }

    /// 带修饰键的主键按下+抬起事件（先发 `ModifiersChanged`，egui 的修饰键状态来自它）。
    fn click_events_with(pos: egui::Pos2, modifiers: egui::Modifiers) -> Vec<egui::Event> {
        vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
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
    fn bitrate_stream_selector_uses_primary() {
        // 比特率可视化等未显式传功能的调用点：媒体流选择器默认使用主要编码任务。
        let mut selector = StreamSelectorState::default();
        assert_eq!(selector.feature, FfmpegFeature::PrimaryEncode);
        selector.feature = FfmpegFeature::Mux;
        selector.open_with("0", "", "", "");
        assert_eq!(
            selector.feature,
            FfmpegFeature::PrimaryEncode,
            "默认打开入口应回到主要编码任务"
        );
        selector.open_with_for_feature(FfmpegFeature::Mux, "0", "", "", "");
        assert_eq!(selector.feature, FfmpegFeature::Mux);
    }

    #[test]
    fn demo_data_has_languages_titles_and_three_kinds() {
        let data = parse_ffprobe_stream_output(DEMO_OUTPUT).expect("演示输出可解析");
        assert_eq!(data.video.len(), 3);
        assert_eq!(data.audio.len(), 2);
        assert_eq!(data.subtitle.len(), 2);
        assert!(
            data.video
                .iter()
                .any(|stream| stream.title == "HDR 演示 2160p")
        );
        assert!(data.audio.iter().any(|stream| stream.language == "chi"));
        assert!(
            data.subtitle
                .iter()
                .any(|stream| stream.title == "English SDH")
        );
    }

    // -----------------------------------------------------------------------
    // 键盘导航/勾选的纯函数
    // -----------------------------------------------------------------------

    fn row(kind: StreamKind, index: usize) -> StreamRow {
        StreamRow { kind, index }
    }

    fn data_with(video: usize, audio: usize, subtitle: usize) -> StreamSelectorData {
        use ffmpegfreeui_rs_core::probe::streams::StreamInfo;

        let streams = |count: usize| vec![StreamInfo::default(); count];
        StreamSelectorData {
            video: streams(video),
            audio: streams(audio),
            subtitle: streams(subtitle),
        }
    }

    #[test]
    fn stream_rows_are_contiguous_and_skip_empty_groups() {
        let data = data_with(2, 0, 1);
        assert_eq!(
            stream_rows(&data),
            vec![
                row(StreamKind::Video, 0),
                row(StreamKind::Video, 1),
                row(StreamKind::Subtitle, 0)
            ]
        );
        assert!(stream_rows(&StreamSelectorData::default()).is_empty());
    }

    #[test]
    fn row_position_round_trips_and_rejects_missing_rows() {
        let data = data_with(1, 2, 1);
        for (position, current) in stream_rows(&data).into_iter().enumerate() {
            assert_eq!(row_position(&data, current), Some(position));
            assert_eq!(row_at(&data, position), Some(current));
        }
        assert_eq!(row_at(&data, 4), None);
        assert_eq!(row_position(&data, row(StreamKind::Video, 1)), None);
        assert_eq!(row_position(&data, row(StreamKind::Audio, 9)), None);
        assert_eq!(
            clamp_row(&data, Some(row(StreamKind::Subtitle, 0))),
            Some(row(StreamKind::Subtitle, 0))
        );
        assert_eq!(clamp_row(&data, Some(row(StreamKind::Audio, 2))), None);
        assert_eq!(clamp_row(&data, None), None);
    }

    #[test]
    fn navigate_empty_list_has_no_current_row() {
        let data = StreamSelectorData::default();
        for action in [
            StreamNavAction::Up,
            StreamNavAction::Down,
            StreamNavAction::PageUp { page: 3 },
            StreamNavAction::PageDown { page: 3 },
            StreamNavAction::Home,
            StreamNavAction::End,
        ] {
            assert_eq!(navigate(&data, None, action), None, "{action:?}");
            assert_eq!(
                navigate(&data, Some(row(StreamKind::Video, 0)), action),
                None,
                "{action:?}"
            );
        }
    }

    #[test]
    fn navigate_moves_across_groups_and_stops_at_list_edges() {
        let data = data_with(2, 2, 1);
        assert_eq!(
            navigate(&data, Some(row(StreamKind::Video, 0)), StreamNavAction::Up),
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Video, 1)),
                StreamNavAction::Down
            ),
            Some(row(StreamKind::Audio, 0))
        );
        assert_eq!(
            navigate(&data, Some(row(StreamKind::Audio, 0)), StreamNavAction::Up),
            Some(row(StreamKind::Video, 1))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Subtitle, 0)),
                StreamNavAction::Down
            ),
            Some(row(StreamKind::Subtitle, 0))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Audio, 0)),
                StreamNavAction::Home
            ),
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            navigate(&data, Some(row(StreamKind::Video, 1)), StreamNavAction::End),
            Some(row(StreamKind::Subtitle, 0))
        );
    }

    #[test]
    fn navigate_skips_empty_groups_and_treats_stale_row_as_none() {
        let data = data_with(0, 2, 1);
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Audio, 1)),
                StreamNavAction::Down
            ),
            Some(row(StreamKind::Subtitle, 0))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Subtitle, 0)),
                StreamNavAction::Up
            ),
            Some(row(StreamKind::Audio, 1))
        );
        // 数据重读后当前行可能失效：按无当前行处理（任何导航键 → 首行）。
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Video, 0)),
                StreamNavAction::Down
            ),
            Some(row(StreamKind::Audio, 0))
        );
        assert_eq!(
            navigate(&data, Some(row(StreamKind::Video, 0)), StreamNavAction::Up),
            Some(row(StreamKind::Audio, 0))
        );
    }

    #[test]
    fn navigate_pages_from_none_and_clamps_page_steps() {
        let data = data_with(3, 2, 2); // 7 行：v0 v1 v2 a0 a1 s0 s1
        assert_eq!(
            navigate(&data, None, StreamNavAction::PageDown { page: 3 }),
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            navigate(&data, None, StreamNavAction::PageUp { page: 3 }),
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            navigate(&data, None, StreamNavAction::Up),
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Video, 0)),
                StreamNavAction::PageDown { page: 3 }
            ),
            Some(row(StreamKind::Audio, 0))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Video, 1)),
                StreamNavAction::PageUp { page: 3 }
            ),
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Subtitle, 1)),
                StreamNavAction::PageUp { page: 3 }
            ),
            Some(row(StreamKind::Audio, 0))
        );
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Audio, 0)),
                StreamNavAction::PageDown { page: 99 }
            ),
            Some(row(StreamKind::Subtitle, 1))
        );
        // page=0 按 1 行处理，避免原地不动。
        assert_eq!(
            navigate(
                &data,
                Some(row(StreamKind::Video, 1)),
                StreamNavAction::PageDown { page: 0 }
            ),
            Some(row(StreamKind::Video, 2))
        );
    }

    #[test]
    fn click_selection_plain_ctrl_shift_and_anchor() {
        let data = data_with(3, 2, 2); // v0 v1 v2 a0 a1 s0 s1
        let mut selection = StreamRowSelection::default();
        // 无修饰单击：单选 + 锚点。
        let current = click_row_selection(
            &data,
            &mut selection,
            None,
            row(StreamKind::Video, 0),
            StreamRowModifiers::NONE,
        );
        assert_eq!(current, Some(row(StreamKind::Video, 0)));
        assert_eq!(selection.rows, HashSet::from([row(StreamKind::Video, 0)]));
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 0)));
        // Ctrl+单击：切换该行并入/移出，锚点移到该行。
        let ctrl = StreamRowModifiers {
            ctrl: true,
            shift: false,
        };
        click_row_selection(
            &data,
            &mut selection,
            current,
            row(StreamKind::Video, 2),
            ctrl,
        );
        assert_eq!(
            selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 2)])
        );
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 2)));
        click_row_selection(
            &data,
            &mut selection,
            current,
            row(StreamKind::Video, 0),
            ctrl,
        );
        assert_eq!(selection.rows, HashSet::from([row(StreamKind::Video, 2)]));
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 0)));
        // Shift+单击：锚点到该行的区间（替换原选择），锚点不动。
        let shift = StreamRowModifiers {
            ctrl: false,
            shift: true,
        };
        let current = click_row_selection(
            &data,
            &mut selection,
            current,
            row(StreamKind::Audio, 1),
            shift,
        );
        assert_eq!(current, Some(row(StreamKind::Audio, 1)));
        assert_eq!(
            selection.rows,
            HashSet::from([
                row(StreamKind::Video, 0),
                row(StreamKind::Video, 1),
                row(StreamKind::Video, 2),
                row(StreamKind::Audio, 0),
                row(StreamKind::Audio, 1),
            ])
        );
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 0)));
        // Ctrl+Shift+单击：区间并入原选择。
        selection.rows = HashSet::from([row(StreamKind::Subtitle, 0)]);
        selection.anchor = Some(row(StreamKind::Video, 1));
        click_row_selection(
            &data,
            &mut selection,
            None,
            row(StreamKind::Video, 2),
            StreamRowModifiers {
                ctrl: true,
                shift: true,
            },
        );
        assert_eq!(
            selection.rows,
            HashSet::from([
                row(StreamKind::Video, 1),
                row(StreamKind::Video, 2),
                row(StreamKind::Subtitle, 0),
            ])
        );
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 1)));
        // 锚点失效时 Shift+单击等价于单击。
        selection.anchor = Some(row(StreamKind::Video, 9));
        click_row_selection(
            &data,
            &mut selection,
            None,
            row(StreamKind::Audio, 0),
            shift,
        );
        assert_eq!(selection.rows, HashSet::from([row(StreamKind::Audio, 0)]));
        assert_eq!(selection.anchor, Some(row(StreamKind::Audio, 0)));
        // 失效行不改变任何状态。
        let before = selection.clone();
        let current = Some(row(StreamKind::Audio, 0));
        assert_eq!(
            click_row_selection(
                &data,
                &mut selection,
                current,
                row(StreamKind::Video, 9),
                ctrl
            ),
            current
        );
        assert_eq!(selection, before);
    }

    #[test]
    fn keyboard_nav_plain_selects_shift_extends_and_ctrl_moves_focus_only() {
        let data = data_with(2, 2, 1); // v0 v1 a0 a1 s0
        let mut selection = StreamRowSelection::default();
        let none = StreamRowModifiers::NONE;
        let shift = StreamRowModifiers {
            ctrl: false,
            shift: true,
        };
        let ctrl = StreamRowModifiers {
            ctrl: true,
            shift: false,
        };
        // 无当前行时任何导航都落到首行并单选（上游 `键盘导航` 的无焦点分支）。
        let current = apply_nav_selection(&data, &mut selection, None, StreamNavAction::Down, none);
        assert_eq!(current, Some(row(StreamKind::Video, 0)));
        assert_eq!(selection.rows, HashSet::from([row(StreamKind::Video, 0)]));
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 0)));
        // 无修饰：当前行与选择一起移动，锚点跟随。
        let current =
            apply_nav_selection(&data, &mut selection, current, StreamNavAction::Down, none);
        assert_eq!(current, Some(row(StreamKind::Video, 1)));
        assert_eq!(selection.rows, HashSet::from([row(StreamKind::Video, 1)]));
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 1)));
        // Shift+↓：从锚点扩展到新当前行，锚点不动。
        let current =
            apply_nav_selection(&data, &mut selection, current, StreamNavAction::Down, shift);
        assert_eq!(current, Some(row(StreamKind::Audio, 0)));
        assert_eq!(
            selection.rows,
            HashSet::from([row(StreamKind::Video, 1), row(StreamKind::Audio, 0)])
        );
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 1)));
        // 再 Shift+↓：上游 `键盘导航` 每次都从 `_selectionAnchor` 计算目标行，因此重复按键
        // 仍停在“锚点+1”（选择不继续扩大）——这是上游实现语义，与本项目记录的差异一致。
        let current =
            apply_nav_selection(&data, &mut selection, current, StreamNavAction::Down, shift);
        assert_eq!(current, Some(row(StreamKind::Audio, 0)));
        assert_eq!(
            selection.rows,
            HashSet::from([row(StreamKind::Video, 1), row(StreamKind::Audio, 0)])
        );
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 1)));
        // Ctrl+↓：只移动当前行（焦点基准），不改变选择与锚点。
        let current =
            apply_nav_selection(&data, &mut selection, current, StreamNavAction::Down, ctrl);
        assert_eq!(current, Some(row(StreamKind::Audio, 1)));
        assert_eq!(selection.rows.len(), 2);
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 1)));
        // 再按无修饰↑：基准是锚点（上游 `_selectionAnchor`）而不是 Ctrl 移动后的当前行，
        // 因此从 v1 上移到 v0，选择收敛到 v0、锚点跟随。
        let current =
            apply_nav_selection(&data, &mut selection, current, StreamNavAction::Up, none);
        assert_eq!(current, Some(row(StreamKind::Video, 0)));
        assert_eq!(selection.rows, HashSet::from([row(StreamKind::Video, 0)]));
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 0)));
        // Shift+↓ 从新锚点正向扩展。
        apply_nav_selection(&data, &mut selection, current, StreamNavAction::Down, shift);
        assert_eq!(
            selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 1)])
        );
        assert_eq!(selection.anchor, Some(row(StreamKind::Video, 0)));
        // 空列表：清空选择。
        let empty = StreamSelectorData::default();
        assert_eq!(
            apply_nav_selection(&empty, &mut selection, None, StreamNavAction::Down, none),
            None
        );
        assert!(selection.rows.is_empty());
        assert_eq!(selection.anchor, None);
    }

    #[test]
    fn row_actions_apply_to_all_selected_rows_like_3fui() {
        let data = data_with(3, 2, 2);
        let mut checked = StreamSelection::default();
        let mut selection = StreamRowSelection::default();
        let v0 = row(StreamKind::Video, 0);
        let v2 = row(StreamKind::Video, 2);
        let a0 = row(StreamKind::Audio, 0);
        // 没有选中行：任何动作都不生效。
        assert_eq!(
            apply_row_action(&data, &selection, &mut checked, StreamRowAction::Check),
            0
        );
        assert!(checked.video.is_empty());
        // Enter/`+`(Check)只勾选选中行，其余行保持不变。
        selection.rows = HashSet::from([v0, a0]);
        assert_eq!(
            apply_row_action(&data, &selection, &mut checked, StreamRowAction::Check),
            2
        );
        assert!(checked.contains(StreamKind::Video, 0));
        assert!(checked.contains(StreamKind::Audio, 0));
        assert!(!checked.contains(StreamKind::Video, 1));
        // Delete/`-`(Uncheck)只取消选中行。
        assert_eq!(
            apply_row_action(&data, &selection, &mut checked, StreamRowAction::Uncheck),
            2
        );
        assert!(!checked.contains(StreamKind::Video, 0));
        assert!(!checked.contains(StreamKind::Audio, 0));
        // Tab(ToggleEach)逐行翻转。
        checked.set(StreamKind::Video, 0, true);
        assert_eq!(
            apply_row_action(&data, &selection, &mut checked, StreamRowAction::ToggleEach),
            2
        );
        assert!(!checked.contains(StreamKind::Video, 0));
        assert!(checked.contains(StreamKind::Audio, 0));
        // Space(Toggle)统一设成“首个选中行勾选态的相反值”，不是逐行翻转。
        checked.set(StreamKind::Video, 0, true);
        checked.set(StreamKind::Audio, 0, false);
        assert_eq!(
            apply_row_action(&data, &selection, &mut checked, StreamRowAction::Toggle),
            2
        );
        assert!(!checked.contains(StreamKind::Video, 0));
        assert!(!checked.contains(StreamKind::Audio, 0));
        // 首个选中行未勾选时统一勾选。
        assert_eq!(
            apply_row_action(&data, &selection, &mut checked, StreamRowAction::Toggle),
            2
        );
        assert!(checked.contains(StreamKind::Video, 0));
        assert!(checked.contains(StreamKind::Audio, 0));
        // 选中行顺序 = 跨组顺序（首个选中行是视频 0 而不是哈希顺序）。
        selection.rows = HashSet::from([v2, v0]);
        assert_eq!(selected_in_order(&data, &selection), vec![v0, v2]);
        // 数据重读后失效行被忽略、不写入越界索引。
        let shorter = data_with(1, 1, 1);
        let mut stale = StreamRowSelection {
            rows: HashSet::from([v2]),
            anchor: Some(v2),
        };
        stale.clamp(&shorter);
        assert!(stale.rows.is_empty());
        assert_eq!(stale.anchor, None);
        let mut stale_checked = StreamSelection::default();
        assert_eq!(
            apply_row_action(&shorter, &stale, &mut stale_checked, StreamRowAction::Check),
            0
        );
        assert!(stale_checked.video.is_empty());
    }

    #[test]
    fn drag_selection_merges_or_replaces_and_keeps_anchor() {
        let data = data_with(3, 2, 2); // v0 v1 v2 a0 a1 s0 s1
        let v0 = row(StreamKind::Video, 0);
        let v2 = row(StreamKind::Video, 2);
        let a0 = row(StreamKind::Audio, 0);
        let mut selection = StreamRowSelection::default();
        let drag = |start, additive, base: HashSet<StreamRow>| DragSelectState {
            start,
            press_pos: egui::pos2(0.0, 0.0),
            additive,
            base,
            active: true,
        };
        // 普通拖选：选择 = 拖选区间（替换原选择），锚点不动。
        selection.anchor = Some(v0);
        selection.rows = HashSet::from([v0]);
        let end = apply_drag_selection(
            &mut selection,
            &drag(v0, false, HashSet::new()),
            row_range(&data, v0, a0),
        );
        assert_eq!(end, Some(a0));
        assert_eq!(
            selection.rows,
            HashSet::from([v0, row(StreamKind::Video, 1), v2, a0])
        );
        assert_eq!(selection.anchor, Some(v0), "拖选不改变锚点");
        // Ctrl+拖选：并入按下前选择。
        let base = selection.rows.clone();
        selection.rows = HashSet::from([row(StreamKind::Subtitle, 1)]);
        let end = apply_drag_selection(
            &mut selection,
            &drag(row(StreamKind::Subtitle, 0), true, base.clone()),
            row_range(
                &data,
                row(StreamKind::Subtitle, 0),
                row(StreamKind::Subtitle, 1),
            ),
        );
        assert_eq!(end, Some(row(StreamKind::Subtitle, 1)));
        assert!(selection.rows.contains(&row(StreamKind::Subtitle, 1)));
        assert!(selection.rows.contains(&v0), "Ctrl 拖选应并入按下前选择");
        assert_eq!(selection.rows.len(), base.len() + 2);
        assert_eq!(selection.anchor, Some(v0));
    }

    #[test]
    fn blank_area_click_predicate_matches_list_semantics() {
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 300.0));
        let scrollbar = 12.0;
        // 内容块上方/下方的行外区域 = 空区；内容块内（含行间空隙/分组标题）= 非空区。
        assert!(is_blank_list_click(
            viewport,
            40.0,
            260.0,
            scrollbar,
            egui::pos2(100.0, 20.0)
        ));
        assert!(is_blank_list_click(
            viewport,
            40.0,
            260.0,
            scrollbar,
            egui::pos2(100.0, 280.0)
        ));
        assert!(!is_blank_list_click(
            viewport,
            40.0,
            260.0,
            scrollbar,
            egui::pos2(100.0, 150.0)
        ));
        // 滚动条占位不算空区（上游滚动条点击不改变选择）。
        assert!(!is_blank_list_click(
            viewport,
            40.0,
            260.0,
            scrollbar,
            egui::pos2(195.0, 280.0)
        ));
        // 视口外不算空区。
        assert!(!is_blank_list_click(
            viewport,
            40.0,
            260.0,
            scrollbar,
            egui::pos2(100.0, 400.0)
        ));
    }

    // -----------------------------------------------------------------------
    // 键盘事件（真实 egui 帧）
    // -----------------------------------------------------------------------

    fn key_event(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// 带修饰键的按键事件（egui 从 `ModifiersChanged` 更新修饰键状态）。
    fn key_event_with(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn modifiers_event(modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::ModifiersChanged(modifiers)
    }

    /// 打开演示数据并稳定两帧布局，返回窗口。
    fn open_demo_window(ctx: &egui::Context, state: &mut AppState) {
        state.stream_selector.open_demo();
        run_show(ctx, state, Vec::new(), 1.0);
        run_show(ctx, state, Vec::new(), 1.1);
    }

    /// 行文本左上角的屏幕坐标（文本在 checkbox 右侧）。
    fn row_text_pos(output: &egui::FullOutput, prefix: &str) -> egui::Pos2 {
        text_shapes(output)
            .into_iter()
            .find(|(text, _, _)| text.starts_with(prefix))
            .unwrap_or_else(|| panic!("未绘制行「{prefix}」"))
            .1
    }

    /// 带修饰键点击指定行文本（不落在 checkbox 上）。
    fn click_row_text_with(
        ctx: &egui::Context,
        state: &mut AppState,
        prefix: &str,
        modifiers: egui::Modifiers,
        time: f64,
    ) -> egui::Pos2 {
        let output = run_show(ctx, state, Vec::new(), time);
        let click = row_text_pos(&output, prefix) + egui::vec2(8.0, 6.0);
        run_show(ctx, state, click_events_with(click, modifiers), time + 0.1);
        click
    }

    /// 点击指定行文本（无修饰键），返回点击位置。
    fn click_row_text(
        ctx: &egui::Context,
        state: &mut AppState,
        prefix: &str,
        time: f64,
    ) -> egui::Pos2 {
        click_row_text_with(ctx, state, prefix, egui::Modifiers::NONE, time)
    }

    /// 本帧列表焦点 widget 是否持有键盘焦点。
    fn list_has_focus(ctx: &egui::Context) -> bool {
        ctx.memory(|memory| memory.has_focus(list_focus_id()))
    }

    /// 连续按 Tab 直到列表获得焦点（返回尝试次数）。
    fn tab_into_list(ctx: &egui::Context, state: &mut AppState, mut time: f64) -> usize {
        for tabs in 1..=10 {
            run_show(ctx, state, vec![key_event(egui::Key::Tab)], time);
            time += 0.1;
            if list_has_focus(ctx) {
                return tabs;
            }
        }
        0
    }

    /// 收集本帧矩形 shape（矩形、填充色、描边），用于行视觉断言。
    fn rect_shapes(output: &egui::FullOutput) -> Vec<(egui::Rect, egui::Color32, egui::Stroke)> {
        fn visit(shape: &egui::Shape, out: &mut Vec<(egui::Rect, egui::Color32, egui::Stroke)>) {
            match shape {
                egui::Shape::Rect(rect) => out.push((rect.rect, rect.fill, rect.stroke)),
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

    #[test]
    fn mouse_click_selects_row_and_ctrl_click_toggles_selection() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0)]),
            "单击行应单选该行"
        );
        // 单击不切换勾选（3FUI 单击列表项不改 `Checked`）。
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 0));
        // Ctrl+单击另一行：并入选择，当前行移到该行。
        click_row_text_with(&ctx, &mut state, "0:v:2", egui::Modifiers::CTRL, 3.0);
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 2)])
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 2))
        );
        // Shift+单击：从锚点（视频 2）到该行的区间，锚点不动。
        click_row_text_with(&ctx, &mut state, "0:a:0", egui::Modifiers::SHIFT, 4.0);
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 2), row(StreamKind::Audio, 0)])
        );
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Video, 2))
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Audio, 0))
        );
    }

    #[test]
    fn mouse_click_updates_current_row_and_space_toggles_it() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:2", 2.0);
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 2)),
            "单击行应更新当前行"
        );
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 2));
        // Space 由列表批量切换处理（行 checkbox 不获得键盘焦点，不会再有 egui 假点击）：
        // 一次按键只切换一次。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Space),
            ],
            3.0,
        );
        assert!(
            state.stream_selector.checked.contains(StreamKind::Video, 2),
            "Space 应勾选选中行（只切换一次，不能因 checkbox 假点击又切回去）"
        );
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Space),
            ],
            4.0,
        );
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 2));
    }

    #[test]
    fn checkbox_click_toggles_only_that_row_and_keeps_selection() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        // 先选中视频 0，再单击视频 2 的 checkbox（3FUI `命中项复选框` 分支）。
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        let output = run_show(&ctx, &mut state, Vec::new(), 2.2);
        let text_pos = row_text_pos(&output, "0:v:2");
        let theme = state.theme;
        // checkbox 方框：边长 `checkbox_size`，取离该行文本最近的一个。
        let box_rect = rect_shapes(&output)
            .into_iter()
            .map(|(rect, _, _)| rect)
            .filter(|rect| {
                (rect.width() - theme.checkbox_size).abs() < 0.5
                    && (rect.height() - theme.checkbox_size).abs() < 0.5
            })
            .min_by(|a, b| {
                let a = (a.center().y - (text_pos.y + 6.0)).abs();
                let b = (b.center().y - (text_pos.y + 6.0)).abs();
                a.total_cmp(&b)
            })
            .expect("应绘制行 checkbox 方框");
        run_show(&ctx, &mut state, click_events(box_rect.center()), 3.0);
        assert!(
            state.stream_selector.checked.contains(StreamKind::Video, 2),
            "单击 checkbox 应勾选该行"
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0)]),
            "单击 checkbox 不应改变选择"
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0)),
            "单击 checkbox 不应改变当前行"
        );
        assert!(list_has_focus(&ctx), "单击 checkbox 也应让列表获得焦点");
        // 再单击一次（间隔超过双击阈值）：只切换一次，回到未勾选。
        run_show(&ctx, &mut state, click_events(box_rect.center()), 4.0);
        assert!(
            !state.stream_selector.checked.contains(StreamKind::Video, 2),
            "单击 checkbox 一次只应切换一次勾选"
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0)])
        );
    }

    #[test]
    fn space_uses_first_selected_row_state_for_all_selected_rows() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        // 选中视频 0（初始已勾选）与视频 2（初始未勾选）。
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        click_row_text_with(&ctx, &mut state, "0:v:2", egui::Modifiers::CTRL, 3.0);
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Space),
            ],
            4.0,
        );
        // 首个选中行（视频 0）已勾选 → 全部取消勾选。
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 0));
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 2));
        assert!(
            state.stream_selector.checked.contains(StreamKind::Video, 1),
            "未选中的行不应被 Space 影响"
        );
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Space),
            ],
            5.0,
        );
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 0));
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 2));
    }

    /// 鼠标按下/移动/释放事件（拖选用；与单击事件区分：多帧按下+移动）。
    fn pointer_press(pos: egui::Pos2, modifiers: egui::Modifiers) -> Vec<egui::Event> {
        vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers,
            },
        ]
    }

    fn pointer_release(pos: egui::Pos2, modifiers: egui::Modifiers) -> Vec<egui::Event> {
        vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers,
        }]
    }

    /// 全部行的集合（按当前演示数据）。
    fn all_rows(selector: &StreamSelectorState) -> HashSet<StreamRow> {
        selector
            .data()
            .map(|data| stream_rows(&data).into_iter().collect())
            .unwrap_or_default()
    }

    #[test]
    fn ctrl_a_selects_all_rows_without_touching_checks() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:1", 2.0);
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 1)])
        );
        let checks_before = state.stream_selector.checked.clone();
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::CTRL),
                key_event_with(egui::Key::A, egui::Modifiers::CTRL),
            ],
            3.0,
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            all_rows(&state.stream_selector),
            "Ctrl+A 应全选所有行"
        );
        assert_eq!(
            state.stream_selector.checked, checks_before,
            "Ctrl+A 不应改变勾选态"
        );
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Video, 1)),
            "上游 SelectAll 不改 _selectionAnchor"
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 1)),
            "Ctrl+A 不改当前行"
        );
    }

    #[test]
    fn blank_area_click_clears_selection_and_keeps_anchor() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        // 用较短的列表（每行单行文本）保证内容块下方有确定的空白区。
        state.stream_selector.open_with("0", "", "", "");
        state.stream_selector.probe = Some(StreamProbeState::from_ready(data_with(2, 2, 2)));
        run_show(&ctx, &mut state, Vec::new(), 1.0);
        run_show(&ctx, &mut state, Vec::new(), 1.1);
        click_row_text(&ctx, &mut state, "0:a:0", 2.0);
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Audio, 0)])
        );
        // 最后一行文本下方的空白区（内容约 250，视口 378）；多档下移距离兜底取行外空白。
        let mut cleared = false;
        for (step, offset) in [40.0_f32, 50.0, 60.0].into_iter().enumerate() {
            let base = f64::from(step as u32) + 3.0;
            if step > 0 {
                click_row_text(&ctx, &mut state, "0:a:0", base);
            }
            let output = run_show(&ctx, &mut state, Vec::new(), base + 0.2);
            let last_text = text_shapes(&output)
                .iter()
                .filter(|(text, _, _)| text.starts_with("0:"))
                .map(|(_, pos, _)| *pos)
                .max_by(|a, b| a.y.total_cmp(&b.y))
                .expect("应绘制行文本");
            let blank = egui::pos2(last_text.x + 60.0, last_text.y + offset);
            run_show(&ctx, &mut state, click_events(blank), base + 0.6);
            if state.stream_selector.row_selection.rows.is_empty() {
                cleared = true;
                break;
            }
        }
        assert!(
            cleared,
            "空区单击应清空选中（上游 hitRow < 0 语义；已尝试多个下移距离）"
        );
        assert_eq!(state.stream_selector.current_row, None);
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Audio, 0)),
            "空区单击不改 _selectionAnchor"
        );
        assert!(list_has_focus(&ctx), "空区单击后列表保持键盘焦点");
        // 锚点仍是音频 0：↑ 从音频 0 继续并单选视频 1（跨组连续序列）。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::ArrowUp),
            ],
            6.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 1))
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 1)])
        );
    }

    #[test]
    fn mouse_drag_selects_range_and_ctrl_drag_adds() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        let output = run_show(&ctx, &mut state, Vec::new(), 2.0);
        let v0 = row_text_pos(&output, "0:v:0") + egui::vec2(30.0, 6.0);
        let v1 = row_text_pos(&output, "0:v:1") + egui::vec2(30.0, 6.0);
        let a1 = row_text_pos(&output, "0:a:1") + egui::vec2(30.0, 6.0);
        let checks_before = state.stream_selector.checked.clone();
        // 按下视频 0 → 分帧移动到音频 1（越过拖拽阈值）→ 释放。
        run_show(
            &ctx,
            &mut state,
            pointer_press(v0, egui::Modifiers::NONE),
            3.0,
        );
        run_show(
            &ctx,
            &mut state,
            vec![egui::Event::PointerMoved(egui::pos2(
                v0.x,
                (v0.y + a1.y) * 0.5,
            ))],
            3.1,
        );
        run_show(
            &ctx,
            &mut state,
            vec![egui::Event::PointerMoved(egui::pos2(v0.x, a1.y))],
            3.2,
        );
        let dragged: HashSet<StreamRow> = [
            row(StreamKind::Video, 0),
            row(StreamKind::Video, 1),
            row(StreamKind::Video, 2),
            row(StreamKind::Audio, 0),
            row(StreamKind::Audio, 1),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            state.stream_selector.row_selection.rows, dragged,
            "拖选应选中按下行到当前行的区间"
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Audio, 1))
        );
        assert_eq!(
            state.stream_selector.row_selection.anchor, None,
            "拖选不改 _selectionAnchor"
        );
        assert!(list_has_focus(&ctx), "拖选应让列表持有键盘焦点");
        run_show(
            &ctx,
            &mut state,
            pointer_release(a1, egui::Modifiers::NONE),
            3.3,
        );
        assert_eq!(
            state.stream_selector.row_selection.rows, dragged,
            "释放后保持拖选结果（拖选结束不触发单击语义）"
        );
        assert_eq!(
            state.stream_selector.checked, checks_before,
            "拖选不应改变勾选态"
        );
        // Ctrl+拖选字幕 0..1：并入按下前选择。
        let s0 = row_text_pos(&output, "0:s:0") + egui::vec2(30.0, 6.0);
        let s1 = row_text_pos(&output, "0:s:1") + egui::vec2(30.0, 6.0);
        run_show(
            &ctx,
            &mut state,
            pointer_press(s0, egui::Modifiers::CTRL),
            4.0,
        );
        run_show(
            &ctx,
            &mut state,
            vec![egui::Event::PointerMoved(egui::pos2(s0.x, s1.y))],
            4.1,
        );
        run_show(
            &ctx,
            &mut state,
            pointer_release(s1, egui::Modifiers::CTRL),
            4.2,
        );
        let mut expected = dragged;
        expected.insert(row(StreamKind::Subtitle, 0));
        expected.insert(row(StreamKind::Subtitle, 1));
        assert_eq!(
            state.stream_selector.row_selection.rows, expected,
            "Ctrl+拖选应并入按下前的选择"
        );
        assert_eq!(state.stream_selector.row_selection.anchor, None);
        assert_eq!(
            state.stream_selector.checked, checks_before,
            "Ctrl+拖选不应改变勾选态"
        );
        // 向上拖选：从字幕 1 拖回视频 1，选择替换为连续区间。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                egui::Event::PointerMoved(egui::pos2(s1.x, s1.y - 2.0)),
            ],
            5.0,
        );
        run_show(
            &ctx,
            &mut state,
            pointer_press(s1, egui::Modifiers::NONE),
            5.1,
        );
        run_show(
            &ctx,
            &mut state,
            vec![egui::Event::PointerMoved(egui::pos2(s1.x, v1.y))],
            5.2,
        );
        let expected_up: HashSet<StreamRow> = [
            row(StreamKind::Video, 1),
            row(StreamKind::Video, 2),
            row(StreamKind::Audio, 0),
            row(StreamKind::Audio, 1),
            row(StreamKind::Subtitle, 0),
            row(StreamKind::Subtitle, 1),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            state.stream_selector.row_selection.rows, expected_up,
            "向上拖选应选中当前行到按下行的区间"
        );
        run_show(
            &ctx,
            &mut state,
            pointer_release(v0, egui::Modifiers::NONE),
            5.3,
        );
    }

    #[test]
    fn shift_click_keeps_anchor_as_keyboard_navigation_base() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        // Shift+单击音频 0：选择 视频0..音频0，锚点仍是视频 0（上游 `_selectionAnchor` 不动）。
        click_row_text_with(&ctx, &mut state, "0:a:0", egui::Modifiers::SHIFT, 3.0);
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Audio, 0))
        );
        // Shift+↓：基准是锚点（视频 0），目标视频 1，选择收敛为 视频0..视频1。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::SHIFT),
                key_event_with(egui::Key::ArrowDown, egui::Modifiers::SHIFT),
            ],
            4.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 1)),
            "Shift+↓ 应以上游锚点为基准"
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 1)])
        );
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Video, 0))
        );
        // 无修饰 ↑：基准仍是锚点视频 0 → 停在视频 0，选择收敛到视频 0。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::ArrowUp),
            ],
            5.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0)])
        );
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Video, 0))
        );
    }

    #[test]
    fn ctrl_shift_arrows_are_ignored_as_documented() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:1", 2.0);
        let rows_before = state.stream_selector.row_selection.rows.clone();
        let anchor_before = state.stream_selector.row_selection.anchor;
        let current_before = state.stream_selector.current_row;
        let checks_before = state.stream_selector.checked.clone();
        let ctrl_shift = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(ctrl_shift),
                key_event_with(egui::Key::ArrowDown, ctrl_shift),
            ],
            3.0,
        );
        assert_eq!(
            state.stream_selector.row_selection.rows, rows_before,
            "Ctrl+Shift+方向键不处理（模块头登记的差异），选择不变"
        );
        assert_eq!(state.stream_selector.row_selection.anchor, anchor_before);
        assert_eq!(state.stream_selector.current_row, current_before);
        assert_eq!(state.stream_selector.checked, checks_before);
        // 回到无修饰：↓ 仍从锚点视频 1 出发 → 视频 2。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::ArrowDown),
            ],
            4.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 2))
        );
    }

    #[test]
    fn keyboard_keys_apply_to_every_selected_row() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        click_row_text_with(&ctx, &mut state, "0:v:2", egui::Modifiers::CTRL, 3.0);
        // Enter：勾选所有选中行（视频 2 由未勾选变勾选，视频 0 保持勾选）。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Enter),
            ],
            4.0,
        );
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 0));
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 2));
        // Delete：取消所有选中行。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Delete),
            ],
            5.0,
        );
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 0));
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 2));
        assert!(
            state.stream_selector.checked.contains(StreamKind::Video, 1),
            "Delete 不应影响未选中的行"
        );
        // =(Oemplus)勾选；-(OemMinus)取消。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Equals),
            ],
            6.0,
        );
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 2));
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Minus),
            ],
            7.0,
        );
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 2));
        // 数字小键盘 +(Add)勾选；Shift+`=`（多数布局的 `+`）同样可用。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Plus),
            ],
            8.0,
        );
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 2));
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::SHIFT),
                key_event_with(egui::Key::Plus, egui::Modifiers::SHIFT),
            ],
            9.0,
        );
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 2));
        // Shift+Enter 不是勾选快捷键（上游要求无修饰）：先取消再验证不生效。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Delete),
            ],
            10.0,
        );
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::SHIFT),
                key_event_with(egui::Key::Enter, egui::Modifiers::SHIFT),
            ],
            11.0,
        );
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 2));
    }

    #[test]
    fn arrow_navigation_moves_current_row_across_groups() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0))
        );
        for (step, expected) in [
            (0.0, row(StreamKind::Video, 1)),
            (0.1, row(StreamKind::Video, 2)),
            (0.2, row(StreamKind::Audio, 0)), // 跨组：视频末行 → 音频首行
            (0.3, row(StreamKind::Video, 2)), // 跨组反向
        ] {
            let key = if step < 0.25 {
                egui::Key::ArrowDown
            } else {
                egui::Key::ArrowUp
            };
            run_show(
                &ctx,
                &mut state,
                vec![modifiers_event(egui::Modifiers::NONE), key_event(key)],
                3.0 + step,
            );
            assert_eq!(
                state.stream_selector.current_row,
                Some(expected),
                "方向键第 {step} 步"
            );
            // 无修饰导航：选择收敛到当前行。
            assert_eq!(
                state.stream_selector.row_selection.rows,
                HashSet::from([expected]),
                "无修饰导航后选择应只有当前行（第 {step} 步）"
            );
        }
        // Home/End 对应整个列表首尾（ListView 语义），末尾 Down 不环绕。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Home),
            ],
            4.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0))
        );
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::End),
            ],
            4.1,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Subtitle, 1))
        );
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::ArrowDown),
            ],
            4.2,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Subtitle, 1))
        );
        // PageDown/PageUp 移动一屏并回到首行。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Home),
            ],
            5.0,
        );
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::PageDown),
            ],
            5.1,
        );
        assert_ne!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0)),
            "PageDown 应向下移动"
        );
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::PageUp),
            ],
            5.2,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0)),
            "PageUp 应回到列表首行"
        );
    }

    /// Shift+方向键的基准是上游 `_selectionAnchor`：重复 Shift+↓ 不继续扩大区间（上游
    /// `键盘导航` 每次都从锚点算目标行）；Ctrl+↓ 只移动当前行且不动选择/锚点。
    #[test]
    fn shift_and_ctrl_arrows_follow_anchor_basis() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        let shift_down = || {
            vec![
                modifiers_event(egui::Modifiers::SHIFT),
                key_event_with(egui::Key::ArrowDown, egui::Modifiers::SHIFT),
            ]
        };
        // Shift+↓：锚点视频 0 → 目标视频 1，选择 视频0..1。
        run_show(&ctx, &mut state, shift_down(), 3.0);
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 1))
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 1)])
        );
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Video, 0))
        );
        // 再 Shift+↓：上游仍从锚点计算 → 区间保持 视频0..1（不扩大）。
        run_show(&ctx, &mut state, shift_down(), 3.1);
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 1))
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 1)])
        );
        // Ctrl+↓：只移动当前行（焦点），选择与锚点不变。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::CTRL),
                key_event_with(egui::Key::ArrowDown, egui::Modifiers::CTRL),
            ],
            4.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 2))
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 1)])
        );
        assert_eq!(
            state.stream_selector.row_selection.anchor,
            Some(row(StreamKind::Video, 0))
        );
        // 再 Shift+↓：仍以锚点视频 0 为基准 → 目标视频 1（选择不扩大）。
        run_show(&ctx, &mut state, shift_down(), 5.0);
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 1))
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0), row(StreamKind::Video, 1)])
        );
    }

    #[test]
    fn keyboard_navigation_scrolls_current_row_into_view() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        state.stream_selector.open_with("0", "", "", "");
        state.stream_selector.probe = Some(StreamProbeState::from_ready(data_with(30, 0, 0)));
        run_show(&ctx, &mut state, Vec::new(), 1.0);
        run_show(&ctx, &mut state, Vec::new(), 1.1);
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0))
        );
        // End → 第 30 条视频流；滚动动画需要多帧，跑完后末行应位于窗口内。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::End),
            ],
            3.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 29))
        );
        for frame in 1..=20 {
            run_show(&ctx, &mut state, Vec::new(), 3.0 + f64::from(frame) * 0.05);
        }
        let output = run_show(&ctx, &mut state, Vec::new(), 5.0);
        let (_, pos, _) = text_shapes(&output)
            .into_iter()
            .find(|(text, _, _)| text.starts_with("0:v:29"))
            .expect("应绘制第 30 条视频流行");
        assert!(
            pos.y > 0.0 && pos.y < 960.0,
            "键盘移动后当前行应滚入可见区域（y={}）",
            pos.y
        );
    }

    #[test]
    fn tab_enters_list_without_toggling_then_arrows_start_at_first_row() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        let tabs = tab_into_list(&ctx, &mut state, 2.0);
        assert!(tabs > 0, "Tab 应能进入列表");
        assert!(list_has_focus(&ctx));
        // 进入列表本身不改变勾选、也不移动当前行（3FUI：Tab 只在列表内部切勾选）。
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 0));
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 1));
        assert!(state.stream_selector.checked.contains(StreamKind::Audio, 0));
        assert!(
            state
                .stream_selector
                .checked
                .contains(StreamKind::Subtitle, 0)
        );
        assert_eq!(state.stream_selector.current_row, None);
        // 列表获得焦点后第一次 ↓ 落到首行并单选。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::ArrowDown),
            ],
            4.0,
        );
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 0))
        );
        assert_eq!(
            state.stream_selector.row_selection.rows,
            HashSet::from([row(StreamKind::Video, 0)])
        );
    }

    #[test]
    fn tab_toggles_selected_rows_without_moving_focus() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        // 选中视频 0（初始勾选）与视频 2（初始未勾选）。
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        click_row_text_with(&ctx, &mut state, "0:v:2", egui::Modifiers::CTRL, 3.0);
        assert!(list_has_focus(&ctx), "单击行后列表应持有键盘焦点");
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Tab),
            ],
            4.0,
        );
        // Tab：逐行切换所有选中行，焦点不移动。
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 0));
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 2));
        assert!(
            state.stream_selector.checked.contains(StreamKind::Video, 1),
            "未选中的行不应被 Tab 影响"
        );
        assert!(list_has_focus(&ctx), "Tab 不应移动焦点");
        assert_eq!(
            state.stream_selector.current_row,
            Some(row(StreamKind::Video, 2)),
            "Tab 不应改变当前行"
        );
        // 再按一次 Tab：切回原状态。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::NONE),
                key_event(egui::Key::Tab),
            ],
            5.0,
        );
        assert!(state.stream_selector.checked.contains(StreamKind::Video, 0));
        assert!(!state.stream_selector.checked.contains(StreamKind::Video, 2));
        assert!(list_has_focus(&ctx));
    }

    #[test]
    fn shift_tab_leaves_list_and_keeps_checks() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:0", 2.0);
        let checked_before = state.stream_selector.checked.clone();
        assert!(list_has_focus(&ctx));
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::SHIFT),
                key_event_with(egui::Key::Tab, egui::Modifiers::SHIFT),
            ],
            3.0,
        );
        // 焦点移动在下一帧生效；勾选不能被 Shift+Tab 改动。
        run_show(&ctx, &mut state, Vec::new(), 3.1);
        assert!(!list_has_focus(&ctx), "Shift+Tab 应按焦点链离开列表");
        assert_ne!(
            ctx.memory(|memory| memory.focused()),
            None,
            "Shift+Tab 后焦点应落到列表外的控件"
        );
        assert_eq!(
            state.stream_selector.checked, checked_before,
            "Shift+Tab 不应切换勾选"
        );
    }

    #[test]
    fn rows_visually_distinguish_selected_and_current_without_focus_ring() {
        let ctx = egui::Context::default();
        let mut state = test_state();
        open_demo_window(&ctx, &mut state);
        click_row_text(&ctx, &mut state, "0:v:2", 2.0);
        let theme = state.theme;
        // 鼠标点击获得列表焦点：选中行整行填充，当前行只显示弱描边，不出现焦点环。
        let output = run_show(&ctx, &mut state, Vec::new(), 2.5);
        let rects = rect_shapes(&output);
        assert!(
            rects
                .iter()
                .any(|(rect, fill, _)| *fill == theme.selected && rect.width() > 400.0),
            "选中行应有整行填充"
        );
        assert!(
            rects
                .iter()
                .any(|(rect, _, stroke)| stroke.color == theme.text_weak && rect.width() > 400.0),
            "鼠标点击后当前行应只有弱描边"
        );
        assert!(
            !rects.iter().any(|(rect, _, stroke)| rect.width() > 400.0
                && (stroke.color == theme.accent || stroke.width >= 1.5)),
            "鼠标点击不应显示焦点框/焦点环"
        );
        // 键盘导航后当前行仍只显示弱描边，不出现焦点环。
        run_show(
            &ctx,
            &mut state,
            vec![key_event_with(egui::Key::ArrowDown, egui::Modifiers::NONE)],
            2.7,
        );
        let output = run_show(&ctx, &mut state, Vec::new(), 2.8);
        let rects = rect_shapes(&output);
        assert!(
            rects.iter().any(|(rect, _, stroke)| {
                rect.width() > 400.0
                    && stroke.color == theme.text_weak
                    && (stroke.width - 1.0).abs() <= 0.01
            }),
            "键盘导航下当前行仍应以弱描边区分"
        );
        assert!(
            !rects.iter().any(|(rect, _, stroke)| rect.width() > 400.0
                && (stroke.color == theme.accent || stroke.width >= 1.5)),
            "键盘导航不得显示焦点框/焦点环"
        );
        // Shift+Tab 让焦点离开列表：当前行弱描边与选中填充保留，仍无焦点环。
        run_show(
            &ctx,
            &mut state,
            vec![
                modifiers_event(egui::Modifiers::SHIFT),
                key_event_with(egui::Key::Tab, egui::Modifiers::SHIFT),
            ],
            3.0,
        );
        let output = run_show(&ctx, &mut state, Vec::new(), 3.2);
        assert!(!list_has_focus(&ctx));
        let rects = rect_shapes(&output);
        assert!(
            rects
                .iter()
                .any(|(rect, _, stroke)| stroke.color == theme.text_weak && rect.width() > 400.0),
            "列表失焦时当前行应有弱色描边"
        );
        assert!(
            !rects.iter().any(|(rect, _, stroke)| rect.width() > 400.0
                && (stroke.color == theme.accent || stroke.width >= 1.5)),
            "列表失焦后也不应出现焦点框/焦点环"
        );
        assert!(
            rects
                .iter()
                .any(|(rect, fill, _)| *fill == theme.selected && rect.width() > 400.0),
            "选中填充不随焦点变化"
        );
        assert_eq!(
            current_row_stroke(&theme).color,
            theme.text_weak,
            "当前行描边始终用弱色，不随焦点变成焦点环"
        );
    }

    #[test]
    fn probe_unavailable_notice_anchor_is_optional() {
        let anchor = egui::Rect::from_min_size(egui::pos2(7.0, 8.0), egui::vec2(100.0, 30.0));
        match probe_unavailable_command(Some(anchor), "不可用") {
            UiCommand::Notify {
                level,
                text,
                anchor: carried,
            } => {
                assert_eq!(level, crate::events::NotificationLevel::Info);
                assert_eq!(text, "不可用");
                assert_eq!(
                    carried,
                    Some(anchor),
                    "「打开文件」按钮触发时应锚定按钮矩形"
                );
            }
            other => panic!("意外命令：{other:?}"),
        }
        // 拖放/无 UI 触发：保持无锚点（ExFloatingTip 默认位置）。
        match probe_unavailable_command(None, "不可用") {
            UiCommand::Notify { anchor, .. } => assert_eq!(anchor, None),
            other => panic!("意外命令：{other:?}"),
        }
    }

    /// 流选择器顶部/底部按钮：保持 100×30、圆角与键盘锁行为，背景按主题
    /// button_bg/hover/pressed 切换；确认按钮复用同一启用封装。
    #[test]
    fn selector_buttons_have_hover_and_pressed_surface() {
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
        for mut theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let input = |events| egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 400.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input(Vec::new()), |ui| {
                rect = selector_button(ui, "全选视频", 100.0).rect;
            });
            output.textures_delta.clear();
            let has_fill = |output: &egui::FullOutput, fill| {
                rect_shapes(output)
                    .iter()
                    .any(|shape| shape.rect == rect && shape.fill == fill)
            };
            assert!(
                has_fill(&output, theme.button_bg),
                "流选择器按钮常态应为 button_bg"
            );
            let center = rect.center();
            let mut output = ctx.run_ui(input(vec![egui::Event::PointerMoved(center)]), |ui| {
                let _ = selector_button(ui, "全选视频", 100.0);
            });
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_bg_hover),
                "流选择器按钮 hover 应为 button_bg_hover"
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
                    let _ = selector_button(ui, "全选视频", 100.0);
                },
            );
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_bg_pressed),
                "流选择器按钮 pressed 应为 button_bg_pressed"
            );
            // 确认按钮（带启用状态封装）也使用同一套表面状态。
            // 用独立 Context 避免上一帧「全选视频」的按下指针状态落在同位置的确认按钮上。
            let confirm_ctx = egui::Context::default();
            theme.apply(&confirm_ctx, 1.0);
            let mut confirm_rect = egui::Rect::NOTHING;
            let mut output = confirm_ctx.run_ui(input(Vec::new()), |ui| {
                confirm_rect = selector_button_enabled(ui, &theme, "确认选择", 120.0, true).rect;
            });
            output.textures_delta.clear();
            assert!(
                rect_shapes(&output)
                    .iter()
                    .any(|shape| shape.rect == confirm_rect && shape.fill == theme.button_bg),
                "确认选择按钮常态应为 button_bg"
            );
        }
    }
}
