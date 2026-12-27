//! Web 调试播放器页（wasm-only）：浏览器原生 `<video controls>` / `<audio controls>`
//! 覆盖页面内容区，经同一套 `HtmlPlayer` 端口（`remote::player`）驱动。
//!
//! 结构与原生播放器页保持一致：顶部 42 高工具行（「打开」「关闭」两个 80×32 按钮 +
//! 占满剩余宽度、32 高的信息条），工具行以下全部空间为播放器视口；未选文件时居中显示
//! 空态提示，媒体错误时居中显示原生同款中文错误，加载/探测状态与文件信息显示在信息条中。
//! 按钮、空态、加载提示与错误文案均与原生播放器页共用 `super::player_shared`。
//!
//! - 打开：复用共享 `FilePicker`（媒体根内远程选择；选择器打开期间经
//!   `HtmlPlayer::set_overlay_hidden` 临时隐藏 DOM 覆盖层，避免遮挡模态）；确认后经
//!   `HtmlPlayer::open` 创建 `src=/api/v1/media?path=<urlencoded>` 的元素，再由
//!   `ProbeBackend::probe/poll` 探测 `MediaInfo`（时长/编码/流）显示在信息条；不自动播放，
//!   播放/暂停/进度由浏览器原生控件负责（无 ffplay、无后台音频、无自定义解码）；
//! - 关闭：`HtmlPlayer::close` 停止并移除元素，`DomPlayer::close` 同步重置本页状态；
//! - 生命周期：离开页面/登出/会话失效/刷新由壳调用 `close`（`DomPlayer` 同时重置本页
//!   状态）；若端口在别处被关闭，本页在下一帧按 `Closed` 状态自愈清理；
//! - 错误：浏览器媒体错误经 HEAD 预检细分为中文的「文件不存在或不在媒体根内」/
//!   「媒体路径无效」/「没有权限访问该媒体文件」/「不支持的媒体格式」/「媒体解码失败」/
//!   「网络错误：无法加载媒体」等，信息条与视口同时显示并通知一次；
//! - 锚点：`player.open`、`player.close`（仅 `e2e` feature）。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use eframe::egui;

use ffmpegfreeui_rs_core::probe::MediaInfo;

use crate::events::UiCommand;
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
use crate::remote::player::{HtmlPlayer, PlayerState, PlayerStatusView, html_player};
use crate::remote::probe::ProbeBackend;
use crate::state::{AppState, format_duration_secs};
use crate::theme::{self, Theme};
use crate::time::Duration;
use crate::widgets;

// 播放器工具行/视口的布局、视觉与文案 token（与原生播放器页共用）。
use super::player_shared::{
    BAR_HEIGHT, CLOSE_BUTTON_TEXT, EMPTY_HINT, EMPTY_HINT_COLOR, EMPTY_TITLE, EMPTY_TITLE_COLOR,
    LOADING_HINT, LOADING_TITLE, OPEN_BUTTON_TEXT, PLAY_ENDED_TEXT, TOOLBAR_BOTTOM_PAD,
    TOOLBAR_BUTTON_GAP, TOOLBAR_BUTTON_WIDTH, VIDEO_BG, play_error_message,
};

/// 视口错误信息颜色（黑底上的浅红，深浅主题都清晰）。
const ERROR_TEXT_COLOR: egui::Color32 = egui::Color32::from_rgb(248, 160, 160);
/// 信息条：媒体信息探测进行中。
const PROBE_LOADING: &str = "正在探测媒体信息…";
/// 播放器端口未安装时的中性提示。
const PLAYER_UNAVAILABLE: &str = "播放器不可用";
/// 播放位置/状态重绘间隔（约 10fps，足以刷新 DOM 事件写入的状态）。
const REPAINT_INTERVAL: Duration = Duration::from_millis(100);

/// 在途远端媒体信息探测。
struct RemoteProbeRequest {
    call_id: u64,
    path: String,
    backend: Arc<dyn ProbeBackend>,
}

/// 播放器页状态（跨帧保存；在元素打开期间持有）。
#[derive(Default)]
struct PlayerPageState {
    /// 共享文件选择器（媒体根内远程浏览；随关闭/会话结束清空）。
    picker: Option<FilePicker>,
    /// 当前已打开的媒体路径。
    media: Option<PathBuf>,
    /// 探测到的媒体信息（时长/编码/流）。
    media_info: Option<MediaInfo>,
    /// 在途探测请求。
    probe_request: Option<RemoteProbeRequest>,
    /// 媒体信息探测错误（中文）。
    probe_error: Option<String>,
    /// 同步打开失败（端口/DOM 创建失败；没有元素与媒体状态）。
    open_error: Option<String>,
    /// 已通知过的播放错误（同一错误只通知一次）。
    notified_error: Option<String>,
    /// 是否已通知本次播放结束（原生控件重播后重置）。
    notified_ended: bool,
}

