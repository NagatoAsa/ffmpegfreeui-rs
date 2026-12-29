//! 质量评测页持久化模型（桌面与 Web 服务共用）。
//!
//! 本模块只承载纯模型、v4 JSON 编解码与恢复规则；原生原子文件读写位于
//! [`native`]（`cfg(not(target_arch = "wasm32"))`），wasm 投影不编译本机文件系统代码。
//!
//! - [`QualityPageConfig`]：`QualityPage.json` v4 顶层配置（含 v1–v3 旧字段迁移与容错）；
//! - [`QualityRunModel`]/[`QualityRunSnapshot`]：评测运行状态机与逐帧结果快照；
//! - [`persisted_document_json`]：v4 文档生成（配置 + `evaluation`）；
//! - [`restore_page_document`]：文档恢复（存在性策略参数化、候选排序/去重、缺省指标回退）；
//! - [`validate_quality_document_text`]：版本/形状校验与桌面文案。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::tools::quality::{QualityMetric, VmafPool, parse_time_seconds};

mod codec;
mod run;

#[cfg(not(target_arch = "wasm32"))]
mod native;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

pub use codec::*;
pub use run::*;

#[cfg(not(target_arch = "wasm32"))]
pub use native::*;

/// `QualityPage.json` 当前 schema 版本。
pub const QUALITY_PERSIST_VERSION: u64 = 4;
/// 质量评测页状态文件名（位于数据目录根）。
pub const QUALITY_PAGE_FILE_NAME: &str = "QualityPage.json";

/// 数据目录下的质量评测页状态文件路径。
#[must_use]
pub fn quality_page_path(root: &Path) -> PathBuf {
    root.join(QUALITY_PAGE_FILE_NAME)
}

/// 指标显示顺序（与 3FUI 表格列一致）。
pub const QUALITY_METRICS: [QualityMetric; 4] = [
    QualityMetric::Psnr,
    QualityMetric::Ssim,
    QualityMetric::Vmaf,
    QualityMetric::Xpsnr,
];

/// SubSample 候选（3FUI 原版）。
pub const SUBSAMPLE_OPTIONS: [&str; 6] = ["1", "2", "3", "5", "10", "15"];
/// Pooling 候选（3FUI 原版）。
pub const POOL_OPTIONS: [VmafPool; 3] = [VmafPool::Mean, VmafPool::HarmonicMean, VmafPool::Min];
/// Pooling 显示文本（3FUI 原版）。
pub const POOL_LABELS: [&str; 3] = ["mean", "harmonic_mean", "min"];
/// 各指标默认 2SE 上限文本（与上游 Designer 默认一致）。
pub const DEFAULT_PSNR_THRESHOLD: &str = "0.1";
/// SSIM 默认 2SE 上限文本。
pub const DEFAULT_SSIM_THRESHOLD: &str = "0.001";
/// VMAF 默认 2SE 上限文本。
pub const DEFAULT_VMAF_THRESHOLD: &str = "0.1";
/// XPSNR 默认 2SE 上限文本。
pub const DEFAULT_XPSNR_THRESHOLD: &str = "0.1";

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

/// 持久化模型选择（`model` 字段；AUTO 归一为 `label="AUTO"`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityPageModel {
    /// 模型标签（内置版本名、本地模型路径或 `AUTO`）。
    pub label: String,
    /// 是否使用 CUDA 变体。
    pub cuda: bool,
    /// 是否为本地 JSON 模型。
    pub local: bool,
}

impl Default for QualityPageModel {
    fn default() -> Self {
        Self {
            label: "AUTO".to_owned(),
            cuda: false,
            local: false,
        }
    }
}

impl QualityPageModel {
    /// 是否为 AUTO 选择。
    #[must_use]
    pub fn is_auto(&self) -> bool {
        self.label.eq_ignore_ascii_case("AUTO")
    }
}

/// `QualityPage.json` v4 顶层配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityPageConfig {
    /// 原视频路径。
    pub reference: String,
    /// 对比文件路径列表。
    pub candidates: Vec<String>,
    /// 片头时间戳文本。
    pub head: String,
    /// 片尾时间戳文本。
    pub tail: String,
    /// 指标启用：[PSNR, SSIM, VMAF, XPSNR]。
    pub metric_flags: [bool; 4],
    /// 指标自适应抽样启用（仅启用项有意义）。
    pub sampling_flags: [bool; 4],
    /// 各指标 2SE 上限文本。
    pub thresholds: [String; 4],
    /// 长片掐头去尾。
    pub trim_edges: bool,
    /// 剔除最高、最低各 5% 的帧权重。
    pub trim_outliers: bool,
    /// Pooling 下拉下标。
    pub pool_index: usize,
    /// SubSample 下拉下标。
    pub subsample_index: usize,
    /// VMAF 模型选择。
    pub model: QualityPageModel,
    /// 本地模型路径列表。
    pub local_models: Vec<String>,
    /// 图表指标下标。
    pub chart_metric: usize,
}

