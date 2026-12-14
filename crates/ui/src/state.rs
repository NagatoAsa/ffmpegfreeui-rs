//! 应用全局 UI 状态与页面路由。
//!
//! - [`Page`]：主页面路由（侧栏一级导航）。
//! - [`ParamPage`] / [`SettingsPage`] / [`ToolsPage`]：参数面板、设置、集成工具的二级导航。
//! - [`AppState`]：UI 线程持有的全部可变状态（页面、设置、当前预设、能力探测结果、
//!   性能采样、队列摘要、通知、确认框…）。后续页面任务只读写这个结构，不再自建全局状态。
//! - [`NAV`] 等导航表：分组说明项/分隔线/页面项，与 3FUI 主窗口顺序一致。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::settings::{DataPaths, PathSettings, Settings};
use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths};
use ffmpegfreeui_rs_platform::monitor::{ProcessSnapshot, SystemSample};

use crate::benchmark::BenchmarkState;
use crate::events::{
    ConfirmAction, ConfirmDialog, ErrorDialog, ErrorGuide, MessageDialog, Notification,
    NotificationLevel,
};
use crate::pages::preset_panel::stream_selector::StreamSelectorState;
use crate::pages::queue::{
    QueueLogEntryUi, QueueLogLevel, QueueLogUi, QueuePerformanceUi, QueueTaskState, QueueTaskUi,
};
use crate::pages::queue_log::LogWindowState;
use crate::pages::queue_view_params::ParamsViewState;
use crate::theme::Theme;

/// 可「不再提示」通知的存活时长（比普通 2s 提示更长，给用户点击按钮的时间）。
pub const DISMISSIBLE_NOTICE_TTL: Duration = Duration::from_secs(6);

// ---------------------------------------------------------------------------
// 页面路由
// ---------------------------------------------------------------------------

/// 主页面（侧栏一级导航）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    /// 起始页面。
    Start,
    /// 编码队列。
    Queue,
    /// 准备文件。
    Prepare,
    /// 参数面板（带二级导航）。
    ParameterPanel,
    /// ffprobe 媒体信息。
    Probe,
    /// 调试播放器（内嵌画面 + ffplay 后台音频）。
    Player,
    /// 性能监控。
    Monitor,
    /// 集成工具（带二级导航）。
    Tools,
    /// 软件设置（带二级导航）。
    Settings,
    /// 关于（版本、许可、第三方依赖与快捷键）。
    About,
    /// 控件演示（调试用，不在一级导航显示）。
    WidgetsDemo,
}

impl Page {
    /// 全部可路由主页面（不含调试页）。
    pub const ALL: &'static [Page] = &[
        Page::Start,
        Page::Queue,
        Page::Prepare,
        Page::ParameterPanel,
        Page::Probe,
        Page::Player,
        Page::Monitor,
        Page::Tools,
        Page::Settings,
        Page::About,
    ];

    /// 页面英文 id（`--page` 参数、截图文件名、页面缓存 key）。
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Page::Start => "start",
            Page::Queue => "queue",
            Page::Prepare => "prepare",
            Page::ParameterPanel => "preset-panel",
            Page::Probe => "probe",
            Page::Player => "player",
            Page::Monitor => "monitor",
            Page::Tools => "tools",
            Page::Settings => "settings",
            Page::About => "about",
            Page::WidgetsDemo => "widgets-demo",
        }
    }

    /// 页面中文标题（侧栏项、窗口状态、页面标题）。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Page::Start => "起始页面",
            Page::Queue => "编码队列",
            Page::Prepare => "准备文件",
            Page::ParameterPanel => "参数面板",
            Page::Probe => "ffprobe 媒体信息",
            Page::Player => "调试播放器",
            Page::Monitor => "性能监控",
            Page::Tools => "集成工具",
            Page::Settings => "软件设置",
            Page::About => "关于",
            Page::WidgetsDemo => "控件演示（调试）",
        }
    }

    /// 由 `--page` 参数解析主页面 id（大小写不敏感；未知 id 返回 `None`）。
    #[must_use]
    pub fn from_id(id: &str) -> Option<Page> {
        let id = id.trim().to_ascii_lowercase();
        let id = match id.as_str() {
            "parameter-panel" | "params" | "parameterpanel" => "preset-panel",
            "media-info" | "ffprobe" => "probe",
            other => other,
        };
        match id {
            "start" => Some(Page::Start),
            "queue" => Some(Page::Queue),
            "prepare" => Some(Page::Prepare),
            "preset-panel" => Some(Page::ParameterPanel),
            "probe" => Some(Page::Probe),
            "player" => Some(Page::Player),
            "monitor" => Some(Page::Monitor),
            "tools" => Some(Page::Tools),
            "settings" => Some(Page::Settings),
            "about" => Some(Page::About),
            "widgets-demo" | "widgets" => Some(Page::WidgetsDemo),
            _ => None,
        }
    }
}

/// 侧栏导航项：分组说明 / 分隔线 / 页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavEntry<T> {
    /// 分组说明（始终显示，不响应搜索过滤）。
    Section(&'static str),
    /// 分隔线（始终显示）。
    Separator,
    /// 可点击页面项。
    Page(T),
}

/// 主窗口一级导航顺序。
pub const NAV: &[NavEntry<Page>] = &[
    NavEntry::Page(Page::Start),
    NavEntry::Page(Page::Queue),
    NavEntry::Separator,
    NavEntry::Page(Page::Prepare),
    NavEntry::Page(Page::ParameterPanel),
    NavEntry::Separator,
    NavEntry::Page(Page::Probe),
    NavEntry::Page(Page::Player),
    NavEntry::Page(Page::Monitor),
    NavEntry::Page(Page::Tools),
    NavEntry::Separator,
    NavEntry::Page(Page::Settings),
    NavEntry::Page(Page::About),
    NavEntry::Separator,
];

/// 参数面板子页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParamPage {
    /// 参数总览。
    Overview,
    /// 预设管理。
    Manager,
    /// 输出文件设置。
    Output,
    /// 解码设置。
    Decode,
    /// 视频编码器。
    VideoEncoder,
    /// 画面帧。
    Frame,
    /// 质量。
    Quality,
    /// 色彩管理。
    Color,
    /// 音频参数。
    Audio,
    /// 剪辑区间。
    Clip,
    /// 滤镜排序。
    FilterOrder,
    /// 自定义参数。
    CustomArgs,
    /// 流控制。
    StreamControl,
    /// 附加内容。
    Extras,
    /// 视频帧服务器。
    FrameServer,
}

impl ParamPage {
    /// 页面 id（截图/`--page` 子页路由）。
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            ParamPage::Overview => "overview",
            ParamPage::Manager => "manager",
            ParamPage::Output => "output",
            ParamPage::Decode => "decode",
            ParamPage::VideoEncoder => "video-encoder",
            ParamPage::Frame => "frame",
            ParamPage::Quality => "quality",
            ParamPage::Color => "color",
            ParamPage::Audio => "audio",
            ParamPage::Clip => "clip",
            ParamPage::FilterOrder => "filter-order",
            ParamPage::CustomArgs => "custom-args",
            ParamPage::StreamControl => "stream-control",
            ParamPage::Extras => "extras",
            ParamPage::FrameServer => "frame-server",
        }
    }

    /// 中文标题（`` §3 顺序与措辞）。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            ParamPage::Overview => "参数总览",
            ParamPage::Manager => "预设管理",
            ParamPage::Output => "输出文件设置",
            ParamPage::Decode => "解码设置",
            ParamPage::VideoEncoder => "视频参数 | 编码器",
            ParamPage::Frame => "视频参数 | 画面帧",
            ParamPage::Quality => "视频参数 | 质量",
            ParamPage::Color => "视频参数 | 色彩管理",
            ParamPage::Audio => "音频参数",
            ParamPage::Clip => "剪辑区间",
            ParamPage::FilterOrder => "滤镜排序",
            ParamPage::CustomArgs => "自定义参数",
            ParamPage::StreamControl => "流控制",
            ParamPage::Extras => "附加内容",
            ParamPage::FrameServer => "视频帧服务器",
        }
    }

    /// 由 id 解析子页。
    #[must_use]
    pub fn from_id(id: &str) -> Option<ParamPage> {
        let id = id.trim().to_ascii_lowercase();
        [
            ParamPage::Overview,
            ParamPage::Manager,
            ParamPage::Output,
            ParamPage::Decode,
            ParamPage::VideoEncoder,
            ParamPage::Frame,
            ParamPage::Quality,
            ParamPage::Color,
            ParamPage::Audio,
            ParamPage::Clip,
            ParamPage::FilterOrder,
            ParamPage::CustomArgs,
            ParamPage::StreamControl,
            ParamPage::Extras,
            ParamPage::FrameServer,
        ]
        .into_iter()
        .find(|page| page.id() == id)
    }
}

