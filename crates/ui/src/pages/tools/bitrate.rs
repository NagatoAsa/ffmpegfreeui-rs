//! 比特率可视化页（对齐 3FUI `Form_v6_集成工具_比特率可视化`）。
//!
//! 页面：文件列表（7 列：文件/选择流/时长/总帧数/平均码率/最低码率/最高码率）、
//! 精度/查看类型、开始分析/停止分析、多文件叠加折线图（滚轮缩放、拖动平移、
//! 悬浮提示、双击重置）。ffprobe 包分析与逐文件状态由 [`ToolsHost`] 后台执行。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui;
use ffmpegfreeui_rs_core::tools::bitrate::{BitrateAnalysis, BitratePrecision, BitrateView};

use crate::pages::tools::{enum_combo, host, nice_bounds, status_line, take_dropped_paths};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 图表 8 色（深/浅由 `Theme::chart_series` 提供，禁止页面硬编码）。
fn series_color(theme: &theme::Theme, index: usize) -> egui::Color32 {
    theme.chart_series()[index % 8]
}

/// 单个文件的分析状态（3FUI `文件数据.状态`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BitrateFileStatus {
    /// 等待读取流。
    #[default]
    Waiting,
    /// 正在读取流/分析。
    Reading,
    /// 未分析/无数据。
    Ready,
    /// 已完成。
    Done,
    /// 已停止。
    Stopped,
    /// 失败。
    Failed,
}

impl BitrateFileStatus {
    /// 表格状态文本。
    pub fn label(self) -> &'static str {
        match self {
            Self::Waiting => "等待读取流",
            Self::Reading => "分析中",
            Self::Ready => "未分析",
            Self::Done => "已完成",
            Self::Stopped => "已停止",
            Self::Failed => "分析失败",
        }
    }
}

/// 一个文件的运行快照。
#[derive(Debug, Clone, Default)]
pub struct BitrateFileSnapshot {
    /// 文件路径。
    pub path: String,
    /// 状态。
    pub status: BitrateFileStatus,
    /// 参与分析的流（3FUI 选择符文本，如 `v:0, a:0`）。
    pub selected: String,
    /// 文件内全部可选流（选择符文本）。
    pub available: String,
    /// 媒体时长（秒）。
    pub duration: f64,
    /// 分析结果。
    pub analysis: Option<BitrateAnalysis>,
    /// 错误信息。
    pub error: String,
}

/// 一次比特率分析运行的共享快照。
#[derive(Debug, Clone)]
pub struct BitrateRunSnapshot {
    /// 是否正在运行。
    pub running: bool,
    /// 是否已结束。
    pub finished: bool,
    /// 是否被用户停止。
    pub cancelled: bool,
    /// 精度。
    pub precision: BitratePrecision,
    /// 查看类型。
    pub view: BitrateView,
    /// 逐文件状态（顺序与页面文件列表一致）。
    pub files: Vec<BitrateFileSnapshot>,
}

impl Default for BitrateRunSnapshot {
    fn default() -> Self {
        Self {
            running: false,
            finished: false,
            cancelled: false,
            precision: BitratePrecision::PerSecond,
            view: BitrateView::Both,
            files: Vec::new(),
        }
    }
}

/// app 宿主后台分析线程与 UI 之间的共享状态。
#[derive(Debug, Default)]
pub struct BitrateRunState {
    snapshot: Mutex<BitrateRunSnapshot>,
    cancel: AtomicBool,
}

impl BitrateRunState {
    /// 新状态。
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 读取快照。
    pub fn snapshot(&self) -> BitrateRunSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 是否请求停止。
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 请求停止。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 开始一轮分析（重置逐文件状态）。
    pub fn begin(
        &self,
        requests: &[BitrateRequestFile],
        precision: BitratePrecision,
        view: BitrateView,
    ) {
        self.cancel.store(false, Ordering::SeqCst);
        let files = requests
            .iter()
            .map(|request| BitrateFileSnapshot {
                path: request.path.to_string_lossy().into_owned(),
                status: BitrateFileStatus::Waiting,
                selected: request.selection.clone(),
                ..BitrateFileSnapshot::default()
            })
            .collect();
        if let Ok(mut snapshot) = self.snapshot.lock() {
            *snapshot = BitrateRunSnapshot {
                running: true,
                finished: false,
                cancelled: false,
                precision,
                view,
                files,
            };
        }
    }