impl Default for QualityPageConfig {
    fn default() -> Self {
        Self {
            reference: String::new(),
            candidates: Vec::new(),
            head: String::new(),
            tail: String::new(),
            metric_flags: [false, true, true, true],
            sampling_flags: [false, true, true, true],
            thresholds: [
                DEFAULT_PSNR_THRESHOLD.to_owned(),
                DEFAULT_SSIM_THRESHOLD.to_owned(),
                DEFAULT_VMAF_THRESHOLD.to_owned(),
                DEFAULT_XPSNR_THRESHOLD.to_owned(),
            ],
            trim_edges: false,
            trim_outliers: false,
            pool_index: 0,
            subsample_index: 0,
            model: QualityPageModel::default(),
            local_models: Vec::new(),
            chart_metric: 0,
        }
    }
}

impl QualityPageConfig {
    /// 从页面文档读取配置（v4 字段；v1–v3 `start`/`duration` 迁移；字段缺失/类型异常取默认）。
    #[must_use]
    pub fn from_document(value: &Value) -> Self {
        let mut config = Self::default();
        if let Some(text) = value.get("reference").and_then(Value::as_str) {
            config.reference = text.to_owned();
        }
        if let Some(items) = value.get("candidates").and_then(Value::as_array) {
            config.candidates = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        // v3 及更早版本用「评测长度/起始时间」；v4 起改为片头/片尾时间戳。
        let has_head_tail = value.get("head").is_some() || value.get("tail").is_some();
        if let Some(text) = value.get("head").and_then(Value::as_str) {
            config.head = text.to_owned();
        }
        if let Some(text) = value.get("tail").and_then(Value::as_str) {
            config.tail = text.to_owned();
        }
        if !has_head_tail {
            // 旧配置迁移：start = 起点 → 片头时间戳；start + duration → 片尾时间戳。
            let legacy_start = value
                .get("start")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let legacy_duration = value
                .get("duration")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !legacy_start.is_empty() {
                config.head = legacy_start.to_owned();
            }
            let start_seconds = if legacy_start.is_empty() {
                Some(0.0)
            } else {
                parse_time_seconds(legacy_start)
            };
            let duration_seconds = if legacy_duration.is_empty() {
                None
            } else {
                parse_time_seconds(legacy_duration).filter(|duration| *duration > 0.0)
            };
            if let (Some(start_seconds), Some(duration_seconds)) = (start_seconds, duration_seconds)
            {
                config.tail = format_seconds_text(start_seconds + duration_seconds);
            }
        }
        let mut has_sampling_config = false;
        if let Some(flags) = value.get("metric_flags").and_then(Value::as_array) {
            for (index, flag) in flags.iter().take(4).enumerate() {
                config.metric_flags[index] = flag.as_bool().unwrap_or(true);
            }
            // 旧版（v2 及更早）没有抽样字段：启用项一律按常规全量恢复，保持旧口径。
            if value.get("sampling_flags").is_none() {
                config.sampling_flags = [false; 4];
            }
        }
        if let Some(flags) = value.get("sampling_flags").and_then(Value::as_array) {
            has_sampling_config = true;
            for (index, flag) in flags.iter().take(4).enumerate() {
                config.sampling_flags[index] = flag.as_bool().unwrap_or(false);
            }
        }
        if let Some(thresholds) = value.get("thresholds").and_then(Value::as_array) {
            has_sampling_config = true;
            for (index, threshold) in thresholds.iter().take(4).enumerate() {
                if let Some(text) = threshold.as_str() {
                    config.thresholds[index] = text.to_owned();
                } else if let Some(number) = threshold.as_f64() {
                    config.thresholds[index] = serde_json::to_string(&number).unwrap_or_default();
                }
            }
        }
        if has_sampling_config {
            // 关闭项的抽样标记无意义，统一清零避免持久化噪音。
            for index in 0..4 {
                if !config.metric_flags[index] {
                    config.sampling_flags[index] = false;
                }
            }
        }
        if let Some(edges) = value.get("trim_edges").and_then(Value::as_bool) {
            config.trim_edges = edges;
        }
        if let Some(outliers) = value.get("trim_outliers").and_then(Value::as_bool) {
            config.trim_outliers = outliers;
        }
        if let Some(pool) = value.get("pool_index").and_then(Value::as_u64) {
            config.pool_index = (pool as usize).min(POOL_OPTIONS.len() - 1);
        }
        if let Some(subsample) = value.get("subsample_index").and_then(Value::as_u64) {
            config.subsample_index = (subsample as usize).min(SUBSAMPLE_OPTIONS.len() - 1);
        }
        if let Some(model) = value.get("model").and_then(Value::as_object) {
            let label = model
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("AUTO")
                .to_owned();
            let cuda = model.get("cuda").and_then(Value::as_bool).unwrap_or(false);
            let local = model.get("local").and_then(Value::as_bool).unwrap_or(false);
            config.model = if label.eq_ignore_ascii_case("AUTO") {
                QualityPageModel::default()
            } else {
                QualityPageModel { label, cuda, local }
            };
        }
        if let Some(models) = value.get("local_models").and_then(Value::as_array) {
            config.local_models = models
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(metric) = value.get("chart_metric").and_then(Value::as_u64) {
            config.chart_metric = (metric as usize).min(3);
        }
        config
    }

    /// 页面配置 → v4 顶层字段（与桌面历史写入一致；不写 `start`/`duration`）。
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let sampling_flags: [bool; 4] =
            std::array::from_fn(|index| self.metric_flags[index] && self.sampling_flags[index]);
        serde_json::json!({
            "reference": self.reference,
            "candidates": self.candidates,
            "head": self.head,
            "tail": self.tail,
            "metric_flags": self.metric_flags,
            "sampling_flags": sampling_flags,
            "thresholds": self.thresholds,
            "trim_edges": self.trim_edges,
            "trim_outliers": self.trim_outliers,
            "pool_index": self.pool_index,
            "subsample_index": self.subsample_index,
            "model": {
                "label": self.model.label,
                "cuda": self.model.cuda,
                "local": self.model.local,
            },
            "local_models": self.local_models,
            "chart_metric": self.chart_metric,
        })
    }

    /// 当前启用指标（固定顺序）。
    #[must_use]
    pub fn selected_metrics(&self) -> Vec<QualityMetric> {
        metrics_from_flags(self.metric_flags)
    }

    /// 当前 SubSample 步长（下标越界/非法回退 1）。
    #[must_use]
    pub fn subsample_step(&self) -> u32 {
        subsample_step_from_index(self.subsample_index)
    }
}

/// SubSample 下标 → 步长（越界/非法回退 1）。
#[must_use]
pub fn subsample_step_from_index(index: usize) -> u32 {
    SUBSAMPLE_OPTIONS
        .get(index)
        .and_then(|text| text.parse::<u32>().ok())
        .filter(|step| *step > 0)
        .unwrap_or(1)
}

/// 页面文档校验/恢复问题（桌面文案与 Web API reason 共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QualityPageDocumentError {
    /// JSON 无法解析。
    CorruptJson(String),
    /// JSON 顶层不是对象。
    NotObject,
    /// `version` 字段类型无效。
    InvalidVersion,
    /// `version` 高于当前支持版本。
    VersionNewer(u64),
    /// `evaluation` 字段不是对象。
    InvalidEvaluation,
}

