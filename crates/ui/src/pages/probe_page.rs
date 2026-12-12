//! ffprobe 媒体信息页（U6a 结构重做）：复刻 3FUI `Form_v6_媒体信息`。
//!
//! 3FUI 结构（`界面 v6 主页面/Form_v6_媒体信息.Designer.vb`，ClientSize 883×645）：
//! - 顶部 `Panel2`（42 高）内一个整宽按钮 `MB_打开文件`（843×32），文案按语义重写：
//!   「调用 ffprobe 直接展示输出信息，可以把文件直接拖到下方区域；此功能不兼容转译模式！」；
//!   跨平台差异：不写 Windows 专属的 `.exe` 后缀，也不再声称逐字对齐上游文案；
//! - 下方 `ModernTextBox1`（3FUI Dock Fill；默认 843×563）承载 ffprobe 的**原始输出**，
//!   带行号；后台逐行 Append（`.vb` 的 `显示媒体信息输出事件`），支持把文件拖到输出区。
//! - （6.6.8 对齐）：页面只有输出文本区一个滚动容器，输出区高度随窗口剩余空间伸缩
//!   不再在页面外层再套一个滚动区域（避免滚轮双滚动跳动）。
//!
//! 本实现保留既有调用逻辑（后台线程启动 ffprobe `-show_format -show_streams -show_chapters
//! -of json`，见 `ffmpegfreeui_rs_core::probe::commands::media_info_args`）与原始输出内容；
//! 按 3FUI 结构移除了路径输入框、结构化视图/原始输出 Tab、结构化树与摘要按钮。
//! 输出区逐行流式追加（与 3FUI `AppendLine` 一致），JSON 语法高亮为本移植附加（3FUI 用
//! FFmpeg 输出语法高亮器做同类着色）。输出文本可选择，Ctrl+C 复制选中内容，右键菜单保留
//! 「复制全部」（对齐 3FUI `ModernTextBox` 的选择复制；`LinkDetection=True` 的自动链接
//! 识别未实现，白名单记录）。行号按逻辑行只标首行（3FUI `ShowLineNumbers` 语义）。
//!
//! 路由 id：`probe`；截图模式可用环境变量 `FFMPEGFREEUI_RS_PROBE_FILE` 指定样本。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui;

use ffmpegfreeui_rs_core::probe::commands::media_info_args;
use ffmpegfreeui_rs_core::probe::{parse_media_info_json, MediaInfo};
use ffmpegfreeui_rs_platform::ffmpeg::resolve as resolve_ffmpeg;
use ffmpegfreeui_rs_platform::process::{LineEvent, ProcessRunner, SpawnSpec, SystemProcessRunner};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 媒体信息按钮文案（语义对齐 3FUI `MB_打开文件.Text`；跨平台改写：ffprobe 不带 `.exe`）。
const OPEN_FILE_BUTTON_TEXT: &str =
    "调用 ffprobe 直接展示输出信息，可以把文件直接拖到下方区域；此功能不兼容转译模式！";

/// 3FUI `Form_v6_媒体信息` ClientSize 883×645 / `ModernTextBox1` 843×563。
const PAGE_MAX_WIDTH: f32 = 883.0;
/// 输出区最小高度（窗口极矮时兜底；正常窗口下输出区吃满按钮下方剩余高度）。
const OUTPUT_HEIGHT_MIN: f32 = 200.0;

/// 输出区高度（页面不再套外层滚动，输出区作为唯一滚动容器占满剩余高度）。
fn output_area_height(available_height: f32) -> f32 {
    (available_height - 2.0).max(OUTPUT_HEIGHT_MIN)
}

/// 一次成功解析的结果（原始输出 + 解析后的结构，用于完成通知）。
#[derive(Debug, Clone)]
struct ProbeOutcome {
    path: PathBuf,
    raw: String,
    media: MediaInfo,
    ffprobe_path: PathBuf,
    elapsed: Duration,
}

/// 后台线程结果槽：`None` = 运行中，`Some` = 完成(Ok/Err)。
type WorkerSlot = Arc<Mutex<Option<Result<ProbeOutcome, String>>>>;

/// 逐行输出缓冲（后台线程写、UI 每帧读；与 3FUI `ModernTextBox1.AppendLine` 等价）。
type LiveLines = Arc<Mutex<Vec<String>>>;

