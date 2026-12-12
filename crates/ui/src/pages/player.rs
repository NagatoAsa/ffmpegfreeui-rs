//! ffplay 调试播放器页（Task 32）：外部播放器预览，不做视频窗口嵌入。
//!
//! - 选择文件（输入路径或拖放）；预览参数：入点 / 时长 / 预览滤镜 / 音量 / 循环；
//! - 外部播放器：默认 `ffplay`（取设置/自动探测的路径），可切换 `mpv` 并手动指定路径；
//! - 进程由 `platform::process` 启动（独立进程组），页面显示 pid/运行时长/实际命令，
//!   可关闭（SIGTERM→SIGKILL 终止进程组）且退出后自动回收；
//! - Linux 不嵌入视频窗口（Windows 后续版本再考虑 SetParent 嵌入）。
//!
//! 页面状态保存在本模块静态区，不改 `AppState`/`app.rs`；路由 id：`player`。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;

use ffmpegfreeui_rs_platform::process::{
    ChildHandle, ProcessRunner, SpawnSpec, SystemProcessRunner,
};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 支持的播放器类型。
const PLAYER_KINDS: &[&str] = &["ffplay", "mpv"];

/// 预览滤镜选项（空 = 不添加滤镜）。
const FILTER_OPTIONS: &[&str] = &[
    "",
    "scale=1280:-2:flags=lanczos",
    "scale=640:-2",
    "eq=brightness=0.05:contrast=1.1",
    "hqdn3d=4:3:6:4.5",
    "fps=10",
];

/// 运行中的播放器进程。
#[derive(Debug)]
struct PlayerProcess {
    child: ChildHandle,
    started: Instant,
    display: String,
    player_label: String,
}

/// 页面状态。
#[derive(Debug)]
struct PlayerPageState {
    /// 媒体文件路径输入。
    path_input: String,
    /// 播放器类型（ffplay/mpv）。
    player_kind: String,
    /// 播放器可执行文件路径（空 = 自动：ffplay 用探测路径/PATH，mpv 用 PATH）。
    player_path: String,
    /// 入点（秒或时间码文本）。
    in_point: String,
    /// 预览时长。
    duration: String,
    /// 预览滤镜。
    filter: String,
    /// 音量（0..=100）。
    volume: f64,
    /// 循环播放。
    loop_play: bool,
    /// 运行中的进程。
    process: Option<Arc<Mutex<Option<PlayerProcess>>>>,
    /// 最近一次错误。
    last_error: Option<String>,
    /// 最近一次命令展示文本。
    last_command: String,
    /// 最近一次拖入填充的路径（避免每帧重复写输入框）。
    last_dropped: Option<PathBuf>,
}