    /// 更新单个文件。
    pub fn update_file(&self, index: usize, update: impl FnOnce(&mut BitrateFileSnapshot)) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            if let Some(file) = snapshot.files.get_mut(index) {
                update(file);
            }
        }
    }

    /// 标记读取流。
    pub fn begin_file(&self, index: usize) {
        self.update_file(index, |file| {
            file.status = BitrateFileStatus::Reading;
            file.error.clear();
        });
    }

    /// 写入可用流/实际选择/时长。
    pub fn set_streams(&self, index: usize, selected: String, available: String, duration: f64) {
        self.update_file(index, |file| {
            file.selected = selected;
            file.available = available;
            file.duration = duration;
        });
    }

    /// 写入分析结果。
    pub fn set_result(&self, index: usize, analysis: BitrateAnalysis) {
        self.update_file(index, |file| {
            file.duration = analysis.duration;
            file.status = BitrateFileStatus::Done;
            file.analysis = Some(analysis);
            file.error.clear();
        });
    }

    /// 写入错误/停止状态。
    pub fn set_error(&self, index: usize, status: BitrateFileStatus, error: impl Into<String>) {
        let error = error.into();
        self.update_file(index, |file| {
            file.status = status;
            file.error = error;
        });
    }

    /// 结束一轮。
    pub fn finish(&self, cancelled: bool) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.running = false;
            snapshot.finished = true;
            snapshot.cancelled = cancelled;
        }
    }

    /// 线程启动失败：整轮标记失败。
    pub fn fail_all(&self, message: &str) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.running = false;
            snapshot.finished = true;
            for file in &mut snapshot.files {
                if matches!(
                    file.status,
                    BitrateFileStatus::Waiting | BitrateFileStatus::Reading
                ) {
                    file.status = BitrateFileStatus::Failed;
                    file.error = message.to_owned();
                }
            }
        }
    }

    /// 清除全部结果（保留文件列表）。
    pub fn clear_results(&self) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            for file in &mut snapshot.files {
                file.status = BitrateFileStatus::Ready;
                file.analysis = None;
                file.error.clear();
                file.duration = 0.0;
            }
            snapshot.running = false;
            snapshot.finished = false;
            snapshot.cancelled = false;
        }
    }
}

/// 宿主分析请求：文件 + 选择符文本（空 = 3FUI 默认第一条视频+音频）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitrateRequestFile {
    /// 文件路径。
    pub path: PathBuf,
    /// 选择符文本（`v:0, a:0`）。
    pub selection: String,
}

/// 单个文件（页面编辑状态）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BitrateFileUi {
    /// 文件路径。
    pub path: String,
    /// 选择流文本（空 = 默认）。
    pub selection: String,
}

/// 比特率页状态。
#[derive(Debug, Clone)]
pub struct BitratePageState {
    /// 文件列表（支持多文件对比）。
    pub files: Vec<BitrateFileUi>,
    /// 精度。
    pub precision: BitratePrecision,
    /// 查看类型。
    pub view: BitrateView,
    /// 状态文本。
    pub status: String,
    /// 图表缩放倍数（1=全貌）。
    pub chart_zoom: f32,
    /// 图表横向偏移比例（0=从 0 开始）。
    pub chart_offset: f32,
}

impl Default for BitratePageState {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            precision: BitratePrecision::PerSecond,
            view: BitrateView::Both,
            status: String::new(),
            chart_zoom: 1.0,
            chart_offset: 0.0,
        }
    }
}

impl BitratePageState {
    /// 添加文件（去重，保留顺序）。
    pub fn add_files(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let mut added = 0;
        for path in paths {
            let text = path.to_string_lossy().into_owned();
            if text.is_empty() || self.files.iter().any(|file| file.path == text) {
                continue;
            }
            self.files.push(BitrateFileUi {
                path: text,
                selection: String::new(),
            });
            added += 1;
        }
        added
    }

    /// 宿主分析请求（过滤空路径）。
    pub fn requests(&self) -> Vec<BitrateRequestFile> {
        self.files
            .iter()
            .filter(|file| !file.path.trim().is_empty())
            .map(|file| BitrateRequestFile {
                path: PathBuf::from(file.path.trim()),
                selection: file.selection.trim().to_owned(),
            })
            .collect()
    }
}