/// 参数面板二级导航（分组 + 分隔线，与 3FUI 对齐）。
pub const PARAM_NAV: &[NavEntry<ParamPage>] = &[
    NavEntry::Page(ParamPage::Overview),
    NavEntry::Page(ParamPage::Manager),
    NavEntry::Separator,
    NavEntry::Page(ParamPage::Output),
    NavEntry::Page(ParamPage::Decode),
    NavEntry::Separator,
    NavEntry::Page(ParamPage::VideoEncoder),
    NavEntry::Page(ParamPage::Frame),
    NavEntry::Page(ParamPage::Quality),
    NavEntry::Page(ParamPage::Color),
    NavEntry::Separator,
    NavEntry::Page(ParamPage::Audio),
    NavEntry::Separator,
    NavEntry::Page(ParamPage::Clip),
    NavEntry::Page(ParamPage::FilterOrder),
    NavEntry::Page(ParamPage::CustomArgs),
    NavEntry::Page(ParamPage::StreamControl),
    NavEntry::Separator,
    NavEntry::Page(ParamPage::Extras),
    NavEntry::Page(ParamPage::FrameServer),
];

/// 设置子页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsPage {
    /// 界面显示。
    Interface,
    /// 性能调度。
    Schedule,
    /// 功能设定。
    Behavior,
    /// 高级（自定义编码器 / 数据目录 / 缓存）。
    Advanced,
}

impl SettingsPage {
    /// 页面 id。
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            SettingsPage::Interface => "interface",
            SettingsPage::Schedule => "schedule",
            SettingsPage::Behavior => "behavior",
            SettingsPage::Advanced => "advanced",
        }
    }

    /// 中文标题。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            SettingsPage::Interface => "界面显示",
            SettingsPage::Schedule => "性能调度",
            SettingsPage::Behavior => "功能设定",
            SettingsPage::Advanced => "高级",
        }
    }

    /// 由 id 解析子页。
    #[must_use]
    pub fn from_id(id: &str) -> Option<SettingsPage> {
        let id = id.trim().to_ascii_lowercase();
        [
            SettingsPage::Interface,
            SettingsPage::Schedule,
            SettingsPage::Behavior,
            SettingsPage::Advanced,
        ]
        .into_iter()
        .find(|page| page.id() == id)
    }
}

/// 设置二级导航：仅保留本项目的设置页面（顺序沿用既有页面顺序）。
pub const SETTINGS_NAV: &[NavEntry<SettingsPage>] = &[
    NavEntry::Page(SettingsPage::Interface),
    NavEntry::Page(SettingsPage::Schedule),
    NavEntry::Page(SettingsPage::Behavior),
    NavEntry::Separator,
    NavEntry::Page(SettingsPage::Advanced),
];

/// 集成工具子页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolsPage {
    /// 合并（头尾相接）。
    Concat,
    /// 混流（布置轨道）。
    Mux,
    /// 抽流。
    Extract,
    /// 质量评测。
    Quality,
    /// 比特率可视化。
    Bitrate,
    /// Whisper 字幕生成。
    Whisper,
}

impl ToolsPage {
    /// 页面 id。
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            ToolsPage::Concat => "concat",
            ToolsPage::Mux => "mux",
            ToolsPage::Extract => "extract",
            ToolsPage::Quality => "quality",
            ToolsPage::Bitrate => "bitrate",
            ToolsPage::Whisper => "whisper",
        }
    }

    /// 中文标题。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            ToolsPage::Concat => "合并（头尾相接）",
            ToolsPage::Mux => "混流（布置轨道）",
            ToolsPage::Extract => "抽流（取出纯流）",
            ToolsPage::Quality => "质量评测",
            ToolsPage::Bitrate => "比特率可视化",
            ToolsPage::Whisper => "Whisper 字幕生成",
        }
    }

    /// 由 id 解析子页。
    #[must_use]
    pub fn from_id(id: &str) -> Option<ToolsPage> {
        let id = id.trim().to_ascii_lowercase();
        [
            ToolsPage::Concat,
            ToolsPage::Mux,
            ToolsPage::Extract,
            ToolsPage::Quality,
            ToolsPage::Bitrate,
            ToolsPage::Whisper,
        ]
        .into_iter()
        .find(|page| page.id() == id)
    }
}

/// 集成工具二级导航。
pub const TOOLS_NAV: &[NavEntry<ToolsPage>] = &[
    NavEntry::Page(ToolsPage::Concat),
    NavEntry::Page(ToolsPage::Mux),
    NavEntry::Page(ToolsPage::Extract),
    NavEntry::Separator,
    NavEntry::Page(ToolsPage::Quality),
    NavEntry::Page(ToolsPage::Bitrate),
    NavEntry::Separator,
    NavEntry::Page(ToolsPage::Whisper),
];

// ---------------------------------------------------------------------------
// 队列 / 准备文件（UI 侧展示类型）
// ---------------------------------------------------------------------------

/// 队列任务状态（UI 侧简化状态；队列页据此映射为界面展示状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSummaryState {
    /// 未处理。
    Pending,
    /// 正在处理。
    Running,
    /// 已暂停。
    Paused,
    /// 已完成。
    Completed,
    /// 已停止。
    Stopped,
    /// 错误。
    Error,
}

impl TaskSummaryState {
    /// 中文状态名。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            TaskSummaryState::Pending => "未处理",
            TaskSummaryState::Running => "处理中",
            TaskSummaryState::Paused => "已暂停",
            TaskSummaryState::Completed => "已完成",
            TaskSummaryState::Stopped => "已停止",
            TaskSummaryState::Error => "错误",
        }
    }
}

/// 队列任务摘要（UI 侧简化视图；队列桥未接入时用作演示/回退数据）。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSummary {
    /// 任务名称。
    pub name: String,
    /// 状态。
    pub state: TaskSummaryState,
    /// 进度 0..=1。
    pub progress: f32,
    /// 速度（如 `1.25x`）。
    pub speed: String,
    /// 已输出大小。
    pub output_size: String,
    /// 预估输出大小。
    pub estimated_size: String,
    /// 质量（CRF 等）。
    pub quality: String,
    /// 比特率。
    pub bitrate: String,
    /// 预计剩余时间 / 已用时间。
    pub remaining: String,
    /// 最新一行日志。
    pub latest_log: Option<String>,
}

/// 预设来源（预设管理页顶部下拉）。
///
/// 默认“用户自定义”（3FUI 6.6.8 预设管理页 Designer 默认项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresetSource {
    /// 开发者内置预设（只读）。
    Builtin,
    /// 用户预设(`Preset_v6/User/*.json`)。
    #[default]
    User,
    /// 社区预设(`Preset_v6/Community/*.json`)。
    Community,
}

impl PresetSource {
    /// 中文标题。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            PresetSource::Builtin => "内置",
            PresetSource::User => "用户",
            PresetSource::Community => "社区",
        }
    }

    /// 下拉候选（顺序与 3FUI 一致）。
    pub const ALL: &'static [PresetSource] = &[
        PresetSource::Builtin,
        PresetSource::User,
        PresetSource::Community,
    ];
}

/// 预设列表项（预设管理页）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetListEntry {
    /// 预设名称（文件显示名）。
    pub name: String,
    /// 备注。
    pub note: String,
    /// 来源。
    pub source: PresetSource,
}

/// 准备文件页排序方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrepareSort {
    /// 列表升序（添加顺序）。
    #[default]
    ListAsc,
    /// 列表降序。
    ListDesc,
    /// 大小升序。
    SizeAsc,
    /// 大小降序。
    SizeDesc,
    /// 后缀名升序（大小写不敏感，同后缀保持添加顺序）。
    ExtAsc,
    /// 后缀名降序（大小写不敏感，同后缀保持添加顺序）。
    ExtDesc,
}

impl PrepareSort {
    /// 中文标题。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            PrepareSort::ListAsc => "列表升序",
            PrepareSort::ListDesc => "列表降序",
            PrepareSort::SizeAsc => "大小升序",
            PrepareSort::SizeDesc => "大小降序",
            PrepareSort::ExtAsc => "后缀名升序",
            PrepareSort::ExtDesc => "后缀名降序",
        }
    }

    /// 全部排序方式（顺序即下拉顺序；新选项追加在末尾，旧选项位置不变）。
    pub const ALL: &'static [PrepareSort] = &[
        PrepareSort::ListAsc,
        PrepareSort::ListDesc,
        PrepareSort::SizeAsc,
        PrepareSort::SizeDesc,
        PrepareSort::ExtAsc,
        PrepareSort::ExtDesc,
    ];
}

/// 准备文件页的条目（使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedFile {
    /// 绝对路径。
    pub path: PathBuf,
    /// 文件名（含后缀）。
    pub name: String,
    /// 大写后缀（不含点）。
    pub ext_upper: String,
    /// 文件大小（字节）。
    pub size_bytes: u64,
}

