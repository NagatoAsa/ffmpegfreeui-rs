//! 简易质量评测页（对齐 3FUI `Form_v6_集成工具_质量评测`）。
//!
//! 布局顺序与原版一致：原视频选择 → 评测长度/开始时间 → 要评测的项目 →
//! 结构按 6.6.8 Designer：标题 → 原视频行（选择原视频 120 → 路径 Fill → 添加对比视频 120）
//! → 评测长度/起始时间行 → 评测项目行 → VMAF 模型（标签行 + 控件行：刷新 60 / 模型 Fill /
//! SubSample 132 / Pooling 150）→ 对比文件列表（列 350/80×4，高 262）→
//! 开始/清除/移除/导出/图表按钮(100/100/100/100/100/117/100)。
//! 评测在 app 宿主后台执行，本页每帧读取 [`QualityRunState`] 快照展示实时状态。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui;
use ffmpegfreeui_rs_core::settings::DataPaths;
use ffmpegfreeui_rs_core::tools::quality::{
    build_vmaf_model_items, is_hdr_transfer, metric_failure_text, parse_time_seconds,
    parse_vmaf_model_item, plan_jobs_with_vmaf_error, select_auto_vmaf_model, QualityCandidate,
    QualityCommand, QualityJob, QualityMetric, QualityResult, VmafModel, VmafModelItem, VmafPool,
};

use crate::pages::tools::{host, take_dropped_paths, tmp_dir};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 指标显示顺序（与 3FUI 表格列一致）。
pub const QUALITY_METRICS: [QualityMetric; 4] = [
    QualityMetric::Psnr,
    QualityMetric::Ssim,
    QualityMetric::Vmaf,
    QualityMetric::Xpsnr,
];

/// 指标序号(0..4)。
#[must_use]
pub fn metric_index(metric: QualityMetric) -> usize {
    match metric {
        QualityMetric::Psnr => 0,
        QualityMetric::Ssim => 1,
        QualityMetric::Vmaf => 2,
        QualityMetric::Xpsnr => 3,
    }
}

/// 单元格状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityCellState {
    /// 未执行。
    #[default]
    Waiting,
    /// 正在执行。
    Running,
    /// 已完成。
    Done,
    /// 失败。
    Failed,
    /// 已取消。
    Cancelled,
}

impl QualityCellState {
    /// 中文标签。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Waiting => "等待",
            Self::Running => "处理中",
            Self::Done => "完成",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }
}

/// 单个指标单元格快照。
#[derive(Debug, Clone, Default)]
pub struct QualityCellSnapshot {
    /// 状态。
    pub state: QualityCellState,
    /// 汇总值。
    pub summary: Option<f64>,
    /// 逐帧数据。
    pub frames: Vec<(u32, f64)>,
    /// 已处理帧数（实时）。
    pub processed_frames: u32,
    /// 错误信息。
    pub error: String,
    /// 实际模型说明。
    pub model_note: String,
}

/// 单个对比文件快照。
#[derive(Debug, Clone, Default)]
pub struct QualityFileSnapshot {
    /// 文件路径。
    pub path: String,
    /// 状态。
    pub state: QualityCellState,
    /// 最近错误。
    pub recent_error: String,
    /// 评测帧率（图表帧号→时间戳）。
    pub fps: f64,
    /// 评测起始秒数。
    pub start_seconds: f64,
    /// 四个指标单元格。
    pub cells: [QualityCellSnapshot; 4],
}

/// 「检查其他 VMAF 模型」快照（UI 展示/追加用）。
#[derive(Debug, Clone, Default)]
pub struct VmafModelCheckSnapshot {
    /// 是否正在后台检查。
    pub running: bool,
    /// 是否已完成（成功或失败）。
    pub finished: bool,
    /// 是否已取消。
    pub cancelled: bool,
    /// 候选模型总数。
    pub total: usize,
    /// 已检查数量。
    pub checked: usize,
    /// 当前正在验证的模型名（或错误文案）。
    pub current_model: String,
    /// 验证成功、需按原名追加的模型(3FUI `IsOtherModel=true`)。
    pub other_models: Vec<String>,
    /// 本轮扫描时 libvmaf_cuda 是否可用。
    pub cuda_available: bool,
    /// 扫描/启动级错误（单模型验证失败只跳过，不算错误）。
    pub error: Option<String>,
}

/// 「检查其他 VMAF 模型」共享状态（app 宿主后台线程写、UI 每帧轮询）。
#[derive(Debug, Default)]
pub struct VmafModelCheckState {
    inner: Mutex<VmafModelCheckSnapshot>,
    cancel: AtomicBool,
}

impl VmafModelCheckState {
    /// 新建状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 开始一轮检查（候选总数与 CUDA 能力；total=0 视为已完成）。
    pub fn begin(&self, total: usize, cuda_available: bool) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *snapshot = VmafModelCheckSnapshot {
            running: total > 0,
            finished: total == 0,
            total,
            cuda_available,
            ..VmafModelCheckSnapshot::default()
        };
    }

    /// 记录一个候选的验证结果。
    pub fn progress(&self, checked: usize, model: &str, valid: bool) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.checked = checked;
        snapshot.current_model = model.to_owned();
        if valid {
            snapshot.other_models.push(model.to_owned());
        }
    }

    /// 结束一轮检查（`error` 为扫描/命令级错误；单模型失败只跳过）。
    pub fn finish(&self, error: Option<String>) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.running = false;
        snapshot.finished = true;
        snapshot.error = error;
    }

    /// 请求取消。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Ok(mut snapshot) = self.inner.lock() {
            snapshot.cancelled = true;
        }
    }

    /// 是否已请求取消。
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 当前快照。
    #[must_use]
    pub fn snapshot(&self) -> VmafModelCheckSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

/// 一次评测的共享快照。
#[derive(Debug, Clone, Default)]
pub struct QualityRunSnapshot {
    /// 是否正在运行。
    pub running: bool,
    /// 是否已结束。
    pub finished: bool,
    /// 是否被取消。
    pub cancelled: bool,
    /// 原视频路径。
    pub reference: String,
    /// AUTO/手动模型说明。
    pub note: String,
    /// 本轮勾选的指标（未勾选列显示「未评测」）。
    pub metrics: Vec<QualityMetric>,
    /// 对比文件行。
    pub files: Vec<QualityFileSnapshot>,
    /// 记录（命令、错误、结果），导出用。
    pub log: Vec<String>,
    /// 全局错误。
    pub error: String,
}

/// app 宿主后台评测线程与 UI 之间的共享状态。
#[derive(Debug, Default)]
pub struct QualityRunState {
    snapshot: Mutex<QualityRunSnapshot>,
    cancel: AtomicBool,
}

impl QualityRunState {
    /// 新状态。
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 读取快照。
    #[must_use]
    pub fn snapshot(&self) -> QualityRunSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 是否请求取消。
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 请求取消。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 重置并开始一轮评测（清空旧成绩）。
    pub fn begin(
        &self,
        reference: &str,
        candidates: &[String],
        metrics: &[QualityMetric],
        note: &str,
    ) {
        let fps = vec![0.0; candidates.len()];
        self.begin_inner(reference, candidates, &fps, 0.0, metrics, note, false);
    }

    /// 保留已有成绩开始一轮评测（「不覆盖」模式只跑缺失项）。
    pub fn begin_preserving(
        &self,
        reference: &str,
        candidates: &[String],
        metrics: &[QualityMetric],
        note: &str,
    ) {
        let fps = vec![0.0; candidates.len()];
        self.begin_inner(reference, candidates, &fps, 0.0, metrics, note, true);
    }

    /// 开始评测并记录每个对比文件的帧率/起始时间（图表时间戳用）。
    #[allow(clippy::too_many_arguments)]
    pub fn begin_with_timing(
        &self,
        reference: &str,
        candidates: &[String],
        candidate_fps: &[f64],
        start_seconds: f64,
        metrics: &[QualityMetric],
        note: &str,
        preserve_existing: bool,
    ) {
        self.begin_inner(
            reference,
            candidates,
            candidate_fps,
            start_seconds,
            metrics,
            note,
            preserve_existing,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_inner(
        &self,
        reference: &str,
        candidates: &[String],
        candidate_fps: &[f64],
        start_seconds: f64,
        metrics: &[QualityMetric],
        note: &str,
        preserve_existing: bool,
    ) {
        let previous = self.snapshot().files;
        let files = candidates
            .iter()
            .enumerate()
            .map(|(index, path)| {
                let mut file = QualityFileSnapshot {
                    path: path.clone(),
                    fps: candidate_fps
                        .get(index)
                        .copied()
                        .filter(|fps| fps.is_finite() && *fps > 0.0)
                        .unwrap_or(0.0),
                    start_seconds,
                    ..QualityFileSnapshot::default()
                };
                if preserve_existing {
                    if let Some(previous) = previous.iter().find(|previous| &previous.path == path)
                    {
                        file.cells = previous.cells.clone();
                    }
                }
                file
            })
            .collect();
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *snapshot = QualityRunSnapshot {
            running: true,
            reference: reference.to_owned(),
            note: note.to_owned(),
            metrics: metrics.to_vec(),
            files,
            log: vec![format!(
                "评测项目：{}",
                metrics
                    .iter()
                    .map(|metric| metric.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            )],
            ..QualityRunSnapshot::default()
        };
        self.cancel.store(false, Ordering::SeqCst);
    }

    /// 文件开始处理。
    pub fn begin_file(&self, path: &str) {
        self.with_file(path, |file| file.state = QualityCellState::Running);
    }

    /// 指标开始处理。
    pub fn begin_metric(&self, path: &str, metric: QualityMetric) {
        self.with_file(path, |file| {
            file.cells[metric_index(metric)].state = QualityCellState::Running;
        });
    }

    /// 更新已处理帧数。
    pub fn set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32) {
        self.with_file(path, |file| {
            let cell = &mut file.cells[metric_index(metric)];
            if cell.state == QualityCellState::Running {
                cell.processed_frames = cell.processed_frames.max(frames);
            }
        });
    }

    /// 指标完成。
    pub fn finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult) {
        self.with_file(path, |file| {
            let cell = &mut file.cells[metric_index(metric)];
            cell.state = QualityCellState::Done;
            cell.summary = result.summary;
            cell.frames = result.frames.clone();
            cell.model_note = result.model_note.clone().unwrap_or_default();
        });
    }

    /// 指标失败。
    pub fn fail_metric(&self, path: &str, metric: QualityMetric, error: &str) {
        self.with_file(path, |file| {
            let cell = &mut file.cells[metric_index(metric)];
            cell.state = QualityCellState::Failed;
            cell.error = error.to_owned();
            file.recent_error = error.to_owned();
        });
    }

    /// 指标取消。
    pub fn cancel_metric(&self, path: &str, metric: QualityMetric) {
        self.with_file(path, |file| {
            file.cells[metric_index(metric)].state = QualityCellState::Cancelled;
        });
    }

    /// 文件完成。
    pub fn finish_file(&self, path: &str) {
        self.with_file(path, |file| {
            file.state = if file
                .cells
                .iter()
                .any(|cell| cell.state == QualityCellState::Done)
            {
                QualityCellState::Done
            } else {
                file.cells
                    .iter()
                    .find(|cell| cell.state != QualityCellState::Waiting)
                    .map(|cell| cell.state)
                    .unwrap_or(QualityCellState::Failed)
            };
        });
    }

    /// 结束整轮评测。
    pub fn finish(&self, cancelled: bool, error: Option<&str>) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.running = false;
        snapshot.finished = true;
        snapshot.cancelled = cancelled;
        if let Some(error) = error {
            snapshot.error = error.to_owned();
            snapshot.log.push(format!("评测失败：{error}"));
        }
        let selected_metrics = snapshot.metrics.clone();
        for file in &mut snapshot.files {
            if file
                .cells
                .iter()
                .any(|cell| cell.state == QualityCellState::Done)
            {
                file.state = QualityCellState::Done;
            } else if file
                .cells
                .iter()
                .any(|cell| cell.state == QualityCellState::Failed)
            {
                file.state = QualityCellState::Failed;
            } else if cancelled {
                file.state = QualityCellState::Cancelled;
            } else if file.state == QualityCellState::Running {
                file.state = QualityCellState::Failed;
            }
            for (index, cell) in file.cells.iter_mut().enumerate() {
                if !selected_metrics
                    .iter()
                    .any(|metric| metric_index(*metric) == index)
                {
                    // 未勾选的指标保持「未评测」，与 3FUI 表格一致。
                    continue;
                }
                if cell.state == QualityCellState::Waiting
                    || cell.state == QualityCellState::Running
                {
                    cell.state = if cancelled {
                        QualityCellState::Cancelled
                    } else {
                        QualityCellState::Failed
                    };
                }
            }
        }
        if cancelled {
            snapshot.log.push("评测已取消".to_owned());
        }
    }

    /// 追加一行记录。
    pub fn log(&self, line: impl Into<String>) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.log.push(line.into());
    }

    /// 清除记录：`path=None` 清全部；否则只清该文件。
    pub fn clear_records(&self, path: Option<&str>) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if snapshot.running {
            return;
        }
        for file in &mut snapshot.files {
            if path.is_some_and(|path| path != file.path) {
                continue;
            }
            file.state = QualityCellState::Waiting;
            file.recent_error.clear();
            file.cells = Default::default();
        }
    }

    /// 移除文件快照。
    pub fn remove_file(&self, path: &str) {
        if self.snapshot().running {
            return;
        }
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.files.retain(|file| file.path != path);
    }

    /// 清空全部文件快照。
    pub fn remove_all(&self) {
        if self.snapshot().running {
            return;
        }
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.files.clear();
    }

    fn with_file(&self, path: &str, update: impl FnOnce(&mut QualityFileSnapshot)) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(file) = snapshot.files.iter_mut().find(|file| file.path == path) {
            update(file);
        }
    }
}

/// 对比文件列表项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityCandidateUi {
    /// 文件路径。
    pub path: String,
}

/// 待确认/待提交的一轮评测（覆盖成绩询问用）。
#[derive(Debug, Clone)]
pub struct PreparedQualityRun {
    /// 任务。
    pub job: QualityJob,
    /// 命令。
    pub commands: Vec<QualityCommand>,
    /// AUTO/手动模型说明。
    pub note: String,
    /// 已有成绩数量。
    pub existing: usize,
}