/// 查看类型与精度的兼容校验：仅音频视图必须按秒聚合。
pub fn validate_view(precision: BitratePrecision, view: BitrateView) -> Result<(), String> {
    if view == BitrateView::AudioOnly && precision != BitratePrecision::PerSecond {
        return Err("「仅音频」视图只能使用「每秒」精度（音频无帧/关键帧概念）".to_owned());
    }
    Ok(())
}

/// 图表坐标：每帧 x=帧序号；每秒/每关键帧 x=时间戳；y=区间总码量（kbit）。
pub fn chart_point(
    precision: BitratePrecision,
    point_index: usize,
    analysis: &BitrateAnalysis,
) -> Option<(f64, f64)> {
    let point = analysis.points.get(point_index)?;
    match precision {
        BitratePrecision::PerFrame => Some((point_index as f64, point.kilobits)),
        _ => Some((point.time, point.kilobits)),
    }
}

/// 某分析在精度下的图表序列。
pub fn chart_series(precision: BitratePrecision, analysis: &BitrateAnalysis) -> Vec<(f64, f64)> {
    (0..analysis.points.len())
        .filter_map(|index| chart_point(precision, index, analysis))
        .collect()
}

/// x 轴标题（3FUI `刷新呈现`）。
pub fn x_axis_title(precision: BitratePrecision) -> &'static str {
    match precision {
        BitratePrecision::PerFrame => "帧序号",
        _ => "时间戳",
    }
}

/// y 轴标题（3FUI `刷新呈现`）。
pub fn y_axis_title(precision: BitratePrecision) -> &'static str {
    match precision {
        BitratePrecision::PerSecond => "码率（kbit/s）",
        _ => "区间总码量（kbit）",
    }
}

/// 帧数千位分隔（3FUI `格式化帧数` 意图：如 1,234,567）。
pub fn format_frames(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    let mut result = String::with_capacity(len + len / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (len - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(ch);
    }
    result
}

/// 码率文本（3FUI `格式化码率`：`0.### kbps`）。
pub fn format_kbps(value: f64) -> String {
    if value.is_finite() {
        format!("{value:.3} kbps")
    } else {
        "—".to_owned()
    }
}

/// 时间戳（3FUI `格式化时间戳`：`HH:MM:SS.mmm`）。
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "未知".to_owned();
    }
    let total_ms = (seconds * 1000.0).round() as u64;
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms / 60_000) % 60;
    let secs = (total_ms / 1000) % 60;
    let millis = total_ms % 1000;
    format!("{hours:02}:{minutes:02}:{secs:02}.{millis:03}")
}

/// 文件总帧数（参与流视频包数之和；与 3FUI `结果.帧数` 口径一致）。
pub fn total_frames(analysis: &BitrateAnalysis) -> u64 {
    analysis.points.iter().map(|point| point.video_frames).sum()
}

