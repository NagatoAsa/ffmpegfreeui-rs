//! 应用全局 UI 状态与页面路由。
//!
//! - [`Page`]：主页面路由（侧栏一级导航）。
//! - [`ParamPage`] / [`SettingsPage`] / [`ToolsPage`]：参数面板、设置、集成工具的二级导航。
//! - [`AppState`]：UI 线程持有的全部可变状态（页面、设置、当前预设、能力探测结果、
//!   性能采样、队列摘要、通知、确认框…）。后续页面任务只读写这个结构，不再自建全局状态。
//! - [`NAV`] 等导航表：分组说明项/分隔线/页面项，与 3FUI 主窗口顺序一致。

use crate::time::Duration;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::time::Instant;

use ffmpegfreeui_rs_core::ffmpeg::{
    ALL_FFMPEG_FEATURES, FeaturePrograms, FeatureProgramsTable, FfmpegFeature,
};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::settings::{DataPaths, FfmpegVersionSettings, Settings};
use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths, resolve_feature};
use ffmpegfreeui_rs_platform::monitor::{ProcessSnapshot, SystemSample};

use crate::benchmark::BenchmarkState;
use crate::events::{
    ConfirmAction, ConfirmDialog, ErrorDialog, ErrorGuide, MessageDialog, Notification,
    NotificationLevel, QueueBatchAddOutcome, QueueBatchOrigin, UiCommand,
};
use crate::pages::preset_panel::stream_selector::StreamSelectorState;
use crate::pages::queue::{
    QueueBatchAddRequest, QueueBridge, QueueLogEntryUi, QueueLogLevel, QueueLogUi,
    QueuePerformanceUi, QueueTaskState, QueueTaskUi,
};
use crate::pages::queue_log::LogWindowState;
use crate::pages::queue_view_params::ParamsViewState;
use crate::pages::settings_ffmpeg_versions::FfmpegVersionsPageState;
use crate::remote::ffmpeg::{FfmpegEvent, FfmpegStateData};
use crate::theme::Theme;

/// 可「不再提示」通知的存活时长（比普通 2s 提示更长，给用户点击按钮的时间）。
pub const DISMISSIBLE_NOTICE_TTL: Duration = Duration::from_secs(6);

/// 异步批量添加等待结果的超时兜底（结果事件丢失时按钮不会永久禁用）。
pub const BATCH_ADD_PENDING_TIMEOUT: Duration = Duration::from_secs(30);
/// UI 批量请求编号起点：避开桥内部为旧 `AddPresetFiles` 命令生成的编号空间（从 1 开始）。
pub const UI_BATCH_REQUEST_ID_BASE: u64 = 1 << 32;
/// 批量添加成功提示时长（上游约 1.2s；文案独立重写）。
pub const BATCH_ADD_SUCCESS_TIP_TTL: Duration = Duration::from_millis(1200);
/// 缺失文件提示时长（上游约 2.6s）。
pub const BATCH_ADD_MISSING_TIP_TTL: Duration = Duration::from_millis(2600);
/// 批量添加失败提示时长（上游约 3s）。
pub const BATCH_ADD_FAILURE_TIP_TTL: Duration = Duration::from_millis(3000);
/// 空列表提示时长（上游约 1.8s）。
pub const BATCH_ADD_EMPTY_TIP_TTL: Duration = Duration::from_millis(1800);
/// pending 期间重复触发提示时长。
pub const BATCH_ADD_PENDING_TIP_TTL: Duration = Duration::from_millis(1200);
/// 空准备列表提示文案。
pub const BATCH_ADD_EMPTY_TIP: &str = "还没有准备文件，请先添加文件";
/// pending 期间重复触发提示文案。
pub const BATCH_ADD_PENDING_TIP: &str = "正在添加文件，请稍候";
/// 队列引擎/适配器未接线提示文案。
///
/// Web 端没有本地队列引擎：缺失的是 `QueueBridgeHttp` 适配器，不得显示桌面
/// 「队列引擎不可用」文案（队列在服务端持续运行）。
#[cfg(not(target_arch = "wasm32"))]
pub const BATCH_ADD_ENGINE_UNAVAILABLE_TIP: &str =
    "队列引擎不可用：操作未发送，请检查「设置 → FFmpeg 版本管理」中的 ffmpeg 功能分配后重启";
/// Web 端桥未安装提示文案。
#[cfg(target_arch = "wasm32")]
pub const BATCH_ADD_ENGINE_UNAVAILABLE_TIP: &str = "队列暂不可用：操作未发送，请刷新页面重试";
/// Web 端无挂载/未配置 FFmpeg 时 FFmpeg 版本页的提示。
///
/// 镜像不含 ffmpeg/ffprobe/ffplay，且没有内置回退；`GET /ffmpeg` 的 `resolved` 为空
/// 或加载失败时，页面/能力相关页面据此显示明确不可用与操作指引，不 panic。
pub const FFMPEG_NO_BINARY_MESSAGE: &str =
    "未配置或未检测到 FFmpeg：请在容器内挂载 FFmpeg 目录（如 /opt/ffmpeg）并在本页添加、扫描并分配";

/// FFmpeg 组件权限错误（Permission denied / 组件不可执行）的可操作提示。
pub const FFMPEG_CHMOD_HINT: &str = "组件可能缺少执行权限：请在宿主机对 ffmpeg/ffprobe/ffplay 执行 `chmod +x`\
     （例如 `chmod +x /path/to/ffmpeg /path/to/ffprobe /path/to/ffplay`）。";

/// 判断一条 FFmpeg 相关错误是否为权限/不可执行错误；是则返回 [`FFMPEG_CHMOD_HINT`]。
///
/// 仅当消息同时提到 ffmpeg/ffprobe/ffplay 组件与权限/不可执行语义时命中，
/// 避免把输出目录/设置文件等无关的 Permission denied 误报为组件权限问题。
/// 已包含 `chmod +x` 的消息不重复追加（幂等）。
#[must_use]
pub fn ffmpeg_permission_error_hint(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    let mentions_component =
        lower.contains("ffmpeg") || lower.contains("ffprobe") || lower.contains("ffplay");
    let permission = lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || message.contains("不可执行")
        || message.contains("没有执行权限")
        || message.contains("缺少执行权限");
    (mentions_component && permission && !message.contains("chmod +x")).then_some(FFMPEG_CHMOD_HINT)
}

/// 为 FFmpeg 权限/不可执行错误追加 `chmod +x` 提示，**保留原错误信息**（作为前缀）。
///
/// 非此类错误原样返回；已带提示的消息幂等返回，不重复追加。
#[must_use]
pub fn with_ffmpeg_permission_hint(message: impl Into<String>) -> String {
    let message = message.into();
    match ffmpeg_permission_error_hint(&message) {
        Some(hint) => format!("{message}\n{hint}"),
        None => message,
    }
}

/// `FfmpegEvent` 应用结果（Web 壳据此刷新设置/队列/能力）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FfmpegEventOutcome {
    /// 服务器状态已应用（`State`/`VersionsSaved`）。
    pub state_applied: bool,
    /// 版本设置保存成功（`VersionsSaved`）。
    pub versions_saved: bool,
    /// 应重新请求 Primary 能力（保存成功后服务器已清空能力缓存）。
    pub request_capabilities: bool,
}

/// 批量添加成功提示文案（独立重写，语义同上游「已添加 N 个任务」）。
#[must_use]
pub fn batch_add_success_tip(count: usize) -> String {
    format!("已将 {count} 个文件加入编码队列")
}

/// 批量添加缺失文件提示文案（独立重写，语义同上游「文件不存在：路径」）。
#[must_use]
pub fn batch_add_missing_tip(path: &str) -> String {
    format!("找不到文件：{path}")
}

/// 批量添加失败提示文案（独立重写，语义同上游「添加任务失败：原因」）。
#[must_use]
pub fn batch_add_failure_tip(reason: &str) -> String {
    format!("加入编码队列失败：{reason}")
}

/// 预设 JSON 序列化失败文案（准备页入队与 Web 预设请求共用，避免重复可见字符串）。
#[must_use]
pub fn preset_serialization_error(error: impl std::fmt::Display) -> String {
    format!("预设序列化失败：{error}")
}

/// 一条等待结果的异步批量添加请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchAddPending {
    /// 请求编号（对应 `QueueBatchAddFinished.request_id`）。
    pub request_id: u64,
    /// 来源（准备页/队列页）。
    pub origin: QueueBatchOrigin,
    /// 发起时刻（超时兜底）。
    pub started_at: Instant,
}

