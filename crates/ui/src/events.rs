//! UI 事件与命令：后台线程 → UI([`UiEvent`])、UI 页面 → 应用层([`UiCommand`])。
//!
//! 线程模型：
//! - 后台线程（ffmpeg 探测、系统监控、后续队列引擎/ffprobe）通过 `std::sync::mpsc`
//!   发送 [`UiEvent`]，UI 每帧 `try_recv` 后写入 [`crate::state::AppState`]；
//! - UI 页面不直接做耗时操作，只向 [`UiCommand`] 通道发命令，由 `app::FfmpegFreeuiRsApp` 消费。
//!
//! 队列、播放器与设置命令由应用层按副作用分别桥接。

use crate::time::Duration;
use std::sync::mpsc::{self, Receiver, Sender};

use crate::time::Instant;

use eframe::egui;

use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths};
use ffmpegfreeui_rs_platform::ffmpeg_versions::FfmpegVersionEntry;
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
/// 编码队列自恢复机制启动说明的持久化 key（「不再提示」写入 `suppressed_notices`）。
pub const QUEUE_SELF_RECOVERY_NOTICE_KEY: &str = "notice.queue.self_recovery";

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

/// 报错新手引导（模态；说明失败原因/处理建议、去哪看完整日志或去哪管理 FFmpeg 版本）。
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

    /// 队列任务失败引导（FFmpeg 阶段非零退出）：退出码标题 + 处理建议 + 日志入口指引。
    ///
    /// `exit_code_text` 为退出码文本；`None`/空白时标题显示「未知」。`advice` 为诊断规则
    /// 重写建议或未知建议；关键日志原文不放入弹窗（只在任务日志窗口可见）。
    #[must_use]
    pub fn queue_task_failed(exit_code_text: Option<&str>, advice: &str) -> Self {
        let code = exit_code_text
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .unwrap_or("未知");
        Self::new(
            ERROR_GUIDE_QUEUE_TASK_FAILED_KEY,
            format!("编码失败（退出码 {code}）"),
            format!(
                "{}\n\n双击队列中失败的任务，或右键打开任务日志，可查看完整输出。",
                advice.trim()
            ),
        )
    }

    /// ffmpeg/ffprobe 缺失或路径失效引导（能力探测失败 / 启动进程失败）。
    #[must_use]
    pub fn ffmpeg_missing(detail: Option<&str>) -> Self {
        let mut message = String::from(
            "未找到可用的 ffmpeg / ffprobe，ffmpegfreeui-rs 暂时无法执行编码或媒体探测。\n\n\
             • Linux：用发行版包管理器安装 FFmpeg（Ubuntu/Debian：sudo apt install ffmpeg；\
             Fedora：sudo dnf install ffmpeg；Arch：sudo pacman -S ffmpeg）。\n\
             • macOS：安装 FFmpeg（如 brew install ffmpeg）。\n\
             • 打开「设置 → FFmpeg 版本管理」，为需要执行的功能（「主要编码任务」「媒体信息」「调试播放器」「合并」「混流」「抽流」「质量评测」「比特率可视化」）指定包含所需组件的 FFmpeg 目录/版本；未指定功能的版本时，先回退到「主要编码任务」，再回退到系统自动查找。\n\n\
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
    /// 编码队列自恢复启动说明选择「不再提示」（写入 `suppressed_notices` 并立即保存）。
    SuppressQueueSelfRecoveryNotice,
    /// 不做任何事（仅关闭对话框）。
    None,
}

impl ConfirmAction {
    /// 是否为桌面退出/停服生命周期动作。
    ///
    /// 浏览器壳（wasm）不得构造或渲染这类确认：Web 没有退出程序/停止服务的概念，
    /// 服务生命周期归容器/编排器；登出只结束浏览器会话。
    #[must_use]
    pub fn is_quit(self) -> bool {
        matches!(self, Self::Quit | Self::QuitIgnoreSaveError)
    }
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
/// 用于 3FUI 等价 Critical 弹窗场景（如启动恢复队列失败：标题「编码队列自恢复」，
/// 3FUI 6.6.11 `FormMain_v6.vb:89-91`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorDialog {
    /// 标题（如「编码队列自恢复」）。
    pub title: String,
    /// 正文（多行；如「恢复编码队列失败：{err}」）。
    pub message: String,
    /// 唯一「确定」按钮文字。
    pub confirm_text: String,
    /// 关联任务 id（仅任务失败弹窗）：`Some` 时额外提供「查看日志」动作。
    pub task_id: Option<String>,
}

impl ErrorDialog {
    /// 新建错误模态（标题 + 正文，按钮默认「确定」）。
    #[must_use]
    pub fn new(title: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm_text: "确定".to_owned(),
            task_id: None,
        }
    }

    /// 关联失败任务 id：错误模态额外显示「查看日志」动作（点击后打开该任务日志）。
    #[must_use]
    pub fn with_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = Some(task_id.into());
        self
    }
}