fn page_state() -> MutexGuard<'static, PlayerPageState> {
    static STATE: OnceLock<Mutex<PlayerPageState>> = OnceLock::new();
    let mutex = STATE.get_or_init(|| Mutex::new(PlayerPageState::default()));
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 重置本页状态（关闭/离开页面/登出/会话失效时由 `DomPlayer::close` 调用，测试隔离亦可）。
pub fn reset() {
    *page_state() = PlayerPageState::default();
}

fn media_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn record_anchor(name: &str, rect: egui::Rect) {
    #[cfg(feature = "e2e")]
    crate::e2e::record_control(name, rect);
    #[cfg(not(feature = "e2e"))]
    {
        let _ = (name, rect);
    }
}

/// 通过 `ProbeBackend::probe` 发起媒体信息探测（不阻塞；失败只影响信息条，不影响播放）。
fn start_probe(page: &mut PlayerPageState, path: &Path) {
    page.media_info = None;
    page.probe_error = None;
    let path_string = path.to_string_lossy().into_owned();
    match crate::remote::probe::probe_backend() {
        Some(backend) => {
            let call_id = backend.probe(path_string.clone());
            page.probe_request = Some(RemoteProbeRequest {
                call_id,
                path: path_string,
                backend,
            });
        }
        None => {
            page.probe_request = None;
            page.probe_error = Some("媒体信息不可用".to_owned());
        }
    }
}

/// 非阻塞轮询在途探测；只接受当前请求号的结果（关闭/新选媒体后的迟到结果丢弃）。
fn poll_probe() {
    let current = {
        let page = page_state();
        page.probe_request.as_ref().map(|request| {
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
    let Some(result) = backend.poll(call_id) else {
        return;
    };
    let mut page = page_state();
    let is_current = page
        .probe_request
        .as_ref()
        .is_some_and(|request| request.call_id == call_id && request.path == path);
    if !is_current {
        return;
    }
    page.probe_request = None;
    match result {
        Ok(info) => {
            page.media_info = Some(info);
            page.probe_error = None;
        }
        Err(message) => {
            page.media_info = None;
            page.probe_error = Some(message);
        }
    }
}

/// 主视频/主音频编码摘要（信息条展示；不重排/不修改探测结果）。
fn codec_summary(info: &MediaInfo) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(video) = info.primary_video()
        && !video.is_attached_pic()
    {
        let codec = video.codec_name.as_deref().unwrap_or("");
        match (video.width, video.height) {
            (Some(width), Some(height)) if !codec.is_empty() => {
                parts.push(format!("{codec} {width}x{height}"));
            }
            _ if !codec.is_empty() => parts.push(codec.to_owned()),
            _ => {}
        }
    }
    if let Some(audio) = info.primary_audio()
        && let Some(codec) = audio
            .codec_name
            .as_deref()
            .filter(|codec| !codec.is_empty())
    {
        parts.push(codec.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" / "))
}

/// 选择媒体后打开：同步创建 DOM 元素并开始探测；失败时不保留媒体状态。
fn select_media(state: &mut AppState, player: &Arc<dyn HtmlPlayer>, path: PathBuf) {
    let result = player.open(&path);
    let mut page = page_state();
    page.picker = None;
    page.media = None;
    page.media_info = None;
    page.probe_request = None;
    page.probe_error = None;
    page.open_error = None;
    page.notified_error = None;
    page.notified_ended = false;
    match result {
        Ok(()) => {
            page.media = Some(path.clone());
            start_probe(&mut page, &path);
        }
        Err(message) => {
            let full = play_error_message(&media_name(&path), &message);
            page.open_error = Some(full.clone());
            drop(page);
            state.error(full);
        }
    }
}

/// 信息条：与原生进度条同高同视觉（主题轨道 + 细边框 + 居中文本），展示文件信息/
/// 加载与探测状态/错误；只读（播放与进度由浏览器原生控件负责，无自定义进度钩子）。
fn info_bar(ui: &mut egui::Ui, theme: &Theme, width: f32, text: &str, color: egui::Color32) {
    let width = width.max(1.0);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, BAR_HEIGHT), egui::Sense::hover());
    let shown = widgets::ellipsize(
        ui,
        text,
        (rect.width() - 16.0).max(1.0),
        Some(egui::FontId::proportional(theme.font_small)),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, theme.corner_md(), theme.progress_track);
    painter.rect_stroke(
        rect,
        theme.corner_md(),
        egui::Stroke::new(1.0, theme.progress_border),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        shown,
        egui::FontId::proportional(theme.font_small),
        color,
    );
    let _ = response.on_hover_text(text);
}

