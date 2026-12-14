//! UI 事件与命令：后台线程 → UI([`UiEvent`])、UI 页面 → 应用层([`UiCommand`])。
//!
//! 线程模型：
//! - 后台线程（ffmpeg 探测、系统监控、后续队列引擎/ffprobe）通过 `std::sync::mpsc`
//!   发送 [`UiEvent`]，UI 每帧 `try_recv` 后写入 [`crate::state::AppState`]；
//! - UI 页面不直接做耗时操作，只向 [`UiCommand`] 通道发命令，由 `app::FfmpegFreeuiRsApp` 消费。
//!
//! 队列、播放器与设置命令由应用层按副作用分别桥接。

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui;

use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths};
use ffmpegfreeui_rs_platform::monitor::{ProcessSnapshot, SystemSample};

use crate::theme::Theme;

// ---------------------------------------------------------------------------
// 通知 / 浮动提示
// ---------------------------------------------------------------------------

/// 通知等级（决定颜色与图标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationLevel {
    /// 普通信息(Silver)。
    Info,
    /// 成功（绿色）。
    Success,
    /// 警告（黄色）。
    Warning,
    /// 错误（红色）。
    Error,
}

impl NotificationLevel {
    /// 通知主色。
    #[must_use]
    pub fn color(self, theme: &Theme) -> egui::Color32 {
        match self {
            NotificationLevel::Info => theme.text,
            NotificationLevel::Success => theme.success,
            NotificationLevel::Warning => theme.warning,
            NotificationLevel::Error => theme.error,
        }
    }

    /// 通知前缀图标（只用捆绑字体可渲染的符号）。
    ///
    /// 不用 `✓`/`✕` 等 Dingbats：HarmonyOS Sans SC 没有这些字形，epaint 会给出
    /// 占位宽度但 uv 尺寸为 0 → 图标整列不可见（且宽度随等级变化导致正文左边界漂移）。
    #[must_use]
    pub fn icon(self) -> &'static str {
        match self {
            NotificationLevel::Info => "i",
            NotificationLevel::Success => "√",
            NotificationLevel::Warning => "!",
            NotificationLevel::Error => "×",
        }
    }
}

/// 一条通知 / 浮动提示。
#[derive(Debug, Clone)]
pub struct Notification {
    /// 等级。
    pub level: NotificationLevel,
    /// 文本（支持多行）。
    pub text: String,
    /// 创建时间。
    pub created_at: Instant,
    /// 存活时长（到点后自动消失）。
    pub ttl: Duration,
    /// 淡出时长（最后一段时间做淡出动画）。
    pub fade: Duration,
    /// 锚定控件矩形（ExFloatingTip：贴控件上方/下方；`None` 走默认右上角）。
    pub anchor: Option<egui::Rect>,
    /// 「不再提示」持久化 key：`Some` 时卡片显示「不再提示」按钮，
    /// 点击后由 [`crate::widgets::show_notifications`] 返回该 key，由 app 写入设置。
    pub suppress_key: Option<String>,
}

impl Notification {
    /// 新建通知（3FUI ExFloatingTip 默认 2000ms 存活；淡出 120ms）。
    #[must_use]
    pub fn new(level: NotificationLevel, text: impl Into<String>) -> Self {
        Self {
            level,
            text: text.into(),
            created_at: Instant::now(),
            ttl: Duration::from_millis(2000),
            fade: Duration::from_millis(120),
            anchor: None,
            suppress_key: None,
        }
    }

    /// 锚定到触发控件矩形(ExFloatingTip)。
    #[must_use]
    pub fn with_anchor(mut self, anchor: egui::Rect) -> Self {
        self.anchor = Some(anchor);
        self
    }

    /// 指定存活时长。
    #[must_use]
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// 标记为可「不再提示」的通知（key 将被持久化到设置，用于跨会话抑制）。
    #[must_use]
    pub fn with_suppress_key(mut self, key: impl Into<String>) -> Self {
        self.suppress_key = Some(key.into());
        self
    }