/// 渲染比特率页。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut BitratePageState) {
    let _ = app;
    let theme = theme::current(ui.ctx());

    // 拖放文件/目录（Wayland 部分合成器不提供跨应用拖放，可用路径框）。
    let dropped = take_dropped_paths(ui);
    if !dropped.is_empty() {
        let added = page.add_files(dropped);
        page.status = format!("已拖入 {added} 个文件");
    }

    let run_state = host().and_then(|host| host.bitrate_run_state());
    let snapshot = run_state.as_ref().map(|state| state.snapshot());
    let running = snapshot.as_ref().is_some_and(|snapshot| snapshot.running);

    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "文件");
        let mut remove = None;
        let mut move_up = None;
        let mut move_down = None;
        let file_count = page.files.len();
        for (index, file) in page.files.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("■")
                        .color(series_color(&theme, index))
                        .size(theme.font_small),
                );
                widgets::text_field(
                    ui,
                    ("bitrate-path", index),
                    &mut file.path,
                    "/videos/in.mkv",
                    420.0,
                );
                widgets::text_field(
                    ui,
                    ("bitrate-selection", index),
                    &mut file.selection,
                    "v:0, a:0",
                    120.0,
                );
                if ui
                    .add_enabled(index > 0, egui::Button::new("↑").small())
                    .on_hover_text("上移")
                    .clicked()
                {
                    move_up = Some(index);
                }
                if ui
                    .add_enabled(index + 1 < file_count, egui::Button::new("↓").small())
                    .on_hover_text("下移")
                    .clicked()
                {
                    move_down = Some(index);
                }
                if widgets::danger_button(ui, "移除").clicked() {
                    remove = Some(index);
                }
            });
        }
        if let Some(index) = move_up {
            if index > 0 && index < page.files.len() {
                page.files.swap(index - 1, index);
            }
        }
        if let Some(index) = move_down {
            if index + 1 < page.files.len() {
                page.files.swap(index, index + 1);
            }
        }
        if let Some(index) = remove {
            page.files.remove(index);
        }
        ui.horizontal(|ui| {
            if widgets::secondary_button(ui, "添加文件…").clicked() {
                if let Some(paths) = rfd::FileDialog::new()
                    .set_title("添加媒体文件")
                    .add_filter("所有文件", &["*"])
                    .pick_files()
                {
                    page.add_files(paths);
                }
            }
            if widgets::secondary_button(ui, "清空文件").clicked() {
                page.files.clear();
                if let Some(state) = &run_state {
                    state.clear_results();
                }
            }
            widgets::wrapped_label(
                ui,
                "列表可拖入文件或目录（目录展开为顶层文件）；双击图表区域重置缩放。",
                theme.text_weak,
                theme.font_small,
            );
        });
    });

    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "分析参数");
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("精度")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            ui.add_enabled_ui(!running, |ui| {
                enum_combo(
                    ui,
                    "bitrate-precision",
                    &mut page.precision,
                    &[
                        (BitratePrecision::PerFrame, "每帧"),
                        (BitratePrecision::PerSecond, "每秒"),
                        (BitratePrecision::PerKeyframe, "每关键帧"),
                    ],
                    160.0,
                );
            });
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new("查看")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            ui.add_enabled_ui(!running, |ui| {
                enum_combo(
                    ui,
                    "bitrate-view",
                    &mut page.view,
                    &[
                        (BitrateView::Both, "视频和音频"),
                        (BitrateView::VideoOnly, "仅视频"),
                        (BitrateView::AudioOnly, "仅音频"),
                    ],
                    170.0,
                );
            });
        });
        if let Err(error) = validate_view(page.precision, page.view) {
            widgets::wrapped_label(ui, error, theme.error, theme.font_small);
        }
        ui.horizontal(|ui| {
            if running {
                let current = snapshot
                    .as_ref()
                    .and_then(|snapshot| {
                        snapshot
                            .files
                            .iter()
                            .find(|file| file.status == BitrateFileStatus::Reading)
                            .map(|file| file.path.clone())
                    })
                    .unwrap_or_default();
                if widgets::danger_button(ui, "停止分析").clicked() {
                    if let Some(host) = host() {
                        host.cancel_bitrate_run();
                    }
                    page.status = "已请求停止分析".to_owned();
                }
                widgets::wrapped_label(
                    ui,
                    format!("正在分析：{current}"),
                    theme.text_secondary,
                    theme.font_small,
                );
            } else {
                if widgets::primary_button(ui, "开始分析").clicked() {
                    let requests = page.requests();
                    if requests.is_empty() {
                        page.status = "请先添加媒体文件".to_owned();
                    } else if let Err(error) = validate_view(page.precision, page.view) {
                        page.status = error;
                    } else if let Some(host) = host() {
                        page.chart_zoom = 1.0;
                        page.chart_offset = 0.0;
                        match host.start_bitrate_run(requests, page.precision, page.view) {
                            Ok(()) => page.status = "开始分析".to_owned(),
                            Err(error) => page.status = format!("无法开始分析：{error}"),
                        }
                    } else {
                        page.status = "工具运行器不可用，无法运行 ffprobe 包分析".to_owned();
                    }
                }
                if widgets::secondary_button(ui, "清除统计").clicked() {
                    if let Some(state) = &run_state {
                        state.clear_results();
                    }
                    page.status = "已清除统计".to_owned();
                }
            }
        });
    });

    status_line(ui, theme, &page.status);

    // 7 列表格。
    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "分析列表");
        egui::Grid::new("bitrate-table")
            .striped(true)
            .min_col_width(70.0)
            .show(ui, |ui| {
                for header in [
                    "文件",
                    "选择流",
                    "时长",
                    "总帧数",
                    "平均码率",
                    "最低码率",
                    "最高码率",
                ] {
                    ui.label(
                        egui::RichText::new(header)
                            .size(theme.font_small)
                            .color(theme.text_secondary)
                            .strong(),
                    );
                }
                ui.end_row();

                if let Some(snapshot) = &snapshot {
                    for (index, file) in snapshot.files.iter().enumerate() {
                        let color = series_color(&theme, index);
                        ui.label(
                            egui::RichText::new(
                                std::path::Path::new(&file.path)
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| file.path.clone()),
                            )
                            .color(color)
                            .size(theme.font_small),
                        )
                        .on_hover_text(&file.path);
                        ui.horizontal(|ui| {
                            let mut selection = page
                                .files
                                .get(index)
                                .map(|file| file.selection.clone())
                                .unwrap_or_default();
                            if ui
                                .add_enabled(
                                    !running,
                                    egui::TextEdit::singleline(&mut selection)
                                        .desired_width(110.0)
                                        .hint_text("v:0, a:0"),
                                )
                                .on_hover_text(format!("可选流：{}", file.available))
                                .changed()
                            {
                                if let Some(target) = page.files.get_mut(index) {
                                    target.selection = selection;
                                }
                            }
                            if file.selected.is_empty() {
                                ui.label(
                                    egui::RichText::new("未选择")
                                        .size(theme.font_small)
                                        .color(theme.text_weak),
                                );
                            }
                        });
                        ui.label(format_duration(
                            file.analysis
                                .as_ref()
                                .map(|analysis| analysis.duration)
                                .unwrap_or(file.duration),
                        ));
                        ui.label(
                            file.analysis
                                .as_ref()
                                .map(|analysis| format_frames(total_frames(analysis)))
                                .unwrap_or_else(|| "—".to_owned()),
                        );
                        let (avg, min, max) = file
                            .analysis
                            .as_ref()
                            .map(|analysis| {
                                (
                                    format_kbps(analysis.avg_kbps),
                                    format_kbps(analysis.min_kbps),
                                    format_kbps(analysis.max_kbps),
                                )
                            })
                            .unwrap_or_else(|| ("—".to_owned(), "—".to_owned(), "—".to_owned()));
                        ui.label(avg);
                        ui.label(min);
                        ui.label(max);
                        ui.end_row();
                        if !file.error.is_empty() {
                            ui.label("");
                            widgets::wrapped_label(
                                ui,
                                file.error.clone(),
                                theme.error,
                                theme.font_small,
                            );
                            for _ in 0..5 {
                                ui.label("");
                            }
                            ui.end_row();
                        }
                    }
                } else {
                    for (index, file) in page.files.iter().enumerate() {
                        let color = series_color(&theme, index);
                        ui.label(
                            egui::RichText::new(
                                std::path::Path::new(&file.path)
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| file.path.clone()),
                            )
                            .color(color)
                            .size(theme.font_small),
                        );
                        ui.label(
                            egui::RichText::new(file.selection.as_str())
                                .size(theme.font_small)
                                .color(theme.text_weak),
                        );
                        ui.label("—");
                        ui.label("—");
                        ui.label("—");
                        ui.label("—");
                        ui.label("—");
                        ui.end_row();
                    }
                }
            });
    });

    // 多文件叠加图表。
    let analyses: Vec<(String, BitrateAnalysis)> = snapshot
        .as_ref()
        .map(|snapshot| {
            snapshot
                .files
                .iter()
                .filter_map(|file| {
                    file.analysis
                        .as_ref()
                        .map(|analysis| (file.path.clone(), analysis.clone()))
                })
                .collect()
        })
        .unwrap_or_default();
    if !analyses.is_empty() {
        super::flat_group(ui, |ui| {
            widgets::section_title(ui, "图表");
            bitrate_chart(ui, page, &analyses, theme);
        });
    }
}