impl QualityPageDocumentError {
    /// Web API blocked reason（`corrupt` / `invalid` / `version_newer`）。
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::CorruptJson(_) | Self::NotObject => "corrupt",
            Self::InvalidVersion | Self::InvalidEvaluation => "invalid",
            Self::VersionNewer(_) => "version_newer",
        }
    }

    /// 桌面加载/恢复时的中文提示（保留原文件的固定文案）。
    #[must_use]
    pub fn load_message(&self) -> String {
        match self {
            Self::CorruptJson(error) => format!(
                "质量评测页面状态文件损坏（JSON 无法解析：{error}），已保留原文件并暂停自动保存。"
            ),
            Self::NotObject => {
                "质量评测页面状态文件损坏（顶层不是对象），已保留原文件并暂停自动保存。".to_owned()
            }
            Self::InvalidVersion => {
                "质量评测页面状态文件损坏（版本字段无效），已保留原文件并暂停自动保存。".to_owned()
            }
            Self::VersionNewer(version) => {
                format!("质量评测页面状态版本较新（{version}），已保留原文件并暂停自动保存。")
            }
            Self::InvalidEvaluation => {
                "质量评测页面状态文件损坏（结果字段不是对象），已保留原文件并暂停自动保存。"
                    .to_owned()
            }
        }
    }

    /// 写前校验失败时的 `InvalidData` 文案。
    #[must_use]
    pub fn write_message(&self) -> &'static str {
        match self {
            Self::CorruptJson(_) | Self::NotObject => "QualityPage.json 已损坏，保留原文件",
            Self::InvalidVersion | Self::VersionNewer(_) | Self::InvalidEvaluation => {
                "QualityPage.json 版本或结果结构无效，保留原文件"
            }
        }
    }
}