/// 质量评测页状态。
#[derive(Debug, Clone)]
pub struct QualityPageState {
    /// 原视频路径。
    pub reference: String,
    /// 对比文件。
    pub candidates: Vec<QualityCandidateUi>,
    /// 评测长度（空 = 完整全片）。
    pub duration: String,
    /// 从指定时间开始（空 = 从头）。
    pub start: String,
    /// 指标勾选：[PSNR, SSIM, VMAF, XPSNR]（默认全选）。
    pub metric_flags: [bool; 4],
    /// Pooling 下拉下标。
    pub pool_index: usize,
    /// SubSample 下拉下标。
    pub subsample_index: usize,
    /// 模型下标(0 = AUTO)。
    pub model_index: usize,
    /// 当前模型候选。
    pub model_items: Vec<VmafModelItem>,
    /// 本地模型（追加到候选）。
    pub local_models: Vec<VmafModelItem>,
    /// 上次扫描到的模型名（检测模型列表变化）。
    pub model_names: Vec<String>,
    /// 模型提示/错误。
    pub model_note: String,
    /// 状态文本。
    pub status: String,
    /// 错误列表。
    pub errors: Vec<String>,
    /// 最近一次命令（导出/排查）。
    pub commands: Vec<QualityCommand>,
    /// 最近一次任务。
    pub job: Option<QualityJob>,
    /// 结果表选中行（多选）。
    pub selected_rows: BTreeSet<usize>,
    /// 拖拽排序的起始行。
    pub drag_from: Option<usize>,
    /// 页面状态是否已从磁盘加载。
    pub persist_loaded: bool,
    /// 上一次持久化内容（避免每帧写盘）。
    pub last_persisted: String,
    /// 从磁盘恢复、待模型列表就绪后应用的模型选择(label, cuda, local)。
    pub pending_model: Option<(String, bool, bool)>,
    /// 待提交的一轮评测（覆盖成绩询问）。
    pub pending_run: Option<PreparedQualityRun>,
    /// 是否显示图表窗口。
    pub show_chart: bool,
    /// 图表指标下标。
    pub chart_metric: usize,
    /// 图表缩放倍数（1=全貌）。
    pub chart_zoom: f32,
    /// 图表横向偏移比例（0=从 0 开始）。
    pub chart_offset: f32,
    /// 「检查其他 VMAF 模型」后台状态。
    pub model_check: Option<Arc<VmafModelCheckState>>,
    /// 是否正在检查其他 VMAF 模型（检查期间禁用刷新/评测）。
    pub model_checking: bool,
    /// 结果浮动提示（文案, 创建时间；3FUI 锚定 MCB_模型选择、3000ms）。
    pub model_check_tip: Option<(String, std::time::Instant)>,
    /// 模型选择控件矩形（浮动提示锚点）。
    pub model_anchor: Option<egui::Rect>,
    /// 截图演示：已注入「检查其他模型」结果（仅 `FFMPEGFREEUI_RS_QUALITY_CHECK_DEMO=1`）。
    pub demo_check_injected: bool,
}

impl Default for QualityPageState {
    fn default() -> Self {
        Self {
            reference: String::new(),
            candidates: Vec::new(),
            duration: String::new(),
            start: String::new(),
            metric_flags: [true, true, true, true],
            pool_index: 0,
            subsample_index: 0,
            model_index: 0,
            model_items: vec![VmafModelItem::auto()],
            local_models: Vec::new(),
            model_names: Vec::new(),
            model_note: String::new(),
            status: String::new(),
            errors: Vec::new(),
            commands: Vec::new(),
            job: None,
            selected_rows: BTreeSet::new(),
            drag_from: None,
            persist_loaded: false,
            last_persisted: String::new(),
            pending_model: None,
            pending_run: None,
            show_chart: false,
            chart_metric: 0,
            chart_zoom: 1.0,
            chart_offset: 0.0,
            model_check: None,
            model_checking: false,
            model_check_tip: None,
            model_anchor: None,
            demo_check_injected: false,
        }
    }
}

impl QualityPageState {
    /// 首个选中行（用于从选中项开始评测/清除记录）。
    #[must_use]
    pub fn primary_selected(&self) -> Option<usize> {
        self.selected_rows.iter().next().copied()
    }

    /// 当前勾选指标。
    #[must_use]
    pub fn selected_metrics(&self) -> Vec<QualityMetric> {
        metrics_from_flags(self.metric_flags)
    }
}

/// 指标勾选数组 → 指标列表（顺序固定）。
#[must_use]
pub fn metrics_from_flags(flags: [bool; 4]) -> Vec<QualityMetric> {
    QUALITY_METRICS
        .iter()
        .zip(flags.iter())
        .filter(|(_, enabled)| **enabled)
        .map(|(metric, _)| *metric)
        .collect()
}

/// 3FUI 分数格式：SSIM 六位小数，其它三位；∞ 保留。
#[must_use]
pub fn format_score(metric: QualityMetric, value: f64) -> String {
    if value.is_infinite() && value.is_sign_positive() {
        return "∞".to_owned();
    }
    if !value.is_finite() {
        return "失败".to_owned();
    }
    match metric {
        QualityMetric::Ssim => format!("{value:.6}"),
        _ => format!("{value:.3}"),
    }
}

/// 3FUI 汇总值 → 表格颜色：最高黄绿、最低红、中间渐变；只有一个成绩时黄绿。
#[must_use]
pub fn score_color(values: &[f64], value: f64, theme: theme::Theme) -> egui::Color32 {
    let finite: Vec<f64> = values
        .iter()
        .copied()
        .filter(|value| value.is_finite())
        .collect();
    if finite.len() <= 1 {
        return theme.running;
    }
    let min = finite.iter().copied().fold(f64::INFINITY, f64::min);
    let max = finite.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if (value - max).abs() < f64::EPSILON {
        return theme.running;
    }
    if (value - min).abs() < f64::EPSILON {
        return theme.error;
    }
    if max <= min {
        return theme.text;
    }
    let ratio = ((value - min) / (max - min)).clamp(0.0, 1.0);
    // 低分端必须用 token（深 danger #CD5C5C / 浅 #B45050），不再写死 (205,92,92)。
    let low = theme.danger;
    let r = (low.r() as f64 + (theme.running.r() as f64 - low.r() as f64) * ratio) as u8;
    let g = (low.g() as f64 + (theme.running.g() as f64 - low.g() as f64) * ratio) as u8;
    let b = (low.b() as f64 + (theme.running.b() as f64 - low.b() as f64) * ratio) as u8;
    egui::Color32::from_rgb(r, g, b)
}

/// SubSample 候选（3FUI 原版）。
pub const SUBSAMPLE_OPTIONS: [&str; 6] = ["1", "2", "3", "5", "10", "15"];
/// Pooling 候选（3FUI 原版）。
pub const POOL_OPTIONS: [VmafPool; 3] = [VmafPool::Mean, VmafPool::HarmonicMean, VmafPool::Min];
/// Pooling 显示文本（3FUI 原版）。
pub const POOL_LABELS: [&str; 3] = ["mean", "harmonic_mean", "min"];

/// 3FUI「要评测的项目」信息提示：四项指标经验参考全文（换行分隔），
/// 原版通过 `HtmlColorLabel4.ToolTipText` 挂在项目标签上。
const METRIC_REFERENCE: &str = concat!(
    "PSNR（峰值信噪比）：逐像素计算误差并以 dB 表示，数值越高越接近原视频，完全一致时为无穷大。经验参考：低于 30 dB 通常失真明显；30～35 dB 尚可；35～40 dB 良好；40～50 dB 优秀；高于 50 dB 接近无损。它对位移、亮度变化很敏感，也不能充分反映人眼感知，只有在分辨率、位深和色彩处理一致时才适合横向比较。\n\n",
    "SSIM（结构相似性）：从亮度、对比度和结构三方面比较画面，通常取值为 0～1，越接近 1 越好，1 表示完全一致。经验参考：低于 0.90 差异明显；0.90～0.95 尚可；0.95～0.98 良好；0.98～0.99 优秀；高于 0.99 接近无损。它比 PSNR 更贴近视觉感受，但仍可能忽略局部伪影，且不同分辨率或不同预处理结果不宜直接比较。\n\n",
    "VMAF（视频多方法评估融合）：通过模型融合多种画质特征来预测主观观感，通常为 0～100 分，越高越好。经验参考：低于 70 较差；70～80 一般；80～90 良好；90～95 高质量；95 分及以上通常接近视觉无损。分数会受模型、Pooling、抽样比例、内容类型和观看条件影响；比较多个文件时应使用相同模型与设置，100 分也不代表所有场景下绝对无差异。\n\n",
    "XPSNR（扩展感知峰值信噪比）：在 PSNR 基础上按局部纹理和人眼可见度对误差加权，以 dB 表示，数值越高越好，完全一致时为无穷大。经验参考：低于 30 dB 通常较差；30～35 dB 尚可；35～40 dB 良好；40～50 dB 优秀；高于 50 dB 接近无损。它通常比普通 PSNR 更符合感知质量，但没有跨内容通用的绝对门槛，应主要用于同一原片、相同处理条件下的方案对比。",
);

/// VMAF 术语说明（3FUI 原文）。
const VMAF_TERMS: &str = "\n\n术语解释：HFR = 高帧率，用于约 50/60 fps、约为常见 24/30 fps 两倍的内容。H = 观看距离，测量方法是画面高度的倍数，会随着实际设备的画面在真实世界的物理高度而变化，数字越大距离越远。";

/// 模型下拉 tooltip（3FUI 6.6.6 `7c6c99f` 简化后的 `HtmlColorLabel9.ToolTipText`，逐字）。
pub const VMAF_MODEL_TOOLTIP: &str =
    "模型按V1/V0、分辨率、观看距离、HFR、HDR、CUDA分类显示。非必要选择AUTO即可，自动选择最佳模型。";

/// 3FUI VMAF 模型简介。
fn model_description(item: &VmafModelItem) -> String {
    if item.is_auto {
        return "按原视频 PQ/HLG 标记优先选择运行库已检测到的 HDR 模型，缺少时回退 SDR 并警告；按分辨率选择 V1，≥48 fps 优先 HFR，同档没有 V1 时回退 V0 NEG。".to_owned();
    }
    if item.is_local {
        return String::new();
    }
    if item.version_major == 0 {
        return "旧模型，不推荐".to_owned();
    }
    if item.version_major != 1 {
        return String::new();
    }
    if item.is_hdr {
        return format!("支持 HDR{}", VMAF_TERMS);
    }
    let lower = item.model.label.to_ascii_lowercase();
    let description = if lower.contains("_3d0h") {
        if lower.contains("_2160") {
            "4K 分辨率 + 3H 消费级观看距离"
        } else if item.is_hfr {
            "高帧率 + 3H 观看距离"
        } else {
            "标准 3H 观看距离，默认场景"
        }
    } else if lower.contains("_5d0h") {
        if item.is_hfr {
            "高帧率 + 5H 观看距离，适用于移动端场景"
        } else {
            "较远 5H 观看距离，适用于移动端场景"
        }
    } else if lower.contains("_1d5h_2160") {
        if item.is_hfr {
            "4K 分辨率 + 高帧率 + 1.5H 盯帧级观看距离"
        } else {
            "4K 分辨率 + 1.5H 盯帧级观看距离"
        }
    } else {
        ""
    };
    if description.is_empty() {
        String::new()
    } else {
        format!("{description}{VMAF_TERMS}")
    }
}

/// 根据宿主检测结果重建模型候选（保留当前选择/待恢复选择）。
fn rebuild_models(page: &mut QualityPageState) {
    let Some(host) = host() else {
        return;
    };
    let names = host.vmaf_model_names();
    let cuda = host.vmaf_cuda_available();
    let hdr_available = host.vmaf_hdr_available();
    if names == page.model_names && page.pending_model.is_none() {
        return;
    }
    let current = page
        .model_items
        .get(page.model_index)
        .cloned()
        .unwrap_or_else(VmafModelItem::auto);
    page.model_names = names.clone();
    let _ = hdr_available;
    // 3FUI 不隐藏 HDR 目录项（始终显示）；不可用模型在开始评测前按 `检查Vmaf模型可用性` 提示。
    let mut items = build_vmaf_model_items(&names, cuda);
    items.extend(page.local_models.iter().cloned());
    // 3FUI 查询失败（libvmaf 缺失/ffmpeg -filters 失败）必须显式提示，而不是静默“未检测到”。
    if names.is_empty() {
        if let Some(error) = host.vmaf_model_scan_error() {
            page.model_note = format!("VMAF 模型列表查询失败：{error}");
        }
    }
    page.model_items = items;
    let target = page
        .pending_model
        .clone()
        .map_or(current, |(label, cuda, local)| {
            let mut item = if local {
                VmafModelItem::local(&label)
            } else {
                parse_vmaf_model_item(&label).unwrap_or_else(VmafModelItem::auto)
            };
            item.use_cuda = cuda;
            item
        });
    if target.is_local
        && !page
            .model_items
            .iter()
            .any(|item| item.is_local && item.model.label == target.model.label)
    {
        page.local_models.push(target.clone());
        page.model_items.push(target.clone());
    }
    page.model_index = page
        .model_items
        .iter()
        .position(|item| {
            item.is_auto == target.is_auto
                && item.use_cuda == target.use_cuda
                && item.is_local == target.is_local
                && item.model.label.eq_ignore_ascii_case(&target.model.label)
        })
        .unwrap_or_else(|| {
            page.model_items
                .iter()
                .position(|item| item.is_auto)
                .unwrap_or(0)
        });
    page.pending_model = None;
}

/// 页面状态文件路径（数据目录根）。
fn persist_path(app: &AppState) -> PathBuf {
    app.data.root.join("QualityPage.json")
}

/// 从磁盘恢复页面状态（路径/候选/参数/模型选择）。
fn load_persisted_page(app: &AppState, page: &mut QualityPageState) {
    let Ok(text) = std::fs::read_to_string(persist_path(app)) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    if let Some(text) = value.get("reference").and_then(serde_json::Value::as_str) {
        page.reference = text.to_owned();
    }
    if let Some(items) = value
        .get("candidates")
        .and_then(serde_json::Value::as_array)
    {
        page.candidates = items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(|path| QualityCandidateUi {
                path: path.to_owned(),
            })
            .collect();
    }
    for (key, target) in [("duration", &mut page.duration), ("start", &mut page.start)] {
        if let Some(text) = value.get(key).and_then(serde_json::Value::as_str) {
            *target = text.to_owned();
        }
    }
    if let Some(flags) = value
        .get("metric_flags")
        .and_then(serde_json::Value::as_array)
    {
        for (index, flag) in flags.iter().take(4).enumerate() {
            page.metric_flags[index] = flag.as_bool().unwrap_or(true);
        }
    }
    if let Some(pool) = value.get("pool_index").and_then(serde_json::Value::as_u64) {
        page.pool_index = (pool as usize).min(POOL_OPTIONS.len() - 1);
    }
    if let Some(subsample) = value
        .get("subsample_index")
        .and_then(serde_json::Value::as_u64)
    {
        page.subsample_index = (subsample as usize).min(SUBSAMPLE_OPTIONS.len() - 1);
    }
    if let Some(model) = value.get("model").and_then(serde_json::Value::as_object) {
        let label = model
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("AUTO")
            .to_owned();
        let cuda = model
            .get("cuda")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let local = model
            .get("local")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if label.eq_ignore_ascii_case("AUTO") {
            page.pending_model = Some(("AUTO".to_owned(), false, false));
        } else {
            page.pending_model = Some((label, cuda, local));
        }
    }
    if let Some(models) = value
        .get("local_models")
        .and_then(serde_json::Value::as_array)
    {
        for path in models.iter().filter_map(serde_json::Value::as_str) {
            page.local_models.push(VmafModelItem::local(path));
        }
    }
    if let Some(metric) = value
        .get("chart_metric")
        .and_then(serde_json::Value::as_u64)
    {
        page.chart_metric = (metric as usize).min(3);
    }
}