/// 页面状态。
#[derive(Default)]
struct ProbePageState {
    /// 后台任务槽（运行中非空）。
    worker: Option<WorkerSlot>,
    /// 后台任务开始时间（用于“正在解析”提示）。
    worker_started: Option<Instant>,
    /// 最近一次成功结果。
    result: Option<ProbeOutcome>,
    /// 最近一次错误。
    error: Option<String>,
    /// 已自动加载过的路径（避免重复触发）。
    auto_loaded: Option<PathBuf>,
    /// 流式输出行（3FUI 逐行追加；完成后保留最终内容）。
    live: Option<LiveLines>,
}

fn page_state() -> MutexGuard<'static, ProbePageState> {
    static STATE: OnceLock<Mutex<ProbePageState>> = OnceLock::new();
    let mutex = STATE.get_or_init(|| Mutex::new(ProbePageState::default()));
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 行号文本（3FUI `ShowLineNumbers = True`；从 1 起）。
fn line_number_text(index: usize) -> String {
    format!("{:>4}", index + 1)
}

/// 探测页路径输入：会话级路径设置（合并 `--ffmpeg/--ffprobe/--data-dir` 设置）+
/// 启动时已按会话设置解析出的缓存路径(`AppState::ffmpeg_paths`)。
fn probe_path_inputs(
    state: &AppState,
) -> (
    ffmpegfreeui_rs_core::settings::PathSettings,
    Option<ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths>,
) {
    (state.session_paths(), state.ffmpeg_paths.clone())
}

/// 页面入口：渲染 ffprobe 媒体信息页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = theme::current(ui.ctx());
    // 截图模式：用环境变量指定样本文件，首帧自动开始解析（截图前有 2.5s 稳定期）。
    let auto_path = if state.screenshot.is_some() {
        std::env::var_os("FFMPEGFREEUI_RS_PROBE_FILE").map(PathBuf::from)
    } else {
        None
    };
    let dropped_path: Option<PathBuf> = ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .first()
            .map(|file| file.path().to_path_buf())
    });

    let mut page = page_state();
    let mut requested_path: Option<PathBuf> = None;

    // 1) 拖放 / 截图自动加载（3FUI：文件拖到输出区即开始）。
    if let Some(candidate) = dropped_path {
        if candidate.is_file() {
            requested_path = Some(candidate);
        }
    } else if page.worker.is_none() {
        if let Some(candidate) = auto_path {
            if candidate.is_file() && page.auto_loaded.as_deref() != Some(candidate.as_path()) {
                page.auto_loaded = Some(candidate.clone());
                requested_path = Some(candidate);
            }
        }
    }

    // 2) 轮询后台结果。
    if let Some(worker) = page.worker.as_ref() {
        let finished = worker.lock().ok().and_then(|mut slot| slot.take());
        if let Some(result) = finished {
            page.worker = None;
            page.worker_started = None;
            match result {
                Ok(outcome) => {
                    state.info(format!(
                        "ffprobe 解析完成：{}（{} 条流 / {} 个章节，耗时 {:.0}ms；ffprobe：{}）",
                        outcome.path.display(),
                        outcome.media.streams.len(),
                        outcome.media.chapters.len(),
                        outcome.elapsed.as_secs_f64() * 1000.0,
                        outcome.ffprobe_path.display()
                    ));
                    page.error = None;
                    // 用完整 stdout 覆盖流式缓冲（确保与最终内容一致）。
                    if let Some(live) = &page.live {
                        if let Ok(mut lines) = live.lock() {
                            *lines = outcome.raw.lines().map(str::to_owned).collect();
                        }
                    }
                    page.result = Some(outcome);
                }
                Err(message) => {
                    state.error(format!("ffprobe 解析失败：{message}"));
                    if let Some(live) = &page.live {
                        if let Ok(mut lines) = live.lock() {
                            lines.push(format!("[错误] {message}"));
                        }
                    }
                    page.error = Some(message);
                }
            }
        }
    }
    let running = page.worker.is_some();
    if running {
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }

    let lines: Vec<String> = page
        .live
        .as_ref()
        .and_then(|live| live.lock().ok().map(|lines| lines.clone()))
        .unwrap_or_default();
    let error = page.error.clone();
    let mut pick_file = false;

    // 页面本身不再套外层滚动（原 `page_scroll` + 内层 `ScrollArea` 双滚动已移除），
    // 只有输出文本区是滚动容器；窗口高度变化时输出区随之伸缩。
    ui.set_max_width(ui.available_width().min(PAGE_MAX_WIDTH));
    // 3FUI `MB_打开文件`：整宽按钮，文案逐字。
    let button_width = ui.available_width();
    let button = ui.add_sized(
        egui::vec2(button_width, 32.0),
        egui::Button::new(
            egui::RichText::new(OPEN_FILE_BUTTON_TEXT)
                .size(theme.font_body)
                .color(theme.button_text),
        )
        .fill(theme.button_bg)
        .stroke(egui::Stroke::new(1.0, theme.button_border))
        .corner_radius(egui::CornerRadius::same(10)),
    );
    if button.clicked() {
        pick_file = true;
    }
    ui.add_space(10.0);

    // 输出区(3FUI `ModernTextBox1` Dock Fill)作为唯一滚动容器吃满按钮下方剩余高度。
    let output_height = output_area_height(ui.available_height());
    let _ = output_box(ui, &lines, output_height, running, error.as_deref(), &theme);

    // 3) 文件选择（系统原生对话框；与 3FUI `OpenFileDialog` 等价）。
    if pick_file {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter(
                "媒体文件",
                &[
                    "mp4", "mkv", "mov", "avi", "flv", "webm", "ts", "m4a", "mp3", "flac", "wav",
                    "aac", "opus", "ogg", "srt", "ass",
                ],
            )
            .add_filter("所有文件", &["*"])
            .pick_file()
        {
            requested_path = Some(path);
        }
    }

    if let Some(path) = requested_path {
        let (path_settings, cached_paths) = probe_path_inputs(state);
        start_analysis(&mut page, path, path_settings, cached_paths);
    }
}