/// 视口居中提示（空态/加载/错误）。
fn paint_center(
    painter: &egui::Painter,
    rect: egui::Rect,
    theme: &Theme,
    title: &str,
    detail: Option<&str>,
    detail_color: egui::Color32,
) {
    painter.text(
        rect.center() - egui::vec2(0.0, 14.0),
        egui::Align2::CENTER_CENTER,
        title,
        egui::FontId::proportional(theme.font_title),
        EMPTY_TITLE_COLOR,
    );
    if let Some(detail) = detail {
        painter.text(
            rect.center() + egui::vec2(0.0, 16.0),
            egui::Align2::CENTER_CENTER,
            detail,
            egui::FontId::proportional(theme.font_small),
            detail_color,
        );
    }
}

/// 视口居中错误信息（文案与原生播放器通知一致：`无法播放 <name>：<reason>`）。
fn paint_error_message(painter: &egui::Painter, rect: egui::Rect, theme: &Theme, message: &str) {
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        message,
        egui::FontId::proportional(theme.font_title),
        ERROR_TEXT_COLOR,
    );
}

/// 信息条内容：`(文本, 是否错误色)`（页面状态已由 `poll_probe`/打开/关闭更新）。
fn info_text(page: &PlayerPageState, status: &PlayerStatusView) -> (String, bool) {
    if let Some(error) = page.open_error.as_deref() {
        return (error.to_owned(), true);
    }
    if let PlayerState::Error(message) = &status.state {
        let full = page.media.as_ref().map_or_else(
            || message.clone(),
            |path| play_error_message(&media_name(path), message),
        );
        return (full, true);
    }
    let Some(path) = page.media.as_ref() else {
        return ("00:00 / --:--".to_owned(), false);
    };
    let mut text = String::new();
    text.push_str(&media_name(path));
    text.push_str(" · ");
    let duration = status.duration.or_else(|| {
        page.media_info
            .as_ref()
            .and_then(MediaInfo::duration_seconds)
    });
    let total = duration
        .map(format_duration_secs)
        .unwrap_or_else(|| "--:--".to_owned());
    text.push_str(&format!(
        "{} / {total}",
        format_duration_secs(status.position.unwrap_or(0.0))
    ));
    if let Some(summary) = page.media_info.as_ref().and_then(codec_summary) {
        text.push_str(" · ");
        text.push_str(&summary);
    }
    if let Some(error) = page.probe_error.as_deref() {
        text.push_str(" · ");
        text.push_str(error);
    } else if page.probe_request.is_some() {
        text.push_str(" · ");
        text.push_str(PROBE_LOADING);
    }
    if status.state == PlayerState::Ended {
        text.push_str(" · ");
        text.push_str(PLAY_ENDED_TEXT);
    }
    (text, false)
}