impl PreparedFile {
    /// 从路径构造（读取文件名/后缀/大小；读取失败时大小为 0）。
    #[must_use]
    pub fn from_path(path: PathBuf) -> Self {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let ext_upper = path
            .extension()
            .map(|ext| ext.to_string_lossy().to_ascii_uppercase())
            .unwrap_or_default();
        let size_bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        Self {
            path,
            name,
            ext_upper,
            size_bytes,
        }
    }

    /// 路径文本（显示用）。
    #[must_use]
    pub fn path_display(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// 文件大小的人类可读文本。
    #[must_use]
    pub fn size_text(&self) -> String {
        human_bytes(self.size_bytes)
    }
}

// ---------------------------------------------------------------------------
// 控件演示页状态（调试页）
// ---------------------------------------------------------------------------

/// 控件演示页的状态（演示控件持久化用）。
#[derive(Debug, Clone, PartialEq)]
pub struct WidgetsDemoState {
    /// 文本输入。
    pub text: String,
    /// 下拉选择。
    pub combo: String,
    /// 复选框。
    pub checkbox: bool,
    /// 开关。
    pub switch: bool,
    /// 滑块。
    pub slider: f64,
    /// 多行文本。
    pub multiline: String,
    /// 表格选中行。
    pub table_selected: Option<usize>,
    /// 可编辑列表。
    pub list: Vec<String>,
    /// 列表选中行。
    pub list_selected: Option<usize>,
    /// 对话模态演示是否显示。
    pub modal_demo: bool,
    /// 调试浮层通知是否已注入（避免截图/重复导航时堆叠重复通知）。
    pub overlay_notified: bool,
}

impl Default for WidgetsDemoState {
    fn default() -> Self {
        Self {
            text: "视频编码参数".to_owned(),
            combo: "libsvtav1".to_owned(),
            checkbox: true,
            switch: true,
            slider: 23.0,
            multiline: "这里是多行文本示例：\n支持中文换行与 CJK 断行，长文本会自动折行显示，\
不应当出现溢出或方块。\n"
                .to_owned(),
            table_selected: Some(1),
            list: vec![
                "scale=1920:1080".to_owned(),
                "crop=1280:720:320:180".to_owned(),
                "fps=60".to_owned(),
            ],
            list_selected: Some(0),
            modal_demo: false,
            overlay_notified: false,
        }
    }
}

// ---------------------------------------------------------------------------
// AppState
// ---------------------------------------------------------------------------

/// 当前 Linux 图形后端（启动时解析，用于界面提示与降级说明）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlatformBackend {
    /// X11 / XWayland：支持从文件管理器拖拽文件到窗口。
    #[default]
    X11,
    /// Wayland 原生：winit 0.30 不支持拖放文件，需用浏览选择器或切换 X11 后端。
    Wayland,
}

/// 会话级 ffmpeg 路径覆盖(CLI `--ffmpeg` / `--ffprobe` / `--ffplay`)。
///
/// 覆盖只在**本次运行**生效：不写入 `Settings.json`，未覆盖项保持设置原值。
/// 队列引擎、工具宿主与 UI 能力探测/播放器都应使用 [`AppState::session_paths`]
/// 或 `main` 侧合并后的会话设置，而不是直接读设置文件里的路径。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FfmpegPathOverrides {
    /// `--ffmpeg` 覆盖（`None` = 保持设置值）。
    pub ffmpeg: Option<PathBuf>,
    /// `--ffprobe` 覆盖（`None` = 保持设置值）。
    pub ffprobe: Option<PathBuf>,
    /// `--ffplay` 覆盖（`None` = 保持设置值）。
    pub ffplay: Option<PathBuf>,
}

impl FfmpegPathOverrides {
    /// 由三路可选路径构造（通常来自 CLI 解析）。
    pub fn new(ffmpeg: Option<PathBuf>, ffprobe: Option<PathBuf>, ffplay: Option<PathBuf>) -> Self {
        Self {
            ffmpeg,
            ffprobe,
            ffplay,
        }
    }

    /// 是否没有任何覆盖。
    pub fn is_empty(&self) -> bool {
        self.ffmpeg.is_none() && self.ffprobe.is_none() && self.ffplay.is_none()
    }

    /// 覆盖优先合并到路径设置：未覆盖字段保持原值，工作目录不变。
    ///
    /// **只修改传入副本**；[`AppState::settings`] 保持原值，因此保存设置不会持久化覆盖。
    pub fn apply_to(&self, paths: &mut PathSettings) {
        if let Some(path) = &self.ffmpeg {
            paths.ffmpeg = path.to_string_lossy().into_owned();
        }
        if let Some(path) = &self.ffprobe {
            paths.ffprobe = path.to_string_lossy().into_owned();
        }
        if let Some(path) = &self.ffplay {
            paths.ffplay = path.to_string_lossy().into_owned();
        }
    }

    /// 返回应用覆盖后的路径设置副本（不修改设置本体）。
    pub fn merged(&self, paths: &PathSettings) -> PathSettings {
        let mut merged = paths.clone();
        self.apply_to(&mut merged);
        merged
    }

    /// 日志/诊断用摘要（只列覆盖项）。
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(path) = &self.ffmpeg {
            parts.push(format!("ffmpeg={}", path.display()));
        }
        if let Some(path) = &self.ffprobe {
            parts.push(format!("ffprobe={}", path.display()));
        }
        if let Some(path) = &self.ffplay {
            parts.push(format!("ffplay={}", path.display()));
        }
        parts.join(" ")
    }
}

/// 本次运行解析出的 ffmpeg/ffprobe/ffplay 路径（进程级只读快照）。
///
/// 背景：`AppState` 只在 UI 主循环可达；部分页面/弹窗在启动早期或后台线程里**独立**
/// 解析 ffmpeg（例如画面区域预览），既读不到 `--data-dir` 加载的设置，也拿不到
/// CLI `--ffmpeg/--ffprobe/--ffplay` 的会话级覆盖。UI 启动时（及每次能力探测成功/失败）
/// 把“本次运行的真实解析结果”发布到这里；这类调用方应优先使用
/// [`runtime_ffmpeg_executable`]，而不是再用 `DataPaths::resolve(None)` 猜默认目录。
///
/// 典型调用方：`pages::preset_panel::filters_dialogs::crop` 的画面区域预览
/// （`resolve_ffmpeg_executable` 应先读本模块的运行时路径，再回退环境变量/设置探测）。
static RUNTIME_FFMPEG_PATHS: OnceLock<Mutex<Option<FfmpegPaths>>> = OnceLock::new();

fn runtime_ffmpeg_slot() -> &'static Mutex<Option<FfmpegPaths>> {
    RUNTIME_FFMPEG_PATHS.get_or_init(|| Mutex::new(None))
}

/// 发布本次运行的 ffmpeg 解析结果（UI 启动与能力探测成功时调用；含 CLI 会话覆盖）。
pub fn install_runtime_ffmpeg_paths(paths: FfmpegPaths) {
    if let Ok(mut slot) = runtime_ffmpeg_slot().lock() {
        *slot = Some(paths);
    }
}

/// 清除本次运行的解析结果（能力探测失败/路径失效时，避免调用方继续用过期路径）。
pub fn clear_runtime_ffmpeg_paths() {
    if let Ok(mut slot) = runtime_ffmpeg_slot().lock() {
        *slot = None;
    }
}

/// 读取本次运行的 ffmpeg/ffprobe/ffplay 解析结果（`None` = 尚未解析成功）。
#[must_use]
pub fn runtime_ffmpeg_paths() -> Option<FfmpegPaths> {
    runtime_ffmpeg_slot()
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
}

/// 本次运行应使用的 ffmpeg 可执行文件（供拿不到 [`AppState`] 的弹窗/后台线程使用）。
///
/// 调用方应优先使用本函数；返回 `None` 时再自行回退到 `FFMPEGFREEUI_RS_FFMPEG`/
/// 设置/PATH 探测。
#[must_use]
pub fn runtime_ffmpeg_executable() -> Option<PathBuf> {
    runtime_ffmpeg_paths().map(|paths| paths.ffmpeg)
}

/// 测试用串行锁：运行时路径是进程级全局状态，相关测试必须串行，避免并行测试互相覆盖。
#[cfg(test)]
pub(crate) fn runtime_ffmpeg_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// UI 线程持有的全部可变状态。
#[derive(Debug)]
pub struct AppState {
    /// 数据目录（设置/预设/缓存/日志）。
    pub data: DataPaths,
    /// 当前主题 token。
    pub theme: Theme,
    /// 当前 UI 缩放（来自设置）。
    pub scale: f32,

    // ---- 路由 ----
    /// 当前主页面。
    pub page: Page,
    /// 上一个主页面（用于返回）。
    pub previous_page: Page,
    /// 参数面板子页。
    pub param_page: ParamPage,
    /// 设置子页。
    pub settings_page: SettingsPage,
    /// 集成工具子页。
    pub tools_page: ToolsPage,
    /// 侧栏搜索过滤文本。
    pub nav_filter: String,