/// 3FUI `ModernTextBox1` 等价输出区：单块只读文本 + 行号 + 内部滚动 + 右键复制。
fn output_box(
    ui: &mut egui::Ui,
    lines: &[String],
    height: f32,
    running: bool,
    error: Option<&str>,
    theme: &theme::Theme,
) -> egui::Response {
    let width = ui.available_width();
    let frame = egui::Frame::NONE
        .fill(theme.input_bg)
        .stroke(egui::Stroke::new(
            1.0,
            if running {
                theme.input_border_focus
            } else {
                theme.input_border
            },
        ))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(15, 10));
    let inner_width = (width - 30.0).max(80.0);
    let inner_height = (height - 20.0).max(120.0);
    let response = frame
        .show(ui, |ui| {
            // 用显式分配的子 Ui 固定输出区大小（3FUI Dock=Fill 在默认 883×645 窗口下即
            // 843×563；本页保持 Designer 默认尺寸，窗口更高时下方留空，见报告差异表）。
            ui.allocate_ui_with_layout(
                egui::vec2(inner_width, inner_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(inner_width);
                    egui::ScrollArea::vertical()
                        .id_salt("probe-output-scroll")
                        .auto_shrink([false, false])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            if lines.is_empty() {
                                ui.add_space(4.0);
                                let hint = if running {
                                    "正在解析…"
                                } else if error.is_some() {
                                    "解析失败：见上方通知；可重新选择文件。"
                                } else {
                                    "把文件直接拖到下方区域，或点击上方按钮打开文件；\
                                     ffprobe 的原始输出会逐行显示在这里。"
                                };
                                widgets::wrapped_label(
                                    ui,
                                    hint,
                                    theme.placeholder,
                                    theme.font_small,
                                );
                            } else {
                                // 3FUI `ModernTextBox1`（多行、可选择、Ctrl+C 复制）：
                                // 整块文本用单个可选 Label 承载，选择可跨行；JSON 着色与行号
                                // 在同一个 LayoutJob 内（长行换行后不重复行号，只标逻辑行首）。
                                let job = output_layout_job(lines, theme);
                                ui.add(egui::Label::new(job).selectable(true));
                            }
                            if running {
                                ui.horizontal(|ui| {
                                    crate::widgets::spinner(ui);
                                    ui.label(
                                        egui::RichText::new("正在解析…")
                                            .size(theme.font_small)
                                            .color(theme.accent),
                                    );
                                });
                            }
                        });
                },
            );
        })
        .response;
    response.context_menu(|ui| {
        if ui.button("复制全部").clicked() {
            ui.ctx().copy_text(lines.join("\n"));
            ui.close();
        }
    });
    response.on_hover_text("ffprobe 原始输出；可选择文本并按 Ctrl+C 复制，右键可复制全部")
}

