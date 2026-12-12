//! 调试播放器页：页面内嵌视频画面 + ffplay 后台音频，不打开任何外部播放器窗口。
//!
//! - 视频：外部 ffmpeg 子进程把媒体解码为固定 1280×720 RGBA rawvideo，从 stdout 读完整帧
//!   到「最新帧」槽；本页每帧取最新帧上传 egui 纹理并绘制在页面内，源分辨率/比例由
//!   `scale` + `pad` 保持；
//! - 音频：ffplay 以 `-nodisp -vn -autoexit` 在后台播放（无窗口）；未找到 ffplay 时只播放
//!   画面并提示「无音频（未找到 ffplay）」；
//! - 控制：顶部「打开播放器 / 停止」+ 可点击/拖动进度条（当前/总时长，读取 ffmpeg stderr
//!   的 `Duration:`/`time=`）；参数区保留文件路径、入点、预览时长、预览滤镜、音量、循环；
//! - 生命周期：停止按钮、退出路径的 [`shutdown_player_process`] 与离开本页（看门狗）都会
//!   终止视频/音频进程；页面状态（含纹理、播放起点）保存在本模块静态区，跨帧复用。
//!
//! 路由 id：`player`；不修改 `AppState`/`app.rs`。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;

use ffmpegfreeui_rs_core::queue::progress::parse_time_seconds;
use ffmpegfreeui_rs_platform::player::{
    AudioState, PlayerHandle, PlayerOptions, PlayerStatus, FRAME_BYTES, VIDEO_HEIGHT, VIDEO_WIDTH,
};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::theme::{self, Theme};
use crate::widgets;

/// 预览滤镜选项（空 = 只用固定的缩放/补边链）。
const FILTER_OPTIONS: &[&str] = &[
    "",
    "scale=640:-2",
    "eq=brightness=0.05:contrast=1.1",
    "hqdn3d=4:3:6:4.5",
    "fps=10",
];

/// 3FUI `Form_v6_调试播放器` ClientSize 849×638：内容区限宽对齐，避免横向溢出。
const MAX_PAGE_WIDTH: f32 = 849.0;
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
    /// 媒体文件路径输入。
    path_input: String,
    /// 入点（秒或时间码文本）。
    in_point: String,
    /// 预览时长。
    preview_duration: String,
    /// 预览滤镜。
    filter: String,
    /// 音量（0..=100，传给 ffplay `-volume`）。
    volume: f64,
    /// 循环播放。
    loop_play: bool,
    /// 最近一次拖入填充的路径（避免每帧重复写输入框）。
    last_dropped: Option<PathBuf>,
    /// 最近一次错误。
    last_error: Option<String>,
    /// 视频纹理（第一帧到达时创建，之后逐帧更新）。
    texture: Option<egui::TextureHandle>,
    /// 最近一次播放器状态快照（播放结束后保留最终位置）。
    status: Option<PlayerStatus>,
    /// 本次播放的起点（绝对秒；进度显示 = 播放起点 + 解码相对位置）。
    playback_start: f64,
    /// 拖动进度条时的预览位置（绝对秒；释放后从该位置重启解码）。
    seek_preview: Option<f64>,
}

impl Default for PlayerPageState {
    fn default() -> Self {
        Self {
            path_input: String::new(),
            in_point: String::new(),
            preview_duration: String::new(),
            filter: String::new(),
            volume: 100.0,
            loop_play: false,
            last_dropped: None,
            last_error: None,
            texture: None,
            status: None,
            playback_start: 0.0,
            seek_preview: None,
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

    let dropped_path: Option<PathBuf> = ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .first()
            .map(|file| file.path().to_path_buf())
    });
    let capabilities_error = state.capabilities_error.clone();

    if let Some(path) = dropped_path {
        if page.last_dropped.as_deref() != Some(path.as_path()) {
            page.path_input = path.to_string_lossy().into_owned();
            page.last_dropped = Some(path);
        }
    }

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
            let text = format!("视频播放异常退出（{}）：{detail}", exit_code_text(end.code));
            state.error(text.clone());
            page.last_error = Some(text);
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
    let mut stop_clicked = false;
    let mut commit_seek: Option<f64> = None;

