//! `QualityPage.json` v4 JSON 编解码与恢复（纯逻辑，无本机文件系统调用）。

use std::collections::BTreeSet;

use serde_json::Value;

use crate::tools::quality::QualityMetric;

use super::run::{QualityCellSnapshot, QualityCellState, QualityFileSnapshot, QualityRunSnapshot};
use super::{QUALITY_METRICS, QUALITY_PERSIST_VERSION, metric_index, subsample_step_from_index};

/// 解析本轮评测的 AUTO/手动模型说明，得到实际模型名（用于每项结果持久化）。
#[must_use]
pub fn actual_model_from_note(note: &str) -> String {
    let note = note.trim();
    if let Some(rest) = note.strip_prefix("手动模型：") {
        let end = rest
            .find("；")
            .into_iter()
            .chain(rest.find(" · "))
            .min()
            .unwrap_or(rest.len());
        return rest[..end].trim().to_owned();
    }
    if let Some(rest) = note.strip_prefix("AUTO → ")
        && let (Some(open), Some(close)) = (rest.find('（'), rest.rfind('）'))
        && open < close
    {
        return rest[open + '（'.len_utf8()..close].trim().to_owned();
    }
    String::new()
}

/// 秒 → 紧凑文本（用于旧配置 `start`/`duration` 迁移为片尾时间戳）。
#[must_use]
pub fn format_seconds_text(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return String::new();
    }
    let text = format!("{seconds:.6}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

/// 状态 → 持久化文本。
#[must_use]
pub fn state_key(state: QualityCellState) -> &'static str {
    match state {
        QualityCellState::Waiting => "waiting",
        QualityCellState::Running => "running",
        QualityCellState::Done => "done",
        QualityCellState::Failed => "failed",
        QualityCellState::Cancelled => "cancelled",
    }
}

/// 持久化文本 → 状态（兼容旧别名）。
#[must_use]
pub fn state_from_key(raw: &str) -> Option<QualityCellState> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "waiting" | "pending" => Some(QualityCellState::Waiting),
        "running" => Some(QualityCellState::Running),
        "done" | "success" | "completed" => Some(QualityCellState::Done),
        "failed" | "error" => Some(QualityCellState::Failed),
        "cancelled" | "canceled" => Some(QualityCellState::Cancelled),
        _ => None,
    }
}

/// 指标文本 → 序号与指标（大小写不敏感，兼容 label/短名）。
#[must_use]
pub fn metric_from_key(raw: &str) -> Option<(usize, QualityMetric)> {
    QUALITY_METRICS
        .iter()
        .enumerate()
        .find_map(|(index, metric)| {
            (metric.label().eq_ignore_ascii_case(raw.trim())
                || metric.as_str().eq_ignore_ascii_case(raw.trim()))
            .then_some((index, *metric))
        })
}

/// 持久化浮点值：有限值写数字，±∞ 写字符串（JSON 不支持非有限数字；与上游
/// `AllowNamedFloatingPointLiterals` 的语义等价，且不改变文件可读性）。
#[must_use]
pub fn persist_number(value: f64) -> Value {
    if value.is_finite() {
        serde_json::json!(value)
    } else if value == f64::INFINITY {
        serde_json::json!("Infinity")
    } else if value == f64::NEG_INFINITY {
        serde_json::json!("-Infinity")
    } else {
        Value::Null
    }
}

/// 读取持久化浮点值（数字或 `Infinity` / `-Infinity` 字符串）。
#[must_use]
pub fn restore_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|value| !value.is_nan()),
        Value::String(text) if text == "Infinity" => Some(f64::INFINITY),
        Value::String(text) if text == "-Infinity" => Some(f64::NEG_INFINITY),
        _ => None,
    }
}

/// 有限非负值，否则 0。
#[must_use]
pub fn finite_nonnegative(value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        0.0
    }
}

/// 配置对象 → SubSample 步长（缺失/非法回退 1）。
#[must_use]
pub fn subsample_step_from_config(config: Option<&Value>) -> u32 {
    config
        .and_then(|config| config.get("subsample_index"))
        .and_then(Value::as_u64)
        .map(|index| subsample_step_from_index(index as usize))
        .unwrap_or(1)
}