    /// 抑制 key（普通通知返回 `None`）。
    #[must_use]
    pub fn suppress_key(&self) -> Option<&str> {
        self.suppress_key.as_deref()
    }

    /// 是否已过期。
    #[must_use]
    pub fn expired(&self) -> bool {
        self.created_at.elapsed() >= self.ttl
    }

    /// 当前不透明度（1.0 = 完全不透明；最后 `fade` 时间内线性淡出）。
    #[must_use]
    pub fn opacity(&self) -> f32 {
        let elapsed = self.created_at.elapsed();
        if elapsed >= self.ttl {
            return 0.0;
        }
        let fade = self.fade.as_secs_f32().max(f32::EPSILON);
        let remaining = (self.ttl - elapsed).as_secs_f32();
        (remaining / fade).clamp(0.0, 1.0)
    }

    /// 是否正在淡出（UI 需要持续重绘）。
    #[must_use]
    pub fn fading(&self) -> bool {
        let elapsed = self.created_at.elapsed();
        elapsed + self.fade >= self.ttl
    }
}

// ---------------------------------------------------------------------------
// 报错新手引导（3FUI 6.6.2 `编码队列新手提示_v6`）
// ---------------------------------------------------------------------------

/// 队列任务失败引导的持久化 key（永久免打扰写入 `suppressed_notices`）。
pub const ERROR_GUIDE_QUEUE_TASK_FAILED_KEY: &str = "notice.queue.task_failed";
/// ffmpeg/ffprobe 缺失或路径失效引导的持久化 key。
pub const ERROR_GUIDE_FFMPEG_MISSING_KEY: &str = "notice.ffmpeg.missing";

/// 错误引导模态的按钮选择（3 个免打扰档 + 关闭）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeSnoozeChoice {
    /// 仅关闭本次提示，不改变设置。
    Close,
    /// 今日不再提示（到本地当天结束）。
    Today,
    /// 本月不再提示（到本地当月结束）。
    ThisMonth,
    /// 永久不再提示（写入 `suppressed_notices`）。
    Forever,
}

impl NoticeSnoozeChoice {
    /// 按钮文字（跨平台文案，不含 Windows Path/Agent 说教）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Close => "关闭",
            Self::Today => "今日不再提示",
            Self::ThisMonth => "本月不再提示",
            Self::Forever => "永久不再提示",
        }
    }
}

/// 报错新手引导（模态；说明去哪看完整日志、去哪设置 ffmpeg 路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorGuide {
    /// 持久化/去重 key（[`Settings::is_notice_silenced`](ffmpegfreeui_rs_core::settings::Settings::is_notice_silenced)）。
    pub key: String,
    /// 标题。
    pub title: String,
    /// 正文（多行；跨平台文案）。
    pub message: String,
}

