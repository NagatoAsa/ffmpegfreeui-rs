//! 调试播放器页：沿用 3FUI `Form_v6_调试播放器` 的工具行/视频区结构，横向填满可用宽度，
//! 在页面内嵌视频画面 + ffplay 后台音频。
//!
//! 布局/交互对齐（静态阅读上游 Designer/源码推断，独立实现，不复制代码与文案）：
//! - 顶部 42 高工具行：左侧「打开」「关闭」两个 80×32 按钮（间距 10），右侧进度条占满
//!   剩余宽度，显示「当前 / 总时长」并支持点击/拖动跳转；
//! - 工具行以下全部空间是视频区（无纵向滚动、无状态行、无参数区/说明区）：无画面时居中
//!   显示空状态提示，播放时把 1280×720 帧按 16:9 等比居中绘制，周边黑底；
//! - 「打开」用系统文件对话框选择媒体后立即播放；「关闭」停止并清空画面；媒体文件拖入
//!   本页立即播放（对齐上游 `ModernPanel2_DragDrop`）；进度条跳转通过 `start_seconds`
//!   从目标位置重新解码；
//! - 播放参数固定用 [`PlayerOptions`] 默认值（起点 0、全长、无滤镜、不循环、音量 100）。
//!
//! 实现：
//! - 视频：外部 ffmpeg 子进程把媒体解码为固定 1280×720 RGBA rawvideo，从 stdout 读完整
//!   帧到「最新帧」槽；本页每帧取最新帧上传 egui 纹理；
//! - 音频：ffplay 以 `-nodisp -vn -autoexit` 在后台播放（无窗口）；ffplay 缺失/失败不影响
//!   视频画面，启动/播放错误统一走应用通知；
//! - 生命周期：停止按钮、退出路径的 [`shutdown_player_process`] 与离开本页（看门狗）都会
//!   终止视频/音频进程；页面状态（含纹理、播放起点）保存在本模块静态区，跨帧复用。
//!
//! 路由 id：`player`；不修改 `AppState`/`app.rs`。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_platform::player::{
    FRAME_BYTES, PlayerHandle, PlayerOptions, PlayerStatus, VIDEO_HEIGHT, VIDEO_WIDTH,
};

use crate::events::UiCommand;
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
use crate::native_picker;
use crate::state::AppState;
use crate::theme::{self, Theme};
use crate::widgets;

/// 3FUI 工具行/视频区的结构语义；页面本身横向填满 CentralPanel 可用宽度，不再限宽 849。
/// 工具行按钮宽 80（3FUI `MB_打开`/`MB_关闭` Size 80×32）。
const TOOLBAR_BUTTON_WIDTH: f32 = 80.0;
/// 工具行按钮间距 10(3FUI `JustEmptyControl` Width 10)。
const TOOLBAR_BUTTON_GAP: f32 = 10.0;
/// 工具行底部留白 10（3FUI `Panel2.Padding = (0,0,0,10)`；行高合计 42）。
const TOOLBAR_BOTTOM_PAD: f32 = 10.0;
/// 进度条高度 32（与按钮同高，3FUI `ExcellentProgressBar1` Height 32）。
const PROGRESS_HEIGHT: f32 = 32.0;
/// 视频区黑底（播放画面周边统一黑底，不随深浅主题变化）。
const VIDEO_BG: egui::Color32 = egui::Color32::BLACK;
/// 空状态标题颜色（黑底上的浅灰，深浅主题都清晰）。
const EMPTY_TITLE_COLOR: egui::Color32 = egui::Color32::from_rgb(232, 232, 232);
/// 空状态提示颜色。
const EMPTY_HINT_COLOR: egui::Color32 = egui::Color32::from_rgb(154, 154, 154);
/// 空状态文案（本实现自有措辞；不照抄上游的「Windows 11 绑定窗口」说明）。
const EMPTY_TITLE: &str = "未打开视频";
const EMPTY_HINT: &str = "点击「打开」选择媒体文件，或把文件拖到这里";
/// 已开始播放但首帧未到时的提示。
const LOADING_TITLE: &str = "正在加载画面…";
const LOADING_HINT: &str = "首帧解码完成后会显示在这里";
/// 播放中的重绘间隔（约 60fps；帧到达时纹理立即更新）。
const REPAINT_INTERVAL: Duration = Duration::from_millis(16);
/// 离开本页后多久未再渲染就自动停止播放（看门狗轮询间隔见 [`WATCHDOG_TICK`]）。
const PAGE_LEAVE_STOP_AFTER: Duration = Duration::from_millis(1500);
/// 离开页看门狗的轮询间隔。
const WATCHDOG_TICK: Duration = Duration::from_millis(250);
/// 视频纹理名（同一页面内复用同一张纹理，逐帧 `set` 更新）。
const VIDEO_TEXTURE_NAME: &str = "player-video-frame";

/// 当前播放会话（静态持有；UI 每帧轮询，退出/离开页面时终止）。
static SESSION: OnceLock<Mutex<Option<PlayerHandle>>> = OnceLock::new();
/// 应用启动时刻（看门狗计算时间差用）。
static APP_START: OnceLock<Instant> = OnceLock::new();
/// 本页最近一次渲染的时间戳（毫秒，相对 [`APP_START`]）。
static PAGE_RENDER_TICK_MS: AtomicU64 = AtomicU64::new(0);
/// 离开页看门狗是否在运行（保证同一时刻只有一个）。
static WATCHDOG_RUNNING: AtomicBool = AtomicBool::new(false);
/// 看门狗自动停止播放后留给页面展示的说明。
static LEAVE_NOTE: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// 页面状态（跨帧保存；纹理也保存在这里）。
struct PlayerPageState {
    /// 当前媒体文件（进度条跳转时从同一文件重新解码；不在 UI 上显示）。
    media: Option<PathBuf>,
    /// 视频纹理（第一帧到达时创建，之后逐帧更新）。
    texture: Option<egui::TextureHandle>,
    /// 最近一次播放器状态快照（播放结束后保留最终位置）。
    status: Option<PlayerStatus>,
    /// 本次播放的起点（绝对秒；进度显示 = 播放起点 + 解码相对位置）。
    playback_start: f64,
    /// 拖动进度条时的预览位置（绝对秒；释放后从该位置重启解码）。
    seek_preview: Option<f64>,
    /// 无头/容器/强制自研模式下的内置文件选择器（桌面默认仍用系统原生对话框）。
    picker: Option<FilePicker>,
}