/// 序列化页面状态（配置部分）。
fn persisted_page_json(page: &QualityPageState) -> String {
    let selected_model = page.model_items.get(page.model_index);
    let model = selected_model.map_or_else(
        || serde_json::json!({"label": "AUTO", "cuda": false, "local": false}),
        |item| {
            serde_json::json!({
                "label": if item.is_auto { "AUTO".to_owned() } else { item.model.label.clone() },
                "cuda": item.use_cuda,
                "local": item.is_local,
            })
        },
    );
    let local_models: Vec<String> = page
        .local_models
        .iter()
        .map(|item| item.model.label.clone())
        .collect();
    serde_json::json!({
        "reference": page.reference,
        "candidates": page.candidates.iter().map(|candidate| candidate.path.clone()).collect::<Vec<_>>(),
        "duration": page.duration,
        "start": page.start,
        "metric_flags": page.metric_flags,
        "pool_index": page.pool_index,
        "subsample_index": page.subsample_index,
        "model": model,
        "local_models": local_models,
        "chart_metric": page.chart_metric,
    })
    .to_string()
}

/// 保存页面状态（内容变化时才写盘）。
fn save_persisted_page(app: &AppState, page: &mut QualityPageState) {
    let json = persisted_page_json(page);
    if json == page.last_persisted {
        return;
    }
    if std::fs::create_dir_all(&app.data.root).is_ok()
        && std::fs::write(persist_path(app), &json).is_ok()
    {
        page.last_persisted = json;
    }
}

/// 键盘排序（Alt+↑/↓）后的候选新下标；越界返回 `None`。
fn keyboard_move_target(len: usize, from: usize, up: bool) -> Option<usize> {
    if len == 0 || from >= len {
        return None;
    }
    if up {
        from.checked_sub(1)
    } else {
        (from + 1 < len).then_some(from + 1)
    }
}

/// 渲染质量评测页。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut QualityPageState) {
    let theme = theme::current(ui.ctx());

    if !page.persist_loaded {
        load_persisted_page(app, page);
        page.persist_loaded = true;
    }
    rebuild_models(page);
    poll_model_check(app, page);
    // 截图/演示钩子：注入「检查其他 VMAF 模型」成功结果与锚定提示（不影响正常运行）。
    if !page.demo_check_injected {
        page.demo_check_injected = true;
        let demo_mode = std::env::var("FFMPEGFREEUI_RS_QUALITY_CHECK_DEMO").ok();
        if demo_mode.as_deref() == Some("checking") {
            page.model_checking = true;
            page.status = "正在检查其他 VMAF 模型 4/12：vmaf_v1.0.16_5d0h".to_owned();
        } else if demo_mode.as_deref() == Some("cancelled") {
            let text = "已取消检查其他 VMAF 模型";
            page.status = text.to_owned();
            page.model_check_tip = Some((text.to_owned(), std::time::Instant::now()));
        } else if demo_mode.as_deref() == Some("1") || demo_mode.as_deref() == Some("success") {
            append_other_models(
                &mut page.model_items,
                &["vmaf_v0.6.1".to_owned(), "vmaf_4k_v0.6.1".to_owned()],
            );
            // 选中追加的「其他模型」以证明按原名显示(IsOtherModel)。
            if let Some(index) = page.model_items.iter().rposition(|item| item.is_other) {
                page.model_index = index;
                page.model_note = "其他模型（已通过 libvmaf 加载验证）".to_owned();
            }
            let text = model_check_result_text(2);
            page.status = text.clone();
            page.model_check_tip = Some((text, std::time::Instant::now()));
        }
    }

    let run_state = host().and_then(|host| host.quality_run_state());
    let snapshot = run_state
        .as_ref()
        .map(|state| state.snapshot())
        .unwrap_or_default();
    let running = snapshot.running;
    // 拖入文件/目录：与原视频路径为空时作为原视频，否则追加为对比文件
    //（目录展开为顶层文件；Wayland 部分合成器不提供跨应用拖放）。
    let dropped: Vec<String> = take_dropped_paths(ui)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if !running && !dropped.is_empty() {
        if page.reference.trim().is_empty() {
            page.reference = dropped[0].clone();
            for path in dropped.iter().skip(1) {
                if !page
                    .candidates
                    .iter()
                    .any(|candidate| &candidate.path == path)
                {
                    page.candidates
                        .push(QualityCandidateUi { path: path.clone() });
                }
            }
        } else {
            for path in dropped {
                if !page
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == path)
                {
                    page.candidates.push(QualityCandidateUi { path });
                }
            }
        }
    }
    if snapshot.finished && (page.status == "开始评测…" || page.status == "正在取消评测…")
    {
        page.status = if snapshot.cancelled {
            "评测已取消".to_owned()
        } else if !snapshot.error.is_empty() {
            format!("评测失败：{}", snapshot.error)
        } else {
            "评测完成".to_owned()
        };
    }

    // 页标题 + 说明（3FUI HCL_*标题）。
    widgets::param_group_title(ui, "简易质量评测");
    widgets::wrapped_label(
        ui,
        "任何一种评测标准都不是万能的，请以人眼视觉感受为准。",
        theme.text_secondary,
        theme.font_small,
    );

    // ---- 原视频（3FUI `Panel1`：选择原视频 120 → 路径 Fill → 添加对比视频 120）----
    super::tool_row(ui, |ui| {
        let enabled = !running && !page.model_checking;
        super::cell(ui, 120.0, 32.0, |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                if super::tool_button(ui, "选择原视频", 120.0).clicked() {
                    if let Some(path) =
                        open_video_file_dialog(false).and_then(|paths| paths.into_iter().next())
                    {
                        page.reference = path;
                        page.errors.clear();
                    }
                }
            });
        });
        let width = (super::visible_width(ui) - 130.0).max(160.0);
        ui.add_enabled_ui(enabled, |ui| {
            widgets::text_field(
                ui,
                "quality-reference",
                &mut page.reference,
                "原视频文件路径",
                width,
            )
            .on_hover_text("原视频（高质量参考）");
        });
        super::cell(ui, 120.0, 32.0, |ui| {
            ui.add_enabled_ui(!running, |ui| {
                if super::tool_button(ui, "添加对比视频", 120.0).clicked() {
                    if let Some(paths) = open_video_file_dialog(true) {
                        for path in paths {
                            if !page.candidates.iter().any(|item| item.path == path) {
                                page.candidates.push(QualityCandidateUi { path });
                            }
                        }
                        page.errors.clear();
                    }
                }
            });
        });
        super::inline_note(ui, "原文件放最上面的文本框，对比文件放到下方列表");
    });

    // ---- 评测参数（3FUI `Panel2`：标签 130 + 输入 150 + 标签 190 + 输入 150）----
    super::flat_group(ui, |ui| {
        let enabled = !running;
        super::tool_row(ui, |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                super::cell(ui, 130.0, 32.0, |ui| {
                    super::inline_label(ui, "进行评测的长度：");
                });
                super::cell(ui, 150.0, 32.0, |ui| {
                    widgets::text_field(
                        ui,
                        "quality-duration",
                        &mut page.duration,
                        "不写 = 完整全片",
                        150.0,
                    );
                });
                super::cell(ui, 190.0, 32.0, |ui| {
                    super::inline_label(ui, "从指定时间开始评测：");
                });
                super::cell(ui, 150.0, 32.0, |ui| {
                    widgets::text_field(
                        ui,
                        "quality-start",
                        &mut page.start,
                        "不写 = 从头开始",
                        150.0,
                    );
                });
            });
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let label_response = ui.label(
                egui::RichText::new("要评测的项目")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            label_response.on_hover_text(METRIC_REFERENCE);
            // 3FUI 的 HtmlColorLabel 带信息图标；用统一 painter 图标（不依赖 U+24D8 字形）。
            widgets::info_icon(ui, METRIC_REFERENCE);
            ui.add_space(6.0);
            for (index, label) in ["PSNR", "SSIM", "VMAF", "XPSNR"].iter().enumerate() {
                // D：原生 egui::Checkbox 不走 token；统一使用 16px/32 高 ModernCheckBox 实现。
                ui.add_enabled_ui(enabled, |ui| {
                    widgets::param_checkbox(ui, *label, &mut page.metric_flags[index]);
                });
                ui.add_space(10.0);
            }
        });
        // 3FUI 原版把四项经验参考放在「要评测的项目」信息图标 ToolTip 里；
        // 这里同时提供一个可展开的显式入口，内容与 ToolTip 完全一致。
        egui::CollapsingHeader::new("建议参考（四项指标的经验范围）")
            .id_salt("quality-metric-reference")
            .default_open(false)
            .show(ui, |ui| {
                for (index, paragraph) in METRIC_REFERENCE.split("\n\n").enumerate() {
                    widgets::wrapped_label(
                        ui,
                        paragraph,
                        if index == 0 {
                            theme.text
                        } else {
                            theme.text_secondary
                        },
                        theme.font_small,
                    );
                    ui.add_space(4.0);
                }
            });
        ui.add_space(6.0);
        render_model_selector(ui, page, &theme, enabled, &snapshot);
        show_model_check_tip(ui, page);
        ui.add_space(2.0);
        if !page.model_note.is_empty() {
            widgets::wrapped_label(
                ui,
                page.model_note.clone(),
                if page.model_note.contains("警告") {
                    theme.warning
                } else {
                    theme.text_secondary
                },
                theme.font_small,
            );
        }
        if let Some(item) = page.model_items.get(page.model_index) {
            let description = model_description(item);
            if !description.is_empty() {
                let width = ui.available_width();
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_max_width(width);
                        widgets::wrapped_label(
                            ui,
                            description,
                            theme.text_secondary,
                            theme.font_small,
                        );
                    },
                );
            }
        }
    });
    ui.add_space(8.0);

    // ---- 对比文件列表 ----
    super::flat_group(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "对比文件列表");
            widgets::wrapped_label(
                ui,
                "这里放编码之后的文件，原文件放最顶上那个文本框",
                theme.text_secondary,
                theme.font_small,
            );
        });
        ui.add_space(4.0);
        let row_count = page.candidates.len();
        let row_height = theme.table_row_height;
        // 按可用宽度分配列宽，避免窗口较窄时 PSNR/SSIM 等列被挤出右边界。
        // 预留列间距（4 个）+ 滚动条/边框余量，避免 fixed 列总和把卡片边框挤出右边界。
        // 3FUI 列宽：文件 350 / PSNR·SSIM·VMAF·XPSNR 各 80；窄窗按可用宽度等比收缩。
        let available_width = ui.available_width().max(320.0);
        let reserved = 52.0;
        let metric_width = 80.0_f32
            .min((available_width - reserved - 120.0) / 4.0)
            .max(44.0);
        let file_width = (available_width - reserved - metric_width * 4.0).clamp(120.0, 350.0);
        let columns = [
            widgets::TableColumn::fixed("文件", file_width),
            widgets::TableColumn::fixed("PSNR", metric_width),
            widgets::TableColumn::fixed("SSIM", metric_width),
            widgets::TableColumn::fixed("VMAF", metric_width),
            widgets::TableColumn::fixed("XPSNR", metric_width),
        ];
        // 每个指标已有成绩（用于相对颜色）。
        let mut metric_values: [Vec<f64>; 4] = Default::default();
        for file in &snapshot.files {
            for (index, cell) in file.cells.iter().enumerate() {
                if cell.state == QualityCellState::Done {
                    if let Some(value) = cell.summary {
                        if value.is_finite() {
                            metric_values[index].push(value);
                        }
                    }
                }
            }
        }
        let table_width = ui.available_width();
        let ctx = ui.ctx().clone();
        let mut drag_from = page.drag_from;
        let mut drop_to = None;

        #[cfg(test)]
        if crate::layout_probe::is_enabled() {
            if let Ok(mut slot) = TEST_LIST_HEIGHT.lock() {
                *slot = Some(262.0);
            }
        }
        let outcome = ui
            .allocate_ui_with_layout(
                egui::vec2(table_width, 262.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(table_width);
                    widgets::dyn_table_multi(
                        ui,
                        "quality-table",
                        &columns,
                        row_count,
                        row_height,
                        &page.selected_rows,
                        |index, row| {
                            let candidate = match page.candidates.get(index) {
                                Some(candidate) => candidate,
                                None => return,
                            };
                            let file = snapshot
                                .files
                                .iter()
                                .find(|file| file.path == candidate.path);
                            row.col(|ui| {
                                let text = Path::new(&candidate.path)
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| candidate.path.clone());
                                ui.label(egui::RichText::new(text).size(theme.font_small))
                                    .on_hover_text(&candidate.path);
                            });
                            let drag_response = row.response();
                            if drag_response.drag_started() {
                                drag_from = Some(index);
                            }
                            if drag_from.is_some()
                                && drag_response.hovered()
                                && ctx.input(|input| input.pointer.any_released())
                            {
                                drop_to = Some(index);
                            }
                            for (metric_index, metric) in QUALITY_METRICS.iter().enumerate() {
                                row.col(|ui| {
                                    let (text, color) = match file {
                                        None => ("未评测".to_owned(), theme.text_weak),
                                        Some(file) => {
                                            let cell = &file.cells[metric_index];
                                            match cell.state {
                                                QualityCellState::Waiting => {
                                                    ("未评测".to_owned(), theme.text_weak)
                                                }
                                                QualityCellState::Running => (
                                                    if cell.processed_frames > 0 {
                                                        format!("帧 {}", cell.processed_frames)
                                                    } else {
                                                        "处理中".to_owned()
                                                    },
                                                    theme.text,
                                                ),
                                                QualityCellState::Done => match cell.summary {
                                                    Some(value) if value.is_finite() => (
                                                        format_score(*metric, value),
                                                        score_color(
                                                            &metric_values[metric_index],
                                                            value,
                                                            theme,
                                                        ),
                                                    ),
                                                    _ => ("失败".to_owned(), theme.error),
                                                },
                                                QualityCellState::Failed => (
                                                    // 3FUI：非 HDR →「非HDR」、奇数边 →「ERROR」。
                                                    metric_failure_text(
                                                        *metric,
                                                        &cell.error,
                                                        false,
                                                    )
                                                    .to_owned(),
                                                    theme.error,
                                                ),
                                                QualityCellState::Cancelled => {
                                                    ("已取消".to_owned(), theme.warning)
                                                }
                                            }
                                        }
                                    };
                                    let response = ui.label(
                                        egui::RichText::new(text)
                                            .size(theme.font_small)
                                            .color(color),
                                    );
                                    if let Some(file) = file {
                                        let cell = &file.cells[metric_index];
                                        if !cell.error.is_empty() {
                                            response.on_hover_text(&cell.error);
                                        } else if !cell.model_note.is_empty() {
                                            response.on_hover_text(&cell.model_note);
                                        }
                                    }
                                });
                            }
                        },
                    )
                },
            )
            .inner;
        // 表格键盘：↑/↓ 移动当前行并单选；Enter/Space 与单击同义（选中该行）。
        if let Some(moved) = outcome.keyboard_move.or(outcome.activated) {
            page.selected_rows.clear();
            page.selected_rows.insert(moved);
        }
        if let Some(clicked) = outcome.clicked {
            let modifiers = ui.ctx().input(|input| input.modifiers);
            if modifiers.command || modifiers.ctrl {
                if !page.selected_rows.remove(&clicked) {
                    page.selected_rows.insert(clicked);
                }
            } else if modifiers.shift {
                let anchor = page.primary_selected().unwrap_or(clicked);
                let (start, end) = if anchor <= clicked {
                    (anchor, clicked)
                } else {
                    (clicked, anchor)
                };
                page.selected_rows.extend(start..=end);
            } else {
                page.selected_rows.clear();
                page.selected_rows.insert(clicked);
            }
        }
        if let (Some(from), Some(to)) = (drag_from, drop_to) {
            if from != to && from < page.candidates.len() && to < page.candidates.len() {
                let item = page.candidates.remove(from);
                page.candidates.insert(to, item);
                page.selected_rows.clear();
                page.selected_rows.insert(to);
            }
            page.drag_from = None;
        } else {
            page.drag_from = drag_from;
        }
        // 拖拽排序的键盘替代：Alt+↑/↓ 移动当前选中候选（同一顺序语义，选中跟随移动项）。
        if ui.ctx().input(|input| input.modifiers.alt) {
            let alt_up = ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp));
            let alt_down = ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown));
            if alt_up || alt_down {
                if let Some(from) = page.primary_selected() {
                    if let Some(to) = keyboard_move_target(page.candidates.len(), from, alt_up) {
                        let item = page.candidates.remove(from);
                        page.candidates.insert(to, item);
                        page.selected_rows.clear();
                        page.selected_rows.insert(to);
                    }
                }
            }
        }
        if page.candidates.is_empty() {
            widgets::wrapped_label(
                ui,
                "还没有对比文件；点击「添加对比视频」选择编码后的文件",
                theme.text_weak,
                theme.font_small,
            );
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let start_label = if running {
                "取消评测"
            } else {
                "开始评测"
            };
            let start_color = if running { theme.error } else { theme.running };
            let start = ui.add_enabled(
                host().is_some() && (running || !page.model_checking),
                egui::Button::new(egui::RichText::new(start_label).color(start_color))
                    .min_size(egui::vec2(100.0, theme.control_height)),
            );
            if start.clicked() {
                if running {
                    if let Some(state) = &run_state {
                        state.request_cancel();
                    }
                    page.status = "正在取消评测…".to_owned();
                } else if let Some(error) = selected_model_availability_error(page) {
                    // 3FUI `检查Vmaf模型可用性`（Form_v6_集成工具_质量评测.vb:350-355,1196）。
                    page.errors.push(error);
                } else {
                    start_quality_run(app, page, &snapshot, &theme);
                }
            }
            ui.add_space(6.0);
            let enabled = !running;
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new("清除记录").min_size(egui::vec2(100.0, theme.control_height)),
                )
                .clicked()
            {
                if let Some(state) = &run_state {
                    let path = page
                        .primary_selected()
                        .and_then(|index| page.candidates.get(index))
                        .map(|candidate| candidate.path.clone());
                    state.clear_records(path.as_deref());
                }
            }
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new("清除全部").min_size(egui::vec2(100.0, theme.control_height)),
                )
                .clicked()
            {
                if let Some(state) = &run_state {
                    state.clear_records(None);
                }
            }
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new("移除文件").min_size(egui::vec2(100.0, theme.control_height)),
                )
                .clicked()
            {
                let indexes: Vec<usize> = page.selected_rows.iter().copied().collect();
                for index in indexes.into_iter().rev() {
                    if index < page.candidates.len() {
                        let removed = page.candidates.remove(index);
                        if let Some(state) = &run_state {
                            state.remove_file(&removed.path);
                        }
                    }
                }
                page.selected_rows.clear();
            }
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new("移除全部").min_size(egui::vec2(100.0, theme.control_height)),
                )
                .clicked()
            {
                page.candidates.clear();
                page.selected_rows.clear();
                if let Some(state) = &run_state {
                    state.remove_all();
                }
            }
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new("导出记录").min_size(egui::vec2(117.0, theme.control_height)),
                )
                .clicked()
            {
                export_record(page, &snapshot, ui.ctx());
            }
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new("图表窗口").min_size(egui::vec2(100.0, theme.control_height)),
                )
                .clicked()
            {
                page.show_chart = !page.show_chart;
            }
        });
        if !page.status.is_empty() {
            widgets::wrapped_label(
                ui,
                page.status.clone(),
                theme.text_secondary,
                theme.font_small,
            );
        }
        if !page.errors.is_empty() {
            for error in &page.errors {
                widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
            }
        }
    });

    if page.show_chart {
        render_chart_window(ui.ctx(), page, &snapshot, theme);
    }
    render_overwrite_prompt(ui.ctx(), page, &snapshot);
    save_persisted_page(app, page);
}