impl ErrorGuide {
    /// 新建引导（空白 key 由 `AppState::show_error_guide` 拒绝）。
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        title: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            title: title.into(),
            message: message.into(),
        }
    }

    /// 队列任务失败引导：怎么找完整日志 + ffmpeg 缺失时怎么装/怎么设路径。
    #[must_use]
    pub fn queue_task_failed(task_name: &str) -> Self {
        Self::new(
            ERROR_GUIDE_QUEUE_TASK_FAILED_KEY,
            "编码任务出错",
            format!(
                "任务「{task_name}」执行失败。\n\n\
                 查看完整日志：在编码队列中双击错误任务，或右键选择「打开任务日志」，\
                 在日志窗口向上滚动并复制全部输出。\n\n\
                 如果日志提示找不到 ffmpeg 或 ffprobe：\n\
                 • Linux：用发行版包管理器安装 FFmpeg（如 sudo apt install ffmpeg、\
                 sudo dnf install ffmpeg、sudo pacman -S ffmpeg）。\n\
                 • macOS：安装 FFmpeg（如 brew install ffmpeg）。\n\
                 • 或打开「设置 → 功能设定」页，在 ffmpeg 路径 / ffprobe 路径栏手动指定可执行文件。"
            ),
        )
    }

    /// 队列任务失败引导（带最近日志）：在通用日志入口之外，对硬件编码/解码初始化失败
    /// 追加一条跨平台提示（QSV/VAAPI/CUDA 等），避免用户只看到「Invalid argument」。
    ///
    /// 「缺少解码器」与「硬件初始化失败」分开提示：前者通常是 ffmpeg 构建被裁剪
    /// （如 Fedora 的 ffmpeg-free 不含 HEVC 解码器）或仍指向旧二进制，给硬件驱动建议
    /// 会误导用户；日志里出现 `av1_qsv`/`vaapi` 等编码器名也不等于硬件初始化失败。
    #[must_use]
    pub fn queue_task_failed_with_log(task_name: &str, latest_log: Option<&str>) -> Self {
        let mut guide = Self::queue_task_failed(task_name);
        let raw_log = latest_log.unwrap_or_default();
        if let Some(codec) = missing_decoder_codec(raw_log) {
            guide.message.push_str(&format!(
                "\n\n检测到当前 ffmpeg 缺少 `{codec}` 解码器（常见于发行版裁剪版 ffmpeg，\
                 如 Fedora 的 ffmpeg-free，或 ffmpeg 路径仍指向旧二进制）：\n                 \
                 • 打开「设置 → 功能设定」，在 ffmpeg 路径 / ffprobe 路径指定完整构建的 \
                 ffmpeg（含所需解码器），保存后重新开始任务；\n                 \
                 • 编码队列会即时使用新路径；工具页与探测需重启 ffmpegfreeui-rs 后生效；\n                 \
                 • 可用 `ffmpeg -hide_banner -decoders | grep {codec}` 验证该二进制是否\
                 包含对应解码器。"
            ));
            return guide;
        }
        let log = raw_log.to_ascii_lowercase();
        let hardware_failure = [
            "failed to create a vaapi device",
            "failed to initialise vaapi",
            "failed to initialize vaapi",
            "cannot load libcuda",
            "no device available",
            "device creation failed",
            "failed to create a qsv device",
            "error initializing an internal mfx session",
            "libmfx",
            "cannot load nvencodeapi",
            "failed to create nvenc",
            "amf failed",
            "amfinitializ",
        ]
        .iter()
        .any(|needle| log.contains(needle));
        if hardware_failure {
            guide.message.push_str(
                "\n\n检测到硬件编码/解码器初始化失败：\n                 • 确认显卡驱动、对应硬件编码器（Intel QSV / NVIDIA NVENC / AMD AMF）已安装并可用；\n                 • Linux 需要可访问 `/dev/dri`（当前用户属于 `video`/`render` 组）；容器/沙箱可能未暴露 GPU；\n                 • 可先改用软件编码器（如 libsvtav1 / libaom-av1 / libx264 / libx265）验证流程；\n                 • 详细错误以上方完整日志为准。",
            );
        }
        guide
    }

    /// ffmpeg/ffprobe 缺失或路径失效引导（能力探测失败 / 启动进程失败）。
    #[must_use]
    pub fn ffmpeg_missing(detail: Option<&str>) -> Self {
        let mut message = String::from(
            "未找到可用的 ffmpeg / ffprobe，ffmpegfreeui-rs 暂时无法执行编码或媒体探测。\n\n\
             • Linux：用发行版包管理器安装 FFmpeg（Ubuntu/Debian：sudo apt install ffmpeg；\
             Fedora：sudo dnf install ffmpeg；Arch：sudo pacman -S ffmpeg）。\n\
             • macOS：安装 FFmpeg（如 brew install ffmpeg）。\n\
             • 或打开「设置 → 功能设定」页，在 ffmpeg 路径 / ffprobe 路径栏指定可执行文件的绝对路径。\n\n\
             队列任务失败时，可在队列页双击错误任务查看完整日志。",
        );
        if let Some(detail) = detail.map(str::trim).filter(|detail| !detail.is_empty()) {
            message.push_str("\n\n探测错误：");
            message.push_str(detail);
        }
        Self::new(
            ERROR_GUIDE_FFMPEG_MISSING_KEY,
            "未找到 ffmpeg / ffprobe",
            message,
        )
    }
}