    widgets::page_scroll(ui, "player-page", |ui| {
        ui.set_max_width(ui.available_width().min(MAX_PAGE_WIDTH));

        // ---- 顶部工具行：打开 / 停止 / 可点击进度条 ----
        ui.horizontal(|ui| {
            if widgets::primary_button(ui, "打开播放器").clicked() {
                open_clicked = true;
            }
            ui.add_space(6.0);
            ui.add_enabled_ui(running, |ui| {
                if widgets::danger_button(ui, "停止").clicked() {
                    stop_clicked = true;
                }
            });
            ui.add_space(12.0);
            match seek_bar(ui, &theme, position, total, page.seek_preview, running) {
                SeekAction::None => {}
                SeekAction::Preview(seconds) => page.seek_preview = Some(seconds),
                SeekAction::Commit(seconds) => commit_seek = Some(seconds),
            }
        });
        ui.add_space(8.0);

        // ---- 内嵌视频画面（无视频时 16:9 空画面 + 提示） ----
        video_area(ui, &theme, page.texture.as_ref(), running);
        ui.add_space(6.0);

        // ---- 状态 / 音频 ----
        ui.horizontal_wrapped(|ui| {
            if running {
                widgets::chip(ui, "播放中", theme.running);
            } else {
                widgets::chip(ui, "未播放", theme.text_secondary);
            }
            match &status.audio {
                AudioState::Playing => {
                    widgets::chip(ui, "音频：ffplay 后台播放", theme.completed);
                }
                AudioState::Missing => {
                    widgets::wrapped_label(
                        ui,
                        "无音频（未找到 ffplay）",
                        theme.warning,
                        theme.font_small,
                    );
                }
                AudioState::Failed(reason) => {
                    widgets::wrapped_label(
                        ui,
                        format!("无音频（ffplay 启动失败：{reason}）"),
                        theme.warning,
                        theme.font_small,
                    );
                }
                AudioState::Inactive => {}
            }
            if let Some(error) = &page.last_error {
                widgets::wrapped_label(ui, error, theme.error, theme.font_small);
            }
        });
        if let Some(error) = &capabilities_error {
            widgets::wrapped_label(
                ui,
                format!("ffmpeg 探测异常：{error}"),
                theme.warning,
                theme.font_small,
            );
        }
        ui.add_space(10.0);

        // ---- 播放参数（对齐 3FUI 调试播放器的参数区） ----
        widgets::section_title(ui, "播放参数");
        widgets::labeled_row(
            ui,
            widgets::RowLabel::new("文件路径")
                .tooltip("选择后点顶部「打开播放器」；也可把媒体文件拖入本页"),
            |ui| {
                widgets::path_field(
                    ui,
                    "player-path",
                    &mut page.path_input,
                    "选择或拖入媒体文件",
                    520.0,
                    widgets::PathPickMode::File,
                    "选择媒体文件",
                );
            },
        );
        widgets::labeled_row(
            ui,
            widgets::RowLabel::new("入点")
                .param("-ss")
                .tooltip("开始位置，如 00:00:05 或 5（秒）；留空 = 从头"),
            |ui| {
                widgets::text_field(
                    ui,
                    "player-in-point",
                    &mut page.in_point,
                    "例如 00:00:05",
                    180.0,
                );
            },
        );
        widgets::labeled_row(
            ui,
            widgets::RowLabel::new("预览时长")
                .param("-t")
                .tooltip("从入点开始播放的时长，单位秒或时间码；留空 = 播放到结尾"),
            |ui| {
                widgets::text_field(
                    ui,
                    "player-preview-duration",
                    &mut page.preview_duration,
                    "秒或时间码，留空 = 全长",
                    180.0,
                );
            },
        );
        widgets::labeled_row(
            ui,
            widgets::RowLabel::new("预览滤镜")
                .param("-vf")
                .tooltip("只影响预览画面，不改变编码参数；随下一次播放/跳转生效"),
            |ui| {
                let mut filter = page.filter.clone();
                let response = widgets::combo_field(
                    ui,
                    "player-filter",
                    &mut filter,
                    FILTER_OPTIONS,
                    300.0,
                    Some("选择预览用的简化滤镜链"),
                );
                if response.changed {
                    page.filter = filter;
                }
            },
        );
        widgets::labeled_row(
            ui,
            widgets::RowLabel::new("音量").tooltip("0–100；随下一次播放/跳转传给 ffplay"),
            |ui| {
                widgets::slider_field(ui, "player-volume", &mut page.volume, 0.0..=100.0, "");
            },
        );
        widgets::labeled_row(
            ui,
            widgets::RowLabel::new("循环播放").tooltip("循环只影响预览，不影响编码"),
            |ui| {
                widgets::switch_field(ui, "player-loop", &mut page.loop_play, "循环");
            },
        );
        ui.add_space(10.0);

        // ---- 说明 ----
        widgets::section_title(ui, "说明");
        for line in [
            "视频由 ffmpeg 解码为 1280×720 RGBA 后在本页绘制，不会打开外部播放器窗口。",
            "音频由 ffplay 在后台播放（-nodisp，无窗口）；未找到 ffplay 时只播放画面。",
            "入点/预览时长/滤镜/音量/循环只影响预览；点击或拖动进度条会从目标位置重新解码。",
            "点「停止」、离开本页或退出程序都会结束视频与音频进程。",
        ] {
            widgets::wrapped_label(ui, line, theme.text_secondary, theme.font_body);
        }
    });