    // ---- 数据 ----
    /// 设置（内存中的当前值； 接线持久化）。
    pub settings: Settings,
    /// 当前 Linux 图形后端（由 `run_app` 启动时写入）。
    pub platform_backend: PlatformBackend,
    /// 当前预设（的 `PresetV6`，实时编辑）。
    pub preset: PresetV6,
    /// 当前预设名称（`None` = 未命名/未保存）。
    pub selected_preset_name: Option<String>,
    /// 当前预设是否有未保存修改。
    pub preset_modified: bool,
    /// 预设管理页来源（默认用户自定义，对齐 3FUI 6.6.8 预设管理页）。
    pub preset_source: PresetSource,
    /// 预设管理页列表缓存（仅列表变化时刷新）。
    pub preset_list: Vec<PresetListEntry>,
    /// 预设列表是否需要重新扫描磁盘。
    pub preset_list_dirty: bool,
    /// 预设保存名称输入。
    pub preset_name_input: String,
    /// 预设导入/导出路径输入（v1 用文本输入替代文件对话框）。
    pub preset_import_path: String,
    /// 预设导出路径输入。
    pub preset_export_path: String,

    // ---- 探测 / 监控 ----
    /// ffmpeg 能力探测结果（未完成/失败时为 `None`）。
    pub capabilities: Option<FfmpegCapabilities>,
    /// 探测到的 ffmpeg/ffprobe/ffplay 路径。
    pub ffmpeg_paths: Option<FfmpegPaths>,
    /// 会话级 CLI 路径覆盖（不写回设置；见 [`FfmpegPathOverrides`]）。
    pub ffmpeg_path_overrides: FfmpegPathOverrides,
    /// 能力探测失败原因（UI 展示）。
    pub capabilities_error: Option<String>,
    /// 是否正在后台探测。
    pub capabilities_probing: bool,
    /// 最近一次系统采样（标题栏 / 性能监控页）。
    pub sample: Option<SystemSample>,
    /// 本进程性能快照（标题栏 CPU/RAM 用；3FUI MainAppUsageCounter 口径）。
    pub process_sample: Option<ProcessSnapshot>,
    /// 视频编码器基准测试状态（只操作克隆预设，不改用户当前数据）。
    pub benchmark: BenchmarkState,

    // ---- 队列 / 文件 ----
    /// 队列任务摘要（UI 侧简化视图；队列桥未接入时的演示/回退数据）。
    pub queue: Vec<TaskSummary>,
    /// 队列当前选中行。
    pub queue_selected: Option<usize>,
    /// 准备文件页列表（使用）。
    pub prepared_files: Vec<PreparedFile>,
    /// 准备文件页当前选中行。
    pub prepared_selected: Option<usize>,
    /// 准备文件页排序方式。
    pub prepare_sort: PrepareSort,
    /// 准备文件页的内置文件/文件夹选择器。
    pub file_picker: Option<crate::file_picker::FilePicker>,
    /// 系统原生文件选择器（rfd → XDG Portal / Windows / macOS；非阻塞轮询结果）。
    pub native_picker: Option<crate::native_picker::NativePicker>,
    /// 拖入窗口的路径（由页面消费，例如准备文件页追加）。
    pub dropped_paths: Vec<PathBuf>,

    // ---- 浮层 ----
    /// 通知（右上/右下浮动提示）。
    pub notifications: VecDeque<Notification>,
    /// 确认对话框。
    pub confirm: Option<ConfirmDialog>,
    /// Critical 错误模态（阻塞式，单「确定」；空 = 不显示）。
    pub error_dialog: Option<ErrorDialog>,
    /// 信息模态（阻塞式，单「确定」；`-test` 的「哔哔」；空 = 不显示）。
    pub message_dialog: Option<MessageDialog>,
    /// 报错新手引导模态（单条；3 个免打扰档 + 关闭；空 = 不显示）。
    ///
    /// 同类提示去重：已有引导未关闭时不再压入新的（并发任务失败不刷屏）。
    pub notice_guide: Option<ErrorGuide>,
    /// 「设置已保存」通知的锚点控件矩形（设置页立即保存/自动保存时记录，app 保存成功后使用）。
    pub settings_save_anchor: Option<egui::Rect>,
    /// 控件演示页状态（调试页）。
    pub demo: WidgetsDemoState,
    /// 可视化媒体流选择器窗口状态（app 每帧渲染）。
    pub stream_selector: StreamSelectorState,

    // ---- 启动参数 ----
    /// 启动时指定的页面（`--page` 已解析）。
    pub startup_page: Option<Page>,
    /// 截图输出路径（仅截图模式）。
    pub screenshot: Option<PathBuf>,

    // ---- 截图/演示钩子（不可路由窗口；正常运行时为 None，不影响行为）----
    /// 演示：任务日志窗口状态（`--page queue-log` 时由 app 每帧渲染）。
    pub demo_queue_log_window: Option<LogWindowState>,
    /// 演示：任务日志窗口数据。
    pub demo_queue_log_data: Option<QueueLogUi>,
    /// 演示：查看参数窗口状态(`--page queue-view-params`)。
    pub demo_queue_params_window: Option<ParamsViewState>,
    /// 演示：查看参数窗口任务数据。
    pub demo_queue_params_task: Option<QueueTaskUi>,
}

impl AppState {
    /// 新建应用状态：读取数据目录中的设置、初始化默认预设。
    #[must_use]
    pub fn new(data: DataPaths, settings: Settings) -> Self {
        // 无 egui Context 时 System 先按回退深色；app 启动/设置变化会用 for_mode_ctx 重新解析。
        let mut theme = Theme::for_mode(settings.ui.theme);
        theme.animations = settings.ui.animations;
        let scale = crate::theme::sanitize_scale(settings.ui.scale);
        Self {
            data,
            theme,
            scale,
            page: Page::Start,
            previous_page: Page::Start,
            param_page: ParamPage::Overview,
            settings_page: SettingsPage::Interface,
            tools_page: ToolsPage::Concat,
            nav_filter: String::new(),
            settings,
            platform_backend: PlatformBackend::X11,
            preset: PresetV6::default(),
            selected_preset_name: None,
            preset_modified: false,
            preset_source: PresetSource::default(),
            preset_list: Vec::new(),
            preset_list_dirty: true,
            preset_name_input: String::new(),
            preset_import_path: String::new(),
            preset_export_path: String::new(),
            capabilities: None,
            ffmpeg_paths: None,
            ffmpeg_path_overrides: FfmpegPathOverrides::default(),
            capabilities_error: None,
            capabilities_probing: false,
            sample: None,
            process_sample: None,
            benchmark: BenchmarkState::new(),
            queue: Vec::new(),
            queue_selected: None,
            prepared_files: Vec::new(),
            prepared_selected: None,
            prepare_sort: PrepareSort::ListAsc,
            file_picker: None,
            native_picker: None,
            dropped_paths: Vec::new(),
            notifications: VecDeque::new(),
            confirm: None,
            error_dialog: None,
            message_dialog: None,
            notice_guide: None,
            settings_save_anchor: None,
            demo: WidgetsDemoState::default(),
            stream_selector: StreamSelectorState::default(),
            startup_page: None,
            screenshot: None,
            demo_queue_log_window: None,
            demo_queue_log_data: None,
            demo_queue_params_window: None,
            demo_queue_params_task: None,
        }
    }

    /// 设置会话级 CLI 路径覆盖（启动时由 `main` 传入；不写回设置）。
    pub fn with_ffmpeg_path_overrides(mut self, overrides: FfmpegPathOverrides) -> Self {
        self.ffmpeg_path_overrides = overrides;
        self
    }

    /// 合并会话覆盖后的路径设置（设置本体保持不变 → 保存设置不会持久化覆盖）。
    pub fn session_paths(&self) -> PathSettings {
        self.ffmpeg_path_overrides.merged(&self.settings.paths)
    }

    /// 合并会话覆盖后的完整设置副本（队列运行期热重载等使用；不写回磁盘）。
    pub fn session_settings(&self) -> Settings {
        let mut settings = self.settings.clone();
        settings.paths = self.session_paths();
        settings
    }

    /// 切换主页面（记录上一个页面）。
    pub fn navigate(&mut self, page: Page) {
        if self.page != page {
            self.previous_page = self.page;
            self.page = page;
        }
    }

    /// 返回上一个页面。
    pub fn go_back(&mut self) {
        std::mem::swap(&mut self.previous_page, &mut self.page);
    }

