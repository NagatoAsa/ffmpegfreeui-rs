//! UI 应用入口与主窗口外壳。
//!
//! 组成：
//! - 窗口引导：默认自绘标题栏（Wayland / X11 一致；可在设置或
//!   `FFMPEGFREEUI_RS_WINDOW_CHROME` 中显式选择系统标题栏）、中文字体、主题、后台 ffmpeg 探测/系统监控线程；
//! - 主窗口外壳：程序化背景 → 自绘标题栏（图标/标题/CPU-RAM-GPU/窗口按钮/拖动/双击最大化）
//!   系统标题栏模式（可选，无额外状态条）→ 左侧一级导航（分组/分隔线/搜索过滤/选中条）
//!   → 内容区（页面路由）；
//! - 浮层：通知/浮动提示、确认模态、拖放提示；
//! - 截图模式：`--screenshot` 渲染稳定后 `request_screenshot` 保存 PNG 并退出。
//!
//! 对外接口保持不变：`ui::run_app(data_dir, screenshot)` / `ui::run_app_with_page(...)`。

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use eframe::egui;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::settings::{
    DataPaths, NoticeSnoozeSpan, SystemStateWhileRunning, WindowChromeMode,
};
// Linux 后端枚举只在 Linux 上使用（非 Linux 不参与后端探测）。
#[cfg(target_os = "linux")]
use ffmpegfreeui_rs_core::settings::LinuxBackend;
use ffmpegfreeui_rs_platform::ffmpeg;
use ffmpegfreeui_rs_platform::input::WheelScrollLines;
use ffmpegfreeui_rs_platform::monitor::{GpuSnapshot, Monitor};
use ffmpegfreeui_rs_platform::power::{self, PowerMode};
#[cfg(target_os = "linux")]
use ffmpegfreeui_rs_platform::window_env::LinuxWindowBackend;
use ffmpegfreeui_rs_platform::window_env::{PreparedWindowBackend, prepare_window_backend};

use crate::background::Background;
use crate::events::{
    self, ConfirmAction, FfmpegVersionScanResult, QueueBatchAddOutcome, QueueBatchOrigin,
    UiCommand, UiEvent,
};
use crate::pages::queue::{QueueFailureUi, QueueTaskState, QueueTaskUi};
use crate::screenshot::ScreenshotHarness;
use crate::state::{AppState, NavEntry, PlatformBackend, PreparedFile, SettingsPage};
use crate::ui_layout::{self, WindowLayout};
use crate::widgets;
use crate::window_scale::{
    self, ScaleAction, ScaleRequest, ViewportMetrics, WindowMode, WindowScale,
};

/// 窗口边框模式环境变量（`auto` / `custom` / `system`，优先于设置）。
const WINDOW_CHROME_ENV: &str = "FFMPEGFREEUI_RS_WINDOW_CHROME";
/// ThisIsYourWindow `CaptionPadding=5`。
const CAPTION_PADDING: f32 = 5.0;
/// `IconSize=24` / `IconPadding=4,0,0,0`。
const CAPTION_ICON_SIZE: f32 = 24.0;
const CAPTION_ICON_PADDING_LEFT: f32 = 4.0;
/// `ButtonWidth=35` / `ButtonCornerRadius=5`。
const CAPTION_BUTTON_WIDTH: f32 = 35.0;
/// 按钮符号约 10px、线宽 2。
const CAPTION_GLYPH_HALF: f32 = 5.0;
const CAPTION_GLYPH_STROKE: f32 = 2.0;

/// 启动 UI：创建主窗口；`screenshot` 非空时渲染若干帧后自动截图、保存 PNG 并退出。
pub fn run_app(data_dir: PathBuf, screenshot: Option<PathBuf>) -> eframe::Result<()> {
    run_app_with_options(data_dir, screenshot, None, false)
}

/// 启动 UI（可指定初始页面 id，例如 `start` / `queue` / `preset-panel/output`，供 `--page` 使用）。
pub fn run_app_with_page(
    data_dir: PathBuf,
    screenshot: Option<PathBuf>,
    page: Option<String>,
) -> eframe::Result<()> {
    run_app_with_options(data_dir, screenshot, page, false)
}

/// 启动 UI（带 3FUI `fullscreen` 启动参数）。
///
/// `fullscreen` = 3FUI `ApplicationEvents.vb:52-55` 的 `FormBorderStyle.None` +
/// `WindowState.Maximized`（无边框最大化，不是独占全屏）；截图模式优先（保持窗口尺寸可控）。
pub fn run_app_with_options(
    data_dir: PathBuf,
    screenshot: Option<PathBuf>,
    page: Option<String>,
    fullscreen: bool,
) -> eframe::Result<()> {
    let configured_backend = DataPaths::from_root(data_dir.clone())
        .load_or_default()
        .ui
        .linux_backend;
    let prepared_window_backend = prepare_window_backend(configured_backend);
    run_app_with_prepared_options(
        data_dir,
        screenshot,
        page,
        fullscreen,
        prepared_window_backend,
    )
}

/// 启动 UI（使用进程主线程在任何线程创建前已解析并准备好的窗口后端选择）。
///
/// `prepared_window_backend` 由 [`prepare_window_backend`] 在进程启动早期生成；
/// 本函数只消费结果，不修改进程环境；Linux 的 X11 强制通过 eframe/winit 的
/// `event_loop_builder` 调用 `with_x11()` 完成。
pub fn run_app_with_prepared_options(
    data_dir: PathBuf,
    screenshot: Option<PathBuf>,
    page: Option<String>,
    fullscreen: bool,
    prepared_window_backend: PreparedWindowBackend,
) -> eframe::Result<()> {
    // 截图模式用更高的窗口，确保整页内容一次截全；普通运行按逻辑工作区 1184×661。
    let screenshot_mode = screenshot.is_some();
    let paths = DataPaths::from_root(data_dir.clone());
    let startup_settings = paths.load_or_default();
    // 窗口布局在构造 NativeOptions 前读取：启动缩放与保存布局一起决定初始/最小尺寸
    // （窗口在 creator 设置 zoom 之前创建，必须预乘启动缩放，见 window_scale::startup_plan）。
    let startup_layout = ui_layout::load(&data_dir);
    let startup_plan =
        WindowScale::startup_plan(startup_layout, startup_settings.ui.scale, screenshot_mode);
    let (inner_size, min_inner_size) = if screenshot_mode {
        // 调试/验收：允许缩小截图窗口，检查小窗口布局是否溢出；截图模式不预乘、不接管窗口。
        let screenshot_size = std::env::var("FFMPEGFREEUI_RS_SCREENSHOT_SIZE")
            .ok()
            .and_then(|value| {
                let (width, height) = value.split_once('x')?;
                Some([
                    width.trim().parse::<f32>().ok()?,
                    height.trim().parse::<f32>().ok()?,
                ])
            })
            .unwrap_or([1280.0, 960.0]);
        (
            egui::vec2(screenshot_size[0], screenshot_size[1]),
            window_scale::MIN_WORKSPACE,
        )
    } else {
        (
            startup_plan.builder_inner_size(),
            startup_plan.builder_min_size(),
        )
    };
    // Linux 后端决定已由 `prepare_window_backend` 在启动早期完成（只读环境，不改进程环境）；
    // 这里只消费结果并保留原有诊断日志。非 Linux 平台不涉及后端探测，启动日志继续使用
    // 各自平台标签，避免 Windows/macOS 谎报「X11/XWayland」。
    #[cfg(target_os = "linux")]
    let LinuxWindowBackend {
        backend_override,
        requested: requested_backend,
        use_x11,
        force_x11,
        wayland,
    } = prepared_window_backend.linux;
    #[cfg(target_os = "linux")]
    if requested_backend == LinuxBackend::X11 && !use_x11 {
        eprintln!(
            "[ffmpegfreeui-rs][警告] 已选择 X11 后端，但当前会话没有 DISPLAY（XWayland），\
             回退到 Wayland 原生后端"
        );
    }
    #[cfg(not(target_os = "linux"))]
    let wayland = {
        let _ = prepared_window_backend;
        false
    };
    // 拖放能力提示（UI 用）：非 Linux 平台没有 X11/Wayland，固定走「支持拖放」分支。
    // 这里保留 `PlatformBackend::X11` 只作为「拖放可用」的既有语义，不再进入启动日志。
    let platform_backend = if wayland {
        PlatformBackend::Wayland
    } else {
        PlatformBackend::X11
    };
    let env_override = std::env::var(WINDOW_CHROME_ENV).ok();
    let system_chrome = resolve_window_chrome(
        startup_settings.ui.window_chrome,
        wayland,
        env_override.as_deref(),
    );
    eprintln!(
        "[ffmpegfreeui-rs] 窗口边框：{}（{}，设置={:?}{}）",
        if system_chrome {
            "系统标题栏"
        } else {
            "自绘标题栏"
        },
        platform_backend_label(wayland),
        startup_settings.ui.window_chrome,
        env_override
            .as_deref()
            .map(|value| format!("，环境变量={value}"))
            .unwrap_or_default(),
    );
    // Linux：把 `FFMPEGFREEUI_RS_BACKEND` 的实际取值回显到日志（诊断需要；不影响 Windows 行）。
    #[cfg(target_os = "linux")]
    if let Some(value) = backend_override.as_deref() {
        eprintln!("[ffmpegfreeui-rs] 后端覆盖：FFMPEGFREEUI_RS_BACKEND={value}");
    }
    #[cfg(target_os = "linux")]
    if requested_backend == LinuxBackend::X11 && !use_x11 {
        eprintln!("[ffmpegfreeui-rs] 后端回退：Wayland 原生（设置/环境变量请求 X11 但无 DISPLAY）");
    }

    let window_title = if system_chrome {
        // 系统标题栏模式：标题只保留应用名，避免系统标题过长被截断。
        ffmpegfreeui_rs_core::PRODUCT_NAME.to_owned()
    } else {
        format!(
            "{}  |  {}",
            ffmpegfreeui_rs_core::PRODUCT_NAME,
            crate::PRODUCT_SUBTITLE
        )
    };
    let launch = window_launch_mode(system_chrome, screenshot_mode, fullscreen);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // 普通运行：逻辑工作区/最小逻辑工作区已按启动缩放预乘（creator 设 zoom 后逻辑区
            // 仍为 1184×661）；截图模式保持既有物理窗口尺寸与最小尺寸语义。
            .with_inner_size(inner_size)
            .with_min_inner_size(min_inner_size)
            // Wayland 默认交给 KWin 等服务端装饰；X11 / 自绘模式去掉系统装饰。
            .with_decorations(launch.decorations)
            .with_maximized(launch.maximized)
            .with_resizable(true)
            .with_title(window_title)
            .with_app_id("ffmpegfreeui-rs"),
        // 3FUI `StartPosition=CenterScreen`：eframe 原生居中，避免首帧手算位置跳动/多显示器越界。
        // 截图模式保持窗口位置由测试脚本控制（X11 下固定尺寸即可）。
        centered: launch.centered,
        renderer: eframe::Renderer::Wgpu,
        // Linux 显式选择 X11 时直接让 winit 切换后端，而不是在多线程进程中移除
        // WAYLAND_DISPLAY；其余后端保持 winit 的自动选择。
        #[cfg(target_os = "linux")]
        event_loop_builder: if force_x11 {
            Some(Box::new(|builder| {
                use winit::platform::x11::EventLoopBuilderExtX11 as _;
                builder.with_x11();
            }))
        } else {
            None
        },
        ..Default::default()
    };

    let page_for_demo = page.clone();
    eframe::run_native(
        "ffmpegfreeui-rs",
        options,
        Box::new(move |creation| {
            // 数据目录：main.rs 传入的是 `DataPaths::root`。
            // 启动即按 `settings.ffmpeg_versions` 解析 8 功能路径表并发布 Primary 到运行时全局
            // （供拿不到 AppState 的弹窗/后台使用，例如画面区域预览的截帧）。
            let mut state = AppState::new(paths, startup_settings);
            state.platform_backend = platform_backend;
            state.apply_ffmpeg_version_settings();
            if let Some(page_id) = page.as_deref()
                && !state.apply_page_id(page_id)
            {
                eprintln!("[ffmpegfreeui-rs][警告] 未知页面 id：{page_id}（回退到起始页面）");
            }
            state.screenshot = screenshot.clone();

            // 字体：捆绑 HarmonyOS Sans SC + 设置「全局字体」（即时应用，启动时先按设置安装）。
            crate::theme::install_fonts(&creation.egui_ctx, &state.settings.ui.font);
            // 主题：按设置解析（System 读 egui-winit 的系统主题信号，缺省回退深色）。
            let mut theme =
                crate::theme::Theme::for_mode_ctx(&creation.egui_ctx, state.settings.ui.theme);
            theme.animations = state.settings.ui.animations && state.screenshot.is_none();
            state.theme = theme;
            theme.apply(&creation.egui_ctx, state.scale);
            Ok(Box::new(FfmpegFreeuiRsApp::new(
                creation.egui_ctx.clone(),
                state,
                screenshot,
                page_for_demo,
                system_chrome,
                startup_layout,
            )))
        }),
    )
}

/// 窗口启动模式（`fullscreen` / 截图 / 普通窗口的可测试决策）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowLaunchMode {
    /// 是否使用系统窗口装饰（3FUI fullscreen 强制无边框）。
    decorations: bool,
    /// 是否以最大化启动(3FUI fullscreen = `WindowState.Maximized`)。
    maximized: bool,
    /// 是否由 eframe 居中(3FUI `StartPosition=CenterScreen`)。
    centered: bool,
}

/// 计算窗口启动模式。
///
/// - 截图模式优先：保持窗口尺寸/位置可控（自动化脚本依赖固定窗口），忽略 fullscreen；
/// - `fullscreen`：3FUI `ApplicationEvents.vb:52-55` 的 `FormBorderStyle.None` + 最大化，
///   即无边框最大化（不是独占全屏），也不居中（最大化铺满工作区）；
/// - 普通窗口：按设置/环境决定系统装饰，并居中（截图模式除外）。
fn window_launch_mode(
    system_chrome: bool,
    screenshot_mode: bool,
    fullscreen: bool,
) -> WindowLaunchMode {
    if screenshot_mode {
        return WindowLaunchMode {
            decorations: system_chrome,
            maximized: false,
            centered: false,
        };
    }
    if fullscreen {
        return WindowLaunchMode {
            decorations: false,
            maximized: true,
            centered: false,
        };
    }
    WindowLaunchMode {
        decorations: system_chrome,
        maximized: false,
        centered: true,
    }
}

/// 解析窗口边框模式：返回是否使用系统装饰。
///
/// `wayland` 来自 [`prepare_window_backend`] 的启动探测结果；`env_override` 是
/// `FFMPEGFREEUI_RS_WINDOW_CHROME` 的值（`auto` / `custom` / `system`，大小写与首尾空白容错）。
/// 环境变量非法或为空时回退到设置中的 `mode`。
fn resolve_window_chrome(
    mode: WindowChromeMode,
    _wayland: bool,
    env_override: Option<&str>,
) -> bool {
    match env_override.map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("system") => true,
        Some(value) if value.eq_ignore_ascii_case("custom") => false,
        // 「自动」= 统一使用自绘标题栏（用户反馈：系统标题栏与软件视觉风格不匹配，默认不应使用）。
        Some(value) if value.eq_ignore_ascii_case("auto") => false,
        _ => match mode {
            WindowChromeMode::Auto => false,
            WindowChromeMode::Custom => false,
            WindowChromeMode::System => true,
        },
    }
}

/// 启动日志里的窗口后端标签。
///
/// 只有 Linux 才有 X11/Wayland 之分；Windows 打印 `win32`，其它平台打印 `原生窗口`，
/// 避免误导诊断（Windows 上曾谎报「后端=X11/XWayland」）。
fn platform_backend_label(wayland: bool) -> &'static str {
    #[cfg(target_os = "linux")]
    {
        if wayland { "Wayland" } else { "X11" }
    }
    #[cfg(windows)]
    {
        let _ = wayland;
        "win32"
    }
    #[cfg(all(not(target_os = "linux"), not(windows)))]
    {
        let _ = wayland;
        "原生窗口"
    }
}

/// 原子保存设置；失败时给出错误通知。返回是否保存成功。
///
/// 「不再提示」列表也走同一条持久化路径（静默保存，避免再弹「设置已保存」）。
fn persist_settings(state: &mut AppState) -> bool {
    match state.data.save_atomic(&state.settings) {
        Ok(()) => true,
        Err(error) => {
            state.error(format!("保存设置失败：{error}"));
            false
        }
    }
}

/// 把用户点「不再提示」的通知 key 写入设置；返回设置是否有变化。
///
/// 持久化由调用方负责([`persist_settings`])，避免在展示路径里重复保存。
fn apply_suppressed_notices(state: &mut AppState, keys: Vec<String>) -> bool {
    let mut changed = false;
    for key in keys {
        changed |= state.settings.suppress_notice(&key);
        // 永久免打扰后清理同 key 的定时项，避免设置里留下无意义条目。
        changed |= state.settings.clear_notice_snooze(&key);
    }
    changed
}

/// 应用报错引导的免打扰选择：今日/本月写定时免打扰，永久写 `suppressed_notices`。
///
/// 返回设置是否发生变化（`Close` 恒为 false），由调用方复用 [`persist_settings`] 落盘。
fn apply_notice_guide_choice(
    state: &mut AppState,
    key: &str,
    choice: events::NoticeSnoozeChoice,
) -> bool {
    match choice {
        events::NoticeSnoozeChoice::Close => false,
        events::NoticeSnoozeChoice::Today => {
            state.settings.snooze_notice(key, NoticeSnoozeSpan::Today)
        }
        events::NoticeSnoozeChoice::ThisMonth => state
            .settings
            .snooze_notice(key, NoticeSnoozeSpan::ThisMonth),
        events::NoticeSnoozeChoice::Forever => {
            let suppressed = state.settings.suppress_notice(key);
            // 永久免打扰后不再保留同一 key 的临时截止时间，避免设置里积累无意义条目。
            let cleared = state.settings.clear_notice_snooze(key);
            suppressed || cleared
        }
    }
}

/// 保存设置并在成功后把新设置下发到队列引擎（无需重启）。
///
/// 队列桥以参数注入（`ui::app` 传全局 [`crate::pages::queue::bridge`]），便于单测验证
/// 「保存成功才重载」「未安装桥时安全降级」两条路径。
fn save_settings(
    state: &mut AppState,
    queue_bridge: Option<std::sync::Arc<dyn crate::pages::queue::QueueBridge>>,
) {
    if !persist_settings(state) {
        return;
    }
    // ExFloatingTip：锚定设置页「立即保存」按钮；无锚点（自动保存/其它入口）走默认位置。
    match state.settings_save_anchor.take() {
        Some(anchor) => state.info_at(anchor, "设置已保存到 Settings.json"),
        None => state.info("设置已保存到 Settings.json"),
    }
    // 队列热重载使用当前设置（无 CLI 覆盖；FFmpeg 版本分配来自 settings.ffmpeg_versions）。
    crate::pages::settings::reload_queue_settings(queue_bridge, &state.settings);
}

/// 立即把自恢复开关（连同设置）下发给队列运行时：不等 Settings.json 写盘成功，
/// 保证设置写入失败时内存/运行时开关仍按用户选择生效（3FUI `Finally 保存设置` 语义）。
fn apply_queue_self_recovery(
    state: &AppState,
    queue_bridge: Option<std::sync::Arc<dyn crate::pages::queue::QueueBridge>>,
) {
    crate::pages::settings::reload_queue_settings(queue_bridge, &state.settings);
}

/// 主应用：持有 UI 状态、背景、截图流程与后台事件/命令通道。
struct FfmpegFreeuiRsApp {
    state: AppState,
    background: Background,
    screenshot: ScreenshotHarness,
    /// 后台线程 → UI 事件发送端（重探测时克隆给新线程）。
    ui_tx: Sender<UiEvent>,
    /// UI 事件接收端。
    ui_rx: Receiver<UiEvent>,
    /// UI → 应用层命令发送端（页面共享）。
    cmd_tx: Sender<UiCommand>,
    /// UI 命令接收端（每帧消费）。
    cmd_rx: Receiver<UiCommand>,
    /// 最近一次应用的主题缩放（用于设置变化后重应用）。
    applied_scale: f32,
    /// 窗口缩放协调器：缩放生效后的窗口/最小尺寸、最大化还原、工作区夹紧与持久化。
    window_scale: WindowScale,
    /// 主窗口原生句柄（Windows HWND；仅用于 `platform::window_area` 工作区查询）。
    native_window_handle: Option<isize>,
    /// 上一帧的物理像素/点：eframe 在本帧 prepare 时用上一 pass 的 zoom 计算 `viewport` 矩形，
    /// 本帧 `pixels_per_point` 已切到新 zoom；用它把 viewport 点值换算到当前 zoom 后再交给
    /// 协调器（避免缩放生效首帧的位置/装饰换算偏差）。
    viewport_rect_ppp: Option<f32>,
    /// 队列引擎状态监听（跨页面通知：任务完成/错误时弹通知，不依赖队列页）。
    queue_watch: QueueWatcher,
    /// 是否使用系统标题栏（启动时解析设置/环境变量/会话类型，运行中不切换）。
    system_chrome: bool,
    /// 系统标题栏标题是否已同步（`ViewportCommand::Title` 只发一次）。
    system_title_sent: bool,
    /// 退出拦截流程状态（三处关闭入口统一走 request_quit）。
    quit_flow: QuitFlow,
    /// 是否已批准关闭（避免 `close_requested` 拦截自己发起的 Close）。
    allow_close: bool,
    /// 截图模式是否已把光标移到角落（避免鼠标悬停 tooltip 出现在截图里）。
    screenshot_cursor_parked: bool,
    /// `FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO=1` 是否允许生效（仅截图模式或
    /// `--page preset-panel/stream-selector` 注入）。
    stream_selector_demo_allowed: bool,
    /// 普通运行忽略 DEMO env 时已记录一次日志（避免每帧重复）。
    stream_selector_demo_env_warned: bool,
    /// `close_requested` 去重门（logic/ui 两条路径共用）。
    close_gate: CloseRequestGate,
    /// 最近一次落盘的窗口几何（1px 阈值去抖，避免每帧写盘）。
    layout_saved: Option<WindowLayout>,
    /// 最近一次窗口几何落盘时间（拖动/缩放过程中限制写盘频率）。
    layout_saved_at: Option<std::time::Instant>,
    /// 窗口几何落盘失败是否已提示（只提示一次，避免每帧刷 stderr）。
    layout_save_failed: bool,
    /// 是否已尝试安装原生拖放钩子（Windows UIPI；只做一次）。
    native_drop_installed: bool,
    /// 启动说明（编码队列自恢复机制说明）是否尚未尝试展示（每会话一次；
    /// 截图模式跳过，避免遮挡验收截图）。
    startup_notice_pending: bool,
    /// 启动说明的启动宽限帧数：让启动时 `QueueLoadFailed` 等错误模态事件先到达 UI，
    /// 避免说明模态与启动错误模态叠加（错误模态优先，关闭后再显示说明）。
    startup_notice_grace_frames: u8,
}

/// 组装任务失败时的 stderr 回显文本（journald/终端可回看；UI 日志窗口仍保留全量）。
///
/// - 阶段非零退出：优先输出 `failure.key_log` 原文与处理建议（关键日志只在
///   日志窗口与 stderr，不进弹窗）；
/// - 启动失败/其它失败（无 key_log/advice，或 `failure=None`）：回退到既有 `latest_log`
///   最近若干行输出；
/// - 限制行数（40）与单行长度（500 字符），避免超长 ffmpeg 行占满 journald。
fn failed_task_stderr_text(
    name: &str,
    failure: Option<&QueueFailureUi>,
    latest_log: Option<&str>,
) -> Option<String> {
    /// 最多输出的日志行数。
    const MAX_LINES: usize = 40;
    /// 单行最大字符数（防止超长 ffmpeg 行占满 journald）。
    const MAX_LINE_CHARS: usize = 500;

    let truncate = |line: &str| -> String { line.chars().take(MAX_LINE_CHARS).collect() };
    let mut text = format!("[ffmpegfreeui-rs][队列] 任务失败：{name}");
    match failure {
        Some(QueueFailureUi::StageExit {
            key_log, advice, ..
        }) => {
            let key_log = key_log
                .as_deref()
                .map(str::trim)
                .filter(|line| !line.is_empty());
            if let Some(key_log) = key_log {
                let lines: Vec<&str> = key_log.lines().collect();
                for (index, line) in lines
                    .iter()
                    .skip(lines.len().saturating_sub(MAX_LINES))
                    .enumerate()
                {
                    if index == 0 {
                        text.push_str(&format!(
                            "\n[ffmpegfreeui-rs][队列]   关键日志：{}",
                            truncate(line)
                        ));
                    } else {
                        text.push_str(&format!("\n[ffmpegfreeui-rs][队列]   {}", truncate(line)));
                    }
                }
            }
            let advice = advice.trim();
            if !advice.is_empty() {
                text.push_str(&format!(
                    "\n[ffmpegfreeui-rs][队列]   处理建议：{}",
                    truncate(advice)
                ));
            }
            Some(text)
        }
        _ => {
            let log = latest_log?;
            let lines: Vec<&str> = log.lines().collect();
            if lines.is_empty() {
                return None;
            }
            for line in lines.iter().skip(lines.len().saturating_sub(MAX_LINES)) {
                text.push_str(&format!("\n[ffmpegfreeui-rs][队列]   {}", truncate(line)));
            }
            Some(text)
        }
    }
}