    // 3) 响应工具行/进度条操作。
    if open_clicked {
        open_playback(state, page);
    } else if stop_clicked {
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

fn open_playback(state: &mut AppState, page: &mut PlayerPageState) {
    match start_playback(state, page, None) {
        Ok(()) => {
            let name = PathBuf::from(page.path_input.trim())
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| page.path_input.trim().to_owned());
            state.info(format!("已打开播放器：{name}"));
        }
        Err(message) => {
            let text = format!("无法打开播放器：{message}");
            state.error(text.clone());
            page.last_error = Some(text);
        }
    }
}

fn stop_playback(state: &mut AppState, page: &mut PlayerPageState) {
    let stopped = shutdown_player_process();
    page.texture = None;
    page.status = None;
    page.seek_preview = None;
    if stopped > 0 {
        state.info("已停止播放");
    } else {
        state.info("当前没有正在播放的视频");
    }
}

fn seek_playback(state: &mut AppState, page: &mut PlayerPageState, target: f64) {
    match start_playback(state, page, Some(target)) {
        Ok(()) => state.info(format!("已定位到 {}", format_play_time(target))),
        Err(message) => {
            let text = format!("无法定位到 {}：{message}", format_play_time(target));
            state.error(text.clone());
            page.last_error = Some(text);
        }
    }
}

/// 解析参数并启动播放（`start_override` 为进度条跳转的绝对起点）。
fn start_playback(
    state: &AppState,
    page: &mut PlayerPageState,
    start_override: Option<f64>,
) -> Result<(), String> {
    let options = build_options(page, start_override)?;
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
    page.playback_start = playback_start;
    page.status = Some(status);
    page.seek_preview = None;
    page.last_error = None;
    spawn_page_leave_watchdog();
    Ok(())
}

/// 由页面输入构造播放参数（纯逻辑，便于单测）。
fn build_options(
    page: &PlayerPageState,
    start_override: Option<f64>,
) -> Result<PlayerOptions, String> {
    let path_text = page.path_input.trim();
    if path_text.is_empty() {
        return Err("请先在「文件路径」中填写媒体文件".to_owned());
    }
    let start_seconds = match start_override {
        Some(seconds) => seconds.max(0.0),
        None => parse_optional_time(&page.in_point, "入点")?.unwrap_or(0.0),
    };
    let preview_seconds = parse_optional_time(&page.preview_duration, "预览时长")?;
    let filter = Some(page.filter.trim())
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    Ok(PlayerOptions {
        media: PathBuf::from(path_text),
        start_seconds,
        preview_seconds,
        filter,
        loop_play: page.loop_play,
        volume: page.volume.clamp(0.0, 100.0).round() as u8,
    })
}

/// 空文本 = 未指定；否则按 core 规则解析为秒。
fn parse_optional_time(text: &str, label: &str) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    parse_time_seconds(text)
        .map(Some)
        .ok_or_else(|| format!("{label}格式无效：{text}（示例：00:00:05 或 5）"))
}