impl Default for PlayerPageState {
    fn default() -> Self {
        Self {
            media: None,
            texture: None,
            status: None,
            playback_start: 0.0,
            seek_preview: None,
            picker: None,
        }
    }
}

fn page_state() -> MutexGuard<'static, PlayerPageState> {
    static STATE: OnceLock<Mutex<PlayerPageState>> = OnceLock::new();
    let mutex = STATE.get_or_init(|| Mutex::new(PlayerPageState::default()));
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn session_slot() -> &'static Mutex<Option<PlayerHandle>> {
    SESSION.get_or_init(|| Mutex::new(None))
}

fn lock_session() -> MutexGuard<'static, Option<PlayerHandle>> {
    match session_slot().lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn has_session() -> bool {
    lock_session().is_some()
}

/// 退出前停止本页启动的播放器（视频解码 + ffplay 后台音频）。
///
/// app 主程序退出路径拿不到页面内的静态进程句柄，由 UI 提供该入口供 main 调用：
/// - **幂等**：没有运行中的播放器（含从未打开过本页）时返回 0，可重复调用；
/// - **不 panic**：页面/会话锁中毒时取回内部值继续处理；
/// - **best-effort**：终止进程失败也只影响遗留子进程，不向调用方传播错误；
/// - 返回被停止的播放器会话数（当前最多 1，因为同一时刻只允许一个播放器）。
pub fn shutdown_player_process() -> usize {
    let taken = lock_session().take();
    match taken {
        Some(mut player) => {
            player.stop();
            1
        }
        None => 0,
    }
}

/// 页面入口：渲染调试播放器页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = theme::current(ui.ctx());
    mark_page_render();

    let mut page = page_state();
    let page = &mut *page;
    // 离开本页的看门狗已停止播放（进程在后台被终止）：清掉旧画面并提示。
    if let Some(note) = take_leave_note() {
        state.info(note);
        page.texture = None;
        page.status = None;
        page.seek_preview = None;
    }

    // 拖放媒体文件到本页立即播放（对齐 3FUI `ModernPanel2_DragDrop`）。
    let dropped_path: Option<PathBuf> = ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .first()
            .map(|file| file.path().to_path_buf())
    });

    // 1) 取最新帧、更新纹理；轮询视频进程是否自然结束。
    let mut playback_end = None;
    if has_session() {
        let mut slot = lock_session();
        if let Some(player) = slot.as_mut() {
            if let Some(frame) = player.take_frame() {
                update_video_texture(ui.ctx(), page, &frame);
                player.recycle_frame(frame);
            }
            playback_end = player.poll_exit();
            page.status = Some(player.status());
        }
    }
    if let Some(end) = playback_end {
        if let Some(mut player) = lock_session().take() {
            player.stop();
        }
        page.seek_preview = None;
        if end.success {
            state.info("播放结束");
        } else {
            let status = page.status.clone().unwrap_or_default();
            let detail = status
                .last_error
                .unwrap_or_else(|| "ffmpeg 未输出错误详情".to_owned());
            state.error(format!(
                "视频播放异常退出（{}）：{detail}",
                exit_code_text(end.code)
            ));
        }
    }

    // 2) 计算进度（绝对位置 = 本次播放起点 + 解码相对位置）。
    let running = has_session();
    let status = page.status.clone().unwrap_or_default();
    let total = if status.total_seconds.is_finite() && status.total_seconds > 0.0 {
        status.total_seconds
    } else {
        0.0
    };
    let raw_position = page.playback_start + status.position_seconds;
    let mut position = page.seek_preview.unwrap_or(raw_position);
    position = if total > 0.0 {
        position.clamp(0.0, total)
    } else {
        position.max(0.0)
    };

    let mut open_clicked = false;
    let mut close_clicked = false;
    let mut commit_seek: Option<f64> = None;

    // 3FUI `ModernPanel1.Padding=20` 由 CentralPanel 提供；这里横向填满可用宽度并取消滚动。
    // CentralPanel 的 Ui 已按面板宽度展开，工具行/视频区都使用同一份内容宽度。
    let content_width = content_width(ui.available_width());
    ui.set_max_width(content_width);
    let progress_width = progress_bar_width(content_width);
    // 工具行内/行间的 10px 间距由下面的 `add_space` 显式给出，避免默认 8px 叠加。
    ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

    // ---- 顶部工具行（42 高）：打开 / 关闭 / 占满剩余宽度的进度条 ----
    ui.horizontal(|ui| {
        if widgets::toolbar_button(ui, "打开", TOOLBAR_BUTTON_WIDTH).clicked() {
            open_clicked = true;
        }
        ui.add_space(TOOLBAR_BUTTON_GAP);
        if widgets::toolbar_button(ui, "关闭", TOOLBAR_BUTTON_WIDTH).clicked() {
            close_clicked = true;
        }
        ui.add_space(TOOLBAR_BUTTON_GAP);
        match seek_bar(
            ui,
            &theme,
            progress_width,
            position,
            total,
            page.seek_preview,
            running,
        ) {
            SeekAction::None => {}
            SeekAction::Preview(seconds) => page.seek_preview = Some(seconds),
            SeekAction::Commit(seconds) => commit_seek = Some(seconds),
        }
    });
    ui.add_space(TOOLBAR_BOTTOM_PAD);

    // ---- 视频区：占满工具行以下的全部可用空间 ----
    video_area(ui, &theme, page.texture.as_ref(), running, content_width);

    // 内置文件选择器（仅在强制自研策略下打开；桌面默认仍走系统原生对话框）。
    let mut picked_internal: Option<PathBuf> = None;
    if let Some(mut picker) = page.picker.take() {
        match picker.show(ui.ctx(), &theme) {
            FilePickerAction::Open => page.picker = Some(picker),
            FilePickerAction::Cancelled => {}
            FilePickerAction::Confirmed(outcome) => {
                picked_internal = outcome.paths.into_iter().next();
            }
        }
    }

    // 3) 响应操作：拖放优先，其次是内置选择器结果、按钮与进度条。
    if let Some(path) = dropped_path {
        open_playback(state, page, &path);
    } else if let Some(path) = picked_internal {
        open_playback(state, page, &path);
    } else if open_clicked {
        if !native_picker::system_picker_available() {
            open_internal_media_picker(state, page);
        } else if let Some(path) = native_picker::pick_file("选择媒体文件", &[]) {
            open_playback(state, page, &path);
        }
    } else if close_clicked {
        stop_playback(state, page);
    } else if let Some(target) = commit_seek {
        page.seek_preview = None;
        seek_playback(state, page, target);
    }

    if has_session() {
        ui.ctx().request_repaint_after(REPAINT_INTERVAL);
    }
}