/// 校验页面文档（JSON 对象、`version <= 4`、`evaluation` 为对象）。
///
/// # Errors
/// 文档损坏、形状非法或版本较新时返回对应 [`QualityPageDocumentError`]。
pub fn validate_quality_document_text(text: &str) -> Result<Value, QualityPageDocumentError> {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => validate_quality_document_value(value),
        Err(error) => Err(QualityPageDocumentError::CorruptJson(error.to_string())),
    }
}

/// 校验页面文档字节（写前 guard 使用；语义同 [`validate_quality_document_text`]）。
///
/// # Errors
/// 文档损坏、形状非法或版本较新时返回对应 [`QualityPageDocumentError`]。
pub fn validate_quality_document_bytes(bytes: &[u8]) -> Result<Value, QualityPageDocumentError> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value) => validate_quality_document_value(value),
        Err(error) => Err(QualityPageDocumentError::CorruptJson(error.to_string())),
    }
}

fn validate_quality_document_value(value: Value) -> Result<Value, QualityPageDocumentError> {
    let Value::Object(object) = &value else {
        return Err(QualityPageDocumentError::NotObject);
    };
    if let Some(version) = object.get("version") {
        match version.as_u64() {
            Some(version) if version <= QUALITY_PERSIST_VERSION => {}
            Some(version) => return Err(QualityPageDocumentError::VersionNewer(version)),
            None => return Err(QualityPageDocumentError::InvalidVersion),
        }
    }
    if object
        .get("evaluation")
        .is_some_and(|evaluation| !evaluation.is_object())
    {
        return Err(QualityPageDocumentError::InvalidEvaluation);
    }
    Ok(value)
}

/// 共享恢复结果：配置 + 可选运行快照。
#[derive(Debug, Clone)]
pub struct RestoredQualityPage {
    /// 迁移/规范化后的配置。
    pub config: QualityPageConfig,
    /// 恢复的运行快照（旧版仅配置文档为 `None`）。
    pub snapshot: Option<QualityRunSnapshot>,
    /// 文档是否含 `model` 对象（桌面加载用于决定是否设置待恢复模型）。
    pub model_field_present: bool,
}

/// 按共享恢复规则解析页面文档（不写盘；存在性由调用方策略决定）。
///
/// - 候选与结果文件的存在性只通过 `exists` 判断；
/// - 有候选配置时用户列表是权威来源，磁盘旧结果不会把已移除候选加回；
/// - 结果行顺序跟随候选顺序并去重；
/// - `evaluation.metrics` 为空时回退配置启用的指标。
#[must_use]
pub fn restore_page_document(value: &Value, exists: &dyn Fn(&str) -> bool) -> RestoredQualityPage {
    let mut config = QualityPageConfig::from_document(value);
    let model_field_present = value.get("model").and_then(Value::as_object).is_some();
    let had_candidates_config = value.get("candidates").and_then(Value::as_array).is_some();
    let mut snapshot = restored_snapshot_from_document(value, exists);
    if let Some(snapshot) = &mut snapshot {
        let mut candidate_paths: Vec<String> = config
            .candidates
            .iter()
            .filter(|candidate| exists(candidate))
            .cloned()
            .collect();
        if !had_candidates_config {
            for file in &snapshot.files {
                if !candidate_paths.iter().any(|path| path == &file.path) {
                    candidate_paths.push(file.path.clone());
                }
            }
        }
        config.candidates = candidate_paths;
        // 恢复行顺序跟随候选列表（用户可能重排或新增尚未评测的候选）。
        let mut ordered = Vec::with_capacity(snapshot.files.len());
        for candidate in &config.candidates {
            if let Some(position) = snapshot
                .files
                .iter()
                .position(|file| file.path == *candidate)
                && !ordered
                    .iter()
                    .any(|file: &QualityFileSnapshot| file.path == *candidate)
            {
                ordered.push(snapshot.files[position].clone());
            }
        }
        snapshot.files = ordered;
        if snapshot.metrics.is_empty() {
            snapshot.metrics = config.selected_metrics();
        }
        if snapshot.actual_model.is_empty() {
            snapshot.actual_model = snapshot
                .files
                .iter()
                .find_map(|file| {
                    file.cells
                        .iter()
                        .map(|cell| cell.actual_model.clone())
                        .find(|model| !model.is_empty())
                })
                .unwrap_or_default();
        }
    }
    RestoredQualityPage {
        config,
        snapshot,
        model_field_present,
    }
}