/// 多文件叠加折线图：x=帧序号（每帧）或时间戳；y=区间总码量（每秒时显示码率）。
fn bitrate_chart(
    ui: &mut egui::Ui,
    page: &mut BitratePageState,
    analyses: &[(String, BitrateAnalysis)],
    theme: theme::Theme,
) {
    let precision = page.precision;
    let series: Vec<(String, Vec<(f64, f64)>)> = analyses
        .iter()
        .map(|(path, analysis)| (path.clone(), chart_series(precision, analysis)))
        .collect();
    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    for (_, points) in &series {
        for (x, _) in points {
            x_min = x_min.min(*x);
            x_max = x_max.max(*x);
        }
    }
    let x_min = if x_min.is_finite() { x_min } else { 0.0 };
    let x_max = if x_max.is_finite() {
        x_max.max(x_min + 1.0)
    } else {
        1.0
    };
    let total = x_max - x_min;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(240.0), 320.0),
        egui::Sense::click_and_drag(),
    );
    let ctx = ui.ctx().clone();

    // 滚轮缩放（以当前视野中心为锚点）与拖动平移。
    let old_span = total / f64::from(page.chart_zoom.max(1.0));
    let old_from = f64::from(page.chart_offset) * (total - old_span).max(0.0);
    if response.hovered() {
        let scroll = ctx.input(|input| input.smooth_scroll_delta.y);
        if scroll.abs() > 0.01 {
            let factor = if scroll > 0.0 { 1.15 } else { 1.0 / 1.15 };
            page.chart_zoom = (page.chart_zoom * factor).clamp(1.0, 200.0);
            let new_span = total / f64::from(page.chart_zoom);
            let center = old_from + old_span / 2.0;
            let new_from = (center - new_span / 2.0).clamp(0.0, (total - new_span).max(0.0));
            page.chart_offset = if total > new_span {
                (new_from / (total - new_span)) as f32
            } else {
                0.0
            };
        }
    }
    if response.double_clicked() {
        page.chart_zoom = 1.0;
        page.chart_offset = 0.0;
    }
    let span = total / f64::from(page.chart_zoom.max(1.0));
    let max_offset = (total - span).max(0.0);
    let from = (f64::from(page.chart_offset) * max_offset).clamp(0.0, max_offset);
    let to = from + span;
    if response.dragged() {
        let delta = ctx.input(|input| input.pointer.delta().x);
        if max_offset > 0.0 && delta.abs() > 0.0 {
            let moved = -f64::from(delta) / f64::from(rect.width()).max(1.0) * span;
            let new_from = (from + moved).clamp(0.0, max_offset);
            page.chart_offset = (new_from / max_offset) as f32;
        }
    }

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, theme.corner_md(), theme.chart_bg);
    let chart = rect.shrink2(egui::vec2(72.0, 34.0));
    let max_value = series
        .iter()
        .flat_map(|(_, points)| points.iter().map(|point| point.1))
        .filter(|value| value.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let (y_min, y_max) = nice_bounds(
        0.0,
        if max_value.is_finite() {
            max_value
        } else {
            1.0
        },
    );
    let x_of = |x: f64| chart.left() + ((x - from) / span) as f32 * chart.width();
    let y_of = |value: f64| {
        let ratio = ((value - y_min) / (y_max - y_min)).clamp(0.0, 1.0);
        chart.bottom() - ratio as f32 * chart.height()
    };
    for step in 0..=4 {
        let value = y_min + (y_max - y_min) * step as f64 / 4.0;
        let y = y_of(value);
        painter.hline(chart.x_range(), y, egui::Stroke::new(1.0, theme.chart_grid));
        painter.text(
            egui::pos2(chart.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{value:.0}"),
            egui::FontId::proportional(theme.font_small),
            theme.chart_axis_label,
        );
    }
    painter.hline(
        chart.x_range(),
        chart.bottom(),
        egui::Stroke::new(1.0, theme.chart_axis),
    );
    painter.text(
        egui::pos2(chart.left(), chart.bottom() + 4.0),
        egui::Align2::LEFT_TOP,
        if precision == BitratePrecision::PerFrame {
            format!("帧 {}", from.round() as u64)
        } else {
            format_duration(from)
        },
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
    painter.text(
        egui::pos2(chart.right(), chart.bottom() + 4.0),
        egui::Align2::RIGHT_TOP,
        if precision == BitratePrecision::PerFrame {
            format!("帧 {}", to.round() as u64)
        } else {
            format_duration(to)
        },
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
    painter.text(
        egui::pos2(chart.left(), chart.top() - 4.0),
        egui::Align2::LEFT_BOTTOM,
        y_axis_title(precision),
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
    painter.text(
        egui::pos2(chart.right(), chart.bottom() + 18.0),
        egui::Align2::RIGHT_TOP,
        x_axis_title(precision),
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );

    for (index, (_, points)) in series.iter().enumerate() {
        let color = series_color(&theme, index);
        let visible: Vec<egui::Pos2> = points
            .iter()
            .filter(|(x, value)| value.is_finite() && *x >= from && *x <= to)
            .map(|(x, value)| egui::pos2(x_of(*x), y_of(*value)))
            .collect();
        if precision == BitratePrecision::PerFrame {
            for point in &visible {
                painter.circle_filled(*point, 1.5, color);
            }
        } else if visible.len() >= 2 {
            painter.add(egui::Shape::line(
                visible,
                egui::Stroke::new(theme.chart_line_width, color),
            ));
        }
    }

    // 悬浮：竖线 + 最近点数值。
    if let Some(pointer) = ctx
        .pointer_hover_pos()
        .filter(|pointer| chart.contains(*pointer))
    {
        let x = from + f64::from((pointer.x - chart.left()) / chart.width()) * span;
        painter.vline(
            pointer.x,
            chart.y_range(),
            egui::Stroke::new(1.0, theme.chart_crosshair),
        );
        let mut lines: Vec<(egui::Color32, String)> = Vec::new();
        for (index, (name, points)) in series.iter().enumerate() {
            let color = series_color(&theme, index);
            let Some((point_x, value)) = points
                .iter()
                .filter(|(_, value)| value.is_finite())
                .min_by(|left, right| {
                    (left.0 - x)
                        .abs()
                        .partial_cmp(&(right.0 - x).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
            else {
                continue;
            };
            painter.circle_filled(egui::pos2(x_of(*point_x), y_of(*value)), 3.5, color);
            let label = std::path::Path::new(name)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.clone());
            let detail = if precision == BitratePrecision::PerFrame {
                format!("{}：第 {} 帧，{value:.3} kbit", label, *point_x as u64 + 1)
            } else {
                format!("{}：{}，{value:.3} kbit", label, format_duration(*point_x))
            };
            lines.push((color, detail));
        }
        if !lines.is_empty() {
            let font = egui::FontId::proportional(theme.font_small);
            let line_height = 18.0;
            let box_width = 420.0_f32.min(rect.width() - 20.0);
            let box_height = line_height * lines.len() as f32 + 12.0;
            let mut box_pos = pointer + egui::vec2(16.0, 16.0);
            if box_pos.x + box_width > rect.right() {
                box_pos.x = rect.right() - box_width - 6.0;
            }
            if box_pos.y + box_height > rect.bottom() {
                box_pos.y = pointer.y - box_height - 12.0;
            }
            let box_rect = egui::Rect::from_min_size(box_pos, egui::vec2(box_width, box_height));
            painter.rect_filled(box_rect, 6.0, theme.chart_tooltip_bg);
            painter.rect_stroke(
                box_rect,
                6.0,
                egui::Stroke::new(1.0, theme.chart_tooltip_border),
                egui::StrokeKind::Inside,
            );
            for (row, (color, text)) in lines.iter().enumerate() {
                painter.text(
                    box_rect.left_top() + egui::vec2(8.0, 6.0 + row as f32 * line_height),
                    egui::Align2::LEFT_TOP,
                    text,
                    font.clone(),
                    *color,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::tools::bitrate::{analyze_selected, BitratePoint};

    fn analysis(points: Vec<(f64, f64)>) -> BitrateAnalysis {
        let points: Vec<BitratePoint> = points
            .into_iter()
            .map(|(time, kilobits)| BitratePoint {
                time,
                kbps: kilobits,
                kilobits,
                duration: 1.0,
                video_frames: 30,
                audio_packets: 40,
                keyframes: 1,
            })
            .collect();
        BitrateAnalysis {
            avg_kbps: 100.0,
            min_kbps: 10.0,
            max_kbps: 500.0,
            duration: 60.0,
            has_video: true,
            has_audio: true,
            points,
        }
    }

    #[test]
    fn audio_only_requires_per_second() {
        assert!(validate_view(BitratePrecision::PerSecond, BitrateView::AudioOnly).is_ok());
        assert!(validate_view(BitratePrecision::PerFrame, BitrateView::AudioOnly).is_err());
        assert!(validate_view(BitratePrecision::PerKeyframe, BitrateView::Both).is_ok());
    }

    #[test]
    fn formatting_helpers_match_3fui() {
        assert_eq!(format_kbps(123.456), "123.456 kbps");
        assert_eq!(format_kbps(f64::NAN), "—");
        assert_eq!(format_duration(59.0), "00:00:59.000");
        assert_eq!(format_duration(3661.5), "01:01:01.500");
        assert_eq!(format_duration(-1.0), "未知");
        assert_eq!(format_frames(1_234_567), "1,234,567");
        assert_eq!(format_frames(75), "75");
    }

    #[test]
    fn chart_semantics_follow_precision() {
        let data = analysis(vec![(0.0, 100.0), (1.0, 200.0)]);
        assert_eq!(
            chart_series(BitratePrecision::PerSecond, &data),
            vec![(0.0, 100.0), (1.0, 200.0)],
            "每秒 x=时间戳 y=区间总码量"
        );
        assert_eq!(
            chart_series(BitratePrecision::PerFrame, &data),
            vec![(0.0, 100.0), (1.0, 200.0)],
            "每帧 x=帧序号 y=区间总码量"
        );
        let keyframe = analysis(vec![(0.5, 300.0), (2.5, 400.0)]);
        assert_eq!(
            chart_series(BitratePrecision::PerKeyframe, &keyframe),
            vec![(0.5, 300.0), (2.5, 400.0)]
        );
        assert_eq!(x_axis_title(BitratePrecision::PerFrame), "帧序号");
        assert_eq!(x_axis_title(BitratePrecision::PerSecond), "时间戳");
        assert_eq!(y_axis_title(BitratePrecision::PerSecond), "码率（kbit/s）");
        assert_eq!(
            y_axis_title(BitratePrecision::PerFrame),
            "区间总码量（kbit）"
        );
    }

    #[test]
    fn page_requests_filter_blank_and_keep_selection() {
        let mut page = BitratePageState::default();
        assert_eq!(page.add_files(vec![PathBuf::from("/v/a.mkv")]), 1);
        assert_eq!(page.add_files(vec![PathBuf::from("/v/a.mkv")]), 0);
        page.files.push(BitrateFileUi {
            path: "  ".to_owned(),
            selection: "v:0".to_owned(),
        });
        assert_eq!(page.requests().len(), 1);
        assert_eq!(page.requests()[0].selection, "");
    }

    #[test]
    fn total_frames_sums_video_packets() {
        let data = analysis(vec![(0.0, 100.0), (1.0, 200.0)]);
        assert_eq!(total_frames(&data), 60);
    }

    #[test]
    fn real_sample_bitrate_analysis_produces_points() {
        let Some((path, media)) = crate::pages::tools::test_sample_media() else {
            return;
        };
        let command = ffmpegfreeui_rs_core::tools::bitrate::sample_packets_command(&path);
        let ffprobe =
            std::env::var("FFMPEGFREEUI_RS_TEST_FFPROBE").unwrap_or_else(|_| "ffprobe".to_owned());
        let Ok(output) = std::process::Command::new(ffprobe)
            .args(&command.argv)
            .output()
        else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let selected = ffmpegfreeui_rs_core::tools::bitrate::default_selection(&media);
        let analysis = analyze_selected(
            std::io::BufReader::new(std::io::Cursor::new(output.stdout)),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &selected,
        )
        .expect("应能分析真实包数据");
        assert!(!analysis.is_empty(), "真实样本应有码率采样点");
        assert!(analysis.avg_kbps > 0.0, "平均码率应大于 0");
        assert!(analysis.duration > 0.0, "时长应大于 0");
        let text = ffmpegfreeui_rs_core::tools::bitrate::stream_selection_text(&media, &selected);
        assert!(text.starts_with('v'), "选择符文本：{text}");
    }
}