impl Default for PlayerPageState {
    fn default() -> Self {
        Self {
            path_input: String::new(),
            player_kind: PLAYER_KINDS[0].to_string(),
            player_path: String::new(),
            in_point: String::new(),
            duration: String::new(),
            filter: String::new(),
            volume: 100.0,
            loop_play: false,
            process: None,
            last_error: None,
            last_command: String::new(),
            last_dropped: None,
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

/// W3-4/D-34：退出前停止由本页启动的外部播放器（ffplay 或 mpv）。
///
/// app 的主程序退出路径拿不到页面内的静态进程句柄，由 UI 提供该入口供 main 调用：
/// - **幂等**：没有运行中的播放器（含从未打开过本页）时返回 0，可重复调用；
/// - **不 panic**：页面状态/进程槽锁中毒时取回内部值继续处理；
/// - **best-effort**：`terminate_tree(1s)` 失败也不传播错误（进程可能已自行退出）；
/// - 返回被终止的播放器进程数（当前最多 1，因为同一时刻只允许一个播放器）。
pub fn shutdown_player_process() -> usize {
    let slot = {
        let mut page = page_state();
        let Some(slot) = page.process.take() else {
            return 0;
        };
        slot
    };
    let taken = match slot.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    match taken {
        Some(mut process) => {
            let _ = process.child.terminate_tree(Duration::from_secs(1));
            1
        }
        None => 0,
    }
}

/// 页面入口：渲染 ffplay 调试播放器页。
/// U4b：3FUI 平铺分组（无卡片边框，内容直接铺在页面 20 padding 上）。
fn flat_group(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    add_contents(ui);
    ui.add_space(8.0);
}

pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = theme::current(ui.ctx());
    let dropped_path: Option<PathBuf> = ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .first()
            .map(|file| file.path().to_path_buf())
    });
    let default_ffplay = state
        .ffmpeg_paths
        .as_ref()
        .and_then(|paths| paths.ffplay.clone())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "（未探测到 ffplay，将从 PATH 查找）".to_string());
    let capabilities_error = state.capabilities_error.clone();

    let mut page = page_state();
    // 拖放文件：填入路径输入框。
    if let Some(path) = dropped_path {
        if page.last_dropped.as_deref() != Some(path.as_path()) {
            page.path_input = path.to_string_lossy().into_owned();
            page.last_dropped = Some(path);
        }
    }
    // 轮询运行中的播放器进程。
    poll_process(state, &mut page);
    let running = page
        .process
        .as_ref()
        .map(|slot| slot.lock().map(|guard| guard.is_some()).unwrap_or(false))
        .unwrap_or(false);
    let (pid, elapsed_text, command_display, player_label) = page
        .process
        .as_ref()
        .and_then(|slot| {
            slot.lock().ok().and_then(|guard| {
                guard.as_ref().map(|process| {
                    (
                        process.child.pid(),
                        format_duration(process.started.elapsed()),
                        process.display.clone(),
                        process.player_label.clone(),
                    )
                })
            })
        })
        .unwrap_or((0, String::new(), String::new(), String::new()));
    let resolved_player = resolve_player_path(&page, state);
    let mut open_clicked = false;
    let mut close_clicked = false;

    widgets::page_scroll(ui, "player-page", |ui| {
        // 3FUI `Form_v6_调试播放器` ClientSize 849×638：内容区限宽对齐，避免横向溢出。
        ui.set_max_width(ui.available_width().min(849.0));
        // ---- 媒体文件 ----
        flat_group(ui, |ui| {
            widgets::section_title(ui, "媒体文件");
            ui.horizontal(|ui| {
                widgets::path_field(
                    ui,
                    "player-path",
                    &mut page.path_input,
                    "选择或拖入媒体文件",
                    620.0,
                    widgets::PathPickMode::File,
                    "选择媒体文件",
                );
                if widgets::primary_button(ui, "打开播放器").clicked() {
                    open_clicked = true;
                }
                if widgets::danger_button(ui, "关闭播放器").clicked() {
                    close_clicked = true;
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                widgets::chip(
                    ui,
                    &format!("播放器：{}", resolved_player.display()),
                    theme.completed,
                );
                widgets::wrapped_label(
                    ui,
                    format!("ffplay 探测：{default_ffplay}"),
                    theme.text_secondary,
                    theme.font_small,
                );
                if let Some(error) = &capabilities_error {
                    widgets::wrapped_label(
                        ui,
                        format!("ffmpeg 探测异常：{error}"),
                        theme.warning,
                        theme.font_small,
                    );
                }
            });
            if let Some(error) = &page.last_error {
                ui.add_space(4.0);
                widgets::wrapped_label(ui, error, theme.error, theme.font_body);
            }
        });
        ui.add_space(10.0);

        // ---- 预览参数 ----
        flat_group(ui, |ui| {
            widgets::section_title(ui, "预览参数");
            widgets::labeled_row(
                ui,
                widgets::RowLabel::new("入点")
                    .param("-ss")
                    .tooltip("开始时间，如 00:00:05 或 5（秒）"),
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
                widgets::RowLabel::new("预览时长").param("-t"),
                |ui| {
                    widgets::text_field(
                        ui,
                        "player-duration",
                        &mut page.duration,
                        "秒或时间码，留空 = 全长",
                        180.0,
                    );
                },
            );
            widgets::labeled_row(
                ui,
                widgets::RowLabel::new("预览滤镜")
                    .param("-vf")
                    .tooltip("只影响预览画面，不改变编码参数"),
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
            widgets::labeled_row(ui, "音量", |ui| {
                widgets::slider_field(ui, "player-volume", &mut page.volume, 0.0..=100.0, "");
            });
            widgets::labeled_row(ui, "循环播放", |ui| {
                widgets::switch_field(ui, "player-loop", &mut page.loop_play, "循环");
            });
        });
        ui.add_space(10.0);

        // ---- 播放器设置 ----
        flat_group(ui, |ui| {
            widgets::section_title(ui, "播放器设置");
            widgets::labeled_row(ui, "播放器类型", |ui| {
                let mut kind = page.player_kind.clone();
                let response = widgets::combo_field(
                    ui,
                    "player-kind",
                    &mut kind,
                    PLAYER_KINDS,
                    200.0,
                    Some("ffplay 使用 ffmpeg 同目录/设置路径；mpv 从 PATH 查找"),
                );
                if response.changed {
                    page.player_kind = kind;
                    page.last_error = None;
                }
            });
            widgets::labeled_row(
                ui,
                widgets::RowLabel::new("可执行文件")
                    .tooltip("留空 = 自动探测（ffplay 用 ffmpeg 同目录；mpv 从 PATH）"),
                |ui| {
                    widgets::path_field(
                        ui,
                        "player-exe",
                        &mut page.player_path,
                        "留空 = 自动探测",
                        420.0,
                        widgets::PathPickMode::File,
                        "选择播放器可执行文件",
                    );
                },
            );
            widgets::labeled_row(ui, "状态", |ui| {
                if running {
                    widgets::chip(ui, &format!("运行中 · pid {pid}"), theme.running);
                    widgets::chip(ui, &format!("已运行 {elapsed_text}"), theme.completed);
                    widgets::chip(ui, &player_label, theme.text_secondary);
                } else {
                    widgets::chip(ui, "未运行", theme.text_secondary);
                }
            });
            let shown_command = if running {
                command_display.as_str()
            } else {
                page.last_command.as_str()
            };
            if !shown_command.is_empty() {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    widgets::wrapped_label(
                        ui,
                        format!("命令：{shown_command}"),
                        theme.text_weak,
                        theme.font_small,
                    );
                    let _ = widgets::copy_button(ui, shown_command);
                });
            }
        });
        ui.add_space(10.0);

        // ---- 说明 ----
        flat_group(ui, |ui| {
            widgets::section_title(ui, "说明");
            for line in [
                "预览在独立外部进程中进行：关闭本页或点「关闭播放器」会终止整个播放器进程组。",
                "播放器参数（入点/时长/滤镜/音量）只影响预览，不影响编码队列里的实际命令。",
                "如未探测到 ffplay，可在此页手动填写可执行文件路径，或把 ffplay 放到 ffmpeg 同目录。",
                "Linux 不嵌入视频窗口；Windows 后续版本可考虑 SetParent 嵌入。",
            ] {
                widgets::wrapped_label(ui, line, theme.text_secondary, theme.font_body);
            }
        });
    });

    if open_clicked {
        page.last_error = None;
        match open_player(state, &mut page) {
            Ok(()) => {}
            Err(message) => {
                state.error(format!("无法打开播放器：{message}"));
                page.last_error = Some(message);
            }
        }
    } else if close_clicked {
        if let Some(slot) = page.process.as_ref() {
            let taken = slot.lock().ok().and_then(|mut guard| guard.take());
            if let Some(mut process) = taken {
                let _ = process.child.terminate_tree(Duration::from_secs(1));
                state.info(format!(
                    "已关闭播放器（pid {}，运行 {}）",
                    process.child.pid(),
                    format_duration(process.started.elapsed())
                ));
            } else {
                state.info("当前没有运行中的播放器");
            }
        }
    }
}