fn resolve_ffmpeg(state: &AppState) -> PathBuf {
    state
        .ffmpeg_paths
        .as_ref()
        .map(|paths| paths.ffmpeg.clone())
        .unwrap_or_else(|| PathBuf::from("ffmpeg"))
}

fn resolve_ffplay(state: &AppState) -> PathBuf {
    state
        .ffmpeg_paths
        .as_ref()
        .and_then(|paths| paths.ffplay.clone())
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

/// 可点击/拖动的进度条：显示「当前 / 总时长」，返回拖拽预览或提交的跳转位置。
fn seek_bar(
    ui: &mut egui::Ui,
    theme: &Theme,
    position: f64,
    total: f64,
    preview: Option<f64>,
    active: bool,
) -> SeekAction {
    let height = theme.button_height.max(28.0);
    let width = ui.available_width().max(120.0);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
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
        } else if response.clicked() {
            if let Some(target) = target_at(response.interact_pointer_pos()) {
                action = SeekAction::Commit(target);
            }
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let _ = response.on_hover_text("点击或拖动跳转播放位置（会从目标位置重新解码）");
    }
    action
}

/// 鼠标横坐标在进度条内的比例（0..=1）。
fn seek_ratio(rect: egui::Rect, x: f32) -> f64 {
    if rect.width() <= 0.0 {
        return 0.0;
    }
    f64::from(((x - rect.left()) / rect.width()).clamp(0.0, 1.0))
}