    /// 按 `--page` 参数 id 切换页面；支持二级子页：
    /// - `preset-panel` / `preset-panel/<subpage>`；
    /// - `settings` / `settings/<subpage>`；
    /// - `tools` / `tools/<subpage>`。
    ///
    /// 返回是否解析成功。
    pub fn apply_page_id(&mut self, id: &str) -> bool {
        let id = id.trim();
        if id.is_empty() {
            return false;
        }
        // 截图钩子：可视化媒体流选择器窗口（不可路由窗口，注入多轨演示数据）。
        if id.eq_ignore_ascii_case("preset-panel/stream-selector") {
            self.navigate(Page::ParameterPanel);
            self.param_page = ParamPage::StreamControl;
            self.stream_selector.open_demo();
            return true;
        }
        // 截图钩子：任务日志窗口（不可路由窗口，通过演示数据在截图帧打开）。
        if id.eq_ignore_ascii_case("queue-log")
            || id.eq_ignore_ascii_case("queue-log-demo")
            || id.eq_ignore_ascii_case("queue-log-window")
        {
            self.navigate(Page::Queue);
            self.demo_queue_log_data = Some(demo_queue_log_data());
            let mut window = LogWindowState::default();
            // 演示态也走多 Tab 窗口（单 Tab 也渲染 Tab 栏）。
            window.open_task_with_title("demo-task-1", "样例任务 01 —— 动画电影片段.mkv");
            self.demo_queue_log_window = Some(window);
            return true;
        }
        // 截图钩子：查看参数窗口。
        if id.eq_ignore_ascii_case("queue-view-params")
            || id.eq_ignore_ascii_case("queue-params")
            || id.eq_ignore_ascii_case("queue-view-params-demo")
        {
            self.navigate(Page::Queue);
            self.demo_queue_params_task = Some(demo_queue_params_task());
            let mut window = ParamsViewState::default();
            window.open_task("demo-task-1");
            self.demo_queue_params_window = Some(window);
            return true;
        }
        // 调试用：滤镜排序页注入演示滤镜（截图验收表格/编辑能力）。
        if id.eq_ignore_ascii_case("filter-order-demo") {
            self.navigate(Page::ParameterPanel);
            self.param_page = ParamPage::FilterOrder;
            if self.preset.filter_order.is_empty() {
                self.preset.filter_order = vec![
                    ffmpegfreeui_rs_core::preset::FilterOrderItem {
                        instance_id: ffmpegfreeui_rs_core::preset::new_instance_id(),
                        display_name: "自定义视频滤镜 1".to_owned(),
                        is_custom: true,
                        allow_edit: true,
                        filter_identifier: ffmpegfreeui_rs_core::preset::FilterIdentifier::Unset,
                        target_stream_type: ffmpegfreeui_rs_core::preset::FilterStreamType::Video,
                        custom_filter_content: "scale=1920:-2".to_owned(),
                    },
                    ffmpegfreeui_rs_core::preset::FilterOrderItem {
                        instance_id: ffmpegfreeui_rs_core::preset::new_instance_id(),
                        display_name: "自定义音频滤镜 1".to_owned(),
                        is_custom: true,
                        allow_edit: true,
                        filter_identifier: ffmpegfreeui_rs_core::preset::FilterIdentifier::Unset,
                        target_stream_type: ffmpegfreeui_rs_core::preset::FilterStreamType::Audio,
                        custom_filter_content: "loudnorm=I=-16:LRA=11:TP=-1.5".to_owned(),
                    },
                ];
            }
            return true;
        }
        // 调试用：准备文件页注入演示文件（截图验收列表/表格外观）。
        if id.eq_ignore_ascii_case("prepare-demo") {
            self.navigate(Page::Prepare);
            if self.prepared_files.is_empty() {
                for (name, size) in [
                    ("样例 A —— 动画电影片段.mkv", 734_003_200u64),
                    ("样例 B —— 纪录片素材.mkv", 1_204_015_104),
                    (
                        "示例 C —— 家庭录像 带很长的中文文件名用于截断演示.mp4",
                        88_080_384,
                    ),
                ] {
                    self.prepared_files.push(PreparedFile {
                        path: std::path::PathBuf::from("/media/samples").join(name),
                        name: name.to_owned(),
                        ext_upper: name
                            .rsplit_once('.')
                            .map(|(_, ext)| ext.to_ascii_uppercase())
                            .unwrap_or_default(),
                        size_bytes: size,
                    });
                }
            }
            return true;
        }
        // 调试用：控件演示页 + 预置通知/确认模态（截图验收浮层外观）。
        if id.eq_ignore_ascii_case("widgets-demo-overlay") {
            self.navigate(Page::WidgetsDemo);
            // 调试：只看通知、不看确认模态（截图排查通知布局用）。
            self.demo.modal_demo = !std::env::var("FFMPEGFREEUI_RS_OVERLAY_ONLY_NOTIFICATIONS")
                .is_ok_and(|value| value.trim() == "1");
            if !self.demo.overlay_notified {
                self.demo.overlay_notified = true;
                self.notify(
                    NotificationLevel::Success,
                    "任务已完成：输出文件已写入目标目录。",
                );
                self.notify(
                    NotificationLevel::Info,
                    "这是一条浮动通知：右上角标题栏下方叠放显示，2 秒后自动淡出，点击可立即关闭。",
                );
                // 调试页可选注入一条长通知，用于验收长文本换行/限行。
                if std::env::var("FFMPEGFREEUI_RS_OVERLAY_LONG_NOTIFICATION")
                    .is_ok_and(|value| value.trim() == "1")
                {
                    self.notify(
                        NotificationLevel::Warning,
                        "长通知布局验收：这是一段很长的通知文本，用于检查右对齐、自动换行与最多四行省略处理。它不应该把通知区撑宽，也不应该把其他短通知挤出屏幕左边界。路径示例：/srv/output/very-long-directory-name/another-directory/file.mkv",
                    );
                }
                // 截图/调试时延长通知寿命，避免自动化截图时通知已淡出。
                for notification in self.notifications.iter_mut().rev().take(3) {
                    notification.ttl = std::time::Duration::from_secs(60);
                    notification.fade = std::time::Duration::from_millis(400);
                }
            }
            return true;
        }
        let Some((main, sub)) = id.split_once('/') else {
            let Some(page) = Page::from_id(id) else {
                return false;
            };
            self.navigate(page);
            return true;
        };
        let Some(page) = Page::from_id(main) else {
            return false;
        };
        match page {
            Page::ParameterPanel => match ParamPage::from_id(sub) {
                Some(param_page) => {
                    self.param_page = param_page;
                    self.navigate(page);
                    true
                }
                None => false,
            },
            Page::Settings => match SettingsPage::from_id(sub) {
                Some(settings_page) => {
                    self.settings_page = settings_page;
                    self.navigate(page);
                    true
                }
                None => false,
            },
            Page::Tools => match ToolsPage::from_id(sub) {
                Some(tools_page) => {
                    self.tools_page = tools_page;
                    self.navigate(page);
                    true
                }
                None => false,
            },
            _ => false,
        }
    }

    /// 推入一条通知（浮动提示，默认 4 秒后消失）。
    pub fn notify(&mut self, level: NotificationLevel, text: impl Into<String>) {
        self.notifications
            .push_back(Notification::new(level, text.into()));
        while self.notifications.len() > 8 {
            self.notifications.pop_front();
        }
    }

    /// 推入一条普通信息通知。
    pub fn info(&mut self, text: impl Into<String>) {
        self.notify(NotificationLevel::Info, text);
    }

    /// 推入一条锚定到触发控件的通知(ExFloatingTip)。
    pub fn notify_at(
        &mut self,
        level: NotificationLevel,
        anchor: egui::Rect,
        text: impl Into<String>,
    ) {
        self.notifications
            .push_back(Notification::new(level, text.into()).with_anchor(anchor));
        while self.notifications.len() > 8 {
            self.notifications.pop_front();
        }
    }

    /// 锚定到触发控件的普通信息通知。
    pub fn info_at(&mut self, anchor: egui::Rect, text: impl Into<String>) {
        self.notify_at(NotificationLevel::Info, anchor, text);
    }

    /// 推入带「不再提示」key 的通知。
    ///
    /// key 已在设置中被用户抑制时**不入队**并返回 `false`；否则入队并返回 `true`。
    /// 存活时长比普通提示更长([`DISMISSIBLE_NOTICE_TTL`])，以便点击「不再提示」按钮。
    pub fn notify_dismissible(
        &mut self,
        key: impl Into<String>,
        level: NotificationLevel,
        text: impl Into<String>,
    ) -> bool {
        let key = key.into();
        let key = key.trim();
        if key.is_empty() || self.settings.is_notice_silenced(key) {
            return false;
        }
        self.notifications.push_back(
            Notification::new(level, text.into())
                .with_suppress_key(key.to_owned())
                .with_ttl(DISMISSIBLE_NOTICE_TTL),
        );
        while self.notifications.len() > 8 {
            self.notifications.pop_front();
        }
        true
    }

    /// 推入一条错误通知。
    pub fn error(&mut self, text: impl Into<String>) {
        self.notify(NotificationLevel::Error, text);
    }

    /// 弹出确认对话框。
    pub fn confirm(&mut self, dialog: ConfirmDialog) {
        self.confirm = Some(dialog);
    }