// ---------------------------------------------------------------------------
// 播放动作
// ---------------------------------------------------------------------------

/// 内容宽度：横向填满可用宽度（页面本身已由 CentralPanel 提供 20 padding）。
fn content_width(available_width: f32) -> f32 {
    if available_width.is_finite() {
        available_width.max(1.0)
    } else {
        1.0
    }
}

/// 进度条宽度：内容宽度扣掉两个按钮与两段 10px 间距后的剩余宽度。
fn progress_bar_width(content_width: f32) -> f32 {
    (content_width - 2.0 * TOOLBAR_BUTTON_WIDTH - 2.0 * TOOLBAR_BUTTON_GAP).max(1.0)
}

/// 无头/容器/强制自研模式：打开内置文件选择器选择单个媒体文件。
fn open_internal_media_picker(state: &AppState, page: &mut PlayerPageState) {
    if page.picker.is_some() {
        return;
    }
    page.picker = Some(
        FilePicker::new(FilePickerMode::OpenFiles, FilePicker::default_start_dir())
            .with_data_dir(state.data.root.clone()),
    );
}

/// 选择媒体文件后立即开始播放。
fn open_playback(state: &mut AppState, page: &mut PlayerPageState, media: &Path) {
    match start_playback(state, page, media, None) {
        Ok(()) => state.info(format!("正在播放：{}", media_name(media))),
        Err(message) => state.error(format!("无法播放 {}：{message}", media_name(media))),
    }
}

/// 关闭：停止播放并清空画面。
fn stop_playback(state: &mut AppState, page: &mut PlayerPageState) {
    let stopped = shutdown_player_process();
    page.media = None;
    page.texture = None;
    page.status = None;
    page.seek_preview = None;
    page.playback_start = 0.0;
    if stopped > 0 {
        state.info("已停止播放");
    }
}

/// 进度条跳转：从目标位置重新解码同一个媒体文件。
fn seek_playback(state: &mut AppState, page: &mut PlayerPageState, target: f64) {
    let Some(media) = page.media.clone() else {
        return;
    };
    match start_playback(state, page, &media, Some(target)) {
        Ok(()) => state.info(format!("已定位到 {}", format_play_time(target))),
        Err(message) => state.error(format!(
            "无法定位到 {}：{message}",
            format_play_time(target)
        )),
    }
}

/// 启动播放：`start_override` 是进度条跳转的绝对起点（秒），`None` = 从头播放。
fn start_playback(
    state: &AppState,
    page: &mut PlayerPageState,
    media: &Path,
    start_override: Option<f64>,
) -> Result<(), String> {
    let options = build_options(media, start_override);
    if !options.media.is_file() {
        return Err(format!("文件不存在：{}", options.media.display()));
    }
    let ffmpeg = resolve_ffmpeg(state);
    let ffplay = resolve_ffplay(state);
    let playback_start = options.start_seconds;

    // 先停旧会话（换文件/跳转都重启解码），再启动新进程。
    let _ = shutdown_player_process();
    page.texture = None;
    page.status = None;
    let player = PlayerHandle::start(&ffmpeg, Some(ffplay.as_path()), options)
        .map_err(|error| error.to_string())?;
    let status = player.status();
    {
        let mut slot = lock_session();
        *slot = Some(player);
    }
    page.media = Some(media.to_path_buf());
    page.playback_start = playback_start;
    page.status = Some(status);
    page.seek_preview = None;
    spawn_page_leave_watchdog();
    Ok(())
}

/// 播放参数：UI 不再暴露入点/时长/滤镜/音量/循环，统一用 [`PlayerOptions`] 默认值；
/// 只有进度条跳转通过 `start_seconds` 覆盖起点（纯逻辑，便于单测）。
fn build_options(media: &Path, start_override: Option<f64>) -> PlayerOptions {
    let mut options = PlayerOptions::new(media);
    if let Some(seconds) = start_override {
        options.start_seconds = seconds.max(0.0);
    }
    options
}