/// 单元格 → v4 `results[metric]` JSON。
#[must_use]
pub fn cell_persist_json(
    metric: QualityMetric,
    cell: &QualityCellSnapshot,
    file_fps: f64,
    file_start: f64,
    snapshot: &QualityRunSnapshot,
    default_frame_step: u32,
) -> Value {
    let success =
        cell.state.eq(&QualityCellState::Done) && cell.summary.is_some_and(|value| !value.is_nan());
    let saved_state = if cell.state == QualityCellState::Done && !success {
        QualityCellState::Failed
    } else {
        cell.state
    };
    let fps = if cell.fps.is_finite() && cell.fps > 0.0 {
        cell.fps
    } else {
        file_fps
    };
    let start = if cell.start_seconds.is_finite() && cell.start_seconds != 0.0 {
        cell.start_seconds
    } else {
        file_start
    };
    let frame_step = if cell.frame_step > 0 {
        cell.frame_step
    } else if metric == QualityMetric::Vmaf {
        default_frame_step.max(1)
    } else {
        1
    };
    let frames: Vec<&(u32, f64)> = cell
        .frames
        .iter()
        .filter(|(_, value)| value.is_finite())
        .collect();
    let frame_values: Vec<f64> = frames.iter().map(|(_, value)| *value).collect();
    let frame_numbers: Vec<u32> = frames.iter().map(|(frame, _)| *frame).collect();
    let actual_model = if metric == QualityMetric::Vmaf && cell.actual_model.is_empty() {
        snapshot.actual_model.clone()
    } else {
        cell.actual_model.clone()
    };
    serde_json::json!({
        "status": state_key(saved_state),
        "success": success,
        "summary": if success { persist_number(cell.summary.unwrap_or(0.0)) } else { serde_json::json!(0.0) },
        "frames": frame_values,
        "frame_numbers": frame_numbers,
        "fps": finite_nonnegative(fps),
        "start_seconds": finite_nonnegative(start),
        "frame_step": frame_step,
        "processed_frames": cell.processed_frames,
        "error": cell.error,
        "actual_model": actual_model,
        "model_note": cell.model_note,
        "error_2se": cell.error_2se.filter(|value| value.is_finite()),
        "sampled": cell.sampled,
        "total_frames": cell.total_frames,
        "first_frame": cell.first_frame,
    })
}

/// 文件快照 → v4 `evaluation.files[]` JSON（未触碰的 cell 不写）。
#[must_use]
pub fn file_persist_json(
    file: &QualityFileSnapshot,
    snapshot: &QualityRunSnapshot,
    default_frame_step: u32,
) -> Value {
    let fps = finite_nonnegative(file.fps);
    let start = finite_nonnegative(file.start_seconds);
    let mut results = serde_json::Map::new();
    for (index, metric) in QUALITY_METRICS.iter().enumerate() {
        let cell = &file.cells[index];
        let untouched = cell.state == QualityCellState::Waiting
            && cell.summary.is_none()
            && cell.frames.is_empty()
            && cell.processed_frames == 0
            && cell.error.is_empty()
            && cell.model_note.is_empty()
            && cell.actual_model.is_empty();
        if untouched {
            continue;
        }
        results.insert(
            metric.label().to_owned(),
            cell_persist_json(*metric, cell, fps, start, snapshot, default_frame_step),
        );
    }
    serde_json::json!({
        "path": file.path,
        "status": state_key(file.state),
        "recent_error": file.recent_error,
        "fps": fps,
        "start_seconds": start,
        "results": Value::Object(results),
    })
}

/// 完整文档：旧配置字段原样保留，新增版本与 `evaluation` 结果。
#[must_use]
pub fn persisted_document_json(config: &Value, snapshot: &QualityRunSnapshot) -> String {
    let mut document = config.as_object().cloned().unwrap_or_default();
    document.insert("version".to_owned(), Value::from(QUALITY_PERSIST_VERSION));
    let config_subsample = subsample_step_from_config(Some(config));
    let snapshot_frame_step = if snapshot.frame_step > 0 {
        snapshot.frame_step
    } else {
        config_subsample
    };
    let candidates: Vec<String> = document
        .get("candidates")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut ordered: Vec<&QualityFileSnapshot> = Vec::new();
    let mut seen = BTreeSet::new();
    for path in &candidates {
        if let Some(file) = snapshot.files.iter().find(|file| &file.path == path)
            && seen.insert(path.clone())
        {
            ordered.push(file);
        }
    }
    let files: Vec<Value> = ordered
        .into_iter()
        .map(|file| file_persist_json(file, snapshot, snapshot_frame_step))
        .collect();
    let metrics: Vec<&str> = snapshot
        .metrics
        .iter()
        .map(|metric| metric.label())
        .collect();
    document.insert(
        "evaluation".to_owned(),
        serde_json::json!({
            "reference": snapshot.reference,
            "note": snapshot.note,
            "actual_model": snapshot.actual_model,
            "frame_step": snapshot_frame_step,
            "running": snapshot.running,
            "finished": snapshot.finished,
            "cancelled": snapshot.cancelled,
            "error": snapshot.error,
            "metrics": metrics,
            "log": snapshot.log,
            "files": files,
        }),
    );
    Value::Object(document).to_string()
}