    /// 展示 Critical 错误模态（标题/正文由调用方逐字传入，按钮固定「确定」）。
    pub fn show_error_dialog(&mut self, title: impl Into<String>, message: impl Into<String>) {
        self.error_dialog = Some(ErrorDialog::new(title, message));
    }

    /// 关闭错误模态（点击「确定」/Esc/点击遮罩后调用）。
    pub fn dismiss_error_dialog(&mut self) {
        self.error_dialog = None;
    }

    /// 展示阻塞式信息模态（`-test` 的「哔哔」；标题/正文由调用方逐字传入）。
    pub fn show_message_dialog(&mut self, title: impl Into<String>, message: impl Into<String>) {
        self.message_dialog = Some(MessageDialog::new(title, message));
    }

    /// 关闭信息模态。
    pub fn dismiss_message_dialog(&mut self) {
        self.message_dialog = None;
    }

    /// 展示报错新手引导（已永久/定时免打扰，或已有一条引导未关闭时忽略）；返回是否展示。
    pub fn show_error_guide(&mut self, guide: ErrorGuide) -> bool {
        let key = guide.key.trim();
        if key.is_empty() || self.settings.is_notice_silenced(key) {
            return false;
        }
        if self.notice_guide.is_some() {
            // 同类提示去重：并发任务同时失败/探测再次失败不叠加弹窗。
            return false;
        }
        self.notice_guide = Some(guide);
        true
    }

    /// 关闭报错新手引导（不改变免打扰设置）。
    pub fn dismiss_error_guide(&mut self) {
        self.notice_guide = None;
    }

    /// 请求退出程序：有运行/暂停任务时弹 3FUI 逐字确认框（无任务由 app 直接退出）。
    pub fn request_quit(&mut self, running_or_paused: usize) {
        self.confirm(quit_confirm_dialog(running_or_paused));
    }

    /// 应用 app 侧传入的剪辑区间面板补丁（启动参数请求）。
    ///
    /// 语义（与 3FUI 启动参数一致）：写入 `clip_start`/`clip_end` 与剪辑方法（通常为粗剪），
    /// 并切到参数面板的剪辑区间子页。
    pub fn apply_panel_patch(&mut self, patch: &crate::events::PanelPatch) {
        if let Some(in_point) = &patch.in_point {
            self.preset.clip_start = in_point.clone();
        }
        if let Some(out_point) = &patch.out_point {
            self.preset.clip_end = out_point.clone();
        }
        self.preset.clip_method = patch.clip_edit_method;
        self.preset_modified = true;
        self.param_page = ParamPage::Clip;
        self.navigate(Page::ParameterPanel);
    }

    /// 当前预设显示名。
    #[must_use]
    pub fn preset_display_name(&self) -> &str {
        self.selected_preset_name.as_deref().unwrap_or("未命名预设")
    }

    /// 数据目录根路径。
    #[must_use]
    pub fn data_root(&self) -> &Path {
        &self.data.root
    }
}

// ---------------------------------------------------------------------------
// 文本/数字格式化工具（全页面共用）
// ---------------------------------------------------------------------------

/// 人类可读字节数(B/KiB/MiB/GiB)。
#[must_use]
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 秒数格式化为 `mm:ss` / `h:mm:ss`。
#[must_use]
pub fn format_duration_secs(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".to_owned();
    }
    let total = seconds.round() as u64;
    let (hours, minutes, secs) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

/// 侧栏搜索匹配：按空白拆词 AND、大小写不敏感（`` §1）。
#[must_use]
pub fn nav_filter_matches(filter: &str, title: &str) -> bool {
    let filter = filter.trim();
    if filter.is_empty() {
        return true;
    }
    let title = title.to_lowercase();
    filter
        .split_whitespace()
        .map(str::to_lowercase)
        .all(|term| title.contains(&term))
}

/// 3FUI `其他初始化.vb:166-179` 退出确认框（标题/文案/按钮逐字）。
///
/// 标题「确认退出」、正文「当前仍有 {n} 个任务正在运行或暂停。确认退出吗？重启后队列会自动
/// 恢复，但无法重新连接这些进程的输入输出。」、按钮 是/否。
#[must_use]
pub fn quit_confirm_dialog(running_or_paused: usize) -> ConfirmDialog {
    ConfirmDialog {
        title: "确认退出".to_owned(),
        message: format!(
            "当前仍有 {running_or_paused} 个任务正在运行或暂停。确认退出吗？重启后队列会自动恢复，但无法重新连接这些进程的输入输出。"
        ),
        confirm_text: "是".to_owned(),
        cancel_text: "否".to_owned(),
        danger: false,
        action: ConfirmAction::Quit,
    }
}

// ---------------------------------------------------------------------------
// 截图/演示数据（任务日志窗口、查看参数窗口）
// ---------------------------------------------------------------------------

/// 构造演示任务日志（约 20 行，含系统/输出/进度/错误行与性能计数器）。
#[must_use]
pub fn demo_queue_log_data() -> QueueLogUi {
    let mut entries: Vec<QueueLogEntryUi> = Vec::new();
    let lines: &[(&str, QueueLogLevel, bool)] = &[
        (
            "ffmpeg version 8.1.3 Copyright (c) 2000-2025 the FFmpeg developers",
            QueueLogLevel::System,
            false,
        ),
        (
            "built with gcc 15.2.1 (GCC) 20250718",
            QueueLogLevel::System,
            false,
        ),
        (
            "Input #0, matroska,webm, from '样例任务 01 —— 动画电影片段.mkv':",
            QueueLogLevel::Output,
            false,
        ),
        (
            "  Duration: 00:42:17.28, start: 0.000000, bitrate: 2362 kb/s",
            QueueLogLevel::Output,
            false,
        ),
        (
            "  Stream #0:0: Video: h264, yuv420p, 1920x1080, 23.98 fps",
            QueueLogLevel::Output,
            false,
        ),
        (
            "  Stream #0:1: Audio: aac (LC), 48000 Hz, stereo, fltp, 193 kb/s",
            QueueLogLevel::Output,
            false,
        ),
        ("Stream mapping:", QueueLogLevel::Output, false),
        (
            "  Stream #0:0 -> #0:0 (h264 (native) -> av1 (libsvtav1))",
            QueueLogLevel::Output,
            false,
        ),
        (
            "  Stream #0:1 -> #0:1 (aac (native) -> aac (native))",
            QueueLogLevel::Output,
            false,
        ),
        (
            "Output #0, matroska, to '样例任务 01 —— 动画电影片段.av1.mkv':",
            QueueLogLevel::Output,
            false,
        ),
        (
            "[libsvtav1] Encoder params: tune=0, keyint=321, variance-boost=1",
            QueueLogLevel::Output,
            false,
        ),
        (
            "frame=  120 fps= 24 q=32.0 size=    1024KiB time=00:00:05.00 bitrate=1677.7kbits/s speed=0.98x",
            QueueLogLevel::Progress,
            false,
        ),
        (
            "frame=  480 fps= 25 q=31.0 size=    4096KiB time=00:00:20.00 bitrate=1677.7kbits/s speed=1.02x",
            QueueLogLevel::Progress,
            false,
        ),
        (
            "[warning] Non-monotonic DTS in output stream 0:1; this may cause playback issues",
            QueueLogLevel::Output,
            false,
        ),
        (
            "frame=  960 fps= 25 q=30.0 size=    8192KiB time=00:00:40.00 bitrate=1677.7kbits/s speed=1.01x",
            QueueLogLevel::Progress,
            false,
        ),
        (
            "[libsvtav1] SVT-AV1 Encoder Lib v3.1.2",
            QueueLogLevel::Output,
            false,
        ),
        (
            "frame= 1440 fps= 25 q=29.0 size=   12288KiB time=00:01:00.00 bitrate=1677.7kbits/s speed=1.00x",
            QueueLogLevel::Progress,
            false,
        ),
        (
            "[error] Error while decoding stream #0:0: Invalid data found when processing input",
            QueueLogLevel::Error,
            true,
        ),
        (
            "Conversion failed after retry; 任务已由调度器停止",
            QueueLogLevel::Error,
            true,
        ),
        (
            "[system] 任务已停止（错误 1），输出文件已保留供排查",
            QueueLogLevel::System,
            false,
        ),
    ];
    for (index, (text, level, is_error)) in lines.iter().enumerate() {
        entries.push(QueueLogEntryUi {
            time_text: format!("10:{:02}:{:02}", index / 60, index % 60),
            stage: match level {
                QueueLogLevel::System => "系统".to_owned(),
                QueueLogLevel::Progress => "进度".to_owned(),
                QueueLogLevel::Error => "错误".to_owned(),
                QueueLogLevel::Output => "编码".to_owned(),
            },
            text: (*text).to_owned(),
            level: *level,
            is_error: *is_error,
        });
    }
    QueueLogUi {
        task_id: "demo-task-1".to_owned(),
        task_name: "样例任务 01 —— 动画电影片段.mkv".to_owned(),
        version: 20,
        structure_version: 1,
        entries,
        performance: QueuePerformanceUi {
            cpu_percent: Some(187.5),
            memory_text: "512 MB".to_owned(),
            gpu_text: "GPU --".to_owned(),
            process_text: "pid 12345".to_owned(),
        },
    }
}