/// 启动外部播放器。
fn open_player(state: &mut AppState, page: &mut PlayerPageState) -> Result<(), String> {
    let path_text = page.path_input.trim();
    if path_text.is_empty() {
        return Err("请先输入媒体文件路径".to_string());
    }
    let media = PathBuf::from(path_text);
    if !media.is_file() {
        return Err(format!("文件不存在：{}", media.display()));
    }
    let slot = page
        .process
        .get_or_insert_with(|| Arc::new(Mutex::new(None)))
        .clone();
    {
        let guard = slot
            .lock()
            .map_err(|_| "播放器进程状态锁损坏".to_string())?;
        if guard.is_some() {
            return Err("已有播放器在运行，请先关闭".to_string());
        }
    }
    let player = resolve_player_path(page, state);
    let argv = match page.player_kind.as_str() {
        "mpv" => build_mpv_args(
            &media,
            &page.in_point,
            &page.duration,
            &page.filter,
            page.volume,
            page.loop_play,
        ),
        _ => build_ffplay_args(
            &media,
            &page.in_point,
            &page.duration,
            &page.filter,
            page.volume,
            page.loop_play,
        ),
    };
    let display = format!("{} {}", player.display(), argv.join(" "));
    let spec = SpawnSpec {
        program: player.clone(),
        argv,
        cwd: None,
        extra_redirect_progress: false,
    };
    let runner = SystemProcessRunner;
    let child = runner
        .spawn(spec)
        .map_err(|error| format!("启动 {player:?} 失败：{error}"))?;
    let pid = child.pid();
    {
        let mut guard = slot
            .lock()
            .map_err(|_| "播放器进程状态锁损坏".to_string())?;
        *guard = Some(PlayerProcess {
            child,
            started: Instant::now(),
            display: display.clone(),
            player_label: page.player_kind.clone(),
        });
    }
    page.last_command = display;
    page.last_error = None;
    state.info(format!(
        "已启动外部播放器 {}（pid {pid}）",
        page.player_kind
    ));
    Ok(())
}