/// 把逐行输出拼成一个 `LayoutJob`：每逻辑行 `行号 + 两个空格 + JSON 着色文本`。
///
/// 只给逻辑行首加行号；egui 自动换行后的续行不再重复行号（3FUI `ShowLineNumbers` 语义）。
fn output_layout_job(lines: &[String], theme: &theme::Theme) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::monospace(theme.font_mono);
    for (index, line) in lines.iter().enumerate() {
        job.append(
            &format!("{}  ", line_number_text(index)),
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: theme.line_number,
                ..Default::default()
            },
        );
        append_json_highlighted(&mut job, line, theme);
        job.append(
            "\n",
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: theme.text,
                ..Default::default()
            },
        );
    }
    job
}

/// 启动后台 ffprobe 线程（清空上一轮输出与错误）。
fn start_analysis(
    page: &mut ProbePageState,
    path: PathBuf,
    path_settings: ffmpegfreeui_rs_core::settings::PathSettings,
    cached_paths: Option<ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths>,
) {
    let slot: WorkerSlot = Arc::new(Mutex::new(None));
    let live: LiveLines = Arc::new(Mutex::new(Vec::new()));
    let thread_slot = Arc::clone(&slot);
    let thread_live = Arc::clone(&live);
    page.worker = Some(slot);
    page.worker_started = Some(Instant::now());
    page.result = None;
    page.error = None;
    page.live = Some(live);
    let task_path = path.clone();
    let spawned = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-ffprobe-page".to_string())
        .spawn(move || {
            let started = Instant::now();
            let result = run_ffprobe(
                task_path.clone(),
                path_settings,
                cached_paths,
                Arc::clone(&thread_live),
            )
            .map(|(raw, media, ffprobe_path)| ProbeOutcome {
                path: task_path,
                raw,
                media,
                ffprobe_path,
                elapsed: started.elapsed(),
            });
            if let Ok(mut slot) = thread_slot.lock() {
                *slot = Some(result);
            }
        });
    if spawned.is_err() {
        page.worker = None;
        page.worker_started = None;
        page.error = Some("无法创建后台解析线程（请重试）".to_string());
    }
}