/// 把任务失败 stderr 回显写到标准错误（只在运行中/暂停 → 错误转变时调用一次）。
fn log_failed_task_to_stderr(
    name: &str,
    failure: Option<&QueueFailureUi>,
    latest_log: Option<&str>,
) {
    if let Some(text) = failed_task_stderr_text(name, failure, latest_log) {
        eprintln!("{text}");
    }
}

/// 根据任务失败瞬态摘要决定要展示的引导：
/// - `StageExit` 且非 probe 阶段 → 编码失败弹窗（退出码 + 建议 + 日志指引）；
/// - `SpawnFailed` → 缺失 ffmpeg/ffprobe 引导（保留现有 detail 展示）；
/// - `None` / probe 阶段退出 → 不弹引导（只保留通知/日志与 stderr 回显）。
fn failure_guide_for(task: &QueueTaskUi) -> Option<events::ErrorGuide> {
    match task.failure.as_ref()? {
        QueueFailureUi::StageExit {
            exit_code,
            advice,
            is_probe: false,
            ..
        } => {
            let exit_code_text = exit_code.map(|code| code.to_string());
            Some(events::ErrorGuide::queue_task_failed(
                exit_code_text.as_deref(),
                advice,
            ))
        }
        QueueFailureUi::SpawnFailed => Some(events::ErrorGuide::ffmpeg_missing(
            task.latest_log.as_deref(),
        )),
        QueueFailureUi::StageExit { is_probe: true, .. } => None,
    }
}

/// 系统休眠抑制动作：把「设置 + 进行中任务数 + 队列桥可用性」翻译成平台调用。
///
/// 与平台层解耦，便于单测「无任务 → 释放」「桥缺失 → 恢复默认」等接线语义，
/// 不依赖真实 systemd/caffeinate/Win32。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerAction {
    /// 按设置应用平台模式（含 `Default`：显式恢复默认状态，不阻止休眠）。
    Apply(PowerMode),
    /// 无运行/暂停任务（或退出）：释放 inhibitor 并回到默认状态。
    Shutdown,
}

/// 3FUI `有任务时系统保持状态选项`(0/1/2)→ 平台模式。
fn power_mode_for(setting: SystemStateWhileRunning) -> PowerMode {
    match setting {
        SystemStateWhileRunning::PreventSleep => PowerMode::PreventSleep,
        SystemStateWhileRunning::PreventDisplaySleep => PowerMode::PreventDisplaySleep,
        SystemStateWhileRunning::Default => PowerMode::Default,
    }
}

/// 计算当前应有的系统状态动作。
///
/// - 队列桥缺失（引擎未接线/启动失败）：没有可信任务数，显式恢复默认，避免残留 inhibitor；
/// - 无运行/暂停任务：释放 inhibitor（退出流程同样走 [`power::shutdown`]）；
/// - 有任务运行：按设置阻止系统休眠/显示器休眠；设置为「默认状态」时不阻止。
fn power_action(
    setting: SystemStateWhileRunning,
    running_or_paused: usize,
    bridge_available: bool,
) -> PowerAction {
    if !bridge_available {
        return PowerAction::Apply(PowerMode::Default);
    }
    if running_or_paused == 0 {
        return PowerAction::Shutdown;
    }
    PowerAction::Apply(power_mode_for(setting))
}

/// 执行系统状态动作（平台调用统一入口）。
fn apply_power_action(action: PowerAction) -> Result<(), String> {
    match action {
        PowerAction::Apply(mode) => power::set_mode(mode),
        PowerAction::Shutdown => {
            power::shutdown();
            Ok(())
        }
    }
}

/// 队列状态监听：每 500ms 拉一次全局队列桥快照，检测任务完成/错误并弹出通知。
///
/// 同一轮询还负责「有任务时系统保持状态」：按设置与运行/暂停任务数切换 inhibitor。
///
/// 说明：UI crate 与 app crate 是「app → ui」单向依赖，UI 无法直接读取 `AppBus::event_receiver`；
/// 队列状态通过 core-encoder 提供的全局 `QueueBridge`(`ui::pages::queue::bridge`)获取。
/// 其它 AppEvent（启动参数/PanelPatch 通知）需由 app 侧扩展桥接口后再接入（见 task-25 报告遗留）。
#[derive(Debug, Default)]
struct QueueWatcher {
    last_states: std::collections::HashMap<String, crate::pages::queue::QueueTaskState>,
    last_poll: Option<std::time::Instant>,
    /// inhibitor 启动失败是否已提示（成功一次后复位；避免每 500ms 刷通知）。
    power_failure_reported: bool,
}

impl QueueWatcher {
    /// 同步系统休眠抑制状态（决策 → 平台调用 → 失败只提示一次并降级）。
    fn sync_power(
        &mut self,
        state: &mut AppState,
        bridge_available: bool,
        running_or_paused: usize,
    ) {
        self.sync_power_with(
            state,
            bridge_available,
            running_or_paused,
            apply_power_action,
        );
    }

    /// 可注入 `apply` 的同步实现：单测用假动作记录器验证接线，不触碰真实平台。
    fn sync_power_with(
        &mut self,
        state: &mut AppState,
        bridge_available: bool,
        running_or_paused: usize,
        apply: impl FnOnce(PowerAction) -> Result<(), String>,
    ) {
        let action = power_action(
            state.settings.behavior.system_state_while_running,
            running_or_paused,
            bridge_available,
        );
        match apply(action) {
            // 平台层幂等：同模式重复请求是空操作，可每轮询安全调用（也能自愈被外部
            // 终止的 inhibitor 子进程）。
            Ok(()) => self.power_failure_reported = false,
            Err(error) => {
                if !self.power_failure_reported {
                    self.power_failure_reported = true;
                    state.notify(
                        crate::events::NotificationLevel::Warning,
                        format!("系统防休眠未启用（不影响编码）：{error}"),
                    );
                }
            }
        }
    }

    /// 处理一轮任务状态变化：完成/错误/停止通知、失败 stderr 回显与失败引导。
    ///
    /// 只有「非 Error → Error」的转换才视为新的失败；恢复队列后已是 Error 的任务首见不弹窗。
    fn sync_queue(&mut self, state: &mut AppState, tasks: &[QueueTaskUi]) {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for task in tasks {
            seen.insert(task.id.clone());
            let previous = self.last_states.insert(task.id.clone(), task.state);
            let Some(previous) = previous else { continue };
            if previous == task.state {
                continue;
            }
            match task.state {
                QueueTaskState::Completed => {
                    state.notify(
                        crate::events::NotificationLevel::Success,
                        format!("编码任务已完成：{}", task.name),
                    );
                }
                QueueTaskState::Error => {
                    state.notify(
                        crate::events::NotificationLevel::Error,
                        format!("编码任务出错：{}", task.name),
                    );
                    // 失败时把关键日志/建议写到 stderr：从桌面启动时 journald 可查，
                    // 便于用户反馈「界面已关闭但任务失败」时定位 ffmpeg 真正报错。
                    log_failed_task_to_stderr(
                        &task.name,
                        task.failure.as_ref(),
                        task.latest_log.as_deref(),
                    );
                    // 失败引导只按失败瞬态摘要触发；免打扰/单模态去重由 AppState 处理。
                    if let Some(guide) = failure_guide_for(task) {
                        state.show_error_guide(guide);
                    }
                }
                QueueTaskState::Stopped if previous.is_active() => {
                    state.notify(
                        crate::events::NotificationLevel::Warning,
                        format!("编码任务已停止：{}", task.name),
                    );
                }
                _ => {}
            }
        }
        // 清掉已移除任务的状态缓存，避免 id 复用/内存增长。
        self.last_states.retain(|id, _| seen.contains(id));
    }

    /// 轮询队列快照（节流 500ms），对「运行中/暂停 → 完成/错误」的转变发通知。
    fn poll(&mut self, state: &mut AppState) {
        let now = std::time::Instant::now();
        if let Some(last) = self.last_poll
            && now.duration_since(last) < std::time::Duration::from_millis(500)
        {
            return;
        }
        self.last_poll = Some(now);
        let Some(bridge) = crate::pages::queue::bridge() else {
            // 引擎未接线（ffmpeg 缺失/单实例转发/启动失败）：没有可信任务数，
            // 显式恢复默认系统状态，避免上次运行残留 inhibitor。
            self.sync_power(state, false, 0);
            return;
        };
        // 轮询直接读取事件转发线程预构建发布的共享 Arc，
        // 不触发全量快照构建/深克隆。
        let snapshot = bridge.snapshot_shared();
        // 3FUI「有任务时系统保持状态」：随运行/暂停任务数与设置实时切换（平台层幂等）。
        let running_or_paused = crate::pages::queue::running_or_paused_count(&snapshot.tasks);
        self.sync_power(state, true, running_or_paused);
        self.sync_queue(state, &snapshot.tasks);
    }
}

/// 退出拦截流程状态（标题栏关闭 / ShutdownRequested / 窗口 close_requested 三处统一）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum QuitFlow {
    /// 无退出请求进行中。
    #[default]
    Idle,
    /// 已弹「确认退出」弹窗，等待用户回答。
    Confirm,
    /// 队列保存失败，已弹「仍要退出吗？」弹窗。
    SaveFailed,
}

/// 窗口 `close_requested` 的处理决策（与 egui 上下文解耦，便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseRequestDecision {
    /// 放行关闭（退出流程已批准，或截图模式自动退出）。
    Allow,
    /// 取消关闭并发起退出确认流程（3FUI：先确认再关）。
    CancelAndPrompt,
    /// 只取消关闭（已有退出弹窗在进行中，不重复弹）。
    CancelOnly,
}

/// `close_requested` 去重门：eframe 可见帧先 `logic` 后 `ui`，两处共用本门，
/// 保证同一帧只处理一次（不重复 CancelClose/弹窗/Close）。
#[derive(Debug, Default)]
struct CloseRequestGate {
    handled: bool,
}

impl CloseRequestGate {
    /// 本帧是否需要处理关闭请求；请求消失后复位，供下次关闭继续拦截。
    fn should_handle(&mut self, requested: bool) -> bool {
        if !requested {
            self.handled = false;
            return false;
        }
        if self.handled {
            return false;
        }
        self.handled = true;
        true
    }
}

/// 关闭请求决策：`allow_close` 为退出流程批准标志；截图模式不拦截自动退出。
fn close_request_decision(
    flow: QuitFlow,
    allow_close: bool,
    screenshot_mode: bool,
) -> CloseRequestDecision {
    if allow_close || screenshot_mode {
        return CloseRequestDecision::Allow;
    }
    match flow {
        QuitFlow::Idle => CloseRequestDecision::CancelAndPrompt,
        QuitFlow::Confirm | QuitFlow::SaveFailed => CloseRequestDecision::CancelOnly,
    }
}

///  内部事件分类：这些 app 事件只改变 UI 状态/退出流程，**不产生通知**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuietInternalEvent {
    /// 剪辑区间面板补丁。
    PanelPatch,
    /// 启动参数（仅提示性内部事件）。
    StartupArgs,
    /// 后端退出请求。
    Shutdown,
}

/// 处理 内部事件：返回 `Some(kind)` 表示已消费且不产生通知。
fn apply_quiet_app_ui_event(
    state: &mut AppState,
    event: &crate::events::AppUiEvent,
) -> Option<QuietInternalEvent> {
    match event {
        crate::events::AppUiEvent::PanelPatch(patch) => {
            state.apply_panel_patch(patch);
            Some(QuietInternalEvent::PanelPatch)
        }
        crate::events::AppUiEvent::StartupArgsReceived { .. } => {
            Some(QuietInternalEvent::StartupArgs)
        }
        crate::events::AppUiEvent::ShutdownRequested { .. } => Some(QuietInternalEvent::Shutdown),
        _ => None,
    }
}

/// 处理批量添加结果事件：结算 pending、清表/切页并展示共享通知或错误模态。
///
/// - 通知复用 `state.notifications` → `widgets::show_notifications`，锚定到准备列表或
///   编码队列表格最近一帧矩形；文案/时长见 `state::batch_add_*`；
/// - 重复/未知/来源不匹配结果返回 `false` 并被忽略（不乱清 pending/不重复提示）。
pub(crate) fn apply_queue_batch_add_finished(
    state: &mut AppState,
    request_id: u64,
    origin: QueueBatchOrigin,
    outcome: QueueBatchAddOutcome,
) -> bool {
    match state.complete_batch_add(request_id, origin, outcome) {
        crate::state::BatchAddCompletion::Ignored => false,
        crate::state::BatchAddCompletion::Quiet => true,
        crate::state::BatchAddCompletion::ErrorDialog { title, message } => {
            state.show_error_dialog(title, message);
            true
        }
        crate::state::BatchAddCompletion::Notice(tip) => {
            let anchor = match tip.anchor {
                crate::state::BatchAddTipAnchor::PrepareList => state.prepare_list_anchor,
                crate::state::BatchAddTipAnchor::QueueList => state.queue_list_anchor,
            };
            state.notify_timed_at(tip.level, anchor, tip.text, tip.ttl);
            true
        }
    }
}

/// 退出路径规划：无运行/暂停任务直接退出，否则先弹确认（3FUI `确认退出方式`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitPlan {
    /// 直接保存队列/设置并关闭。
    Direct,
    /// 先弹确认框（携带进行中任务数量）。
    Confirm(usize),
}

/// 按进行中任务数量决定是否弹退出确认。
fn quit_plan(running_or_paused: usize) -> QuitPlan {
    if running_or_paused == 0 {
        QuitPlan::Direct
    } else {
        QuitPlan::Confirm(running_or_paused)
    }
}

/// 退出确认/保存结果 → 下一步动作（3FUI `其他初始化.vb:150-158`）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum QuitTransition {
    /// 保存成功（或用户选择跳过失败）：保存设置并关闭窗口。
    Close,
    /// 队列保存失败：弹「保存编码队列失败：{err}\n仍要退出吗？」。
    PromptSaveFailure(String),
    /// 取消退出（用户选择否/非退出动作）。
    Cancel,
}

/// 确认退出后先立即保存队列；失败时提示可取消退出(3FUI `:151-158`)。
fn quit_transition(action: ConfirmAction, save_result: Result<(), String>) -> QuitTransition {
    match action {
        ConfirmAction::Quit => match save_result {
            Ok(()) => QuitTransition::Close,
            Err(error) => QuitTransition::PromptSaveFailure(error),
        },
        ConfirmAction::QuitIgnoreSaveError => QuitTransition::Close,
        ConfirmAction::FreeMemory
        | ConfirmAction::SuppressQueueSelfRecoveryNotice
        | ConfirmAction::None => QuitTransition::Cancel,
    }
}

/// 取消退出弹窗（确认框「否」）是否需要把退出流程复位为 Idle。
fn quit_cancel_resets_flow(action: ConfirmAction) -> bool {
    matches!(
        action,
        ConfirmAction::Quit | ConfirmAction::QuitIgnoreSaveError
    )
}

/// 队列保存失败弹窗（3FUI `:152-158`：标题「队列保存失败」、正文「保存编码队列失败：{err}\n仍要退出吗？」）。
#[must_use]
fn save_queue_failed_dialog(error: &str) -> crate::events::ConfirmDialog {
    crate::events::ConfirmDialog {
        title: "队列保存失败".to_owned(),
        message: format!("保存编码队列失败：{error}\n仍要退出吗？"),
        confirm_text: "是".to_owned(),
        cancel_text: "否".to_owned(),
        danger: true,
        action: ConfirmAction::QuitIgnoreSaveError,
    }
}

/// `FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO=1` 是否允许生效。
///
/// 只允许截图模式（`--screenshot`，`AppState::screenshot` 非空）或启动即
/// `--page preset-panel/stream-selector` 的演示注入；普通运行必须忽略该环境变量。
fn stream_selector_demo_allowed(screenshot_mode: bool, startup_page: Option<&str>) -> bool {
    screenshot_mode
        || startup_page.is_some_and(|page| {
            page.trim()
                .eq_ignore_ascii_case("preset-panel/stream-selector")
        })
}

/// 一级导航显示文本：编码队列有进行中任务（运行/暂停/断开）时显示 `编码队列 (N)`。
///
/// 3FUI `FormMain_v6.vb:142-145`：`编码队列` 选项卡文本按 `获取进行中任务数量` 追加计数
/// （`Agent 智能体` 选项卡同理；本移植没有 Agent 智能体，故不显示）。。
#[must_use]
fn nav_label(page: crate::state::Page, running_or_paused: usize) -> String {
    if page == crate::state::Page::Queue && running_or_paused > 0 {
        format!("编码队列 ({running_or_paused})")
    } else {
        page.title().to_owned()
    }
}

impl FfmpegFreeuiRsApp {
    fn new(
        ctx: egui::Context,
        state: AppState,
        screenshot: Option<PathBuf>,
        startup_page: Option<String>,
        system_chrome: bool,
        startup_layout: Option<WindowLayout>,
    ) -> Self {
        let (ui_tx, ui_rx) = events::ui_event_channel();
        let (cmd_tx, cmd_rx) = events::ui_command_channel();

        // 系统监控线程（每 1s 采样一次；/proc 读取 + 可选 GPU 数据源，放在后台避免卡 UI）。
        spawn_monitor_thread(ui_tx.clone());
        // 启动即后台探测 ffmpeg（版本/编码器/滤镜/硬件加速）。
        // 能力探测使用「FFmpeg 版本管理」中 Primary（主要编码任务）的解析结果。
        let mut state = state;
        if state.ffmpeg_feature_paths.is_none() {
            state.apply_ffmpeg_version_settings();
        }
        let primary_paths = state
            .ffmpeg_paths
            .clone()
            .unwrap_or_else(|| state.feature_paths(FfmpegFeature::PrimaryEncode));
        spawn_capability_probe(ui_tx.clone(), primary_paths);

        let mut background = Background::new();
        background.set_opacity(0.55);
        background.set_dim(0.12);
        background.ensure_textures(&ctx);

        // 演示 env 只允许截图模式或 `--page preset-panel/stream-selector` 注入时生效
        // 普通运行不再因环境变量被导航/弹窗（避免误触发演示窗口）。
        let stream_selector_demo_allowed =
            stream_selector_demo_allowed(screenshot.is_some(), startup_page.as_deref());

        // 截图模式：若当前是空预设，载入一个内置预设，保证参数页截图有真实内容。
        if state.screenshot.is_some()
            && state.selected_preset_name.is_none()
            && let Some((name, preset)) = ffmpegfreeui_rs_core::preset::builtin::builtin_presets()
                .into_iter()
                .find(|(name, _)| name.contains("SVT-AV1"))
        {
            state.preset = preset;
            state.selected_preset_name = Some(name.to_owned());
            state.preset_name_input = name.to_owned();
        }
        // 截图模式的内置预设会覆盖启动页注入（如 filter-order-demo），这里按启动 id 重新注入一次演示数据。
        if state.screenshot.is_some()
            && let Some(page_id) = startup_page.as_deref()
            && page_id.contains("demo")
        {
            let _ = state.apply_page_id(page_id);
        }
        state.capabilities_probing = true;
        let applied_scale = state.scale;
        let screenshot_mode = screenshot.is_some();
        let startup_notice_pending = screenshot.is_none() && state.screenshot.is_none();
        // 窗口尺寸/位置持久化与启动恢复：协调器持有启动布局，首帧按策略校准/恢复位置。
        let window_scale = WindowScale::new(startup_layout, state.scale, screenshot_mode);
        Self {
            state,
            background,
            screenshot: ScreenshotHarness::new(screenshot),
            ui_tx,
            ui_rx,
            cmd_tx,
            cmd_rx,
            applied_scale,
            window_scale,
            native_window_handle: None,
            viewport_rect_ppp: None,
            queue_watch: QueueWatcher::default(),
            system_chrome,
            system_title_sent: false,
            quit_flow: QuitFlow::Idle,
            allow_close: false,
            screenshot_cursor_parked: false,
            stream_selector_demo_allowed,
            stream_selector_demo_env_warned: false,
            close_gate: CloseRequestGate::default(),
            layout_saved: startup_layout,
            layout_saved_at: None,
            layout_save_failed: false,
            native_drop_installed: false,
            startup_notice_pending,
            startup_notice_grace_frames: 3,
        }
    }

    /// 发起退出流程：有运行/暂停任务时弹 3FUI 逐字确认框，否则直接保存队列/设置后退出。
    fn request_quit(&mut self, ctx: &egui::Context) {
        if self.allow_close || self.quit_flow != QuitFlow::Idle {
            return;
        }
        match quit_plan(self.running_or_paused_tasks()) {
            // 无运行任务：直接走保存队列 + 保存设置 + Close。
            QuitPlan::Direct => {
                match quit_transition(ConfirmAction::Quit, self.save_queue_before_quit()) {
                    QuitTransition::Close => self.finish_quit(ctx),
                    QuitTransition::PromptSaveFailure(error) => {
                        self.quit_flow = QuitFlow::SaveFailed;
                        self.state.confirm(save_queue_failed_dialog(&error));
                    }
                    QuitTransition::Cancel => {}
                }
            }
            QuitPlan::Confirm(running) => {
                self.quit_flow = QuitFlow::Confirm;
                self.state.request_quit(running);
            }
        }
    }

    /// 当前运行中/暂停任务数量（3FUI `获取进行中任务数量`；断开任务状态沿用两者，也计入）。
    fn running_or_paused_tasks(&self) -> usize {
        crate::pages::queue::bridge()
            .map(|bridge| {
                crate::pages::queue::running_or_paused_count(&bridge.snapshot_shared().tasks)
            })
            .unwrap_or(0)
    }

    /// 退出前立即保存编码队列（未接线时默认成功；app 适配层 覆盖为真实保存）。
    fn save_queue_before_quit(&self) -> Result<(), String> {
        match crate::pages::queue::bridge() {
            Some(bridge) => bridge.save_queue_before_quit(),
            None => Ok(()),
        }
    }