/// 从 ffmpeg 日志提取「缺少解码器」的编码名。
///
/// 对应 FFmpeg 输出：`Decoding requested, but no decoder found for: hevc`。
/// 返回小写编码名（如 `hevc`）；日志不含该错误或编码名异常时返回 `None`。
fn missing_decoder_codec(log: &str) -> Option<String> {
    const MARKER: &str = "no decoder found for:";
    let lower = log.to_ascii_lowercase();
    let start = lower.find(MARKER)? + MARKER.len();
    let codec: String = log[start..]
        .trim_start()
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        .collect();
    if codec.is_empty() || codec.len() > 32 {
        None
    } else {
        Some(codec.to_ascii_lowercase())
    }
}

// ---------------------------------------------------------------------------
// 确认对话框
// ---------------------------------------------------------------------------

/// 确认对话框被确认后要执行的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    /// 退出程序（确认后立即保存队列/设置再关闭）。
    Quit,
    /// 队列保存失败后「仍要退出吗？」选择退出（跳过保存）。
    QuitIgnoreSaveError,
    /// 清理内存（释放纹理/字体缓存）。
    FreeMemory,
    /// 不做任何事（仅关闭对话框）。
    None,
}

/// 确认对话框内容（暗色卡片 + 遮罩，由 `app` 渲染）。
#[derive(Debug, Clone)]
pub struct ConfirmDialog {
    /// 标题。
    pub title: String,
    /// 正文（支持多行）。
    pub message: String,
    /// 确认按钮文字。
    pub confirm_text: String,
    /// 取消按钮文字。
    pub cancel_text: String,
    /// 是否为危险操作（确认按钮红色）。
    pub danger: bool,
    /// 确认后的动作。
    pub action: ConfirmAction,
}

impl ConfirmDialog {
    /// 新建确认对话框。
    #[must_use]
    pub fn new(
        title: impl Into<String>,
        message: impl Into<String>,
        action: ConfirmAction,
    ) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm_text: "确定".to_owned(),
            cancel_text: "取消".to_owned(),
            danger: false,
            action,
        }
    }
}

/// 信息模态框（单「确定」按钮；`-test` 的「哔哔」等非错误提示）。
///
/// 3FUI `功能/启动参数响应_v6.vb:43-44`：`MsgBox（"哔哔", MsgBoxStyle.Information）` 是阻塞式
/// 信息框，不是浮动通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageDialog {
    /// 标题（如产品名）。
    pub title: String,
    /// 正文（如「哔哔」）。
    pub message: String,
    /// 唯一「确定」按钮文字。
    pub confirm_text: String,
}

impl MessageDialog {
    /// 新建信息模态（标题 + 正文，按钮默认「确定」）。
    #[must_use]
    pub fn new(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm_text: "确定".to_owned(),
        }
    }
}

/// 错误模态框（Critical，单「确定」按钮；文案由调用方逐字传入）。
///
/// 用于 3FUI 等价 Critical 弹窗场景（如启动恢复队列失败：`界面 v6 主页面/FormMain_v6.vb:57-61`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorDialog {
    /// 标题（如「恢复失败」）。
    pub title: String,
    /// 正文（多行；如「恢复编码队列失败：{err}」）。
    pub message: String,
    /// 唯一「确定」按钮文字。
    pub confirm_text: String,
}

impl ErrorDialog {
    /// 新建错误模态（标题 + 正文，按钮默认「确定」）。
    #[must_use]
    pub fn new(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm_text: "确定".to_owned(),
        }
    }
}

// ---------------------------------------------------------------------------
// 后台 → UI 事件
// ---------------------------------------------------------------------------

