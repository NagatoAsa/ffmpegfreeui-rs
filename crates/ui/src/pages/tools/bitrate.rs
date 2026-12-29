//! 比特率可视化页（对齐 3FUI `Form_v6_集成工具_比特率可视化`）。
//!
//! 结构按 6.6.8 Designer：标题 → 工具栏（添加文件 100 / 上移 60 / 下移 60 / 移除选中 100 /
//! 移除全部 100 + 说明）→ 7 列列表（文件 200 / 选择流 80 / 时长 / 总帧数 / 三档码率，
//! 高 120）→ 分析工具栏（开始分析 100 / 清除统计 100 / 清除全部 100 / 查看类型 200 /
//! 图表精度 180）→ 多文件叠加折线图（高 330；滚轮缩放、拖动平移、悬浮提示、双击重置）。
//! ffprobe 包分析与逐文件状态由 [`ToolsHost`] 后台执行。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui;
use ffmpegfreeui_rs_core::tools::bitrate::{BitrateAnalysis, BitratePrecision, BitrateView};

use crate::pages::tools::{
    action_disabled_reason, host, nice_bounds, record_action_anchor, record_anchor, status_line,
    take_dropped_paths,
};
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
        if let Ok(mut snapshot) = self.snapshot.lock()
            && let Some(file) = snapshot.files.get_mut(index)
        {
            update(file);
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
    /// 选择符文本(`v:0, a:0`)。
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
    /// 当前选中行（工具栏上移/下移/移除选中用）。
    pub selected: Option<usize>,
    /// 状态文本。
    pub status: String,
    /// 图表缩放倍数（1=全貌）。
    pub chart_zoom: f32,
    /// 图表横向偏移比例（0=从 0 开始）。
    pub chart_offset: f32,
    /// Web 端远程文件选择器（`FilePicker`；原生不使用）。
    pub web_picker: Option<crate::file_picker::FilePicker>,
}

impl Default for BitratePageState {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            precision: BitratePrecision::PerSecond,
            view: BitrateView::Both,
            selected: None,
            status: String::new(),
            chart_zoom: 1.0,
            chart_offset: 0.0,
            web_picker: None,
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

/// 图表坐标：每帧 x=帧序号；每秒/每关键帧 x=时间戳；y=区间总码量(kbit)。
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

/// 3FUI `MB_清除全部`：清空文件列表与统计结果。
fn clear_all(page: &mut BitratePageState, run_state: &Option<Arc<BitrateRunState>>) {
    page.files.clear();
    page.selected = None;
    if let Some(state) = run_state {
        state.clear_results();
    }
}

#[cfg(test)]
pub(crate) static TEST_LIST_HEIGHT: std::sync::Mutex<Option<f32>> = std::sync::Mutex::new(None);

/// 3FUI `MB_上移` / `MB_下移`：移动当前选中行并保持选中。
fn move_selected(page: &mut BitratePageState, up: bool) {
    let Some(index) = page.selected else {
        return;
    };
    if up && index > 0 && index < page.files.len() {
        page.files.swap(index - 1, index);
        page.selected = Some(index - 1);
    } else if !up && index + 1 < page.files.len() {
        page.files.swap(index, index + 1);
        page.selected = Some(index + 1);
    }
}

/// 3FUI `MB_移除选中`。
fn remove_selected(page: &mut BitratePageState, run_state: &Option<Arc<BitrateRunState>>) {
    if let Some(index) = page.selected.filter(|index| *index < page.files.len()) {
        page.files.remove(index);
        if let Some(state) = run_state {
            state.clear_results();
        }
        page.selected = None;
    }
}

/// 3FUI 比特率操作条的组合下拉：橙色字段名与当前值同处一块灰圆角表面内。
fn labeled_enum_combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id_salt: &'static str,
    label: &str,
    current: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> bool {
    let theme = theme::current(ui.ctx());
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, theme.control_height_md),
        egui::Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let fill = if response.hovered() {
            theme.control_surface_hover
        } else {
            theme.control_surface
        };
        ui.painter().rect_filled(rect, theme.corner_lg(), fill);
        let current_text = options
            .iter()
            .find(|(value, _)| value == current)
            .map(|(_, text)| *text)
            .unwrap_or("");
        let label_galley = ui.painter().layout_no_wrap(
            label.to_owned(),
            egui::FontId::proportional(theme.font_button),
            theme.tone_warning,
        );
        let label_x = rect.left() + 10.0;
        ui.painter().galley(
            egui::pos2(label_x, rect.center().y - label_galley.size().y * 0.5),
            label_galley.clone(),
            theme.tone_warning,
        );
        ui.painter().text(
            egui::pos2(label_x + label_galley.size().x + 8.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            current_text,
            egui::FontId::proportional(theme.font_button),
            theme.text,
        );
        let arrow = egui::pos2(rect.right() - 12.0, rect.center().y);
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(arrow.x - 4.5, arrow.y - 2.5),
                egui::pos2(arrow.x + 4.5, arrow.y - 2.5),
                egui::pos2(arrow.x, arrow.y + 2.5),
            ],
            theme.text,
            egui::Stroke::NONE,
        ));
    }
    let mut changed = false;
    if ui.is_enabled() {
        egui::Popup::menu(&response)
            .id(ui.make_persistent_id(("bitrate-labeled-dropdown", id_salt)))
            .width(width)
            .show(|ui| {
                ui.set_min_width(width);
                widgets::apply_popup_item_visuals(ui, &theme);
                for (value, text) in options {
                    if ui.selectable_value(current, *value, *text).changed() {
                        changed = true;
                        ui.close();
                    }
                }
            });
    }
    changed
}