/// 批量添加结果应展示的共享通知（由 app 转换为 `state.notifications`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchAddTip {
    /// 通知等级。
    pub level: NotificationLevel,
    /// 文案。
    pub text: String,
    /// 存活时长（成功/缺失/失败按时长语义）。
    pub ttl: Duration,
    /// 锚定区域。
    pub anchor: BatchAddTipAnchor,
}

/// 批量添加提示的锚定区域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchAddTipAnchor {
    /// 准备文件列表。
    PrepareList,
    /// 编码队列表格。
    QueueList,
}

/// 批量添加结果结算结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchAddCompletion {
    /// 未知/重复/来源不匹配的结果：忽略。
    Ignored,
    /// 已处理，需要展示提示。
    Notice(BatchAddTip),
    /// 已处理但无需提示（空批 `Added(0)`）。
    Quiet,
    /// 已处理，需要展示阻塞式错误模态（不额外通知；用于前置校验拒绝）。
    ErrorDialog {
        /// 模态标题。
        title: String,
        /// 模态正文。
        message: String,
    },
}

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

    /// 浏览器 WebUI 是否提供该主页面（调试播放器仅桌面原生可用）。
    #[must_use]
    pub fn available_on_web(self) -> bool {
        !matches!(self, Page::Player)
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

    /// 中文标题（顺序与措辞）。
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
    /// FFmpeg 版本管理（多版本扫描、按功能分配）。
    FfmpegVersions,
    /// 编码队列自恢复（3FUI 6.6.11：开关、说明与强警示）。
    QueueRecovery,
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
            SettingsPage::FfmpegVersions => "ffmpeg-versions",
            SettingsPage::QueueRecovery => "queue-recovery",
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
            SettingsPage::FfmpegVersions => "FFmpeg 版本管理",
            SettingsPage::QueueRecovery => "编码队列自恢复",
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
            SettingsPage::FfmpegVersions,
            SettingsPage::QueueRecovery,
            SettingsPage::Interface,
            SettingsPage::Schedule,
            SettingsPage::Behavior,
            SettingsPage::Advanced,
        ]
        .into_iter()
        .find(|page| page.id() == id)
    }
}

/// 设置二级导航：FFmpeg 版本管理 → 编码队列自恢复 → 界面显示（对应上游标签顺序）。
pub const SETTINGS_NAV: &[NavEntry<SettingsPage>] = &[
    NavEntry::Page(SettingsPage::FfmpegVersions),
    NavEntry::Page(SettingsPage::QueueRecovery),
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
        #[cfg(not(target_arch = "wasm32"))]
        let size_bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        #[cfg(target_arch = "wasm32")]
        let size_bytes = 0;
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

/// 本次运行 Primary（主要编码任务）解析出的 ffmpeg/ffprobe/ffplay 路径（进程级快照）。
///
/// 背景：`AppState` 只在 UI 主循环可达；部分页面/弹窗在启动早期或后台线程里**独立**
/// 解析 ffmpeg（例如画面区域预览）。启动时与 `ffmpeg_versions` 设置变化时把 Primary
/// 的解析结果发布到这里；这类调用方应优先使用 [`runtime_ffmpeg_executable`]。
///
/// 典型调用方：`pages::preset_panel::filters_dialogs::crop` 的画面区域预览
/// （`preview_ffmpeg` 应先读本模块的运行时路径，再回退环境变量/PATH 探测）。
static RUNTIME_FFMPEG_PATHS: OnceLock<Mutex<Option<FfmpegPaths>>> = OnceLock::new();

fn runtime_ffmpeg_slot() -> &'static Mutex<Option<FfmpegPaths>> {
    RUNTIME_FFMPEG_PATHS.get_or_init(|| Mutex::new(None))
}

/// 发布本次运行的 Primary 解析结果（启动与版本设置变化时调用）。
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
/// PATH 探测。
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

/// 8 个功能当前解析出的 FFmpeg 路径表（UI 运行时缓存；工具宿主/调用点消费）。
///
/// 由 [`AppState::apply_ffmpeg_version_settings`] 按当前 `settings.ffmpeg_versions`
/// 写入；`AppState::feature_paths(feature)` 在缓存缺失时即时解析回退。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeaturePathsTable([FfmpegPaths; 8]);

impl FeaturePathsTable {
    /// 按当前版本设置与可执行文件目录解析 8 个功能（`resolve_feature` 永不失败）。
    #[must_use]
    pub fn from_settings(settings: &FfmpegVersionSettings, exe_dir: &Path) -> Self {
        let paths: [FfmpegPaths; 8] = std::array::from_fn(|index| {
            resolve_feature(settings, exe_dir, ALL_FFMPEG_FEATURES[index])
        });
        Self(paths)
    }

    /// 由服务端解析出的 8 功能 ffmpeg/ffprobe 表构造（Web 端权威路径；无 ffplay）。
    #[must_use]
    pub fn from_programs(programs: &FeatureProgramsTable) -> Self {
        let paths: [FfmpegPaths; 8] = std::array::from_fn(|index| {
            let programs = programs.get(ALL_FFMPEG_FEATURES[index]);
            FfmpegPaths {
                ffmpeg: programs.ffmpeg.clone(),
                ffprobe: programs.ffprobe.clone(),
                ffplay: None,
            }
        });
        Self(paths)
    }

    /// 测试用：按任意解析函数构造 8 功能路径表。
    #[cfg(test)]
    #[must_use]
    pub fn from_resolver(resolve: impl Fn(FfmpegFeature) -> FfmpegPaths) -> Self {
        let paths: [FfmpegPaths; 8] =
            std::array::from_fn(|index| resolve(ALL_FFMPEG_FEATURES[index]));
        Self(paths)
    }

    /// 取某功能的解析结果。
    #[must_use]
    pub fn get(&self, feature: FfmpegFeature) -> FfmpegPaths {
        self.0[feature as usize].clone()
    }

    /// 全部 8 个功能的解析结果（按 [`ALL_FFMPEG_FEATURES`] 顺序）。
    #[must_use]
    pub fn all(&self) -> &[FfmpegPaths; 8] {
        &self.0
    }

    /// 队列/引擎端口使用的 ffmpeg/ffprobe 表（丢弃 ffplay）。
    #[must_use]
    pub fn programs(&self) -> FeatureProgramsTable {
        let mut table =
            FeatureProgramsTable::all_same(PathBuf::from("ffmpeg"), PathBuf::from("ffprobe"));
        for (index, feature) in ALL_FFMPEG_FEATURES.iter().enumerate() {
            let paths = &self.0[index];
            table.set(
                *feature,
                FeaturePrograms {
                    ffmpeg: paths.ffmpeg.clone(),
                    ffprobe: paths.ffprobe.clone(),
                },
            );
        }
        table
    }
}