/// 后台线程发回 UI 的事件。
#[derive(Debug, Clone)]
pub enum UiEvent {
    /// 通知 / 浮动提示。
    Notification {
        /// 等级。
        level: NotificationLevel,
        /// 文本。
        text: String,
        /// 触发控件矩形（ExFloatingTip 锚点；`None` = 无触发控件/应用级事件）。
        anchor: Option<egui::Rect>,
    },
    /// ffmpeg 能力探测完成（成功或失败）。
    Capabilities {
        /// 探测到的可执行文件路径（失败时为 `None`）。
        paths: Option<FfmpegPaths>,
        /// 能力结果（失败时为 `None`）。
        capabilities: Option<FfmpegCapabilities>,
        /// 失败原因（成功时为 `None`）。
        error: Option<String>,
    },
    /// 系统监控采样（标题栏 CPU/RAM/GPU、性能监控页）。
    SystemSample(SystemSample),
    /// 本进程性能采样（3FUI 标题栏用 MainAppUsageCounter 的进程级 CPU/RAM）；
    /// `None` = 当前平台无法采样（标题栏回退系统级）。
    ProcessSample(Option<ProcessSnapshot>),
}

/// 发送一条 UI 事件（接收端已关闭时静默丢弃，不 panic）。
pub fn send_ui_event(tx: &Sender<UiEvent>, event: UiEvent) {
    let _ = tx.send(event);
}

/// 创建 UI 事件通道。
#[must_use]
pub fn ui_event_channel() -> (Sender<UiEvent>, Receiver<UiEvent>) {
    mpsc::channel()
}

// ---------------------------------------------------------------------------
// 应用层(app bin crate)→ UI 事件桥
// ---------------------------------------------------------------------------
//
// `ui` crate 不能依赖 `app` crate（依赖方向 app → ui），因此 app 侧实现 `UiEventSink` 并在
// 启动 UI 前通过 [`install_ui_event_sink`] 注册；UI 每帧 [`ui_event_sink`] 轮询消费
// Notice / PanelPatch / StartupArgsReceived / ShutdownRequested。
// app 侧对应实现见 `crates/app/src/ui_event_sink.rs`(AppUiEventSink)。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use ffmpegfreeui_rs_core::preset::EditMethod;

/// 应用层通知等级（与 UI 通知等级一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiNoticeLevel {
    /// 普通信息。
    Info,
    /// 警告。
    Warning,
    /// 错误。
    Error,
}

/// 剪辑区间面板补丁（app 启动参数 → 参数面板）。
///
/// 字段与 `crates/app/src/cli.rs::PanelPatch` 镜像；app 侧适配时直接逐字段映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelPatch {
    /// 入点文本（3FUI 原样字符串）。
    pub in_point: Option<String>,
    /// 出点文本。
    pub out_point: Option<String>,
    /// 剪辑方法（有入/出点时为粗剪）。
    pub clip_edit_method: EditMethod,
}

/// app → UI 的桥事件（UI 关心的 `AppEvent` 子集）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppUiEvent {
    /// 通知 / 浮动提示。
    Notice {
        /// 通知等级。
        level: UiNoticeLevel,
        /// 通知文本。
        text: String,
    },
    /// 剪辑区间面板补丁（写入当前预设并切到参数面板）。
    PanelPatch(PanelPatch),
    /// 收到启动参数（UI 提示/可切到队列页）。
    StartupArgsReceived {
        /// 启动参数摘要。
        summary: String,
    },
    /// 后端请求退出（关闭窗口）。
    ShutdownRequested {
        /// 退出原因（可为空）。
        reason: String,
    },
    /// 展示阻塞式 Critical 错误模态（单「确定」；标题/正文由调用方逐字传入）。
    ShowErrorDialog {
        /// 标题（如「恢复失败」）。
        title: String,
        /// 正文（如「恢复编码队列失败：{err}」）。
        message: String,
    },
    /// 展示阻塞式信息模态（单「确定」；如 `-test` 的「哔哔」）。
    ShowInfoDialog {
        /// 标题（3FUI MsgBox 缺省标题为应用名）。
        title: String,
        /// 正文（如「哔哔」）。
        message: String,
    },
}