/// 选择 ffprobe：优先使用启动时按会话设置解析出的缓存路径；
/// 缓存缺失时按会话路径设置（含 `--ffprobe` 覆盖）重新解析。
fn select_ffprobe(
    cached_paths: Option<&ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths>,
    path_settings: &ffmpegfreeui_rs_core::settings::PathSettings,
) -> Result<PathBuf, String> {
    if let Some(paths) = cached_paths {
        return Ok(paths.ffprobe.clone());
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    resolve_ffmpeg(path_settings, &exe_dir)
        .map(|paths| paths.ffprobe)
        .map_err(|error| format!("未找到 ffprobe：{error}"))
}

/// 后台执行 ffprobe：逐行推入 `live`，返回 （原始输出, MediaInfo, ffprobe 路径）。
fn run_ffprobe(
    path: PathBuf,
    path_settings: ffmpegfreeui_rs_core::settings::PathSettings,
    cached_paths: Option<ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths>,
    live: LiveLines,
) -> Result<(String, MediaInfo, PathBuf), String> {
    let ffprobe = select_ffprobe(cached_paths.as_ref(), &path_settings)?;
    let runner = SystemProcessRunner;
    let spec = SpawnSpec {
        program: ffprobe.clone(),
        argv: media_info_args(&path),
        cwd: None,
        extra_redirect_progress: false,
    };
    let mut child = runner
        .spawn(spec)
        .map_err(|error| format!("启动 ffprobe 失败：{error}"))?;

    let push_line = |live: &LiveLines, text: &str| {
        if let Ok(mut lines) = live.lock() {
            lines.push(text.to_owned());
        }
    };

    let mut raw = String::new();
    let mut stderr = String::new();
    loop {
        match child
            .stdout_lines()
            .recv_timeout(Duration::from_millis(100))
        {
            Ok(LineEvent::Line(text)) | Ok(LineEvent::Truncated { text, .. }) => {
                push_line(&live, &text);
                raw.push_str(&text);
                raw.push('\n');
            }
            Ok(LineEvent::Error(message)) => {
                return Err(format!("读取 ffprobe 输出失败：{message}"));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    while let Ok(event) = child.stdout_lines().try_recv() {
                        if let LineEvent::Line(text) | LineEvent::Truncated { text, .. } = event {
                            push_line(&live, &text);
                            raw.push_str(&text);
                            raw.push('\n');
                        }
                    }
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    while let Ok(event) = child.stderr_events().try_recv() {
        if let LineEvent::Line(text) | LineEvent::Truncated { text, .. } = event {
            push_line(&live, &text);
            stderr.push_str(&text);
            stderr.push('\n');
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("等待 ffprobe 失败：{error}"))?;
    if !status.success() {
        let message = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("ffprobe 退出码非 0");
        return Err(message.trim().to_string());
    }
    let media = parse_media_info_json(&raw).map_err(|error| error.to_string())?;
    Ok((raw, media, ffprobe))
}

/// JSON 行语法高亮（键/字符串值/数字/布尔/标点分色；单行测试用）。
#[cfg(test)]
fn json_highlight_job(line: &str, theme: &theme::Theme) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    append_json_highlighted(&mut job, line, theme);
    job
}

/// 把一行 JSON 的着色片段追加到已有 `LayoutJob`（供单行测试与整块输出复用）。
fn append_json_highlighted(job: &mut egui::text::LayoutJob, line: &str, theme: &theme::Theme) {
    let font = egui::FontId::monospace(theme.font_mono);
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' {
            let start = index;
            index += 1;
            while index < chars.len() {
                if chars[index] == '\\' {
                    index += 2;
                    continue;
                }
                if chars[index] == '"' {
                    index += 1;
                    break;
                }
                index += 1;
            }
            let token: String = chars[start..index.min(chars.len())].iter().collect();
            // 判断是否为键：字符串后跳过空白遇到 ':'。
            let mut lookahead = index;
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            let is_key = lookahead < chars.len() && chars[lookahead] == ':';
            job.append(
                &token,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: if is_key {
                        theme.completed
                    } else {
                        theme.success
                    },
                    ..Default::default()
                },
            );
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '-' && index + 1 < chars.len() && chars[index + 1].is_ascii_digit())
        {
            let start = index;
            while index < chars.len()
                && (chars[index].is_ascii_digit()
                    || matches!(chars[index], '.' | '-' | '+' | 'e' | 'E'))
            {
                index += 1;
            }
            let token: String = chars[start..index].iter().collect();
            job.append(
                &token,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: theme.warning,
                    ..Default::default()
                },
            );
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = index;
            while index < chars.len() && chars[index].is_ascii_alphabetic() {
                index += 1;
            }
            let word: String = chars[start..index].iter().collect();
            let color = match word.as_str() {
                "true" | "false" | "null" => theme.paused,
                _ => theme.text,
            };
            job.append(
                &word,
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color,
                    ..Default::default()
                },
            );
            continue;
        }
        let mut text = String::new();
        text.push(ch);
        job.append(
            &text,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: theme.text_secondary,
                ..Default::default()
            },
        );
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_raw() -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/probe_media_info.json");
        std::fs::read_to_string(&path).expect("读取 probe_media_info.json 失败")
    }

    #[test]
    fn output_area_fills_remaining_height() {
        // 页面只有输出区一个滚动容器；输出区高度吃满按钮下方剩余空间，
        // 不再固定 Designer 的 563 高，也不依赖外层页面滚动。
        assert_eq!(output_area_height(120.0), OUTPUT_HEIGHT_MIN);
        assert_eq!(output_area_height(300.0), 298.0);
        assert!(output_area_height(900.0) > 800.0);
    }

    #[test]
    fn line_numbers_start_at_one_and_are_padded() {
        assert_eq!(line_number_text(0), "   1");
        assert_eq!(line_number_text(9), "  10");
        assert_eq!(line_number_text(999), "1000");
    }

    #[test]
    fn media_info_args_keep_original_ffprobe_call() {
        // 3FUI 媒体信息页的调用逻辑保留：仍以 JSON 模式调用 ffprobe（结构化解析依赖它）。
        let args = media_info_args(Path::new("/tmp/sample.mkv"));
        assert!(args.iter().any(|arg| arg == "-show_format"));
        assert!(args.iter().any(|arg| arg == "-show_streams"));
        assert!(args.iter().any(|arg| arg == "-show_chapters"));
        assert!(args.iter().any(|arg| arg == "json"));
    }

    #[test]
    fn json_highlight_colors_keys_values_and_numbers() {
        let theme = theme::Theme::dark();
        let job = json_highlight_job("    \"codec_name\": \"av1\",", &theme);
        assert!(job.sections.len() >= 3, "应有键/值/标点多个着色段");
        assert!(job
            .sections
            .iter()
            .any(|section| section.format.color == theme.completed));
        assert!(job
            .sections
            .iter()
            .any(|section| section.format.color == theme.success));
        let job = json_highlight_job("  \"duration\": \"3.023000\",", &theme);
        assert!(job
            .sections
            .iter()
            .any(|section| section.format.color == theme.success));
        let empty = json_highlight_job("", &theme);
        assert!(empty.sections.is_empty());
    }

    #[test]
    fn output_layout_has_line_number_only_at_logical_line_start() {
        let theme = theme::Theme::dark();
        let long = "x".repeat(4000);
        let job = output_layout_job(&[long.clone(), "second".to_owned()], &theme);
        assert!(
            job.text.starts_with("   1  "),
            "首行应有行号：{:?}",
            &job.text[..20]
        );
        assert!(job.text.contains("\n   2  second\n"), "第二逻辑行应有行号");
        assert_eq!(
            job.text.matches("   1  ").count(),
            1,
            "长行换行后不得重复行号"
        );
    }

    #[test]
    fn output_text_supports_selection_and_copy() {
        // 3FUI `ModernTextBox`(LakeUI ModernTextBox.vb:1540-1544)支持选择 + Ctrl+C；
        // 回归：不能退回「只能右键复制全部」的不可选标签。
        let theme = theme::Theme::dark();
        let lines: Vec<String> = vec![
            "{".to_owned(),
            "  \"streams\": [{".to_owned(),
            "    \"codec_name\": \"av1\"".to_owned(),
            "  }]".to_owned(),
            "}".to_owned(),
        ];
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0));
        let run = |events: Vec<egui::Event>, time: f64| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = output_box(ui, &lines, 563.0, false, None, &theme);
            });
            output.textures_delta.clear();
            output
        };
        // 首帧建立控件矩形；随后在输出区拖选，再发 Copy。
        let _ = run(Vec::new(), 0.0);
        let start = egui::pos2(30.0, 20.0);
        let end = egui::pos2(420.0, 100.0);
        let _ = run(
            vec![
                egui::Event::PointerMoved(start),
                egui::Event::PointerButton {
                    pos: start,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            0.1,
        );
        let _ = run(
            vec![
                egui::Event::PointerMoved(end),
                egui::Event::PointerButton {
                    pos: end,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            0.2,
        );
        let output = run(vec![egui::Event::Copy], 0.3);
        let copied = output
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            });
        let copied = copied.expect("拖选后 Ctrl+C 应产生 CopyText 命令");
        assert!(
            !copied.trim().is_empty() && copied.contains("streams"),
            "CopyText 应包含选中的 ffprobe 输出：{copied:?}"
        );
    }

    /// 3FUI 结构断言：整宽说明按钮 + 单块输出区；不再有路径框/Tab/结构化树。
    #[test]
    fn render_matches_3fui_single_output_structure() {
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

        let root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-probe-test-{}", std::process::id()));
        let mut state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        // 空态：按钮文案 + 拖放提示，不应出现旧结构。
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input.clone(), |ui| {
            render(&mut state, ui, &cmd_tx);
        });
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(
            texts.iter().any(|text| text == OPEN_FILE_BUTTON_TEXT),
            "应渲染媒体信息整宽按钮文案：{texts:#?}"
        );
        // t8：跨平台措辞——Linux 不写 ffprobe.exe；文案语义不变。
        assert!(OPEN_FILE_BUTTON_TEXT.contains("ffprobe"));
        assert!(!OPEN_FILE_BUTTON_TEXT.contains(".exe"));
        assert!(OPEN_FILE_BUTTON_TEXT.contains("不兼容转译模式"));
        for old in [
            "结构化视图",
            "原始输出（JSON + 高亮）",
            "选择媒体文件",
            "解析",
            "清空",
            "使用说明",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(old)),
                "旧结构控件「{old}」应已移除：{texts:#?}"
            );
        }

        // 有结果：原始输出逐行显示（含行号 1）且不再有结构树字段分组。
        let raw = fixture_raw();
        let media = parse_media_info_json(&raw).expect("fixture 可解析");
        {
            let mut page = page_state();
            page.result = Some(ProbeOutcome {
                path: PathBuf::from("/tmp/sample.mkv"),
                raw: raw.clone(),
                media,
                ffprobe_path: PathBuf::from("/usr/bin/ffprobe"),
                elapsed: Duration::from_millis(12),
            });
            page.live = Some(Arc::new(Mutex::new(
                raw.lines().map(str::to_owned).collect(),
            )));
            page.error = None;
        }
        let mut output = ctx.run_ui(input, |ui| {
            render(&mut state, ui, &cmd_tx);
        });
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("   1  {") && text.contains("\n   2  ")),
            "应显示行号 1/2（行号与 JSON 同一可选文本块）：{texts:#?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("\"codec_long_name\"")),
            "应显示 ffprobe 原始 JSON 输出：{texts:#?}"
        );
        for old in [
            "容器格式",
            "视频流（",
            "章节（",
            "复制结构化摘要",
            "复制 ffprobe 命令",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(old)),
                "结构化树/摘要控件「{old}」应已移除：{texts:#?}"
            );
        }

        // 清理静态状态，避免影响其他测试。
        let mut page = page_state();
        page.result = None;
        page.live = None;
        page.error = None;
    }

    #[test]
    fn probe_path_inputs_use_session_overrides() {
        use crate::state::FfmpegPathOverrides;
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-probe-session-test-{}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.settings.paths.ffprobe = "/settings/ffprobe".to_owned();

        // 未覆盖：保持设置值。
        let (paths, cached) = probe_path_inputs(&state);
        assert_eq!(paths.ffprobe, "/settings/ffprobe");
        assert!(cached.is_none());

        // `--ffprobe` 会话覆盖生效（不写回设置）。
        state.ffmpeg_path_overrides =
            FfmpegPathOverrides::new(None, Some(PathBuf::from("/cli/ffprobe")), None);
        let (paths, _) = probe_path_inputs(&state);
        assert_eq!(paths.ffprobe, "/cli/ffprobe");
        assert_eq!(state.settings.paths.ffprobe, "/settings/ffprobe");

        // 清空覆盖后回到设置值（未覆盖行为不变）。
        state.ffmpeg_path_overrides = FfmpegPathOverrides::default();
        assert_eq!(probe_path_inputs(&state).0.ffprobe, "/settings/ffprobe");
    }

    #[test]
    fn select_ffprobe_prefers_cached_session_paths() {
        use ffmpegfreeui_rs_core::settings::PathSettings;
        use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

        let cached = FfmpegPaths {
            ffmpeg: PathBuf::from("/cached/ffmpeg"),
            ffprobe: PathBuf::from("/cached/ffprobe"),
            ffplay: None,
        };
        assert_eq!(
            select_ffprobe(Some(&cached), &PathSettings::default()).expect("应选缓存路径"),
            PathBuf::from("/cached/ffprobe")
        );
    }

    #[cfg(unix)]
    #[test]
    fn select_ffprobe_resolves_session_settings_when_cache_missing() {
        use std::os::unix::fs::PermissionsExt;

        use ffmpegfreeui_rs_core::settings::PathSettings;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-probe-path-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        for name in ["ffmpeg", "ffprobe"] {
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("写入测试脚本失败");
            let mut permissions = std::fs::metadata(&path).expect("脚本元数据").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).expect("设置可执行位失败");
        }
        let settings = PathSettings {
            ffmpeg: dir.join("ffmpeg").display().to_string(),
            ffprobe: dir.join("ffprobe").display().to_string(),
            ..PathSettings::default()
        };
        let selected = select_ffprobe(None, &settings).expect("应按会话设置解析 ffprobe");
        assert_eq!(selected, PathBuf::from(&settings.ffprobe));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