/// 构造演示任务（查看参数窗口：参数总览 + 实际命令行快照）。
#[must_use]
pub fn demo_queue_params_task() -> QueueTaskUi {
    let (preset_name, preset) = ffmpegfreeui_rs_core::preset::builtin::builtin_presets()
        .into_iter()
        .find(|(name, _)| name.contains("SVT-AV1"))
        .unwrap_or((
            "默认预设",
            ffmpegfreeui_rs_core::preset::PresetV6::default(),
        ));
    let overview_lines = ffmpegfreeui_rs_core::preset::overview::render_overview(&preset, true);
    let parameter_overview = format!(
        "预设：{preset_name}\n\n{}",
        ffmpegfreeui_rs_core::preset::overview::overview_text(&overview_lines)
    );
    let command_line = ffmpegfreeui_rs_core::preset::overview::render_command_template(
        &preset,
        "<输入文件>",
        "<输出文件>",
        "<媒体总时长>",
    );
    QueueTaskUi {
        id: "demo-task-1".to_owned(),
        name: "样例任务 01 —— 动画电影片段.mkv".to_owned(),
        state: QueueTaskState::Running,
        disconnected: false,
        progress: 0.42,
        speed_text: "1.02x".to_owned(),
        output_size_text: "8.0 MiB".to_owned(),
        estimate_size_text: "19.1 MiB".to_owned(),
        size_over_input: false,
        quality_text: "CRF 38".to_owned(),
        bitrate_text: "1677.7 kb/s".to_owned(),
        remaining_text: "预计 00:25:12 / 已用 00:17:20".to_owned(),
        elapsed_text: "00:17:20".to_owned(),
        latest_log: Some(
            "frame= 1440 fps=25 q=29.0 size=12288KiB time=00:01:00.00 speed=1.00x".to_owned(),
        ),
        log_is_error: false,
        auto_start: false,
        can_start: false,
        can_pause: true,
        can_resume: false,
        can_stop: true,
        can_remove: false,
        can_reset: false,
        can_sort: false,
        output_path: Some("/media/samples/样例任务 01 —— 动画电影片段.av1.mkv".to_owned()),
        command_line,
        parameter_overview,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState::new(
            DataPaths::from_root("/tmp/ffmpegfreeui-rs-test"),
            Settings::default(),
        )
    }

    /// 预设管理来源默认“用户自定义”（此前误为“开发者内置”）。
    #[test]
    fn preset_source_defaults_to_user_like_3fui_668() {
        let state = state();
        assert_eq!(PresetSource::default(), PresetSource::User);
        assert_eq!(state.preset_source, PresetSource::User);
        assert!(state.preset_list_dirty, "首帧应重新扫描用户预设目录");
        assert!(state.selected_preset_name.is_none());
    }

    #[test]
    fn dismissible_notice_is_skipped_after_suppression() {
        let mut state = state();
        assert!(state.notify_dismissible(
            "notice.demo",
            NotificationLevel::Info,
            "示例提示：可在设置中关闭"
        ));
        let notification = state.notifications.back().expect("应有通知");
        assert_eq!(notification.suppress_key(), Some("notice.demo"));
        assert_eq!(notification.ttl, DISMISSIBLE_NOTICE_TTL);
        assert!(notification.anchor.is_none());

        // 用户点「不再提示」→ 写入设置后，同 key 通知不再入队。
        assert!(state.settings.suppress_notice("notice.demo"));
        let count = state.notifications.len();
        assert!(!state.notify_dismissible(
            "notice.demo",
            NotificationLevel::Info,
            "示例提示：可在设置中关闭"
        ));
        assert_eq!(state.notifications.len(), count, "已抑制通知不应入队");
        // 空 key 不入队（无持久化意义）。
        assert!(!state.notify_dismissible("  ", NotificationLevel::Info, "x"));
        // 其它 key 正常入队（可用于回归/干扰检查）。
        assert!(state.notify_dismissible("notice.other", NotificationLevel::Info, "y"));
    }

    #[test]
    fn info_at_anchors_notification_near_widget() {
        let mut state = state();
        let widget = egui::Rect::from_min_size(egui::pos2(400.0, 300.0), egui::vec2(80.0, 30.0));
        state.info_at(widget, "已复制命令行");
        let notification = state.notifications.back().expect("应有通知");
        assert_eq!(notification.anchor, Some(widget));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
        let position = crate::widgets::notification_position(
            notification.anchor,
            egui::vec2(300.0, 60.0),
            screen,
        );
        assert!(position.y < widget.top(), "应显示在控件上方：{position:?}");
        assert!(
            (position.x + 150.0 - widget.center().x).abs() < 0.5,
            "应水平对齐控件中心：{position:?}"
        );
    }

    #[test]
    fn error_dialog_show_and_dismiss() {
        let mut state = state();
        assert!(state.error_dialog.is_none());
        state.show_error_dialog(
            "恢复失败",
            "恢复编码队列失败：队列持久化文件格式或版本不受支持",
        );
        let dialog = state.error_dialog.clone().expect("应显示错误模态");
        assert_eq!(dialog.title, "恢复失败");
        assert_eq!(
            dialog.message,
            "恢复编码队列失败：队列持久化文件格式或版本不受支持"
        );
        assert_eq!(dialog.confirm_text, "确定");
        state.dismiss_error_dialog();
        assert!(state.error_dialog.is_none());
    }

    #[test]
    fn message_dialog_show_and_dismiss() {
        // `-test` 的「哔哔」用阻塞式信息模态(3FUI MsgBox Information)。
        let mut state = state();
        assert!(state.message_dialog.is_none());
        state.show_message_dialog("ffmpegfreeui-rs", "哔哔");
        let dialog = state.message_dialog.clone().expect("应显示信息模态");
        assert_eq!(dialog.title, "ffmpegfreeui-rs");
        assert_eq!(dialog.message, "哔哔");
        assert_eq!(dialog.confirm_text, "确定");
        state.dismiss_message_dialog();
        assert!(state.message_dialog.is_none());
    }

    #[test]
    fn error_guide_dedupes_and_respects_permanent_or_timed_silence() {
        let mut state = state();
        let guide = ErrorGuide::queue_task_failed("示例任务");
        assert!(state.show_error_guide(guide.clone()));
        assert_eq!(state.notice_guide.as_ref(), Some(&guide));
        // 已有一条引导未关闭：同类/其它引导不再叠加（并发失败不刷屏）。
        assert!(!state.show_error_guide(ErrorGuide::ffmpeg_missing(None)));
        state.dismiss_error_guide();
        assert!(state.notice_guide.is_none());
        assert!(state.show_error_guide(ErrorGuide::ffmpeg_missing(None)));

        // 定时免打扰（今日/本月）立即抑制同一 key 的引导。
        state.dismiss_error_guide();
        assert!(state.settings.snooze_notice(
            &guide.key,
            ffmpegfreeui_rs_core::settings::NoticeSnoozeSpan::Today
        ));
        assert!(!state.show_error_guide(guide.clone()));
        state.settings.clear_notice_snooze(&guide.key);
        // 永久抑制同样抑制。
        assert!(state.settings.suppress_notice(&guide.key));
        assert!(!state.show_error_guide(guide.clone()));
        // 空 key 不展示。
        state.settings.suppressed_notices.clear();
        assert!(!state.show_error_guide(ErrorGuide::new("  ", "标题", "正文")));
    }

    #[test]
    fn notify_dismissible_skips_timed_snoozed_key() {
        let mut state = state();
        let key = "notice.demo.timer";
        assert!(state.settings.snooze_notice(
            key,
            ffmpegfreeui_rs_core::settings::NoticeSnoozeSpan::ThisMonth
        ));
        assert!(!state.notify_dismissible(key, NotificationLevel::Info, "定时免打扰"));
        assert!(state.notifications.is_empty());
        // 清掉定时免打扰后恢复。
        state.settings.clear_notice_snooze(key);
        assert!(state.notify_dismissible(key, NotificationLevel::Info, "恢复"));
    }

    #[test]
    fn quit_confirm_dialog_matches_3fui_verbatim() {
        let dialog = quit_confirm_dialog(3);
        assert_eq!(dialog.title, "确认退出");
        assert_eq!(
            dialog.message,
            "当前仍有 3 个任务正在运行或暂停。确认退出吗？重启后队列会自动恢复，但无法重新连接这些进程的输入输出。"
        );
        assert_eq!(dialog.confirm_text, "是");
        assert_eq!(dialog.cancel_text, "否");
        assert!(!dialog.danger);
        assert_eq!(dialog.action, ConfirmAction::Quit);

        let mut state = state();
        state.request_quit(2);
        let dialog = state.confirm.expect("应有退出确认框");
        assert_eq!(dialog.title, "确认退出");
        assert!(dialog.message.starts_with("当前仍有 2 个任务"));
        assert_eq!(dialog.action, ConfirmAction::Quit);
    }

    #[test]
    fn page_ids_roundtrip() {
        for page in Page::ALL {
            assert_eq!(Page::from_id(page.id()), Some(*page), "页面 id 解析失败");
        }
        assert_eq!(Page::from_id("START"), Some(Page::Start));
        assert_eq!(Page::from_id("parameter-panel"), Some(Page::ParameterPanel));
        assert_eq!(Page::from_id("nope"), None);
    }

    #[test]
    fn apply_page_id_supports_subpages() {
        let mut state = state();
        assert!(state.apply_page_id("preset-panel/quality"));
        assert_eq!(state.page, Page::ParameterPanel);
        assert_eq!(state.param_page, ParamPage::Quality);

        // 不可路由的选择器窗口截图钩子（同页打开模态）。
        assert!(state.apply_page_id("preset-panel/stream-selector"));
        assert_eq!(state.page, Page::ParameterPanel);
        assert_eq!(state.param_page, ParamPage::StreamControl);
        assert!(state.stream_selector.open);
        assert!(state.stream_selector.data().is_some());

        assert!(state.apply_page_id("settings/advanced"));
        assert_eq!(state.page, Page::Settings);
        assert_eq!(state.settings_page, SettingsPage::Advanced);

        assert!(state.apply_page_id("tools/bitrate"));
        assert_eq!(state.page, Page::Tools);
        assert_eq!(state.tools_page, ToolsPage::Bitrate);

        assert!(!state.apply_page_id("preset-panel/not-exist"));
        assert!(!state.apply_page_id("bad-page"));
        assert!(!state.apply_page_id(""));
    }

    #[test]
    fn navigate_records_previous_page() {
        let mut state = state();
        state.navigate(Page::Queue);
        assert_eq!(state.page, Page::Queue);
        assert_eq!(state.previous_page, Page::Start);
        state.navigate(Page::Queue);
        assert_eq!(state.previous_page, Page::Start, "重复切页不应改变上一页");
        state.go_back();
        assert_eq!(state.page, Page::Start);
        assert_eq!(state.previous_page, Page::Queue);
    }

    #[test]
    fn nav_filter_is_whitespace_and_case_insensitive() {
        assert!(nav_filter_matches("", "编码队列"));
        assert!(nav_filter_matches("队列", "编码队列"));
        assert!(nav_filter_matches("编码 队列", "编码队列"));
        assert!(!nav_filter_matches("队列 设置", "编码队列"));
        assert!(nav_filter_matches("FFPROBE", "ffprobe 媒体信息"));
    }

    #[test]
    fn notifications_are_bounded() {
        let mut state = state();
        for index in 0..20 {
            state.info(format!("通知 {index}"));
        }
        assert_eq!(state.notifications.len(), 8);
        assert_eq!(state.notifications.back().unwrap().text, "通知 19");
    }

    #[test]
    fn human_bytes_formats_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MiB");
    }

    #[test]
    fn format_duration_formats_mmss_and_hms() {
        assert_eq!(format_duration_secs(0.0), "00:00");
        assert_eq!(format_duration_secs(65.0), "01:05");
        assert_eq!(format_duration_secs(3725.0), "1:02:05");
        assert_eq!(format_duration_secs(f64::NAN), "--:--");
    }

    #[test]
    fn prepared_file_extracts_metadata() {
        let file = PreparedFile {
            path: PathBuf::from("/tmp/sample.mkv"),
            name: "sample.mkv".to_owned(),
            ext_upper: "MKV".to_owned(),
            size_bytes: 1024,
        };
        assert_eq!(file.ext_upper, "MKV");
        assert_eq!(file.size_text(), "1.0 KiB");
        assert_eq!(file.path_display(), "/tmp/sample.mkv");
    }

    #[test]
    fn apply_panel_patch_writes_clip_and_switches_page() {
        let mut state = state();
        state.page = Page::Start;
        state.apply_panel_patch(&crate::events::PanelPatch {
            in_point: Some("00:00:10".to_owned()),
            out_point: Some("00:00:30".to_owned()),
            clip_edit_method: ffmpegfreeui_rs_core::preset::EditMethod::Rough,
        });
        assert_eq!(state.preset.clip_start, "00:00:10");
        assert_eq!(state.preset.clip_end, "00:00:30");
        assert_eq!(
            state.preset.clip_method,
            ffmpegfreeui_rs_core::preset::EditMethod::Rough
        );
        assert!(state.preset_modified);
        assert_eq!(state.page, Page::ParameterPanel);
        assert_eq!(state.param_page, ParamPage::Clip);
    }

    #[test]
    fn apply_panel_patch_keeps_existing_when_none() {
        let mut state = state();
        state.preset.clip_start = "keep".to_owned();
        state.apply_panel_patch(&crate::events::PanelPatch {
            in_point: None,
            out_point: Some("00:01:00".to_owned()),
            clip_edit_method: ffmpegfreeui_rs_core::preset::EditMethod::Rough,
        });
        assert_eq!(state.preset.clip_start, "keep");
        assert_eq!(state.preset.clip_end, "00:01:00");
    }

    #[test]
    fn default_preset_is_available() {
        let state = state();
        assert_eq!(state.preset_display_name(), "未命名预设");
        assert!(!state.preset_modified);
    }

    ///  截图/演示兼容：`--page queue-log`（及别名）注入演示日志数据 + 单 Tab 窗口状态。
    #[test]
    fn queue_log_demo_page_opens_single_tab_window() {
        let mut app = self::state();
        assert!(app.apply_page_id("queue-log"));
        assert_eq!(app.page, Page::Queue);
        let window = app
            .demo_queue_log_window
            .as_ref()
            .expect("queue-log 演示应注入日志窗口状态");
        assert!(window.open);
        assert_eq!(window.tab_count(), 1);
        assert_eq!(window.active_task_id(), Some("demo-task-1"));
        assert_eq!(
            window.tabs()[0].display_title(),
            "样例任务 01 —— 动画电影片段.mkv"
        );
        let data = app
            .demo_queue_log_data
            .as_ref()
            .expect("queue-log 演示应注入日志数据");
        assert_eq!(data.task_id, "demo-task-1");
        assert!(!data.entries.is_empty());
        // 别名(queue-log-demo / queue-log-window)同样注入。
        let mut aliased = self::state();
        assert!(aliased.apply_page_id("queue-log-window"));
        assert!(aliased.demo_queue_log_window.is_some());
        assert!(aliased.demo_queue_log_data.is_some());
    }

    #[test]
    fn session_path_overrides_win_over_settings_and_keep_untouched_fields() {
        let mut state = state();
        state.settings.paths.ffmpeg = "/settings/ffmpeg".to_owned();
        state.settings.paths.ffprobe = "/settings/ffprobe".to_owned();
        state.settings.paths.ffplay = "/settings/ffplay".to_owned();
        state.settings.paths.work_dir = "/work".to_owned();
        state.ffmpeg_path_overrides = FfmpegPathOverrides::new(
            Some(PathBuf::from("/cli/ffmpeg")),
            None,
            Some(PathBuf::from("/cli/ffplay")),
        );

        let paths = state.session_paths();
        assert_eq!(paths.ffmpeg, "/cli/ffmpeg", "覆盖优先于设置");
        assert_eq!(paths.ffprobe, "/settings/ffprobe", "未覆盖项保持设置值");
        assert_eq!(paths.ffplay, "/cli/ffplay");
        assert_eq!(paths.work_dir, "/work", "工作目录不受覆盖影响");

        // 设置本体保持原值；会话设置副本才带覆盖（保存设置不会持久化覆盖）。
        assert_eq!(state.settings.paths.ffmpeg, "/settings/ffmpeg");
        assert_eq!(state.settings.paths.ffplay, "/settings/ffplay");
        let session = state.session_settings();
        assert_eq!(session.paths.ffmpeg, "/cli/ffmpeg");
        assert_eq!(session.paths.ffprobe, "/settings/ffprobe");
        assert_eq!(
            session.paths.work_dir, state.settings.paths.work_dir,
            "会话设置副本同样保留工作目录"
        );

        // 空覆盖 = 原样返回；摘要只列覆盖项。
        assert_eq!(
            state.ffmpeg_path_overrides.summary(),
            "ffmpeg=/cli/ffmpeg ffplay=/cli/ffplay"
        );
        state.ffmpeg_path_overrides = FfmpegPathOverrides::default();
        assert!(state.ffmpeg_path_overrides.is_empty());
        assert_eq!(state.session_paths(), state.settings.paths);
    }
}