    /// 关闭窗口前的收尾：立即保存设置（3FUI `设置_v6.退出时保存设置`），然后放行 Close。
    fn finish_quit(&mut self, ctx: &egui::Context) {
        // 幂等守卫：同帧二次确认/重复调用不得重复保存设置/Close。
        if self.allow_close {
            return;
        }
        // 退出时释放系统休眠抑制（幂等；`on_exit` 与 app `main` 亦有兜底）。
        power::shutdown();
        if let Err(error) = self.state.data.save_atomic(&self.state.settings) {
            self.state.error(format!("保存设置失败：{error}"));
        }
        self.quit_flow = QuitFlow::Idle;
        self.allow_close = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// 窗口 `close_requested` 拦截：先 `CancelClose`，再统一走 request_quit。
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        let requested = ctx.input(|input| input.viewport().close_requested());
        if !self.close_gate.should_handle(requested) {
            return;
        }
        match close_request_decision(
            self.quit_flow,
            self.allow_close,
            self.state.screenshot.is_some(),
        ) {
            CloseRequestDecision::Allow => {}
            CloseRequestDecision::CancelAndPrompt => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.request_quit(ctx);
                // 隐藏窗口（最小化/遮挡）时逻辑路径也要安排下一帧显示确认框。
                ctx.request_repaint();
            }
            CloseRequestDecision::CancelOnly => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.request_repaint();
            }
        }
    }

    /// 消费后台事件。
    fn drain_events(&mut self) {
        while let Ok(event) = self.ui_rx.try_recv() {
            match event {
                UiEvent::Notification {
                    level,
                    text,
                    anchor,
                } => match anchor {
                    Some(rect) => self.state.notify_at(level, rect, text),
                    None => self.state.notify(level, text),
                },
                UiEvent::FfmpegVersionScan { generation, result } => {
                    if let Some(error) =
                        self.state.ffmpeg_versions.handle_result(generation, result)
                    {
                        // 过期/取消结果静默丢弃；失败时保留旧列表并显示错误。
                        self.state.error(error);
                    }
                }
                UiEvent::Capabilities {
                    paths,
                    capabilities,
                    error,
                } => {
                    // 内部事件（探测完成/失败）不再进入通知，仅更新页面状态/错误字段。
                    apply_capability_event(&mut self.state, paths, capabilities, error);
                }
                UiEvent::SystemSample(sample) => self.state.sample = Some(sample),
                UiEvent::ProcessSample(sample) => self.state.process_sample = sample,
            }
        }
    }

    /// 消费页面命令。
    fn drain_commands(&mut self) {
        while let Ok(command) = self.cmd_rx.try_recv() {
            match command {
                UiCommand::RecheckFfmpeg => {
                    if !self.state.capabilities_probing {
                        self.state.capabilities_probing = true;
                        let paths = self.state.ffmpeg_paths.clone().unwrap_or_else(|| {
                            self.state.feature_paths(FfmpegFeature::PrimaryEncode)
                        });
                        spawn_capability_probe(self.ui_tx.clone(), paths);
                    }
                }
                UiCommand::ScanFfmpegVersions { generation } => {
                    if generation == self.state.ffmpeg_versions.generation
                        && self.state.ffmpeg_versions.scan_started
                    {
                        let settings = self.state.settings.ffmpeg_versions.clone();
                        let context =
                            ffmpegfreeui_rs_platform::ffmpeg_versions::ScanContext::from_env();
                        let cancel = self.state.ffmpeg_versions.cancel.clone();
                        let tx = self.ui_tx.clone();
                        let spawn = std::thread::Builder::new()
                            .name("ffmpeg-versions-scan".to_owned())
                            .spawn(move || {
                                let result = match ffmpegfreeui_rs_platform::ffmpeg_versions::scan(
                                    &settings,
                                    &context,
                                    cancel.as_deref(),
                                ) {
                                    Ok(entries) => FfmpegVersionScanResult::Entries(entries),
                                    Err(ffmpegfreeui_rs_platform::ffmpeg_versions::ScanError::Cancelled) => {
                                        FfmpegVersionScanResult::Cancelled
                                    }
                                    Err(ffmpegfreeui_rs_platform::ffmpeg_versions::ScanError::Worker(message)) => {
                                        FfmpegVersionScanResult::Failed(message)
                                    }
                                };
                                let _ = tx.send(UiEvent::FfmpegVersionScan { generation, result });
                            });
                        if let Err(error) = spawn {
                            let _ = self.ui_tx.send(UiEvent::FfmpegVersionScan {
                                generation,
                                result: FfmpegVersionScanResult::Failed(format!(
                                    "无法启动扫描线程：{error}"
                                )),
                            });
                        }
                    }
                }
                UiCommand::Notify {
                    level,
                    text,
                    anchor,
                } => match anchor {
                    Some(rect) => self.state.notify_at(level, rect, text),
                    None => self.state.notify(level, text),
                },
                UiCommand::SaveSettings => {
                    save_settings(&mut self.state, crate::pages::queue::bridge());
                }
                UiCommand::ApplyQueueSelfRecovery => {
                    // 不等待设置写盘：队列运行时开关立即生效（写失败时仍保持引擎侧状态）。
                    apply_queue_self_recovery(&self.state, crate::pages::queue::bridge());
                }
            }
        }
    }

    /// 消费 app 侧事件桥(`UiEventSink`)：通知 / 剪辑区间补丁 / 启动参数 / 退出请求。
    fn drain_app_ui_events(&mut self, ctx: &egui::Context) {
        for event in crate::events::drain_ui_events() {
            // 内部事件（启动参数/PanelPatch/后端退出）不产生通知。
            if let Some(kind) = apply_quiet_app_ui_event(&mut self.state, &event) {
                if kind == QuietInternalEvent::Shutdown {
                    self.request_quit(ctx);
                }
                continue;
            }
            match event {
                crate::events::AppUiEvent::Notice { level, text } => {
                    let level = match level {
                        crate::events::UiNoticeLevel::Info => {
                            crate::events::NotificationLevel::Info
                        }
                        crate::events::UiNoticeLevel::Warning => {
                            crate::events::NotificationLevel::Warning
                        }
                        crate::events::UiNoticeLevel::Error => {
                            crate::events::NotificationLevel::Error
                        }
                    };
                    self.state.notify(level, text);
                }
                crate::events::AppUiEvent::ShowErrorDialog { title, message } => {
                    self.state.show_error_dialog(title, message);
                }
                crate::events::AppUiEvent::ShowInfoDialog { title, message } => {
                    self.state.show_message_dialog(title, message);
                }
                crate::events::AppUiEvent::QueueBatchAddFinished {
                    request_id,
                    origin,
                    outcome,
                } => {
                    let _ = apply_queue_batch_add_finished(
                        &mut self.state,
                        request_id,
                        origin,
                        outcome,
                    );
                }
                // 其余（内部事件）已在上面消费；保留兜底避免未来新增变体漏处理。
                _ => {}
            }
        }
    }

    /// 处理拖入窗口的文件：按当前页面分流。
    ///
    /// - `Page::Queue`：经队列页异步批量提交（pending 防重入、结果由
    ///   `QueueBatchAddFinished` 提示），引擎在队列空闲时会立即调度新任务，
    ///   **不**写入「准备文件」、也**不**弹「已加入准备文件」提示；
    /// - 其它页面：追加到「准备文件」列表（原行为）。
    ///
    /// 可视化媒体流选择器打开时，拖放归选择器消费（3FUI 选择器绑定窗体/控件拖放）。
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.state.stream_selector.open {
            return;
        }
        // FFmpeg 版本管理页自行消费拖入的目录/文件（按目录识别规则登记自定义 FFmpeg）；
        // 不再把同一拖放同时加入「准备文件」。
        if self.state.page == crate::state::Page::Settings
            && self.state.settings_page == SettingsPage::FfmpegVersions
        {
            return;
        }
        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut paths: Vec<PathBuf> = ctx
            .input(|input| input.raw.dropped_files.clone())
            .into_iter()
            .map(|file| file.path().to_path_buf())
            .collect();
        // Windows 管理员（High 完整性级别）模式：Explorer 的 WM_DROPFILES 由平台层钩子
        // 转存到进程内队列（winit 的 OLE 拖放通道被 UIPI 拦截），这里与 raw 事件合并处理。
        #[cfg(target_os = "windows")]
        paths.extend(ffmpegfreeui_rs_platform::window_drag::take_dropped_paths());
        if paths.is_empty() {
            return;
        }
        if self.state.page == crate::state::Page::Queue && self.drop_into_queue(&paths) {
            // 队列页已直接入队：清掉本帧 raw 拖放事件，避免队列页表格自身的拖放处理
            // （只在指针位于表格上时触发）再入队一次。
            ctx.input_mut(|input| input.raw.dropped_files.clear());
            return;
        }
        let mut added = 0usize;
        for path in paths {
            if self
                .state
                .prepared_files
                .iter()
                .any(|existing| existing.path == path)
            {
                continue;
            }
            self.state
                .prepared_files
                .push(PreparedFile::from_path(path));
            added += 1;
        }
        if added > 0 {
            // 低优先级提示接入点：重复拖放等提示可「不再提示」。
            self.state.notify_dismissible(
                "notice.prepare.files_dropped",
                crate::events::NotificationLevel::Info,
                format!(
                    "已添加 {added} 个文件到「准备文件」列表（共 {} 个）",
                    self.state.prepared_files.len()
                ),
            );
        }
    }

    /// 队列页拖放：用当前参数面板预设直接建任务（= 开始），返回是否已交给队列。
    ///
    /// 走与队列页添加/拖放相同的异步批量提交与 pending 防重入；
    /// 队列桥未接线（截图/演示环境）时返回 `false`，调用方回退到「准备文件」路径，
    /// 保证文件不会因为页面处于队列页而丢失。
    fn drop_into_queue(&mut self, paths: &[PathBuf]) -> bool {
        let Some(bridge) = crate::pages::queue::bridge() else {
            return false;
        };
        let paths: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        crate::pages::queue::submit_queue_batch_with(&mut self.state, Some(bridge.as_ref()), paths)
    }

    /// 采集本帧窗口几何/缩放，交给窗口缩放协调器。
    ///
    /// eframe 在本帧 prepare（`begin_pass` 之前）用上一 pass 的 zoom 计算 `viewport` 点值；
    /// 本帧 `pixels_per_point` 已切到新 zoom。这里用上一帧缓存的 `viewport_rect_ppp` 把
    /// viewport 点值换算到当前 zoom：内/外框尺寸与显示器尺寸乘 `current/rect_ppp`，外框位置
    /// 用 `rect_ppp` 还原为物理像素。否则缩放生效首帧的位置/装饰/显示器物理换算会偏移。
    fn viewport_metrics(&mut self, ctx: &egui::Context) -> ViewportMetrics {
        let (viewport, current_ppp) =
            ctx.input(|input| (input.viewport().clone(), input.pixels_per_point));
        let native_ppp = viewport
            .native_pixels_per_point
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(1.0);
        let rect_ppp = self
            .viewport_rect_ppp
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(native_ppp);
        let rect_scale = if current_ppp.is_finite() && current_ppp > 0.0 {
            current_ppp / rect_ppp
        } else {
            1.0
        };
        let zoom = ctx.zoom_factor();
        let mode = if viewport.fullscreen == Some(true) {
            WindowMode::Fullscreen
        } else if viewport.maximized == Some(true) {
            WindowMode::Maximized
        } else {
            WindowMode::Normal
        };
        let inner_points = viewport
            .inner_rect
            .map(|rect| rect.size() * rect_scale)
            .unwrap_or_else(|| ctx.viewport_rect().size());
        let outer_size_points = viewport.outer_rect.map(|rect| rect.size() * rect_scale);
        let outer_origin_physical = viewport
            .outer_rect
            .map(|rect| rect.min.to_vec2() * rect_ppp);
        let monitor_points = viewport.monitor_size.map(|size| size * rect_scale);
        let work_area_physical =
            ffmpegfreeui_rs_platform::window_area::work_area_physical(self.native_window_handle)
                .map(|area| {
                    egui::Rect::from_min_max(
                        egui::pos2(area.left as f32, area.top as f32),
                        egui::pos2(area.right as f32, area.bottom as f32),
                    )
                });
        self.viewport_rect_ppp = Some(current_ppp);
        ViewportMetrics {
            inner_points,
            outer_size_points,
            outer_origin_physical,
            ppp: current_ppp,
            native_ppp,
            zoom,
            mode,
            monitor_points,
            work_area_physical,
        }
    }

    /// 执行协调器返回的窗口命令（先 `InnerSize`，再 `MinInnerSize`，需要时补偿 `OuterPosition`）。
    fn apply_scale_action(&self, ctx: &egui::Context, action: ScaleAction) {
        let ScaleAction::ApplyWindow {
            inner_points,
            min_points,
            outer_origin_physical,
        } = action
        else {
            return;
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(inner_points));
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min_points));
        if let Some(origin) = outer_origin_physical {
            let ppp = ctx.pixels_per_point();
            if ppp.is_finite() && ppp > 0.0 {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                    origin.x / ppp,
                    origin.y / ppp,
                )));
            }
        }
        ctx.request_repaint();
    }

    /// 窗口尺寸/位置变化超过 1px 时落盘 `data/ui-layout.json`（节流 500ms，拖动不刷盘）。
    ///
    /// 只在协调器判定普通、稳定、非过渡时写入：最大化/全屏、过渡帧与截图模式不写，
    /// 避免把最大化尺寸或中间状态写成普通布局。尺寸写逻辑工作区；位置写外框左上角物理像素
    /// （Wayland 等无外框位置时只更新尺寸、保留旧 `x/y`）。
    fn persist_window_layout(&mut self, metrics: &ViewportMetrics) {
        let Some((workspace, origin)) = self.window_scale.persistable(metrics) else {
            return;
        };
        if !workspace.x.is_finite() || !workspace.y.is_finite() {
            return;
        }
        let pos = origin
            .filter(|origin| origin.x.is_finite() && origin.y.is_finite())
            .map(|origin| (origin.x, origin.y));
        let current = WindowLayout {
            w: workspace.x,
            h: workspace.y,
            x: pos.map_or(0.0, |(x, _)| x),
            y: pos.map_or(0.0, |(_, y)| y),
            pos_physical: true,
        };
        if let Some(saved) = self.layout_saved {
            let same_size = (saved.w - current.w).abs() < 1.0 && (saved.h - current.h).abs() < 1.0;
            let same_pos =
                pos.is_none_or(|(x, y)| (saved.x - x).abs() < 1.0 && (saved.y - y).abs() < 1.0);
            // 旧文件位置是 egui 点：数值碰巧相同也要写一次升级为物理单位（拿不到位置时除外）。
            let same_unit = saved.pos_physical || pos.is_none();
            if same_size && same_pos && same_unit {
                return;
            }
        }
        let now = std::time::Instant::now();
        if self
            .layout_saved_at
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(500))
        {
            return;
        }
        match ui_layout::save_window(&self.state.data.root, (workspace.x, workspace.y), pos) {
            Ok(()) => {
                self.layout_saved = Some(current);
                self.layout_saved_at = Some(now);
            }
            Err(error) => {
                if !self.layout_save_failed {
                    self.layout_save_failed = true;
                    eprintln!("[ffmpegfreeui-rs][窗口] 保存 ui-layout.json 失败：{error}");
                }
            }
        }
    }

    /// 主窗口创建后安装 Windows 原生拖放钩子：UIPI 放行 + `WM_DROPFILES` 接收。
    ///
    /// UI crate 内 `#![forbid(unsafe_code)]`，Win32 调用放在平台层
    /// [`ffmpegfreeui_rs_platform::window_drag`]；这里只用安全 API 取 HWND
    /// （`eframe::Frame` 实现 `HasWindowHandle`，wgpu 后端已由工作区默认特性启用）。
    fn install_native_drop_hook(&mut self, frame: &eframe::Frame) {
        if self.native_drop_installed {
            return;
        }
        self.native_drop_installed = true;
        #[cfg(target_os = "windows")]
        {
            use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = frame.window_handle()
                && let RawWindowHandle::Win32(win32) = handle.as_raw()
            {
                let hwnd = win32.hwnd.get();
                // 记录主窗口句柄：窗口缩放协调器的平台工作区查询（MonitorFromWindow）使用。
                self.native_window_handle = Some(hwnd);
                ffmpegfreeui_rs_platform::window_drag::install(hwnd);
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = frame;
    }

    /// 应用主题（启动/设置变化/系统主题变化后调用）。
    fn apply_theme(&mut self, ctx: &egui::Context) {
        let mut theme = crate::theme::Theme::for_mode_ctx(ctx, self.state.settings.ui.theme);
        // 截图模式关闭动画，保证首帧就是稳定终态（入场动画不污染截图验收）。
        theme.animations = self.state.settings.ui.animations && self.state.screenshot.is_none();
        self.state.theme = theme;
        theme.apply(ctx, self.state.scale);
        self.applied_scale = self.state.scale;
        ctx.request_repaint();
    }

    // ------------------------------------------------------------------
    // 主窗口外壳
    // ------------------------------------------------------------------

    /// 自绘标题栏：图标 + 居中「标题 + CPU/RAM/GPU」单串 + 35×42 圆角按钮 + 拖动/双击最大化。
    fn show_titlebar(&mut self, ui: &mut egui::Ui) {
        let theme = self.state.theme;
        let ctx = ui.ctx().clone();
        let caption_text = titlebar_caption_text(&self.state);
        let active = ctx.input(|input| input.viewport().focused.unwrap_or(true));
        let maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
        let mut actions: Vec<TitlebarAction> = Vec::new();

        egui::Panel::top("ffmpegfreeui-rs-titlebar")
            .exact_size(theme.titlebar_height)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(if active {
                        theme.titlebar
                    } else {
                        theme.titlebar_inactive
                    })
                    .inner_margin(egui::Margin::symmetric(CAPTION_PADDING as i8, 0)),
            )
            .show(ui, |ui| {
                let rect = ui.max_rect();
                let painter = ui.painter();

                // ---- 左侧：应用图标（rect 已含 CaptionPadding 5，只额外加 IconPadding.left 4）----
                let icon_rect = caption_icon_rect(rect);
                widgets::paint_app_icon(painter, icon_rect);

                // ---- 居中：标题 + CPU/RAM/GPU 合并单串（TitleAlign=Center，Silver）----
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    &caption_text,
                    egui::FontId::proportional(theme.font_body),
                    if active {
                        theme.text
                    } else {
                        theme.caption_inactive_text
                    },
                );

                // ---- 右侧：窗口按钮（最小化 / 最大化 / 关闭，各 35×42）----
                let button_width = CAPTION_BUTTON_WIDTH;
                let height = rect.height();
                let close_rect = egui::Rect::from_min_size(
                    egui::pos2(rect.right() - button_width, rect.top()),
                    egui::vec2(button_width, height),
                );
                let maximize_rect = close_rect.translate(egui::vec2(-button_width, 0.0));
                let minimize_rect = maximize_rect.translate(egui::vec2(-button_width, 0.0));

                for (kind, button_rect) in [
                    (WindowButton::Minimize, minimize_rect),
                    (WindowButton::Maximize, maximize_rect),
                    (WindowButton::Close, close_rect),
                ] {
                    let response = ui.interact(
                        button_rect,
                        egui::Id::unique(("titlebar-button", kind)),
                        egui::Sense::click(),
                    );
                    paint_window_button(
                        ui,
                        &theme,
                        button_rect,
                        kind,
                        response.hovered(),
                        response.is_pointer_button_down_on(),
                        active,
                        maximized,
                    );
                    if response.clicked() {
                        actions.push(match kind {
                            WindowButton::Minimize => TitlebarAction::Minimize,
                            WindowButton::Maximize => TitlebarAction::ToggleMaximize,
                            WindowButton::Close => TitlebarAction::Close,
                        });
                    }
                    if response.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                }

                // ---- 拖动区域（按钮左侧全部区域）：拖动窗口 / 双击最大化 ----
                let drag_rect = egui::Rect::from_min_max(
                    rect.left_top(),
                    egui::pos2(minimize_rect.left() - 4.0, rect.bottom()),
                );
                let drag = ui.interact(
                    drag_rect,
                    egui::Id::unique("titlebar-drag"),
                    egui::Sense::click_and_drag(),
                );
                if drag.drag_started() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if drag.double_clicked() {
                    actions.push(TitlebarAction::ToggleMaximize);
                }

                // 窗口边框 token(LakeUI ThisIsYourWindow.BorderColor / BorderInactiveColor)。
                ui.painter().hline(
                    rect.x_range(),
                    rect.bottom() - 0.5,
                    egui::Stroke::new(1.0, titlebar_border_color(&theme, active)),
                );
            });

        for action in actions {
            match action {
                TitlebarAction::Minimize => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                TitlebarAction::ToggleMaximize => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                TitlebarAction::Close => {
                    // 统一走 request_quit（有运行/暂停任务先确认，再保存队列/设置）。
                    self.request_quit(&ctx);
                }
            }
        }
    }

    /// 左侧一级导航：搜索框 + 分组 + 分隔线 + 页面项 + 选中条。
    fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        let theme = self.state.theme;
        let filter = self.state.nav_filter.clone();
        // 编码队列导航项按 3FUI `FormMain_v6.vb:142-145` 追加进行中任务数量。
        let running_or_paused = self.running_or_paused_tasks();
        egui::Panel::left("ffmpegfreeui-rs-sidebar")
            .exact_size(theme.sidebar_width)
            .resizable(false)
            .show_separator_line(false)
            .frame(sidebar_frame(&theme))
            .show(ui, |ui| {
                // 3FUI：搜索框 180×30 @ (10,10)，然后 10px 间距后首项 y=50。
                ui.spacing_mut().item_spacing.y = 0.0;
                widgets::search_field(
                    ui,
                    "nav-search",
                    &mut self.state.nav_filter,
                    "搜索选项卡标题",
                    180.0,
                );
                ui.add_space(10.0);
                let nav_scroll = egui::ScrollArea::vertical()
                    .id_salt("ffmpegfreeui-rs-main-nav")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for entry in crate::state::NAV {
                            match *entry {
                                NavEntry::Section(text) => widgets::nav_section(ui, text),
                                NavEntry::Separator => widgets::nav_separator(ui),
                                NavEntry::Page(page) => {
                                    let title = nav_label(page, running_or_paused);
                                    if crate::state::nav_filter_matches(&filter, page.title())
                                        && widgets::nav_item(ui, &title, page == self.state.page)
                                            .clicked()
                                    {
                                        self.state.navigate(page);
                                    }
                                }
                            }
                        }
                    });
                crate::wheel::record_scroll_target(
                    ui,
                    &nav_scroll,
                    crate::wheel::TargetKind::Rows,
                    theme.item_height,
                );
            });
    }

    /// 页面内容区总内边距。
    ///
    /// - 起始页 15；
    /// - 队列 0：工具条/表格自带内边距；
    /// - 参数面板 / 集成工具 / 软件设置 0：导航贴窗口左缘，内容区由页面内部提供 20px
    ///   内边距（`preset_panel` / `tools` / `settings` 的 `Frame`）；
    /// - 其余 20。
    fn page_content_padding(page: crate::state::Page) -> f32 {
        match page {
            crate::state::Page::Start => 15.0,
            crate::state::Page::Queue
            | crate::state::Page::ParameterPanel
            | crate::state::Page::Tools
            | crate::state::Page::Settings => 0.0,
            _ => 20.0,
        }
    }

    /// 内容区：按当前页面路由渲染。
    fn show_content(&mut self, ui: &mut egui::Ui) {
        let theme = self.state.theme;
        let padding = Self::page_content_padding(self.state.page);
        egui::CentralPanel::default()
            .frame(content_frame(&theme, padding))
            .show(ui, |ui| {
                crate::pages::render_page(self.state.page, &mut self.state, ui, &self.cmd_tx);
            });
        // 深色画布为实色 #181818；浅色保留半透明画布 token，让既有背景图继续透出。
    }

    /// 截图/演示钩子与选择器浮窗：任务日志 / 查看参数 / 可视化媒体流选择器。
    ///
    /// 任务日志/查看参数仅在 `--page queue-log|queue-view-params` 的演示态渲染；
    /// 媒体流选择器在 `AppState::stream_selector.open` 时每帧渲染（跨页面保持）。
    /// `FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO=1` 仅截图模式或 `--page preset-panel/stream-selector`
    /// 注入时生效（普通运行忽略并记录一次），自动注入多轨演示数据并打开。
    fn show_demo_windows(&mut self, ctx: &egui::Context) {
        if !self.state.stream_selector.demo_injected
            && std::env::var("FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO")
                .is_ok_and(|value| value.trim() == "1")
        {
            if self.stream_selector_demo_allowed {
                let _ = self.state.apply_page_id("preset-panel/stream-selector");
            } else if !self.stream_selector_demo_env_warned {
                self.stream_selector_demo_env_warned = true;
                eprintln!(
                    "[ffmpegfreeui-rs][忽略] FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO=1 仅在截图模式或 \
                     --page preset-panel/stream-selector 演示注入时生效；普通运行不打开演示窗口"
                );
            }
        }
        let theme = self.state.theme;
        if let Some(mut window) = self.state.demo_queue_log_window.take() {
            let data = self.state.demo_queue_log_data.clone();
            let _ = crate::pages::queue_log::show(ctx, theme, &mut window, data.as_ref());
            self.state.demo_queue_log_window = Some(window);
        }
        if let Some(mut window) = self.state.demo_queue_params_window.take() {
            let task = self.state.demo_queue_params_task.clone();
            let _ = crate::pages::queue_view_params::show(ctx, theme, &mut window, task.as_ref());
            self.state.demo_queue_params_window = Some(window);
        }
        crate::pages::preset_panel::stream_selector::show(&mut self.state, ctx, &self.cmd_tx);
    }

    /// 浮层：通知、确认模态、拖放提示。
    fn show_overlays(&mut self, ctx: &egui::Context) {
        // 用户点「不再提示」→ 写入设置并静默持久化（失败时才提示错误）。
        let suppressed_notices = widgets::show_notifications(ctx, &mut self.state.notifications);
        if apply_suppressed_notices(&mut self.state, suppressed_notices) {
            persist_settings(&mut self.state);
        }

        // Critical 错误模态（阻塞式，单「确定」）；文案由 app 事件逐字传入。
        if let Some(dialog) = self.state.error_dialog.clone()
            && widgets::show_error_modal(ctx, &dialog).is_some()
        {
            self.state.dismiss_error_dialog();
        }

        // 信息模态（`-test` 的「哔哔」；阻塞式，单「确定」）。
        if let Some(dialog) = self.state.message_dialog.clone()
            && widgets::show_message_modal(ctx, &dialog).is_some()
        {
            self.state.dismiss_message_dialog();
        }

        // 报错新手引导（3 个免打扰档 + 关闭）：错误/信息/确认模态优先，避免同时叠加多个模态。
        if self.state.error_dialog.is_none()
            && self.state.message_dialog.is_none()
            && self.state.confirm.is_none()
            && let Some(guide) = self.state.notice_guide.clone()
            && let Some(choice) = widgets::show_error_guide_modal(ctx, &guide)
        {
            self.state.dismiss_error_guide();
            if apply_notice_guide_choice(&mut self.state, &guide.key, choice) {
                persist_settings(&mut self.state);
            }
        }

        if let Some(dialog) = self.state.confirm.clone() {
            match widgets::show_confirm_modal(ctx, &dialog) {
                Some(true) => {
                    self.state.confirm = None;
                    match dialog.action {
                        ConfirmAction::Quit => {
                            // 3FUI `其他初始化.vb:150-158`：确认退出后先立即保存队列。
                            match quit_transition(
                                ConfirmAction::Quit,
                                self.save_queue_before_quit(),
                            ) {
                                QuitTransition::Close => self.finish_quit(ctx),
                                QuitTransition::PromptSaveFailure(error) => {
                                    self.quit_flow = QuitFlow::SaveFailed;
                                    self.state.confirm(save_queue_failed_dialog(&error));
                                }
                                QuitTransition::Cancel => {
                                    self.quit_flow = QuitFlow::Idle;
                                }
                            }
                        }
                        ConfirmAction::QuitIgnoreSaveError => self.finish_quit(ctx),
                        ConfirmAction::FreeMemory => {
                            ctx.forget_all_images();
                            self.state.info("已清理图像/纹理缓存");
                        }
                        ConfirmAction::SuppressQueueSelfRecoveryNotice => {
                            // “不再提示”：写入 suppressed_notices 并立即持久化设置。
                            if self.state.suppress_self_recovery_startup_notice() {
                                persist_settings(&mut self.state);
                            }
                        }
                        ConfirmAction::None => {}
                    }
                }
                Some(false) => {
                    // 取消退出/保存失败弹窗的「否」：回到空闲，不关闭。
                    if quit_cancel_resets_flow(dialog.action) {
                        self.quit_flow = QuitFlow::Idle;
                    }
                    self.state.confirm = None;
                }
                None => {}
            }
        }

        // 拖放提示：鼠标拖文件进入窗口时显示。
        let has_hovered_files = ctx.input(|input| !input.raw.hovered_files.is_empty());
        if has_hovered_files {
            egui::Area::new(egui::Id::unique("ffmpegfreeui-rs-drop-hint"))
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .order(egui::Order::Foreground)
                .interactable(false)
                .show(ctx, |ui| {
                    let theme = self.state.theme;
                    egui::Frame::NONE
                        .fill(theme.card_elevated)
                        .stroke(egui::Stroke::new(1.0, theme.accent))
                        .corner_radius(egui::CornerRadius::same(theme.radius_dialog))
                        .inner_margin(egui::Margin::same(24))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("松开鼠标：把文件加入「准备文件」列表")
                                    .size(theme.font_title)
                                    .strong()
                                    .color(theme.text_strong),
                            );
                        });
                });
        }
    }

    /// 自定义窗口无系统装饰，这里给左/右/下/左下/右下边缘加缩放热区。
    fn install_resize_handles(ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        let border = 5.0;
        let titlebar = 42.0;
        let handles: [(egui::ResizeDirection, egui::Rect, egui::CursorIcon); 5] = [
            (
                egui::ResizeDirection::West,
                egui::Rect::from_min_max(
                    egui::pos2(rect.left(), rect.top() + titlebar),
                    egui::pos2(rect.left() + border, rect.bottom() - border),
                ),
                egui::CursorIcon::ResizeHorizontal,
            ),
            (
                egui::ResizeDirection::East,
                egui::Rect::from_min_max(
                    egui::pos2(rect.right() - border, rect.top() + titlebar),
                    egui::pos2(rect.right(), rect.bottom() - border),
                ),
                egui::CursorIcon::ResizeHorizontal,
            ),
            (
                egui::ResizeDirection::South,
                egui::Rect::from_min_max(
                    egui::pos2(rect.left() + border, rect.bottom() - border),
                    egui::pos2(rect.right() - border, rect.bottom()),
                ),
                egui::CursorIcon::ResizeVertical,
            ),
            (
                egui::ResizeDirection::SouthWest,
                egui::Rect::from_min_max(
                    egui::pos2(rect.left(), rect.bottom() - border),
                    egui::pos2(rect.left() + border, rect.bottom()),
                ),
                egui::CursorIcon::ResizeSouthWest,
            ),
            (
                egui::ResizeDirection::SouthEast,
                egui::Rect::from_min_max(
                    egui::pos2(rect.right() - border, rect.bottom() - border),
                    egui::pos2(rect.right(), rect.bottom()),
                ),
                egui::CursorIcon::ResizeSouthEast,
            ),
        ];
        for (index, (direction, handle_rect, cursor)) in handles.into_iter().enumerate() {
            let response = ui.interact(
                handle_rect,
                egui::Id::unique(("ffmpegfreeui-rs-resize-handle", index)),
                egui::Sense::drag(),
            );
            if response.hovered() {
                ctx.set_cursor_icon(cursor);
            }
            if response.drag_started() {
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
            }
        }
    }
}

