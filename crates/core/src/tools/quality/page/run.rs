//! 质量评测运行状态快照与状态迁移（桌面/Web 共用）。
//!
//! [`QualityRunModel`] 封装 `Mutex<QualityRunSnapshot>` + 取消标志，提供与桌面
//! `QualityRunState` 完全一致的状态迁移语义；状态迁移方法返回「是否需要持久化」，
//! 逐帧进度/日志更新不触发持久化。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::tools::quality::{QualityMetric, QualityResult};

use super::{QUALITY_METRICS, actual_model_from_note, metric_index};

fn gcd_u32(mut left: u32, mut right: u32) -> u32 {
    while right != 0 {
        let remainder = left % right;
        left = right;
        right = remainder;
    }
    left
}

fn refresh_live_progress(cell: &mut QualityCellSnapshot) {
    // 抽样/子采样时帧号是稀疏的，已处理帧数按实际收到的帧数计（不按末帧号+1）。
    cell.processed_frames = cell.processed_frames.max(cell.frames.len() as u32);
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
    /// 实际使用的 VMAF 模型名（运行在 AUTO 时与页面当前选择不同）。
    pub actual_model: String,
    /// 本项评测帧率。
    pub fps: f64,
    /// 本项评测起始秒数。
    pub start_seconds: f64,
    /// 帧号步进（VMAF 子采样/抽样锁定时为 1 或子采样步长）。
    pub frame_step: u32,
    /// 2 倍标准误（抽样估计时；全量时为 `None`）。
    pub error_2se: Option<f64>,
    /// 是否为抽样估计值。
    pub sampled: bool,
    /// 有效评测区间总帧数（抽样时区别于已处理帧数）。
    pub total_frames: u32,
    /// 原始首帧号（有效区间起点在时间轴上的帧号）。
    pub first_frame: u32,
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
    /// 本轮实际使用的 VMAF 模型名。
    pub actual_model: String,
    /// 本轮启动时固定的 VMAF 子采样步长（单帧结果与历史恢复均以此为准）。
    pub frame_step: u32,
    /// 本轮勾选的指标（未勾选列显示「未评测」）。
    pub metrics: Vec<QualityMetric>,
    /// 对比文件行。
    pub files: Vec<QualityFileSnapshot>,
    /// 记录（命令、错误、结果），导出用。
    pub log: Vec<String>,
    /// 全局错误。
    pub error: String,
}

/// 质量评测运行状态机（共享快照 + 取消标志）。
#[derive(Debug, Default)]
pub struct QualityRunModel {
    snapshot: Mutex<QualityRunSnapshot>,
    cancel: AtomicBool,
}

impl QualityRunModel {
    /// 新状态。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    /// 重置并开始一轮评测（清空旧成绩）；`vmaf_step` 为本轮 VMAF 子采样步长。
    pub fn begin(
        &self,
        reference: &str,
        candidates: &[String],
        metrics: &[QualityMetric],
        note: &str,
        vmaf_step: u32,
    ) -> bool {
        let fps = vec![0.0; candidates.len()];
        self.begin_inner(
            reference, candidates, &fps, 0.0, metrics, note, false, vmaf_step,
        );
        true
    }