fn media_name(media: &Path) -> String {
    media.file_name().map_or_else(
        || media.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn resolve_ffmpeg(state: &AppState) -> PathBuf {
    // 视频解码使用「主要编码任务」功能解析的 ffmpeg。
    state.feature_paths(FfmpegFeature::PrimaryEncode).ffmpeg
}

fn resolve_ffplay(state: &AppState) -> PathBuf {
    // 音频使用「调试播放器」功能的 ffplay；缺失时回退组件裸名交给 PATH。
    state
        .feature_paths(FfmpegFeature::DebugPlayer)
        .ffplay
        .unwrap_or_else(|| PathBuf::from("ffplay"))
}

/// 更新页面保存的视频纹理（首帧创建，后续原地更新，避免每帧新建纹理）。
fn update_video_texture(ctx: &egui::Context, page: &mut PlayerPageState, frame: &[u8]) {
    if frame.len() != FRAME_BYTES {
        return;
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([VIDEO_WIDTH, VIDEO_HEIGHT], frame);
    match page.texture.as_mut() {
        Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
        None => {
            page.texture =
                Some(ctx.load_texture(VIDEO_TEXTURE_NAME, image, egui::TextureOptions::LINEAR));
        }
    }
}

// ---------------------------------------------------------------------------
// 页面离开看门狗
// ---------------------------------------------------------------------------

fn app_start() -> Instant {
    *APP_START.get_or_init(Instant::now)
}

fn elapsed_millis(start: Instant) -> u64 {
    let millis = start.elapsed().as_millis();
    millis.min(u128::from(u64::MAX)) as u64
}

/// 记录本页当前帧的渲染时间（看门狗据此判断页面是否仍在前台）。
fn mark_page_render() {
    PAGE_RENDER_TICK_MS.store(elapsed_millis(app_start()), Ordering::Relaxed);
}

fn take_leave_note() -> Option<String> {
    let mutex = LEAVE_NOTE.get_or_init(|| Mutex::new(None));
    match mutex.lock() {
        Ok(mut note) => note.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    }
}

fn set_leave_note(text: &str) {
    let mutex = LEAVE_NOTE.get_or_init(|| Mutex::new(None));
    if let Ok(mut note) = mutex.lock() {
        *note = Some(text.to_owned());
    }
}

/// 距离上次本页渲染是否已超过自动停止阈值（看门狗判定，纯函数便于单测）。
fn page_left_too_long(now_ms: u64, last_render_ms: u64) -> bool {
    now_ms.saturating_sub(last_render_ms) > PAGE_LEAVE_STOP_AFTER.as_millis() as u64
}

/// 启动「离开本页自动停止」看门狗：播放中本页每帧都会刷新时间戳；切到其它页面后
/// 超过 [`PAGE_LEAVE_STOP_AFTER`] 不再渲染，就终止视频/音频进程。
fn spawn_page_leave_watchdog() {
    if WATCHDOG_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let start = app_start();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(WATCHDOG_TICK);
            if !has_session() {
                break;
            }
            let now = elapsed_millis(start);
            let rendered = PAGE_RENDER_TICK_MS.load(Ordering::Relaxed);
            if page_left_too_long(now, rendered) {
                if shutdown_player_process() > 0 {
                    set_leave_note("已离开调试播放器页面，播放已自动停止");
                }
                break;
            }
        }
        WATCHDOG_RUNNING.store(false, Ordering::SeqCst);
        // 旧看门狗退出与新会话启动并发时，`start_playback` 的 spawn 可能因标志仍为 true
        // 被跳过；这里重新检查一次，保证新会话最终仍有看门狗（否则切页不会停止播放）。
        if has_session() {
            spawn_page_leave_watchdog();
        }
    });
}

// ---------------------------------------------------------------------------
// 绘制
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum SeekAction {
    /// 没有操作。
    None,
    /// 拖动中的位置预览（绝对秒）。
    Preview(f64),
    /// 释放/点击后提交跳转（绝对秒）。
    Commit(f64),
}

/// 进度条键盘步进（焦点在进度条上时）：←/→ 5 秒、PageUp/PageDown 30 秒、Home/End 首尾。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeekKey {
    /// ←
    Back,
    /// →
    Forward,
    /// PageUp
    BackPage,
    /// PageDown
    ForwardPage,
    /// Home
    Start,
    /// End
    End,
}

/// 键盘步进后的绝对秒数（夹紧到 `[0, total]`；`total` 未知时返回 `None`）。
#[must_use]
fn keyboard_seek_target(shown: f64, total: f64, key: SeekKey) -> Option<f64> {
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    let target = match key {
        SeekKey::Back => shown - 5.0,
        SeekKey::Forward => shown + 5.0,
        SeekKey::BackPage => shown - 30.0,
        SeekKey::ForwardPage => shown + 30.0,
        SeekKey::Start => 0.0,
        SeekKey::End => total,
    };
    Some(target.clamp(0.0, total))
}

/// 读取进度条键盘动作（只在进度条持有键盘焦点时调用）。
fn consume_seek_key(ui: &egui::Ui) -> Option<SeekKey> {
    ui.input_mut(|input| {
        let none = egui::Modifiers::NONE;
        if input.consume_key(none, egui::Key::ArrowLeft) {
            Some(SeekKey::Back)
        } else if input.consume_key(none, egui::Key::ArrowRight) {
            Some(SeekKey::Forward)
        } else if input.consume_key(none, egui::Key::PageUp) {
            Some(SeekKey::BackPage)
        } else if input.consume_key(none, egui::Key::PageDown) {
            Some(SeekKey::ForwardPage)
        } else if input.consume_key(none, egui::Key::Home) {
            Some(SeekKey::Start)
        } else if input.consume_key(none, egui::Key::End) {
            Some(SeekKey::End)
        } else {
            None
        }
    })
}

/// 可点击/拖动的进度条：占满工具行剩余宽度，显示「当前 / 总时长」。
fn seek_bar(
    ui: &mut egui::Ui,
    theme: &Theme,
    width: f32,
    position: f64,
    total: f64,
    preview: Option<f64>,
    active: bool,
) -> SeekAction {
    let width = width.max(1.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, PROGRESS_HEIGHT),
        egui::Sense::click_and_drag(),
    );
    let known_total = total.is_finite() && total > 0.0;
    let shown = preview.unwrap_or(position);
    let ratio = if known_total {
        (shown / total).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let painter = ui.painter();
    painter.rect_filled(rect, theme.corner_md(), theme.progress_track);
    if ratio > 0.0 {
        let fill_rect =
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * ratio, rect.height()));
        painter.rect_filled(fill_rect, theme.corner_md(), theme.progress_fill);
    }
    painter.rect_stroke(
        rect,
        theme.corner_md(),
        egui::Stroke::new(1.0, theme.progress_border),
        egui::StrokeKind::Inside,
    );
    let total_text = if known_total {
        format_play_time(total)
    } else {
        "--:--".to_owned()
    };
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        format!("{} / {}", format_play_time(shown), total_text),
        egui::FontId::proportional(theme.font_small),
        theme.text_strong,
    );

    let mut action = SeekAction::None;
    if known_total && active {
        let target_at = |pointer: Option<egui::Pos2>| -> Option<f64> {
            pointer.map(|position| seek_ratio(rect, position.x) * total)
        };
        if response.dragged() {
            if let Some(target) = target_at(response.interact_pointer_pos()) {
                action = SeekAction::Preview(target);
            }
        } else if response.drag_stopped() {
            if let Some(target) = target_at(response.interact_pointer_pos()).or(preview) {
                action = SeekAction::Commit(target);
            }
        } else if response.clicked()
            && let Some(target) = target_at(response.interact_pointer_pos())
        {
            action = SeekAction::Commit(target);
        }
        // 键盘：Tab 聚焦进度条后 ←/→/PageUp/PageDown/Home/End 跳转（鼠标拖动的键盘替代）。
        if response.has_focus() {
            if let Some(key) = consume_seek_key(ui)
                && let Some(target) = keyboard_seek_target(shown, total, key)
            {
                action = SeekAction::Commit(target);
            }
            // 键已被进度条消费：取消 egui 的空间焦点移动。
            ui.ctx()
                .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let _ = response.on_hover_text(
            "点击或拖动跳转播放位置；键盘 ←/→ 5 秒、PageUp/PageDown 30 秒、Home/End 首尾",
        );
    }
    action
}