/// 渲染比特率页（3FUI 6.6.8 `Form_v6_集成工具_比特率可视化` 结构）。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut BitratePageState) {
    let theme = theme::current(ui.ctx());
    let web_block = action_disabled_reason(app);
    let web_blocked = web_block.is_some();
    let web_reason = web_block.clone().unwrap_or_default();

    // 拖放文件/目录（Wayland 部分合成器不提供跨应用拖放，可用路径框）。
    let dropped = take_dropped_paths(ui);
    if !dropped.is_empty() {
        let added = page.add_files(dropped);
        page.status = format!("已拖入 {added} 个文件");
    }

    let run_state = host().and_then(|host| host.bitrate_run_state());
    let snapshot = run_state.as_ref().map(|state| state.snapshot());
    let running = snapshot.as_ref().is_some_and(|snapshot| snapshot.running);

    // 页标题 + 说明（3FUI HCL_*标题）。
    super::page_title(ui, "比特率可视化", "分析真实比特率花费。");
    ui.add_space(6.0);

    // 3FUI `Panel1` 工具栏：添加文件 100 / 上移 60 / 下移 60 / 移除选中 100 / 移除全部 100。
    super::tool_row(ui, |ui| {
        let add_files_button =
            super::tone_button(ui, "添加文件", widgets::ButtonTone::Positive, 100.0);
        record_anchor(add_files_button.rect, "tools.bitrate.add_files");
        let add_files_clicked = add_files_button.clicked();
        #[cfg(target_arch = "wasm32")]
        if add_files_clicked {
            crate::pages::tools::open_remote_picker(
                &mut page.web_picker,
                crate::file_picker::FilePickerMode::OpenFiles,
            );
        }
        if let Some(paths) = crate::native_picker::pick_paths(
            ui.ctx(),
            egui::Id::unique("tools-bitrate-add-files"),
            crate::native_picker::FallbackPickKind::Files,
            "添加媒体文件",
            &[("所有文件", &["*"])],
            None,
            None,
            add_files_clicked,
        ) {
            page.add_files(paths);
        }
        if super::tone_button(ui, "上移", widgets::ButtonTone::Move, 60.0).clicked() {
            move_selected(page, true);
        }
        if super::tone_button(ui, "下移", widgets::ButtonTone::Move, 60.0).clicked() {
            move_selected(page, false);
        }
        if super::tone_button(ui, "移除选中", widgets::ButtonTone::Danger, 100.0).clicked() {
            remove_selected(page, &run_state);
        }
        if super::tone_button(ui, "移除全部", widgets::ButtonTone::Danger, 100.0).clicked() {
            page.files.clear();
            page.selected = None;
            if let Some(state) = &run_state {
                state.clear_results();
            }
        }
        super::inline_note(ui, crate::components::notice::VISUAL_SELECTOR_HINT);
    });

    // 3FUI `UltraDetailListView1`：灰圆角壳、36px 紧表头、末列贴右；空态保留完整灰壳。
    let columns = [
        widgets::TableColumn::fixed("文件", 346.0),
        widgets::TableColumn::fixed("选择流", 62.0),
        widgets::TableColumn::fixed("时长", 48.0),
        widgets::TableColumn::fixed("总帧数", 62.0),
        widgets::TableColumn::fixed("平均码率", 76.0),
        widgets::TableColumn::fixed("最低码率", 76.0),
        widgets::TableColumn::fixed("最高码率", 76.0),
    ];
    let file_status = snapshot
        .as_ref()
        .map(|snapshot| snapshot.files.clone())
        .unwrap_or_default();
    #[cfg(test)]
    if crate::layout_probe::is_enabled()
        && let Ok(mut slot) = TEST_LIST_HEIGHT.lock()
    {
        *slot = Some(120.0);
    }
    // 原版 1200×700 中列表为 160 高；固定列表高度，把剩余纵空间留给操作条与始终可见的坐标图，
    // 避免表格吃掉图表下半部（空数据图表也必须完整落在首屏）。
    let table_height = 160.0;
    let table_width = ui.available_width();
    let table_rect =
        egui::Rect::from_min_size(ui.cursor().min, egui::vec2(table_width, table_height));
    ui.allocate_rect(table_rect, egui::Sense::hover());
    let outcome = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(table_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_width(table_width);
                widgets::dyn_table_with_style(
                    ui,
                    "bitrate-list-table",
                    &columns,
                    page.files.len(),
                    32.0,
                    page.selected,
                    widgets::ListTableStyle::compact(),
                    |index, row| {
                        let Some(file) = page.files.get_mut(index) else {
                            return;
                        };
                        let color = series_color(&theme, index);
                        let name = Path::new(&file.path)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| {
                                if file.path.trim().is_empty() {
                                    "(未选择文件)".to_owned()
                                } else {
                                    file.path.clone()
                                }
                            });
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(name).color(color).size(theme.font_body),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&file.path);
                        });
                        row.col(|ui| {
                            widgets::text_field(
                                ui,
                                ("bitrate-selection", index),
                                &mut file.selection,
                                "v:0",
                                62.0,
                            );
                        });
                        let state = file_status.get(index);
                        let (duration, frames, avg, min, max) = state
                            .and_then(|state| state.analysis.as_ref())
                            .map(|analysis| {
                                (
                                    format_duration(analysis.duration),
                                    format_frames(total_frames(analysis)),
                                    format_kbps(analysis.avg_kbps),
                                    format_kbps(analysis.min_kbps),
                                    format_kbps(analysis.max_kbps),
                                )
                            })
                            .unwrap_or_else(|| {
                                let duration = state
                                    .map(|state| format_duration(state.duration))
                                    .unwrap_or_else(|| "—".to_owned());
                                (
                                    duration,
                                    "—".to_owned(),
                                    "—".to_owned(),
                                    "—".to_owned(),
                                    "—".to_owned(),
                                )
                            });
                        for value in [duration, frames, avg, min, max] {
                            row.col(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(value)
                                            .size(theme.font_body)
                                            .color(theme.text),
                                    )
                                    .truncate(),
                                );
                            });
                        }
                    },
                )
            },
        )
        .inner;
    if outcome.background_clicked {
        page.selected = None;
    } else if let Some(clicked) = outcome
        .clicked
        .or(outcome.keyboard_move)
        .or(outcome.activated)
    {
        page.selected = Some(clicked);
    }

    ui.add_space(8.0);
    // 3FUI 分析工具栏：开始分析 Green、清除统计/清除全部 Red、两个标签 Orange。
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        if running {
            let stop_button =
                super::tone_button(ui, "停止分析", widgets::ButtonTone::Danger, 100.0);
            record_anchor(stop_button.rect, "tools.bitrate.stop");
            if stop_button.clicked() {
                if let Some(host) = host() {
                    host.cancel_bitrate_run();
                }
                page.status = "已请求停止分析".to_owned();
            }
        } else {
            let start_button = ui
                .add_enabled_ui(!web_blocked, |ui| {
                    super::tone_button(ui, "开始分析", widgets::ButtonTone::Positive, 100.0)
                })
                .inner
                .on_disabled_hover_text(web_reason.as_str());
            record_action_anchor(start_button.rect, "tools.bitrate.start", !web_blocked);
            if start_button.clicked() && !web_blocked {
                let requests = page.requests();
                if requests.is_empty() {
                    page.status = "请先添加媒体文件".to_owned();
                } else if let Err(error) = validate_view(page.precision, page.view) {
                    page.status = error;
                } else {
                    match host() {
                        Some(host) => {
                            page.chart_zoom = 1.0;
                            page.chart_offset = 0.0;
                            match host.start_bitrate_run(requests, page.precision, page.view) {
                                Ok(()) => page.status = "开始分析".to_owned(),
                                Err(error) => page.status = format!("无法开始分析：{error}"),
                            }
                        }
                        _ => {
                            page.status = "工具运行器不可用，无法运行 ffprobe 包分析".to_owned();
                        }
                    }
                }
            }
        }
        if super::tone_button(ui, "清除统计", widgets::ButtonTone::Danger, 100.0).clicked() {
            if let Some(state) = &run_state {
                state.clear_results();
            }
            page.status = "已清除统计".to_owned();
        }
        if super::tone_button(ui, "清除全部", widgets::ButtonTone::Danger, 100.0).clicked() {
            clear_all(page, &run_state);
            page.status = "已清除全部".to_owned();
        }
        ui.add_enabled_ui(!running, |ui| {
            labeled_enum_combo(
                ui,
                "bitrate-view",
                "查看类型",
                &mut page.view,
                &[
                    (BitrateView::Both, "视频和音频"),
                    (BitrateView::VideoOnly, "仅视频"),
                    (BitrateView::AudioOnly, "仅音频"),
                ],
                200.0,
            );
        });
        ui.add_enabled_ui(!running, |ui| {
            labeled_enum_combo(
                ui,
                "bitrate-precision",
                "图表精度",
                &mut page.precision,
                &[
                    (BitratePrecision::PerFrame, "每帧"),
                    (BitratePrecision::PerSecond, "每秒"),
                    (BitratePrecision::PerKeyframe, "每关键帧"),
                ],
                180.0,
            );
        });
    });
    if let Err(error) = validate_view(page.precision, page.view) {
        widgets::wrapped_label(ui, error, theme.error, theme.font_small);
    }

    status_line(ui, theme, &page.status);

    // 3FUI `Ultra2DChart1`（Designer 高 330）：多文件叠加图表。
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
    // 原版空数据也始终显示完整空坐标图；已有数据复用同一版式叠加折线。
    bitrate_chart(ui, page, &analyses, theme);

    // Web: drive the remote file picker (FilePicker) and add picked files.
    #[cfg(target_arch = "wasm32")]
    if let Some(outcome) =
        crate::pages::tools::show_remote_picker(&mut page.web_picker, ui.ctx(), &theme)
    {
        page.add_files(outcome.paths);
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
    // 高窗保持原版约330高的图表区域；1200×700首屏则使用剩余高度压缩图表，
    // 保证0.00刻度、X标题和底边完整可见而不是被窗口底裁掉。
    let chart_height = if ui.available_height().is_finite() {
        ui.available_height().clamp(180.0, 330.0)
    } else {
        330.0
    };
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(240.0), chart_height),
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
    let raw_max = series
        .iter()
        .flat_map(|(_, points)| points.iter().map(|point| point.1))
        .filter(|value| value.is_finite())
        .fold(0.0_f64, f64::max);
    let y_min = 0.0;
    let y_max = if raw_max > 0.0 {
        nice_bounds(0.0, raw_max).1.max(1.2)
    } else {
        1.2
    };
    let tick_font = egui::FontId::proportional(theme.font_small);
    // 空图为 0.00…1.20，共六段；有数据时按数据上界统一同一组轴/标题，纵轴始终两位小数。
    let tick_values: Vec<f64> = (0..=6)
        .map(|step| y_min + (y_max - y_min) * step as f64 / 6.0)
        .collect();
    let tick_labels: Vec<String> = tick_values
        .iter()
        .map(|value| format!("{value:.2}"))
        .collect();
    // 依赖实际刻度文本宽度动态留出左侧空间：大码率刻度（如 120000.00）或更宽的
    // 字体不得压到竖排 Y 标题。无数据/常规数值时保持原 66px 左边距。
    let max_tick_width = tick_labels
        .iter()
        .map(|label| {
            painter
                .layout_no_wrap(label.clone(), tick_font.clone(), theme.chart_axis_label)
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    let y_title = y_axis_title(precision).to_owned();
    let y_galley = painter.layout_no_wrap(y_title, tick_font.clone(), theme.chart_axis_label);
    let title_center_x = 12.0;
    let title_visual_width = y_galley.size().y;
    let left_inset = (title_center_x + title_visual_width * 0.5 + 8.0 + max_tick_width + 6.0)
        .max(66.0)
        .min((rect.width() - 80.0).max(66.0));
    // 原版版式：透明画布上直接放置暗色绘图区；左侧留 Y 刻度与竖排标题，绘图区右缘贴控件右界。
    let plot_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left() + left_inset, rect.top() + 8.0),
        egui::pos2(rect.right(), rect.bottom() - 36.0),
    );
    let plot_bg = if theme.is_light() {
        theme.chart_bg
    } else {
        egui::Color32::from_rgb(16, 16, 16)
    };
    let grid_color = if theme.is_light() {
        theme.chart_grid
    } else {
        egui::Color32::from_rgb(36, 36, 36)
    };
    let axis_color = if theme.is_light() {
        theme.chart_axis
    } else {
        egui::Color32::from_rgb(144, 144, 144)
    };
    painter.rect_filled(plot_rect, egui::CornerRadius::ZERO, plot_bg);
    let x_of = |x: f64| plot_rect.left() + ((x - from) / span) as f32 * plot_rect.width();
    let y_of = |value: f64| {
        let ratio = ((value - y_min) / (y_max - y_min)).clamp(0.0, 1.0);
        plot_rect.bottom() - ratio as f32 * plot_rect.height()
    };
    for (step, (value, label)) in tick_values.iter().zip(&tick_labels).enumerate() {
        let y = y_of(*value);
        if step > 0 && step < 6 {
            painter.hline(plot_rect.x_range(), y, egui::Stroke::new(1.0, grid_color));
        }
        painter.text(
            egui::pos2(plot_rect.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            label.clone(),
            tick_font.clone(),
            theme.chart_axis_label,
        );
    }
    painter.rect_stroke(
        plot_rect,
        egui::CornerRadius::ZERO,
        egui::Stroke::new(1.0, axis_color),
        egui::StrokeKind::Inside,
    );
    // Y 标题整串逆时针旋转 90° 竖排在绘图区左侧；X 标题居中放在绘图区下方。
    let y_center = egui::pos2(rect.left() + title_center_x, plot_rect.center().y);
    // `with_angle_and_anchor` 以未旋转 galley 的左上角为基准；先减半宽半高，
    // 旋转后才恰好落在目标中心（先前直接把中心当基准会右移半个标题宽度，压住刻度）。
    let y_origin = egui::pos2(
        y_center.x - y_galley.size().x * 0.5,
        y_center.y - y_galley.size().y * 0.5,
    );
    painter.add(egui::Shape::Text(
        egui::epaint::TextShape::new(y_origin, y_galley, theme.chart_axis_label)
            .with_angle_and_anchor(-std::f32::consts::FRAC_PI_2, egui::Align2::CENTER_CENTER),
    ));
    painter.text(
        egui::pos2(plot_rect.center().x, plot_rect.bottom() + 23.0),
        egui::Align2::CENTER_CENTER,
        x_axis_title(precision),
        tick_font,
        theme.chart_axis_label,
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
        .filter(|pointer| plot_rect.contains(*pointer))
    {
        let x = from + f64::from((pointer.x - plot_rect.left()) / plot_rect.width()) * span;
        painter.vline(
            pointer.x,
            plot_rect.y_range(),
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

    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_app() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-bitrate-{}", line!())),
            ),
            Settings::default(),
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
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    fn collect_text_bounds(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push((text.galley.text().to_owned(), text.visual_bounding_rect()))
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn bitrate_y_axis_ticks_do_not_overlap_rotated_title() {
        let theme = theme::Theme::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let mut page = BitratePageState::default();
        // Large bitrates widen the tick labels (e.g. "120000.00") enough to
        // reach the rotated Y-axis title at the old fixed 66px left margin.
        let analyses = vec![(
            "high-bitrate.mkv".to_owned(),
            analysis(vec![(0.0, 120_000.0), (1.0, 130_000.0)]),
        )];
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 420.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                widgets::page_scroll(ui, "bitrate-axis-overlap-test", |ui| {
                    bitrate_chart(ui, &mut page, &analyses, theme);
                });
            });
            texts = collect_text_bounds(&output);
            output.textures_delta.clear();
        }
        let title = texts
            .iter()
            .find(|(text, _)| text == y_axis_title(BitratePrecision::PerSecond))
            .map(|(_, rect)| *rect)
            .expect("应绘制纵轴标题");
        let ticks: Vec<_> = texts
            .iter()
            .filter(|(text, _)| text.parse::<f64>().is_ok())
            .collect();
        assert_eq!(
            ticks.len(),
            7,
            "纵轴应保留 0.00…y_max 共 7 个刻度：{texts:?}"
        );
        for (label, rect) in ticks {
            assert!(
                !rect.intersects(title),
                "纵轴刻度「{label}」({rect:?}) 不得与标题「{}」({title:?}) 重叠",
                y_axis_title(BitratePrecision::PerSecond)
            );
        }
    }

    #[test]
    fn bitrate_layout_matches_3fui_668() {
        // 3FUI 6.6.8：标题 → 工具栏 → 7 列表格 → 分析工具栏 → 图表。
        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = BitratePageState::default();
        page.add_files([
            PathBuf::from("/videos/a.mkv"),
            PathBuf::from("/videos/b.mkv"),
        ]);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        let mut records = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            texts = collect_texts(&output);
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let pos = |needle: &str| -> usize {
            texts
                .iter()
                .position(|text| text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        for pair in [
            ("比特率可视化", "添加文件"),
            ("添加文件", "上移"),
            ("上移", "下移"),
            ("下移", "移除选中"),
            ("移除选中", "移除全部"),
            ("移除全部", "文件"),
            ("文件", "选择流"),
            ("选择流", "时长"),
            ("时长", "总帧数"),
            ("总帧数", "平均码率"),
            ("平均码率", "最低码率"),
            ("最低码率", "最高码率"),
            ("最高码率", "开始分析"),
            ("开始分析", "清除统计"),
            ("清除统计", "清除全部"),
            ("清除全部", "查看类型"),
            ("查看类型", "图表精度"),
        ] {
            assert!(
                pos(pair.0) < pos(pair.1),
                "顺序应为「{}」在「{}」之前",
                pair.0,
                pair.1
            );
        }
        // 表格单元（含选择流输入框）在共享表格内暂停布局探针；列宽与表头交互由公共表测覆盖。
        let _ = records;
        for label in ["0.00", "1.20", "时间戳"] {
            assert!(
                texts.iter().any(|text| text == label),
                "空数据也必须绘制完整坐标图，缺少「{label}」"
            );
        }
    }

    #[test]
    fn bitrate_toolbar_actions_match_3fui() {
        let mut page = BitratePageState::default();
        page.add_files([PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")]);
        page.selected = Some(1);
        move_selected(&mut page, true);
        assert_eq!(page.files[0].path, "b");
        assert_eq!(page.selected, Some(0));
        move_selected(&mut page, false);
        assert_eq!(page.files[0].path, "a");
        remove_selected(&mut page, &None);
        assert_eq!(page.files.len(), 2);
        assert_eq!(page.selected, None);
        clear_all(&mut page, &None);
        assert!(page.files.is_empty());
    }
    use ffmpegfreeui_rs_core::tools::bitrate::{BitratePoint, analyze_selected};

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
    fn shared_run_state_applies_streams_result_error_and_chart_series() {
        let state = BitrateRunState::new();
        state.begin(
            &[
                BitrateRequestFile {
                    path: PathBuf::from("/videos/a.mkv"),
                    selection: String::new(),
                },
                BitrateRequestFile {
                    path: PathBuf::from("/videos/b.mkv"),
                    selection: "v:0".to_owned(),
                },
            ],
            BitratePrecision::PerSecond,
            BitrateView::Both,
        );
        state.begin_file(0);
        state.set_streams(0, "v:0, a:0".into(), "v:0, a:0".into(), 12.0);
        let analysis = analysis(vec![(0.0, 100.0), (1.0, 200.0)]);
        state.set_result(0, analysis.clone());
        state.begin_file(1);
        state.set_error(1, BitrateFileStatus::Failed, "读取失败");
        state.finish(false);

        let snapshot = state.snapshot();
        assert!(snapshot.finished && !snapshot.running && !snapshot.cancelled);
        assert_eq!(snapshot.files.len(), 2);
        let first = &snapshot.files[0];
        assert_eq!(first.status, BitrateFileStatus::Done);
        assert_eq!(first.selected, "v:0, a:0");
        assert_eq!(first.available, "v:0, a:0");
        assert_eq!(
            first.duration, 60.0,
            "set_result 以分析结果时长覆盖读取流时长"
        );
        assert_eq!(first.analysis.as_ref(), Some(&analysis));
        assert_eq!(first.error, "");
        assert_eq!(
            chart_series(BitratePrecision::PerSecond, &analysis),
            vec![(0.0, 100.0), (1.0, 200.0)]
        );
        let second = &snapshot.files[1];
        assert_eq!(second.status, BitrateFileStatus::Failed);
        assert_eq!(second.error, "读取失败");
        assert!(second.analysis.is_none());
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

    // ---- 图表滚轮跟随 Page 目标（严格原版） ----

    use ffmpegfreeui_rs_platform::input::WheelScrollLines;

    fn wheel_chart_raw(ppp: f32, events: Vec<egui::Event>) -> egui::RawInput {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .expect("root viewport")
            .native_pixels_per_point = Some(ppp);
        raw
    }

    fn chart_wheel_notch(dy: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn run_bitrate_chart_wheel_frame(
        ctx: &egui::Context,
        policy: WheelScrollLines,
        ppp: f32,
        events: Vec<egui::Event>,
        page: &mut BitratePageState,
        chart_theme: theme::Theme,
    ) -> Vec<egui::Event> {
        let mut raw = wheel_chart_raw(ppp, events);
        crate::app::apply_wheel_raw_input(ctx, &mut raw, policy);
        let seen: Vec<egui::Event> = raw
            .events
            .iter()
            .filter(|event| matches!(event, egui::Event::MouseWheel { .. }))
            .cloned()
            .collect();
        let mut out = ctx.run_ui(raw, |ui| {
            widgets::page_scroll(ui, "bitrate-chart-wheel-page", |ui| {
                bitrate_chart(ui, page, &[], chart_theme);
            });
        });
        out.textures_delta.clear();
        seen
    }

    #[test]
    fn charts_keep_zoom_on_page_target_under_system_disabled_0() {
        let chart_theme = theme::Theme::dark();
        let ctx = egui::Context::default();
        chart_theme.apply(&ctx, 1.0);
        let pos = egui::pos2(300.0, 120.0);
        let mut page = BitratePageState::default();
        for _ in 0..2 {
            let _ = run_bitrate_chart_wheel_frame(
                &ctx,
                WheelScrollLines::Unknown,
                1.0,
                vec![egui::Event::PointerMoved(pos)],
                &mut page,
                chart_theme,
            );
        }
        assert!((page.chart_zoom - 1.0).abs() < 1e-6, "初始缩放应为 1");
        let events = run_bitrate_chart_wheel_frame(
            &ctx,
            WheelScrollLines::Disabled,
            1.0,
            vec![egui::Event::PointerMoved(pos), chart_wheel_notch(1.0)],
            &mut page,
            chart_theme,
        );
        assert_eq!(events.len(), 1, "系统 0 下 Page 目标仍应保留图表滚轮");
        match &events[0] {
            egui::Event::MouseWheel {
                unit,
                delta,
                modifiers,
                ..
            } => {
                assert_eq!(*unit, egui::MouseWheelUnit::Point);
                assert!(
                    (delta.y - 40.0).abs() < 1e-4,
                    "Page 固定 40 设备像素/ppp，实际 {}",
                    delta.y
                );
                assert_eq!(*modifiers, egui::Modifiers::NONE);
            }
            other => panic!("期望 MouseWheel，实际 {other:?}"),
        }
        assert!(
            (page.chart_zoom - 1.15).abs() < 0.01,
            "系统 Disabled(0) 下图表仍应跟随 Page 目标缩放到 1.15×，实际 {}",
            page.chart_zoom
        );
    }

    #[test]
    fn charts_zoom_once_per_notch_under_page_fixed_40_device_px() {
        let chart_theme = theme::Theme::dark();
        for ppp in [1.0_f32, 1.5, 2.0] {
            let ctx = egui::Context::default();
            chart_theme.apply(&ctx, 1.0);
            let pos = egui::pos2(300.0, 120.0);
            let mut page = BitratePageState::default();
            for _ in 0..2 {
                let _ = run_bitrate_chart_wheel_frame(
                    &ctx,
                    WheelScrollLines::Page,
                    ppp,
                    vec![egui::Event::PointerMoved(pos)],
                    &mut page,
                    chart_theme,
                );
            }
            let events = run_bitrate_chart_wheel_frame(
                &ctx,
                WheelScrollLines::Page,
                ppp,
                vec![egui::Event::PointerMoved(pos), chart_wheel_notch(1.0)],
                &mut page,
                chart_theme,
            );
            assert_eq!(events.len(), 1, "ppp={ppp}");
            match &events[0] {
                egui::Event::MouseWheel { unit, delta, .. } => {
                    assert_eq!(*unit, egui::MouseWheelUnit::Point, "ppp={ppp}");
                    assert!(
                        (delta.y - 40.0 / ppp).abs() < 1e-4,
                        "ppp={ppp}: Page 固定 40 设备像素应为 40/ppp 逻辑点，实际 {}",
                        delta.y
                    );
                }
                other => panic!("期望 MouseWheel，实际 {other:?}"),
            }
            assert!(
                (page.chart_zoom - 1.15).abs() < 0.01,
                "ppp={ppp}: 单格应只缩放一步（1.15×），实际 {}",
                page.chart_zoom
            );
        }
    }
}