/// 模型胶囊颜色（V1/V0、4K、观看距离、HFR/HDR、CUDA）。
fn capsule_color(label: &str, theme: &theme::Theme) -> egui::Color32 {
    match label {
        "V1" => theme.accent,
        "V0" => theme.text_secondary,
        "4K" => theme.running,
        "HFR" | "HDR" => theme.paused,
        "CUDA" => theme.completed,
        label if label.ends_with('H') => theme.warning,
        _ => theme.text_weak,
    }
}

/// 在模型行内绘制一个胶囊标签，返回占用宽度。
fn paint_capsule(ui: &egui::Ui, x: &mut f32, y_center: f32, label: &str, theme: &theme::Theme) {
    if label.is_empty() {
        return;
    }
    let font = egui::FontId::proportional((theme.font_small - 1.0).max(10.0));
    let width = 10.0 + label.chars().count() as f32 * 6.6;
    let rect = egui::Rect::from_min_size(egui::pos2(*x, y_center - 9.0), egui::vec2(width, 18.0));
    let color = capsule_color(label, theme);
    ui.painter()
        .rect_filled(rect, 4.0, color.gamma_multiply(0.22));
    ui.painter().rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, color),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font,
        color,
    );
    *x += width + 5.0;
}

/// 模型的胶囊列表（用于按钮/列表行）。
fn model_capsules(item: &VmafModelItem) -> Vec<String> {
    // AUTO 不是具体模型版本，不显示版本胶囊，避免与占位模型名/胶囊混排。
    if item.is_auto {
        return Vec::new();
    }
    if item.is_local {
        return Vec::new();
    }
    let mut capsules = Vec::new();
    if !item.version_label.is_empty() {
        capsules.push(item.version_label.clone());
    }
    if item.is_4k {
        capsules.push("4K".to_owned());
    }
    if !item.viewing_distance.is_empty() {
        capsules.push(item.viewing_distance.clone());
    }
    if item.is_hfr {
        capsules.push("HFR".to_owned());
    }
    if item.is_hdr {
        capsules.push("HDR".to_owned());
    }
    if item.use_cuda {
        capsules.push("CUDA".to_owned());
    }
    capsules
}

/// 弹窗行顺序：先普通模型，再「浏览本地/检查其他模型」入口，最后其他模型（3FUI 检查入口之后）。
fn popup_model_indices(items: &[VmafModelItem]) -> (Vec<usize>, Vec<usize>) {
    let base = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !item.is_other)
        .map(|(index, _)| index)
        .collect();
    let other = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.is_other)
        .map(|(index, _)| index)
        .collect();
    (base, other)
}

/// 模型在按钮/列表行中的显示文本：AUTO 与本地模型用各自的展示文案，
/// 内置模型显示 ffmpeg 模型原名（不把 AUTO 的占位模型名显示出来）。
fn model_row_label(item: &VmafModelItem) -> String {
    if item.is_local || item.is_auto {
        item.display_text()
    } else {
        item.model.label.clone()
    }
}

/// 模型下拉按钮：显示当前选择的胶囊 + 名称 + 箭头。
fn model_selector_button(
    ui: &mut egui::Ui,
    page: &QualityPageState,
    width: f32,
    theme: &theme::Theme,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, theme.control_height),
        egui::Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let hovered = response.hovered();
        ui.painter().rect_filled(rect, 6.0, theme.input_bg);
        ui.painter().rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.0, theme.border),
            egui::StrokeKind::Inside,
        );
        if hovered {
            ui.painter().rect_filled(rect.shrink(1.0), 5.0, theme.hover);
        }
        let item = page.model_items.get(page.model_index);
        let mut x = rect.left() + 8.0;
        let y = rect.center().y;
        if let Some(item) = item {
            for capsule in model_capsules(item) {
                paint_capsule(ui, &mut x, y, &capsule, theme);
            }
            let label = if item.is_local || item.is_auto || item.version_major < 0 {
                item.display_text()
            } else {
                item.model.label.clone()
            };
            let font = egui::FontId::proportional(theme.font_small);
            ui.painter().text(
                egui::pos2(x, y),
                egui::Align2::LEFT_CENTER,
                label,
                font,
                theme.text,
            );
        } else {
            ui.painter().text(
                egui::pos2(x, y),
                egui::Align2::LEFT_CENTER,
                "AUTO",
                egui::FontId::proportional(theme.font_small),
                theme.text,
            );
        }
        let center = egui::pos2(rect.right() - 14.0, rect.center().y);
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(center.x - 4.5, center.y - 2.5),
                egui::pos2(center.x + 4.5, center.y - 2.5),
                egui::pos2(center.x, center.y + 2.5),
            ],
            theme.text_secondary,
            egui::Stroke::NONE,
        ));
    }
    response
}

/// 下拉列表中的一行：胶囊 + 模型名，返回是否点击。
fn model_popup_row(
    ui: &mut egui::Ui,
    item: &VmafModelItem,
    selected: bool,
    width: f32,
    theme: &theme::Theme,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width - 8.0, 26.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter().rect_filled(rect, 4.0, theme.selected);
        } else if response.hovered() {
            ui.painter().rect_filled(rect, 4.0, theme.hover);
        }
        let mut x = rect.left() + 6.0;
        let y = rect.center().y;
        for capsule in model_capsules(item) {
            paint_capsule(ui, &mut x, y, &capsule, theme);
        }
        let label = model_row_label(item);
        ui.painter().text(
            egui::pos2(x, y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(theme.font_small),
            if item.is_non_neg {
                theme.text_secondary
            } else {
                theme.text
            },
        );
    }
    let _ = selected;
    response.clicked()
}

/// 3FUI `检查Vmaf模型可用性`：选中官方目录补充项（运行库未检测到）时开始评测前提示。
fn selected_model_availability_error(page: &QualityPageState) -> Option<String> {
    let item = page.model_items.get(page.model_index)?;
    if item.is_auto || item.is_local || item.is_runtime_detected {
        return None;
    }
    if item.is_hdr {
        return Some(format!(
            "当前 FFmpeg 运行库未检测到模型 {}。此选项来自官方 HDR 模型目录，不代表当前引擎已经支持。请更新具备新 HDR 模型及完整颜色信息传递能力的 FFmpeg/libvmaf 后刷新，或浏览兼容的本地 JSON 模型。",
            item.model.label
        ));
    }
    Some(format!(
        "当前 FFmpeg 运行库未检测到模型 {}。请刷新模型列表或浏览兼容的本地 JSON 模型；目录可见不代表当前引擎已经支持。",
        item.model.label
    ))
}

/// 启动「检查其他 VMAF 模型」（3FUI `刷新Vmaf模型列表Async(True)`：先刷新扫描，再逐模型验证）。
fn start_model_check(page: &mut QualityPageState) {
    if page.model_checking {
        return;
    }
    let Some(host) = host() else {
        return;
    };
    match host.start_vmaf_model_check() {
        Some(state) => {
            page.model_check = Some(state);
            page.model_checking = true;
            page.errors.clear();
            page.status = "正在刷新 VMAF 模型列表…".to_owned();
        }
        None => {
            page.status = "当前运行环境不支持检查其他 VMAF 模型".to_owned();
        }
    }
}

/// 检查结果提示文案（3FUI 逐字）。
#[must_use]
fn model_check_result_text(other_count: usize) -> String {
    if other_count > 0 {
        format!("已找到 {other_count} 个其他 VMAF 模型，已添加到检查入口下方")
    } else {
        "未检测到可用的其他 VMAF 模型".to_owned()
    }
}