// ---------------------------------------------------------------------------
// 后台 → UI 事件
// ---------------------------------------------------------------------------

/// FFmpeg 版本后台扫描结果（[`UiCommand::ScanFfmpegVersions`] 的异步回复）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FfmpegVersionScanResult {
    /// 扫描成功：全部候选目录条目（已按分组/自定义顺序排序）。
    Entries(Vec<FfmpegVersionEntry>),
    /// 扫描被取消（离开页面/重启扫描）；调用方静默丢弃。
    Cancelled,
    /// 扫描失败（工作线程创建失败等）；调用方显示错误。
    Failed(String),
}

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
    /// FFmpeg 版本扫描完成（按代次区分过期结果）。
    FfmpegVersionScan {
        /// 发起扫描时的页面代次。
        generation: u64,
        /// 扫描结果。
        result: FfmpegVersionScanResult,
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

/// 批量添加任务的来源（准备文件页 / 队列页/拖放）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueueBatchOrigin {
    /// 准备文件页「加入编码队列」（需要先做缺失检查；成功后清表并切到队列页）。
    Prepare,
    /// 队列页添加/拖放（不做缺失检查）。
    Queue,
}

/// 批量添加任务的结果（与上游 `添加来自参数面板的文件` 结果语义一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueBatchAddOutcome {
    /// 已加入队列的任务数量（`0` = 空批/目录内无文件，不发布）。
    Added {
        /// 任务数量。
        count: usize,
    },
    /// 准备来源检查到的第一个缺失文件（目录也视为不在原位置的文件）。
    MissingFile {
        /// 缺失路径。
        path: String,
    },
    /// 失败原因（预设无效/输出后缀缺失/worker/队列已关闭等）。
    Failed {
        /// 原因文本。
        message: String,
    },
    /// 前置校验拒绝（如分段冲突）：UI 仅展示一次阻塞式错误模态，不额外通知。
    Rejected {
        /// 模态标题（如「无法分段编码」）。
        title: String,
        /// 模态正文（冲突语义）。
        message: String,
    },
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
        /// 关联任务 id（任务失败弹窗）：`Some` 时提供「查看日志」动作。
        task_id: Option<String>,
    },
    /// 展示阻塞式信息模态（单「确定」；如 `-test` 的「哔哔」）。
    ShowInfoDialog {
        /// 标题（3FUI MsgBox 缺省标题为应用名）。
        title: String,
        /// 正文（如「哔哔」）。
        message: String,
    },
    /// 批量添加任务完成（由桥的批量 worker 经 UI 事件 sink 推送）。
    ///
    /// `request_id` 用于匹配 UI 侧 pending 请求；`origin` 决定成功/缺失/失败后的
    /// 用户可见行为（准备页清表切页、保持列表、提示等由页面消费）。
    QueueBatchAddFinished {
        /// 请求编号（桥生成或 UI 传入）。
        request_id: u64,
        /// 请求来源。
        origin: QueueBatchOrigin,
        /// 结果。
        outcome: QueueBatchAddOutcome,
    },
}

/// 待处理的「打开任务日志」请求（错误弹窗「查看日志」→ 队列页日志窗口）。
static OPEN_TASK_LOG_REQUEST: Mutex<Option<String>> = Mutex::new(None);

/// 请求队列页打开指定任务的日志窗口（由错误弹窗「查看日志」动作触发）。
///
/// 队列页下一帧消费该请求：选中该任务并打开/激活其日志 Tab。
pub fn request_open_task_log(task_id: impl Into<String>) {
    *OPEN_TASK_LOG_REQUEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(task_id.into());
}