    /// 保留已有成绩开始一轮评测（「不覆盖」模式只跑缺失项）。
    pub fn begin_preserving(
        &self,
        reference: &str,
        candidates: &[String],
        metrics: &[QualityMetric],
        note: &str,
        vmaf_step: u32,
    ) -> bool {
        let fps = vec![0.0; candidates.len()];
        self.begin_inner(
            reference, candidates, &fps, 0.0, metrics, note, true, vmaf_step,
        );
        true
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
        vmaf_step: u32,
    ) -> bool {
        self.begin_inner(
            reference,
            candidates,
            candidate_fps,
            start_seconds,
            metrics,
            note,
            preserve_existing,
            vmaf_step,
        );
        true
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
        vmaf_step: u32,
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
                let preserved_previous = if preserve_existing {
                    previous.iter().find(|previous| &previous.path == path)
                } else {
                    None
                };
                if let Some(previous) = preserved_previous {
                    file.cells = previous.cells.clone();
                    for (index, cell) in file.cells.iter_mut().enumerate() {
                        if cell.state == QualityCellState::Done {
                            // 「不覆盖」只保留已完成成绩；非 Done 项属于本次重跑，先清空旧尝试数据。
                            continue;
                        }
                        let metric = QUALITY_METRICS[index];
                        let frame_step = if metric == QualityMetric::Vmaf
                            && metrics.contains(&QualityMetric::Vmaf)
                        {
                            vmaf_step
                        } else {
                            cell.frame_step
                        };
                        *cell = QualityCellSnapshot {
                            frame_step,
                            ..QualityCellSnapshot::default()
                        };
                    }
                }
                let reruns_vmaf_under_new_job =
                    preserved_previous.is_some() && metrics.contains(&QualityMetric::Vmaf);
                for (index, cell) in file.cells.iter_mut().enumerate() {
                    let metric = QUALITY_METRICS[index];
                    if metric == QualityMetric::Vmaf {
                        if cell.frame_step == 0
                            || (reruns_vmaf_under_new_job && cell.state != QualityCellState::Done)
                        {
                            cell.frame_step = vmaf_step;
                        }
                    } else if cell.frame_step == 0 {
                        cell.frame_step = 1;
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
            actual_model: actual_model_from_note(note),
            frame_step: vmaf_step,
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
    pub fn begin_file(&self, path: &str) -> bool {
        self.with_file(path, |file| file.state = QualityCellState::Running);
        true
    }

    /// 指标开始处理。
    pub fn begin_metric(&self, path: &str, metric: QualityMetric) -> bool {
        self.with_file(path, |file| {
            let index = metric_index(metric);
            let frame_step = file.cells[index].frame_step;
            file.cells[index] = QualityCellSnapshot {
                state: QualityCellState::Running,
                frame_step,
                ..QualityCellSnapshot::default()
            };
        });
        true
    }

    /// 更新已处理帧数（逐帧进度不触发持久化）。
    pub fn set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32) {
        self.with_file(path, |file| {
            let cell = &mut file.cells[metric_index(metric)];
            if cell.state == QualityCellState::Running {
                cell.processed_frames = cell.processed_frames.max(frames);
            }
        });
    }

    /// 追加运行中已经解析出的逐帧数据（不触发持久化）。
    ///
    /// 只更新当前仍为 `Running` 的单元格，保持 `summary = None`，不清空既有帧。
    pub fn append_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]) {
        if frames.is_empty() {
            return;
        }
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(file) = snapshot.files.iter_mut().find(|file| file.path == path) else {
            return;
        };
        let cell = &mut file.cells[metric_index(metric)];
        if cell.state != QualityCellState::Running {
            return;
        }
        let mut incoming: Vec<(u32, f64)> = frames
            .iter()
            .copied()
            .filter(|(_, value)| value.is_finite())
            .collect();
        if incoming.is_empty() {
            return;
        }
        let strictly_sorted = incoming.windows(2).all(|pair| pair[0].0 < pair[1].0);
        let appends_at_end = cell
            .frames
            .last()
            .is_none_or(|(last_frame, _)| incoming[0].0 > *last_frame);
        if strictly_sorted && appends_at_end {
            cell.frames.extend(incoming);
        } else {
            if !strictly_sorted {
                incoming.sort_by_key(|(frame, _)| *frame);
            }
            for (frame, value) in incoming {
                match cell
                    .frames
                    .binary_search_by_key(&frame, |(index, _)| *index)
                {
                    Ok(existing) => cell.frames[existing].1 = value,
                    Err(position) => cell.frames.insert(position, (frame, value)),
                }
            }
        }
        refresh_live_progress(cell);
    }