/// 按原名追加验证成功的「其他模型」（去重；HDR 前缀标记；3FUI `IsOtherModel=true` 按原名显示）。
fn append_other_models(items: &mut Vec<VmafModelItem>, names: &[String]) -> usize {
    let mut appended = 0usize;
    for name in names {
        // AUTO 的占位 model 值是默认模型名（3FUI AUTO 项的 ModelValue 为 "AUTO"），不参与去重。
        if items
            .iter()
            .filter(|item| !item.is_auto)
            .any(|item| item.model.label.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let is_hdr = name.to_ascii_lowercase().starts_with("hdr_vmaf_");
        items.push(VmafModelItem {
            model: VmafModel::builtin(name.clone()),
            version_major: -1,
            version_label: String::new(),
            viewing_distance: String::new(),
            is_4k: false,
            is_hdr,
            is_hfr: false,
            is_non_neg: false,
            is_runtime_detected: true,
            use_cuda: false,
            is_local: false,
            is_auto: false,
            is_other: true,
        });
        appended += 1;
    }
    appended
}

/// 轮询「检查其他 VMAF 模型」：完成后重建候选（保留本地/当前选择）并按原名追加验证成功的模型。
fn poll_model_check(_app: &AppState, page: &mut QualityPageState) {
    let Some(state) = page.model_check.clone() else {
        return;
    };
    let snapshot = state.snapshot();
    if !snapshot.finished {
        if snapshot.running {
            page.status = format!(
                "正在检查其他 VMAF 模型 {}/{}：{}",
                snapshot.checked, snapshot.total, snapshot.current_model
            );
        }
        return;
    }
    page.model_check = None;
    page.model_checking = false;
    // 宿主检查线程已用最新扫描结果覆盖缓存；清空本地缓存强制重建候选。
    page.model_names.clear();
    rebuild_models(page);
    apply_model_check_snapshot(page, &snapshot);
}

/// 应用检查完成快照：取消/失败提示；成功则追加其他模型并保留原选择（便于单测）。
fn apply_model_check_snapshot(page: &mut QualityPageState, snapshot: &VmafModelCheckSnapshot) {
    if snapshot.cancelled {
        // 取消：不追加已通过的部分结果（3FUI 取消语义）。
        page.status = "已取消检查其他 VMAF 模型".to_owned();
        page.model_check_tip = Some((
            "已取消检查其他 VMAF 模型".to_owned(),
            std::time::Instant::now(),
        ));
        return;
    }
    if let Some(error) = snapshot.error.clone() {
        let text = format!("检查其他 VMAF 模型失败：{error}");
        page.status = text.clone();
        page.model_check_tip = Some((text, std::time::Instant::now()));
        return;
    }
    let previous = page.model_items.get(page.model_index).cloned();
    append_other_models(&mut page.model_items, &snapshot.other_models);
    // 3FUI `FindModelIndex(previousModel, previousCuda)`：按 label+CUDA 恢复原选择。
    if let Some(previous) = previous {
        if let Some(index) = page.model_items.iter().position(|item| {
            item.is_local == previous.is_local
                && item.use_cuda == previous.use_cuda
                && item.model.label.eq_ignore_ascii_case(&previous.model.label)
        }) {
            page.model_index = index;
        }
    }
    let text = model_check_result_text(snapshot.other_models.len());
    page.status = text.clone();
    page.model_check_tip = Some((text, std::time::Instant::now()));
}

/// 结果浮动提示：锚定模型选择控件、3000ms、最大宽度 520（3FUI `Vmaf检查结果提示最大宽度`）。
fn show_model_check_tip(ui: &egui::Ui, page: &mut QualityPageState) {
    let Some((text, created_at)) = page.model_check_tip.clone() else {
        return;
    };
    if created_at.elapsed() >= std::time::Duration::from_millis(3000) {
        page.model_check_tip = None;
        return;
    }
    let theme = theme::current(ui.ctx());
    let anchor = page.model_anchor.unwrap_or_else(|| ui.max_rect());
    let width = 520.0_f32.min(ui.available_width().max(200.0));
    let position = egui::pos2(anchor.left(), anchor.bottom() + 6.0);
    egui::Area::new(egui::Id::unique("quality-model-check-tip"))
        .order(egui::Order::Foreground)
        .fixed_pos(position)
        .show(ui.ctx(), |ui| {
            ui.set_max_width(width);
            egui::Frame::NONE
                .fill(theme.translucent_card())
                .stroke(egui::Stroke::new(1.0, theme.accent))
                .corner_radius(theme.corner_md())
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(&text)
                            .size(theme.font_small)
                            .color(theme.text),
                    );
                });
        });
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(100));
}

#[cfg(test)]
pub(crate) static TEST_LIST_HEIGHT: std::sync::Mutex<Option<f32>> = std::sync::Mutex::new(None);

/// VMAF 模型/子采样/Pooling 选择（3FUI `Panel5` 标签行 + `Panel4` 控件行）。
///
/// 标签行：选择 VMAF 模型（覆盖刷新 + 模型）| SubSample 132 | Pooling 150；
/// 控件行：刷新 60 | 模型 Fill | SubSample 132 | Pooling 150。
fn render_model_selector(
    ui: &mut egui::Ui,
    page: &mut QualityPageState,
    theme: &theme::Theme,
    enabled: bool,
    _snapshot: &QualityRunSnapshot,
) {
    const GAP: f32 = 10.0;
    const REFRESH_WIDTH: f32 = 60.0;
    const SUBSAMPLE_WIDTH: f32 = 132.0;
    const POOLING_WIDTH: f32 = 150.0;
    let model_width =
        (super::visible_width(ui) - REFRESH_WIDTH - SUBSAMPLE_WIDTH - POOLING_WIDTH - GAP * 3.0)
            .max(160.0);
    // 标签行（3FUI `HtmlColorLabel` 行，高 25/30）。
    super::label_row(ui, |ui| {
        super::cell(ui, REFRESH_WIDTH + model_width + GAP, 25.0, |ui| {
            ui.label(
                egui::RichText::new("选择 VMAF 模型")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            )
            .on_hover_text(VMAF_MODEL_TOOLTIP);
        });
        super::cell(ui, SUBSAMPLE_WIDTH, 25.0, |ui| {
            ui.label(
                egui::RichText::new("SubSample")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
        });
        super::cell(ui, POOLING_WIDTH, 25.0, |ui| {
            ui.label(
                egui::RichText::new("Pooling")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
        });
    });
    // 控件行(3FUI `Panel4`)。
    super::tool_row(ui, |ui| {
        super::cell(ui, REFRESH_WIDTH, 32.0, |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                if ui
                    .add_sized(
                        egui::vec2(REFRESH_WIDTH, theme.control_height),
                        egui::Button::new("刷新"),
                    )
                    .on_hover_text("刷新 VMAF 模型列表，并逐个检查运行库中未列出的其他模型")
                    .clicked()
                {
                    start_model_check(page);
                }
            });
        });
        let mut open_local = false;
        super::cell(ui, model_width, 32.0, |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                let response = model_selector_button(ui, page, model_width, theme);
                page.model_anchor = Some(response.rect);
                egui::Popup::menu(&response)
                    .id(ui.make_persistent_id("quality-model-popup"))
                    .width(model_width)
                    .show(|ui| {
                        ui.set_min_width(model_width);
                        egui::ScrollArea::vertical()
                            .max_height(320.0)
                            .show(ui, |ui| {
                                let (base_indices, other_indices) =
                                    popup_model_indices(&page.model_items);
                                for index in base_indices {
                                    let item = &page.model_items[index];
                                    let selected = page.model_index == index;
                                    if model_popup_row(ui, item, selected, model_width, theme) {
                                        page.model_index = index;
                                        page.model_note.clear();
                                        ui.close();
                                    }
                                }
                                ui.separator();
                                if ui.button("浏览本地模型文件 …").clicked() {
                                    open_local = true;
                                    ui.close();
                                }
                                if ui.button("本地 FFmpeg 的其他 VMAF 模型").clicked() {
                                    start_model_check(page);
                                    ui.close();
                                }
                                // 3FUI：验证通过的其他模型插入「检查入口」之后（列表末尾），按原名显示。
                                if !other_indices.is_empty() {
                                    ui.separator();
                                    for index in other_indices {
                                        let item = &page.model_items[index];
                                        let selected = page.model_index == index;
                                        if model_popup_row(ui, item, selected, model_width, theme) {
                                            page.model_index = index;
                                            page.model_note.clear();
                                            ui.close();
                                        }
                                    }
                                }
                            });
                    });
            });
        });
        super::cell(ui, SUBSAMPLE_WIDTH, 32.0, |ui| {
            let mut subsample = page.subsample_index.min(SUBSAMPLE_OPTIONS.len() - 1);
            ui.add_enabled_ui(enabled, |ui| {
                egui::ComboBox::from_id_salt("quality-subsample")
                    .width(SUBSAMPLE_WIDTH)
                    .selected_text(SUBSAMPLE_OPTIONS[subsample])
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, theme);
                        for (index, value) in SUBSAMPLE_OPTIONS.iter().enumerate() {
                            ui.selectable_value(&mut subsample, index, *value);
                        }
                    });
            });
            page.subsample_index = subsample;
        });
        super::cell(ui, POOLING_WIDTH, 32.0, |ui| {
            let mut pool = page.pool_index.min(POOL_OPTIONS.len() - 1);
            ui.add_enabled_ui(enabled, |ui| {
                egui::ComboBox::from_id_salt("quality-pool")
                    .width(POOLING_WIDTH)
                    .selected_text(POOL_LABELS[pool])
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, theme);
                        for (index, label) in POOL_LABELS.iter().enumerate() {
                            ui.selectable_value(&mut pool, index, *label);
                        }
                    });
            });
            page.pool_index = pool;
        });
        // 项目扩展：检查其他 VMAF 模型时的取消按钮（3FUI 无此按钮）。
        if page.model_checking {
            super::cell(ui, REFRESH_WIDTH + 10.0, 32.0, |ui| {
                if ui
                    .add_sized(
                        egui::vec2(REFRESH_WIDTH, theme.control_height),
                        egui::Button::new("取消"),
                    )
                    .on_hover_text("取消检查其他 VMAF 模型")
                    .clicked()
                {
                    if let Some(host) = host() {
                        host.cancel_vmaf_model_check();
                    }
                }
            });
        }
        if open_local {
            if let Some(path) = rfd::FileDialog::new()
                .add_filter("VMAF 模型 JSON 文件", &["json"])
                .add_filter("所有文件", &["*"])
                .pick_file()
            {
                let item = VmafModelItem::local(path);
                page.local_models.push(item.clone());
                page.model_items.push(item);
                page.model_index = page.model_items.len() - 1;
                page.model_note.clear();
            }
        }
    });
}

/// 统计待评测文件/指标中已有成绩的数量（3FUI 覆盖成绩询问用）。
fn count_existing_results(
    snapshot: &QualityRunSnapshot,
    candidates: &[String],
    metrics: &[QualityMetric],
) -> usize {
    snapshot
        .files
        .iter()
        .filter(|file| candidates.contains(&file.path))
        .map(|file| {
            metrics
                .iter()
                .filter(|metric| file.cells[metric_index(**metric)].state == QualityCellState::Done)
                .count()
        })
        .sum()
}

/// 提交已准备好的评测（`preserve_existing` 对应「不覆盖」）。
fn submit_prepared_run(
    page: &mut QualityPageState,
    prepared: PreparedQualityRun,
    preserve_existing: bool,
) {
    let commands = if preserve_existing {
        let snapshot = host()
            .and_then(|host| host.quality_run_state())
            .map(|state| state.snapshot())
            .unwrap_or_default();
        prepared
            .commands
            .iter()
            .filter(|command| {
                let path = command.candidate.to_string_lossy().into_owned();
                let file = snapshot.files.iter().find(|file| file.path == path);
                let cell = file.map(|file| &file.cells[metric_index(command.metric)]);
                !matches!(cell.map(|cell| cell.state), Some(QualityCellState::Done))
            })
            .cloned()
            .collect::<Vec<_>>()
    } else {
        prepared.commands.clone()
    };
    if commands.is_empty() {
        page.status = "选中的项目都已有成绩，无需重复评测".to_owned();
        return;
    }
    let submitted = host()
        .map(|host| {
            host.submit_quality_run(prepared.job, commands, prepared.note, preserve_existing)
        })
        .unwrap_or_else(|| Err("工具运行器不可用".to_owned()));
    match submitted {
        Ok(()) => page.status = "开始评测…".to_owned(),
        Err(error) => page.errors.push(error),
    }
}

/// 覆盖已有成绩询问窗口（3FUI：确认覆盖 / 不覆盖 / 取消）。
fn render_overwrite_prompt(
    ctx: &egui::Context,
    page: &mut QualityPageState,
    snapshot: &QualityRunSnapshot,
) {
    let Some(prepared) = page.pending_run.clone() else {
        return;
    };
    let mut action: Option<u8> = None;
    widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-quality-overwrite-window"),
        "覆盖已有成绩",
    )
    .resizable(false)
    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
    .show(ctx, |ui| {
        ui.label(format!(
            "检测到 {} 个已勾选项目已经有成绩，请选择是否覆盖已有对应成绩。",
            prepared.existing
        ));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if widgets::primary_button(ui, "确认覆盖").clicked() {
                action = Some(0);
            }
            if ui.button("不覆盖（只跑缺失项）").clicked() {
                action = Some(1);
            }
            if ui.button("取消").clicked() {
                action = Some(2);
            }
        });
        let _ = snapshot;
    });
    match action {
        Some(0) => {
            page.pending_run = None;
            submit_prepared_run(page, prepared, false);
        }
        Some(1) => {
            page.pending_run = None;
            submit_prepared_run(page, prepared, true);
        }
        Some(2) => {
            page.pending_run = None;
            page.status = "已取消（保留已有成绩）".to_owned();
        }
        _ => {}
    }
}

/// VMAF 模型准备结果（3FUI `开始评测Async` 的 AUTO/手动模型分支）。
#[derive(Debug, Default)]
struct PreparedVmafModel {
    /// 选中的具体模型（准备失败时可能为 `None`）。
    model: Option<VmafModel>,
    /// 是否使用 `libvmaf_cuda`。
    vmaf_cuda: bool,
    /// AUTO/手动模型说明。
    note: String,
    /// 准备失败原因（3FUI `本轮Vmaf错误`，形如 `VMAF 模型准备失败：...`）。
    error: Option<String>,
}

/// 准备 VMAF 模型：AUTO 选型/本地模型校验失败时返回错误而不是中止整轮评测。
fn prepare_vmaf_model(
    page: &QualityPageState,
    width: u32,
    height: u32,
    fps: f64,
    is_hdr: bool,
) -> PreparedVmafModel {
    let Some(selected) = page.model_items.get(page.model_index).cloned() else {
        return PreparedVmafModel {
            error: Some("VMAF 模型准备失败：请选择 VMAF 模型。".to_owned()),
            ..PreparedVmafModel::default()
        };
    };
    if selected.is_local {
        let path = Path::new(&selected.model.label);
        if !path.is_file()
            || !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        {
            return PreparedVmafModel {
                model: Some(selected.model),
                vmaf_cuda: selected.use_cuda,
                error: Some(
                    "VMAF 模型准备失败：本地 VMAF 模型文件不存在或不是 JSON 文件".to_owned(),
                ),
                ..PreparedVmafModel::default()
            };
        }
    }
    if selected.is_auto {
        return match select_auto_vmaf_model(&page.model_items, width, height, fps, is_hdr) {
            Ok((item, note)) => PreparedVmafModel {
                model: Some(item.model),
                vmaf_cuda: item.use_cuda,
                note,
                error: None,
            },
            Err(error) => PreparedVmafModel {
                error: Some(format!("VMAF 模型准备失败：{error}")),
                ..PreparedVmafModel::default()
            },
        };
    }
    let mut note = format!("手动模型：{}", selected.model.label);
    if selected.use_cuda {
        note.push_str(" · CUDA");
    }
    if fps > 60.0 && selected.version_major == 1 {
        note.push_str(
            "；HFR 比普通版更合理，但已超出其明确的约 50/60 fps 校准区间，结果仅供参考。",
        );
    }
    PreparedVmafModel {
        model: Some(selected.model),
        vmaf_cuda: selected.use_cuda,
        note,
        error: None,
    }
}