/// 轮询播放器进程：回收已退出的进程、排空输出通道。
fn poll_process(state: &mut AppState, page: &mut PlayerPageState) {
    let Some(slot) = page.process.as_ref().cloned() else {
        return;
    };
    let mut exited: Option<(bool, Option<i32>, Duration)> = None;
    if let Ok(mut guard) = slot.lock() {
        if let Some(process) = guard.as_mut() {
            // 排空两路输出，避免通道积压（播放器日志不进 UI）。
            while process.child.stdout_lines().try_recv().is_ok() {}
            while process.child.stderr_events().try_recv().is_ok() {}
            // try_wait 报告进程已退出时才回收；查询失败保留进程下次重试。
            if let Ok(Some(status)) = process.child.try_wait() {
                exited = Some((status.success(), status.code(), process.started.elapsed()));
            }
        }
    }
    if let Some((success, code, elapsed)) = exited {
        let player = slot
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
            .map(|process| process.player_label)
            .unwrap_or_default();
        let text = if success {
            format!(
                "外部播放器已退出（{player}，运行 {}）",
                format_duration(elapsed)
            )
        } else {
            format!(
                "外部播放器异常退出（{player}，退出码 {}，运行 {}）",
                code.map_or_else(|| "信号".to_string(), |code| code.to_string()),
                format_duration(elapsed)
            )
        };
        state.info(text);
    }
}

/// 解析播放器可执行文件：显式路径 > ffplay（设置/探测路径）> PATH 中的默认名。
fn resolve_player_path(page: &PlayerPageState, state: &AppState) -> PathBuf {
    let explicit = page.player_path.trim();
    if !explicit.is_empty() {
        return PathBuf::from(explicit);
    }
    if page.player_kind == "mpv" {
        return PathBuf::from("mpv");
    }
    state
        .ffmpeg_paths
        .as_ref()
        .and_then(|paths| paths.ffplay.clone())
        .unwrap_or_else(|| PathBuf::from("ffplay"))
}

/// 构造 ffplay 参数。
fn build_ffplay_args(
    media: &Path,
    in_point: &str,
    duration: &str,
    filter: &str,
    volume: f64,
    loop_play: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".to_string(),
        "-nostats".to_string(),
        "-autoexit".to_string(),
        "-volume".to_string(),
        (volume.clamp(0.0, 100.0) as i32).to_string(),
        "-window_title".to_string(),
        "ffmpegfreeui-rs 预览".to_string(),
    ];
    if loop_play {
        args.push("-loop".to_string());
        args.push("0".to_string());
    }
    let in_point = in_point.trim();
    if !in_point.is_empty() {
        args.push("-ss".to_string());
        args.push(in_point.to_string());
    }
    let duration = duration.trim();
    if !duration.is_empty() {
        args.push("-t".to_string());
        args.push(duration.to_string());
    }
    let filter = filter.trim();
    if !filter.is_empty() {
        args.push("-vf".to_string());
        args.push(filter.to_string());
    }
    args.push(media.to_string_lossy().into_owned());
    args
}

/// 构造 mpv 参数。
fn build_mpv_args(
    media: &Path,
    in_point: &str,
    duration: &str,
    filter: &str,
    volume: f64,
    loop_play: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--no-terminal".to_string(),
        "--force-window=yes".to_string(),
        format!("--volume={}", volume.clamp(0.0, 100.0) as i32),
    ];
    if loop_play {
        args.push("--loop-file=inf".to_string());
    }
    let in_point = in_point.trim();
    if !in_point.is_empty() {
        args.push(format!("--start={in_point}"));
    }
    let duration = duration.trim();
    if !duration.is_empty() {
        args.push(format!("--length={duration}"));
    }
    let filter = filter.trim();
    if !filter.is_empty() {
        args.push(format!("--vf={filter}"));
    }
    args.push(media.to_string_lossy().into_owned());
    args
}