/// UI 事件 sink：app 侧实现，UI 每帧 `try_recv` 轮询（非阻塞）。
pub trait UiEventSink: Send + Sync {
    /// 取出一条事件；无事件返回 `None`。
    fn try_recv(&self) -> Option<AppUiEvent>;
}

static UI_EVENT_SINK: OnceLock<Arc<dyn UiEventSink>> = OnceLock::new();

/// 安装全局 UI 事件 sink（启动 UI 前调用，只能安装一次）。
///
/// 已安装时返回传入的 `Arc`（与 `pages::queue::install_bridge` 语义一致）。
pub fn install_ui_event_sink(sink: Arc<dyn UiEventSink>) -> Result<(), Arc<dyn UiEventSink>> {
    UI_EVENT_SINK.set(sink)
}

/// 当前全局 UI 事件 sink（未安装返回 `None`，UI 正常降级）。
#[must_use]
pub fn ui_event_sink() -> Option<Arc<dyn UiEventSink>> {
    UI_EVENT_SINK.get().cloned()
}

/// 内存队列版 sink（测试/无 app 环境使用；有界 256 条，超出丢最旧）。
#[derive(Debug, Default)]
pub struct MemoryUiEventSink {
    queue: Mutex<VecDeque<AppUiEvent>>,
}

impl MemoryUiEventSink {
    /// 新建空 sink。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一条事件。
    pub fn push(&self, event: AppUiEvent) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back(event);
            while queue.len() > 256 {
                queue.pop_front();
            }
        }
    }

    /// 当前积压数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.lock().map(|queue| queue.len()).unwrap_or(0)
    }

    /// 是否无积压。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl UiEventSink for MemoryUiEventSink {
    fn try_recv(&self) -> Option<AppUiEvent> {
        self.queue.lock().ok()?.pop_front()
    }
}

/// 轮询当前 sink 取出全部积压事件（UI 每帧调用；未安装时为空）。
#[must_use]
pub fn drain_ui_events() -> Vec<AppUiEvent> {
    let Some(sink) = ui_event_sink() else {
        return Vec::new();
    };
    let mut events = Vec::new();
    while let Some(event) = sink.try_recv() {
        events.push(event);
        if events.len() >= 256 {
            break;
        }
    }
    events
}

// ---------------------------------------------------------------------------
// UI → 应用层命令
// ---------------------------------------------------------------------------

/// UI 页面发往应用层的命令。
///
/// 页面只发语义化命令，不直接起进程/线程；`app::FfmpegFreeuiRsApp` 每帧统一消费。
#[derive(Debug, Clone, PartialEq)]
pub enum UiCommand {
    /// 重新探测 ffmpeg（能力/版本/编码器/过滤器）。
    RecheckFfmpeg,
    /// 发送一条通知（页面无 `AppState` 可变引用时使用）。
    Notify {
        /// 等级。
        level: NotificationLevel,
        /// 文本。
        text: String,
        /// 触发控件矩形（ExFloatingTip 锚点；`None` = 无触发控件/应用级事件）。
        anchor: Option<egui::Rect>,
    },
    /// 保存设置（应用层原子写入 Settings.json）。
    SaveSettings,
}

impl UiCommand {
    /// 便捷构造：普通通知。
    #[must_use]
    pub fn notify(text: impl Into<String>) -> Self {
        UiCommand::Notify {
            level: NotificationLevel::Info,
            text: text.into(),
            anchor: None,
        }
    }

    /// 便捷构造：错误通知。
    #[must_use]
    pub fn error(text: impl Into<String>) -> Self {
        UiCommand::Notify {
            level: NotificationLevel::Error,
            text: text.into(),
            anchor: None,
        }
    }