/// 本帧滚轮策略：仅当原始输入含滚轮事件时读取平台设置（避免无滚轮帧无谓系统调用）。
fn wheel_policy_for_raw_input(raw_input: &egui::RawInput) -> WheelScrollLines {
    if raw_input
        .events
        .iter()
        .any(|event| matches!(event, egui::Event::MouseWheel { .. }))
    {
        ffmpegfreeui_rs_platform::input::wheel_scroll_lines()
    } else {
        WheelScrollLines::Unknown
    }
}

/// 应用滚轮策略与目标改写（`App::raw_input_hook` 的接线实现；无头测试复用同一入口）。
pub(crate) fn apply_wheel_raw_input(
    ctx: &egui::Context,
    raw_input: &mut egui::RawInput,
    policy: WheelScrollLines,
) {
    crate::wheel::process_raw_input(ctx, raw_input, policy);
}

impl eframe::App for FfmpegFreeuiRsApp {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let policy = wheel_policy_for_raw_input(raw_input);
        apply_wheel_raw_input(ctx, raw_input, policy);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe 在最小化/遮挡时只调用 `logic`（不调用 `ui`）：关闭拦截必须两处都处理，
        // 否则窗口关闭会绕过退出确认/队列保存直接退出（shared 去重门避免同帧重复处理）。
        self.handle_close_request(ctx);
        // 最小化/遮挡时任务仍在跑：队列轮询（通知 + 系统休眠抑制）也要继续跟随状态，
        // 否则任务结束/暂停后 inhibitor 会一直保留；节流保证同帧只执行一次。
        self.queue_watch.poll(&mut self.state);
        self.state.expire_batch_add_pending();
        // 隐藏时 eframe 不再调用 `ui`，由 `logic` 主动安排下一次轮询：任务结束/暂停后
        // 及时释放 inhibitor（3FUI WinForms 消息泵在最小化时同样处理任务事件）。
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn on_exit(&mut self) {
        // eframe 关窗兜底：释放系统休眠抑制，避免遗留 systemd-inhibit/caffeinate 子进程。
        power::shutdown();
        // 应用退出时取消仍在运行的 FFmpeg 版本扫描（后台线程尽快结束子进程/回收）。
        self.state.ffmpeg_versions.leave();
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // 截图模式：首帧把光标停在窗口角落，避免鼠标悬停 tooltip 混入验收截图。
        if self.state.screenshot.is_some() && !self.screenshot_cursor_parked {
            self.screenshot_cursor_parked = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorPosition(egui::pos2(4.0, 4.0)));
        }

        // 先处理窗口关闭请求（取消关闭 + 退出确认），再渲染本帧。
        self.handle_close_request(&ctx);

        // 安装 Windows 原生拖放钩子（UIPI）并记录主窗口句柄（窗口工作区查询用）。
        self.install_native_drop_hook(frame);
        // 所有表格（prepare/dyn_table）的列宽拖动提交统一落盘到 `<数据目录>/ui-layout.json`。
        crate::table_layout::set_persisted_table_root(&ctx, Some(self.state.data.root.as_path()));

        // 缩放/动画/主题模式/系统主题变化时重新解析并应用主题。
        let desired = crate::theme::Theme::for_mode_ctx(&ctx, self.state.settings.ui.theme);
        let scale_pending = (self.state.scale - self.applied_scale).abs() > f32::EPSILON;
        // 运行时 zoom 与设置不一致（键盘缩放/注入等）：按设置重施主题并协调一次窗口。
        let zoom_drift = (ctx.zoom_factor() - self.state.scale).abs() > f32::EPSILON;
        if scale_pending
            || zoom_drift
            || desired.palette != self.state.theme.palette
            || self.state.settings.ui.animations != self.state.theme.animations
        {
            self.apply_theme(&ctx);
        }
        if scale_pending || zoom_drift {
            // 设置提交/漂移纠正：normal workspace 保持不变，只记录目标 zoom；新 zoom 在下一
            // pass 生效后才由协调器发窗口命令（绝不在 set_zoom_factor 当帧用旧 ppp 发尺寸）。
            self.window_scale.request_scale(ScaleRequest {
                workspace: self.window_scale.normal_workspace(),
                target_zoom: self.state.scale,
            });
        }

        // 窗口缩放协调：最大化/全屏延迟到还原；普通窗口在 zoom 生效后校准/套用目标工作区；
        // 启动首帧同时恢复保存位置（旧逻辑点位置按当前 ppp 换算一次）。
        let hidden = ctx.input(|input| {
            let viewport = input.viewport();
            viewport.minimized == Some(true) || viewport.occluded == Some(true)
        });
        let mut metrics = None;
        if !hidden {
            let current = self.viewport_metrics(&ctx);
            let action = self.window_scale.observe(
                current,
                self.state.scale,
                self.state.screenshot.is_some(),
            );
            self.apply_scale_action(&ctx, action);
            if self.window_scale.take_min_workspace_conflict() {
                eprintln!(
                    "[ffmpegfreeui-rs][窗口] 当前显示器工作区无法容纳最小逻辑工作区（1184×661）：\
                     保持最小逻辑工作区并允许窗口超出工作区"
                );
            }
            metrics = Some(current);
        }

        self.background.ensure_textures(&ctx);
        // FFmpeg 版本管理页可见性：进入/离开驱动后台扫描（代次/取消由页面状态机管理）。
        let version_manager_visible = self.state.page == crate::state::Page::Settings
            && self.state.settings_page == SettingsPage::FfmpegVersions;
        if let Some(command) = self
            .state
            .sync_ffmpeg_versions_visibility(version_manager_visible)
        {
            let _ = self.cmd_tx.send(command);
        }
        self.drain_events();
        self.drain_commands();
        self.drain_app_ui_events(&ctx);
        self.state.expire_batch_add_pending();
        // 启动说明模态（3FUI `FormMain_v6_Shown`）：开关开启、未抑制、无其它模态时显示一次；
        // 启动错误模态优先，关闭后下一帧再尝试。截图模式/关闭状态不显示。
        if self.startup_notice_pending {
            if self.startup_notice_grace_frames > 0 {
                self.startup_notice_grace_frames -= 1;
            } else if !self.state.settings.queue.self_recovery_enabled
                || self
                    .state
                    .settings
                    .is_notice_silenced(crate::events::QUEUE_SELF_RECOVERY_NOTICE_KEY)
            {
                // 启动时开关关闭/已抑制：本会话不再显示（之后即使重新开启也要下次启动才提示）。
                self.startup_notice_pending = false;
            } else if self.state.maybe_show_self_recovery_startup_notice() {
                self.startup_notice_pending = false;
            }
        }
        self.handle_dropped_files(&ctx);
        self.queue_watch.poll(&mut self.state);

        // 背景铺底（必须在所有面板之前）。
        self.background.paint(ui, &self.state.theme);

        if self.system_chrome {
            // 系统标题栏：标题固定为应用名（仅首次发送），窗口操作全部交给系统。
            if !self.system_title_sent {
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(
                    ffmpegfreeui_rs_core::PRODUCT_NAME.to_owned(),
                ));
                self.system_title_sent = true;
            }
        } else {
            // 自绘标题栏（ThisIsYourWindow 常量化）。
            Self::install_resize_handles(ui);
            self.show_titlebar(ui);
        }

        self.show_sidebar(ui);
        self.show_content(ui);
        self.show_overlays(&ctx);
        self.show_demo_windows(&ctx);

        // 键盘焦点可见：egui 默认不绘制键盘焦点框，这里在所有浮层之后为当前焦点控件补一个
        // 2px 强调色焦点环（Foreground 层、不参与交互、不抢焦点）。
        crate::widgets::paint_keyboard_focus_ring(&ctx, &self.state.theme);

        // 窗口尺寸/位置持久化：只写普通、稳定、非过渡帧（变化超过 1px，节流 500ms）。
        if let Some(metrics) = metrics.as_ref() {
            self.persist_window_layout(metrics);
        }

        // 截图模式：渲染稳定后截图并退出；普通模式周期性重绘以接收监控事件。
        if self.screenshot.is_active() {
            self.screenshot.tick(&ctx);
            ctx.request_repaint();
        } else if self.window_scale.is_busy() {
            // resize 过渡/等待 apply：尽快重绘以收敛（最多 TRANSITION_FRAMES 帧）。
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

// ---------------------------------------------------------------------------
// 标题栏辅助
// ---------------------------------------------------------------------------

/// 一级侧栏壳体：深色为 3FUI 实色 `bg_nav_primary`（#303030，不再透明叠成 #2B2B2B）；
/// 浅色保留显式半透明面板 token，让既有浅色背景图仍可透出。
fn sidebar_frame(theme: &crate::theme::Theme) -> egui::Frame {
    let fill = if theme.is_light() {
        theme.translucent_panel()
    } else {
        theme.bg_nav_primary
    };
    egui::Frame::NONE
        .fill(fill)
        .inner_margin(egui::Margin::same(10))
}

/// 页面画布壳体：深色为 3FUI 实色 `bg`（#181818）；浅色保留显式半透明画布 token，
/// 不遮挡既有浅色背景图。`padding` 为页面内容总边距。
fn content_frame(theme: &crate::theme::Theme, padding: f32) -> egui::Frame {
    let margin = if padding <= 0.0 {
        egui::Margin::ZERO
    } else {
        egui::Margin::same(padding as i8)
    };
    let fill = if theme.is_light() {
        theme.bg_translucent
    } else {
        theme.bg
    };
    egui::Frame::NONE.fill(fill).inner_margin(margin)
}

/// 标题栏按钮动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TitlebarAction {
    Minimize,
    ToggleMaximize,
    Close,
}

/// 标题栏按钮类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum WindowButton {
    Minimize,
    Maximize,
    Close,
}

/// 应用 ffmpeg 能力探测结果（内部事件不产生 Notification，仅更新状态/错误字段）。
fn apply_capability_event(
    state: &mut AppState,
    paths: Option<ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths>,
    capabilities: Option<ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities>,
    error: Option<String>,
) {
    // 过期探测结果（Primary 在探测期间被改变）丢弃，避免旧构建的能力覆盖新选择。
    if let Some(event_paths) = &paths
        && let Some(current) = state.ffmpeg_paths.as_ref()
        && (event_paths.ffmpeg != current.ffmpeg || event_paths.ffprobe != current.ffprobe)
    {
        return;
    }
    // 3FUI 6.6.2：ffmpeg/ffprobe 缺失或路径失效时给出「怎么装/去哪设置」引导。
    // 仅探测失败触发；已有引导或已免打扰时 `show_error_guide` 自动忽略（不刷屏）。
    let guide = if capabilities.is_none() {
        error
            .as_deref()
            .map(|detail| events::ErrorGuide::ffmpeg_missing(Some(detail)))
    } else {
        None
    };
    state.capabilities_probing = false;
    // `ffmpeg_paths` 是 Primary 当前解析结果（由版本设置写入）；仅在尚未应用版本设置时
    // 用探测路径兜底，探测失败不清空 Primary 结果与运行时路径（供旧页面兼容）。
    if state.ffmpeg_paths.is_none() && paths.is_some() {
        state.ffmpeg_paths = paths;
    }
    state.capabilities = capabilities;
    state.capabilities_error = error;
    if let Some(guide) = guide {
        state.show_error_guide(guide);
    }
}

/// 标题栏图标矩形：3FUI `IconSize=24`、`IconPadding=4,0,0,0`，绝对 x = CaptionPadding 5 + 4 = 9。
///
/// 注意 `rect` 是标题栏 Panel 内容区（已扣掉 frame 的 CaptionPadding），这里只加 IconPadding，
/// 避免把 CaptionPadding 加两次（图标实测 x=14，此前会重复计入）。
#[must_use]
fn caption_icon_rect(rect: egui::Rect) -> egui::Rect {
    egui::Rect::from_min_size(
        egui::pos2(
            rect.left() + CAPTION_ICON_PADDING_LEFT,
            rect.center().y - CAPTION_ICON_SIZE * 0.5,
        ),
        egui::vec2(CAPTION_ICON_SIZE, CAPTION_ICON_SIZE),
    )
}

/// 3FUI `FormMain_v6.vb:78-83` 标题串：标题 + CPU/RAM/GPU 合并为一个居中字符串。
///
/// 分隔符固定 `"   |   "`；产品名为 ffmpegfreeui-rs（白名单差异）。
#[must_use]
fn titlebar_caption_text(state: &AppState) -> String {
    if !state.settings.ui.titlebar_status {
        return ffmpegfreeui_rs_core::PRODUCT_NAME.to_owned();
    }
    format!(
        "{}   |   {}",
        ffmpegfreeui_rs_core::PRODUCT_NAME,
        titlebar_status_text(state)
    )
}

/// 标题栏进程统计格式化（3FUI `FormMain_v6.vb:80-81` 口径）：
/// `CPU {进程CPU/核数:.1}%   |   RAM {RSS M} / {提交 M}   |   GPU …`。
#[must_use]
fn format_titlebar_metrics(
    cpu_percent: f64,
    ram_used_mib: u64,
    ram_commit_mib: u64,
    gpu: &str,
) -> String {
    format!("CPU {cpu_percent:.1}%   |   RAM {ram_used_mib}M / {ram_commit_mib}M   |   {gpu}")
}

/// 状态部分（3FUI 格式）：优先进程级 CPU/RAM（Linux `/proc` 近似 Windows 私有工作集/提交），
/// 无进程快照时回退系统级并保持可用（不编造）。
#[must_use]
fn titlebar_status_text(state: &AppState) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let Some(sample) = &state.sample else {
        return "CPU --   |   RAM --M / --M   |   GPU --".to_owned();
    };
    let cores = sample.cpu.per_core.len().max(1) as f64;
    let gpu = match &sample.gpu {
        GpuSnapshot::Unavailable => "GPU --".to_owned(),
        GpuSnapshot::Nvidia {
            utilization_percent,
            memory_used_bytes,
            ..
        } => format!(
            "GPU {utilization_percent:.1}% {:.0}M",
            *memory_used_bytes as f64 / MB
        ),
        GpuSnapshot::Amd {
            busy_percent,
            vram_used_bytes,
            ..
        } => match vram_used_bytes {
            Some(used) => format!("GPU {busy_percent:.1}% {:.0}M", *used as f64 / MB),
            None => format!("GPU {busy_percent:.1}%"),
        },
        GpuSnapshot::Intel {
            utilization_percent,
            memory_shared_bytes,
            memory_dedicated_bytes,
            ..
        } => format!(
            "GPU {utilization_percent:.1}% {:.0}M",
            memory_shared_bytes.saturating_add(*memory_dedicated_bytes) as f64 / MB
        ),
    };
    // 3FUI MainAppUsageCounter：进程 CPU（0-100 口径）+ RAM 私有活动工作集/提交。
    let (cpu, ram_used, ram_commit) = match state.process_sample.as_ref() {
        Some(process) => (
            (process.cpu_percent / cores).clamp(0.0, 100.0),
            process.rss_bytes / (1024 * 1024),
            process.commit_bytes / (1024 * 1024),
        ),
        // 回退：系统级占用（标志进程统计不可用，白名单）。
        None => (
            sample.cpu.total,
            (sample.mem.used_bytes() as f64 / MB) as u64,
            (sample.mem.total_bytes as f64 / MB) as u64,
        ),
    };
    format_titlebar_metrics(cpu, ram_used, ram_commit, &gpu)
}

/// 标题栏底边（窗口/内边框）颜色：活动 `window_border`，失焦 `window_border_inactive`。
///
/// LakeUI `ThisIsYourWindow.vb:1305` BorderColor 默认 `(60,60,60)`、
/// `:1323` BorderInactiveColor 默认 `(40,40,40)`；浅色按 3FUI 边框规则映射 `#707070`。
fn titlebar_border_color(theme: &crate::theme::Theme, active: bool) -> egui::Color32 {
    if active {
        theme.window_border
    } else {
        theme.window_border_inactive
    }
}