/// 鼠标横坐标在进度条内的比例(0..=1)。
fn seek_ratio(rect: egui::Rect, x: f32) -> f64 {
    if rect.width() <= 0.0 {
        return 0.0;
    }
    f64::from(((x - rect.left()) / rect.width()).clamp(0.0, 1.0))
}

/// 把 1280×720 画面按比例居中放进视频区（周边留黑底，不拉伸变形）。
fn fit_video_rect(stage: egui::Rect, frame: egui::Vec2) -> egui::Rect {
    if stage.width() <= 0.0
        || stage.height() <= 0.0
        || frame.x <= 0.0
        || frame.y <= 0.0
        || !stage.width().is_finite()
        || !stage.height().is_finite()
    {
        return stage;
    }
    let scale = (stage.width() / frame.x).min(stage.height() / frame.y);
    egui::Rect::from_center_size(stage.center(), frame * scale)
}

/// 视频区：占满工具行以下的全部可用空间；有纹理时等比居中绘制，否则显示空状态提示。
fn video_area(
    ui: &mut egui::Ui,
    theme: &Theme,
    texture: Option<&egui::TextureHandle>,
    running: bool,
    width: f32,
) {
    let width = width.max(1.0);
    let available_height = ui.available_height();
    let height = if available_height.is_finite() {
        available_height.max(1.0)
    } else {
        360.0
    };
    let (response, painter) = ui.allocate_painter(egui::vec2(width, height), egui::Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, egui::CornerRadius::ZERO, VIDEO_BG);
    match texture {
        Some(texture) => {
            let target = fit_video_rect(rect, egui::vec2(VIDEO_WIDTH as f32, VIDEO_HEIGHT as f32));
            painter.image(
                texture.id(),
                target,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        None => {
            let (title, hint) = if running {
                (LOADING_TITLE, LOADING_HINT)
            } else {
                (EMPTY_TITLE, EMPTY_HINT)
            };
            painter.text(
                rect.center() - egui::vec2(0.0, 14.0),
                egui::Align2::CENTER_CENTER,
                title,
                egui::FontId::proportional(theme.font_title),
                EMPTY_TITLE_COLOR,
            );
            painter.text(
                rect.center() + egui::vec2(0.0, 16.0),
                egui::Align2::CENTER_CENTER,
                hint,
                egui::FontId::proportional(theme.font_small),
                EMPTY_HINT_COLOR,
            );
        }
    }
}

/// 秒 → `MM:SS` / `HH:MM:SS`（负数/非有限值按 0 处理）。
fn format_play_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "00:00".to_owned();
    }
    let total = seconds.floor() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

fn exit_code_text(code: Option<i32>) -> String {
    code.map_or_else(|| "被信号终止".to_owned(), |code| format!("退出码 {code}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

    /// 会渲染页面/依赖页面渲染时间戳的测试串行执行（避免看门狗误判）。
    static PAGE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_page_tests() -> MutexGuard<'static, ()> {
        match PAGE_TEST_LOCK.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn test_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-player-ui-{}-{tag}",
            std::process::id()
        ));
        AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        )
    }

    /// 测试用：把给定的 ffmpeg/ffprobe/ffplay 安装到全部功能（播放器用例只关心
    /// Primary 视频与 DebugPlayer 音频）。
    fn install_feature_paths(state: &mut AppState, paths: FfmpegPaths) {
        state.ffmpeg_paths = Some(paths.clone());
        state.ffmpeg_feature_paths =
            Some(crate::state::FeaturePathsTable::from_resolver(|_feature| {
                paths.clone()
            }));
    }

    #[test]
    fn internal_media_picker_opens_builtin_picker() {
        let state = test_state("internal-picker");
        let mut page = PlayerPageState::default();
        open_internal_media_picker(&state, &mut page);
        let picker = page.picker.as_ref().expect("应打开内置文件选择器");
        assert!(!picker.is_save_mode());
        // 已打开时不重复创建。
        let folder_before = picker.current_dir().to_path_buf();
        open_internal_media_picker(&state, &mut page);
        assert_eq!(
            page.picker.as_ref().expect("仍打开").current_dir(),
            folder_before
        );
    }

    #[test]
    fn debug_player_uses_debug_player_audio_and_primary_video() {
        let mut state = test_state("debug-player-feature");
        let primary = FfmpegPaths {
            ffmpeg: PathBuf::from("/primary/ffmpeg"),
            ffprobe: PathBuf::from("/primary/ffprobe"),
            ffplay: Some(PathBuf::from("/primary/ffplay")),
        };
        let debug = FfmpegPaths {
            ffmpeg: PathBuf::from("/debug/ffmpeg"),
            ffprobe: PathBuf::from("/debug/ffprobe"),
            ffplay: Some(PathBuf::from("/debug/ffplay")),
        };
        let other = FfmpegPaths {
            ffmpeg: PathBuf::from("/other/ffmpeg"),
            ffprobe: PathBuf::from("/other/ffprobe"),
            ffplay: None,
        };
        let table = crate::state::FeaturePathsTable::from_resolver(|feature| match feature {
            FfmpegFeature::PrimaryEncode => primary.clone(),
            FfmpegFeature::DebugPlayer => debug.clone(),
            _ => other.clone(),
        });
        state.ffmpeg_feature_paths = Some(table);
        assert_eq!(
            resolve_ffmpeg(&state),
            PathBuf::from("/primary/ffmpeg"),
            "内嵌视频解码必须使用主要编码任务的 ffmpeg"
        );
        assert_eq!(
            resolve_ffplay(&state),
            PathBuf::from("/debug/ffplay"),
            "后台音频必须使用调试播放器的 ffplay"
        );

        // 调试播放器功能缺 ffplay 时回退裸名，不借用主要编码任务的 ffplay。
        let table = crate::state::FeaturePathsTable::from_resolver(|feature| match feature {
            FfmpegFeature::PrimaryEncode => primary.clone(),
            FfmpegFeature::DebugPlayer => FfmpegPaths {
                ffmpeg: PathBuf::from("/debug/ffmpeg"),
                ffprobe: PathBuf::from("/debug/ffprobe"),
                ffplay: None,
            },
            _ => other.clone(),
        });
        state.ffmpeg_feature_paths = Some(table);
        assert_eq!(resolve_ffplay(&state), PathBuf::from("ffplay"));
        assert_eq!(resolve_ffmpeg(&state), PathBuf::from("/primary/ffmpeg"));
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
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    fn default_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1200.0),
            )),
            ..egui::RawInput::default()
        }
    }

    /// 重置页面状态后按给定输入渲染一帧，返回本帧绘制的文本（调用方需已持有页面测试锁）。
    fn render_with_input_locked(state: &mut AppState, input: egui::RawInput) -> Vec<String> {
        let _ = shutdown_player_process();
        {
            let mut page = page_state();
            *page = PlayerPageState::default();
        }
        let ctx = egui::Context::default();
        let (tx, _rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut output = ctx.run_ui(input, |ui| render(state, ui, &tx));
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        texts
    }

    /// 串行化整段渲染（页面渲染会写进程级会话/页面状态）。
    fn render_with_input(state: &mut AppState, input: egui::RawInput) -> Vec<String> {
        let _guard = lock_page_tests();
        render_with_input_locked(state, input)
    }

    fn render_headless(state: &mut AppState) -> Vec<String> {
        render_with_input(state, default_input())
    }

    #[test]
    fn empty_state_shows_only_toolbar_and_black_stage() {
        let mut state = test_state("empty");
        let texts = render_headless(&mut state);
        assert!(!has_session(), "空状态不应有播放会话");

        // 页面只应有：打开、关闭、进度条(00:00 / --:--)与空状态提示。
        let actual: std::collections::BTreeSet<String> = texts
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .collect();
        let expected: std::collections::BTreeSet<String> =
            ["打开", "关闭", "00:00 / --:--", EMPTY_TITLE, EMPTY_HINT]
                .into_iter()
                .map(str::to_owned)
                .collect();
        assert_eq!(actual, expected, "空状态只应保留工具行与空状态提示");

        // 自造参数/说明/状态与上游绑定窗口提示都不应出现。
        let joined = actual.iter().cloned().collect::<Vec<_>>().join("\n");
        for forbidden in [
            "文件路径",
            "入点",
            "预览时长",
            "预览滤镜",
            "音量",
            "循环",
            "播放参数",
            "说明",
            "播放中",
            "未播放",
            "探测异常",
            "Windows 11",
            "绑定窗口",
            "1280×720",
            "16:9",
        ] {
            assert!(
                !joined.contains(forbidden),
                "不应出现「{forbidden}」：{joined}"
            );
        }
    }

    #[test]
    fn content_width_fills_available_width() {
        assert!((content_width(1600.0) - 1600.0).abs() < f32::EPSILON);
        assert!((content_width(849.0) - 849.0).abs() < f32::EPSILON);
        assert!((content_width(500.0) - 500.0).abs() < f32::EPSILON);
        assert!((content_width(0.0) - 1.0).abs() < f32::EPSILON);
        // 进度条 = 内容宽度 - 80 - 10 - 80 - 10；3FUI 原始 849 宽时仍为 669。
        assert!((progress_bar_width(1600.0) - 1420.0).abs() < f32::EPSILON);
        assert!((progress_bar_width(849.0) - 669.0).abs() < f32::EPSILON);
    }

    #[test]
    fn play_time_formatting_matches_3fui_semantics() {
        assert_eq!(format_play_time(0.0), "00:00");
        assert_eq!(format_play_time(5.0), "00:05");
        assert_eq!(format_play_time(65.0), "01:05");
        assert_eq!(format_play_time(3725.0), "01:02:05");
        assert_eq!(format_play_time(-2.0), "00:00");
        assert_eq!(format_play_time(f64::NAN), "00:00");
    }

    #[test]
    fn player_options_default_to_full_length_without_filters() {
        let media = Path::new("/tmp/输入 媒体.mp4");
        let options = build_options(media, None);
        assert_eq!(options.media, PathBuf::from(media));
        assert_eq!(options.start_seconds, 0.0);
        assert_eq!(options.preview_seconds, None);
        assert_eq!(options.filter, None);
        assert!(!options.loop_play);
        assert_eq!(options.volume, 100);

        // 进度条跳转只覆盖起点，其它参数保持默认。
        let seek = build_options(media, Some(42.5));
        assert!((seek.start_seconds - 42.5).abs() < 1e-6);
        assert_eq!(seek.preview_seconds, None);
        assert_eq!(seek.filter, None);
        assert!(!seek.loop_play);
        assert_eq!(seek.volume, 100);
        // 负数起点钳到 0。
        assert_eq!(build_options(media, Some(-3.0)).start_seconds, 0.0);
    }

    #[test]
    fn missing_media_file_is_rejected_without_starting_session() {
        let _guard = lock_page_tests();
        let state = test_state("missing");
        let mut page = PlayerPageState::default();
        let result = start_playback(
            &state,
            &mut page,
            Path::new("/nonexistent/ffmpegfreeui-rs-player.mp4"),
            None,
        );
        assert!(result.is_err(), "不存在的媒体文件应被拒绝");
        assert!(!has_session(), "被拒绝时不应启动播放会话");
        assert_eq!(page.media, None);
    }

    #[test]
    fn seek_ratio_clamps_to_track_bounds() {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 32.0));
        assert!((seek_ratio(rect, 0.0) - 0.0).abs() < 1e-9);
        assert!((seek_ratio(rect, 100.0) - 0.5).abs() < 1e-9);
        assert!((seek_ratio(rect, 200.0) - 1.0).abs() < 1e-9);
        assert!((seek_ratio(rect, -50.0) - 0.0).abs() < 1e-9);
        assert!((seek_ratio(rect, 999.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn video_frame_is_letterboxed_without_distortion() {
        let stage = egui::Rect::from_min_size(egui::pos2(20.0, 60.0), egui::vec2(800.0, 600.0));
        let frame = egui::vec2(1280.0, 720.0);
        let fitted = fit_video_rect(stage, frame);
        assert!((fitted.width() - 800.0).abs() < 0.5);
        assert!((fitted.height() - 450.0).abs() < 0.5);
        assert!((fitted.center() - stage.center()).length() < 0.01);
        assert!((fitted.width() / fitted.height() - 16.0 / 9.0).abs() < 1e-3);

        // 高而窄的视频区按高度适配。
        let tall = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 900.0));
        let fitted = fit_video_rect(tall, frame);
        assert!((fitted.height() - 225.0).abs() < 0.01);
        assert!((fitted.width() - 400.0).abs() < 0.01);
    }

    #[test]
    fn page_leave_watchdog_threshold_is_two_seconds_ish() {
        assert!(!page_left_too_long(0, 0));
        assert!(!page_left_too_long(1000, 0));
        assert!(!page_left_too_long(1500, 0));
        assert!(page_left_too_long(1501, 0));
        assert!(!page_left_too_long(500, 400));
        assert!(!page_left_too_long(400, 500), "时钟回退不应触发停止");
    }

    /// 真实端到端（默认忽略）：启动真实 ffmpeg/ffplay，渲染页面上传纹理后停止。
    ///
    /// `FFMPEGFREEUI_RS_REAL_MEDIA=<媒体文件> FFMPEGFREEUI_RS_FFMPEG=<ffmpeg>`
    /// `FFMPEGFREEUI_RS_REAL_FFPLAY=<ffplay>`
    /// `cargo test -p ffmpegfreeui-rs-ui --lib real_playback -- --ignored --nocapture`
    #[test]
    #[ignore = "需要 FFMPEGFREEUI_RS_REAL_MEDIA/FFMPEG/REAL_FFPLAY 指向真实媒体与可执行文件"]
    fn real_playback_updates_texture_and_shutdown_cleans_processes() {
        let _guard = lock_page_tests();

        let Some(media) = std::env::var_os("FFMPEGFREEUI_RS_REAL_MEDIA") else {
            panic!("请设置 FFMPEGFREEUI_RS_REAL_MEDIA");
        };
        let media = PathBuf::from(media);
        let ffmpeg = std::env::var_os("FFMPEGFREEUI_RS_FFMPEG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("ffmpeg"));
        let ffplay = std::env::var_os("FFMPEGFREEUI_RS_REAL_FFPLAY")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("ffplay"));

        let mut state = test_state("real");
        install_feature_paths(
            &mut state,
            FfmpegPaths {
                ffprobe: ffmpeg.with_file_name("ffprobe"),
                ffmpeg,
                ffplay: Some(ffplay),
            },
        );
        let _ = shutdown_player_process();
        {
            let mut page = page_state();
            *page = PlayerPageState::default();
            start_playback(&state, &mut page, &media, None).expect("真实播放应能启动");
        }
        assert!(has_session());

        let ctx = egui::Context::default();
        let (tx, _rx) = std::sync::mpsc::channel::<UiCommand>();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut has_frame = false;
        let mut status = PlayerStatus::default();
        while Instant::now() < deadline {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1600.0, 1200.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| render(&mut state, ui, &tx));
            output.textures_delta.clear();
            {
                let page = page_state();
                has_frame = page.texture.is_some();
                status = page.status.clone().unwrap_or_default();
            }
            if has_frame && status.total_seconds > 0.0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(has_frame, "应把首帧上传为 egui 纹理");
        assert!(status.total_seconds > 0.0, "应解析出总时长：{status:?}");
        println!("UI 端到端：texture=true total={:.2}s", status.total_seconds);

        assert_eq!(shutdown_player_process(), 1, "应停止一个播放会话");
        assert_eq!(shutdown_player_process(), 0);
        assert!(!has_session());
    }

    /// 页面切走（不再渲染）后看门狗应自动停止视频/音频进程。
    #[cfg(unix)]
    #[test]
    fn leaving_page_stops_session_processes_via_watchdog() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = lock_page_tests();
        let _ = shutdown_player_process();
        let _ = take_leave_note();
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-player-watchdog-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        // fake ffmpeg：只保持存活，播放会话不依赖真实解码器。
        let script = dir.join("fake-ffmpeg.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 10\n").expect("写入 fake 脚本失败");
        let mut permissions = std::fs::metadata(&script)
            .expect("脚本元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).expect("设置脚本可执行位失败");
        let media = dir.join("fake.mp4");
        std::fs::write(&media, b"fake-media").expect("写入 fake 媒体失败");

        let mut state = test_state("watchdog");
        install_feature_paths(
            &mut state,
            FfmpegPaths {
                ffmpeg: script.clone(),
                ffprobe: script,
                ffplay: Some(dir.join("missing-ffplay")),
            },
        );
        {
            let mut page = page_state();
            *page = PlayerPageState::default();
            mark_page_render();
            start_playback(&state, &mut page, &media, None).expect("fake 播放应能启动");
        }
        assert!(has_session(), "启动后应有播放会话");

        // 模拟页面切走：此后不再渲染本页；看门狗应在阈值后停止会话并留下说明。
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut note = None;
        while Instant::now() < deadline {
            note = take_leave_note();
            if note.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!has_session(), "离开页面后看门狗应停止播放");
        assert!(note.is_some(), "应留下自动停止说明");
        assert_eq!(shutdown_player_process(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 拖放媒体文件到页面立即开始播放（对齐 3FUI `ModernPanel2_DragDrop`）。
    #[cfg(unix)]
    #[test]
    fn dropping_media_file_starts_playback_immediately() {
        // 页面渲染会写进程级播放会话/页面状态；与其它 player 用例串行，避免并发覆盖。
        let _guard = lock_page_tests();
        use std::os::unix::fs::PermissionsExt;

        #[derive(Debug)]
        struct DroppedPath(PathBuf);

        impl egui::DroppedFile for DroppedPath {
            fn path(&self) -> &Path {
                &self.0
            }

            fn bytes(&self) -> Result<Vec<u8>, String> {
                std::fs::read(&self.0).map_err(|error| error.to_string())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-player-drop-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        let script = dir.join("fake-ffmpeg.sh");
        std::fs::write(&script, "#!/bin/sh\nsleep 10\n").expect("写入 fake 脚本失败");
        let mut permissions = std::fs::metadata(&script)
            .expect("脚本元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).expect("设置脚本可执行位失败");
        let media = dir.join("拖入 媒体.mp4");
        std::fs::write(&media, b"fake-media").expect("写入 fake 媒体失败");

        let mut state = test_state("drop");
        install_feature_paths(
            &mut state,
            FfmpegPaths {
                ffmpeg: script.clone(),
                ffprobe: script,
                ffplay: Some(dir.join("missing-ffplay")),
            },
        );
        let mut input = default_input();
        input
            .dropped_files
            .push(std::sync::Arc::new(DroppedPath(media.clone())));
        let _texts = render_with_input_locked(&mut state, input);

        assert!(has_session(), "拖入媒体文件后应立即开始播放");
        {
            let page = page_state();
            assert_eq!(page.media.as_deref(), Some(media.as_path()));
        }
        assert_eq!(shutdown_player_process(), 1, "应停止一个播放会话");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_player_process_is_idempotent_without_session() {
        let _guard = lock_page_tests();
        assert_eq!(shutdown_player_process(), 0);
        assert_eq!(shutdown_player_process(), 0);
        assert!(!has_session());
    }

    #[test]
    fn legacy_external_player_support_is_removed() {
        let needle = concat!("m", "pv");
        for (name, source) in [
            ("ui player", include_str!("player.rs")),
            (
                "platform player",
                include_str!("../../../platform/src/player.rs"),
            ),
        ] {
            assert!(
                !source.to_ascii_lowercase().contains(needle),
                "{name} 仍包含已移除的播放器支持"
            );
        }
    }

    #[test]
    fn keyboard_seek_steps_and_clamps() {
        // ←/→ 5 秒；PageUp/PageDown 30 秒；Home/End 首尾；全部夹紧到 [0, total]。
        assert_eq!(
            keyboard_seek_target(10.0, 100.0, SeekKey::Forward),
            Some(15.0)
        );
        assert_eq!(keyboard_seek_target(10.0, 100.0, SeekKey::Back), Some(5.0));
        assert_eq!(keyboard_seek_target(10.0, 100.0, SeekKey::Back), Some(5.0));
        assert_eq!(keyboard_seek_target(2.0, 100.0, SeekKey::Back), Some(0.0));
        assert_eq!(
            keyboard_seek_target(99.0, 100.0, SeekKey::Forward),
            Some(100.0)
        );
        assert_eq!(
            keyboard_seek_target(39.0, 100.0, SeekKey::BackPage),
            Some(9.0)
        );
        assert_eq!(
            keyboard_seek_target(10.0, 100.0, SeekKey::ForwardPage),
            Some(40.0)
        );
        assert_eq!(
            keyboard_seek_target(10.0, 100.0, SeekKey::BackPage),
            Some(0.0)
        );
        assert_eq!(
            keyboard_seek_target(90.0, 100.0, SeekKey::ForwardPage),
            Some(100.0)
        );
        assert_eq!(keyboard_seek_target(42.0, 100.0, SeekKey::Start), Some(0.0));
        assert_eq!(keyboard_seek_target(42.0, 100.0, SeekKey::End), Some(100.0));
        // 总时长未知（ffprobe 未就绪）时不产生键盘跳转。
        assert_eq!(keyboard_seek_target(1.0, f64::NAN, SeekKey::Forward), None);
        assert_eq!(keyboard_seek_target(1.0, 0.0, SeekKey::End), None);
    }

    fn seek_key_event(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// 进度条获得 Tab 焦点后，←/→/PageUp/PageDown/Home/End 产生真实跳转动作。
    #[test]
    fn seek_bar_keyboard_seeks_when_focused() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        let mut action = SeekAction::None;
        let frame = |events: Vec<egui::Event>, action: &mut SeekAction| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                *action = seek_bar(ui, &theme, 300.0, 10.0, 100.0, None, true);
            });
            output.textures_delta.clear();
        };
        // 最小 Ui 里只有进度条可聚焦：Tab 后焦点应在位置条上。
        frame(vec![seek_key_event(egui::Key::Tab)], &mut action);
        assert!(
            ctx.memory(|memory| memory.focused().is_some()),
            "Tab 应聚焦进度条"
        );
        // →：10 + 5 = 15s。
        frame(vec![seek_key_event(egui::Key::ArrowRight)], &mut action);
        assert_eq!(action, SeekAction::Commit(15.0));
        // ←：10 - 5 = 5s。
        frame(vec![seek_key_event(egui::Key::ArrowLeft)], &mut action);
        assert_eq!(action, SeekAction::Commit(5.0));
        // PageDown：10 + 30 = 40s。
        frame(vec![seek_key_event(egui::Key::PageDown)], &mut action);
        assert_eq!(action, SeekAction::Commit(40.0));
        // PageUp：10 - 30 夹紧到 0。
        frame(vec![seek_key_event(egui::Key::PageUp)], &mut action);
        assert_eq!(action, SeekAction::Commit(0.0));
        // End：末位置。
        frame(vec![seek_key_event(egui::Key::End)], &mut action);
        assert_eq!(action, SeekAction::Commit(100.0));
        // Home：回到起点。
        frame(vec![seek_key_event(egui::Key::Home)], &mut action);
        assert_eq!(action, SeekAction::Commit(0.0));
    }
}