/// 单元格恢复（running → cancelled）。
#[must_use]
pub fn restore_cell(
    saved: &Value,
    metric: QualityMetric,
    default_frame_step: u32,
    file_fps: f64,
    file_start: f64,
) -> (QualityCellSnapshot, bool) {
    let saved = saved.as_object();
    let raw_state = saved
        .and_then(|object| object.get("status"))
        .and_then(Value::as_str)
        .and_then(state_from_key)
        .unwrap_or(QualityCellState::Waiting);
    let was_running = raw_state == QualityCellState::Running;
    let state = if was_running {
        QualityCellState::Cancelled
    } else {
        raw_state
    };
    let summary = if state == QualityCellState::Done {
        saved
            .and_then(|object| object.get("summary"))
            .and_then(restore_number)
            .filter(|value| !value.is_nan())
    } else {
        None
    };
    let fps = saved
        .and_then(|object| object.get("fps"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(file_fps);
    let start_seconds = saved
        .and_then(|object| object.get("start_seconds"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(file_start);
    let frame_step = saved
        .and_then(|object| object.get("frame_step"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or_else(|| {
            if metric == QualityMetric::Vmaf {
                default_frame_step.max(1)
            } else {
                1
            }
        });
    let frame_values: Vec<f64> = saved
        .and_then(|object| object.get("frames"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_f64)
                .filter(|value| value.is_finite())
                .collect()
        })
        .unwrap_or_default();
    let frame_numbers: Vec<u32> = saved
        .and_then(|object| object.get("frame_numbers"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_u64)
                .filter_map(|value| u32::try_from(value).ok())
                .collect()
        })
        .unwrap_or_default();
    let frames: Vec<(u32, f64)> = if frame_numbers.len() == frame_values.len() {
        frame_numbers.into_iter().zip(frame_values).collect()
    } else {
        frame_values
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                (
                    u32::try_from(index)
                        .unwrap_or(u32::MAX)
                        .saturating_mul(frame_step),
                    value,
                )
            })
            .collect()
    };
    let sampled = saved
        .and_then(|object| object.get("sampled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let processed_frames = saved
        .and_then(|object| object.get("processed_frames"))
        .and_then(Value::as_u64)
        .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
        .unwrap_or_else(|| {
            if sampled {
                frames.len() as u32
            } else {
                frames
                    .last()
                    .map(|(frame, _)| frame.saturating_add(1))
                    .unwrap_or(frames.len() as u32)
            }
        });
    let error_2se = saved
        .and_then(|object| object.get("error_2se"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite());
    let total_frames = saved
        .and_then(|object| object.get("total_frames"))
        .and_then(Value::as_u64)
        .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
        .unwrap_or(0);
    let first_frame = saved
        .and_then(|object| object.get("first_frame"))
        .and_then(Value::as_u64)
        .map(|value| u32::try_from(value).unwrap_or(u32::MAX))
        .unwrap_or(0);
    let text = |key: &str| -> String {
        saved
            .and_then(|object| object.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    (
        QualityCellSnapshot {
            state,
            summary,
            frames,
            processed_frames,
            error: text("error"),
            model_note: text("model_note"),
            actual_model: text("actual_model"),
            fps,
            start_seconds,
            frame_step,
            error_2se,
            sampled,
            total_frames,
            first_frame,
        },
        was_running,
    )
}

/// 文件恢复；存在性由 `exists` 决定（桌面 `Path::is_file`；Web 仅媒体根内探测）。
///
/// 返回 `None` 表示空路径或文件不存在（跳过该结果）。
#[must_use]
pub fn restore_file(
    saved: &Value,
    default_frame_step: u32,
    exists: &dyn Fn(&str) -> bool,
) -> Option<(QualityFileSnapshot, bool)> {
    let path = saved
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if path.is_empty() || !exists(&path) {
        return None;
    }
    let file_fps = saved
        .get("fps")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(0.0);
    let file_start = saved
        .get("start_seconds")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(0.0);
    let mut cells: [QualityCellSnapshot; 4] = Default::default();
    let mut had_running = false;
    if let Some(results) = saved.get("results").and_then(Value::as_object) {
        for (key, value) in results {
            if let Some((index, metric)) = metric_from_key(key) {
                let (cell, was_running) =
                    restore_cell(value, metric, default_frame_step, file_fps, file_start);
                cells[index] = cell;
                had_running |= was_running;
            }
        }
    }
    let raw_file_state = saved
        .get("status")
        .and_then(Value::as_str)
        .and_then(state_from_key);
    let mut state = raw_file_state.unwrap_or_else(|| {
        if cells
            .iter()
            .any(|cell| cell.state == QualityCellState::Done)
        {
            QualityCellState::Done
        } else if cells
            .iter()
            .any(|cell| cell.state == QualityCellState::Failed)
        {
            QualityCellState::Failed
        } else if cells
            .iter()
            .any(|cell| cell.state == QualityCellState::Cancelled)
        {
            QualityCellState::Cancelled
        } else {
            QualityCellState::Waiting
        }
    });
    if state == QualityCellState::Running {
        state = QualityCellState::Cancelled;
        had_running = true;
    }
    let mut fps = file_fps;
    if fps <= 0.0 {
        fps = cells
            .iter()
            .map(|cell| cell.fps)
            .find(|fps| fps.is_finite() && *fps > 0.0)
            .unwrap_or(0.0);
    }
    let mut start_seconds = file_start;
    if start_seconds == 0.0 {
        start_seconds = cells
            .iter()
            .map(|cell| cell.start_seconds)
            .find(|start| start.is_finite() && *start != 0.0)
            .unwrap_or(0.0);
    }
    let recent_error = saved
        .get("recent_error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some((
        QualityFileSnapshot {
            path,
            state,
            recent_error,
            fps,
            start_seconds,
            cells,
        },
        had_running,
    ))
}

/// 解析新版 `evaluation` 对象；旧版仅配置文档（无 `evaluation`）返回 `None`。
#[must_use]
pub fn restored_snapshot_from_document(
    value: &Value,
    exists: &dyn Fn(&str) -> bool,
) -> Option<QualityRunSnapshot> {
    let evaluation = value.get("evaluation")?.as_object()?;
    let config_step = subsample_step_from_config(Some(value));
    let saved_snapshot_step = evaluation
        .get("frame_step")
        .and_then(Value::as_u64)
        .and_then(|step| u32::try_from(step).ok())
        .filter(|step| *step > 0);
    let restore_default_step = saved_snapshot_step.unwrap_or(config_step);
    let mut files = Vec::new();
    let mut had_running = false;
    if let Some(saved_files) = evaluation.get("files").and_then(Value::as_array) {
        for saved_file in saved_files {
            if let Some((file, was_running)) =
                restore_file(saved_file, restore_default_step, exists)
            {
                had_running |= was_running;
                files.push(file);
            }
        }
    }
    let snapshot_frame_step = saved_snapshot_step
        .or_else(|| {
            files.iter().find_map(|file| {
                let cell = &file.cells[metric_index(QualityMetric::Vmaf)];
                (cell.frame_step > 0).then_some(cell.frame_step)
            })
        })
        .unwrap_or(restore_default_step);
    let saved_running = evaluation
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stale_running = saved_running || had_running;
    let saved_cancelled = evaluation
        .get("cancelled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let saved_finished = evaluation
        .get("finished")
        .and_then(Value::as_bool)
        .unwrap_or(!stale_running);
    let text = |key: &str| -> String {
        evaluation
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let actual_model = {
        let top = text("actual_model");
        if top.is_empty() {
            files
                .iter()
                .find_map(|file| {
                    file.cells
                        .iter()
                        .map(|cell| cell.actual_model.clone())
                        .find(|model| !model.is_empty())
                })
                .unwrap_or_default()
        } else {
            top
        }
    };
    let metrics = evaluation
        .get("metrics")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|label| metric_from_key(label).map(|(_, metric)| metric))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let log = evaluation
        .get("log")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let reference = text("reference");
    let note = text("note");
    let error = text("error");
    if files.is_empty()
        && !stale_running
        && !saved_cancelled
        && !saved_finished
        && metrics.is_empty()
        && log.is_empty()
        && reference.is_empty()
        && note.is_empty()
        && error.is_empty()
        && actual_model.is_empty()
    {
        return None;
    }
    Some(QualityRunSnapshot {
        running: false,
        finished: if stale_running { true } else { saved_finished },
        cancelled: saved_cancelled || stale_running,
        reference,
        note,
        actual_model,
        frame_step: snapshot_frame_step,
        metrics,
        files,
        log,
        error,
    })
}

/// 配置模型 + 运行快照 → v4 文档（类型化便捷入口）。
#[must_use]
pub fn page_document_json(
    config: &super::QualityPageConfig,
    snapshot: &QualityRunSnapshot,
) -> String {
    persisted_document_json(&config.to_json_value(), snapshot)
}