/// 时长文本（`MM:SS` / `HH:MM:SS`）。
fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffplay_args_include_preview_options() {
        let args = build_ffplay_args(
            Path::new("/videos/输入 文件.mkv"),
            "00:00:05",
            "10",
            "scale=1280:-2",
            80.0,
            true,
        );
        assert_eq!(args[0], "-hide_banner");
        assert!(args.windows(2).any(|pair| pair == ["-ss", "00:00:05"]));
        assert!(args.windows(2).any(|pair| pair == ["-t", "10"]));
        assert!(args.windows(2).any(|pair| pair == ["-vf", "scale=1280:-2"]));
        assert!(args.windows(2).any(|pair| pair == ["-volume", "80"]));
        assert!(args.windows(2).any(|pair| pair == ["-loop", "0"]));
        assert_eq!(
            args.last().map(String::as_str),
            Some("/videos/输入 文件.mkv")
        );
    }

    #[test]
    fn ffplay_args_omit_empty_options() {
        let args = build_ffplay_args(Path::new("/a.mkv"), "", "", "", 0.0, false);
        assert!(!args.iter().any(|arg| arg == "-ss"));
        assert!(!args.iter().any(|arg| arg == "-t"));
        assert!(!args.iter().any(|arg| arg == "-vf"));
        assert!(!args.iter().any(|arg| arg == "-loop"));
        assert!(args.windows(2).any(|pair| pair == ["-volume", "0"]));
    }

    #[test]
    fn mpv_args_use_mpv_style_options() {
        let args = build_mpv_args(
            Path::new("/videos/输入.mkv"),
            "00:00:05",
            "10",
            "",
            75.0,
            true,
        );
        assert_eq!(args[0], "--no-terminal");
        assert!(args.iter().any(|arg| arg == "--volume=75"));
        assert!(args.iter().any(|arg| arg == "--start=00:00:05"));
        assert!(args.iter().any(|arg| arg == "--length=10"));
        assert!(args.iter().any(|arg| arg == "--loop-file=inf"));
        assert_eq!(args.last().map(String::as_str), Some("/videos/输入.mkv"));
    }

    #[test]
    fn volume_is_clamped_to_0_100() {
        let args = build_ffplay_args(Path::new("/a.mkv"), "", "", "", 150.0, false);
        assert!(args.windows(2).any(|pair| pair == ["-volume", "100"]));
        let args = build_mpv_args(Path::new("/a.mkv"), "", "", "", -5.0, false);
        assert!(args.iter().any(|arg| arg == "--volume=0"));
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(format_duration(Duration::from_secs(5)), "00:05");
        assert_eq!(format_duration(Duration::from_secs(65)), "01:05");
        assert_eq!(format_duration(Duration::from_secs(3725)), "01:02:05");
    }

    /// D-34：退出停止 ffplay/mpv。
    ///
    /// 1) 无进程时幂等返回 0（可重复调用）；
    /// 2) 用真实子进程（`sh -c 'sleep 5'`）模拟播放器句柄：调用后进程消失、槽位清空、再次调用为 0。
    #[cfg(unix)]
    #[test]
    fn shutdown_player_process_is_idempotent_and_terminates_spawned_child() {
        // 清理可能残留（其它测试/并行）。
        {
            let mut page = page_state();
            if let Some(slot) = page.process.take() {
                let taken = slot.lock().ok().and_then(|mut guard| guard.take());
                if let Some(mut process) = taken {
                    let _ = process.child.terminate_tree(Duration::from_secs(1));
                }
            }
        }
        assert_eq!(shutdown_player_process(), 0);
        assert_eq!(shutdown_player_process(), 0);

        let runner = SystemProcessRunner;
        let spec = SpawnSpec::new("/bin/sh").arg("-c").arg("sleep 5");
        let child = runner.spawn(spec).expect("应能启动 sh 子进程");
        let pid = child.pid();
        let slot = Arc::new(Mutex::new(Some(PlayerProcess {
            child,
            started: Instant::now(),
            display: "sh -c sleep 5".to_owned(),
            player_label: "test".to_owned(),
        })));
        {
            let mut page = page_state();
            page.process = Some(Arc::clone(&slot));
        }
        assert_eq!(shutdown_player_process(), 1);
        assert_eq!(shutdown_player_process(), 0, "再次调用应幂等为 0");
        assert!(
            slot.lock().map(|guard| guard.is_none()).unwrap_or(false),
            "播放器进程槽位应被清空"
        );
        let alive = || {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        };
        for _ in 0..50 {
            if !alive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("shutdown_player_process 后子进程 {pid} 仍在运行");
    }

    #[test]
    fn resolve_prefers_explicit_and_falls_back_to_kind() {
        let mut page = PlayerPageState::default();
        let state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::resolve(None),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        page.player_path = "/opt/mpv-custom".to_string();
        assert_eq!(
            resolve_player_path(&page, &state),
            PathBuf::from("/opt/mpv-custom")
        );
        page.player_path.clear();
        page.player_kind = "mpv".to_string();
        assert_eq!(resolve_player_path(&page, &state), PathBuf::from("mpv"));
        page.player_kind = "ffplay".to_string();
        assert_eq!(resolve_player_path(&page, &state), PathBuf::from("ffplay"));
    }
}