/// 质量评测中间产物（stats/JSON）目录：`<data>/tmp/tools/quality/run-<run_id>`。
///
/// 便携版：运行时临时文件统一落在数据目录的运行时临时区（[`DataPaths::tmp_dir`]），
/// 不写系统 `%TEMP%`。stats 是中间产物（core 解析后结果写入 `QualityPage.json`），
/// 目录可随 `<data>/tmp` 的过期清理一并回收。
fn quality_stats_dir(data: &DataPaths, run_id: u128) -> PathBuf {
    tmp_dir(data).join("quality").join(format!("run-{run_id}"))
}

/// 开始一轮评测：验证、探测媒体、AUTO 模型、规划命令、提交宿主。
fn start_quality_run(
    app: &AppState,
    page: &mut QualityPageState,
    snapshot: &QualityRunSnapshot,
    _theme: &theme::Theme,
) {
    page.errors.clear();
    page.commands.clear();
    page.job = None;
    page.status.clear();
    let result = (|| -> Result<(QualityJob, Vec<QualityCommand>, String), String> {
        let reference = page.reference.trim().to_owned();
        if reference.is_empty() {
            return Err("请先选择原视频".to_owned());
        }
        if !Path::new(&reference).is_file() {
            return Err("原视频文件不存在".to_owned());
        }
        if page.candidates.is_empty() {
            return Err("请先添加对比文件".to_owned());
        }
        let metrics = page.selected_metrics();
        if metrics.is_empty() {
            return Err("请至少选择一个评测项目".to_owned());
        }
        let start = match page.start.trim() {
            "" => 0.0,
            text => parse_time_seconds(text)
                .ok_or_else(|| "开始时间格式无效，可填写秒数、分:秒 或 时:分:秒".to_owned())?,
        };
        let duration = match page.duration.trim() {
            "" => None,
            text => Some(
                parse_time_seconds(text)
                    .filter(|value| *value > 0.0)
                    .ok_or_else(|| "评测长度格式无效，可填写秒数、分:秒 或 时:分:秒".to_owned())?,
            ),
        };
        let host = host().ok_or_else(|| "工具运行器不可用".to_owned())?;
        let reference_media = host
            .probe_media(Path::new(&reference))
            .map_err(|error| format!("读取原视频媒体信息失败：{error}"))?;
        let reference_video = reference_media
            .primary_video()
            .ok_or_else(|| "原视频没有视频流".to_owned())?;
        let width = reference_video.width.unwrap_or(0);
        let height = reference_video.height.unwrap_or(0);
        let fps = reference_video.frame_rate().unwrap_or(0.0);
        let is_hdr = is_hdr_transfer(reference_video.color_transfer.as_deref());

        // 3FUI：若列表中有选中项，从选中项开始评测（选中项及之后）。
        let start_index = page
            .primary_selected()
            .filter(|index| *index < page.candidates.len())
            .unwrap_or(0);
        let pending_candidates = &page.candidates[start_index..];
        let mut candidates = Vec::with_capacity(pending_candidates.len());
        for candidate in pending_candidates {
            let media = host
                .probe_media(Path::new(&candidate.path))
                .map_err(|error| {
                    format!("读取对比文件媒体信息失败（{}）：{error}", candidate.path)
                })?;
            candidates.push(QualityCandidate::new(
                PathBuf::from(&candidate.path),
                Some(media),
            ));
        }
        // 3FUI 原版对两路各写自己的源帧率 -r；帧率不同时逐帧指标可能偏低。
        // 这里只做提示，不改变命令（与 3FUI 完全一致）。
        let mut frame_rate_note = None;
        for candidate in &candidates {
            let candidate_rate = candidate
                .media
                .as_ref()
                .and_then(|media| media.primary_video())
                .and_then(|video| video.frame_rate())
                .unwrap_or(0.0);
            if candidate_rate > 0.0 && fps > 0.0 && (candidate_rate - fps).abs() > 0.01 {
                frame_rate_note = Some(format!(
                    "；两路帧率不同（候选 {candidate_rate:.2} / 参考 {fps:.2}），按两路各自帧率逐帧对比，PSNR/SSIM 可能偏低"
                ));
                break;
            }
        }

        // 3FUI `2b7cbd5`：AUTO/模型准备失败只把 VMAF 项标失败，其他指标继续跑；
        // 只有真正构建命令失败（非 VMAF 特有）才中止整轮。
        let mut note = String::new();
        let mut model = None;
        let mut vmaf_cuda = false;
        let mut model_error = None;
        if metrics.contains(&QualityMetric::Vmaf) {
            let prepared = prepare_vmaf_model(page, width, height, fps, is_hdr);
            note = prepared.note;
            model = prepared.model;
            vmaf_cuda = prepared.vmaf_cuda;
            model_error = prepared.error;
            if let Some(error) = &model_error {
                note = error.clone();
            }
        }
        if let Some(extra) = frame_rate_note {
            note.push_str(&extra);
        }
        page.model_note = note.clone();
        let stats_dir = quality_stats_dir(&app.data, now_millis());
        std::fs::create_dir_all(&stats_dir)
            .map_err(|error| format!("无法创建质量评测临时目录：{error}"))?;
        let job = QualityJob {
            reference: PathBuf::from(&reference),
            reference_media: Some(reference_media),
            candidates,
            metrics,
            model,
            subsample: SUBSAMPLE_OPTIONS[page.subsample_index.min(SUBSAMPLE_OPTIONS.len() - 1)]
                .parse()
                .unwrap_or(1),
            pool: POOL_OPTIONS[page.pool_index.min(POOL_OPTIONS.len() - 1)],
            start,
            duration,
            stats_dir,
            threads: None,
            vmaf_cuda,
        };
        let commands = plan_jobs_with_vmaf_error(&job, model_error.as_deref())
            .map_err(|error| error.to_string())?;
        Ok((job, commands, note))
    })();
    match result {
        Ok((job, commands, note)) => {
            let candidate_paths: Vec<String> = job
                .candidates
                .iter()
                .map(|candidate| candidate.path.to_string_lossy().into_owned())
                .collect();
            page.commands = commands.clone();
            page.job = Some(job.clone());
            let existing =
                count_existing_results(snapshot, &candidate_paths, &page.selected_metrics());
            let prepared = PreparedQualityRun {
                job,
                commands,
                note,
                existing,
            };
            if existing > 0 {
                page.pending_run = Some(prepared);
            } else {
                submit_prepared_run(page, prepared, false);
            }
        }
        Err(error) => page.errors.push(error),
    }
}

/// 当前毫秒时间戳（用于每轮评测的独立临时目录）。
fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// 文件选择器：`multiple=false` 单选原视频；true 多选对比视频。
fn open_video_file_dialog(multiple: bool) -> Option<Vec<String>> {
    let mut dialog = rfd::FileDialog::new()
        .add_filter(
            "视频文件",
            &["mp4", "mkv", "webm", "mov", "avi", "ts", "m2ts", "flv"],
        )
        .add_filter("所有文件", &["*"]);
    if multiple {
        dialog = dialog.set_title("添加对比视频");
        let paths = dialog.pick_files()?;
        Some(
            paths
                .into_iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        )
    } else {
        dialog = dialog.set_title("选择原视频");
        dialog
            .pick_file()
            .map(|path| vec![path.to_string_lossy().into_owned()])
    }
}

/// 导出 3FUI 风格的评测记录（格式/字段对齐 `生成当前列表导出记录`）。
fn export_record(page: &QualityPageState, snapshot: &QualityRunSnapshot, ctx: &egui::Context) {
    let now = std::time::SystemTime::now();
    let text = export_text(
        page,
        snapshot,
        &ffmpegfreeui_rs_core::tools::local_datetime_text(now),
    );
    let file_name = format!(
        "quality_report_{}.txt",
        ffmpegfreeui_rs_core::tools::local_compact_datetime_text(now)
    );
    let path = rfd::FileDialog::new()
        .set_file_name(file_name)
        .add_filter("文本文档", &["txt"])
        .save_file();
    match path {
        Some(path) => {
            if let Err(error) = std::fs::write(&path, &text) {
                ctx.copy_text(text.clone());
                let _ = error;
            }
        }
        None => ctx.copy_text(text),
    }
}

/// 3FUI `生成当前列表导出记录` 文本（导出时间由调用方给定，便于测试）。
fn export_text(
    page: &QualityPageState,
    snapshot: &QualityRunSnapshot,
    exported_at: &str,
) -> String {
    let mut text = String::new();
    text.push_str("ffmpegfreeui-rs 质量评测记录\n");
    text.push_str(&format!("导出时间：{exported_at}\n"));
    text.push_str(&format!("原视频：{}\n", page.reference.trim()));
    text.push_str("当前文件列表：\n");
    let actual_model = page
        .model_items
        .get(page.model_index)
        .map(|item| {
            if item.is_auto {
                String::new()
            } else {
                match &item.model.source {
                    ffmpegfreeui_rs_core::tools::quality::VmafModelSource::Builtin(version) => {
                        version.clone()
                    }
                    ffmpegfreeui_rs_core::tools::quality::VmafModelSource::File(path) => {
                        path.to_string_lossy().into_owned()
                    }
                }
            }
        })
        .unwrap_or_default();
    for candidate in &page.candidates {
        text.push_str(&format!("文件：{}\n", candidate.path));
        let file = snapshot
            .files
            .iter()
            .find(|file| file.path == candidate.path);
        text.push_str(&format!(
            "状态：{}\n",
            file.map(|file| export_status(file.state))
                .unwrap_or("未评测")
        ));
        for (index, metric) in QUALITY_METRICS.iter().enumerate() {
            let cell = file.and_then(|file| file.cells.get(index));
            let value = match cell {
                Some(cell) => export_metric_value(*metric, cell),
                None => "未评测".to_owned(),
            };
            text.push_str(&format!("  {}：{value}\n", metric.label()));
            if *metric == QualityMetric::Vmaf {
                if !actual_model.is_empty() {
                    text.push_str(&format!("  实际模型：{actual_model}\n"));
                }
                if !snapshot.note.trim().is_empty() {
                    text.push_str(&format!("  模型说明：{}\n", snapshot.note.trim()));
                }
            }
        }
        text.push('\n');
    }
    text
}

/// 文件状态文本（3FUI `文件数据.状态`）。
fn export_status(state: QualityCellState) -> &'static str {
    match state {
        QualityCellState::Waiting => "未评测",
        QualityCellState::Running => "处理中",
        QualityCellState::Done => "完成",
        QualityCellState::Failed => "失败",
        QualityCellState::Cancelled => "已取消",
    }
}

/// 单项指标导出文本（成功分数 / 失败原因 / 未评测）。
fn export_metric_value(metric: QualityMetric, cell: &QualityCellSnapshot) -> String {
    match cell.state {
        QualityCellState::Done => cell
            .summary
            .map(|value| format_score(metric, value))
            .unwrap_or_else(|| "失败".to_owned()),
        QualityCellState::Failed => {
            let error = cell.error.trim();
            // 3FUI `格式化指标记录`：状态词 + 完整原因（非 HDR 显示「非HDR」，奇数边记为「失败」）。
            let label = metric_failure_text(metric, error, true);
            if error.is_empty() {
                label.to_owned()
            } else {
                format!("{label}，{error}")
            }
        }
        QualityCellState::Cancelled => "已取消".to_owned(),
        QualityCellState::Running => "处理中".to_owned(),
        QualityCellState::Waiting => "未评测".to_owned(),
    }
}

/// 质量评测图表窗口（对齐 3FUI「质量评测图表」）。
fn render_chart_window(
    ctx: &egui::Context,
    page: &mut QualityPageState,
    snapshot: &QualityRunSnapshot,
    theme: theme::Theme,
) {
    let mut open = page.show_chart;
    widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-quality-chart-window"),
        "质量评测图表",
    )
    .open(&mut open)
    .default_size(egui::vec2(960.0, 560.0))
    .min_size(egui::vec2(720.0, 420.0))
    .show(ctx, |ui| {
        ui.horizontal(|ui| {
            for (index, label) in ["PSNR", "SSIM", "VMAF", "XPSNR"].iter().enumerate() {
                ui.selectable_value(&mut page.chart_metric, index, *label);
            }
            ui.add_space(12.0);
            if ui.small_button("－").on_hover_text("缩小").clicked() {
                page.chart_zoom = (page.chart_zoom / 1.5).max(1.0);
                if page.chart_zoom <= 1.0 {
                    page.chart_offset = 0.0;
                }
            }
            if ui.small_button("＋").on_hover_text("放大").clicked() {
                page.chart_zoom = (page.chart_zoom * 1.5).min(50.0);
            }
            if ui.small_button("重置").clicked() {
                page.chart_zoom = 1.0;
                page.chart_offset = 0.0;
            }
            ui.label(
                egui::RichText::new(format!("{:.1}×（滚轮缩放 / 拖动平移）", page.chart_zoom))
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
        });
        ui.add_space(4.0);
        let metric = QUALITY_METRICS[page.chart_metric.min(3)];
        let series: Vec<ChartSeries> = snapshot
            .files
            .iter()
            .filter_map(|file| {
                let cell = &file.cells[metric_index(metric)];
                if cell.frames.len() < 2 {
                    return None;
                }
                let name = Path::new(&file.path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.path.clone());
                Some((
                    name,
                    cell.summary.unwrap_or(f64::NAN),
                    cell.frames.clone(),
                    file.fps,
                    file.start_seconds,
                ))
            })
            .collect();
        if series.is_empty() {
            widgets::wrapped_label(ui, "暂无帧级数据", theme.text_weak, theme.font_small);
            return;
        }
        multi_line_chart(
            ui,
            &series,
            metric,
            theme,
            &mut page.chart_zoom,
            &mut page.chart_offset,
        );
    });
    page.show_chart = open;
}

/// 图表序列：文件名、汇总值、逐帧数据、帧率、起始秒数。
type ChartSeries = (String, f64, Vec<(u32, f64)>, f64, f64);