/// 页面入口：远端浏览器播放器页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = theme::current(ui.ctx());
    let Some(player) = html_player() else {
        ui.centered_and_justified(|ui| {
            ui.label(PLAYER_UNAVAILABLE);
        });
        return;
    };

    // 0) 非阻塞轮询探测结果；若播放器在别处被关闭（离开页面/登出/401/刷新），按 Closed
    //    自愈清理本页残留状态（`DomPlayer::close` 也会同步重置）。
    poll_probe();
    {
        let status = player.status();
        let mut page = page_state();
        if page.media.is_some() && status.state == PlayerState::Closed {
            *page = PlayerPageState::default();
        }
    }

    let status = player.status();
    // 1) 播放结束/播放错误通知（每次进入对应状态只通知一次；重播后重置结束通知）。
    let mut notify: Option<(bool, String)> = None;
    {
        let mut page = page_state();
        if status.state == PlayerState::Playing {
            page.notified_ended = false;
        }
        if let Some(path) = page.media.as_ref() {
            let name = media_name(path);
            match &status.state {
                PlayerState::Ended if !page.notified_ended => {
                    page.notified_ended = true;
                    notify = Some((false, PLAY_ENDED_TEXT.to_owned()));
                }
                PlayerState::Error(message)
                    if page.notified_error.as_deref() != Some(message.as_str()) =>
                {
                    page.notified_error = Some(message.clone());
                    notify = Some((true, play_error_message(&name, message)));
                }
                _ => {}
            }
        }
    }
    if let Some((is_error, text)) = notify {
        if is_error {
            state.error(text);
        } else {
            state.info(text);
        }
    }

    // 2) 本帧信息条与视口状态快照。
    let (info, info_error) = {
        let page = page_state();
        info_text(&page, &status)
    };
    let (open_error, media_open, status_error) = {
        let page = page_state();
        let status_error = match &status.state {
            PlayerState::Error(message) => Some(page.media.as_ref().map_or_else(
                || message.clone(),
                |path| play_error_message(&media_name(path), message),
            )),
            _ => None,
        };
        (page.open_error.clone(), page.media.is_some(), status_error)
    };
    let info_color = if info_error {
        theme.error
    } else {
        theme.text_strong
    };

    // 3) 工具行（42 高）：打开 / 关闭 / 信息条。
    let content_width = if ui.available_width().is_finite() {
        ui.available_width().max(1.0)
    } else {
        1.0
    };
    let info_width =
        (content_width - 2.0 * TOOLBAR_BUTTON_WIDTH - 2.0 * TOOLBAR_BUTTON_GAP).max(1.0);
    ui.set_max_width(content_width);
    ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

    let mut open_clicked = false;
    let mut close_clicked = false;
    ui.horizontal(|ui| {
        let open = widgets::toolbar_button(ui, OPEN_BUTTON_TEXT, TOOLBAR_BUTTON_WIDTH);
        record_anchor("player.open", open.rect);
        open_clicked = open.clicked();
        ui.add_space(TOOLBAR_BUTTON_GAP);
        let close = widgets::toolbar_button(ui, CLOSE_BUTTON_TEXT, TOOLBAR_BUTTON_WIDTH);
        record_anchor("player.close", close.rect);
        close_clicked = close.clicked();
        ui.add_space(TOOLBAR_BUTTON_GAP);
        info_bar(ui, &theme, info_width, &info, info_color);
    });
    ui.add_space(TOOLBAR_BOTTOM_PAD);

    // 4) 播放器视口：占满工具行以下全部空间；DOM `<video>`/`<audio>` 覆盖其上。
    let height = if ui.available_height().is_finite() {
        ui.available_height().max(1.0)
    } else {
        360.0
    };
    let (response, painter) =
        ui.allocate_painter(egui::vec2(content_width, height), egui::Sense::hover());
    let viewport = response.rect;
    painter.rect_filled(viewport, egui::CornerRadius::ZERO, VIDEO_BG);
    if !media_open {
        if let Some(error) = open_error.as_deref() {
            paint_error_message(&painter, viewport, &theme, error);
        } else {
            paint_center(
                &painter,
                viewport,
                &theme,
                EMPTY_TITLE,
                Some(EMPTY_HINT),
                EMPTY_HINT_COLOR,
            );
        }
    } else if let Some(error) = status_error.as_deref() {
        paint_error_message(&painter, viewport, &theme, error);
    } else if status.state == PlayerState::Loading {
        paint_center(
            &painter,
            viewport,
            &theme,
            LOADING_TITLE,
            Some(LOADING_HINT),
            EMPTY_HINT_COLOR,
        );
    }
    // 每帧同步视口矩形（点数 + pixels_per_point；`DomPlayer` 内部换算到画布 CSS 像素）。
    player.set_rect(viewport, ui.ctx().pixels_per_point());

    // 5) 远程文件选择器（媒体根内；确认后打开媒体）。
    let mut picked: Option<PathBuf> = None;
    let picker = page_state().picker.take();
    if let Some(mut picker) = picker {
        match picker.show(ui.ctx(), &theme) {
            FilePickerAction::Open => {
                page_state().picker = Some(picker);
            }
            FilePickerAction::Cancelled => {}
            FilePickerAction::Confirmed(outcome) => {
                picked = outcome.paths.into_iter().next();
            }
        }
    }

    // 6) 响应操作：选择结果 > 关闭 > 打开。
    if let Some(path) = picked {
        select_media(state, &player, path);
        ui.ctx().request_repaint();
    } else if close_clicked {
        if page_state().media.is_some() {
            // 停止并移除元素；`DomPlayer::close` 同步重置本页状态。
            player.close();
        } else {
            reset();
        }
        ui.ctx().request_repaint();
    } else if open_clicked {
        if page_state().picker.is_none() {
            let picker =
                FilePicker::new(FilePickerMode::OpenFiles, FilePicker::default_start_dir())
                    .with_data_dir(state.data.root.clone());
            page_state().picker = Some(picker);
        }
        ui.ctx().request_repaint();
    }

    // 打开共享文件选择器（egui 模态）时临时隐藏 DOM 覆盖层，避免 <video>/<audio>
    // 盖住选择器窗口导致无法再选文件；选择器关闭后恢复（不改变播放/探测状态）。
    player.set_overlay_hidden(page_state().picker.is_some());

    if media_open || page_state().probe_request.is_some() {
        ui.ctx().request_repaint_after(REPAINT_INTERVAL);
    }
}

// 源审计提示：本模块为 wasm-only 页面（`pages/mod.rs` 仅 wasm 声明）；不引用本机进程/
// 线程/文件系统/FFmpeg，只经 `HtmlPlayer`/`ProbeBackend`/`FilePicker` 端口操作。