/// 取走待处理的打开任务日志请求（一次性；无请求为 `None`）。
#[must_use]
pub fn take_open_task_log() -> Option<String> {
    OPEN_TASK_LOG_REQUEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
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
    /// 后台扫描 FFmpeg 版本（版本管理页进入/添加/移除/排序时触发）。
    ScanFfmpegVersions {
        /// 发起扫描时的页面代次。
        generation: u64,
    },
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
    /// 立即把当前自恢复开关下发给队列引擎（不等设置写盘：写盘失败时内存/运行时开关也已生效）。
    ApplyQueueSelfRecovery,
}

/// 浏览器壳把 `UiCommand` 映射到的 FFmpeg 后端命令。
///
/// 原生 `app.rs` 直接处理 `UiCommand::{RecheckFfmpeg,ScanFfmpegVersions}`（本地探测/扫描
/// 线程）；wasm 壳通过本映射委托 `FfmpegBackend`（服务端 `/ffmpeg`、`/ffmpeg/scan`、
/// `/ffmpeg/capabilities`），不启动本地进程/线程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FfmpegCommand {
    /// 重新读取 `/ffmpeg` 状态并探测能力（`UiCommand::RecheckFfmpeg`）。
    Recheck,
    /// 扫描指定代次（`UiCommand::ScanFfmpegVersions`）。
    Scan {
        /// 发起扫描时的页面代次。
        generation: u64,
    },
}