/// 16:9 内嵌视频区域：有纹理时绘制画面，否则绘制空画面与提示。
fn video_area(
    ui: &mut egui::Ui,
    theme: &Theme,
    texture: Option<&egui::TextureHandle>,
    running: bool,
) {
    let width = ui.available_width().clamp(160.0, MAX_PAGE_WIDTH);
    let size = egui::vec2(width, width * 9.0 / 16.0);
    let (response, painter) = ui.allocate_painter(size, egui::Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, theme.corner_lg(), theme.bg);
    match texture {
        Some(texture) => {
            painter.image(
                texture.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        None => {
            let (title, hint) = if running {
                ("正在加载视频帧…", "首帧解码完成后会显示在页面内")
            } else {
                (
                    "未打开视频",
                    "点击「打开播放器」选择媒体文件，或将文件拖入本页",
                )
            };
            painter.text(
                rect.center() - egui::vec2(0.0, 14.0),
                egui::Align2::CENTER_CENTER,
                title,
                egui::FontId::proportional(theme.font_title),
                theme.text_secondary,
            );
            painter.text(
                rect.center() + egui::vec2(0.0, 16.0),
                egui::Align2::CENTER_CENTER,
                hint,
                egui::FontId::proportional(theme.font_small),
                theme.text_weak,
            );
        }
    }
    painter.rect_stroke(
        rect,
        theme.corner_lg(),
        egui::Stroke::new(1.0, theme.border),
        egui::StrokeKind::Inside,
    );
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

    fn render_headless(state: &mut AppState) -> Vec<String> {
        let _guard = lock_page_tests();
        let _ = shutdown_player_process();
        {
            let mut page = page_state();
            *page = PlayerPageState::default();
        }
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1600.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let (tx, _rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut output = ctx.run_ui(input, |ui| render(state, ui, &tx));
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        texts
    }

    #[test]
    fn empty_state_renders_16_9_canvas_controls_and_params() {
        let mut state = test_state("empty");
        let texts = render_headless(&mut state);
        assert!(!has_session(), "空状态不应有播放会话");
        for expected in [
            "未打开视频",
            "打开播放器",
            "停止",
            "文件路径",
            "入点",
            "预览时长",
            "预览滤镜",
            "音量",
            "循环播放",
        ] {
            assert!(
                texts
                    .iter()
                    .any(|text| text == expected || text.contains(expected)),
                "缺少「{expected}」：{texts:?}"
            );
        }
        assert!(
            texts
                .iter()
                .any(|text| text.contains("1280×720") || text.contains("16:9")),
            "空状态应有内嵌画面说明：{texts:?}"
        );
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
    fn options_parse_in_point_duration_filter_volume_and_loop() {
        let mut page = PlayerPageState {
            path_input: "/tmp/输入 媒体.mp4".to_owned(),
            in_point: "00:00:05".to_owned(),
            preview_duration: "10".to_owned(),
            filter: "fps=10".to_owned(),
            volume: 150.0,
            loop_play: true,
            ..PlayerPageState::default()
        };

        let options = build_options(&page, None).expect("参数应有效");
        assert_eq!(options.media, PathBuf::from("/tmp/输入 媒体.mp4"));
        assert!((options.start_seconds - 5.0).abs() < 1e-6);
        assert_eq!(options.preview_seconds, Some(10.0));
        assert_eq!(options.filter.as_deref(), Some("fps=10"));
        assert_eq!(options.volume, 100);
        assert!(options.loop_play);

        // 进度条跳转覆盖入点，但不改动入点输入框。
        let seek = build_options(&page, Some(42.5)).expect("跳转参数应有效");
        assert!((seek.start_seconds - 42.5).abs() < 1e-6);

        // 空入点/空时长 = 未指定；空滤镜 = None。
        page.in_point.clear();
        page.preview_duration.clear();
        page.filter.clear();
        page.volume = 0.0;
        let defaults = build_options(&page, None).expect("空可选参数应有效");
        assert_eq!(defaults.start_seconds, 0.0);
        assert_eq!(defaults.preview_seconds, None);
        assert_eq!(defaults.filter, None);
        assert_eq!(defaults.volume, 0);
    }

    #[test]
    fn invalid_in_point_duration_and_empty_path_are_rejected() {
        let mut page = PlayerPageState {
            path_input: "/tmp/a.mp4".to_owned(),
            in_point: "abc".to_owned(),
            ..PlayerPageState::default()
        };
        assert!(build_options(&page, None).is_err());

        page.in_point.clear();
        page.preview_duration = "-5".to_owned();
        assert!(build_options(&page, None).is_err(), "负数时长应被拒绝");

        page.preview_duration.clear();
        page.path_input = "   ".to_owned();
        assert!(build_options(&page, None).is_err(), "空路径应被拒绝");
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
        use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

        let _guard = lock_page_tests();

        let Some(media) = std::env::var_os("FFMPEGFREEUI_RS_REAL_MEDIA") else {
            panic!("请设置 FFMPEGFREEUI_RS_REAL_MEDIA");
        };
        let ffmpeg = std::env::var_os("FFMPEGFREEUI_RS_FFMPEG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("ffmpeg"));
        let ffplay = std::env::var_os("FFMPEGFREEUI_RS_REAL_FFPLAY")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("ffplay"));

        let mut state = test_state("real");
        state.ffmpeg_paths = Some(FfmpegPaths {
            ffprobe: ffmpeg.with_file_name("ffprobe"),
            ffmpeg,
            ffplay: Some(ffplay),
        });
        let _ = shutdown_player_process();
        {
            let mut page = page_state();
            *page = PlayerPageState::default();
            page.path_input = media.to_string_lossy().into_owned();
            page.in_point = "1".to_owned();
            page.preview_duration = "10".to_owned();
            page.volume = 40.0;
        }
        {
            let mut page = page_state();
            start_playback(&state, &mut page, None).expect("真实播放应能启动");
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
        use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;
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
        state.ffmpeg_paths = Some(FfmpegPaths {
            ffmpeg: script.clone(),
            ffprobe: script,
            ffplay: Some(dir.join("missing-ffplay")),
        });
        {
            let mut page = page_state();
            *page = PlayerPageState::default();
            page.path_input = media.to_string_lossy().into_owned();
            mark_page_render();
            start_playback(&state, &mut page, None).expect("fake 播放应能启动");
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

    #[test]
    fn shutdown_player_process_is_idempotent_without_session() {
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
}