    /// 便捷构造：带触发控件锚点的通知（UI 按钮触发时传按钮矩形）。
    #[must_use]
    pub fn notify_with_anchor(
        level: NotificationLevel,
        anchor: egui::Rect,
        text: impl Into<String>,
    ) -> Self {
        UiCommand::Notify {
            level,
            text: text.into(),
            anchor: Some(anchor),
        }
    }

    /// 给通知补锚点（其它变体原样返回）。
    #[must_use]
    pub fn with_anchor(mut self, rect: egui::Rect) -> Self {
        if let UiCommand::Notify { anchor, .. } = &mut self {
            *anchor = Some(rect);
        }
        self
    }
}

/// 创建 UI 命令通道。
#[must_use]
pub fn ui_command_channel() -> (Sender<UiCommand>, Receiver<UiCommand>) {
    mpsc::channel()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_expires_and_fades() {
        let notification =
            Notification::new(NotificationLevel::Info, "测试").with_ttl(Duration::from_millis(50));
        assert!(!notification.expired());
        assert!(notification.opacity() > 0.0);
        std::thread::sleep(Duration::from_millis(80));
        assert!(notification.expired());
        assert_eq!(notification.opacity(), 0.0);
    }

    #[test]
    fn notification_level_colors_follow_theme() {
        let theme = Theme::dark();
        assert_eq!(NotificationLevel::Error.color(&theme), theme.error);
        assert_eq!(NotificationLevel::Success.color(&theme), theme.success);
        assert_eq!(NotificationLevel::Warning.color(&theme), theme.warning);
        assert_eq!(NotificationLevel::Info.color(&theme), theme.text);
    }

    #[test]
    fn ui_event_channel_roundtrip() {
        let (tx, rx) = ui_event_channel();
        send_ui_event(
            &tx,
            UiEvent::Notification {
                level: NotificationLevel::Success,
                text: "完成".to_owned(),
                anchor: Some(egui::Rect::from_min_size(
                    egui::pos2(1.0, 2.0),
                    egui::vec2(30.0, 20.0),
                )),
            },
        );
        match rx.try_recv() {
            Ok(UiEvent::Notification {
                level,
                text,
                anchor,
            }) => {
                assert_eq!(level, NotificationLevel::Success);
                assert_eq!(text, "完成");
                assert_eq!(
                    anchor,
                    Some(egui::Rect::from_min_size(
                        egui::pos2(1.0, 2.0),
                        egui::vec2(30.0, 20.0)
                    ))
                );
            }
            other => panic!("收到意外事件：{other:?}"),
        }
    }

    #[test]
    fn confirm_dialog_defaults() {
        let dialog = ConfirmDialog::new("标题", "正文", ConfirmAction::Quit);
        assert_eq!(dialog.confirm_text, "确定");
        assert_eq!(dialog.cancel_text, "取消");
        assert!(!dialog.danger);
        assert_eq!(dialog.action, ConfirmAction::Quit);
    }

    #[test]
    fn memory_ui_event_sink_roundtrip_and_bound() {
        let sink = MemoryUiEventSink::new();
        assert!(sink.is_empty());
        sink.push(AppUiEvent::Notice {
            level: UiNoticeLevel::Error,
            text: "失败".to_owned(),
        });
        assert_eq!(sink.len(), 1);
        match sink.try_recv() {
            Some(AppUiEvent::Notice { level, text }) => {
                assert_eq!(level, UiNoticeLevel::Error);
                assert_eq!(text, "失败");
            }
            other => panic!("意外事件：{other:?}"),
        }
        assert!(sink.try_recv().is_none());
        for index in 0..300 {
            sink.push(AppUiEvent::StartupArgsReceived {
                summary: format!("#{index}"),
            });
        }
        assert_eq!(sink.len(), 256, "sink 有界");
    }

    #[test]
    fn panel_patch_constructs_and_maps() {
        let patch = PanelPatch {
            in_point: Some("00:00:10.000".to_owned()),
            out_point: None,
            clip_edit_method: ffmpegfreeui_rs_core::preset::EditMethod::Rough,
        };
        assert_eq!(patch.in_point.as_deref(), Some("00:00:10.000"));
        assert_eq!(
            patch.clip_edit_method,
            ffmpegfreeui_rs_core::preset::EditMethod::Rough
        );
    }

    #[test]
    fn queue_task_failure_guide_adds_hardware_hint_only_when_relevant() {
        let generic = ErrorGuide::queue_task_failed_with_log("任务", Some("普通错误：文件不存在"));
        assert!(!generic.message.contains("硬件编码/解码器初始化失败"));
        assert!(!generic.message.contains("缺少"));
        let qsv = ErrorGuide::queue_task_failed_with_log(
            "任务",
            Some("Failed to create a VAAPI device.\nError while opening encoder"),
        );
        assert!(qsv.message.contains("硬件编码/解码器初始化失败"));
        assert!(qsv.message.contains("libsvtav1"));
        // 日志里出现编码器名(av1_qsv)不等于硬件初始化失败，不能误导用户去查驱动。
        let encoder_name_only = ErrorGuide::queue_task_failed_with_log(
            "任务",
            Some("-c:v:0 av1_qsv -global_quality:v:0 25\nInvalid argument"),
        );
        assert!(
            !encoder_name_only
                .message
                .contains("硬件编码/解码器初始化失败")
        );
    }

    #[test]
    fn queue_task_failure_guide_explains_missing_decoder() {
        let hevc = ErrorGuide::queue_task_failed_with_log(
            "任务",
            Some(
                "[vist#0:1/hevc] Decoding requested, but no decoder found for: hevc\n\
                  Error opening output files: Invalid argument",
            ),
        );
        assert!(hevc.message.contains("缺少 `hevc` 解码器"));
        assert!(hevc.message.contains("ffmpeg-free"));
        assert!(!hevc.message.contains("硬件编码/解码器初始化失败"));
        assert!(!hevc.message.contains("/dev/dri"));
        // 大小写/标点不影响编码名提取。
        assert_eq!(
            missing_decoder_codec("DECODING REQUESTED, BUT NO DECODER FOUND FOR: HEVC.").as_deref(),
            Some("hevc")
        );
        assert_eq!(missing_decoder_codec("普通错误"), None);
    }

    #[test]
    fn ui_command_constructors() {
        assert_eq!(
            UiCommand::notify("你好"),
            UiCommand::Notify {
                level: NotificationLevel::Info,
                text: "你好".to_owned(),
                anchor: None,
            }
        );
        assert_eq!(
            UiCommand::error("失败"),
            UiCommand::Notify {
                level: NotificationLevel::Error,
                text: "失败".to_owned(),
                anchor: None,
            }
        );
    }

    #[test]
    fn notify_command_carries_optional_trigger_anchor() {
        let rect = egui::Rect::from_min_size(egui::pos2(3.0, 4.0), egui::vec2(40.0, 30.0));
        match UiCommand::notify("普通") {
            UiCommand::Notify { anchor, .. } => assert_eq!(anchor, None),
            other => panic!("意外命令：{other:?}"),
        }
        match UiCommand::notify_with_anchor(NotificationLevel::Warning, rect, "锚定") {
            UiCommand::Notify { anchor, level, .. } => {
                assert_eq!(anchor, Some(rect));
                assert_eq!(level, NotificationLevel::Warning);
            }
            other => panic!("意外命令：{other:?}"),
        }
        // with_anchor：给已有通知补锚点，其它变体原样返回。
        match UiCommand::error("失败").with_anchor(rect) {
            UiCommand::Notify { anchor, .. } => assert_eq!(anchor, Some(rect)),
            other => panic!("意外命令：{other:?}"),
        }
        assert_eq!(
            UiCommand::RecheckFfmpeg.with_anchor(rect),
            UiCommand::RecheckFfmpeg
        );
    }
}