/// 当前可执行文件所在目录；失败回退 `.`。
///
/// 浏览器端没有本机可执行文件；路径仅用于显示/回退，真实 FFmpeg 路径由服务端
/// `/api/v1/ffmpeg` 提供。
fn current_exe_dir() -> PathBuf {
    #[cfg(target_arch = "wasm32")]
    {
        PathBuf::from(".")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// `AppState::file_picker` 的请求来源：跨页浮窗（流选择器）与页面（准备页）
/// 各自只消费属于自己的选择器结果，避免壳跨页渲染时被其他页面抢先 take。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilePickerOwner {
    /// 准备文件页。
    #[default]
    Prepare,
    /// 可视化媒体流选择器浮窗（跨页面保持）。
    StreamSelector,
    /// 探针页（媒体信息探测的媒体根文件选择）。
    Probe,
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
    /// Primary（主要编码任务）当前解析出的 ffmpeg/ffprobe/ffplay 路径。
    ///
    /// 这是 `start` / 视频编码器页 / 能力卡片等既有页面使用的 Primary 解析结果；
    /// 由 [`AppState::apply_ffmpeg_version_settings`] 写入（不随版本设置变化删除）。
    pub ffmpeg_paths: Option<FfmpegPaths>,
    /// 8 个功能的运行时解析路径表（工具宿主/调用点消费）。
    pub ffmpeg_feature_paths: Option<FeaturePathsTable>,
    /// FFmpeg 版本管理页状态（条目/选中/扫描代次/取消/错误/拖动等）。
    pub ffmpeg_versions: FfmpegVersionsPageState,
    /// 最近一次从服务器采纳/同步的 FFmpeg 版本设置基线（用于区分本地未保存
    /// 编辑与服务器基线；重新探测时不覆盖本地未保存编辑）。
    pub ffmpeg_versions_baseline: FfmpegVersionSettings,
    /// 能力探测失败原因（UI 展示）。
    pub capabilities_error: Option<String>,
    /// 是否正在后台探测。
    pub capabilities_probing: bool,
    /// 最近一次系统采样（标题栏 / 性能监控页）。
    pub sample: Option<SystemSample>,
    /// 浏览器端监控采样错误状态（由壳从 `HttpMonitorBackend` 同步；原生不使用）。
    #[cfg(target_arch = "wasm32")]
    pub monitor_error: Option<String>,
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
    /// 准备文件列表最近一帧矩形（提示锚点）。
    pub prepare_list_anchor: Option<egui::Rect>,
    /// 编码队列表格最近一帧矩形（提示锚点）。
    pub queue_list_anchor: Option<egui::Rect>,
    /// 等待结果的异步批量添加请求。
    batch_add_pending: VecDeque<BatchAddPending>,
    /// 已超时、仍接受一次迟到结果的请求。
    batch_add_expired: VecDeque<BatchAddPending>,
    /// 下一个 UI 批量请求编号。
    next_batch_request_id: u64,
    /// 共享文件选择器（准备页/流选择器浮窗；由 [`FilePickerOwner`] 标记请求来源，避免跨页误消费）。
    pub file_picker: Option<crate::file_picker::FilePicker>,
    /// 当前 `file_picker` 所属的页面/浮窗。
    pub file_picker_owner: FilePickerOwner,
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
        let ffmpeg_versions_baseline = settings.ffmpeg_versions.clone();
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
            ffmpeg_feature_paths: None,
            ffmpeg_versions: FfmpegVersionsPageState::default(),
            ffmpeg_versions_baseline,
            capabilities_error: None,
            capabilities_probing: false,
            sample: None,
            #[cfg(target_arch = "wasm32")]
            monitor_error: None,
            process_sample: None,
            benchmark: BenchmarkState::new(),
            queue: Vec::new(),
            queue_selected: None,
            prepared_files: Vec::new(),
            prepared_selected: None,
            prepare_sort: PrepareSort::ListAsc,
            prepare_list_anchor: None,
            queue_list_anchor: None,
            batch_add_pending: VecDeque::new(),
            batch_add_expired: VecDeque::new(),
            next_batch_request_id: UI_BATCH_REQUEST_ID_BASE,
            file_picker: None,
            file_picker_owner: FilePickerOwner::Prepare,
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

    /// 按当前 `settings.ffmpeg_versions` 与可执行文件目录解析 8 功能路径表。
    #[must_use]
    pub fn resolved_feature_paths(&self) -> FeaturePathsTable {
        FeaturePathsTable::from_settings(&self.settings.ffmpeg_versions, &current_exe_dir())
    }

    /// 某功能当前解析出的 ffmpeg/ffprobe/ffplay 路径。
    ///
    /// 优先返回缓存表；缓存缺失时按当前设置即时解析（不写缓存）。
    #[must_use]
    pub fn feature_paths(&self, feature: FfmpegFeature) -> FfmpegPaths {
        match &self.ffmpeg_feature_paths {
            Some(table) => table.get(feature),
            #[cfg(target_arch = "wasm32")]
            None => FfmpegPaths::empty(),
            #[cfg(not(target_arch = "wasm32"))]
            None => resolve_feature(&self.settings.ffmpeg_versions, &current_exe_dir(), feature),
        }
    }

    /// 保存 8 功能运行时路径表，并同步 Primary 结果与进程级运行时路径。
    pub fn set_feature_paths(&mut self, table: FeaturePathsTable) {
        let primary = table.get(FfmpegFeature::PrimaryEncode);
        install_runtime_ffmpeg_paths(primary.clone());
        self.ffmpeg_paths = Some(primary);
        self.ffmpeg_feature_paths = Some(table);
    }

    /// 应用 `settings.ffmpeg_versions` 到运行时路径表。
    ///
    /// - 写入 `ffmpeg_feature_paths`、`ffmpeg_paths`（Primary 结果）并发布 Primary 到运行时全局；
    /// - 工具宿主已安装时下发新功能表（宿主按 Primary/Quality 变化失效缓存）；
    /// - Primary 的 ffmpeg 或 ffprobe 变化时清空能力结果/错误并停止旧探测标记，
    ///   返回 `true`（调用方应发送 [`UiCommand::RecheckFfmpeg`] 重新探测）；
    /// - 其它功能变化返回 `false`，不重探 Primary 能力。
    pub fn apply_ffmpeg_version_settings(&mut self) -> bool {
        let table = self.resolved_feature_paths();
        let programs = table.programs();
        let primary = table.get(FfmpegFeature::PrimaryEncode);
        let primary_changed = self.ffmpeg_paths.as_ref().is_none_or(|current| {
            current.ffmpeg != primary.ffmpeg || current.ffprobe != primary.ffprobe
        });
        self.set_feature_paths(table);
        if let Some(host) = crate::pages::tools::host() {
            host.apply_feature_paths(programs);
        }
        if primary_changed {
            self.capabilities = None;
            self.capabilities_error = None;
            self.capabilities_probing = false;
        }
        primary_changed
    }

    /// 是否已解析出至少一个 FFmpeg 可执行文件（Web 端以服务端 `resolved` 为准）。
    #[must_use]
    pub fn ffmpeg_available(&self) -> bool {
        let has_paths = |paths: &FfmpegPaths| {
            !paths.ffmpeg.as_os_str().is_empty() || !paths.ffprobe.as_os_str().is_empty()
        };
        self.ffmpeg_paths.as_ref().is_some_and(has_paths)
            || self
                .ffmpeg_feature_paths
                .as_ref()
                .is_some_and(|table| table.all().iter().any(has_paths))
    }

    /// 未配置/未挂载 FFmpeg（服务端 `resolved` 无可执行路径）时的提示文案。
    ///
    /// 仅在 `resolved` 不存在时返回；已解析出 ffmpeg/ffprobe 但能力探测失败时返回
    /// `None`（由 `capabilities_error`/`capabilities_disabled_reason` 说明能力失败），
    /// 避免把“能力探测失败”误报为“未配置/未挂载 FFmpeg”。
    #[must_use]
    pub fn ffmpeg_unconfigured_hint(&self) -> Option<&'static str> {
        (!self.ffmpeg_available()).then_some(FFMPEG_NO_BINARY_MESSAGE)
    }

    /// 能力不可用时的中文原因（工具/探针/队列等页面据此禁用并显示原因）。
    ///
    /// - 能力已加载：`None`（可用）；
    /// - 探测中：提示正在探测；
    /// - 探测失败：返回服务端中文错误原因；
    /// - 未挂载/未配置 FFmpeg：返回 [`FFMPEG_NO_BINARY_MESSAGE`]；
    /// - 尚未探测：返回可操作提示。
    #[must_use]
    pub fn capabilities_disabled_reason(&self) -> Option<String> {
        if self.capabilities.is_some() {
            return None;
        }
        if self.capabilities_probing {
            return Some("正在探测 FFmpeg 能力，请稍候".to_owned());
        }
        if let Some(error) = &self.capabilities_error {
            return Some(with_ffmpeg_permission_hint(error.clone()));
        }
        if !self.ffmpeg_available() {
            return Some(FFMPEG_NO_BINARY_MESSAGE.to_owned());
        }
        Some("FFmpeg 能力尚未探测，请点击「重新探测 ffmpeg」".to_owned())
    }

    /// 应用 Web FFmpeg 后端事件（壳每帧调用；原生不走该路径）。
    ///
    /// - `State`/`VersionsSaved`：把服务器 `custom_dirs`/`feature_assignments` 同步到
    ///   `settings.ffmpeg_versions`，用 `resolved` 重建 8 功能路径表；`resolved` 全空时清空
    ///   路径/能力（无挂载/未配置 → 明确不可用，不伪造本机路径）；
    /// - `ScanFinished`：交给页面状态机按代次应用（过期结果丢弃），失败时中文通知；
    /// - `Capabilities`：写入能力结果或中文错误并结束探测态；失败时通知原因；
    /// - `Failed`：显示服务端/适配器的中文错误（不 panic）。
    pub fn apply_ffmpeg_event(&mut self, event: FfmpegEvent) -> FfmpegEventOutcome {
        let mut outcome = FfmpegEventOutcome::default();
        match event {
            FfmpegEvent::State { data } => {
                // A re-probe (Recheck/refresh) must not overwrite unsaved local
                // FFmpeg edits; only adopt server settings when local still
                // equals the last known server baseline.
                let preserve_local_edits =
                    self.settings.ffmpeg_versions != self.ffmpeg_versions_baseline;
                outcome.request_capabilities = self.apply_ffmpeg_state(data, preserve_local_edits);
                outcome.state_applied = true;
            }
            FfmpegEvent::VersionsSaved { data } => {
                let _ = self.apply_ffmpeg_state(data, false);
                outcome.state_applied = true;
                outcome.versions_saved = true;
                outcome.request_capabilities = true;
                self.notify(NotificationLevel::Success, "FFmpeg 版本设置已保存");
            }
            FfmpegEvent::ScanFinished { generation, result } => {
                if let Some(message) = self.ffmpeg_versions.handle_result(generation, result) {
                    let message = with_ffmpeg_permission_hint(message);
                    self.ffmpeg_versions.error = Some(message.clone());
                    self.notify(NotificationLevel::Error, message);
                }
            }
            FfmpegEvent::Capabilities {
                generation: _,
                result,
            } => {
                self.capabilities_probing = false;
                match result {
                    Ok(capabilities) => {
                        self.capabilities = Some(capabilities);
                        self.capabilities_error = None;
                    }
                    Err(message) => {
                        let message = with_ffmpeg_permission_hint(message);
                        self.capabilities = None;
                        self.capabilities_error = Some(message.clone());
                        self.notify(NotificationLevel::Error, message);
                    }
                }
            }
            FfmpegEvent::Failed { op, message } => {
                let text = if message.trim().is_empty() {
                    format!("FFmpeg 操作失败（{op}）")
                } else {
                    with_ffmpeg_permission_hint(message)
                };
                self.notify(NotificationLevel::Error, text);
            }
        }
        outcome
    }

    /// 将服务器 FFmpeg 状态写入设置/路径/能力缓存。
    ///
    /// 返回 `true` 表示 Primary 可执行路径发生变化（已清空旧能力结果，调用方应重新探测）。
    fn apply_ffmpeg_state(&mut self, data: FfmpegStateData, preserve_local_edits: bool) -> bool {
        let FfmpegStateData {
            resolved,
            custom_dirs,
            feature_assignments,
        } = data;
        self.ffmpeg_versions_baseline.custom_dirs = custom_dirs.clone();
        self.ffmpeg_versions_baseline.feature_assignments = feature_assignments.clone();
        if !preserve_local_edits {
            self.settings.ffmpeg_versions.custom_dirs = custom_dirs;
            self.settings.ffmpeg_versions.feature_assignments = feature_assignments;
        }
        let any_resolved = ALL_FFMPEG_FEATURES.iter().any(|feature| {
            let programs = resolved.get(*feature);
            !programs.ffmpeg.as_os_str().is_empty() || !programs.ffprobe.as_os_str().is_empty()
        });
        if any_resolved {
            let table = FeaturePathsTable::from_programs(&resolved);
            let primary = table.get(FfmpegFeature::PrimaryEncode);
            let primary_changed = self.ffmpeg_paths.as_ref().is_none_or(|current| {
                current.ffmpeg != primary.ffmpeg || current.ffprobe != primary.ffprobe
            });
            self.set_feature_paths(table);
            if let Some(host) = crate::pages::tools::host() {
                host.apply_feature_paths(resolved);
            }
            if primary_changed {
                self.capabilities = None;
                self.capabilities_error = None;
            }
            primary_changed
        } else {
            // On the initial load a capability failure may already have
            // arrived before this state snapshot; keep its Chinese reason so
            // the UI can explain why FFmpeg is unavailable. If paths existed
            // before and are gone now, drop the old capability/error state.
            let had_paths = self.ffmpeg_paths.is_some() || self.ffmpeg_feature_paths.is_some();
            self.ffmpeg_paths = None;
            self.ffmpeg_feature_paths = None;
            clear_runtime_ffmpeg_paths();
            if let Some(host) = crate::pages::tools::host() {
                host.apply_feature_paths(FeatureProgramsTable::all_same(
                    PathBuf::new(),
                    PathBuf::new(),
                ));
            }
            self.capabilities = None;
            if had_paths {
                self.capabilities_error = None;
                self.capabilities_probing = false;
            }
            false
        }
    }

    /// 版本管理页可见性同步：进入时按需启动后台扫描，离开时取消扫描。
    ///
    /// 返回需要在 UI 关闭本帧后发送给应用层的扫描命令（仅新启动扫描时有值）。
    pub fn sync_ffmpeg_versions_visibility(&mut self, visible: bool) -> Option<UiCommand> {
        if visible {
            self.ffmpeg_versions
                .begin_scan_if_needed()
                .map(|generation| UiCommand::ScanFfmpegVersions { generation })
        } else {
            self.ffmpeg_versions.leave();
            None
        }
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
            // 调试：只看通知、不看确认模态（截图排查通知布局用；仅桌面读取环境变量）。
            #[cfg(target_arch = "wasm32")]
            {
                self.demo.modal_demo = true;
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.demo.modal_demo = !std::env::var("FFMPEGFREEUI_RS_OVERLAY_ONLY_NOTIFICATIONS")
                    .is_ok_and(|value| value.trim() == "1");
            }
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
                // 调试页可选注入一条长通知，用于验收长文本换行/限行（仅桌面环境变量）。
                #[cfg(not(target_arch = "wasm32"))]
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
                    notification.ttl = crate::time::Duration::from_secs(60);
                    notification.fade = crate::time::Duration::from_millis(400);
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

    /// Web 壳应用 `?page=` 深链：Web 不提供的页面（调试播放器）静默回退到默认页
    /// （不导航、不改 `previous_page`、不产生提示）。原生继续使用 [`Self::apply_page_id`]。
    #[must_use]
    pub fn apply_web_page_id(&mut self, id: &str) -> bool {
        let main = id.trim().split('/').next().unwrap_or("");
        if Page::from_id(main).is_some_and(|page| !page.available_on_web()) {
            return false;
        }
        self.apply_page_id(id)
    }

    /// 推入一条通知（浮动提示，默认 4 秒后消失）。
    pub fn notify(&mut self, level: NotificationLevel, text: impl Into<String>) {
        self.notifications
            .push_back(Notification::new(level, with_ffmpeg_permission_hint(text)));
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
        self.notifications.push_back(
            Notification::new(level, with_ffmpeg_permission_hint(text)).with_anchor(anchor),
        );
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
            Notification::new(level, with_ffmpeg_permission_hint(text))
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

    /// 推入指定存活时长/可选锚点的通知（复用共享 `show_notifications` 渲染）。
    pub fn notify_timed_at(
        &mut self,
        level: NotificationLevel,
        anchor: Option<egui::Rect>,
        text: impl Into<String>,
        ttl: Duration,
    ) {
        let mut notification = Notification::new(level, with_ffmpeg_permission_hint(text));
        if let Some(rect) = anchor {
            notification = notification.with_anchor(rect);
        }
        notification = notification.with_ttl(ttl);
        self.notifications.push_back(notification);
        while self.notifications.len() > 8 {
            self.notifications.pop_front();
        }
    }

    /// 当前是否有准备页来源的批量添加正在等待结果（按钮禁用依据）。
    #[must_use]
    pub fn prepare_join_pending(&self) -> bool {
        self.batch_add_pending_for(QueueBatchOrigin::Prepare)
    }

    /// 当前是否有队列页来源（添加/拖放）的批量添加正在等待结果。
    #[must_use]
    pub fn queue_add_pending(&self) -> bool {
        self.batch_add_pending_for(QueueBatchOrigin::Queue)
    }

    fn batch_add_pending_for(&self, origin: QueueBatchOrigin) -> bool {
        self.batch_add_pending
            .iter()
            .any(|pending| pending.origin == origin)
    }

    /// 发起一次异步批量添加：登记 pending 并交给共享桥的批量 worker。
    ///
    /// 同一来源已有 pending 时拒绝（防重入；UI 同时禁用按钮）；空路径/预设无法序列化
    /// 时返回用户可见原因且不登记 pending。
    pub fn start_batch_add(
        &mut self,
        bridge: &dyn QueueBridge,
        origin: QueueBatchOrigin,
        paths: Vec<String>,
        check_missing: bool,
    ) -> Result<u64, String> {
        if self.batch_add_pending_for(origin) {
            return Err(BATCH_ADD_PENDING_TIP.to_owned());
        }
        if paths.is_empty() {
            return Err("没有可添加的文件".to_owned());
        }
        let preset_json =
            serde_json::to_string(&self.preset).map_err(preset_serialization_error)?;
        let request = QueueBatchAddRequest::new(paths, preset_json, origin, check_missing);
        self.start_batch_add_request(bridge, request)
    }

    /// 用已构造的批量请求发起异步添加（准备页/参数面板使用：可带预设名与
    /// `allow_auto_start`）。登记 pending、分配 UI 请求编号后交给桥。
    pub fn start_batch_add_request(
        &mut self,
        bridge: &dyn QueueBridge,
        mut request: QueueBatchAddRequest,
    ) -> Result<u64, String> {
        if self.batch_add_pending_for(request.origin) {
            return Err(BATCH_ADD_PENDING_TIP.to_owned());
        }
        if request.paths.is_empty() {
            return Err("没有可添加的文件".to_owned());
        }
        if request.preset_name.is_none() && request.preset_json.trim().is_empty() {
            return Err("没有可添加的预设".to_owned());
        }
        let request_id = self.next_batch_request_id;
        self.next_batch_request_id = self
            .next_batch_request_id
            .wrapping_add(1)
            .max(UI_BATCH_REQUEST_ID_BASE);
        self.batch_add_pending.push_back(BatchAddPending {
            request_id,
            origin: request.origin,
            started_at: Instant::now(),
        });
        request.request_id = request_id;
        bridge.add_preset_files(request);
        Ok(request_id)
    }

    /// 为指定页面/浮窗登记文件选择器（记录来源上下文；其他页面不会误消费）。
    pub fn set_file_picker(
        &mut self,
        owner: FilePickerOwner,
        picker: crate::file_picker::FilePicker,
    ) {
        self.file_picker_owner = owner;
        self.file_picker = Some(picker);
    }

    /// 取走属于 `owner` 的文件选择器；属于其他页面/浮窗的请求保持不动。
    pub fn take_file_picker(
        &mut self,
        owner: FilePickerOwner,
    ) -> Option<crate::file_picker::FilePicker> {
        if self.file_picker_owner != owner {
            return None;
        }
        self.file_picker.take()
    }

    /// 指定页面/浮窗是否有等待显示的文件选择器。
    #[must_use]
    pub fn has_file_picker(&self, owner: FilePickerOwner) -> bool {
        self.file_picker.is_some() && self.file_picker_owner == owner
    }

    /// 超时解除 pending（兜底）：超过 [`BATCH_ADD_PENDING_TIMEOUT`] 的请求移到
    /// 「迟到结果」区，按钮恢复可用；返回本次超时数量。
    pub fn expire_batch_add_pending(&mut self) -> usize {
        self.expire_batch_add_pending_at(Instant::now(), BATCH_ADD_PENDING_TIMEOUT)
    }

    /// 可注入时钟/超时的超时处理（单测用）。
    pub fn expire_batch_add_pending_at(&mut self, now: Instant, timeout: Duration) -> usize {
        let mut expired = 0usize;
        let mut index = 0usize;
        while index < self.batch_add_pending.len() {
            let pending = self.batch_add_pending[index];
            if now.saturating_duration_since(pending.started_at) >= timeout {
                self.batch_add_pending.remove(index);
                self.batch_add_expired.push_back(pending);
                expired += 1;
            } else {
                index += 1;
            }
        }
        while self.batch_add_expired.len() > 32 {
            self.batch_add_expired.pop_front();
        }
        expired
    }

    /// 结算一次异步批量添加结果：解除 pending、清表/切页并返回共享提示。
    ///
    /// - 只接受已登记 pending 或已超时但仍在等待迟到结果的同一 `(request_id, origin)`；
    ///   重复/未知/来源不匹配结果返回 [`BatchAddCompletion::Ignored`]，不重复提示或误清状态；
    /// - Prepare + Added(count>0)：清空准备列表/选择并切到队列页；
    /// - Prepare + MissingFile/Failed：保留列表与当前页；
    /// - 任意来源 + Rejected：解除 pending、保留列表/当前页，返回错误模态数据（不弹通知）；
    /// - Added(0)：只解除 pending（不切页/不清表/不提示）。
    pub fn complete_batch_add(
        &mut self,
        request_id: u64,
        origin: QueueBatchOrigin,
        outcome: QueueBatchAddOutcome,
    ) -> BatchAddCompletion {
        let mut matched = false;
        if let Some(index) = self
            .batch_add_pending
            .iter()
            .position(|pending| pending.request_id == request_id && pending.origin == origin)
        {
            self.batch_add_pending.remove(index);
            matched = true;
        } else if let Some(index) = self
            .batch_add_expired
            .iter()
            .position(|pending| pending.request_id == request_id && pending.origin == origin)
        {
            self.batch_add_expired.remove(index);
            matched = true;
        }
        if !matched {
            return BatchAddCompletion::Ignored;
        }
        match outcome {
            QueueBatchAddOutcome::Added { count: 0 } => BatchAddCompletion::Quiet,
            QueueBatchAddOutcome::Added { count } => {
                let anchor = match origin {
                    QueueBatchOrigin::Prepare => {
                        self.prepared_files.clear();
                        self.prepared_selected = None;
                        self.navigate(Page::Queue);
                        BatchAddTipAnchor::QueueList
                    }
                    QueueBatchOrigin::Queue => BatchAddTipAnchor::QueueList,
                };
                BatchAddCompletion::Notice(BatchAddTip {
                    level: NotificationLevel::Success,
                    text: batch_add_success_tip(count),
                    ttl: BATCH_ADD_SUCCESS_TIP_TTL,
                    anchor,
                })
            }
            QueueBatchAddOutcome::MissingFile { path } => BatchAddCompletion::Notice(BatchAddTip {
                level: NotificationLevel::Warning,
                text: batch_add_missing_tip(&path),
                ttl: BATCH_ADD_MISSING_TIP_TTL,
                anchor: match origin {
                    QueueBatchOrigin::Prepare => BatchAddTipAnchor::PrepareList,
                    QueueBatchOrigin::Queue => BatchAddTipAnchor::QueueList,
                },
            }),
            QueueBatchAddOutcome::Failed { message } => BatchAddCompletion::Notice(BatchAddTip {
                level: NotificationLevel::Error,
                text: batch_add_failure_tip(&message),
                ttl: BATCH_ADD_FAILURE_TIP_TTL,
                anchor: match origin {
                    QueueBatchOrigin::Prepare => BatchAddTipAnchor::PrepareList,
                    QueueBatchOrigin::Queue => BatchAddTipAnchor::QueueList,
                },
            }),
            QueueBatchAddOutcome::Rejected { title, message } => {
                BatchAddCompletion::ErrorDialog { title, message }
            }
        }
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
    pub fn show_error_guide(&mut self, mut guide: ErrorGuide) -> bool {
        let key = guide.key.trim();
        if key.is_empty() || self.settings.is_notice_silenced(key) {
            return false;
        }
        if self.notice_guide.is_some() {
            // 同类提示去重：并发任务同时失败/探测再次失败不叠加弹窗。
            return false;
        }
        guide.message = with_ffmpeg_permission_hint(guide.message);
        self.notice_guide = Some(guide);
        true
    }

    /// 关闭报错新手引导（不改变免打扰设置）。
    pub fn dismiss_error_guide(&mut self) {
        self.notice_guide = None;
    }

    /// 请求退出程序：有运行/暂停任务时弹 3FUI 逐字确认框（无任务由 app 直接退出）。
    ///
    /// 仅桌面：浏览器壳没有退出程序/停止服务动作（`ConfirmAction::Quit*` 不构造）。
    #[cfg(not(target_arch = "wasm32"))]
    pub fn request_quit(&mut self, running_or_paused: usize) {
        self.confirm(quit_confirm_dialog(
            running_or_paused,
            self.settings.queue.self_recovery_enabled,
        ));
    }

    /// 尝试展示编码队列自恢复启动说明（3FUI `FormMain_v6_Shown`）：
    ///
    /// 条件：自恢复开启、未被「不再提示」抑制、且当前没有错误/信息/确认模态（错误模态优先，
    /// 关闭后由调用方下一帧再试）。返回是否已展示。
    pub fn maybe_show_self_recovery_startup_notice(&mut self) -> bool {
        if !self.settings.queue.self_recovery_enabled
            || self
                .settings
                .is_notice_silenced(crate::events::QUEUE_SELF_RECOVERY_NOTICE_KEY)
            || self.error_dialog.is_some()
            || self.message_dialog.is_some()
            || self.confirm.is_some()
        {
            return false;
        }
        self.confirm(self_recovery_startup_notice_dialog());
        true
    }

    /// 启动说明选择「不再提示」：写入 `suppressed_notices` 并清理同 key 定时免打扰；
    /// 返回设置是否有变化（调用方负责立即持久化）。
    pub fn suppress_self_recovery_startup_notice(&mut self) -> bool {
        let key = crate::events::QUEUE_SELF_RECOVERY_NOTICE_KEY;
        let suppressed = self.settings.suppress_notice(key);
        let cleared = self.settings.clear_notice_snooze(key);
        suppressed || cleared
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

/// 侧栏搜索匹配：按空白拆词 AND、大小写不敏感。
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

/// 3FUI `其他初始化.vb:166-179` 退出确认框（标题/文案/按钮逐字；6.6.11 按自恢复开关切换正文）。
///
/// 标题「确认退出」、按钮 是/否；正文：
/// - 开启：「当前仍有 {n} 个任务正在运行或暂停。确认退出吗？重启后队列会自动恢复，
///   但无法重新连接这些进程的输入输出。」
/// - 关闭：「当前仍有 {n} 个任务正在运行或暂停。确认退出吗？编码队列自恢复已关闭，
///   重启后不会恢复队列。」
///
/// 仅桌面（wasm 不编译；浏览器壳不构造退出确认）。
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn quit_confirm_dialog(running_or_paused: usize, self_recovery_enabled: bool) -> ConfirmDialog {
    let recovery = if self_recovery_enabled {
        "重启后队列会自动恢复，但无法重新连接这些进程的输入输出。"
    } else {
        "编码队列自恢复已关闭，重启后不会恢复队列。"
    };
    ConfirmDialog {
        title: "确认退出".to_owned(),
        message: format!(
            "当前仍有 {running_or_paused} 个任务正在运行或暂停。确认退出吗？{recovery}"
        ),
        confirm_text: "是".to_owned(),
        cancel_text: "否".to_owned(),
        danger: false,
        action: ConfirmAction::Quit,
    }
}

/// 启动说明模态（3FUI `FormMain_v6_Shown` 的“编码队列自恢复机制说明”）：
/// 标题「编码队列自恢复机制说明」；两按钮左到右「稍后再说」「不再提示」，默认「不再提示」
/// （对应 `show_confirm_modal` 的取消/确认按钮；确认 = 写入免打扰并立即保存）。
/// 文案为独立重写，语义与上游一致。
#[must_use]
pub fn self_recovery_startup_notice_dialog() -> ConfirmDialog {
    ConfirmDialog {
        title: "编码队列自恢复机制说明".to_owned(),
        message:
            "程序会持续把编码队列状态写入磁盘，用于应对断电、进程被强杀或意外退出等意外情况。\n\
                  建议将程序放在快速、稳定的固态硬盘（SSD）上，以尽量保证恢复数据的可靠性。\n\
                  该机制已经过优化，正常使用不会影响硬盘的健康度。\n\n\
                  重启后可以继续监视仍在运行的旧进程，但无法重新连接它们的输入输出。\n\
                  任务日志不会随队列保存，中断的编码无法从断点续跑。"
                .to_owned(),
        confirm_text: "不再提示".to_owned(),
        cancel_text: "稍后再说".to_owned(),
        danger: false,
        action: ConfirmAction::SuppressQueueSelfRecoveryNotice,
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
    // 查看参数窗口使用结构化总览（保留类别着色、警告与行号）；
    // 不插入空行：共享 OverviewView 按逻辑行编号，空行会显示带行号的空白行。
    let mut overview_lines = vec![ffmpegfreeui_rs_core::preset::overview::OverviewLine::plain(
        format!("预设：{preset_name}"),
    )];
    overview_lines.extend(ffmpegfreeui_rs_core::preset::overview::render_overview(
        &preset, true,
    ));
    let parameter_overview = ffmpegfreeui_rs_core::preset::overview::OverviewDocument::from_lines(
        overview_lines,
        "未设置参数",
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
        failure: None,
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

    /// 准备页与流选择器浮窗共用 `file_picker` 时按来源隔离，
    /// 各自只取走自己的请求，避免壳跨页渲染时被另一页抢先消费结果。
    #[test]
    fn file_picker_requests_are_isolated_by_owner() {
        let mut state = state();
        let picker = || {
            crate::file_picker::FilePicker::new(
                crate::file_picker::FilePickerMode::OpenFiles,
                crate::file_picker::FilePicker::default_start_dir(),
            )
        };

        // 流选择器浮窗的请求：准备页不得消费；取走后状态清空。
        state.set_file_picker(FilePickerOwner::StreamSelector, picker());
        assert!(state.has_file_picker(FilePickerOwner::StreamSelector));
        assert!(!state.has_file_picker(FilePickerOwner::Prepare));
        assert!(
            state.take_file_picker(FilePickerOwner::Prepare).is_none(),
            "准备页不得取走流选择器的 FilePicker"
        );
        assert!(
            state.has_file_picker(FilePickerOwner::StreamSelector),
            "流选择器请求应保持等待自己的消费方"
        );
        assert!(
            state
                .take_file_picker(FilePickerOwner::StreamSelector)
                .is_some(),
            "流选择器应取走自己的请求"
        );
        assert!(state.file_picker.is_none());

        // 反向：准备页的请求不被流选择器消费。
        state.set_file_picker(FilePickerOwner::Prepare, picker());
        assert!(
            state
                .take_file_picker(FilePickerOwner::StreamSelector)
                .is_none(),
            "流选择器不得取走准备页的 FilePicker"
        );
        assert!(state.has_file_picker(FilePickerOwner::Prepare));
        assert!(state.take_file_picker(FilePickerOwner::Prepare).is_some());
        assert!(state.file_picker.is_none());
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

    /// 等待超时测试假桥：只记录批量请求。
    struct BatchTimeoutBridge {
        requests: std::sync::Mutex<Vec<crate::pages::queue::QueueBatchAddRequest>>,
    }

    impl BatchTimeoutBridge {
        fn new() -> Self {
            Self {
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<crate::pages::queue::QueueBatchAddRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl crate::pages::queue::QueueBridge for BatchTimeoutBridge {
        fn snapshot(&self) -> crate::pages::queue::QueueUiSnapshot {
            crate::pages::queue::QueueUiSnapshot::default()
        }

        fn send(&self, _command: crate::pages::queue::QueueUiCommand) {}

        fn add_preset_files(&self, request: crate::pages::queue::QueueBatchAddRequest) {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request);
        }
    }

    /// 结果事件丢失时 pending 超时解除（按钮不得永久禁用）；
    /// 超时后允许重新提交，旧请求的迟到结果仍处理一次且不误清新的 pending。
    #[test]
    fn pending_timeout_does_not_stick() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = state();
        let bridge = BatchTimeoutBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Prepare,
                vec!["/videos/a.mp4".to_owned()],
                true,
            )
            .expect("应登记 pending");
        let started = state
            .batch_add_pending
            .front()
            .expect("应有 pending")
            .started_at;
        assert!(state.prepare_join_pending());
        assert_eq!(bridge.requests().len(), 1);
        assert!(
            request_id >= UI_BATCH_REQUEST_ID_BASE,
            "UI 请求编号应避开桥内部计数空间：{request_id}"
        );

        // 未到超时：pending 保持，按钮继续禁用。
        assert_eq!(
            state.expire_batch_add_pending_at(
                started + Duration::from_millis(29_000),
                BATCH_ADD_PENDING_TIMEOUT,
            ),
            0
        );
        assert!(state.prepare_join_pending());

        // 到超时：解除 pending，按钮恢复可用（不得永久卡住）。
        assert_eq!(
            state.expire_batch_add_pending_at(
                started + BATCH_ADD_PENDING_TIMEOUT,
                BATCH_ADD_PENDING_TIMEOUT,
            ),
            1
        );
        assert!(!state.prepare_join_pending());

        // 超时后允许重新提交（新编号），旧请求的迟到结果仍处理一次且不清新 pending。
        let retry_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Prepare,
                vec!["/videos/a.mp4".to_owned()],
                true,
            )
            .expect("超时后应允许重试");
        let requests = bridge.requests();
        assert_eq!(requests.len(), 2);
        assert_ne!(retry_id, request_id);
        assert!(state.prepare_join_pending());
        assert_eq!(requests[1].request_id, retry_id);

        let late = state.complete_batch_add(
            request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::MissingFile {
                path: "/videos/old.mp4".to_owned(),
            },
        );
        assert!(
            matches!(late, BatchAddCompletion::Notice(_)),
            "迟到结果仍应处理一次：{late:?}"
        );
        assert!(state.prepare_join_pending(), "旧结果不得清除新请求 pending");
        assert!(matches!(
            state.complete_batch_add(
                request_id,
                QueueBatchOrigin::Prepare,
                QueueBatchAddOutcome::MissingFile {
                    path: "/videos/old.mp4".to_owned(),
                },
            ),
            BatchAddCompletion::Ignored
        ));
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
        let guide = ErrorGuide::queue_task_failed(Some("1"), "示例处理建议");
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
    fn exit_confirm_two_bodies() {
        let dialog = quit_confirm_dialog(3, true);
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

        // 自恢复关闭：退出确认正文改为不再承诺重启恢复（3FUI 6.6.11）。
        let disabled = quit_confirm_dialog(3, false);
        assert_eq!(disabled.title, "确认退出");
        assert_eq!(
            disabled.message,
            "当前仍有 3 个任务正在运行或暂停。确认退出吗？编码队列自恢复已关闭，重启后不会恢复队列。"
        );
        assert_eq!(disabled.confirm_text, "是");
        assert_eq!(disabled.cancel_text, "否");
        assert_eq!(disabled.action, ConfirmAction::Quit);
        let mut disabled_state = super::tests::state();
        disabled_state.settings.queue.self_recovery_enabled = false;
        disabled_state.request_quit(2);
        let dialog = disabled_state.confirm.expect("应有退出确认框");
        assert_eq!(
            dialog.message,
            "当前仍有 2 个任务正在运行或暂停。确认退出吗？编码队列自恢复已关闭，重启后不会恢复队列。"
        );
    }

    #[test]
    fn self_recovery_default_true_and_ui_nav() {
        use crate::state::{NavEntry, SETTINGS_NAV};

        assert_eq!(SettingsPage::QueueRecovery.id(), "queue-recovery");
        assert_eq!(SettingsPage::QueueRecovery.title(), "编码队列自恢复");
        assert_eq!(
            SettingsPage::from_id("queue-recovery"),
            Some(SettingsPage::QueueRecovery)
        );
        let pages: Vec<SettingsPage> = SETTINGS_NAV
            .iter()
            .filter_map(|entry| match entry {
                NavEntry::Page(page) => Some(*page),
                _ => None,
            })
            .collect();
        assert_eq!(
            pages,
            vec![
                SettingsPage::FfmpegVersions,
                SettingsPage::QueueRecovery,
                SettingsPage::Interface,
                SettingsPage::Schedule,
                SettingsPage::Behavior,
                SettingsPage::Advanced,
            ],
            "导航顺序：FFmpeg 版本管理 → 编码队列自恢复 → 界面显示"
        );
        let state = state();
        assert!(
            state.settings.queue.self_recovery_enabled,
            "自恢复开关默认必须开启"
        );
    }

    #[test]
    fn startup_notice_condition_buttons_and_persistence() {
        let key = crate::events::QUEUE_SELF_RECOVERY_NOTICE_KEY;
        assert_eq!(key, "notice.queue.self_recovery");

        // 默认开启且未抑制、无其它模态：显示可抑制启动说明。
        let mut noticed_state = state();
        assert!(noticed_state.maybe_show_self_recovery_startup_notice());
        let dialog = noticed_state.confirm.take().expect("应显示启动说明模态");
        assert_eq!(dialog.title, "编码队列自恢复机制说明");
        assert_eq!(dialog.confirm_text, "不再提示");
        assert_eq!(dialog.cancel_text, "稍后再说");
        assert_eq!(
            dialog.action,
            ConfirmAction::SuppressQueueSelfRecoveryNotice
        );
        for needle in [
            "断电",
            "强杀",
            "固态硬盘",
            "硬盘",
            "旧进程",
            "输入输出",
            "任务日志",
            "断点续跑",
        ] {
            assert!(
                dialog.message.contains(needle),
                "启动说明应包含「{needle}」：{}",
                dialog.message
            );
        }

        // 开关关闭 → 不显示。
        let mut disabled_state = state();
        disabled_state.settings.queue.self_recovery_enabled = false;
        assert!(!disabled_state.maybe_show_self_recovery_startup_notice());
        assert!(disabled_state.confirm.is_none());

        // 已永久抑制 → 不显示。
        let mut suppressed_state = state();
        assert!(suppressed_state.settings.suppress_notice(key));
        assert!(!suppressed_state.maybe_show_self_recovery_startup_notice());
        assert!(suppressed_state.confirm.is_none());

        // 启动错误模态优先；关闭错误模态后可显示启动说明（不叠加模态）。
        let mut modal_state = state();
        modal_state.show_error_dialog("编码队列自恢复", "恢复编码队列失败：坏文件");
        assert!(
            !modal_state.maybe_show_self_recovery_startup_notice(),
            "错误模态时应延后启动说明"
        );
        assert!(modal_state.confirm.is_none());
        modal_state.dismiss_error_dialog();
        assert!(modal_state.maybe_show_self_recovery_startup_notice());

        // “不再提示”写 suppressed_notices 并跨会话生效；仅取消（稍后再说）不持久化。
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-startup-notice-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let mut persisted = AppState::new(paths.clone(), Settings::default());
        assert!(persisted.maybe_show_self_recovery_startup_notice());
        persisted.confirm = None; // 模拟「稍后再说」：只关闭，不记忆。
        persisted
            .data
            .save_atomic(&persisted.settings)
            .expect("保存设置");
        let mut reopened = AppState::new(paths.clone(), paths.load_or_default());
        assert!(
            reopened.maybe_show_self_recovery_startup_notice(),
            "「稍后再说」不得持久化抑制"
        );
        reopened.confirm = None;
        assert!(reopened.suppress_self_recovery_startup_notice());
        assert!(reopened.settings.is_notice_suppressed(key));
        reopened
            .data
            .save_atomic(&reopened.settings)
            .expect("保存设置");
        let mut restarted = AppState::new(paths.clone(), paths.load_or_default());
        assert!(
            !restarted.maybe_show_self_recovery_startup_notice(),
            "「不再提示」后跨会话不得再显示"
        );
        assert!(restarted.confirm.is_none());
        let _ = std::fs::remove_dir_all(&root);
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
    fn apply_web_page_id_falls_back_for_player() {
        let mut state = state();
        assert_eq!(state.page, Page::Start);
        // Web 不提供调试播放器：深链静默回退默认页（保持起始页与上一页不变）。
        assert!(!state.apply_web_page_id("player"));
        assert_eq!(state.page, Page::Start);
        assert_eq!(state.previous_page, Page::Start);
        assert!(!state.apply_web_page_id("PLAYER"));
        assert!(!state.apply_web_page_id("player/anything"));
        assert_eq!(state.page, Page::Start);
        // 其它页面/子页深链在 Web 仍正常。
        assert!(state.apply_web_page_id("preset-panel/quality"));
        assert_eq!(state.page, Page::ParameterPanel);
        assert_eq!(state.param_page, ParamPage::Quality);
        assert!(state.apply_web_page_id("queue"));
        assert_eq!(state.page, Page::Queue);
        // 原生解析保持桌面行为（仍可进入调试播放器）。
        assert!(state.apply_page_id("player"));
        assert_eq!(state.page, Page::Player);
        assert!(state.apply_page_id("queue"));
        assert!(!state.apply_page_id("bad-page"));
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
    fn version_manager_visibility_triggers_and_cancels_scan() {
        let mut state = state();
        assert_eq!(state.ffmpeg_versions.generation, 0);
        assert!(matches!(
            state.sync_ffmpeg_versions_visibility(true),
            Some(UiCommand::ScanFfmpegVersions { generation: 1 })
        ));
        assert!(state.ffmpeg_versions.scanning && state.ffmpeg_versions.scan_started);
        assert_eq!(
            state.sync_ffmpeg_versions_visibility(true),
            None,
            "可见期间不重复发起扫描"
        );
        assert!(state.sync_ffmpeg_versions_visibility(false).is_none());
        assert!(!state.ffmpeg_versions.scanning && !state.ffmpeg_versions.scan_started);
        assert!(matches!(
            state.sync_ffmpeg_versions_visibility(true),
            Some(UiCommand::ScanFfmpegVersions { generation: 2 })
        ));
        state.sync_ffmpeg_versions_visibility(false);
    }

    fn write_tool_file(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).expect("创建工具目录");
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("写测试脚本");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&path).expect("元数据").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).expect("设置可执行权限");
        }
    }

    fn write_tools(dir: &Path) {
        for component in [
            ffmpegfreeui_rs_core::ffmpeg::FfmpegComponent::Ffmpeg,
            ffmpegfreeui_rs_core::ffmpeg::FfmpegComponent::Ffprobe,
            ffmpegfreeui_rs_core::ffmpeg::FfmpegComponent::Ffplay,
        ] {
            write_tool_file(dir, component.file_name());
        }
    }

    #[test]
    fn ffmpeg_paths_preserved_as_primary_resolution() {
        let _guard = runtime_ffmpeg_test_lock();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-state-primary-{}-{nanos}",
            std::process::id()
        ));
        let primary = root.join("primary");
        let other = root.join("other");
        write_tools(&primary);
        write_tools(&other);
        let primary_text = primary.to_string_lossy().into_owned();
        let other_text = other.to_string_lossy().into_owned();

        let mut state = AppState::new(DataPaths::from_root(root.join("data")), Settings::default());
        assert!(state.ffmpeg_feature_paths.is_none());
        // 缓存缺失时按当前设置即时解析回退。
        assert_eq!(
            state.feature_paths(FfmpegFeature::PrimaryEncode),
            state
                .resolved_feature_paths()
                .get(FfmpegFeature::PrimaryEncode)
        );

        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&primary_text));
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Mux, Some(&other_text));
        assert!(
            state.apply_ffmpeg_version_settings(),
            "首次应用 Primary 变化"
        );
        // AppState.ffmpeg_paths 即 Primary 当前解析结果（供 start/video_encoder/能力卡片等既有页面）。
        assert_eq!(
            state.ffmpeg_paths,
            Some(state.feature_paths(FfmpegFeature::PrimaryEncode))
        );
        assert_eq!(
            state.feature_paths(FfmpegFeature::PrimaryEncode).ffmpeg,
            primary.join("ffmpeg")
        );
        assert_eq!(
            state.feature_paths(FfmpegFeature::Mux).ffmpeg,
            other.join("ffmpeg")
        );
        assert_eq!(
            state.feature_paths(FfmpegFeature::Mux).ffprobe,
            other.join("ffprobe")
        );
        assert_eq!(
            runtime_ffmpeg_executable(),
            Some(primary.join("ffmpeg")),
            "运行时全局 Primary 路径应更新"
        );
        let table = state
            .ffmpeg_feature_paths
            .clone()
            .expect("8 功能路径表应写入");
        assert_eq!(
            table.get(FfmpegFeature::PrimaryEncode),
            state.ffmpeg_paths.clone().unwrap()
        );
        assert_eq!(
            table.programs().get(FfmpegFeature::Mux).ffmpeg,
            other.join("ffmpeg"),
            "队列/引擎端口表应与 UI 功能表同源"
        );

        // 仅非 Primary 功能变化：不重探 Primary 能力、不清空已有能力状态。
        state.capabilities_error = Some("keep".to_owned());
        state.capabilities_probing = true;
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Concat, Some(&other_text));
        assert!(!state.apply_ffmpeg_version_settings());
        assert_eq!(state.capabilities_error.as_deref(), Some("keep"));
        assert!(state.capabilities_probing);
        assert_eq!(
            state.ffmpeg_paths,
            Some(state.feature_paths(FfmpegFeature::PrimaryEncode))
        );

        // Primary 变化：清空能力结果/错误并停止旧探测标记，返回 true（调用方重探）。
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&other_text));
        assert!(state.apply_ffmpeg_version_settings());
        assert!(state.capabilities.is_none());
        assert!(state.capabilities_error.is_none());
        assert!(!state.capabilities_probing);
        assert_eq!(
            state.ffmpeg_paths,
            Some(state.feature_paths(FfmpegFeature::PrimaryEncode))
        );
        assert_eq!(runtime_ffmpeg_executable(), Some(other.join("ffmpeg")));

        // 缓存缺失时 feature_paths 仍按当前设置即时解析。
        state.ffmpeg_feature_paths = None;
        assert_eq!(
            state.feature_paths(FfmpegFeature::PrimaryEncode).ffmpeg,
            other.join("ffmpeg")
        );
        let table = FeaturePathsTable::from_settings(&state.settings.ffmpeg_versions, &root);
        state.set_feature_paths(table.clone());
        assert_eq!(
            state.ffmpeg_paths,
            Some(table.get(FfmpegFeature::PrimaryEncode))
        );
        assert_eq!(runtime_ffmpeg_executable(), Some(other.join("ffmpeg")));

        clear_runtime_ffmpeg_paths();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ffmpeg_permission_errors_get_chmod_hint_and_keep_original_message() {
        for message in [
            "探测 FFmpeg 能力失败（/opt/ffmpeg）：无法启动 ffmpeg（/opt/ffmpeg）：Permission denied (os error 13)",
            "无法启动 ffmpeg（/usr/bin/ffmpeg）：Permission denied (os error 13)",
            "无法启动 ffprobe（/opt/ffprobe）：Permission denied (os error 13)",
            "无法运行 FFmpeg 滤镜查询（ffmpeg 不可执行）",
        ] {
            let with_hint = with_ffmpeg_permission_hint(message);
            assert!(
                with_hint.starts_with(message),
                "必须保留原错误信息：{with_hint}"
            );
            assert!(
                with_hint.contains("chmod +x"),
                "应给出 chmod +x 可操作提示：{with_hint}"
            );
            for component in ["ffmpeg", "ffprobe", "ffplay"] {
                assert!(
                    with_hint.contains(component),
                    "提示应列出组件 {component}：{with_hint}"
                );
            }
            assert_eq!(
                with_ffmpeg_permission_hint(with_hint.clone()),
                with_hint,
                "已带提示的消息应幂等，不重复追加"
            );
        }

        // 非 FFmpeg 组件权限错误或非权限类 FFmpeg 错误不追加 chmod 提示。
        for message in [
            "无法读取设置文件 /data/Settings.json：Permission denied (os error 13)",
            "未找到可执行文件 ffmpeg",
            "无法启动 ffmpeg（/usr/bin/ffmpeg）：No such file or directory (os error 2)",
        ] {
            assert_eq!(
                with_ffmpeg_permission_hint(message),
                message,
                "不相关错误不应追加 chmod 提示"
            );
        }
    }

    #[test]
    fn web_capability_permission_error_shows_chmod_hint_in_state_and_notification() {
        let mut state = state();
        let original = "探测 FFmpeg 能力失败（/opt/ffmpeg）：无法启动 ffmpeg（/opt/ffmpeg）：\
                        Permission denied (os error 13)";
        state.apply_ffmpeg_event(FfmpegEvent::Capabilities {
            generation: 0,
            result: Err(original.to_owned()),
        });
        let error = state.capabilities_error.clone().expect("能力错误应记录");
        assert!(error.starts_with(original), "原错误信息应保留：{error}");
        assert!(error.contains("chmod +x"), "应给出 chmod 提示：{error}");
        for component in ["ffmpeg", "ffprobe", "ffplay"] {
            assert!(error.contains(component), "应列出组件 {component}：{error}");
        }
        assert!(state.capabilities.is_none());
        assert!(!state.capabilities_probing);

        let notification = state.notifications.back().expect("能力失败应通知");
        assert_eq!(notification.level, NotificationLevel::Error);
        assert!(notification.text.contains("Permission denied"));
        assert!(notification.text.contains("chmod +x"));

        let reason = state
            .capabilities_disabled_reason()
            .expect("能力不可用原因");
        assert!(reason.contains("Permission denied"), "{reason}");
        assert!(reason.contains("chmod +x"), "{reason}");
    }

    #[test]
    fn web_scan_permission_error_shows_chmod_hint_in_error_and_notification() {
        let mut state = state();
        assert!(matches!(
            state.sync_ffmpeg_versions_visibility(true),
            Some(UiCommand::ScanFfmpegVersions { generation: 1 })
        ));
        state.apply_ffmpeg_event(FfmpegEvent::ScanFinished {
            generation: state.ffmpeg_versions.generation,
            result: crate::events::FfmpegVersionScanResult::Failed(
                "Permission denied (os error 13)".to_owned(),
            ),
        });
        let error = state.ffmpeg_versions.error.clone().expect("扫描错误应记录");
        assert!(
            error.starts_with("扫描 FFmpeg 版本失败：Permission denied (os error 13)"),
            "原错误信息应保留：{error}"
        );
        assert!(error.contains("chmod +x"), "应给出 chmod 提示：{error}");
        let notification = state.notifications.back().expect("扫描失败应通知");
        assert!(notification.text.contains("Permission denied"));
        assert!(notification.text.contains("chmod +x"));
    }

    #[test]
    fn error_guide_adds_chmod_hint_for_ffmpeg_permission_errors() {
        let mut state = state();
        let detail = "无法启动 ffmpeg（/usr/bin/ffmpeg）：Permission denied (os error 13)";
        let guide = ErrorGuide::ffmpeg_missing(Some(detail));
        assert!(state.show_error_guide(guide));
        let shown = state.notice_guide.as_ref().expect("错误引导应显示");
        assert!(shown.message.contains(detail), "原错误信息应保留");
        assert!(shown.message.contains("chmod +x"), "应给出 chmod 提示");
        for component in ["ffmpeg", "ffprobe", "ffplay"] {
            assert!(
                shown.message.contains(component),
                "提示应列出组件 {component}：{}",
                shown.message
            );
        }
    }
}