/// 绘制窗口按钮（3FUI ThisIsYourWindow：35×42、圆角 5、token 底色/符号）。
#[allow(clippy::too_many_arguments)]
fn paint_window_button(
    ui: &egui::Ui,
    theme: &crate::theme::Theme,
    rect: egui::Rect,
    kind: WindowButton,
    hovered: bool,
    pressed: bool,
    active: bool,
    maximized: bool,
) {
    let painter = ui.painter();
    let fill = if kind == WindowButton::Close {
        if pressed {
            Some(theme.danger)
        } else if hovered {
            Some(theme.close_button_hover_bg)
        } else {
            None
        }
    } else if pressed {
        Some(theme.caption_button_pressed_bg)
    } else if hovered {
        Some(theme.caption_button_hover_bg)
    } else {
        None
    };
    if let Some(fill) = fill {
        painter.rect_filled(
            rect,
            egui::CornerRadius::same(theme.caption_button_radius),
            fill,
        );
    }
    let symbol_color = if kind == WindowButton::Close && (hovered || pressed) {
        theme.text_inverse
    } else if hovered || pressed {
        theme.text_strong
    } else if active {
        theme.caption_button_glyph
    } else {
        theme.caption_inactive_text
    };
    let stroke = egui::Stroke::new(CAPTION_GLYPH_STROKE, symbol_color);
    let center = rect.center();
    let half = CAPTION_GLYPH_HALF;
    match kind {
        WindowButton::Minimize => {
            painter.hline(
                egui::Rangef::new(center.x - half, center.x + half),
                center.y + 1.0,
                stroke,
            );
        }
        WindowButton::Maximize => {
            if maximized {
                // 还原：两个错位方框。
                painter.rect_stroke(
                    egui::Rect::from_min_max(
                        egui::pos2(center.x - half + 1.5, center.y - half),
                        egui::pos2(center.x + half, center.y + half - 1.5),
                    ),
                    egui::CornerRadius::same(1),
                    stroke,
                    egui::StrokeKind::Inside,
                );
                painter.rect_stroke(
                    egui::Rect::from_min_max(
                        egui::pos2(center.x - half, center.y - half + 1.5),
                        egui::pos2(center.x + half - 1.5, center.y + half),
                    ),
                    egui::CornerRadius::same(1),
                    stroke,
                    egui::StrokeKind::Inside,
                );
            } else {
                painter.rect_stroke(
                    egui::Rect::from_min_max(
                        egui::pos2(center.x - half, center.y - half),
                        egui::pos2(center.x + half, center.y + half),
                    ),
                    egui::CornerRadius::same(1),
                    stroke,
                    egui::StrokeKind::Inside,
                );
            }
        }
        WindowButton::Close => {
            painter.line_segment(
                [
                    egui::pos2(center.x - half, center.y - half),
                    egui::pos2(center.x + half, center.y + half),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(center.x + half, center.y - half),
                    egui::pos2(center.x - half, center.y + half),
                ],
                stroke,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 后台线程
// ---------------------------------------------------------------------------

/// 可执行文件所在目录（ffmpeg 探测的「程序目录」优先级之一）。
/// 后台系统监控线程（每 1s 采样一次，发送 [`UiEvent::SystemSample`]）。
fn spawn_monitor_thread(tx: Sender<UiEvent>) {
    std::thread::spawn(move || {
        let mut monitor = Monitor::new();
        loop {
            let sample = monitor.sample();
            if tx.send(UiEvent::SystemSample(sample)).is_err() {
                break;
            }
            // 3FUI 标题栏 CPU/RAM 为进程级(MainAppUsageCounter)；Linux 用 /proc 采样本进程。
            let process = monitor.sample_process(std::process::id());
            if tx.send(UiEvent::ProcessSample(process)).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// 后台 ffmpeg 能力探测线程（使用 Primary 解析快照）。
fn spawn_capability_probe(
    tx: Sender<UiEvent>,
    paths: ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths,
) {
    std::thread::spawn(move || {
        let event = match ffmpeg::probe(&paths) {
            Ok(capabilities) => UiEvent::Capabilities {
                paths: Some(paths),
                capabilities: Some(capabilities),
                error: None,
            },
            Err(error) => UiEvent::Capabilities {
                // 失败也带探测路径：应用层据此识别过期探测。
                paths: Some(paths),
                capabilities: None,
                error: Some(error.to_string()),
            },
        };
        let _ = tx.send(event);
    });
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Page;
    use ffmpegfreeui_rs_core::settings::{Settings, WindowChromeMode};
    use ffmpegfreeui_rs_platform::monitor::{CpuSnapshot, MemSnapshot};

    fn test_state() -> AppState {
        AppState::new(
            DataPaths::from_root("/tmp/ffmpegfreeui-rs-app-test"),
            Settings::default(),
        )
    }

    fn sample_with(
        cpu: f64,
        used: u64,
        total: u64,
        gpu: GpuSnapshot,
    ) -> ffmpegfreeui_rs_platform::monitor::SystemSample {
        let gpus = vec![gpu.clone()];
        ffmpegfreeui_rs_platform::monitor::SystemSample {
            cpu: CpuSnapshot {
                per_core: Vec::new(),
                total: cpu,
                timestamp: std::time::Instant::now(),
            },
            mem: MemSnapshot {
                total_bytes: total,
                available_bytes: total.saturating_sub(used),
                ..MemSnapshot::default()
            },
            gpu,
            gpus,
            gpu_engines: vec![Vec::new()],
        }
    }

    #[test]
    fn titlebar_icon_starts_at_absolute_x9() {
        // Panel 内容 rect 左边缘 = CaptionPadding 5；图标只再加 IconPadding.left 4 → 绝对 x=9。
        let content_rect =
            egui::Rect::from_min_size(egui::pos2(5.0, 0.0), egui::vec2(1174.0, 42.0));
        let icon = caption_icon_rect(content_rect);
        assert!(
            (icon.left() - 9.0).abs() < 0.01,
            "图标 x 应为 9：{}",
            icon.left()
        );
        assert!((icon.width() - 24.0).abs() < 0.01);
    }

    #[test]
    fn titlebar_background_is_opaque_3fui_303030() {
        let theme = crate::theme::Theme::default();
        let color = theme.translucent_titlebar();
        assert_eq!(color, egui::Color32::from_rgb(0x30, 0x30, 0x30));
        assert_eq!(color.a(), 255, "标题栏底色必须不透明");
    }

    #[test]
    fn shell_frames_use_solid_dark_tokens_and_keep_light_background_bleed() {
        let dark = crate::theme::Theme::dark();
        assert_eq!(
            sidebar_frame(&dark).fill,
            egui::Color32::from_rgb(0x30, 0x30, 0x30)
        );
        assert_eq!(
            dark.bg_nav_secondary,
            egui::Color32::from_rgb(0x24, 0x24, 0x24)
        );
        assert_eq!(
            content_frame(&dark, 0.0).fill,
            egui::Color32::from_rgb(0x18, 0x18, 0x18)
        );
        assert_eq!(sidebar_frame(&dark).fill.a(), 255, "深色一级栏必须实色");
        assert_eq!(dark.bg_nav_secondary.a(), 255, "深色二级栏必须实色");
        assert_eq!(content_frame(&dark, 20.0).fill.a(), 255, "深色画布必须实色");
        assert_eq!(
            content_frame(&dark, 20.0).inner_margin,
            egui::Margin::same(20)
        );
        assert_eq!(content_frame(&dark, 0.0).inner_margin, egui::Margin::ZERO);

        // 浅色背景图是既有功能：保留显式半透明面板/画布 token 透出，不套用深色实色。
        let light = crate::theme::Theme::light();
        assert_eq!(sidebar_frame(&light).fill, light.translucent_panel());
        assert_eq!(content_frame(&light, 20.0).fill, light.bg_translucent);
        assert!(sidebar_frame(&light).fill.a() < 255);
        assert!(content_frame(&light, 20.0).fill.a() < 255);
        assert_eq!(light.bg_nav_secondary.a(), 255);
    }

    #[test]
    fn titlebar_process_metrics_use_process_cpu_and_ram() {
        // 8 核进程 CPU 40% → 5.0%（3FUI 0-100 口径）；RAM 用 RSS/提交 MiB。
        let mut state = test_state();
        let mut sample = sample_with(
            10.0,
            512 * 1024 * 1024,
            1024 * 1024 * 1024,
            GpuSnapshot::Unavailable,
        );
        sample.cpu.per_core = (0..8)
            .map(|index| ffmpegfreeui_rs_platform::monitor::CoreUsage {
                index,
                usage_percent: 1.25,
            })
            .collect();
        state.sample = Some(sample);
        state.process_sample = Some(ffmpegfreeui_rs_platform::monitor::ProcessSnapshot {
            pid: std::process::id(),
            cpu_percent: 40.0,
            rss_bytes: 200 * 1024 * 1024,
            commit_bytes: 300 * 1024 * 1024,
            gpu_percent: None,
        });
        let text = titlebar_status_text(&state);
        assert!(text.contains("CPU 5.0%"), "实际：{text}");
        assert!(text.contains("RAM 200M / 300M"), "实际：{text}");
        assert!(
            !text.contains("512M"),
            "应使用进程 RAM 而非系统 RAM：{text}"
        );
        assert_eq!(
            format_titlebar_metrics(5.0, 200, 300, "GPU --"),
            "CPU 5.0%   |   RAM 200M / 300M   |   GPU --"
        );
    }

    #[test]
    fn quiet_internal_app_events_do_not_notify() {
        use crate::events::{AppUiEvent, PanelPatch};
        let mut state = test_state();
        // StartupArgs：内部事件，不通知、不改状态。
        assert_eq!(
            apply_quiet_app_ui_event(
                &mut state,
                &AppUiEvent::StartupArgsReceived {
                    summary: "参数面板剪辑区间".to_owned(),
                },
            ),
            Some(QuietInternalEvent::StartupArgs)
        );
        assert!(state.notifications.is_empty());
        // PanelPatch：应用状态但绝不弹通知。
        let patch = PanelPatch {
            in_point: Some("00:00:01".to_owned()),
            out_point: None,
            clip_edit_method: ffmpegfreeui_rs_core::preset::EditMethod::Rough,
        };
        assert_eq!(
            apply_quiet_app_ui_event(&mut state, &AppUiEvent::PanelPatch(patch)),
            Some(QuietInternalEvent::PanelPatch)
        );
        assert_eq!(state.preset.clip_start, "00:00:01");
        assert!(state.notifications.is_empty());
        // Shutdown：返回退出流程标记，不通知。
        assert_eq!(
            apply_quiet_app_ui_event(
                &mut state,
                &AppUiEvent::ShutdownRequested {
                    reason: "后端请求退出".to_owned(),
                },
            ),
            Some(QuietInternalEvent::Shutdown)
        );
        assert!(state.notifications.is_empty());
    }

    /// 批量结果测试的假桥：只记录请求，不启动 worker/不改全局桥。
    struct BatchTestBridge {
        requests: std::sync::Mutex<Vec<crate::pages::queue::QueueBatchAddRequest>>,
    }

    impl BatchTestBridge {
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

    impl crate::pages::queue::QueueBridge for BatchTestBridge {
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

    fn batch_app_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-app-batch-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        AppState::new(DataPaths::from_root(root), Settings::default())
    }

    fn batch_anchor(x: f32) -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(x, 40.0), egui::vec2(600.0, 300.0))
    }

    /// 准备页成功结果（count>0）→ 清空准备列表/选择、切到队列页、共享成功提示。
    #[test]
    fn prepare_success_clears_and_switches() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = batch_app_state("prepare-success");
        state.navigate(Page::Prepare);
        state.prepared_files = vec![
            crate::state::PreparedFile::from_path(PathBuf::from("/videos/a.mp4")),
            crate::state::PreparedFile::from_path(PathBuf::from("/videos/b.mkv")),
        ];
        state.prepared_selected = Some(1);
        state.prepare_list_anchor = Some(batch_anchor(10.0));
        state.queue_list_anchor = Some(batch_anchor(20.0));
        let bridge = BatchTestBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Prepare,
                vec!["/videos/a.mp4".to_owned(), "/videos/b.mkv".to_owned()],
                true,
            )
            .expect("应登记 pending");
        assert!(state.prepare_join_pending());

        assert!(apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::Added { count: 2 },
        ));

        assert!(!state.prepare_join_pending(), "结果到达后必须解除 pending");
        assert!(state.prepared_files.is_empty(), "成功后必须清空准备列表");
        assert!(state.prepared_selected.is_none(), "成功后必须清空选择");
        assert_eq!(state.page, Page::Queue, "成功后必须切到编码队列页");
        let notice = state.notifications.back().expect("应有成功提示");
        assert_eq!(notice.level, crate::events::NotificationLevel::Success);
        assert_eq!(notice.text, "已将 2 个文件加入编码队列");
        assert_eq!(notice.ttl, crate::state::BATCH_ADD_SUCCESS_TIP_TTL);
        assert_eq!(notice.anchor, state.queue_list_anchor);
        assert_eq!(bridge.requests().len(), 1);
    }

    /// 准备页缺失结果 → 保留列表/选择/页面，展示共享缺失提示（约 2.6s）。
    #[test]
    fn prepare_missing_keeps_list() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = batch_app_state("prepare-missing");
        state.navigate(Page::Prepare);
        state.prepared_files = vec![
            crate::state::PreparedFile::from_path(PathBuf::from("/videos/a.mp4")),
            crate::state::PreparedFile::from_path(PathBuf::from("/videos/missing.mp4")),
        ];
        state.prepared_selected = Some(0);
        state.prepare_list_anchor = Some(batch_anchor(10.0));
        let bridge = BatchTestBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Prepare,
                vec!["/videos/a.mp4".to_owned(), "/videos/missing.mp4".to_owned()],
                true,
            )
            .expect("应登记 pending");

        assert!(apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::MissingFile {
                path: "/videos/missing.mp4".to_owned(),
            },
        ));

        assert!(!state.prepare_join_pending());
        assert_eq!(state.prepared_files.len(), 2, "缺失结果必须保留准备列表");
        assert_eq!(state.prepared_selected, Some(0), "缺失结果不得清空选择");
        assert_eq!(state.page, Page::Prepare, "缺失结果不得切页");
        let notice = state.notifications.back().expect("应有缺失提示");
        assert_eq!(notice.level, crate::events::NotificationLevel::Warning);
        assert_eq!(notice.text, "找不到文件：/videos/missing.mp4");
        assert_eq!(notice.ttl, crate::state::BATCH_ADD_MISSING_TIP_TTL);
        assert_eq!(notice.anchor, state.prepare_list_anchor);
    }

    /// 准备页失败结果 → 保留列表/页面，展示错误提示（约 3s）。
    #[test]
    fn prepare_failure_keeps_list_and_tip() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = batch_app_state("prepare-failed");
        state.navigate(Page::Prepare);
        state.prepared_files = vec![crate::state::PreparedFile::from_path(PathBuf::from(
            "/videos/a.mp4",
        ))];
        state.prepare_list_anchor = Some(batch_anchor(10.0));
        let bridge = BatchTestBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Prepare,
                vec!["/videos/a.mp4".to_owned()],
                true,
            )
            .expect("应登记 pending");

        assert!(apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::Failed {
                message: "预设数据无效".to_owned(),
            },
        ));

        assert!(!state.prepare_join_pending());
        assert_eq!(state.prepared_files.len(), 1, "失败结果必须保留准备列表");
        assert_eq!(state.page, Page::Prepare, "失败结果不得切页");
        let notice = state.notifications.back().expect("应有失败提示");
        assert_eq!(notice.level, crate::events::NotificationLevel::Error);
        assert_eq!(notice.text, "加入编码队列失败：预设数据无效");
        assert_eq!(notice.ttl, crate::state::BATCH_ADD_FAILURE_TIP_TTL);
        assert_eq!(notice.anchor, state.prepare_list_anchor);
    }

    /// 前置校验拒绝（如分段冲突）：只展示一次阻塞式错误模态；解除 pending、
    /// 保留准备列表/页面、不额外弹通知；重复结果不再弹模态。
    #[test]
    fn prepare_rejected_shows_modal_once_and_clears_pending() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = batch_app_state("prepare-rejected");
        state.navigate(Page::Prepare);
        state.prepared_files = vec![crate::state::PreparedFile::from_path(PathBuf::from(
            "/videos/a.mp4",
        ))];
        state.prepare_list_anchor = Some(batch_anchor(10.0));
        let bridge = BatchTestBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Prepare,
                vec!["/videos/a.mp4".to_owned()],
                true,
            )
            .expect("应登记 pending");
        assert!(state.prepare_join_pending());

        let rejected = QueueBatchAddOutcome::Rejected {
            title: "无法分段编码".to_owned(),
            message: "分段编码不能同时设置剪辑区间。".to_owned(),
        };
        assert!(apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Prepare,
            rejected.clone(),
        ));

        assert!(!state.prepare_join_pending(), "结果到达后必须解除 pending");
        assert_eq!(state.prepared_files.len(), 1, "拒绝必须保留准备列表");
        assert_eq!(state.page, Page::Prepare, "拒绝不得切页");
        assert!(
            state.notifications.is_empty(),
            "拒绝只展示错误模态，不得再弹通知：{:?}",
            state.notifications
        );
        let dialog = state.error_dialog.as_ref().expect("应展示阻塞式错误模态");
        assert_eq!(dialog.title, "无法分段编码");
        assert_eq!(dialog.message, "分段编码不能同时设置剪辑区间。");
        assert_eq!(state.notifications.len(), 0);

        // 重复结果被忽略：不得再次弹模态/通知。
        assert!(!apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Prepare,
            rejected,
        ));
        assert_eq!(
            state.error_dialog.as_ref().map(|d| d.title.as_str()),
            Some("无法分段编码")
        );
        assert!(state.notifications.is_empty());
    }

    /// 队列来源成功结果只提示，不清空准备列表、不切页。
    #[test]
    fn queue_add_result_tip() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = batch_app_state("queue-added");
        state.navigate(Page::Queue);
        state.prepared_files = vec![crate::state::PreparedFile::from_path(PathBuf::from(
            "/videos/keep.mp4",
        ))];
        state.queue_list_anchor = Some(batch_anchor(20.0));
        let bridge = BatchTestBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Queue,
                vec!["/videos/drop.mp4".to_owned()],
                false,
            )
            .expect("应登记 pending");
        assert!(state.queue_add_pending());

        assert!(apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Queue,
            QueueBatchAddOutcome::Added { count: 3 },
        ));

        assert!(!state.queue_add_pending());
        assert_eq!(state.prepared_files.len(), 1, "队列来源不得清空准备列表");
        assert_eq!(state.page, Page::Queue);
        let notice = state.notifications.back().expect("应有成功提示");
        assert_eq!(notice.level, crate::events::NotificationLevel::Success);
        assert_eq!(notice.text, "已将 3 个文件加入编码队列");
        assert_eq!(notice.ttl, crate::state::BATCH_ADD_SUCCESS_TIP_TTL);
        assert_eq!(notice.anchor, state.queue_list_anchor);
    }

    /// 空批 `Added(0)` 只解除 pending，不切页、不清表、不提示。
    #[test]
    fn batch_added_zero_only_clears_pending() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = batch_app_state("added-zero");
        state.navigate(Page::Prepare);
        state.prepared_files = vec![crate::state::PreparedFile::from_path(PathBuf::from(
            "/videos/a.mp4",
        ))];
        let bridge = BatchTestBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Prepare,
                vec!["/videos/a.mp4".to_owned()],
                true,
            )
            .expect("应登记 pending");

        assert!(apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::Added { count: 0 },
        ));

        assert!(!state.prepare_join_pending());
        assert_eq!(state.prepared_files.len(), 1);
        assert_eq!(state.page, Page::Prepare);
        assert!(state.notifications.is_empty(), "空批不提示");
    }

    /// 重复结果、来源不匹配与未知编号结果被忽略，不会重复提示或误清 pending。
    #[test]
    fn batch_add_result_duplicate_unknown_and_origin_mismatch_ignored() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let mut state = batch_app_state("duplicate");
        state.navigate(Page::Queue);
        let bridge = BatchTestBridge::new();
        let request_id = state
            .start_batch_add(
                &bridge,
                QueueBatchOrigin::Queue,
                vec!["/videos/a.mp4".to_owned()],
                false,
            )
            .expect("应登记 pending");

        // 未知编号：忽略。
        assert!(!apply_queue_batch_add_finished(
            &mut state,
            request_id + 999,
            QueueBatchOrigin::Queue,
            QueueBatchAddOutcome::Added { count: 1 },
        ));
        // 来源不匹配：忽略且不得清除 pending。
        assert!(!apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::Added { count: 1 },
        ));
        assert!(state.queue_add_pending());
        assert!(state.notifications.is_empty());

        // 正确结果处理一次。
        assert!(apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Queue,
            QueueBatchAddOutcome::Added { count: 1 },
        ));
        assert_eq!(state.notifications.len(), 1);
        // 重复结果：忽略，不重复提示。
        assert!(!apply_queue_batch_add_finished(
            &mut state,
            request_id,
            QueueBatchOrigin::Queue,
            QueueBatchAddOutcome::Added { count: 1 },
        ));
        assert_eq!(state.notifications.len(), 1);
    }

    #[test]
    fn capability_events_do_not_create_notifications() {
        // 运行时 ffmpeg 路径是进程级全局状态，本测试与相关测试需串行。
        let _guard = crate::state::runtime_ffmpeg_test_lock();
        let mut state = test_state();
        apply_capability_event(&mut state, None, None, Some("未找到 ffmpeg".to_owned()));
        assert!(state.notifications.is_empty(), "探测失败不得弹通知");
        // 3FUI 6.6.2：探测失败给出可免打扰的新手引导（不是通知）。
        let guide = state.notice_guide.as_ref().expect("应显示 ffmpeg 缺失引导");
        assert_eq!(guide.key, crate::events::ERROR_GUIDE_FFMPEG_MISSING_KEY);
        assert!(guide.message.contains("FFmpeg 版本管理"));
        assert_eq!(state.capabilities_error.as_deref(), Some("未找到 ffmpeg"));
        assert!(!state.capabilities_probing);

        // 探测成功不弹引导。
        let mut state = test_state();
        use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths, FfmpegVersion};
        apply_capability_event(
            &mut state,
            Some(FfmpegPaths {
                ffmpeg: PathBuf::from("ffmpeg"),
                ffprobe: PathBuf::from("ffprobe"),
                ffplay: None,
            }),
            Some(FfmpegCapabilities {
                version: FfmpegVersion::new(8, 0, 0),
                raw_version: String::new(),
                encoders: Default::default(),
                filters: Default::default(),
                hwaccels: Default::default(),
                formats: Default::default(),
                probed_at: 0,
                executable: PathBuf::from("ffmpeg"),
            }),
            None,
        );
        assert!(state.notice_guide.is_none());
    }

    #[test]
    fn error_guide_snooze_choices_update_and_persist_settings() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-app-error-guide-{}-{nanos}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root.clone()), Settings::default());
        let key = crate::events::ERROR_GUIDE_QUEUE_TASK_FAILED_KEY;

        // 关闭不改变设置、不落盘。
        assert!(!apply_notice_guide_choice(
            &mut state,
            key,
            crate::events::NoticeSnoozeChoice::Close
        ));
        assert!(!state.settings.is_notice_silenced(key));

        // 今日：写入定时免打扰并由同一持久化路径保存。
        assert!(apply_notice_guide_choice(
            &mut state,
            key,
            crate::events::NoticeSnoozeChoice::Today
        ));
        assert!(state.settings.is_notice_silenced(key));
        assert!(state.settings.snoozed_notices.contains_key(key));
        assert!(persist_settings(&mut state));
        let loaded = state.data.load_or_default();
        assert_eq!(loaded.snoozed_notices, state.settings.snoozed_notices);

        // 本月：更新截止时间（先清空以保证月末运行也报告变化）。
        assert!(state.settings.clear_notice_snooze(key));
        assert!(apply_notice_guide_choice(
            &mut state,
            key,
            crate::events::NoticeSnoozeChoice::ThisMonth
        ));
        assert!(state.settings.snoozed_notices.contains_key(key));

        // 永久：写 suppressed_notices 并移除同 key 定时项。
        assert!(apply_notice_guide_choice(
            &mut state,
            key,
            crate::events::NoticeSnoozeChoice::Forever
        ));
        assert!(state.settings.is_notice_suppressed(key));
        assert!(!state.settings.snoozed_notices.contains_key(key));
        assert!(!apply_notice_guide_choice(
            &mut state,
            key,
            crate::events::NoticeSnoozeChoice::Forever
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 失败引导触发测试用的最小任务快照。
    fn failure_task(
        id: &str,
        state: crate::pages::queue::QueueTaskState,
    ) -> crate::pages::queue::QueueTaskUi {
        crate::pages::queue::QueueTaskUi {
            id: id.to_owned(),
            name: format!("任务 {id}"),
            state,
            ..crate::pages::queue::QueueTaskUi::default()
        }
    }

    /// 阶段非零退出失败摘要（app 只消费桥透传的瞬态字段）。
    fn stage_exit_failure(
        exit_code: Option<i32>,
        is_probe: bool,
    ) -> crate::pages::queue::QueueFailureUi {
        crate::pages::queue::QueueFailureUi::StageExit {
            exit_code,
            advice: "请检查输入文件路径与权限。".to_owned(),
            key_log: Some(
                "Error opening input file demo.mp4: No such file or directory".to_owned(),
            ),
            stage_display: "编码".to_owned(),
            is_probe,
        }
    }

    /// 模拟「运行中 → 错误」一次状态转换并返回本轮后的状态。
    fn fail_running_task(
        watcher: &mut QueueWatcher,
        state: &mut AppState,
        task_id: &str,
        failure: Option<crate::pages::queue::QueueFailureUi>,
        latest_log: Option<&str>,
    ) {
        let running = failure_task(task_id, crate::pages::queue::QueueTaskState::Running);
        watcher.sync_queue(state, &[running]);
        let mut failed = failure_task(task_id, crate::pages::queue::QueueTaskState::Error);
        failed.failure = failure;
        failed.latest_log = latest_log.map(str::to_owned);
        failed.log_is_error = latest_log.is_some();
        watcher.sync_queue(state, &[failed]);
    }

    /// 收集绘制出的文本及其可见矩形（与裁剪矩形相交后），用于弹窗不裁切断言。
    fn collect_visible_texts(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, clip: egui::Rect, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    out.push((text.galley.text().to_owned(), rect.intersect(clip)));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, clip, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, clipped.clip_rect, &mut out);
        }
        out
    }

    #[test]
    fn stage_exit_failure_shows_advice_and_log_guide() {
        let mut state = test_state();
        let mut watcher = QueueWatcher::default();
        fail_running_task(
            &mut watcher,
            &mut state,
            "stage",
            Some(stage_exit_failure(Some(7), false)),
            Some("[ffmpegfreeui-rs] 处理建议：请检查输入文件路径与权限。"),
        );
        let guide = state
            .notice_guide
            .as_ref()
            .expect("非 probe 阶段退出应弹失败引导");
        assert_eq!(guide.key, crate::events::ERROR_GUIDE_QUEUE_TASK_FAILED_KEY);
        assert_eq!(guide.title, "编码失败（退出码 7）");
        assert!(guide.message.starts_with("请检查输入文件路径与权限。"));
        assert!(
            guide
                .message
                .contains("双击队列中失败的任务，或右键打开任务日志")
        );
        // 关键日志原文只在日志窗口/底行，不进入弹窗；旧硬件/解码器启发式已删除。
        assert!(!guide.message.contains("Error opening input file"));
        assert!(!guide.message.contains("硬件"));
        assert!(
            state
                .notifications
                .iter()
                .any(|notification| notification.text == "编码任务出错：任务 stage"),
            "失败通知仍保留"
        );
    }

    #[test]
    fn probe_failure_does_not_show_guide() {
        let mut state = test_state();
        let mut watcher = QueueWatcher::default();
        fail_running_task(
            &mut watcher,
            &mut state,
            "probe",
            Some(stage_exit_failure(Some(1), true)),
            Some("[ffmpegfreeui-rs] 处理建议：请检查输入文件路径与权限。"),
        );
        assert!(
            state.notice_guide.is_none(),
            "ffprobe 阶段退出只写日志/通知，不弹编码失败弹窗"
        );
        assert!(
            state
                .notifications
                .iter()
                .any(|notification| notification.text == "编码任务出错：任务 probe")
        );
    }

    #[test]
    fn spawn_failure_shows_missing_guide() {
        let mut state = test_state();
        let mut watcher = QueueWatcher::default();
        let detail = "启动进程失败：No such file or directory (os error 2)";
        fail_running_task(
            &mut watcher,
            &mut state,
            "spawn",
            Some(crate::pages::queue::QueueFailureUi::SpawnFailed),
            Some(detail),
        );
        let guide = state.notice_guide.as_ref().expect("启动失败应弹缺失引导");
        assert_eq!(guide.key, crate::events::ERROR_GUIDE_FFMPEG_MISSING_KEY);
        assert_eq!(guide.title, "未找到 ffmpeg / ffprobe");
        assert!(guide.message.contains("设置 → FFmpeg 版本管理"));
        assert!(guide.message.contains(detail), "应保留现有 detail 展示");
        assert!(
            state
                .notifications
                .iter()
                .any(|notification| notification.text == "编码任务出错：任务 spawn")
        );
    }

    #[test]
    fn failure_none_no_guide() {
        for (tag, latest_log) in [
            (
                "probe-empty-duration",
                "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长。",
            ),
            (
                "prepare-failed",
                "[ffmpegfreeui-rs] 启动准备失败：输出文件被占用",
            ),
            ("wait-failed", "[ffmpegfreeui-rs] 等待进程失败：句柄无效"),
        ] {
            let mut state = test_state();
            let mut watcher = QueueWatcher::default();
            fail_running_task(&mut watcher, &mut state, tag, None, Some(latest_log));
            assert!(
                state.notice_guide.is_none(),
                "{tag}: failure=None 的失败路径不得弹失败弹窗"
            );
            assert!(
                state
                    .notifications
                    .iter()
                    .any(|notification| notification.text == format!("编码任务出错：任务 {tag}")),
                "{tag}: 仍保留瞬时错误通知"
            );
        }
    }

    #[test]
    fn restored_error_on_first_sight_does_not_show_guide() {
        let mut state = test_state();
        let mut watcher = QueueWatcher::default();
        let mut restored = failure_task("restored", crate::pages::queue::QueueTaskState::Error);
        restored.failure = Some(stage_exit_failure(Some(1), false));
        restored.latest_log = Some("[ffmpegfreeui-rs] 处理建议：示例".to_owned());
        watcher.sync_queue(&mut state, &[restored]);
        assert!(
            state.notice_guide.is_none(),
            "恢复队列后已是 Error 的任务首见不视为失败转换"
        );
        assert!(state.notifications.is_empty());
    }

    #[test]
    fn single_modal_dedupes() {
        use crate::pages::queue::QueueTaskState;

        let mut state = test_state();
        let mut watcher = QueueWatcher::default();
        watcher.sync_queue(
            &mut state,
            &[
                failure_task("a", QueueTaskState::Running),
                failure_task("b", QueueTaskState::Running),
            ],
        );
        let mut first = failure_task("a", QueueTaskState::Error);
        first.failure = Some(stage_exit_failure(Some(1), false));
        let mut second = failure_task("b", QueueTaskState::Error);
        second.failure = Some(stage_exit_failure(Some(2), false));
        watcher.sync_queue(&mut state, &[first, second]);
        let guide = state.notice_guide.as_ref().expect("首个失败应弹引导");
        assert_eq!(guide.title, "编码失败（退出码 1）");
        assert_eq!(
            state
                .notifications
                .iter()
                .filter(|notification| notification.text.contains("编码任务出错"))
                .count(),
            2,
            "单模态去重只影响弹窗，两个失败仍各自通知"
        );

        // 关闭后可再次触发下一次失败转换。
        state.dismiss_error_guide();
        watcher.sync_queue(
            &mut state,
            &[
                failure_task("a", QueueTaskState::Running),
                failure_task("b", QueueTaskState::Error),
            ],
        );
        let mut again = failure_task("a", QueueTaskState::Error);
        again.failure = Some(stage_exit_failure(Some(3), false));
        let mut still_b = failure_task("b", QueueTaskState::Error);
        still_b.failure = Some(stage_exit_failure(Some(2), false));
        watcher.sync_queue(&mut state, &[again, still_b]);
        assert_eq!(
            state
                .notice_guide
                .as_ref()
                .map(|guide| guide.title.as_str()),
            Some("编码失败（退出码 3）"),
            "关闭弹窗后的新失败转换可再次弹窗"
        );
    }

    #[test]
    fn failed_task_stderr_uses_key_log_and_advice() {
        let failure = stage_exit_failure(Some(1), false);
        let text = failed_task_stderr_text(
            "示例任务",
            Some(&failure),
            Some("[ffmpegfreeui-rs] 处理建议：请检查输入文件路径与权限。"),
        )
        .expect("阶段失败应输出 stderr 回显");
        assert!(text.starts_with("[ffmpegfreeui-rs][队列] 任务失败：示例任务"));
        assert!(
            text.contains("关键日志：Error opening input file demo.mp4: No such file or directory"),
            "stderr 应包含 failure.key_log 原文：{text}"
        );
        assert!(
            text.contains("处理建议：请检查输入文件路径与权限。"),
            "stderr 应包含处理建议：{text}"
        );
        assert_eq!(
            text.matches("处理建议：").count(),
            1,
            "使用 failure 字段时不再重复打印 latest_log：{text}"
        );

        // 无关键日志命中时仍输出建议。
        let no_key = crate::pages::queue::QueueFailureUi::StageExit {
            exit_code: Some(1),
            advice: "请检查输出目录。".to_owned(),
            key_log: None,
            stage_display: "编码".to_owned(),
            is_probe: false,
        };
        let text = failed_task_stderr_text("示例任务", Some(&no_key), None).expect("建议仍应输出");
        assert!(!text.contains("关键日志："));
        assert!(text.contains("处理建议：请检查输出目录。"));

        // SpawnFailed/其它失败回退到 latest_log 既有行为。
        let spawn = crate::pages::queue::QueueFailureUi::SpawnFailed;
        let text = failed_task_stderr_text(
            "示例任务",
            Some(&spawn),
            Some("启动进程失败：未找到 ffmpeg"),
        )
        .expect("SpawnFailed 回显最近日志");
        assert!(text.contains("启动进程失败：未找到 ffmpeg"));
        assert!(failed_task_stderr_text("示例任务", None, None).is_none());

        // 超长关键日志按单行 500 字符截断，避免刷屏。
        let long = "x".repeat(600);
        let long_failure = crate::pages::queue::QueueFailureUi::StageExit {
            exit_code: Some(1),
            advice: "建议".to_owned(),
            key_log: Some(long),
            stage_display: "编码".to_owned(),
            is_probe: false,
        };
        let text = failed_task_stderr_text("示例任务", Some(&long_failure), None)
            .expect("超长关键日志仍输出");
        assert!(text.contains(&"x".repeat(500)));
        assert!(!text.contains(&"x".repeat(501)));
    }

    #[test]
    fn queue_failure_modal_renders_long_advice_without_clipping() {
        // 260+ 字符长建议 + 指引：100%/150% 与最小逻辑工作区下标题、建议正文、四按钮全部可见。
        let advice = "请检查输入文件是否存在且路径正确，并确认文件没有被其它程序占用。".repeat(12);
        assert!(advice.chars().count() >= 260);
        let guide = events::ErrorGuide::queue_task_failed(Some("1"), &advice);
        for scale in [1.0_f32, 1.5] {
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            crate::theme::Theme::dark().apply(&ctx, scale);
            let screen =
                egui::Rect::from_min_size(egui::Pos2::ZERO, crate::window_scale::MIN_WORKSPACE);
            let mut visible = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..egui::RawInput::default()
                };
                let output = ctx.run_ui(input, |ui| {
                    ui.label("背景");
                    let _ = crate::widgets::show_error_guide_modal(ui.ctx(), &guide);
                });
                visible = collect_visible_texts(&output);
                output.drop_without_applying_deltas();
            }
            let names: Vec<&str> = visible.iter().map(|(text, _)| text.as_str()).collect();
            assert!(
                names.iter().any(|text| *text == guide.title),
                "scale {scale}: 标题未完整绘制：{names:?}"
            );
            for choice in [
                events::NoticeSnoozeChoice::Close,
                events::NoticeSnoozeChoice::Today,
                events::NoticeSnoozeChoice::ThisMonth,
                events::NoticeSnoozeChoice::Forever,
            ] {
                assert!(
                    names.iter().any(|text| *text == choice.label()),
                    "scale {scale}: 缺少按钮「{}」：{names:?}",
                    choice.label()
                );
            }
            let rendered: String = names
                .concat()
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            let expected: String = advice.chars().filter(|ch| !ch.is_whitespace()).collect();
            assert!(
                rendered.contains(&expected),
                "scale {scale}: 长建议正文未完整绘制（被省略/裁切）"
            );
            for (text, rect) in &visible {
                assert!(
                    rect.width() > 0.0 && rect.height() > 0.0,
                    "scale {scale}: 文本 {text:?} 可见区域为空（被裁切）"
                );
                assert!(
                    screen.contains_rect(*rect),
                    "scale {scale}: 文本 {text:?} 超出可见屏幕 {rect:?}"
                );
            }
        }
    }

    #[test]
    fn titlebar_status_without_sample() {
        let state = test_state();
        let text = titlebar_status_text(&state);
        assert!(text.contains("CPU --"), "实际：{text}");
        assert!(text.contains("RAM --M / --M"), "实际：{text}");
        assert!(text.contains("GPU --"), "实际：{text}");
    }

    #[test]
    fn titlebar_status_with_nvidia_sample() {
        let mut state = test_state();
        state.sample = Some(sample_with(
            12.5,
            512 * 1024 * 1024,
            1024 * 1024 * 1024,
            GpuSnapshot::Nvidia {
                name: "RTX".to_owned(),
                utilization_percent: 3.5,
                memory_used_bytes: 256 * 1024 * 1024,
                memory_total_bytes: 8 * 1024 * 1024 * 1024,
                temperature_c: Some(50.0),
                power_watts: Some(90.0),
            },
        ));
        let text = titlebar_status_text(&state);
        assert!(text.contains("CPU 12.5%"), "实际：{text}");
        assert!(text.contains("RAM 512M / 1024M"), "实际：{text}");
        assert!(text.contains("GPU 3.5% 256M"), "实际：{text}");
        // 3FUI：标题 + 状态为单个居中字符串，分隔符固定 `"   |   "`。
        let caption = titlebar_caption_text(&state);
        assert!(
            caption.starts_with("ffmpegfreeui-rs   |   CPU 12.5%"),
            "实际：{caption}"
        );
        assert_eq!(caption.matches("   |   ").count(), 3, "实际：{caption}");
    }

    #[test]
    fn titlebar_status_without_gpu() {
        let mut state = test_state();
        state.sample = Some(sample_with(0.0, 0, 0, GpuSnapshot::Unavailable));
        let text = titlebar_status_text(&state);
        assert!(text.contains("GPU --"));
    }

    #[test]
    fn fullscreen_launch_is_borderless_maximized_not_exclusive() {
        // 3FUI `ApplicationEvents.vb:52-55` 的 fullscreen 是无边框 + 最大化。
        let mode = window_launch_mode(true, false, true);
        assert!(
            !mode.decorations,
            "fullscreen 必须无边框（覆盖系统标题栏设置）"
        );
        assert!(mode.maximized, "fullscreen 必须最大化");
        assert!(!mode.centered);

        // 普通窗口：按设置决定装饰并居中。
        let mode = window_launch_mode(false, false, false);
        assert!(!mode.decorations && !mode.maximized && mode.centered);
        let mode = window_launch_mode(true, false, false);
        assert!(mode.decorations && !mode.maximized && mode.centered);

        // 截图模式优先：即使带 fullscreen 也保持固定窗口，便于自动化截图。
        let mode = window_launch_mode(false, true, true);
        assert!(!mode.decorations && !mode.maximized && !mode.centered);
        let mode = window_launch_mode(true, true, true);
        assert!(mode.decorations && !mode.maximized && !mode.centered);
    }

    #[test]
    fn window_chrome_auto_uses_custom_titlebar_everywhere() {
        // 用户反馈：系统标题栏与软件视觉风格不匹配；Auto 统一走自绘标题栏。
        assert!(!resolve_window_chrome(WindowChromeMode::Auto, true, None));
        assert!(!resolve_window_chrome(WindowChromeMode::Auto, false, None));
    }

    #[test]
    fn window_chrome_explicit_modes_ignore_platform() {
        assert!(!resolve_window_chrome(WindowChromeMode::Custom, true, None));
        assert!(resolve_window_chrome(WindowChromeMode::System, false, None));
    }

    #[test]
    fn nav_label_appends_running_queue_count() {
        // 3FUI `FormMain_v6.vb:142-145` 给「编码队列」选项卡追加进行中任务数量；
        // Agent 智能体在本移植不存在，因此不显示该计数。
        assert_eq!(nav_label(Page::Queue, 0), "编码队列");
        assert_eq!(nav_label(Page::Queue, 3), "编码队列 (3)");
        assert_eq!(nav_label(Page::Start, 3), "起始页面");
        // 其它页面标题不追加计数。
        for page in [Page::Prepare, Page::ParameterPanel, Page::Settings] {
            assert_eq!(nav_label(page, 9), page.title());
        }
    }

    #[test]
    fn window_chrome_env_override_wins_over_setting() {
        assert!(!resolve_window_chrome(
            WindowChromeMode::System,
            true,
            Some("custom")
        ));
        assert!(resolve_window_chrome(
            WindowChromeMode::Custom,
            false,
            Some("system")
        ));
        // auto 覆盖 = 使用自绘标题栏。
        assert!(!resolve_window_chrome(
            WindowChromeMode::System,
            true,
            Some("auto")
        ));
        assert!(!resolve_window_chrome(
            WindowChromeMode::System,
            false,
            Some("auto")
        ));
        // 大小写/空白容错；非法值回退到设置。
        assert!(resolve_window_chrome(
            WindowChromeMode::Custom,
            false,
            Some(" System ")
        ));
        assert!(resolve_window_chrome(
            WindowChromeMode::System,
            false,
            Some("bogus")
        ));
        assert!(!resolve_window_chrome(
            WindowChromeMode::Custom,
            false,
            Some("")
        ));
    }

    #[test]
    fn suppressed_notice_keys_are_written_persisted_and_deduplicated() {
        // 点「不再提示」返回的 key → 写入设置 → 静默持久化；重复 key 不重复保存。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-app-suppressed-notices-{}-{nanos}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root.clone()), Settings::default());
        assert!(!apply_suppressed_notices(&mut state, Vec::new()));
        assert!(apply_suppressed_notices(
            &mut state,
            vec![
                "notice.prepare.files_dropped".to_owned(),
                "notice.demo".to_owned(),
                "notice.demo".to_owned(),
            ]
        ));
        assert_eq!(
            state.settings.suppressed_notices,
            vec![
                "notice.demo".to_owned(),
                "notice.prepare.files_dropped".to_owned()
            ],
            "应 trim/去重/稳定排序"
        );
        assert!(persist_settings(&mut state), "应写入 Settings.json");
        let loaded = state.data.load_or_default();
        assert_eq!(loaded.suppressed_notices, state.settings.suppressed_notices);
        // 再次收到已记录的 key：设置无变化，不需要再次保存。
        assert!(!apply_suppressed_notices(
            &mut state,
            vec!["notice.demo".to_owned()]
        ));
        // 已抑制 key 的通知不入队（state 入口负责）。
        assert!(!state.notify_dismissible(
            "notice.demo",
            crate::events::NotificationLevel::Info,
            "已抑制"
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_notice_suppression_persists_across_sessions() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-app-startup-notice-{}-{nanos}",
            std::process::id()
        ));
        let paths = DataPaths::from_root(root.clone());
        paths.ensure_dirs().expect("创建数据目录");

        // “稍后再说”：只关闭模态，不写抑制。
        let mut state = AppState::new(paths.clone(), Settings::default());
        assert!(state.maybe_show_self_recovery_startup_notice());
        state.confirm = None;
        assert!(persist_settings(&mut state));
        let mut reopened = AppState::new(paths.clone(), paths.load_or_default());
        assert!(
            reopened.maybe_show_self_recovery_startup_notice(),
            "稍后再说不得跨会话抑制"
        );
        reopened.confirm = None;

        // “不再提示”：写 suppressed_notices 并立即持久化。
        assert!(reopened.suppress_self_recovery_startup_notice());
        assert!(persist_settings(&mut reopened));
        let loaded = paths.load_or_default();
        assert!(
            loaded.is_notice_suppressed(crate::events::QUEUE_SELF_RECOVERY_NOTICE_KEY),
            "Settings.json 应持久化启动说明免打扰 key"
        );
        let mut restarted = AppState::new(paths.clone(), loaded);
        assert!(
            !restarted.maybe_show_self_recovery_startup_notice(),
            "不再提示后跨会话不得显示启动说明"
        );
        assert!(restarted.confirm.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_settings_success_reloads_queue_bridge_and_failure_does_not() {
        // SaveSettings 成功 → 下发 QueueWiring::reload_settings
        // 保存失败（磁盘/目录错误）不下发。
        use crate::pages::queue::{QueueBridge, QueueUiCommand, QueueUiSnapshot};
        use ffmpegfreeui_rs_core::settings::FailedOutputDelete;
        use std::sync::{Arc, Mutex};

        struct RecordingBridge {
            reloads: Mutex<Vec<Settings>>,
        }
        impl QueueBridge for RecordingBridge {
            fn snapshot(&self) -> QueueUiSnapshot {
                QueueUiSnapshot::default()
            }
            fn send(&self, _command: QueueUiCommand) {}
            fn reload_settings(&self, settings: &Settings) {
                self.reloads.lock().expect("锁可用").push(settings.clone());
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-app-save-settings-{}-{nanos}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root.clone()), Settings::default());
        state.settings.queue.log_keep = 1000;
        state.settings.behavior.failed_output_delete = FailedOutputDelete::DoNothing;
        let recording = Arc::new(RecordingBridge {
            reloads: Mutex::new(Vec::new()),
        });
        let bridge: Arc<dyn QueueBridge> = recording.clone();
        save_settings(&mut state, Some(bridge));

        assert!(
            state.data.settings_file.is_file(),
            "保存成功后应写入 Settings.json"
        );
        let loaded = state.data.load_or_default();
        assert_eq!(loaded.queue.log_keep, 1000);
        assert_eq!(
            loaded.behavior.failed_output_delete,
            FailedOutputDelete::DoNothing
        );
        {
            let reloads = recording.reloads.lock().expect("锁可用");
            assert_eq!(reloads.len(), 1, "保存成功后应下发一次运行时设置");
            assert_eq!(reloads[0], state.settings);
        }

        // 保存失败路径：数据根是普通文件 → ensure_dirs 失败 → 不得下发运行时设置。
        let file_root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-app-save-blocker-{nanos}"));
        std::fs::write(&file_root, b"x").expect("写临时文件");
        let mut failing =
            AppState::new(DataPaths::from_root(file_root.clone()), Settings::default());
        let bridge: Arc<dyn QueueBridge> = recording.clone();
        save_settings(&mut failing, Some(bridge));
        assert_eq!(
            recording.reloads.lock().expect("锁可用").len(),
            1,
            "保存失败时不应下发运行时设置"
        );
        let _ = std::fs::remove_file(&file_root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_queue_self_recovery_syncs_runtime_even_when_settings_save_fails() {
        // 自恢复开关选择后先经 ApplyQueueSelfRecovery 下发运行时开关，再写 Settings.json；
        // 写盘失败时仍必须把内存/运行时开关同步到队列引擎（3FUI Finally 保存设置语义）。
        use crate::pages::queue::{QueueBridge, QueueUiCommand, QueueUiSnapshot};
        use std::sync::{Arc, Mutex};

        struct RecordingBridge {
            reloads: Mutex<Vec<Settings>>,
        }
        impl QueueBridge for RecordingBridge {
            fn snapshot(&self) -> QueueUiSnapshot {
                QueueUiSnapshot::default()
            }
            fn send(&self, _command: QueueUiCommand) {}
            fn reload_settings(&self, settings: &Settings) {
                self.reloads.lock().expect("锁可用").push(settings.clone());
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let file_root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-app-recovery-blocker-{nanos}"));
        std::fs::write(&file_root, b"x").expect("写临时文件");
        let mut state = AppState::new(DataPaths::from_root(file_root.clone()), Settings::default());
        state.settings.queue.self_recovery_enabled = false;
        let recording = Arc::new(RecordingBridge {
            reloads: Mutex::new(Vec::new()),
        });
        let bridge: Arc<dyn QueueBridge> = recording.clone();

        // 写设置失败：常规 SaveSettings 不重载其它运行时设置（既有约定）。
        save_settings(&mut state, Some(bridge.clone()));
        assert!(recording.reloads.lock().expect("锁可用").is_empty());

        // 自恢复即时下发：即使写盘失败也必须同步开关到运行时。
        apply_queue_self_recovery(&state, Some(bridge));
        let reloads = recording.reloads.lock().expect("锁可用");
        assert_eq!(
            reloads.len(),
            1,
            "ApplyQueueSelfRecovery 必须同步运行时设置"
        );
        assert!(
            !reloads[0].queue.self_recovery_enabled,
            "运行时开关应为用户选择的关闭状态"
        );
        drop(reloads);
        let _ = std::fs::remove_file(&file_root);
    }

    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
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
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn quit_plan_is_direct_without_running_tasks_and_confirms_otherwise() {
        // 3FUI `确认退出方式`：进行中任务数为 0 时不弹确认，直接保存退出；否则先确认。
        assert_eq!(quit_plan(0), QuitPlan::Direct);
        assert_eq!(quit_plan(1), QuitPlan::Confirm(1));
        assert_eq!(quit_plan(4), QuitPlan::Confirm(4));
    }

    #[test]
    fn power_action_follows_settings_task_count_and_bridge_availability() {
        // 3FUI「有任务时系统保持状态」：有任务才按设置阻止休眠。
        assert_eq!(
            power_action(SystemStateWhileRunning::PreventSleep, 1, true),
            PowerAction::Apply(PowerMode::PreventSleep)
        );
        assert_eq!(
            power_action(SystemStateWhileRunning::PreventDisplaySleep, 2, true),
            PowerAction::Apply(PowerMode::PreventDisplaySleep)
        );
        // 设置为「默认状态（不推荐）」：有任务也不阻止，显式应用默认。
        assert_eq!(
            power_action(SystemStateWhileRunning::Default, 3, true),
            PowerAction::Apply(PowerMode::Default)
        );
        // 无运行/暂停任务：释放 inhibitor（退出流程同样 shutdown）。
        assert_eq!(
            power_action(SystemStateWhileRunning::PreventSleep, 0, true),
            PowerAction::Shutdown
        );
        assert_eq!(
            power_action(SystemStateWhileRunning::PreventDisplaySleep, 0, true),
            PowerAction::Shutdown
        );
        // 队列桥缺失：没有可信任务数，恢复默认状态。
        assert_eq!(
            power_action(SystemStateWhileRunning::PreventSleep, 4, false),
            PowerAction::Apply(PowerMode::Default)
        );
        // 设置三态 → 平台模式映射。
        assert_eq!(
            power_mode_for(SystemStateWhileRunning::PreventSleep),
            PowerMode::PreventSleep
        );
        assert_eq!(
            power_mode_for(SystemStateWhileRunning::PreventDisplaySleep),
            PowerMode::PreventDisplaySleep
        );
        assert_eq!(
            power_mode_for(SystemStateWhileRunning::Default),
            PowerMode::Default
        );
    }

    #[test]
    fn sync_power_dispatches_decision_and_notifies_failure_once() {
        use crate::events::NotificationLevel;

        let mut state = test_state();
        state.settings.behavior.system_state_while_running = SystemStateWhileRunning::PreventSleep;
        let mut watcher = QueueWatcher::default();
        let mut applied = Vec::new();

        // 有 2 个运行/暂停任务 → 应用设置对应的平台模式。
        watcher.sync_power_with(&mut state, true, 2, |action| {
            applied.push(action);
            Ok(())
        });
        assert_eq!(applied, vec![PowerAction::Apply(PowerMode::PreventSleep)]);
        assert!(
            state
                .notifications
                .iter()
                .all(|notification| !notification.text.contains("系统防休眠")),
            "成功时不应提示"
        );

        // 任务清空 → 通知平台释放 inhibitor。
        watcher.sync_power_with(&mut state, true, 0, |action| {
            applied.push(action);
            Ok(())
        });
        assert_eq!(applied.last(), Some(&PowerAction::Shutdown));

        // 平台失败：逐帧轮询只提示一次（失败后降级，不刷屏、不影响编码）。
        watcher.sync_power_with(&mut state, true, 1, |_| Err("systemd 不可用".to_owned()));
        watcher.sync_power_with(&mut state, true, 1, |_| Err("systemd 不可用".to_owned()));
        let warnings: Vec<_> = state
            .notifications
            .iter()
            .filter(|notification| notification.text.contains("系统防休眠"))
            .collect();
        assert_eq!(warnings.len(), 1, "失败只提示一次");
        assert_eq!(warnings[0].level, NotificationLevel::Warning);
        assert!(warnings[0].text.contains("systemd 不可用"));

        // 恢复成功一次后复位「已提示」，之后再次失败可以再次提示。
        watcher.sync_power_with(&mut state, true, 0, |_| Ok(()));
        watcher.sync_power_with(&mut state, true, 1, |_| Err("仍不可用".to_owned()));
        assert_eq!(
            state
                .notifications
                .iter()
                .filter(|notification| notification.text.contains("系统防休眠"))
                .count(),
            2,
            "成功一次后再失败应再次提示"
        );
    }

    #[test]
    fn apply_power_action_default_and_shutdown_are_safe_noops() {
        // Default/Shutdown 不启动平台 inhibitor 子进程（真实持有/释放由平台实机测试
        // `tests/power_inhibit_linux.rs` 覆盖）；这里验证接线入口不报错。
        assert!(apply_power_action(PowerAction::Apply(PowerMode::Default)).is_ok());
        assert!(apply_power_action(PowerAction::Shutdown).is_ok());
    }

    /// 无头渲染确认弹窗两帧，返回第二帧绘制的全部文本（egui 无公开 DOM）。
    fn render_dialog_texts(dialog: &crate::events::ConfirmDialog) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.label("背景");
                let _ = crate::widgets::show_confirm_modal(ui.ctx(), dialog);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        texts
    }

    #[test]
    fn close_request_gate_dedupes_logic_and_ui_paths() {
        // eframe 可见帧会先调 logic 再调 ui；同一帧的 close_requested 只处理一次，
        // 避免重复 CancelClose/重复弹窗/重复 Close。
        let mut gate = CloseRequestGate::default();
        assert!(gate.should_handle(true), "logic 首次应处理");
        assert!(!gate.should_handle(true), "同一帧 ui 不应重复处理");
        assert!(!gate.should_handle(false), "无关闭请求时不处理");
        // 关闭请求消失后复位，下一次关闭仍会被拦截。
        assert!(gate.should_handle(true), "下一帧的新关闭请求应处理");
    }

    #[test]
    fn close_request_decision_cancels_and_prompts_or_allows() {
        // 无退出流程时：取消关闭并开始确认流程（新增 CancelClose）。
        assert_eq!(
            close_request_decision(QuitFlow::Idle, false, false),
            CloseRequestDecision::CancelAndPrompt
        );
        // 已有确认/保存失败弹窗：只取消关闭，不重复弹窗。
        assert_eq!(
            close_request_decision(QuitFlow::Confirm, false, false),
            CloseRequestDecision::CancelOnly
        );
        assert_eq!(
            close_request_decision(QuitFlow::SaveFailed, false, false),
            CloseRequestDecision::CancelOnly
        );
        // 退出流程已批准：放行 Close；截图模式自动退出不拦截。
        assert_eq!(
            close_request_decision(QuitFlow::Idle, true, false),
            CloseRequestDecision::Allow
        );
        assert_eq!(
            close_request_decision(QuitFlow::Idle, false, true),
            CloseRequestDecision::Allow
        );
    }

    #[test]
    fn quit_transition_saves_queue_and_handles_failure() {
        // 确认退出 + 保存成功 → 保存设置并关闭。
        assert_eq!(
            quit_transition(ConfirmAction::Quit, Ok(())),
            QuitTransition::Close
        );
        // 保存失败 → 弹「保存编码队列失败：…仍要退出吗？」不直接关闭。
        assert_eq!(
            quit_transition(ConfirmAction::Quit, Err("磁盘已满".to_owned())),
            QuitTransition::PromptSaveFailure("磁盘已满".to_owned())
        );
        // 用户选择「仍要退出」→ 关闭；其它动作 → 取消退出。
        assert_eq!(
            quit_transition(ConfirmAction::QuitIgnoreSaveError, Err("x".to_owned())),
            QuitTransition::Close
        );
        assert_eq!(
            quit_transition(ConfirmAction::FreeMemory, Ok(())),
            QuitTransition::Cancel
        );
        assert_eq!(
            quit_transition(ConfirmAction::None, Ok(())),
            QuitTransition::Cancel
        );
        assert_eq!(
            quit_transition(ConfirmAction::SuppressQueueSelfRecoveryNotice, Ok(())),
            QuitTransition::Cancel,
            "启动说明“不再提示”不是退出动作"
        );
    }

    #[test]
    fn cancel_quit_dialog_returns_to_idle_without_closing() {
        // 退出确认/保存失败弹窗的「否」只取消退出；其它动作（清理内存等）不改变退出流程。
        assert!(quit_cancel_resets_flow(ConfirmAction::Quit));
        assert!(quit_cancel_resets_flow(ConfirmAction::QuitIgnoreSaveError));
        assert!(!quit_cancel_resets_flow(ConfirmAction::FreeMemory));
        assert!(!quit_cancel_resets_flow(ConfirmAction::None));
        assert!(!quit_cancel_resets_flow(
            ConfirmAction::SuppressQueueSelfRecoveryNotice
        ));
    }

    #[test]
    fn save_queue_failed_dialog_matches_3fui_verbatim_and_renders() {
        let dialog = save_queue_failed_dialog("磁盘已满");
        assert_eq!(dialog.title, "队列保存失败");
        assert_eq!(dialog.message, "保存编码队列失败：磁盘已满\n仍要退出吗？");
        assert_eq!(dialog.confirm_text, "是");
        assert_eq!(dialog.cancel_text, "否");
        assert_eq!(dialog.action, ConfirmAction::QuitIgnoreSaveError);
        assert!(dialog.danger);
        // 真实渲染断言（不只字段）：标题/逐字正文/是/否均被绘制。
        let texts = render_dialog_texts(&dialog);
        assert!(
            texts.iter().any(|text| text == "队列保存失败"),
            "实际：{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text == "保存编码队列失败：磁盘已满\n仍要退出吗？"),
            "实际：{texts:?}"
        );
        assert!(texts.iter().any(|text| text == "是"));
        assert!(texts.iter().any(|text| text == "否"));
    }

    #[test]
    fn quit_confirmation_dialog_renders_3fui_verbatim_text() {
        let dialog = crate::state::quit_confirm_dialog(2, true);
        let texts = render_dialog_texts(&dialog);
        assert!(
            texts.iter().any(|text| text == "确认退出"),
            "实际：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text
                == "当前仍有 2 个任务正在运行或暂停。确认退出吗？重启后队列会自动恢复，但无法重新连接这些进程的输入输出。"),
            "实际：{texts:?}"
        );
        assert!(texts.iter().any(|text| text == "是"));
        assert!(texts.iter().any(|text| text == "否"));

        // 自恢复关闭：正文改为“编码队列自恢复已关闭，重启后不会恢复队列。”
        let disabled = crate::state::quit_confirm_dialog(2, false);
        let texts = render_dialog_texts(&disabled);
        assert!(
            texts.iter().any(|text| text
                == "当前仍有 2 个任务正在运行或暂停。确认退出吗？编码队列自恢复已关闭，重启后不会恢复队列。"),
            "实际：{texts:?}"
        );
        assert!(texts.iter().any(|text| text == "是"));
        assert!(texts.iter().any(|text| text == "否"));
    }

    #[test]
    fn page_content_padding_matches_u4_skeleton() {
        // 起始页 15；队列 0；带二级导航的页面 0（导航贴窗口左缘，内容区在页面内部加 20）；
        // 其余页面 20。
        assert_eq!(FfmpegFreeuiRsApp::page_content_padding(Page::Start), 15.0);
        assert_eq!(FfmpegFreeuiRsApp::page_content_padding(Page::Queue), 0.0);
        for page in [Page::ParameterPanel, Page::Tools, Page::Settings] {
            assert_eq!(
                FfmpegFreeuiRsApp::page_content_padding(page),
                0.0,
                "{page:?}"
            );
        }
        for page in [
            Page::Prepare,
            Page::Probe,
            Page::Player,
            Page::Monitor,
            Page::About,
        ] {
            assert_eq!(
                FfmpegFreeuiRsApp::page_content_padding(page),
                20.0,
                "{page:?}"
            );
        }
    }

    #[test]
    fn stream_selector_demo_env_only_allowed_in_screenshot_or_injected_page() {
        // 普通运行（无截图、无 --page 注入）必须忽略 FFMPEGFREEUI_RS_STREAM_SELECTOR_DEMO。
        assert!(!stream_selector_demo_allowed(false, None));
        assert!(!stream_selector_demo_allowed(false, Some("start")));
        assert!(!stream_selector_demo_allowed(
            false,
            Some("preset-panel/stream-control")
        ));
        // 截图模式允许；`--page preset-panel/stream-selector` 本身即演示注入。
        assert!(stream_selector_demo_allowed(true, None));
        assert!(stream_selector_demo_allowed(
            true,
            Some("settings/interface")
        ));
        assert!(stream_selector_demo_allowed(
            false,
            Some("preset-panel/stream-selector")
        ));
        assert!(stream_selector_demo_allowed(
            false,
            Some("  PRESET-PANEL/STREAM-SELECTOR  ")
        ));
    }

    #[test]
    fn settings_and_tools_nav_match_independent_scope() {
        use crate::state::{NavEntry, SETTINGS_NAV, SettingsPage, TOOLS_NAV, ToolsPage};
        // 设置导航为 6 页：FFmpeg 版本管理 + 编码队列自恢复 + 本项目原有 4 页
        // （关于页由主导航统一提供）。
        let settings_titles: Vec<&str> = SETTINGS_NAV
            .iter()
            .filter_map(|entry| match entry {
                NavEntry::Page(page) => Some(page.title()),
                _ => None,
            })
            .collect();
        assert_eq!(
            settings_titles,
            [
                "FFmpeg 版本管理",
                "编码队列自恢复",
                "界面显示",
                "性能调度",
                "功能设定",
                "高级"
            ]
        );
        let settings_sections = SETTINGS_NAV
            .iter()
            .filter(|entry| matches!(entry, NavEntry::Section(_)))
            .count();
        let settings_separators = SETTINGS_NAV
            .iter()
            .filter(|entry| matches!(entry, NavEntry::Separator))
            .count();
        assert_eq!(settings_sections, 0, "设置导航不再有原项目分组头");
        assert_eq!(settings_separators, 1);
        assert!(SettingsPage::from_id("interface").is_some());
        assert_eq!(
            SettingsPage::from_id("ffmpeg-versions"),
            Some(SettingsPage::FfmpegVersions)
        );
        assert_eq!(
            SettingsPage::from_id("queue-recovery"),
            Some(SettingsPage::QueueRecovery)
        );
        // v0.6.4：转译辅助页已删除，旧页面 id 不再可路由。
        assert!(SettingsPage::from_id("transcode").is_none());
        assert!(SettingsPage::from_id("lakeui-performance").is_none());
        assert!(SettingsPage::from_id("update").is_none());
        assert!(SettingsPage::from_id("personalize").is_none());

        // 主导航「关于」页标题（跨平台重实现项目信息）。
        assert_eq!(Page::About.title(), "关于");

        // 集成工具导航为 6 个工具页 + 2 分隔线。
        let tools_pages = TOOLS_NAV
            .iter()
            .filter(|entry| matches!(entry, NavEntry::Page(_)))
            .count();
        let tools_separators = TOOLS_NAV
            .iter()
            .filter(|entry| matches!(entry, NavEntry::Separator))
            .count();
        assert_eq!(tools_pages, 6);
        assert_eq!(tools_separators, 2);
        assert_eq!(ToolsPage::Extract.title(), "抽流（取出纯流）");
        assert_eq!(ToolsPage::Quality.title(), "质量评测");
    }

    #[test]
    fn titlebar_border_uses_active_and_inactive_tokens() {
        let dark = crate::theme::Theme::dark();
        assert_eq!(titlebar_border_color(&dark, true), dark.window_border);
        assert_eq!(
            titlebar_border_color(&dark, false),
            dark.window_border_inactive
        );
        assert_ne!(
            titlebar_border_color(&dark, true),
            titlebar_border_color(&dark, false)
        );
        let light = crate::theme::Theme::light();
        assert_eq!(
            titlebar_border_color(&light, true),
            egui::Color32::from_rgb(0x70, 0x70, 0x70)
        );
        assert_eq!(titlebar_border_color(&light, false), light.window_border);
    }

    #[test]
    fn settings_nav_has_ffmpeg_versions_first() {
        use crate::state::{NavEntry, SETTINGS_NAV, SettingsPage};
        assert_eq!(SettingsPage::FfmpegVersions.id(), "ffmpeg-versions");
        assert_eq!(SettingsPage::FfmpegVersions.title(), "FFmpeg 版本管理");
        assert_eq!(
            SETTINGS_NAV.first(),
            Some(&NavEntry::Page(SettingsPage::FfmpegVersions)),
            "FFmpeg 版本管理必须是设置导航第一项（在界面显示之前）"
        );
        assert_eq!(
            SETTINGS_NAV.get(1),
            Some(&NavEntry::Page(SettingsPage::QueueRecovery)),
            "编码队列自恢复必须位于 FFmpeg 版本管理之后、界面显示之前"
        );
        assert_eq!(
            SETTINGS_NAV.get(2),
            Some(&NavEntry::Page(SettingsPage::Interface))
        );
        assert_eq!(SettingsPage::QueueRecovery.id(), "queue-recovery");
        assert_eq!(SettingsPage::QueueRecovery.title(), "编码队列自恢复");
        let mut state = test_state();
        assert_eq!(
            state.settings_page,
            SettingsPage::Interface,
            "默认设置页仍为界面显示"
        );
        assert!(state.apply_page_id("settings/ffmpeg-versions"));
        assert_eq!(state.page, Page::Settings);
        assert_eq!(state.settings_page, SettingsPage::FfmpegVersions);
        assert!(state.apply_page_id("settings/queue-recovery"));
        assert_eq!(state.page, Page::Settings);
        assert_eq!(state.settings_page, SettingsPage::QueueRecovery);
    }

    /// 保存设置持久化新的 FFmpeg 版本模型，并按当前设置（无 CLI 覆盖）热重载队列。
    #[test]
    fn save_settings_persists_ffmpeg_versions_and_reloads_without_session_override() {
        use crate::pages::queue::{QueueBridge, QueueUiCommand, QueueUiSnapshot};
        use std::sync::{Arc, Mutex};

        struct RecordingBridge {
            reloads: Mutex<Vec<Settings>>,
        }
        impl QueueBridge for RecordingBridge {
            fn snapshot(&self) -> QueueUiSnapshot {
                QueueUiSnapshot::default()
            }
            fn send(&self, _command: QueueUiCommand) {}
            fn reload_settings(&self, settings: &Settings) {
                self.reloads.lock().expect("锁可用").push(settings.clone());
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-versions-save-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("建临时目录");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state
            .settings
            .ffmpeg_versions
            .add_custom_dir("/opt/custom/ffmpeg");
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Mux, Some("/opt/custom/ffmpeg"));
        let recording = Arc::new(RecordingBridge {
            reloads: Mutex::new(Vec::new()),
        });
        let bridge: Arc<dyn QueueBridge> = recording.clone();
        save_settings(&mut state, Some(bridge));

        let saved = state.data.load_or_default();
        assert_eq!(
            saved.ffmpeg_versions.custom_dirs,
            vec!["/opt/custom/ffmpeg".to_owned()],
            "FFmpeg 自定义目录应持久化"
        );
        assert_eq!(
            saved.ffmpeg_versions.assigned_dir(FfmpegFeature::Mux),
            Some("/opt/custom/ffmpeg"),
            "功能分配应持久化"
        );
        let saved_json = saved.to_json_pretty().expect("序列化设置");
        assert!(
            !saved_json.contains("\"paths\""),
            "旧手动路径字段不再写出/迁移"
        );
        let reloads = recording.reloads.lock().expect("锁可用");
        assert_eq!(reloads.len(), 1, "保存成功后应下发一次运行时设置");
        assert_eq!(
            reloads[0].ffmpeg_versions, state.settings.ffmpeg_versions,
            "队列热重载使用当前设置，不合并 CLI 会话覆盖"
        );
        assert_eq!(reloads[0], state.settings);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 能力探测结果只用于当前 Primary 路径：过期探测丢弃、失败不清空 Primary/运行时路径。
    #[test]
    fn capability_events_keep_primary_runtime_and_drop_stale_results() {
        use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths, FfmpegVersion};

        let _guard = crate::state::runtime_ffmpeg_test_lock();
        let mut state = test_state();
        let primary = FfmpegPaths {
            ffmpeg: PathBuf::from("/opt/primary/ffmpeg"),
            ffprobe: PathBuf::from("/opt/primary/ffprobe"),
            ffplay: None,
        };
        state.ffmpeg_paths = Some(primary.clone());
        crate::state::install_runtime_ffmpeg_paths(primary.clone());
        state.capabilities_probing = true;

        let capabilities = |executable: &str| FfmpegCapabilities {
            version: FfmpegVersion::new(9, 0, 0),
            raw_version: "ffmpeg version 9.0.0".to_owned(),
            encoders: Default::default(),
            filters: Default::default(),
            hwaccels: Default::default(),
            formats: Default::default(),
            probed_at: 1,
            executable: PathBuf::from(executable),
        };
        let old = FfmpegPaths {
            ffmpeg: PathBuf::from("/opt/old/ffmpeg"),
            ffprobe: PathBuf::from("/opt/old/ffprobe"),
            ffplay: None,
        };
        // Primary 已变更后到达的旧探测结果：丢弃（不覆盖能力、不结束当前探测标记）。
        apply_capability_event(
            &mut state,
            Some(old),
            Some(capabilities("/opt/old/ffmpeg")),
            None,
        );
        assert!(state.capabilities.is_none(), "过期探测能力应丢弃");
        assert!(state.capabilities_probing, "过期结果不应结束当前探测状态");

        // 匹配当前 Primary 的成功结果：写入能力。
        apply_capability_event(
            &mut state,
            Some(primary.clone()),
            Some(capabilities("/opt/primary/ffmpeg")),
            None,
        );
        assert!(state.capabilities.is_some());
        assert!(!state.capabilities_probing);

        // 失败：显示缺失引导，但保留 Primary 解析结果与运行时路径（不清理）。
        apply_capability_event(
            &mut state,
            Some(primary.clone()),
            None,
            Some("未找到 ffmpeg".to_owned()),
        );
        assert!(state.capabilities.is_none());
        assert_eq!(state.capabilities_error.as_deref(), Some("未找到 ffmpeg"));
        assert_eq!(state.ffmpeg_paths, Some(primary.clone()));
        assert_eq!(crate::state::runtime_ffmpeg_paths(), Some(primary.clone()));
        let guide = state.notice_guide.as_ref().expect("失败应显示缺失引导");
        assert!(guide.message.contains("FFmpeg 版本管理"));
        crate::state::clear_runtime_ffmpeg_paths();
    }

    // ---- 应用接线与滚轮目标登记（严格原版） ----

    use crate::wheel::{self, TargetKind};
    use ffmpegfreeui_rs_core::preset::overview::{OverviewDocument, OverviewLine};
    use ffmpegfreeui_rs_platform::input::WheelScrollLines;

    fn wheel_pointer() -> egui::Pos2 {
        egui::pos2(300.0, 60.0)
    }

    fn wheel_test_screen() -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 700.0))
    }

    fn wheel_raw(ppp: f32, events: Vec<egui::Event>) -> egui::RawInput {
        let mut raw = egui::RawInput {
            screen_rect: Some(wheel_test_screen()),
            events,
            predicted_dt: 0.1,
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .expect("root viewport")
            .native_pixels_per_point = Some(ppp);
        raw
    }

    fn wheel_line(dy: f32, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers,
        }
    }

    fn wheel_events(raw: &egui::RawInput) -> Vec<egui::Event> {
        raw.events
            .iter()
            .filter(|event| matches!(event, egui::Event::MouseWheel { .. }))
            .cloned()
            .collect()
    }

    fn assert_wheel_point(event: &egui::Event, dy: f32, what: &str) {
        match event {
            egui::Event::MouseWheel {
                unit,
                delta,
                modifiers,
                ..
            } => {
                assert_eq!(*unit, egui::MouseWheelUnit::Point, "{what}: unit");
                assert!(
                    (delta.x - 0.0).abs() < 1e-4,
                    "{what}: dx 应保持 0，实际 {}",
                    delta.x
                );
                assert!(
                    (delta.y - dy).abs() < 1e-3,
                    "{what}: dy 实际 {}，期望 {dy}",
                    delta.y
                );
                assert_eq!(*modifiers, egui::Modifiers::NONE, "{what}: modifiers");
            }
            other => panic!("{what}: 期望 MouseWheel，实际 {other:?}"),
        }
    }

    /// 以真实 app 接线函数（与 `App::raw_input_hook` 同源）驱动无头 egui 帧。
    struct WheelHarness {
        ctx: egui::Context,
    }

    impl WheelHarness {
        fn new() -> Self {
            let ctx = egui::Context::default();
            crate::theme::Theme::dark().apply(&ctx, 1.0);
            let mut raw = wheel_raw(1.0, Vec::new());
            apply_wheel_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);
            let mut out = ctx.run_ui(raw, |ui| {
                ui.label("warmup");
            });
            out.textures_delta.clear();
            Self { ctx }
        }

        fn tick(
            &self,
            policy: WheelScrollLines,
            ppp: f32,
            events: Vec<egui::Event>,
            draw: impl FnMut(&mut egui::Ui),
        ) -> egui::RawInput {
            let mut raw = wheel_raw(ppp, events);
            apply_wheel_raw_input(&self.ctx, &mut raw, policy);
            let seen = raw.clone();
            let mut out = self.ctx.run_ui(raw, draw);
            out.textures_delta.clear();
            seen
        }

        fn tick_page(
            &self,
            policy: WheelScrollLines,
            ppp: f32,
            events: Vec<egui::Event>,
            id_salt: &'static str,
            content_height: f32,
        ) -> (egui::RawInput, f32) {
            let mut scroll_id = egui::Id::NULL;
            let seen = self.tick(policy, ppp, events, |ui| {
                scroll_id = ui.make_persistent_id(egui::IdSalt::new(id_salt));
                widgets::page_scroll(ui, id_salt, |ui| {
                    ui.add_space(content_height);
                });
            });
            let offset = egui::scroll_area::State::load(&self.ctx, scroll_id)
                .map_or(0.0, |state| state.clamped_offset().y);
            (seen, offset)
        }

        fn settle_page(
            &self,
            policy: WheelScrollLines,
            ppp: f32,
            id_salt: &'static str,
            content_height: f32,
            frames: usize,
        ) -> f32 {
            let mut offset = 0.0;
            for _ in 0..frames {
                (_, offset) = self.tick_page(policy, ppp, Vec::new(), id_salt, content_height);
            }
            offset
        }
    }

    fn overview_doc(lines: usize) -> OverviewDocument {
        OverviewDocument::from_lines(
            (0..lines)
                .map(|index| OverviewLine::plain(format!("行 {index}: 参数总览测试内容")))
                .collect(),
            "",
        )
    }

    fn tick_overview(
        harness: &WheelHarness,
        policy: WheelScrollLines,
        ppp: f32,
        events: Vec<egui::Event>,
        doc: &OverviewDocument,
        id_salt: &'static str,
    ) -> (egui::RawInput, f32) {
        let mut scroll_id = egui::Id::NULL;
        let seen = harness.tick(policy, ppp, events, |ui| {
            let output = crate::components::overview::show_document(
                ui,
                crate::theme::Theme::dark(),
                doc,
                id_salt,
                crate::components::overview::OverviewViewConfig::default(),
            );
            scroll_id = output.scroll_id;
        });
        let offset = egui::scroll_area::State::load(&harness.ctx, scroll_id)
            .map_or(0.0, |state| state.clamped_offset().y);
        (seen, offset)
    }

    fn settle_overview(
        harness: &WheelHarness,
        policy: WheelScrollLines,
        ppp: f32,
        doc: &OverviewDocument,
        id_salt: &'static str,
        frames: usize,
    ) -> f32 {
        let mut offset = 0.0;
        for _ in 0..frames {
            (_, offset) = tick_overview(harness, policy, ppp, Vec::new(), doc, id_salt);
        }
        offset
    }

    fn tick_rows(
        harness: &WheelHarness,
        policy: WheelScrollLines,
        ppp: f32,
        events: Vec<egui::Event>,
        id_salt: &'static str,
    ) -> (egui::RawInput, f32) {
        let mut scroll_id = egui::Id::NULL;
        let mut items: Vec<String> = (0..30).map(|index| format!("列表项 {index}")).collect();
        let mut selected = None;
        let seen = harness.tick(policy, ppp, events, |ui| {
            scroll_id = ui.make_persistent_id(egui::IdSalt::new(id_salt));
            let _ = widgets::editable_list(ui, id_salt, &mut items, &mut selected, 120.0);
        });
        let offset = egui::scroll_area::State::load(&harness.ctx, scroll_id)
            .map_or(0.0, |state| state.clamped_offset().y);
        (seen, offset)
    }

    fn settle_rows(
        harness: &WheelHarness,
        policy: WheelScrollLines,
        ppp: f32,
        id_salt: &'static str,
        frames: usize,
    ) -> f32 {
        let mut offset = 0.0;
        for _ in 0..frames {
            (_, offset) = tick_rows(harness, policy, ppp, Vec::new(), id_salt);
        }
        offset
    }

    fn assert_close(actual: f32, expected: f32, what: &str, tolerance: f32) {
        assert!(
            (actual - expected).abs() < tolerance,
            "{what}: 实际 {actual}，期望 {expected}（容差 {tolerance}）"
        );
    }

    #[test]
    fn page_fixed_40_device_px_ignores_system_policy() {
        let pos = wheel_pointer();
        for policy in [
            WheelScrollLines::Unknown,
            WheelScrollLines::Disabled,
            WheelScrollLines::Page,
            WheelScrollLines::Lines(3),
        ] {
            for ppp in [1.0_f32, 1.5, 2.0] {
                let harness = WheelHarness::new();
                let id = "wheel-page-fixed-40";
                let _ = harness.tick_page(
                    policy,
                    ppp,
                    vec![egui::Event::PointerMoved(pos)],
                    id,
                    4000.0,
                );
                let (seen, offset) = harness.tick_page(
                    policy,
                    ppp,
                    vec![
                        egui::Event::PointerMoved(pos),
                        wheel_line(-1.0, egui::Modifiers::NONE),
                    ],
                    id,
                    4000.0,
                );
                let events = wheel_events(&seen);
                assert_eq!(events.len(), 1, "policy={policy:?} ppp={ppp}");
                assert_wheel_point(
                    &events[0],
                    -40.0 / ppp,
                    &format!("Page 固定 40 设备像素/ppp（policy={policy:?} ppp={ppp}）"),
                );
                let target = wheel::hover_target(&harness.ctx, pos).expect("应命中 Page 目标");
                assert_eq!(target.kind, TargetKind::Page);
                assert_close(
                    target.line_height,
                    42.0,
                    "Page 的 hover_line_height 仍是主题行高 42（用于界面缩放折算）",
                    1e-4,
                );
                assert!(
                    offset > 0.0,
                    "Page 必须实际滚动（policy={policy:?} ppp={ppp}）"
                );
                let total = harness.settle_page(policy, ppp, id, 4000.0, 100);
                assert_close(
                    total,
                    40.0 / ppp,
                    &format!("Page 单格总滚动量应为 40 设备像素（policy={policy:?} ppp={ppp}）"),
                    0.05,
                );
            }
        }
    }

    #[test]
    fn disabled_0_still_scrolls_page_but_blocks_text_rows() {
        let pos = wheel_pointer();

        let page = WheelHarness::new();
        let page_id = "wheel-disabled-page";
        let _ = page.tick_page(
            WheelScrollLines::Disabled,
            1.0,
            vec![egui::Event::PointerMoved(pos)],
            page_id,
            2000.0,
        );
        let (seen, _) = page.tick_page(
            WheelScrollLines::Disabled,
            1.0,
            vec![
                egui::Event::PointerMoved(pos),
                wheel_line(-1.0, egui::Modifiers::NONE),
            ],
            page_id,
            2000.0,
        );
        let events = wheel_events(&seen);
        assert_eq!(events.len(), 1, "系统 0 时 Page 仍保留滚轮事件");
        assert_wheel_point(&events[0], -40.0, "系统 0 下 Page 仍固定 40 设备像素");
        let total = page.settle_page(WheelScrollLines::Disabled, 1.0, page_id, 2000.0, 100);
        assert_close(total, 40.0, "系统 0 下页面仍应滚动 40 设备像素", 0.05);

        let doc = overview_doc(120);
        let text = WheelHarness::new();
        let text_id = "wheel-disabled-text";
        let _ = tick_overview(
            &text,
            WheelScrollLines::Disabled,
            1.0,
            vec![egui::Event::PointerMoved(pos)],
            &doc,
            text_id,
        );
        let (seen, _) = tick_overview(
            &text,
            WheelScrollLines::Disabled,
            1.0,
            vec![
                egui::Event::PointerMoved(pos),
                wheel_line(1.0, egui::Modifiers::NONE),
            ],
            &doc,
            text_id,
        );
        assert!(
            wheel_events(&seen).is_empty(),
            "系统 0 下 Text 目标必须移除无修饰纯垂直滚轮"
        );
        let total = settle_overview(&text, WheelScrollLines::Disabled, 1.0, &doc, text_id, 10);
        assert_eq!(total, 0.0, "系统 0 下 Text 目标不得滚动");
        assert_eq!(
            wheel::hover_target(&text.ctx, pos).expect("Text 目标").kind,
            TargetKind::Text
        );

        let rows = WheelHarness::new();
        let rows_id = "wheel-disabled-rows";
        let _ = tick_rows(
            &rows,
            WheelScrollLines::Disabled,
            1.0,
            vec![egui::Event::PointerMoved(pos)],
            rows_id,
        );
        let (seen, _) = tick_rows(
            &rows,
            WheelScrollLines::Disabled,
            1.0,
            vec![
                egui::Event::PointerMoved(pos),
                wheel_line(1.0, egui::Modifiers::NONE),
            ],
            rows_id,
        );
        assert!(
            wheel_events(&seen).is_empty(),
            "系统 0 下 Rows 目标必须移除无修饰纯垂直滚轮"
        );
        let total = settle_rows(&rows, WheelScrollLines::Disabled, 1.0, rows_id, 10);
        assert_eq!(total, 0.0, "系统 0 下 Rows 目标不得滚动");
        assert_eq!(
            wheel::hover_target(&rows.ctx, pos).expect("Rows 目标").kind,
            TargetKind::Rows
        );
    }

    #[test]
    fn text_rows_lines_n_and_system_page_use_target_heights() {
        let pos = wheel_pointer();
        let doc = overview_doc(120);

        // Text：总览固定 20px 行距。
        for policy in [WheelScrollLines::Lines(3), WheelScrollLines::Page] {
            let harness = WheelHarness::new();
            let id = "wheel-text-target-height";
            let _ = tick_overview(
                &harness,
                policy,
                1.0,
                vec![egui::Event::PointerMoved(pos)],
                &doc,
                id,
            );
            let (seen, _) = tick_overview(
                &harness,
                policy,
                1.0,
                vec![
                    egui::Event::PointerMoved(pos),
                    wheel_line(-1.0, egui::Modifiers::NONE),
                ],
                &doc,
                id,
            );
            let target = wheel::hover_target(&harness.ctx, pos).expect("Text 目标");
            assert_eq!(target.kind, TargetKind::Text);
            assert_close(target.line_height, 20.0, "总览文本行高 20", 1e-4);
            let expected = match policy {
                WheelScrollLines::Lines(n) => f32::from(n) * target.line_height,
                WheelScrollLines::Page => target.page_height,
                other => panic!("unexpected policy {other:?}"),
            };
            let events = wheel_events(&seen);
            assert_eq!(events.len(), 1, "policy={policy:?}");
            assert_wheel_point(
                &events[0],
                -expected,
                &format!("Text 目标按行高/视口高换算（policy={policy:?}）"),
            );
            let total = settle_overview(&harness, policy, 1.0, &doc, id, 120);
            assert_close(
                total,
                expected,
                &format!("Text 目标总滚动量（policy={policy:?}）"),
                0.5,
            );
        }

        // Rows：可编辑列表实际行高（26 控件 + 上下 3px 边距 + 默认行距 6 = 38）。
        for policy in [WheelScrollLines::Lines(3), WheelScrollLines::Page] {
            let harness = WheelHarness::new();
            let id = "wheel-rows-target-height";
            let _ = tick_rows(
                &harness,
                policy,
                1.0,
                vec![egui::Event::PointerMoved(pos)],
                id,
            );
            let (seen, _) = tick_rows(
                &harness,
                policy,
                1.0,
                vec![
                    egui::Event::PointerMoved(pos),
                    wheel_line(-1.0, egui::Modifiers::NONE),
                ],
                id,
            );
            let target = wheel::hover_target(&harness.ctx, pos).expect("Rows 目标");
            assert_eq!(target.kind, TargetKind::Rows);
            assert_close(target.line_height, 38.0, "可编辑列表实际行高", 1e-4);
            let expected = match policy {
                WheelScrollLines::Lines(n) => f32::from(n) * target.line_height,
                WheelScrollLines::Page => target.page_height,
                other => panic!("unexpected policy {other:?}"),
            };
            let events = wheel_events(&seen);
            assert_eq!(events.len(), 1, "policy={policy:?}");
            assert_wheel_point(
                &events[0],
                -expected,
                &format!("Rows 目标按行高/视口高换算（policy={policy:?}）"),
            );
            let total = settle_rows(&harness, policy, 1.0, id, 120);
            assert_close(
                total,
                expected,
                &format!("Rows 目标总滚动量（policy={policy:?}）"),
                0.5,
            );
        }
    }

    #[test]
    fn unknown_policy_preserves_egui_defaults_for_text_rows() {
        let pos = wheel_pointer();
        let doc = overview_doc(120);

        let text = WheelHarness::new();
        let text_id = "wheel-unknown-text";
        let _ = tick_overview(
            &text,
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(pos)],
            &doc,
            text_id,
        );
        let original = wheel_line(-1.0, egui::Modifiers::NONE);
        let (seen, _) = tick_overview(
            &text,
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(pos), original.clone()],
            &doc,
            text_id,
        );
        assert_eq!(
            wheel_events(&seen),
            vec![original.clone()],
            "Unknown 下 Text 目标必须原样交还 egui"
        );
        let total = settle_overview(&text, WheelScrollLines::Unknown, 1.0, &doc, text_id, 120);
        assert_close(total, 40.0, "Unknown 下 Text 保持 egui 默认 40 点/格", 0.5);

        let rows = WheelHarness::new();
        let rows_id = "wheel-unknown-rows";
        let _ = tick_rows(
            &rows,
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(pos)],
            rows_id,
        );
        let (seen, _) = tick_rows(
            &rows,
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(pos), original.clone()],
            rows_id,
        );
        assert_eq!(
            wheel_events(&seen),
            vec![original],
            "Unknown 下 Rows 目标必须原样交还 egui"
        );
        let total = settle_rows(&rows, WheelScrollLines::Unknown, 1.0, rows_id, 120);
        assert_close(total, 40.0, "Unknown 下 Rows 保持 egui 默认 40 点/格", 0.5);
    }

    fn tick_page_with_unregistered_popup(
        harness: &WheelHarness,
        policy: WheelScrollLines,
        ppp: f32,
        events: Vec<egui::Event>,
        popup_rect: egui::Rect,
    ) -> (egui::RawInput, f32) {
        let mut scroll_id = egui::Id::NULL;
        let seen = harness.tick(policy, ppp, events, |ui| {
            scroll_id = ui.make_persistent_id(egui::IdSalt::new("wheel-popup-under-page"));
            widgets::page_scroll(ui, "wheel-popup-under-page", |ui| {
                ui.add_space(2000.0);
            });
            let ctx = ui.ctx().clone();
            egui::Area::new(egui::Id::unique("ffmpegfreeui-rs-wheel-unregistered-popup"))
                .fixed_pos(popup_rect.min)
                .order(egui::Order::Foreground)
                .interactable(true)
                .constrain(false)
                .show(&ctx, |ui| {
                    ui.allocate_exact_size(popup_rect.size(), egui::Sense::hover());
                });
        });
        let offset = egui::scroll_area::State::load(&harness.ctx, scroll_id)
            .map_or(0.0, |state| state.clamped_offset().y);
        (seen, offset)
    }

    #[test]
    fn unregistered_popup_falls_back_to_text() {
        let popup_rect =
            egui::Rect::from_min_size(egui::pos2(350.0, 150.0), egui::vec2(240.0, 200.0));
        let pos = popup_rect.center();
        for policy in [
            WheelScrollLines::Unknown,
            WheelScrollLines::Disabled,
            WheelScrollLines::Page,
            WheelScrollLines::Lines(3),
        ] {
            let harness = WheelHarness::new();
            for _ in 0..2 {
                let _ = tick_page_with_unregistered_popup(
                    &harness,
                    policy,
                    1.0,
                    vec![egui::Event::PointerMoved(pos)],
                    popup_rect,
                );
            }
            let original = wheel_line(1.0, egui::Modifiers::NONE);
            let (seen, offset) = tick_page_with_unregistered_popup(
                &harness,
                policy,
                1.0,
                vec![egui::Event::PointerMoved(pos), original.clone()],
                popup_rect,
            );
            assert!(
                wheel::hover_target(&harness.ctx, pos).is_none(),
                "未登记弹层所在层无目标，不得回退下层 Page（policy={policy:?}）"
            );
            assert_eq!(
                wheel::hover_target(&harness.ctx, egui::pos2(50.0, 50.0))
                    .expect("弹层外的 Page 目标仍在")
                    .kind,
                TargetKind::Page
            );
            let events = wheel_events(&seen);
            match policy {
                WheelScrollLines::Unknown => {
                    assert_eq!(events, vec![original], "Unknown：未登记弹层原样交还 egui");
                }
                WheelScrollLines::Disabled => {
                    assert!(events.is_empty(), "Disabled：未登记弹层移除滚轮");
                }
                WheelScrollLines::Page => {
                    assert_eq!(events.len(), 1);
                    assert_wheel_point(&events[0], 700.0, "未登记弹层按主视口高翻页");
                }
                WheelScrollLines::Lines(3) => {
                    assert_eq!(events.len(), 1);
                    let base = wheel::base_line_height(&harness.ctx);
                    assert_wheel_point(&events[0], 3.0 * base, "未登记弹层按正文行高 N 行");
                    assert!(
                        (3.0 * base - 40.0).abs() > 0.5 && (3.0 * base - 3.0 * 42.0).abs() > 0.5,
                        "未登记回退不得误用 Page 固定 40 或主题行高 42：base={base}"
                    );
                }
                WheelScrollLines::Lines(_) => unreachable!(),
            }
            assert_eq!(
                offset, 0.0,
                "指针在未登记弹层上时底层 Page 不得被双滚（policy={policy:?}）"
            );
        }
    }

    #[test]
    fn hover_target_selection_by_layer_and_seq() {
        let pos = egui::pos2(300.0, 100.0);
        let harness = WheelHarness::new();
        let mut items: Vec<String> = (0..10).map(|index| format!("嵌套项 {index}")).collect();
        let mut selected = None;
        let mut draw_nested = |ui: &mut egui::Ui| {
            widgets::page_scroll(ui, "wheel-nested-outer", |ui| {
                ui.add_space(40.0);
                let _ = widgets::editable_list(
                    ui,
                    "wheel-nested-inner",
                    &mut items,
                    &mut selected,
                    100.0,
                );
            });
        };
        let _ = harness.tick(
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(pos)],
            &mut draw_nested,
        );
        let _ = harness.tick(
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(pos)],
            &mut draw_nested,
        );
        let inner = wheel::hover_target(&harness.ctx, pos).expect("嵌套内层应命中 Rows");
        assert_eq!(inner.kind, TargetKind::Rows, "内层 Rows 优先于外层 Page");
        assert_close(inner.line_height, 38.0, "嵌套内层行高", 1e-4);
        let outer =
            wheel::hover_target(&harness.ctx, egui::pos2(900.0, 650.0)).expect("外层应命中 Page");
        assert_eq!(outer.kind, TargetKind::Page, "内层以外仍是 Page");

        // 同层同矩形：后登记（seq 更大）优先。
        let seq_harness = WheelHarness::new();
        let rect = egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(400.0, 300.0));
        let seq_pos = rect.center();
        let _ = seq_harness.tick(
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(seq_pos)],
            |ui| {
                wheel::record_scroll_target_rect(ui, rect, TargetKind::Text, 17.0, rect.height());
                wheel::record_scroll_target_rect(ui, rect, TargetKind::Rows, 23.0, rect.height());
            },
        );
        let _ = seq_harness.tick(
            WheelScrollLines::Unknown,
            1.0,
            vec![egui::Event::PointerMoved(seq_pos)],
            |ui| {
                ui.label("promote");
            },
        );
        let hit = wheel::hover_target(&seq_harness.ctx, seq_pos).expect("同层同矩形应命中");
        assert_eq!(hit.kind, TargetKind::Rows, "同层同矩形取后登记");
        assert_close(hit.line_height, 23.0, "同层同矩形 seq 最大", 1e-4);

        // 二级导航/参数页共用辅助：param_page_scroll 也登记 Page。
        let helper_harness = WheelHarness::new();
        let helper_pos = wheel_pointer();
        for _ in 0..2 {
            let _ = helper_harness.tick(
                WheelScrollLines::Unknown,
                1.0,
                vec![egui::Event::PointerMoved(helper_pos)],
                |ui| {
                    widgets::param_page_scroll(ui, "wheel-param-page-helper", |ui| {
                        ui.add_space(200.0);
                    });
                },
            );
        }
        let helper_target = wheel::hover_target(&helper_harness.ctx, helper_pos)
            .expect("param_page_scroll 应登记 Page 目标");
        assert_eq!(helper_target.kind, TargetKind::Page);
        assert_close(
            helper_target.line_height,
            42.0,
            "Page 行高归一主题 42",
            1e-4,
        );
    }

    #[test]
    fn modifier_wheels_unchanged() {
        let pos = wheel_pointer();
        let shift = wheel_line(1.0, egui::Modifiers::SHIFT);
        let ctrl = wheel_line(1.0, egui::Modifiers::CTRL);
        let alt = wheel_line(1.0, egui::Modifiers::ALT);
        let horizontal = wheel_line(1.0, egui::Modifiers::NONE);
        let horizontal = match horizontal {
            egui::Event::MouseWheel {
                unit,
                phase,
                source,
                modifiers,
                ..
            } => egui::Event::MouseWheel {
                unit,
                delta: egui::vec2(1.0, 1.0),
                phase,
                source,
                modifiers,
            },
            other => other,
        };
        let non_wheel = egui::Event::Text("保留事件".to_owned());
        let events = vec![
            egui::Event::PointerMoved(pos),
            shift,
            ctrl,
            alt,
            horizontal,
            non_wheel,
        ];

        for policy in [
            WheelScrollLines::Unknown,
            WheelScrollLines::Disabled,
            WheelScrollLines::Page,
            WheelScrollLines::Lines(3),
        ] {
            let page = WheelHarness::new();
            let page_id = "wheel-modifier-page";
            let _ = page.tick_page(
                policy,
                1.0,
                vec![egui::Event::PointerMoved(pos)],
                page_id,
                1000.0,
            );
            let seen = page
                .tick_page(policy, 1.0, events.clone(), page_id, 1000.0)
                .0;
            assert_eq!(
                seen.events, events,
                "Page 目标下修饰键/横向/非滚轮事件必须原样保留（policy={policy:?}）"
            );

            let doc = overview_doc(60);
            let text = WheelHarness::new();
            let text_id = "wheel-modifier-text";
            let _ = tick_overview(
                &text,
                policy,
                1.0,
                vec![egui::Event::PointerMoved(pos)],
                &doc,
                text_id,
            );
            let (seen, _) = tick_overview(&text, policy, 1.0, events.clone(), &doc, text_id);
            assert_eq!(
                seen.events, events,
                "Text 目标下修饰键/横向/非滚轮事件必须原样保留（policy={policy:?}）"
            );
        }
    }

    #[test]
    fn scroll_call_sites_record_targets() {
        fn production_prefix(source: &str) -> &str {
            let mut offset = 0usize;
            let mut previous_was_cfg_test = false;
            for line in source.split_inclusive('\n') {
                let trimmed = line.trim();
                if previous_was_cfg_test
                    && (trimmed.starts_with("mod tests")
                        || trimmed.starts_with("pub(crate) mod tests")
                        || trimmed.starts_with("pub mod tests"))
                {
                    return &source[..offset];
                }
                previous_was_cfg_test = trimmed == "#[cfg(test)]";
                offset += line.len();
            }
            source
        }

        fn collect_rs(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .expect("读取源码目录")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            entries.sort();
            for entry in entries {
                if entry.is_dir() {
                    collect_rs(&entry, files);
                } else if entry.extension().is_some_and(|ext| ext == "rs") {
                    files.push(entry);
                }
            }
        }

        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&src_root, &mut files);
        let mut violations = Vec::new();
        for file in files {
            let relative = file
                .strip_prefix(&src_root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            let source = std::fs::read_to_string(&file).expect("读取源码");
            let production = production_prefix(&source);
            let mut calls: Vec<(usize, &str)> = Vec::new();
            let mut offset = 0usize;
            for line in production.split_inclusive('\n') {
                let trimmed = line.trim_start();
                if !trimmed.starts_with("//") {
                    for pattern in ["ScrollArea::", "TableBuilder::new("] {
                        if let Some(found) = line.find(pattern) {
                            calls.push((offset + found, pattern));
                            break;
                        }
                    }
                }
                offset += line.len();
            }
            for (index, (start, pattern)) in calls.iter().enumerate() {
                let next_call = calls.get(index + 1).map_or(production.len(), |(at, _)| *at);
                let followed = production[*start..next_call].contains("record_scroll_target");
                if followed {
                    continue;
                }
                // 仅横向滚动的 ScrollArea 不登记垂直目标。
                if relative == "pages/queue_log.rs" && *pattern == "ScrollArea::" {
                    let line_end = production[*start..]
                        .find('\n')
                        .map_or(production.len(), |at| *start + at);
                    if production[*start..line_end].contains("ScrollArea::horizontal") {
                        continue;
                    }
                }
                violations.push(format!(
                    "{relative}: {pattern} @ byte {start} 后没有 record_scroll_target"
                ));
            }
        }
        assert!(
            violations.is_empty(),
            "以下 ScrollArea/TableBuilder 生产调用点缺少滚轮目标登记：{violations:#?}"
        );
    }

    #[test]
    fn scroll_style_is_owned_by_theme_without_local_overrides() {
        fn production_prefix(source: &str) -> &str {
            let mut offset = 0usize;
            let mut previous_was_cfg_test = false;
            for line in source.split_inclusive('\n') {
                let trimmed = line.trim();
                if previous_was_cfg_test
                    && (trimmed.starts_with("mod tests")
                        || trimmed.starts_with("pub(crate) mod tests")
                        || trimmed.starts_with("pub mod tests"))
                {
                    return &source[..offset];
                }
                previous_was_cfg_test = trimmed == "#[cfg(test)]";
                offset += line.len();
            }
            source
        }

        fn collect_rs(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .expect("读取源码目录")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            entries.sort();
            for entry in entries {
                if entry.is_dir() {
                    collect_rs(&entry, files);
                } else if entry.extension().is_some_and(|ext| ext == "rs") {
                    files.push(entry);
                }
            }
        }

        let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&src_root, &mut files);
        let mut violations = Vec::new();
        for file in files {
            let relative = file
                .strip_prefix(&src_root)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            if relative == "theme.rs" {
                continue;
            }
            let source = std::fs::read_to_string(&file).expect("读取源码");
            let production = production_prefix(&source);
            for (line_number, line) in production.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                for pattern in [
                    "spacing_mut().scroll",
                    "spacing.scroll =",
                    ".scroll.bar_width =",
                    ".scroll.bar_inner_margin =",
                    ".scroll.bar_outer_margin =",
                ] {
                    if line.contains(pattern) {
                        violations.push(format!(
                            "{relative}:{}: 本地滚动条样式覆盖「{pattern}」",
                            line_number + 1
                        ));
                    }
                }
            }
        }
        assert!(
            violations.is_empty(),
            "滚动条样式（bar_width/bar_inner_margin/bar_outer_margin）必须仅由 theme.rs 统一设置：{violations:#?}"
        );
    }

    #[test]
    fn page_targets_cover_secondary_windows_and_tools_pages() {
        // 二级窗口（如质量图表窗口）：内容区按 Page 目标登记，窗口内图表/滚轮跟随 Page。
        let window_harness = WheelHarness::new();
        let mut theme = crate::theme::Theme::dark();
        theme.animations = false;
        theme.apply(&window_harness.ctx, 1.0);
        let window_pos = egui::pos2(500.0, 350.0);
        for _ in 0..2 {
            let _ = window_harness.tick(
                WheelScrollLines::Unknown,
                1.0,
                vec![egui::Event::PointerMoved(window_pos)],
                |ui| {
                    let ctx = ui.ctx().clone();
                    let _ = widgets::secondary_window(
                        egui::Id::unique("wheel-page-secondary-window"),
                        "滚轮 Page 目标测试窗口",
                    )
                    .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                    .show(&ctx, |ui| {
                        ui.allocate_exact_size(egui::vec2(400.0, 300.0), egui::Sense::hover());
                    });
                },
            );
        }
        let window_target = wheel::hover_target(&window_harness.ctx, window_pos)
            .expect("二级窗口内容区应登记 Page 目标");
        assert_eq!(window_target.kind, TargetKind::Page);
        assert_close(
            window_target.line_height,
            42.0,
            "Page 行高归一主题 42",
            1e-4,
        );

        // 工具页内容区（比特率图表所在页）：登记 Page 目标。
        let tools_harness = WheelHarness::new();
        let tools_pos = egui::pos2(600.0, 500.0);
        let mut state = test_state();
        state.tools_page = crate::state::ToolsPage::Bitrate;
        let (cmd_tx, _cmd_rx) = crate::events::ui_command_channel();
        for _ in 0..2 {
            let _ = tools_harness.tick(
                WheelScrollLines::Unknown,
                1.0,
                vec![egui::Event::PointerMoved(tools_pos)],
                |ui| {
                    crate::pages::tools::show(&mut state, ui, &cmd_tx);
                },
            );
        }
        let tools_target = wheel::hover_target(&tools_harness.ctx, tools_pos)
            .expect("工具页内容区应登记 Page 目标");
        assert_eq!(tools_target.kind, TargetKind::Page);
        assert_close(
            tools_target.line_height,
            42.0,
            "工具页 Page 行高归一主题 42",
            1e-4,
        );
    }
}