/// 帧号 + 帧率/起始时间 → `HH:MM:SS.mmm`。
fn frame_timestamp(frame: u32, fps: f64, start_seconds: f64) -> String {
    if !fps.is_finite() || fps <= 0.0 || !start_seconds.is_finite() {
        return "未知".to_owned();
    }
    let seconds = start_seconds.max(0.0) + f64::from(frame) / fps;
    if !seconds.is_finite() || seconds >= 359_999.0 {
        return "未知".to_owned();
    }
    let total_ms = (seconds * 1000.0).round() as u64;
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms / 60_000) % 60;
    let secs = (total_ms / 1000) % 60;
    let millis = total_ms % 1000;
    format!("{hours:02}:{minutes:02}:{secs:02}.{millis:03}")
}

/// 多文件折线图（颜色顺序与 3FUI 图表一致；支持滚轮缩放/拖动/悬浮帧提示）。
fn multi_line_chart(
    ui: &mut egui::Ui,
    series: &[ChartSeries],
    metric: QualityMetric,
    theme: theme::Theme,
    zoom: &mut f32,
    offset: &mut f32,
) {
    let colors = theme.chart_series();
    ui.horizontal_wrapped(|ui| {
        for (index, (name, summary, _, fps, start)) in series.iter().enumerate() {
            let color = colors[index % colors.len()];
            ui.label(egui::RichText::new("■").color(color).size(theme.font_small));
            let text = if summary.is_finite() {
                format!("{name}（{}）", format_score(metric, *summary))
            } else {
                name.clone()
            };
            let _ = ui.label(
                egui::RichText::new(text)
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            let _ = (fps, start);
        }
    });
    ui.add_space(4.0);
    let width = ui.available_width().max(200.0);
    let height = 400.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
    let ctx = ui.ctx().clone();
    let max_frame = series
        .iter()
        .map(|(_, _, frames, _, _)| frames.last().map(|(frame, _)| *frame).unwrap_or(0))
        .max()
        .unwrap_or(1)
        .max(1);
    let total = f64::from(max_frame + 1);
    // 缩放：以当前视野中心为锚点。
    let old_span = total / f64::from((*zoom).max(1.0));
    let old_from = f64::from(*offset) * (total - old_span).max(0.0);
    if response.hovered() {
        let scroll =
            ctx.input(|input| input.smooth_scroll_delta.y + input.zoom_delta() * 10.0 - 10.0);
        if scroll.abs() > 0.01 {
            let factor = if scroll > 0.0 { 1.15 } else { 1.0 / 1.15 };
            *zoom = (*zoom * factor).clamp(1.0, 50.0);
            let new_span = total / f64::from(*zoom);
            let center = old_from + old_span / 2.0;
            let new_from = (center - new_span / 2.0).clamp(0.0, (total - new_span).max(0.0));
            *offset = if total > new_span {
                (new_from / (total - new_span)) as f32
            } else {
                0.0
            };
        }
    }
    let span = total / f64::from((*zoom).max(1.0));
    let max_offset = (total - span).max(0.0);
    let from = (f64::from(*offset) * max_offset).clamp(0.0, max_offset);
    let to = from + span;
    if response.dragged() {
        let delta = ctx.input(|input| input.pointer.delta().x);
        if max_offset > 0.0 && delta.abs() > 0.0 {
            let moved = -f64::from(delta) / f64::from(rect.width()).max(1.0) * span;
            let new_from = (from + moved).clamp(0.0, max_offset);
            *offset = (new_from / max_offset) as f32;
        }
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, theme.corner_md(), theme.chart_bg);
    let chart = rect.shrink2(egui::vec2(56.0, 24.0));
    let y_range: (f64, f64) = if metric == QualityMetric::Ssim {
        (0.0, 1.0)
    } else if metric == QualityMetric::Vmaf {
        (0.0, 100.0)
    } else {
        let values: Vec<f64> = series
            .iter()
            .flat_map(|(_, _, frames, _, _)| frames.iter().map(|(_, value)| *value))
            .filter(|value| value.is_finite())
            .collect();
        let min = values.iter().copied().fold(f64::INFINITY, f64::min);
        let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let min = if min.is_finite() {
            min.floor().max(0.0)
        } else {
            0.0
        };
        let max = if max.is_finite() {
            max.ceil().max(min + 1.0)
        } else {
            100.0
        };
        (min, max)
    };
    let x_of = |frame: f64| chart.left() + ((frame - from) / span) as f32 * chart.width();
    let y_of = |value: f64| {
        let ratio = ((value - y_range.0) / (y_range.1 - y_range.0)).clamp(0.0, 1.0);
        chart.bottom() - ratio as f32 * chart.height()
    };
    for step in 0..=4 {
        let value = y_range.0 + (y_range.1 - y_range.0) * step as f64 / 4.0;
        let y = y_of(value);
        painter.hline(chart.x_range(), y, egui::Stroke::new(1.0, theme.chart_grid));
        painter.text(
            egui::pos2(chart.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            if metric == QualityMetric::Ssim {
                format!("{value:.2}")
            } else {
                format!("{value:.0}")
            },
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
        format!("第 {} 帧", from.round() as u64),
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
    painter.text(
        egui::pos2(chart.right(), chart.bottom() + 4.0),
        egui::Align2::RIGHT_TOP,
        format!("第 {} 帧", to.round() as u64),
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
    for (index, (_, _, frames, _, _)) in series.iter().enumerate() {
        let color = colors[index % colors.len()];
        let points: Vec<egui::Pos2> = frames
            .iter()
            .filter(|(frame, value)| {
                value.is_finite() && f64::from(*frame) >= from && f64::from(*frame) <= to
            })
            .map(|(frame, value)| egui::pos2(x_of(f64::from(*frame)), y_of(*value)))
            .collect();
        if points.len() >= 2 {
            painter.add(egui::Shape::line(
                points,
                egui::Stroke::new(theme.chart_line_width, color),
            ));
        }
    }
    // 悬浮：白色/彩色圆点 + 帧号/时间戳/分数提示。
    if let Some(pointer) = ctx
        .pointer_hover_pos()
        .filter(|pointer| chart.contains(*pointer))
    {
        let frame = from + f64::from((pointer.x - chart.left()) / chart.width()) * span;
        let frame = frame.clamp(0.0, f64::from(max_frame)) as u32;
        painter.vline(
            pointer.x,
            chart.y_range(),
            egui::Stroke::new(1.0, theme.chart_crosshair),
        );
        let mut lines: Vec<(egui::Color32, String)> = Vec::new();
        for (index, (name, _, frames, fps, start)) in series.iter().enumerate() {
            let color = colors[index % colors.len()];
            let Some((point_frame, value)) = frames
                .iter()
                .filter(|(_, value)| value.is_finite())
                .min_by_key(|(point_frame, _)| (*point_frame as i64 - i64::from(frame)).abs())
            else {
                continue;
            };
            let point = egui::pos2(x_of(f64::from(*point_frame)), y_of(*value));
            painter.circle_filled(point, 3.5, color);
            lines.push((
                color,
                format!(
                    "{}：{}    第 {} 帧  {}",
                    name,
                    format_score(metric, *value),
                    point_frame + 1,
                    frame_timestamp(*point_frame, *fps, *start)
                ),
            ));
        }
        if !lines.is_empty() {
            let font = egui::FontId::proportional(theme.font_small);
            let line_height = 18.0;
            let box_width = 430.0_f32.min(rect.width() - 20.0);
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
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造页面测试状态，可读性更好。

    use super::*;

    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_app() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-quality-tools-{}", line!())),
            ),
            Settings::default(),
        )
    }

    /// 便携版：质量评测 stats 目录在 `<data>/tmp/tools`，不写系统临时目录。
    #[test]
    fn quality_stats_dir_is_under_data_tmp_tools() {
        let data = DataPaths::from_root("/data");
        let dir = quality_stats_dir(&data, 42);
        assert!(
            dir.starts_with(data.tmp_dir.join("tools")),
            "stats 目录应在 <data>/tmp/tools 下：{}",
            dir.display()
        );
        assert_eq!(dir.file_name(), Some(std::ffi::OsStr::new("run-42")));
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

    #[test]
    fn quality_tools_layout_matches_3fui_668() {
        // 3FUI 6.6.8 顺序：标题 → 原视频行（选择原视频 → 路径 → 添加对比视频）→
        // 评测长度/起始时间 → 评测项目 → VMAF 模型（标签行 + 控件行）→ 对比列表 → 底部按钮。
        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = QualityPageState::default();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1600.0),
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
            ("简易质量评测", "选择原视频"),
            ("选择原视频", "添加对比视频"),
            ("添加对比视频", "进行评测的长度："),
            ("进行评测的长度：", "从指定时间开始评测："),
            ("从指定时间开始评测：", "要评测的项目"),
            ("要评测的项目", "PSNR"),
            ("PSNR", "SSIM"),
            ("SSIM", "VMAF"),
            ("VMAF", "XPSNR"),
            ("XPSNR", "选择 VMAF 模型"),
            ("选择 VMAF 模型", "SubSample"),
            ("SubSample", "Pooling"),
            ("Pooling", "刷新"),
            ("刷新", "对比文件列表"),
            ("对比文件列表", "开始评测"),
            ("开始评测", "清除记录"),
            ("清除记录", "清除全部"),
            ("清除全部", "移除文件"),
            ("移除文件", "移除全部"),
            ("移除全部", "导出记录"),
            ("导出记录", "图表窗口"),
        ] {
            assert!(
                pos(pair.0) < pos(pair.1),
                "顺序应为「{}」在「{}」之前",
                pair.0,
                pair.1
            );
        }
        let field_width = |needle: &str| -> f32 {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_TEXT_FIELD
                        && record.label.contains(needle)
                })
                .map(|record| record.rect.width())
                .unwrap_or_else(|| {
                    panic!(
                        "缺少输入框「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        assert!(field_width("quality-reference") > 400.0);
        assert!((field_width("quality-duration") - 150.0).abs() < 1.0);
        assert!((field_width("quality-start") - 150.0).abs() < 1.0);
        let height = TEST_LIST_HEIGHT
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .expect("应记录对比列表高度");
        assert!(
            (height - 262.0).abs() < 1.0,
            "对比列表高度应为 262，实际 {height}"
        );
    }

    #[test]
    fn vmaf_model_check_state_progress_finish_cancel() {
        let state = VmafModelCheckState::new();
        assert!(!state.snapshot().finished);
        state.begin(2, false);
        assert!(state.snapshot().running);
        state.progress(1, "vmaf_v0.6.1", true);
        state.progress(2, "vmaf_4k_v0.6.1", false);
        let snapshot = state.snapshot();
        assert_eq!(snapshot.checked, 2);
        assert_eq!(snapshot.other_models, vec!["vmaf_v0.6.1".to_owned()]);
        assert!(!snapshot.cancelled);
        assert!(!state.cancel_requested());
        state.request_cancel();
        assert!(state.cancel_requested());
        assert!(state.snapshot().cancelled);
        state.finish(None);
        assert!(state.snapshot().finished);
        assert!(!state.snapshot().running);
    }

    #[test]
    fn append_other_models_dedupes_and_marks_other_and_hdr() {
        let mut items = build_vmaf_model_items(&["vmaf_v0.6.1neg".to_owned()], false);
        let appended = append_other_models(
            &mut items,
            &[
                "vmaf_v0.6.1".to_owned(),
                "VMAF_V0.6.1".to_owned(),
                "hdr_vmaf_v9.9.9_3d0h".to_owned(),
                "vmaf_v0.6.1neg".to_owned(),
            ],
        );
        assert_eq!(appended, 2, "重复项与已列出项应跳过");
        let other = items
            .iter()
            .find(|item| !item.is_auto && item.model.label == "vmaf_v0.6.1")
            .expect("应追加其他模型");
        assert!(other.is_other);
        assert!(!other.is_auto);
        assert_eq!(other.display_text(), "vmaf_v0.6.1");
        let hdr = items
            .iter()
            .find(|item| item.model.label == "hdr_vmaf_v9.9.9_3d0h" && item.is_other)
            .expect("HDR 其他模型应标记 is_hdr");
        assert!(hdr.is_hdr);
    }

    fn sample_check_page() -> QualityPageState {
        let mut page = QualityPageState::default();
        page.model_items = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        page.model_index = 1; // 选中的内置 V1 模型
        page
    }

    #[test]
    fn apply_check_snapshot_cancel_does_not_append_partial_results() {
        let mut page = sample_check_page();
        let before = page.model_items.len();
        let mut snapshot = VmafModelCheckSnapshot {
            finished: true,
            cancelled: true,
            other_models: vec!["vmaf_v0.6.1".to_owned()],
            ..VmafModelCheckSnapshot::default()
        };
        apply_model_check_snapshot(&mut page, &snapshot);
        assert_eq!(page.model_items.len(), before, "取消不得追加部分结果");
        assert!(!page.model_items.iter().any(|item| item.is_other));
        assert_eq!(page.status, "已取消检查其他 VMAF 模型");
        // 错误分支同样不追加。
        snapshot.cancelled = false;
        snapshot.error = Some("当前 FFmpeg 不支持 libvmaf 滤镜".to_owned());
        apply_model_check_snapshot(&mut page, &snapshot);
        assert_eq!(page.model_items.len(), before);
        assert!(page.status.starts_with("检查其他 VMAF 模型失败："));
    }

    #[test]
    fn apply_check_snapshot_appends_after_check_entry_and_keeps_selection() {
        let mut page = sample_check_page();
        let selected_label = page.model_items[page.model_index].model.label.clone();
        let snapshot = VmafModelCheckSnapshot {
            finished: true,
            other_models: vec!["vmaf_v0.6.1".to_owned(), "hdr_vmaf_v9.9.9_3d0h".to_owned()],
            ..VmafModelCheckSnapshot::default()
        };
        apply_model_check_snapshot(&mut page, &snapshot);
        assert_eq!(
            page.model_items[page.model_index].model.label, selected_label,
            "检查完成应保持原选择"
        );
        let (base, other) = popup_model_indices(&page.model_items);
        assert_eq!(other.len(), 2);
        assert!(base.iter().all(|index| !page.model_items[*index].is_other));
        assert!(other.iter().all(|index| page.model_items[*index].is_other));
        // 其他模型位于列表末尾（渲染在「检查入口」之后）。
        assert_eq!(*other.first().unwrap(), page.model_items.len() - 2);
        assert!(page
            .model_items
            .iter()
            .any(|item| item.is_other && item.is_hdr && item.model.label.starts_with("hdr_")));
    }

    #[test]
    fn selected_model_availability_matches_3fui_messages() {
        let mut page = QualityPageState::default();
        assert!(
            selected_model_availability_error(&page).is_none(),
            "AUTO 不提示"
        );
        page.model_items = build_vmaf_model_items(&[], false);
        let missing = page
            .model_items
            .iter()
            .position(|item| item.is_hdr && !item.is_runtime_detected)
            .expect("应有官方 HDR 目录项");
        page.model_index = missing;
        let error = selected_model_availability_error(&page).expect("应提示不可用");
        assert!(error.contains("官方 HDR 模型目录"), "实际：{error}");
        assert!(error.contains(&page.model_items[missing].model.label));
        page.model_items[missing].is_hdr = false;
        let error = selected_model_availability_error(&page).expect("SDR 目录项也应提示");
        assert!(error.contains("当前 FFmpeg 运行库未检测到模型"));
        // 本地模型不提示。
        let mut local_page = QualityPageState::default();
        local_page
            .model_items
            .push(VmafModelItem::local("/models/x.json"));
        local_page.model_index = 0;
        assert!(selected_model_availability_error(&local_page).is_none());
    }

    #[test]
    fn model_check_result_text_matches_3fui() {
        assert_eq!(
            model_check_result_text(2),
            "已找到 2 个其他 VMAF 模型，已添加到检查入口下方"
        );
        assert_eq!(model_check_result_text(0), "未检测到可用的其他 VMAF 模型");
    }

    #[test]
    fn vmaf_model_check_state_zero_candidates_finishes_immediately() {
        let state = VmafModelCheckState::new();
        state.begin(0, true);
        let snapshot = state.snapshot();
        assert!(snapshot.finished);
        assert!(!snapshot.running);
        assert!(snapshot.other_models.is_empty());
    }

    #[test]
    fn metrics_from_flags_keeps_fixed_order() {
        assert_eq!(
            metrics_from_flags([true, false, true, false]),
            vec![QualityMetric::Psnr, QualityMetric::Vmaf]
        );
        assert_eq!(metrics_from_flags([false, true, false, true]).len(), 2);
    }

    #[test]
    fn export_record_matches_3fui_fields() {
        let mut page = QualityPageState {
            reference: "/videos/ref.mkv".to_owned(),
            candidates: vec![QualityCandidateUi {
                path: "/videos/dist.mkv".to_owned(),
            }],
            model_items: vec![VmafModelItem::auto()],
            model_index: 0,
            ..QualityPageState::default()
        };
        let mut snapshot = QualityRunSnapshot {
            reference: page.reference.clone(),
            note: "AUTO 选择：V1 · 3H".to_owned(),
            ..QualityRunSnapshot::default()
        };
        let mut file = QualityFileSnapshot {
            path: "/videos/dist.mkv".to_owned(),
            state: QualityCellState::Done,
            ..QualityFileSnapshot::default()
        };
        file.cells[0] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(42.123),
            ..QualityCellSnapshot::default()
        };
        file.cells[1] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(0.987_654_3),
            ..QualityCellSnapshot::default()
        };
        file.cells[2] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: "libvmaf 失败".to_owned(),
            ..QualityCellSnapshot::default()
        };
        snapshot.files.push(file);
        let text = export_text(&page, &snapshot, "2026-11-21 16:30:05");
        assert!(text.starts_with("ffmpegfreeui-rs 质量评测记录\n"), "{text}");
        assert!(text.contains("导出时间：2026-11-21 16:30:05"));
        assert!(text.contains("原视频：/videos/ref.mkv"));
        assert!(text.contains("当前文件列表："));
        assert!(text.contains("文件：/videos/dist.mkv"));
        assert!(text.contains("状态：完成"));
        assert!(text.contains("  PSNR：42.123"));
        assert!(text.contains("  SSIM：0.987654"));
        assert!(text.contains("  VMAF：失败，libvmaf 失败"));
        assert!(text.contains("  XPSNR：未评测"));
        assert!(text.contains("  模型说明：AUTO 选择：V1 · 3H"));
        assert!(!text.contains("实际模型："));

        // 手动模型时写实际模型(3FUI ModelValue)，AUTO 时不写。
        page.model_items = vec![
            VmafModelItem::auto(),
            build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false)[1].clone(),
        ];
        page.model_index = 1;
        let text = export_text(&page, &snapshot, "2026-11-21 16:30:05");
        assert!(text.contains("  实际模型：vmaf_v1.0.16_3d0h"), "{text}");
    }

    #[test]
    fn export_metric_value_uses_3fui_failure_text() {
        let failed = |error: &str| QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: error.to_owned(),
            ..QualityCellSnapshot::default()
        };
        // 非 HDR：状态词 + 完整原因（3FUI `格式化指标记录`）。
        assert_eq!(
            export_metric_value(
                QualityMetric::Vmaf,
                &failed(ffmpegfreeui_rs_core::tools::quality::VMAF_NON_HDR_ERROR)
            ),
            "非HDR，HDR模型但是是非HDR源"
        );
        // 奇数边在日志/导出里仍记为「失败」。
        assert_eq!(
            export_metric_value(
                QualityMetric::Vmaf,
                &failed(ffmpegfreeui_rs_core::tools::quality::VMAF_ODD_EDGE_ERROR)
            ),
            "失败，存在奇数边，且原视频宽、高不是所有对比视频对应宽、高的整数倍"
        );
        // 普通失败与其他指标保持原文案。
        assert_eq!(
            export_metric_value(QualityMetric::Psnr, &failed("ffmpeg 退出码 1")),
            "失败，ffmpeg 退出码 1"
        );
        assert_eq!(
            export_metric_value(QualityMetric::Vmaf, &failed("")),
            "失败"
        );
    }

    #[test]
    fn vmaf_model_tooltip_matches_3fui_6_6_6() {
        // 7c6c99f 把长 tooltip 简化为「非必要选择AUTO即可」。
        assert_eq!(
            VMAF_MODEL_TOOLTIP,
            "模型按V1/V0、分辨率、观看距离、HFR、HDR、CUDA分类显示。非必要选择AUTO即可，自动选择最佳模型。"
        );
        assert!(!VMAF_MODEL_TOOLTIP.contains("仅对兼容的 v0"));
    }

    #[test]
    fn prepare_vmaf_model_returns_error_instead_of_aborting_batch() {
        // AUTO 无可用运行库模型（只剩官方 HDR 目录项）→ 模型准备失败，由调用方只废 VMAF。
        let mut page = QualityPageState::default();
        page.model_items = build_vmaf_model_items(&[], false);
        let prepared = prepare_vmaf_model(&page, 1920, 1080, 25.0, false);
        let error = prepared.error.expect("AUTO 失败应返回准备错误");
        assert!(error.starts_with("VMAF 模型准备失败："), "{error}");
        assert!(prepared.model.is_none());

        // 尺寸缺失同样归入模型准备失败。
        let mut page = sample_check_page();
        page.model_items = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        page.model_index = page
            .model_items
            .iter()
            .position(|item| item.is_auto)
            .expect("应有 AUTO");
        let prepared = prepare_vmaf_model(&page, 0, 0, 25.0, false);
        assert!(prepared.error.is_some());

        // 本地模型文件不存在 → 准备失败。
        let mut page = QualityPageState::default();
        page.model_items
            .push(VmafModelItem::local("/models/nonexistent.json"));
        page.model_index = page.model_items.len() - 1;
        let prepared = prepare_vmaf_model(&page, 1920, 1080, 25.0, false);
        let error = prepared.error.expect("本地模型无效应返回准备错误");
        assert!(error.contains("本地 VMAF 模型文件"), "{error}");
        assert!(prepared.model.is_some(), "失败时仍保留原选择用于说明");
    }

    #[test]
    fn vmaf_model_tooltip_renders_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let state = AppState::new(
            DataPaths::from_root("/tmp/ffmpegfreeui-rs-quality-tooltip-ui-test"),
            Settings::default(),
        );
        let mut page = QualityPageState::default();
        page.candidates.push(QualityCandidateUi {
            path: "/videos/a.mkv".to_owned(),
        });
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            render(&state, ui, &mut page);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn format_score_matches_3fui_precision() {
        assert_eq!(format_score(QualityMetric::Ssim, 0.987_654_3), "0.987654");
        assert_eq!(format_score(QualityMetric::Psnr, 42.123_45), "42.123");
        assert_eq!(format_score(QualityMetric::Vmaf, 100.0), "100.000");
        assert_eq!(format_score(QualityMetric::Psnr, f64::INFINITY), "∞");
        assert_eq!(format_score(QualityMetric::Psnr, f64::NAN), "失败");
    }

    #[test]
    fn score_color_low_end_uses_theme_danger_token() {
        let dark = theme::Theme::dark();
        let values = [0.0, 100.0];
        assert_eq!(score_color(&values, 0.0, dark), dark.error);
        assert_eq!(score_color(&values, 100.0, dark), dark.running);
        // 接近最低分时从 danger token 起步（深 #CD5C5C / 浅 #B45050），不再是硬编码 (205,92,92)。
        let near_low = score_color(&values, 0.001, dark);
        assert!(
            (i32::from(near_low.r()) - i32::from(dark.danger.r())).abs() <= 2,
            "低分渐变应使用 danger token：{near_low:?} vs {:?}",
            dark.danger
        );
        let light = theme::Theme::light();
        let light_near_low = score_color(&values, 0.001, light);
        assert!(
            (i32::from(light_near_low.g()) - i32::from(light.danger.g())).abs() <= 2,
            "浅色低分渐变应使用浅色 danger token：{light_near_low:?} vs {:?}",
            light.danger
        );
    }

    #[test]
    fn model_items_align_with_3fui_display() {
        // 非 NEG 旧模型不进入主列表；官方 HDR 目录(V1)参与排序成为首个内置模型。
        let names = vec!["vmaf_v0.6.1".to_owned()];
        let items = build_vmaf_model_items(&names, false);
        assert!(items[0].is_auto);
        assert!(!items
            .iter()
            .any(|item| !item.is_auto && item.model.label == "vmaf_v0.6.1"));
        assert_eq!(items[1].display_text(), "V1 · 3H · HDR");
        let v1 = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        assert_eq!(v1[1].display_text(), "V1 · 3H");
    }

    #[test]
    fn renders_candidate_rows_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let state = AppState::new(
            DataPaths::from_root("/tmp/ffmpegfreeui-rs-quality-ui-test"),
            Settings::default(),
        );
        let mut page = QualityPageState::default();
        page.candidates.push(QualityCandidateUi {
            path: "/videos/a.mkv".to_owned(),
        });
        page.candidates.push(QualityCandidateUi {
            path: "/videos/b.mkv".to_owned(),
        });
        page.selected_rows.insert(0);
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&state, ui, &mut page);
            });
            output.textures_delta.clear();
        }
        assert_eq!(page.candidates.len(), 2);
    }

    #[test]
    fn run_state_lifecycle() {
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["a.mkv".to_owned()],
            &[QualityMetric::Psnr],
            "note",
        );
        let snapshot = state.snapshot();
        assert!(snapshot.running);
        assert_eq!(snapshot.files.len(), 1);
        state.begin_metric("a.mkv", QualityMetric::Psnr);
        state.finish_metric(
            "a.mkv",
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(42.0),
                frames: vec![(0, 42.0)],
                model_note: None,
            },
        );
        state.finish(false, None);
        let snapshot = state.snapshot();
        assert!(!snapshot.running);
        assert_eq!(snapshot.files[0].cells[0].state, QualityCellState::Done);
        assert_eq!(snapshot.files[0].cells[0].summary, Some(42.0));
    }

    #[test]
    fn auto_model_row_shows_auto_label_not_placeholder_model() {
        // AUTO 项内部用默认模型作为占位，但下拉/按钮不应显示占位模型名，也不叠加 AUTO 胶囊。
        let auto = VmafModelItem::auto();
        assert_eq!(model_row_label(&auto), "AUTO");
        assert!(model_capsules(&auto).is_empty(), "AUTO 行不应显示版本胶囊");

        // 内置模型仍显示 ffmpeg 模型原名。
        let items = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        let builtin = items
            .iter()
            .find(|item| !item.is_auto)
            .expect("应包含内置模型");
        assert_eq!(model_row_label(builtin), "vmaf_v1.0.16_3d0h");
    }

    #[test]
    fn secondary_windows_render_headless_without_panic() {
        let ctx = egui::Context::default();
        let theme = theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        // 图表窗口需要至少 2 帧的逐帧数据才会画序列。
        let snapshot = QualityRunSnapshot {
            metrics: QUALITY_METRICS.to_vec(),
            files: vec![QualityFileSnapshot {
                path: "/tmp/dist.mkv".to_owned(),
                state: QualityCellState::Done,
                fps: 30.0,
                start_seconds: 0.0,
                cells: [
                    QualityCellSnapshot {
                        state: QualityCellState::Done,
                        summary: Some(40.0),
                        frames: vec![(0, 40.0), (1, 41.0), (2, 39.5)],
                        ..QualityCellSnapshot::default()
                    },
                    QualityCellSnapshot::default(),
                    QualityCellSnapshot::default(),
                    QualityCellSnapshot::default(),
                ],
                ..QualityFileSnapshot::default()
            }],
            ..QualityRunSnapshot::default()
        };
        let mut chart_page = QualityPageState {
            show_chart: true,
            ..QualityPageState::default()
        };
        let mut overwrite_page = QualityPageState {
            pending_run: Some(PreparedQualityRun {
                job: QualityJob {
                    reference: PathBuf::from("/tmp/ref.mkv"),
                    reference_media: None,
                    candidates: Vec::new(),
                    metrics: Vec::new(),
                    model: None,
                    subsample: 1,
                    pool: VmafPool::Mean,
                    start: 0.0,
                    duration: None,
                    stats_dir: PathBuf::from("/tmp"),
                    threads: None,
                    vmaf_cuda: false,
                },
                commands: Vec::new(),
                note: "AUTO".to_owned(),
                existing: 1,
            }),
            ..QualityPageState::default()
        };
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |_ui| {
                render_chart_window(&ctx, &mut chart_page, &snapshot, theme);
                render_overwrite_prompt(&ctx, &mut overwrite_page, &snapshot);
            });
            output.textures_delta.clear();
        }
        assert!(chart_page.show_chart, "无输入时图表窗口应保持打开");
        assert!(
            overwrite_page.pending_run.is_some(),
            "无输入时覆盖确认应保持待确认"
        );
    }

    #[test]
    fn keyboard_move_target_steps_candidates() {
        assert_eq!(keyboard_move_target(3, 1, true), Some(0));
        assert_eq!(keyboard_move_target(3, 1, false), Some(2));
        assert_eq!(keyboard_move_target(3, 0, true), None, "首项不能再上移");
        assert_eq!(keyboard_move_target(3, 2, false), None, "末项不能再下移");
        assert_eq!(keyboard_move_target(0, 0, true), None);
        assert_eq!(keyboard_move_target(3, 9, false), None);
    }
}