    /// 用已经解析出的完整逐帧集合替换运行中单元格的逐帧数据（不触发持久化）。
    pub fn replace_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(file) = snapshot.files.iter_mut().find(|file| file.path == path) else {
            return;
        };
        let cell = &mut file.cells[metric_index(metric)];
        if cell.state != QualityCellState::Running {
            return;
        }
        let mut incoming: Vec<(u32, f64)> = frames
            .iter()
            .copied()
            .filter(|(_, value)| value.is_finite())
            .collect();
        incoming.sort_by_key(|(frame, _)| *frame);
        incoming.dedup_by_key(|(frame, _)| *frame);
        cell.frames = incoming;
        cell.summary = None;
        refresh_live_progress(cell);
    }

    /// 清空当前尝试的实时帧数据（不触发持久化）。
    pub fn reset_live_metric(&self, path: &str, metric: QualityMetric) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(file) = snapshot.files.iter_mut().find(|file| file.path == path) else {
            return;
        };
        let cell = &mut file.cells[metric_index(metric)];
        if cell.state == QualityCellState::Running {
            cell.frames.clear();
            cell.processed_frames = 0;
            cell.summary = None;
            cell.error.clear();
        }
    }

    /// 指标完成。
    pub fn finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult) -> bool {
        let (actual_model, snapshot_step) = {
            let snapshot = self
                .snapshot
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            (snapshot.actual_model.clone(), snapshot.frame_step)
        };
        let inferred_step = if metric == QualityMetric::Vmaf {
            result
                .frames
                .windows(2)
                .filter_map(|pair| pair[1].0.checked_sub(pair[0].0))
                .filter(|difference| *difference > 0)
                .fold(0, gcd_u32)
        } else {
            0
        };
        self.with_file(path, |file| {
            let cell = &mut file.cells[metric_index(metric)];
            cell.state = QualityCellState::Done;
            cell.summary = result.summary;
            cell.frames = result.frames.clone();
            cell.error_2se = result.error;
            cell.sampled = result.sampled;
            cell.total_frames = if result.total_frames > 0 {
                result.total_frames
            } else {
                result.processed_frames.max(cell.frames.len() as u32)
            };
            cell.first_frame = result.first_frame;
            if result.start_seconds.is_finite() && result.start_seconds > 0.0 {
                cell.start_seconds = result.start_seconds;
            }
            if let Some(note) = result.model_note.as_deref().filter(|note| !note.is_empty()) {
                cell.model_note = note.to_owned();
            }
            if metric == QualityMetric::Vmaf {
                if result
                    .actual_model
                    .as_deref()
                    .is_some_and(|model| !model.is_empty())
                {
                    cell.actual_model = result.actual_model.clone().unwrap_or_default();
                } else if cell.actual_model.is_empty() {
                    cell.actual_model = actual_model;
                }
                if result.frame_step > 0 {
                    cell.frame_step = result.frame_step;
                } else if cell.frame_step == 0 {
                    cell.frame_step = if inferred_step > 0 {
                        inferred_step
                    } else if snapshot_step > 0 {
                        snapshot_step
                    } else {
                        1
                    };
                }
            } else if result.frame_step > 0 {
                cell.frame_step = result.frame_step;
            }
            // 抽样结果帧号稀疏，已处理帧数取实际抽样帧数；常规/SubSample 保留旧 UI
            // 语义（末帧号+1，用于“帧 N”进度显示与历史持久化兼容）。
            let processed = if result.sampled {
                result.processed_frames.max(cell.frames.len() as u32)
            } else {
                let last_frame = cell
                    .frames
                    .last()
                    .map(|(frame, _)| frame.saturating_add(1))
                    .unwrap_or(0);
                result
                    .processed_frames
                    .max(cell.frames.len() as u32)
                    .max(last_frame)
            };
            cell.processed_frames = processed.max(cell.processed_frames);
        });
        true
    }

    /// 指标失败。
    pub fn fail_metric(&self, path: &str, metric: QualityMetric, error: &str) -> bool {
        self.with_file(path, |file| {
            let cell = &mut file.cells[metric_index(metric)];
            cell.state = QualityCellState::Failed;
            cell.error = error.to_owned();
            file.recent_error = error.to_owned();
        });
        true
    }

    /// 指标取消。
    pub fn cancel_metric(&self, path: &str, metric: QualityMetric) -> bool {
        self.with_file(path, |file| {
            file.cells[metric_index(metric)].state = QualityCellState::Cancelled;
        });
        true
    }

    /// 文件完成。
    pub fn finish_file(&self, path: &str) -> bool {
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
        true
    }

    /// 结束整轮评测。
    pub fn finish(&self, cancelled: bool, error: Option<&str>) -> bool {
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
        true
    }

    /// 追加一行记录（不触发持久化）。
    pub fn log(&self, line: impl Into<String>) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.log.push(line.into());
    }

    /// 清除记录：`path=None` 清全部；否则只清该文件。
    ///
    /// 运行中拒绝修改并返回 `false`（不触发持久化）。
    pub fn clear_records(&self, path: Option<&str>) -> bool {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if snapshot.running {
            return false;
        }
        for file in &mut snapshot.files {
            if path.is_some_and(|path| path != file.path) {
                continue;
            }
            file.state = QualityCellState::Waiting;
            file.recent_error.clear();
            file.cells = Default::default();
        }
        true
    }

    /// 移除文件快照。
    ///
    /// 运行中拒绝修改并返回 `false`（不触发持久化）。
    pub fn remove_file(&self, path: &str) -> bool {
        if self.snapshot().running {
            return false;
        }
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.files.retain(|file| file.path != path);
        true
    }

    /// 清空全部文件快照。
    ///
    /// 运行中拒绝修改并返回 `false`（不触发持久化）。
    pub fn remove_all(&self) -> bool {
        if self.snapshot().running {
            return false;
        }
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.files.clear();
        true
    }

    /// 恢复持久化的快照（运行中拒绝覆盖并返回 `false`）。
    pub fn restore_snapshot(&self, snapshot: QualityRunSnapshot) -> bool {
        let mut guard = self
            .snapshot
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if guard.running {
            return false;
        }
        *guard = snapshot;
        self.cancel.store(false, Ordering::SeqCst);
        true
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