/// 从 `UiCommand` 提取 FFmpeg 后端命令；其它命令返回 `None`。
#[must_use]
pub fn ffmpeg_command(command: &UiCommand) -> Option<FfmpegCommand> {
    match command {
        UiCommand::RecheckFfmpeg => Some(FfmpegCommand::Recheck),
        UiCommand::ScanFfmpegVersions { generation } => Some(FfmpegCommand::Scan {
            generation: *generation,
        }),
        _ => None,
    }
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

    /// 批量结果事件类型经 UI sink 往返（app 批量 worker → UI 线程）。
    #[test]
    fn queue_batch_add_finished_event_roundtrip() {
        let sink = MemoryUiEventSink::new();
        for (request_id, origin, outcome) in [
            (
                1,
                QueueBatchOrigin::Prepare,
                QueueBatchAddOutcome::Added { count: 3 },
            ),
            (
                2,
                QueueBatchOrigin::Prepare,
                QueueBatchAddOutcome::MissingFile {
                    path: "/videos/缺失.mp4".to_owned(),
                },
            ),
            (
                3,
                QueueBatchOrigin::Queue,
                QueueBatchAddOutcome::Failed {
                    message: "预设数据无效".to_owned(),
                },
            ),
        ] {
            sink.push(AppUiEvent::QueueBatchAddFinished {
                request_id,
                origin,
                outcome,
            });
        }
        assert_eq!(sink.len(), 3);
        assert_eq!(
            sink.try_recv(),
            Some(AppUiEvent::QueueBatchAddFinished {
                request_id: 1,
                origin: QueueBatchOrigin::Prepare,
                outcome: QueueBatchAddOutcome::Added { count: 3 },
            })
        );
        assert_eq!(
            sink.try_recv(),
            Some(AppUiEvent::QueueBatchAddFinished {
                request_id: 2,
                origin: QueueBatchOrigin::Prepare,
                outcome: QueueBatchAddOutcome::MissingFile {
                    path: "/videos/缺失.mp4".to_owned(),
                },
            })
        );
        match sink.try_recv() {
            Some(AppUiEvent::QueueBatchAddFinished {
                request_id: 3,
                origin: QueueBatchOrigin::Queue,
                outcome: QueueBatchAddOutcome::Failed { message },
            }) => assert_eq!(message, "预设数据无效"),
            other => panic!("意外批量结果事件：{other:?}"),
        }
        assert!(sink.try_recv().is_none());
    }

    #[test]
    fn queue_batch_add_rejected_event_roundtrip() {
        let sink = MemoryUiEventSink::new();
        sink.push(AppUiEvent::QueueBatchAddFinished {
            request_id: 4,
            origin: QueueBatchOrigin::Prepare,
            outcome: QueueBatchAddOutcome::Rejected {
                title: "无法分段编码".to_owned(),
                message: "分段编码不能同时设置剪辑区间。".to_owned(),
            },
        });
        match sink.try_recv() {
            Some(AppUiEvent::QueueBatchAddFinished {
                request_id: 4,
                origin: QueueBatchOrigin::Prepare,
                outcome: QueueBatchAddOutcome::Rejected { title, message },
            }) => {
                assert_eq!(title, "无法分段编码");
                assert_eq!(message, "分段编码不能同时设置剪辑区间。");
            }
            other => panic!("意外批量拒绝事件：{other:?}"),
        }
        assert!(sink.try_recv().is_none());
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
    fn queue_task_failed_guide_title_and_body() {
        let advice = "请检查输入文件是否存在、路径是否正确，并确认文件没有被其它程序占用。";
        let guide = ErrorGuide::queue_task_failed(Some("1"), advice);
        assert_eq!(guide.key, ERROR_GUIDE_QUEUE_TASK_FAILED_KEY);
        assert_eq!(guide.title, "编码失败（退出码 1）");
        assert_eq!(
            guide.message,
            format!("{advice}\n\n双击队列中失败的任务，或右键打开任务日志，可查看完整输出。")
        );
        // 标题不写任务名、不含旧硬件/解码器启发式或安装说明。
        assert!(!guide.title.contains("任务"));
        assert!(!guide.message.contains("硬件编码"));
        assert!(!guide.message.contains("缺少"));
        assert!(!guide.message.contains("FFmpeg 版本管理"));
        assert!(!guide.message.contains("sudo apt"));

        // 退出码未知/空白时标题显示「未知」。
        for code_text in [None, Some(""), Some("   ")] {
            let unknown = ErrorGuide::queue_task_failed(code_text, advice);
            assert_eq!(unknown.key, ERROR_GUIDE_QUEUE_TASK_FAILED_KEY);
            assert_eq!(unknown.title, "编码失败（退出码 未知）");
        }
        // 任意数字退出码按原样显示。
        let code = ErrorGuide::queue_task_failed(Some("137"), advice);
        assert_eq!(code.title, "编码失败（退出码 137）");
    }

    #[test]
    fn snooze_choice_keys_unchanged() {
        // 旧用户已写入的免打扰 key/四按钮标签保持兼容，不因弹窗升级重新打扰。
        assert_eq!(
            ERROR_GUIDE_QUEUE_TASK_FAILED_KEY,
            "notice.queue.task_failed"
        );
        assert_eq!(ERROR_GUIDE_FFMPEG_MISSING_KEY, "notice.ffmpeg.missing");
        assert_eq!(NoticeSnoozeChoice::Close.label(), "关闭");
        assert_eq!(NoticeSnoozeChoice::Today.label(), "今日不再提示");
        assert_eq!(NoticeSnoozeChoice::ThisMonth.label(), "本月不再提示");
        assert_eq!(NoticeSnoozeChoice::Forever.label(), "永久不再提示");
        assert_eq!(
            ErrorGuide::queue_task_failed(Some("1"), "建议").key,
            "notice.queue.task_failed"
        );
        assert_eq!(
            ErrorGuide::ffmpeg_missing(None).key,
            "notice.ffmpeg.missing"
        );
    }

    #[test]
    fn ffmpeg_missing_mentions_version_manager() {
        let detail = "未找到可执行文件 ffmpeg";
        let guide = ErrorGuide::ffmpeg_missing(Some(detail));
        assert_eq!(guide.key, ERROR_GUIDE_FFMPEG_MISSING_KEY);
        assert_eq!(guide.title, "未找到 ffmpeg / ffprobe");
        assert!(guide.message.contains("设置 → FFmpeg 版本管理"));
        assert!(guide.message.contains(&format!("探测错误：{detail}")));
        for feature in [
            "主要编码任务",
            "媒体信息",
            "调试播放器",
            "合并",
            "混流",
            "抽流",
            "质量评测",
            "比特率可视化",
        ] {
            assert!(
                guide.message.contains(feature),
                "缺失引导应列出功能「{feature}」：{}",
                guide.message
            );
        }
        assert!(
            guide
                .message
                .contains("先回退到「主要编码任务」，再回退到系统自动查找")
        );
        assert!(guide.message.contains("双击错误任务查看完整日志"));
        // 已移除的旧路径/工作目录设置不得再出现在引导中。
        for old in ["功能设定", "ffmpeg 路径", "ffprobe 路径", "工作目录"] {
            assert!(
                !guide.message.contains(old),
                "缺失引导不应再引用旧设置「{old}」：{}",
                guide.message
            );
        }
        // 空白/缺失 detail 不追加「探测错误：」段。
        assert!(
            !ErrorGuide::ffmpeg_missing(None)
                .message
                .contains("探测错误：")
        );
        assert!(
            !ErrorGuide::ffmpeg_missing(Some("   "))
                .message
                .contains("探测错误：")
        );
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
