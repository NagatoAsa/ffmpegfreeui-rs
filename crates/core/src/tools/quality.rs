//! 质量评测工具：PSNR / SSIM / VMAF / XPSNR 命令与结果解析。
//!
//! 对照 3FUI 6.6.6（`250a15a` / `2b7cbd5` / `7c6c99f`）：
//! ```text
//! ffmpeg -hide_banner -nostdin -probesize 50M [-copyts -start_at_zero] \
//!   [-hwaccel auto] [-ss <秒> -noaccurate_seek] -i "<dist>" \
//!   [-hwaccel auto] [-ss <秒> -noaccurate_seek] -i "<ref>" \
//!   -frames:v <N> -lavfi "<graph>" -f null -
//! ```
//! 输入硬解优先：普通指标两路各 `-hwaccel auto`；CUDA VMAF 用
//! `-hwaccel cuda -hwaccel_output_format cuda`（滤镜用 `libvmaf_cuda`，高位深
//! 输入统一 `yuv444p16le`）。主命令 exit != 0 时执行器自动执行 planner 预生成的
//! 软件回退命令一次（`-hwaccel none`；CUDA VMAF 改为 `libvmaf` 软件图、无
//! `scale_cuda`），回退成功按回退结果计分，回退也失败才判该项失败。
//! 起点 >0 时对两路输入做快速 seek，再用 `-copyts -start_at_zero` 保留时间戳、
//! 滤镜侧 `settb=AVTB,trim=start_pts=<微秒>,setpts=PTS-STARTPTS` 精确裁掉关键帧预滚；
//! 起点为 0 时不 seek（并保留旧的 `-r <源帧率>` 输入帧率参数）。
//!
//! 两路滤镜链：`settb=AVTB[,trim=start_pts=<微秒>],setpts=PTS-STARTPTS`，
//! 之后非 VMAF 指标统一 `[,scale=W:H:flags=bicubic][,format=PF]` 到参考尺寸；
//! VMAF 按 3FUI 6.6.6 对齐：按参考宽度等比缩放对比视频 + 居中补黑到同一画布
//! （奇数边/补边偏移不满足 4 像素对齐时回退 4:4:4 像素格式），不再缩放到模型分辨率。
//! 结尾：`[dist][ref]psnr=...` / `ssim=...` / **`[ref][dist]xpsnr=...`**（顺序不同）/
//! `[dist][ref]libvmaf=...`。
//!
//! VMAF 失败隔离（3FUI `2b7cbd5`）：非 HDR 源配 HDR 模型、奇数边不满足整倍数、
//! AUTO/模型准备失败只把该 VMAF 项标失败（[`QualityCommand::prefailed`]），
//! 其他指标继续执行；主动取消仍结束整批。
//!
//! 解析规则：
//! - PSNR stats `n:` + `psnr_avg:`，汇总取 stderr `average:`；
//! - SSIM stats `n:` + `All:`，汇总取 stderr `All:`；
//! - XPSNR stats 每帧 `XPSNR y/u/v` 加权 `(4Y+U+V)/6`，汇总取 stderr 或 stats 末行平均值；
//! - VMAF JSON `frames[].metrics.vmaf` + `pooled_metrics.vmaf.<pool>`，缺失汇总回退帧平均；
//! - 帧号 1 基转 0（PSNR/SSIM/XPSNR stats），VMAF JSON 的 `frameNum` 已是 0 基；
//! - `inf`/`NaN` 视为缺失：汇总回退帧平均，帧数据里剔除。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::probe::{MediaInfo, StreamInfo};

use super::{ToolCommand, ToolError, ToolProgram, file_stem, path_arg};

/// 默认 VMAF 模型（libvmaf 内置版本）。
pub mod budget;
pub mod engine;
pub mod page;
pub mod stats;
pub mod timeline;

pub use budget::{
    QualityBudget, QualityBudgetEnv, QualityBudgetPair, budget, is_high_bit_depth_pix_fmt,
};
pub use engine::{
    BranchInputParams, GraphFileMode, SharedBranchSpec, SharedInputRoute, SharedWindowPair,
    SharedWindowPlan, SharedWindowSpec, branch_input_frames, build_shared_window, parse_branch_log,
    parse_vmaf_json_prefix, select_filter,
};
pub use stats::{
    FrameScore, StatsError, StatsMetric, StratifiedFrameTable, StratifiedTableParams,
    SummaryResult, format_score_text, format_significant, format_size_text, format_threshold,
    is_image_extension, normalize_ffmetrics_value, summarize_scores,
};
pub use timeline::{
    QualityTimeline, TimelineError, cut_probe_args, parse_cut_keyframes, video_packets_args,
};

/// 自适应抽样默认 2SE 上限（与上游默认一致；0 = 该项逐帧全量）。
pub const DEFAULT_PSNR_2SE: f64 = 0.1;
/// SSIM 默认 2SE 上限。
pub const DEFAULT_SSIM_2SE: f64 = 0.001;
/// VMAF 默认 2SE 上限。
pub const DEFAULT_VMAF_2SE: f64 = 0.1;
/// XPSNR 默认 2SE 上限。
pub const DEFAULT_XPSNR_2SE: f64 = 0.1;
/// 上游默认抽样指标：SSIM / VMAF / XPSNR（PSNR 默认关闭）。
pub const DEFAULT_SAMPLING_METRICS: [QualityMetric; 3] = [
    QualityMetric::Ssim,
    QualityMetric::Vmaf,
    QualityMetric::Xpsnr,
];

/// 每项指标独立的 2SE 上限（`0` 表示该项逐帧全量）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QualitySampling {
    /// PSNR 2SE 上限。
    pub psnr: f64,
    /// SSIM 2SE 上限。
    pub ssim: f64,
    /// VMAF 2SE 上限。
    pub vmaf: f64,
    /// XPSNR 2SE 上限。
    pub xpsnr: f64,
}

impl Default for QualitySampling {
    fn default() -> Self {
        Self {
            psnr: DEFAULT_PSNR_2SE,
            ssim: DEFAULT_SSIM_2SE,
            vmaf: DEFAULT_VMAF_2SE,
            xpsnr: DEFAULT_XPSNR_2SE,
        }
    }
}

impl QualitySampling {
    /// 全部指标逐帧全量（关闭自适应抽样）。
    #[must_use]
    pub const fn full() -> Self {
        Self {
            psnr: 0.0,
            ssim: 0.0,
            vmaf: 0.0,
            xpsnr: 0.0,
        }
    }

    /// 某项指标的 2SE 上限（0 = 全量）。
    #[must_use]
    pub fn threshold(&self, metric: QualityMetric) -> f64 {
        match metric {
            QualityMetric::Psnr => self.psnr,
            QualityMetric::Ssim => self.ssim,
            QualityMetric::Vmaf => self.vmaf,
            QualityMetric::Xpsnr => self.xpsnr,
        }
    }

    /// 设置某项指标的 2SE 上限。
    pub fn set(&mut self, metric: QualityMetric, value: f64) {
        match metric {
            QualityMetric::Psnr => self.psnr = value,
            QualityMetric::Ssim => self.ssim = value,
            QualityMetric::Vmaf => self.vmaf = value,
            QualityMetric::Xpsnr => self.xpsnr = value,
        }
    }

    /// 所给指标集合中是否存在需要抽样（上限 > 0）的项。
    #[must_use]
    pub fn any_sampling(&self, metrics: &[QualityMetric]) -> bool {
        metrics.iter().any(|metric| self.threshold(*metric) > 0.0)
    }
}

/// 把阈值规范化为约 2 位有效数字（与上游阈值输入规范一致）；无效/负数返回 `None`。
#[must_use]
pub fn normalize_threshold(value: f64) -> Option<f64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let formatted = stats::format_threshold(value);
    let normalized = formatted.parse::<f64>().ok()?;
    normalized.is_finite().then_some(normalized)
}

/// 校验并规范化抽样阈值（非有限/负数报错；每项按 2 位有效数字文本规范化）。
///
/// # Errors
/// 任一阈值非法时返回 [`ToolError::InvalidArgument`]。
pub fn normalize_sampling(sampling: QualitySampling) -> Result<QualitySampling, ToolError> {
    let mut normalized = QualitySampling::full();
    for metric in [
        QualityMetric::Psnr,
        QualityMetric::Ssim,
        QualityMetric::Vmaf,
        QualityMetric::Xpsnr,
    ] {
        let raw = sampling.threshold(metric);
        let value = normalize_threshold(raw).ok_or_else(|| {
            ToolError::InvalidArgument(format!(
                "{} 的 2SE 上限必须是有限非负数（0 表示逐帧全量）",
                metric.label()
            ))
        })?;
        normalized.set(metric, value);
    }
    Ok(normalized)
}

/// 长片掐头去尾/去极值（默认全部关闭）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct QualityTrim {
    /// 掐头去尾（原视频时长 ≥ 30 分钟才生效；各跳过 5 分钟，切点按关键帧对齐）。
    pub edges: bool,
    /// 手动片头时间（秒；优先于自动切点）。
    pub head_seconds: Option<f64>,
    /// 手动片尾时间（秒；优先于自动切点）。
    pub tail_seconds: Option<f64>,
    /// 剔除最高、最低各 5% 的帧权重（原视频 ≥ 10 分钟且非图片才生效；只影响统计）。
    pub outliers: bool,
}

pub const DEFAULT_VMAF_MODEL: &str = "vmaf_v0.6.1";

/// 非 HDR 源 + HDR 模型（3FUI `Vmaf非Hdr源错误`）。
pub const VMAF_NON_HDR_ERROR: &str = "HDR模型但是是非HDR源";

/// 奇数边且原视频宽高不是所有对比视频对应宽高的整数倍（3FUI `Vmaf奇数边错误`）。
pub const VMAF_ODD_EDGE_ERROR: &str =
    "存在奇数边，且原视频宽、高不是所有对比视频对应宽、高的整数倍";

/// 无法读取原视频或对比视频尺寸，不能做 VMAF 对齐（3FUI 运行前检查）。
pub const VMAF_MISSING_SIZE_ERROR: &str = "无法读取原视频或对比视频的尺寸，不能进行 VMAF 对齐";

/// 质量指标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum QualityMetric {
    /// 峰值信噪比。
    #[default]
    Psnr,
    /// 结构相似性。
    Ssim,
    /// Netflix VMAF（需要 libvmaf 滤镜）。
    Vmaf,
    /// 扩展加权 PSNR（xpsnr 滤镜）。
    Xpsnr,
}

impl QualityMetric {
    /// 命令/文件名用的短名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Psnr => "psnr",
            Self::Ssim => "ssim",
            Self::Vmaf => "vmaf",
            Self::Xpsnr => "xpsnr",
        }
    }

    /// UI 展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Psnr => "PSNR",
            Self::Ssim => "SSIM",
            Self::Vmaf => "VMAF",
            Self::Xpsnr => "XPSNR",
        }
    }
}

/// 失败项单元格/记录文案（3FUI `获取指标文本`）。
///
/// VMAF 的「非 HDR」与「奇数边」有专用状态：表格里非 HDR 显示 `非HDR`、奇数边显示
/// `ERROR`；日志/导出里奇数边仍记为「失败」（`for_log=true`），与 3FUI
/// `格式化指标记录` 一致。表格、导出与运行日志统一走本函数，避免三处文案漂移。
#[must_use]
pub fn metric_failure_text(metric: QualityMetric, error: &str, for_log: bool) -> &'static str {
    if metric == QualityMetric::Vmaf {
        if error == VMAF_NON_HDR_ERROR {
            return "非HDR";
        }
        if !for_log && error == VMAF_ODD_EDGE_ERROR {
            return "ERROR";
        }
    }
    "失败"
}

/// VMAF 汇总池化方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VmafPool {
    /// 算术平均。
    #[default]
    Mean,
    /// 调和平均。
    HarmonicMean,
    /// 最小值。
    Min,
}

impl VmafPool {
    /// libvmaf 参数值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mean => "mean",
            Self::HarmonicMean => "harmonic_mean",
            Self::Min => "min",
        }
    }
}

/// VMAF 模型来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmafModelSource {
    /// libvmaf 内置版本（如 `vmaf_v0.6.1`）。
    Builtin(String),
    /// 本地 `.json` 模型文件。
    File(PathBuf),
}

/// 一个可选 VMAF 模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmafModel {
    /// UI 展示名（内置版本号或文件路径）。
    pub label: String,
    /// 模型来源。
    pub source: VmafModelSource,
}

impl VmafModel {
    /// 内置版本模型。
    pub fn builtin(version: impl Into<String>) -> Self {
        let version = version.into();
        Self {
            label: version.clone(),
            source: VmafModelSource::Builtin(version),
        }
    }

    /// 本地模型文件。
    pub fn file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            label: path.display().to_string(),
            source: VmafModelSource::File(path),
        }
    }

    /// 传给 `libvmaf model=` 的参数值（`version=...` 或 `path=...`）。
    pub fn model_arg(&self) -> String {
        match &self.source {
            VmafModelSource::Builtin(version) => format!("version={version}"),
            VmafModelSource::File(path) => format!("path={}", path_arg(path)),
        }
    }
}

/// 一个可展示/可选择的 VMAF 模型项（对齐 3FUI `VmafModelDisplayItem`）。
///
/// `DisplayText` 规则与 3FUI 一致：`V1 · 4K · 3H · HFR · HDR · CUDA`，
/// AUTO/本地模型/浏览入口使用各自文案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmafModelItem {
    /// 模型（内置版本或本地 JSON 文件）。
    pub model: VmafModel,
    /// 主版本号（-1 = 无法识别；AUTO 用 -1）。
    pub version_major: i32,
    /// 版本胶囊文本（如 `V1`；AUTO 为 `AUTO`）。
    pub version_label: String,
    /// 观看距离文本（如 `3H` / `1.5H`；无则空）。
    pub viewing_distance: String,
    /// 是否 4K 模型。
    pub is_4k: bool,
    /// 是否 HDR 模型。
    pub is_hdr: bool,
    /// 是否高帧率模型。
    pub is_hfr: bool,
    /// 是否非 NEG 旧版模型。
    pub is_non_neg: bool,
    /// 是否来自当前运行库扫描（官方目录补充项为 false）。
    pub is_runtime_detected: bool,
    /// 是否 CUDA 变体（仅 V0 NEG 提供）。
    pub use_cuda: bool,
    /// 是否本地 JSON 模型。
    pub is_local: bool,
    /// 是否 AUTO 项。
    pub is_auto: bool,
    /// 是否「其他模型」：经 `检查其他 VMAF 模型` 实际验证可用后按原名追加（3FUI `IsOtherModel`）。
    pub is_other: bool,
}

impl VmafModelItem {
    /// AUTO 项。
    pub fn auto() -> Self {
        Self {
            model: VmafModel::builtin(DEFAULT_VMAF_MODEL),
            version_major: -1,
            version_label: "AUTO".to_owned(),
            viewing_distance: String::new(),
            is_4k: false,
            is_hdr: false,
            is_hfr: false,
            is_non_neg: false,
            is_runtime_detected: true,
            use_cuda: false,
            is_local: false,
            is_auto: true,
            is_other: false,
        }
    }

    /// 本地 JSON 模型项。
    pub fn local(path: impl Into<PathBuf>) -> Self {
        let model = VmafModel::file(path);
        Self {
            model,
            version_major: -1,
            version_label: "本地".to_owned(),
            viewing_distance: String::new(),
            is_4k: false,
            is_hdr: false,
            is_hfr: false,
            is_non_neg: false,
            is_runtime_detected: false,
            use_cuda: false,
            is_local: true,
            is_auto: false,
            is_other: false,
        }
    }

    /// 3FUI 下拉框显示文本。
    #[must_use]
    pub fn display_text(&self) -> String {
        if self.is_other || self.is_non_neg {
            return self.model.label.clone();
        }
        if self.is_auto {
            return "AUTO".to_owned();
        }
        if self.is_local {
            let name = self
                .model
                .label
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&self.model.label);
            return if name.is_empty() {
                "本地模型".to_owned()
            } else {
                format!("本地 · {name}")
            };
        }
        let mut parts: Vec<&str> = Vec::new();
        if !self.version_label.is_empty() {
            parts.push(self.version_label.as_str());
        }
        if self.is_4k {
            parts.push("4K");
        }
        if !self.viewing_distance.is_empty() {
            parts.push(self.viewing_distance.as_str());
        }
        if self.is_hfr {
            parts.push("HFR");
        }
        if self.is_hdr {
            parts.push("HDR");
        }
        if self.use_cuda {
            parts.push("CUDA");
        }
        if parts.is_empty() {
            self.model.label.clone()
        } else {
            parts.join(" · ")
        }
    }

    /// 传给 `libvmaf model=` 的参数值。
    #[must_use]
    pub fn model_arg(&self) -> String {
        self.model.model_arg()
    }
}

/// 解析单个内置模型名（对齐 3FUI `解析Vmaf模型显示项`）。
///
/// 返回 `None` 表示不进入普通模型列表（float/bootstrap 分支、无版本号等）。
#[must_use]
pub fn parse_vmaf_model_item(name: &str) -> Option<VmafModelItem> {
    let raw = name.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let model_name = lower.strip_prefix("hdr_").unwrap_or(&lower);
    // float 与 bootstrap(b) 模型属于兼容/研究分支，不进入面向普通用户的模型列表。
    if model_name.starts_with("vmaf_float_")
        || model_name.starts_with("vmaf_b_")
        || model_name.starts_with("vmaf_float_b_")
    {
        return None;
    }
    let version_re = regex::Regex::new(
        r"(?:^|_)v(?P<major>\d+)\.(?P<minor>\d+)\.(?P<patch>\d+)(?P<neg>neg)?(?:_|$)",
    )
    .ok()?;
    let captures = version_re.captures(&lower)?;
    let major = captures
        .name("major")
        .and_then(|value| value.as_str().parse::<i32>().ok())?;
    let is_neg = captures.name("neg").is_some();
    let distance_re = regex::Regex::new(r"(?:^|_)(?P<whole>\d+)d(?P<fraction>\d+)h(?:_|$)").ok()?;
    let viewing_distance = distance_re
        .captures(&lower)
        .map(|captures| {
            let whole = captures
                .name("whole")
                .map(|value| value.as_str())
                .unwrap_or("");
            let fraction = captures
                .name("fraction")
                .map(|value| value.as_str().trim_end_matches('0'))
                .unwrap_or("");
            if fraction.is_empty() {
                format!("{whole}H")
            } else {
                format!("{whole}.{fraction}H")
            }
        })
        .unwrap_or_default();
    Some(VmafModelItem {
        model: VmafModel::builtin(raw),
        version_major: major,
        version_label: format!("V{major}"),
        viewing_distance,
        is_4k: lower.contains("_4k_") || lower.contains("_2160"),
        is_hdr: lower.starts_with("hdr_vmaf_"),
        is_hfr: lower.contains("_hfr_"),
        is_non_neg: major == 0 && !is_neg,
        is_runtime_detected: true,
        use_cuda: false,
        is_local: false,
        is_auto: false,
        is_other: false,
    })
}

/// 3FUI `获取Vmaf主版本`：从模型名首个 `(?:^|_)v(\d+)\.` 取主版本；找不到/溢出返回 -1。
///
/// 与 `解析Vmaf模型显示项` 内要求完整 `vX.Y.Z` 的版本匹配不同：排序、CUDA 项生成和
/// AUTO 选择在上游都通过该 helper 重新读取模型名，这里保持一致（不直接信任结构体字段）。
fn vmaf_major_version(model: &str) -> i32 {
    let lower = model.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for index in 0..bytes.len() {
        if bytes[index] != b'v' || (index > 0 && bytes[index - 1] != b'_') {
            continue;
        }
        let digits_start = index + 1;
        let mut cursor = digits_start;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor > digits_start && cursor < bytes.len() && bytes[cursor] == b'.' {
            return lower[digits_start..cursor].parse::<i32>().unwrap_or(-1);
        }
    }
    -1
}

/// 3FUI `官方HdrVmaf模型`：官方 HDR 模型目录（运行库未检测到时也显示，`is_runtime_detected=false`）。
pub const OFFICIAL_HDR_VMAF_MODELS: &[&str] = &[
    "hdr_vmaf_v1.1.8_3d0h",
    "hdr_vmaf_v1.1.8_5d0h",
    "hdr_vmaf_v1.1.8_1d5h_2160",
    "hdr_vmaf_v1.1.8_3d0h_2160",
    "hdr_vmaf_v1.1.8_hfr_3d0h",
    "hdr_vmaf_v1.1.8_hfr_5d0h",
    "hdr_vmaf_v1.1.8_hfr_1d5h_2160",
    "hdr_vmaf_v1.1.8_hfr_3d0h_2160",
];

/// 「检查其他 VMAF 模型」验证命令的超时（3FUI `TimeSpan.FromSeconds(10)`）。
pub const VMAF_MODEL_VALIDATE_TIMEOUT: crate::time::Duration = crate::time::Duration::from_secs(10);

/// 3FUI `获取其他Vmaf候选模型`：运行库扫描名中尚未列入下拉框的模型。
///
/// 规则：trim、去空；与已列出项大小写不敏感去重；Distinct(OrdinalIgnoreCase)；
/// 按 OrdinalIgnoreCase 排序（升序）。
#[must_use]
pub fn vmaf_other_candidates(scanned: &[String], listed: &[VmafModelItem]) -> Vec<String> {
    let listed_names: std::collections::HashSet<String> = listed
        .iter()
        // 3FUI 传入的 displayItems 不含 AUTO 项；AUTO 的占位 model 值不应占用候选名额。
        .filter(|item| !item.is_auto)
        .map(|item| item.model.label.trim().to_ascii_lowercase())
        .collect();
    let mut candidates: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for name in scanned {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let lowered = name.to_ascii_lowercase();
        if listed_names.contains(&lowered) || !seen.insert(lowered) {
            continue;
        }
        candidates.push(name.to_owned());
    }
    candidates.sort_by(|left, right| compare_ordinal_ignore_ascii_case(left, right));
    candidates
}

/// 与 .NET `StringComparer.OrdinalIgnoreCase` 对 ASCII 模型名等价：先转大写再按序数比较。
///
/// 不能用 `to_ascii_lowercase()` 排序：小写字母（97..122）排在下划线（95）之后，
/// 而 OrdinalIgnoreCase 使用大写序数（`A`..`Z` = 65..90），排在 `_` 之前。
fn compare_ordinal_ignore_ascii_case(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_ascii_uppercase().cmp(&right.to_ascii_uppercase())
}

/// 3FUI `验证其他Vmaf模型Async` 的 argv（ffmpeg 之后）：用合成灰画面确认该模型能被普通 libvmaf 实际加载。
///
/// 3FUI 原命令（逐字）：
/// `-nostdin -hide_banner -v error -f lavfi -i color=c=gray:s=192x192:r=1:d=1
///  -filter_complex "[0:v]split=2[dist][ref];[dist][ref]libvmaf=model=version={model}:n_threads=1"
///  -frames:v 1 -f null -`
#[must_use]
pub fn validate_vmaf_model_args(model: &str) -> Vec<String> {
    vec![
        "-nostdin".to_owned(),
        "-hide_banner".to_owned(),
        "-v".to_owned(),
        "error".to_owned(),
        "-f".to_owned(),
        "lavfi".to_owned(),
        "-i".to_owned(),
        "color=c=gray:s=192x192:r=1:d=1".to_owned(),
        "-filter_complex".to_owned(),
        format!("[0:v]split=2[dist][ref];[dist][ref]libvmaf=model=version={model}:n_threads=1"),
        "-frames:v".to_owned(),
        "1".to_owned(),
        "-f".to_owned(),
        "null".to_owned(),
        "-".to_owned(),
    ]
}

/// 构造「检查其他 VMAF 模型」的单模型验证命令（3FUI 原命令；调用方须在 10s 超时内执行）。
#[must_use]
pub fn build_validate_vmaf_model_stage(model: &str) -> crate::preset::GeneratedStage {
    use crate::preset::CommandStage;
    let argv = validate_vmaf_model_args(model);
    // 3FUI 原命令对 -filter_complex 参数加双引号（Windows 命令行语义），display 逐字保留。
    let filter = argv
        .iter()
        .position(|arg| arg == "-filter_complex")
        .and_then(|index| argv.get(index + 1))
        .cloned()
        .unwrap_or_default();
    let quoted: Vec<String> = argv
        .iter()
        .map(|arg| {
            if *arg == filter && !filter.is_empty() {
                format!("\"{filter}\"")
            } else {
                arg.clone()
            }
        })
        .collect();
    let display = quoted.join(" ");
    crate::preset::GeneratedStage {
        stage: CommandStage::NormalSingle,
        command_line: display,
        description: format!("验证其他 VMAF 模型：{model}"),
        ..crate::preset::GeneratedStage::default()
    }
}

/// 构建下拉框模型项：AUTO + 排序后的内置模型（可选 CUDA 变体）。
///
/// 与 3FUI `构建Vmaf模型显示项` 一致：过滤 float/bootstrap；同一模型去重；
/// 仅 V0 NEG 模型在 `libvmaf_cuda` 可用时生成 CUDA 项。
#[must_use]
pub fn build_vmaf_model_items(names: &[String], cuda_available: bool) -> Vec<VmafModelItem> {
    let mut base: Vec<VmafModelItem> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for name in names {
        let raw = name.trim();
        if raw.is_empty() || !seen.insert(raw.to_ascii_lowercase()) {
            continue;
        };
        let Some(item) = parse_vmaf_model_item(raw) else {
            continue;
        };
        // 非 NEG 旧模型仅能通过「检查其他 VMAF 模型」逐项验证后按原名显示。
        if !item.is_non_neg {
            base.push(item);
        }
    }
    // 官方目录与运行库扫描分开：旧 FFmpeg 也显示 HDR 胶囊，但不能把目录项当成已安装模型。
    for name in OFFICIAL_HDR_VMAF_MODELS {
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        if let Some(mut item) = parse_vmaf_model_item(name) {
            item.is_runtime_detected = false;
            base.push(item);
        }
    }
    base.sort_by(compare_vmaf_model_items);
    let mut items = vec![VmafModelItem::auto()];
    for item in base {
        let is_cuda_capable =
            !item.is_hdr && vmaf_major_version(&item.model.label) == 0 && cuda_available;
        items.push(item.clone());
        if is_cuda_capable {
            let mut cuda = item;
            cuda.use_cuda = true;
            items.push(cuda);
        }
    }
    items
}

/// 3FUI 模型排序：版本降序 → HDR → HFR → 4K → 观看距离 → 名称。
fn compare_vmaf_model_items(left: &VmafModelItem, right: &VmafModelItem) -> std::cmp::Ordering {
    vmaf_major_version(&right.model.label)
        .cmp(&vmaf_major_version(&left.model.label))
        .then_with(|| left.is_hdr.cmp(&right.is_hdr))
        .then_with(|| left.is_hfr.cmp(&right.is_hfr))
        .then_with(|| left.is_4k.cmp(&right.is_4k))
        .then_with(|| {
            compare_ordinal_ignore_ascii_case(&left.viewing_distance, &right.viewing_distance)
        })
        .then_with(|| compare_ordinal_ignore_ascii_case(&left.model.label, &right.model.label))
}

/// AUTO 模型选择（对齐 3FUI `解析AutoVmaf模型`）。
///
/// `items` 需包含 AUTO 与内置模型项；`is_hdr` 决定优先选择 HDR 模型，缺少时回退 SDR 并给出说明。
pub fn select_auto_vmaf_model(
    items: &[VmafModelItem],
    width: u32,
    height: u32,
    fps: f64,
    is_hdr: bool,
) -> Result<(VmafModelItem, String), String> {
    if width == 0 || height == 0 {
        return Err(
            "无法读取原视频尺寸，不能自动选择 VMAF 模型。请检查原视频或手动选择模型。".to_owned(),
        );
    }
    // 3FUI 6.6.6（`7c6c99f`）：长边 > 2560 或短边 > 1440 才选 4K 档。
    // 2560×1440 恰好不选 4K（上游经验规则，不是标准分辨率定义）。
    let is_4k = width.max(height) > 2560 || width.min(height) > 1440;
    let high_frame_rate = fps.is_finite() && fps >= 48.0;
    let candidates: Vec<&VmafModelItem> = items
        .iter()
        .filter(|item| {
            !item.is_auto
                && !item.is_local
                && !item.is_non_neg
                && !item.is_other
                && !item.use_cuda
                && item.is_runtime_detected
                && item.is_4k == is_4k
        })
        .collect();
    let mut selected = if is_hdr {
        pick_same_tier_vmaf(
            candidates.iter().copied().filter(|item| item.is_hdr),
            is_4k,
            high_frame_rate,
        )
    } else {
        None
    };
    if selected.is_none() {
        selected = pick_same_tier_vmaf(
            candidates.iter().copied().filter(|item| !item.is_hdr),
            is_4k,
            high_frame_rate,
        );
    }
    let Some(selected) = selected else {
        return Err(format!(
            "未找到{}档适用的 V1 或 V0 NEG 模型。请刷新模型列表、更新 FFmpeg 或手动选择模型。",
            if is_4k { "4K" } else { "非4K" }
        ));
    };
    let mut note = format!(
        "AUTO → {}（{}）",
        selected.display_text(),
        selected.model.label
    );
    if is_hdr && !selected.is_hdr {
        note.push_str("；警告：原视频为 HDR，但缺少同档 HDR 模型，已回退 SDR；分数不代表经过 HDR 校准的感知质量，建议更新 FFmpeg 后使用 HDR 模型");
    }
    if vmaf_major_version(&selected.model.label) == 0 {
        note.push_str("；同分辨率缺少适用 V1，已回退 V0 NEG");
    }
    if high_frame_rate && !selected.is_hfr {
        note.push_str("；缺少匹配的 HFR 模型，使用普通模型");
    }
    if !fps.is_finite() || fps <= 0.0 {
        note.push_str("；无法读取帧率，使用普通模型");
    }
    if fps.is_finite() && fps > 60.0 {
        note.push_str(
            "；HFR 比普通版更合理，但已超出其明确的约 50/60 fps 校准区间，结果仅供参考。",
        );
    }
    Ok((selected, note))
}

/// 3FUI `选择同档Vmaf模型`：先选 V1（HFR 优先、首选观看距离、版本降序、名称升序），
/// 同档没有适用 V1 时回退到版本降序的首个 V0 NEG；其他模型一律不参与。
fn pick_same_tier_vmaf<'a>(
    candidates: impl Iterator<Item = &'a VmafModelItem>,
    is_4k: bool,
    high_frame_rate: bool,
) -> Option<VmafModelItem> {
    let preferred_distance = if is_4k { "1.5H" } else { "3H" };
    let candidates: Vec<&VmafModelItem> = candidates.collect();
    let mut v1: Vec<&VmafModelItem> = candidates
        .iter()
        .copied()
        .filter(|item| {
            vmaf_major_version(&item.model.label) == 1 && (high_frame_rate || !item.is_hfr)
        })
        .collect();
    v1.sort_by(|left, right| {
        (high_frame_rate && right.is_hfr)
            .cmp(&(high_frame_rate && left.is_hfr))
            .then_with(|| {
                let left_key = if left.viewing_distance == preferred_distance {
                    0
                } else {
                    1
                };
                let right_key = if right.viewing_distance == preferred_distance {
                    0
                } else {
                    1
                };
                left_key.cmp(&right_key)
            })
            .then_with(|| {
                parse_version_tuple(&right.model.label).cmp(&parse_version_tuple(&left.model.label))
            })
            .then_with(|| compare_ordinal_ignore_ascii_case(&left.model.label, &right.model.label))
    });
    if let Some(selected) = v1.into_iter().next() {
        return Some(selected.clone());
    }
    let mut v0: Vec<&VmafModelItem> = candidates
        .into_iter()
        .filter(|item| {
            vmaf_major_version(&item.model.label) == 0
                && item.model.label.to_ascii_lowercase().contains("neg")
        })
        .collect();
    v0.sort_by(|left, right| {
        parse_version_tuple(&right.model.label).cmp(&parse_version_tuple(&left.model.label))
    });
    v0.into_iter().next().cloned()
}

/// 解析 `X.Y.Z` 版本元组（缺失返回 `(0,0,0)`）。
fn parse_version_tuple(name: &str) -> (u32, u32, u32) {
    let Some(captures) = regex::Regex::new(r"(?P<major>\d+)\.(?P<minor>\d+)\.(?P<patch>\d+)")
        .ok()
        .and_then(|regex| regex.captures(name))
    else {
        return (0, 0, 0);
    };
    let value = |key: &str| {
        captures
            .name(key)
            .and_then(|value| value.as_str().parse::<u32>().ok())
            .unwrap_or(0)
    };
    (value("major"), value("minor"), value("patch"))
}

/// 判断色彩传递特性是否为 HDR（PQ/HLG）。
#[must_use]
pub fn is_hdr_transfer(transfer: Option<&str>) -> bool {
    matches!(
        transfer.map(|value| value.trim().to_ascii_lowercase()),
        Some(value) if value == "smpte2084" || value == "arib-std-b67" || value == "pq" || value == "hlg"
    )
}

/// 解析评测时间：秒数 / `分:秒` / `时:分:秒`（对齐 3FUI，负数无效）。
#[must_use]
pub fn parse_time_seconds(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(value) = text.parse::<f64>() {
        return (value.is_finite() && value >= 0.0).then_some(value);
    }
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let mut values = Vec::with_capacity(parts.len());
    for part in &parts {
        let value = part.trim().parse::<f64>().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        values.push(value);
    }
    Some(if parts.len() == 2 {
        values[0] * 60.0 + values[1]
    } else {
        values[0] * 3600.0 + values[1] * 60.0 + values[2]
    })
}

/// 帧率文本（`30000/1001` / `29.97`）→ f64；未知返回 0。
#[must_use]
pub fn parse_frame_rate_text(value: &str) -> f64 {
    let text = value.trim();
    if text.is_empty() || text == "0/0" || text.eq_ignore_ascii_case("N/A") {
        return 0.0;
    }
    if let Some((numerator, denominator)) = text.split_once('/') {
        let numerator = numerator.trim().parse::<f64>().ok();
        let denominator = denominator.trim().parse::<f64>().ok();
        if let (Some(numerator), Some(denominator)) = (numerator, denominator)
            && denominator != 0.0
        {
            return numerator / denominator;
        }
    }
    text.parse::<f64>().unwrap_or(0.0)
}

/// 一个对比文件。
#[derive(Debug, Clone, PartialEq)]
pub struct QualityCandidate {
    /// 对比文件路径。
    pub path: PathBuf,
    /// 该文件的媒体信息（规划命令需要 fps/尺寸/像素格式/时长）。
    pub media: Option<MediaInfo>,
}

impl QualityCandidate {
    /// 新建对比文件。
    pub fn new(path: impl Into<PathBuf>, media: Option<MediaInfo>) -> Self {
        Self {
            path: path.into(),
            media,
        }
    }
}

/// 质量评测任务描述（一次评测：一个参考视频 + N 个对比文件 + 多项指标）。
#[derive(Debug, Clone, PartialEq)]
pub struct QualityJob {
    /// 参考视频路径。
    pub reference: PathBuf,
    /// 参考视频媒体信息。
    pub reference_media: Option<MediaInfo>,
    /// 对比文件列表。
    pub candidates: Vec<QualityCandidate>,
    /// 要跑的指标（空 = 不跑）。
    pub metrics: Vec<QualityMetric>,
    /// VMAF 模型（`None` 用内置 [`DEFAULT_VMAF_MODEL`]）。
    pub model: Option<VmafModel>,
    /// 帧子采样（`n_subsample`，>=1）。
    pub subsample: u32,
    /// 汇总池化方式。
    pub pool: VmafPool,
    /// 起始时间（秒）。
    pub start: f64,
    /// 评测时长（秒，`None` = 参考视频全长）。
    pub duration: Option<f64>,
    /// stats/JSON 输出目录（由调用方用 `TempArtifacts` 创建与清理）。
    pub stats_dir: PathBuf,
    /// VMAF 线程数（`None` = max(1, CPU 核数 - 1)）。
    pub threads: Option<u32>,
    /// 是否使用 `libvmaf_cuda`（需要 libvmaf_cuda 滤镜；仅影响 VMAF 指标）。
    pub vmaf_cuda: bool,
    /// 自适应抽样 2SE 上限（每项独立；`0` = 该项逐帧全量）。
    pub sampling: QualitySampling,
    /// 长片掐头去尾/去极值（默认关闭）。
    pub trim: QualityTrim,
    /// 随机种子（`None` = 运行时随机；显式用于复现/测试）。
    pub seed: Option<u32>,
    /// 是否使用统一共享引擎：`true` = 共享解码/抽样/2SE/时间轴；
    /// `false` = 保留逐指标 `QualityCommand` 兼容路径（回归基准/旧测试）。
    pub unified: bool,
}

/// 一条待执行的评测命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityCommand {
    /// 指标。
    pub metric: QualityMetric,
    /// 对比文件路径。
    pub candidate: PathBuf,
    /// 可执行命令。
    pub command: ToolCommand,
    /// 软件解码回退命令：硬解命令 exit != 0 时由执行器重试一次。
    ///
    /// 普通指标回退为 `-hwaccel none`（滤镜图不变）；CUDA VMAF 回退为软件
    /// `libvmaf` 滤镜图（无 CUDA hwaccel/`scale_cuda`）。预失败项为 `None`。
    pub fallback: Option<ToolCommand>,
    /// 逐帧 stats 文件（PSNR/SSIM/XPSNR；VMAF 为 `None`）。
    pub stats_path: Option<PathBuf>,
    /// VMAF JSON 日志（仅 VMAF）。
    pub vmaf_log_path: Option<PathBuf>,
    /// 预失败原因：不启动 FFmpeg，直接把该指标项记为失败（3FUI 失败隔离）。
    ///
    /// 用于「非 HDR 源 + HDR 模型」「奇数边不满足整倍数」「AUTO/模型准备失败」等
    /// 运行前即可判定的 VMAF 失败；`None` 表示正常执行。
    pub prefailed: Option<String>,
}

impl QualityCommand {
    /// 预失败项：不启动 FFmpeg，只把该指标项标记为失败。
    pub fn prefailed(
        metric: QualityMetric,
        candidate: impl Into<PathBuf>,
        error: impl Into<String>,
    ) -> Self {
        let candidate = candidate.into();
        let description = format!(
            "质量评测 {}：{}（预失败，不执行 FFmpeg）",
            metric.label(),
            candidate.display()
        );
        Self {
            metric,
            candidate,
            command: ToolCommand::new(ToolProgram::Ffmpeg, Vec::new(), description, None),
            fallback: None,
            stats_path: None,
            vmaf_log_path: None,
            prefailed: Some(error.into()),
        }
    }
}

/// 质量评测输入解码方式：普通指标硬解优先、失败回退软件；CUDA VMAF 主命令
/// 使用 CUDA 硬解，回退命令使用软件解码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HardwareDecode {
    /// `-hwaccel cuda -hwaccel_output_format cuda`（仅 CUDA VMAF 主命令）。
    Cuda,
    /// `-hwaccel auto`（普通指标主命令）。
    Auto,
    /// `-hwaccel none`（回退命令）。
    Software,
}

impl HardwareDecode {
    /// 追加到每路输入 `-i` 前的硬解参数。
    fn append_input_options(self, argv: &mut Vec<String>) {
        match self {
            Self::Cuda => argv.extend([
                "-hwaccel".to_string(),
                "cuda".to_string(),
                "-hwaccel_output_format".to_string(),
                "cuda".to_string(),
            ]),
            Self::Auto => argv.extend(["-hwaccel".to_string(), "auto".to_string()]),
            Self::Software => argv.extend(["-hwaccel".to_string(), "none".to_string()]),
        }
    }
}

/// 一条指标命令的 argv（不含滤镜图构建，图由调用方按主/回退分别传入）。
#[allow(clippy::too_many_arguments)]
fn quality_command_argv(
    job: &QualityJob,
    candidate: &Path,
    candidate_fps: f64,
    reference_fps: f64,
    graph: &str,
    frames: u64,
    decode: HardwareDecode,
) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-probesize".to_string(),
        "50M".to_string(),
    ];
    // 3FUI `追加FFMetrics输入参数`：起点 >0 时输入侧快速 seek + 原始时间戳，
    // 有 seek 时不再写 `-r`（避免重置输入帧率破坏时间戳）。
    let seek_seconds = seek_seconds_text(job.start);
    if !seek_seconds.is_empty() {
        argv.push("-copyts".to_string());
        argv.push("-start_at_zero".to_string());
    }
    // 输入参数顺序：distorted → reference，每路硬解优先（或回退软件解码）。
    for (path, fps) in [(candidate, candidate_fps), (&job.reference, reference_fps)] {
        decode.append_input_options(&mut argv);
        if !seek_seconds.is_empty() {
            argv.push("-ss".to_string());
            argv.push(seek_seconds.clone());
            argv.push("-noaccurate_seek".to_string());
        } else if fps.is_finite() && fps > 0.0 {
            argv.push("-r".to_string());
            argv.push(format!("{fps:.2}"));
        }
        argv.push("-i".to_string());
        argv.push(path_arg(path));
    }
    if frames > 0 {
        argv.push("-frames:v".to_string());
        argv.push(frames.to_string());
    }
    argv.extend([
        "-lavfi".to_string(),
        graph.to_owned(),
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ]);
    argv
}

/// 一个指标的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct QualityResult {
    /// 汇总值（采样时为分层汇总估计值；全量时为误差域/调和/最小值汇总）。
    pub summary: Option<f64>,
    /// 逐帧数据（帧号相对于有效评测区间、0 基，已按帧号排序；VMAF 子采样/抽样时
    /// 帧号稀疏；已剔除非有限值）。
    pub frames: Vec<(u32, f64)>,
    /// 模型说明（VMAF JSON `version` → `libvmaf x.y.z`；其他指标 `None`）。
    pub model_note: Option<String>,
    /// 2 倍标准误（抽样估计时；全量或不可估计时为 `None`）。
    pub error: Option<f64>,
    /// 是否为抽样估计值（误差约 2SE；与全量成绩不可直接比较）。
    pub sampled: bool,
    /// 参与计分的帧数（抽样时为已评抽样帧数）。
    pub processed_frames: u32,
    /// 有效评测区间的总帧数。
    pub total_frames: u32,
    /// 帧间隔（VMAF 子采样时 > 1；抽样时固定为 1）。
    pub frame_step: u32,
    /// 原始首帧号（有效区间起点在时间轴上的帧号；用于曲线映射回时间戳）。
    pub first_frame: u32,
    /// 评测起始秒数（相对源文件开头）。
    pub start_seconds: f64,
    /// 实际使用的 VMAF 模型名（AUTO 时区别于页面当前选择）。
    pub actual_model: Option<String>,
}

impl QualityResult {
    /// 帧平均（忽略已剔除的非有限值；空则为 `None`）。
    pub fn frame_average(&self) -> Option<f64> {
        if self.frames.is_empty() {
            return None;
        }
        let sum: f64 = self.frames.iter().map(|(_, value)| value).sum();
        let average = sum / self.frames.len() as f64;
        average.is_finite().then_some(average)
    }

    /// 便于 UI/日志展示的成绩文本（5 位有效数字；有 2SE 时 `分数 ± 误差`；+∞ 显示 `∞`）。
    pub fn summary_text(&self) -> String {
        match self.summary {
            Some(value) if !value.is_nan() => format_score_text(value, self.error),
            _ => "（无有效结果）".to_string(),
        }
    }

    /// 只含汇总/逐帧/模型说明的旧式结果（兼容旧构造）。
    #[must_use]
    pub fn basic(
        summary: Option<f64>,
        frames: Vec<(u32, f64)>,
        model_note: Option<String>,
    ) -> Self {
        let count = frames.len() as u32;
        Self {
            summary,
            frames,
            model_note,
            processed_frames: count,
            total_frames: count,
            frame_step: 1,
            ..Self::default()
        }
    }
}

/// 规划全部评测命令：参考视频 × 对比文件 × 指标。
///
/// 与 [`plan_jobs_with_vmaf_error`] 相同，只是不附带模型准备失败原因；
/// 尺寸缺失/奇数边/非 HDR 等运行前检查仍会生成 [`QualityCommand::prefailed`] 项。
pub fn plan_jobs(job: &QualityJob) -> Result<Vec<QualityCommand>, ToolError> {
    plan_jobs_with_vmaf_error(job, None)
}

/// 规划全部评测命令，并应用 VMAF 运行前失败隔离（3FUI `2b7cbd5`）。
///
/// `vmaf_error` 为 AUTO/模型准备失败原因（3FUI `本轮Vmaf错误`）。VMAF 项的
/// 尺寸缺失、奇数边不满足整倍数、非 HDR 源配 HDR 模型、模型准备失败不会中止整轮：
/// 对应项生成 [`QualityCommand::prefailed`]（不启动 FFmpeg），其他指标照常规划；
/// 非 VMAF 命令的构建错误仍返回 `Err`。
pub fn plan_jobs_with_vmaf_error(
    job: &QualityJob,
    vmaf_error: Option<&str>,
) -> Result<Vec<QualityCommand>, ToolError> {
    if job.candidates.is_empty() {
        return Err(ToolError::InvalidArgument(
            "质量评测至少需要一个对比文件".to_string(),
        ));
    }
    if job.metrics.is_empty() {
        return Err(ToolError::InvalidArgument(
            "质量评测至少需要选择一个指标".to_string(),
        ));
    }
    if job.subsample == 0 {
        return Err(ToolError::InvalidArgument(
            "n_subsample 必须大于等于 1".to_string(),
        ));
    }
    if !job.start.is_finite() || job.start < 0.0 {
        return Err(ToolError::InvalidArgument(
            "评测开始时间必须是非负有限值".to_string(),
        ));
    }
    let reference_media = job
        .reference_media
        .as_ref()
        .ok_or_else(|| ToolError::MissingMediaInfo(path_arg(&job.reference)))?;
    let reference_video = reference_media.primary_video().ok_or_else(|| {
        ToolError::MissingMediaInfo(format!("{} 没有视频流", path_arg(&job.reference)))
    })?;
    let reference_fps = reference_video.frame_rate().ok_or_else(|| {
        ToolError::MissingMediaInfo(format!("{} 无法确定帧率", path_arg(&job.reference)))
    })?;
    let requested_duration = match job.duration {
        Some(duration) if duration.is_finite() && duration > 0.0 => Some(duration),
        Some(_) => {
            return Err(ToolError::InvalidArgument(
                "评测时长必须是正有限值".to_string(),
            ));
        }
        None => None,
    };
    let threads = job.threads.unwrap_or_else(default_vmaf_threads);

    // 先收集全部对比视频流：3FUI「奇数边不满足整倍数」规则需要所有对比视频的尺寸。
    let mut candidate_streams: Vec<(&QualityCandidate, &StreamInfo)> =
        Vec::with_capacity(job.candidates.len());
    for candidate in &job.candidates {
        let candidate_media = candidate
            .media
            .as_ref()
            .ok_or_else(|| ToolError::MissingMediaInfo(path_arg(&candidate.path)))?;
        let candidate_video = candidate_media.primary_video().ok_or_else(|| {
            ToolError::MissingMediaInfo(format!("{} 没有视频流", path_arg(&candidate.path)))
        })?;
        candidate_streams.push((candidate, candidate_video));
    }
    let candidate_videos: Vec<&StreamInfo> =
        candidate_streams.iter().map(|(_, video)| *video).collect();
    let allow_odd_edges = vmaf_allow_odd_edges(reference_video, &candidate_videos);
    let vmaf_model = job
        .model
        .clone()
        .unwrap_or_else(|| VmafModel::builtin(DEFAULT_VMAF_MODEL));
    let vmaf_model_is_hdr = model_is_hdr(&vmaf_model);
    let wants_vmaf = job.metrics.contains(&QualityMetric::Vmaf);

    let mut commands = Vec::new();
    for (candidate_index, (candidate, candidate_video)) in candidate_streams.iter().enumerate() {
        let candidate_fps = candidate_video.frame_rate().unwrap_or(reference_fps);
        // 严格对齐 3FUI：两路分别使用各自的源帧率（不统一帧率）。
        // 帧数限制使用对比文件帧率；未知时回退参考帧率。
        let duration_frame_rate = if candidate_fps > 0.0 {
            candidate_fps
        } else {
            reference_fps
        };
        let frames = requested_duration
            .map(|duration| ((duration * duration_frame_rate).ceil() as u64).max(1))
            .unwrap_or(0);
        let stats_stem = format!("{}_{candidate_index:02}", file_stem(&candidate.path));
        let vmaf_prefailure = if wants_vmaf {
            vmaf_preflight_error(
                reference_video,
                candidate_video,
                vmaf_model_is_hdr,
                allow_odd_edges,
                vmaf_error,
            )
        } else {
            None
        };
        for metric in &job.metrics {
            if *metric == QualityMetric::Vmaf
                && let Some(error) = &vmaf_prefailure
            {
                commands.push(QualityCommand::prefailed(
                    *metric,
                    candidate.path.clone(),
                    error.clone(),
                ));
                continue;
            }
            let use_cuda = job.vmaf_cuda && *metric == QualityMetric::Vmaf;
            let stats_path = job
                .stats_dir
                .join(format!("{stats_stem}_{}.log", metric.as_str()));
            let vmaf_log_path = job
                .stats_dir
                .join(format!("{stats_stem}_{}.json", metric.as_str()));
            let (stats_path, vmaf_log_path) = match metric {
                QualityMetric::Vmaf => (None, Some(vmaf_log_path)),
                _ => (Some(stats_path), None),
            };
            // VMAF 命令构建失败（如 HDR 模型缺少完整色彩标记）也只废该项。
            let graph = match build_filter_graph(
                job,
                *metric,
                reference_video,
                candidate_video,
                &vmaf_model,
                stats_path.as_deref(),
                vmaf_log_path.as_deref(),
                threads,
                use_cuda,
            ) {
                Ok(graph) => graph,
                Err(error) if *metric == QualityMetric::Vmaf => {
                    commands.push(QualityCommand::prefailed(
                        *metric,
                        candidate.path.clone(),
                        error.to_string(),
                    ));
                    continue;
                }
                Err(error) => return Err(error),
            };
            // 软件回退图：普通指标复用同一图（仅硬解参数不同）；CUDA VMAF
            // 重新构建 software 图（`libvmaf`、去掉 CUDA hwaccel/`scale_cuda`）。
            let fallback_graph = if use_cuda {
                match build_filter_graph(
                    job,
                    *metric,
                    reference_video,
                    candidate_video,
                    &vmaf_model,
                    stats_path.as_deref(),
                    vmaf_log_path.as_deref(),
                    threads,
                    false,
                ) {
                    Ok(graph) => graph,
                    Err(error) if *metric == QualityMetric::Vmaf => {
                        commands.push(QualityCommand::prefailed(
                            *metric,
                            candidate.path.clone(),
                            error.to_string(),
                        ));
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                graph.clone()
            };
            let main_decode = if use_cuda {
                HardwareDecode::Cuda
            } else {
                HardwareDecode::Auto
            };
            let argv = quality_command_argv(
                job,
                &candidate.path,
                candidate_fps,
                reference_fps,
                &graph,
                frames,
                main_decode,
            );
            // 硬解失败时执行器自动重试一次；回退命令复用同一统计路径。
            let fallback_argv = quality_command_argv(
                job,
                &candidate.path,
                candidate_fps,
                reference_fps,
                &fallback_graph,
                frames,
                HardwareDecode::Software,
            );
            let description = if frames > 0 {
                format!(
                    "质量评测 {}：{}（开始 {:.2}s，{} 帧{}）",
                    metric.label(),
                    candidate.path.display(),
                    job.start,
                    frames,
                    if use_cuda { "，CUDA" } else { "" }
                )
            } else {
                format!(
                    "质量评测 {}：{}（完整全片{}）",
                    metric.label(),
                    candidate.path.display(),
                    if use_cuda { "，CUDA" } else { "" }
                )
            };
            let fallback_description = format!("{description}（软件解码回退）");
            commands.push(QualityCommand {
                metric: *metric,
                candidate: candidate.path.clone(),
                command: ToolCommand::new(ToolProgram::Ffmpeg, argv, description, None),
                fallback: Some(ToolCommand::new(
                    ToolProgram::Ffmpeg,
                    fallback_argv,
                    fallback_description,
                    None,
                )),
                stats_path,
                vmaf_log_path,
                prefailed: None,
            });
        }
    }
    Ok(commands)
}

/// 是否为读到了尺寸的视频流（3FUI `有视频尺寸`）。
fn has_video_size(stream: &StreamInfo) -> bool {
    size_of(stream).is_some_and(|(width, height)| width > 0 && height > 0)
}

/// 是否有奇数边（3FUI `有奇数边`）。
fn has_odd_edge(stream: &StreamInfo) -> bool {
    size_of(stream).is_some_and(|(width, height)| width % 2 != 0 || height % 2 != 0)
}

/// 是否已探测为非 HDR 源（没有尺寸时不判定，交给后续尺寸检查）。
fn is_probed_non_hdr(stream: &StreamInfo) -> bool {
    has_video_size(stream) && !is_hdr_transfer(stream.color_transfer.as_deref())
}

/// 3FUI `允许奇数边`：参考宽高是所有对比视频对应宽高的整数倍，才允许奇数边继续评测。
fn vmaf_allow_odd_edges(reference: &StreamInfo, candidates: &[&StreamInfo]) -> bool {
    let Some((reference_width, reference_height)) =
        size_of(reference).filter(|(width, height)| *width > 0 && *height > 0)
    else {
        return false;
    };
    candidates.iter().all(|candidate| {
        size_of(candidate).is_some_and(|(width, height)| {
            width > 0
                && height > 0
                && reference_width % width == 0
                && reference_height % height == 0
        })
    })
}

/// VMAF 运行前失败原因（3FUI `运行单项指标Async` 的判断顺序）。
///
/// 顺序与 3FUI 一致：尺寸缺失 → 奇数边且不满足整倍数 → 非 HDR 源配 HDR 模型 →
/// 模型准备失败。返回 `None` 表示可以构建 VMAF 命令。
fn vmaf_preflight_error(
    reference: &StreamInfo,
    candidate: &StreamInfo,
    model_is_hdr: bool,
    allow_odd_edges: bool,
    model_error: Option<&str>,
) -> Option<String> {
    if !has_video_size(reference) || !has_video_size(candidate) {
        return Some(VMAF_MISSING_SIZE_ERROR.to_owned());
    }
    if !allow_odd_edges && (has_odd_edge(reference) || has_odd_edge(candidate)) {
        return Some(VMAF_ODD_EDGE_ERROR.to_owned());
    }
    if model_is_hdr && (is_probed_non_hdr(reference) || is_probed_non_hdr(candidate)) {
        return Some(VMAF_NON_HDR_ERROR.to_owned());
    }
    model_error.map(str::to_owned)
}

/// 默认 VMAF 线程数：max(1, 逻辑核数 - 1)。
pub fn default_vmaf_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|count| count.get().saturating_sub(1).max(1) as u32)
        .unwrap_or(1)
}

/// 构造两路滤镜链 + 指标节点（对齐 3FUI `构建指标命令`）。
#[allow(clippy::too_many_arguments)]
fn build_filter_graph(
    job: &QualityJob,
    metric: QualityMetric,
    reference_video: &StreamInfo,
    candidate_video: &StreamInfo,
    model: &VmafModel,
    stats_path: Option<&Path>,
    vmaf_log_path: Option<&Path>,
    threads: u32,
    use_cuda: bool,
) -> Result<String, ToolError> {
    let reference_size = size_of(reference_video).unwrap_or_default();
    let candidate_size = size_of(candidate_video).unwrap_or_default();
    let pixel_format = metric_pixel_format(
        metric,
        reference_video.pix_fmt.as_deref(),
        candidate_video.pix_fmt.as_deref(),
        use_cuda,
    );
    let start_pts = start_pts_micros(job.start);
    let (mut reference_chain, mut candidate_chain) = if metric == QualityMetric::Vmaf {
        // 3FUI 6.6.6：两路不再缩放到模型分辨率，而是对齐到同一画布
        // （按参考宽度等比缩放对比视频 + 居中补黑）。
        let preprocessing = build_vmaf_preprocessing(
            reference_size,
            candidate_size,
            reference_video.pix_fmt.as_deref(),
            pixel_format,
            use_cuda,
        );
        (
            format!("[1:v]{}{}", trim_prefix(start_pts), preprocessing.reference),
            format!("[0:v]{}{}", trim_prefix(start_pts), preprocessing.distorted),
        )
    } else {
        // 非 VMAF 指标保持原行为：对比视频缩放到参考尺寸 + 统一像素格式。
        (
            format!(
                "[1:v]{}",
                non_vmaf_filters(
                    start_pts,
                    reference_size,
                    reference_size,
                    pixel_format,
                    use_cuda
                )
            ),
            format!(
                "[0:v]{}",
                non_vmaf_filters(
                    start_pts,
                    candidate_size,
                    reference_size,
                    pixel_format,
                    use_cuda
                )
            ),
        )
    };
    if model_is_hdr(model) && metric == QualityMetric::Vmaf {
        reference_chain.push_str(&hdr_setparams(reference_video)?);
        candidate_chain.push_str(&hdr_setparams(candidate_video)?);
    }
    reference_chain.push_str("[ref]");
    candidate_chain.push_str("[dist]");
    let node = match metric {
        QualityMetric::Psnr => format!(
            "[dist][ref]psnr=eof_action=endall:stats_file={}",
            filter_escape_arg(&filter_path_value(
                stats_path.unwrap_or(Path::new("psnr.log"))
            ))
        ),
        QualityMetric::Ssim => format!(
            "[dist][ref]ssim=eof_action=endall:stats_file={}",
            filter_escape_arg(&filter_path_value(
                stats_path.unwrap_or(Path::new("ssim.log"))
            ))
        ),
        // 3FUI：XPSNR 的输入顺序是 [ref][dist]。
        QualityMetric::Xpsnr => format!(
            "[ref][dist]xpsnr=eof_action=endall:stats_file={}",
            filter_escape_arg(&filter_path_value(
                stats_path.unwrap_or(Path::new("xpsnr.log"))
            ))
        ),
        QualityMetric::Vmaf => {
            let filter_name = if use_cuda { "libvmaf_cuda" } else { "libvmaf" };
            let n_threads = if use_cuda { 0 } else { threads };
            let model_arg = filter_escape_arg(&model.model_arg());
            format!(
                "[dist][ref]{filter_name}=eof_action=endall:ts_sync_mode=nearest:log_fmt=json:log_path={}:n_threads={n_threads}:n_subsample={}:pool={}:model={model_arg}",
                filter_escape_arg(&filter_path_value(
                    vmaf_log_path.unwrap_or(Path::new("vmaf.json"))
                )),
                job.subsample,
                job.pool.as_str(),
            )
        }
    };
    Ok(format!("{candidate_chain};{reference_chain};{node}"))
}

/// 起点秒 → 微秒（3FUI `CLng(Decimal.Ceiling(解析秒数 * 1000000))`）。
///
/// 3FUI 用 Decimal 解析十进制文本；本实现上游 UI 已把文本解析成 `f64`，因此对
/// 恰好落在整数微秒上的值（二进制表示可能高出/低于整数几个 ulp）做一次吸附，
/// 避免 `0.1s`/`1.234567s` 这类输入被 `ceil` 多跳 1 微秒。
fn start_pts_micros(start_seconds: f64) -> i64 {
    if !start_seconds.is_finite() || start_seconds <= 0.0 {
        return 0;
    }
    let scaled = start_seconds * 1_000_000.0;
    let nearest = scaled.round();
    let tolerance = scaled.abs().max(1.0) * f64::EPSILON * 4.0;
    let micros = if (scaled - nearest).abs() <= tolerance {
        nearest
    } else {
        scaled.ceil()
    };
    micros.clamp(0.0, i64::MAX as f64) as i64
}

/// `-ss` 的十进制秒文本（最多 6 位小数，去掉尾随 0）；起点为 0 返回空。
fn seek_seconds_text(start_seconds: f64) -> String {
    let micros = start_pts_micros(start_seconds);
    if micros <= 0 {
        return String::new();
    }
    let seconds = micros / 1_000_000;
    let fraction = micros % 1_000_000;
    if fraction == 0 {
        seconds.to_string()
    } else {
        format!("{seconds}.{fraction:06}")
            .trim_end_matches('0')
            .to_string()
    }
}

/// 两路共用前缀：时间基统一到 AVTB（1/1000000）后按微秒裁掉 seek 预滚，再归零。
///
/// `settb=AVTB` 让 `start_pts` 的微秒整数与时间基一一对应；AVTB 下的 PTS 与 3FUI
/// `settb=AVTB,trim=start_pts=<微秒>,setpts=PTS-STARTPTS` 完全一致。
fn trim_prefix(start_pts: i64) -> String {
    if start_pts > 0 {
        format!("settb=AVTB,trim=start_pts={start_pts},setpts=PTS-STARTPTS")
    } else {
        "settb=AVTB,setpts=PTS-STARTPTS".to_owned()
    }
}

/// 非 VMAF 指标单路滤镜：参考尺寸缩放 + 统一像素格式（保持 6.6.0 行为）。
fn non_vmaf_filters(
    start_pts: i64,
    source_size: (u32, u32),
    target_size: (u32, u32),
    pixel_format: Option<&str>,
    use_cuda: bool,
) -> String {
    let mut filters = trim_prefix(start_pts);
    if use_cuda {
        filters.push_str(&cuda_scale_filter(source_size, target_size, pixel_format));
    } else {
        filters.push_str(&scale_filter(source_size, target_size));
        filters.push_str(&format_filter(pixel_format));
    }
    filters
}

/// 非 CUDA 缩放（尺寸相同不插入滤镜）。
fn scale_filter(source_size: (u32, u32), target_size: (u32, u32)) -> String {
    if target_size.0 == 0 || target_size.1 == 0 {
        return String::new();
    }
    let has_scale = source_size.0 == 0
        || source_size.1 == 0
        || source_size.0 != target_size.0
        || source_size.1 != target_size.1;
    if has_scale {
        format!(",scale={}:{}:flags=bicubic", target_size.0, target_size.1)
    } else {
        String::new()
    }
}

/// 像素格式滤镜（未指定格式时不插入）。
fn format_filter(pixel_format: Option<&str>) -> String {
    match pixel_format {
        Some(format) => format!(",format={format}"),
        None => String::new(),
    }
}

/// CUDA 缩放/格式链：scale_cuda 同时完成格式转换；无缩放时用 iw/ih 直通转换。
fn cuda_scale_filter(
    source_size: (u32, u32),
    target_size: (u32, u32),
    pixel_format: Option<&str>,
) -> String {
    let has_scale = target_size.0 > 0
        && target_size.1 > 0
        && (source_size.0 == 0
            || source_size.1 == 0
            || source_size.0 != target_size.0
            || source_size.1 != target_size.1);
    if has_scale {
        let mut filter = format!(
            ",scale_cuda=w={}:h={}:interp_algo=bicubic",
            target_size.0, target_size.1
        );
        if let Some(format) = pixel_format {
            filter.push_str(&format!(":format={format}"));
        }
        filter
    } else if let Some(format) = pixel_format {
        // scale_cuda 同时完成格式转换。
        format!(",scale_cuda=w=iw:h=ih:format={format}:passthrough=0")
    } else {
        String::new()
    }
}

/// VMAF 两路预处理滤镜（3FUI `构建Vmaf预处理滤镜`）。
struct VmafPreprocessing {
    /// 对比视频：按参考宽度等比缩放（必要时）+ 像素格式 + 居中补黑。
    distorted: String,
    /// 参考视频：像素格式 + 居中补黑（不缩放）。
    reference: String,
}

/// 按参考（原视频）宽度等比缩放对比视频，并居中补黑到同一画布；不再使用模型分辨率。
fn build_vmaf_preprocessing(
    reference_size: (u32, u32),
    candidate_size: (u32, u32),
    reference_format: Option<&str>,
    pixel_format: Option<&str>,
    use_cuda: bool,
) -> VmafPreprocessing {
    let (reference_width, reference_height) = reference_size;
    let (mut distorted_width, mut distorted_height) = candidate_size;
    if reference_width == 0
        || reference_height == 0
        || distorted_width == 0
        || distorted_height == 0
    {
        // 运行前检查已把缺尺寸的 VMAF 项判为预失败；这里保留格式转换兜底。
        return VmafPreprocessing {
            distorted: format_filter(pixel_format),
            reference: format_filter(pixel_format),
        };
    }
    // 只有宽、高都不同才按参考宽度等比缩放（高度四舍五入；3FUI 用 AwayFromZero，
    // Rust `f64::round` 对 .5 同样远离零，行为一致）；单边不同直接补边。
    if distorted_width != reference_width && distorted_height != reference_height {
        let scaled =
            f64::from(distorted_height) * f64::from(reference_width) / f64::from(distorted_width);
        distorted_height = (scaled.round() as u32).max(1);
        distorted_width = reference_width;
    }
    let canvas_width = reference_width.max(distorted_width);
    let canvas_height = reference_height.max(distorted_height);
    // 奇数边或居中补边偏移不是 4 的倍数时，4:2:0 的色度对齐会随补边移动，
    // 改用 4:4:4 像素格式（深度按现有/参考像素格式决定）。
    let needs_444 = has_odd_size(reference_size)
        || distorted_width % 2 != 0
        || distorted_height % 2 != 0
        || reference_width.abs_diff(distorted_width) % 4 != 0
        || reference_height.abs_diff(distorted_height) % 4 != 0;
    let pixel_format = if needs_444 {
        Some(vmaf_444_pixel_format(
            pixel_format,
            reference_format,
            use_cuda,
        ))
    } else {
        pixel_format
    };
    let distorted_target = (distorted_width, distorted_height);
    let distorted = if use_cuda {
        let mut filters = cuda_scale_filter(candidate_size, distorted_target, pixel_format);
        filters.push_str(&pad_filter(
            distorted_width,
            distorted_height,
            canvas_width,
            canvas_height,
            true,
        ));
        filters
    } else {
        let mut filters = scale_filter(candidate_size, distorted_target);
        filters.push_str(&format_filter(pixel_format));
        filters.push_str(&pad_filter(
            distorted_width,
            distorted_height,
            canvas_width,
            canvas_height,
            false,
        ));
        filters
    };
    let reference = if use_cuda {
        let mut filters = cuda_scale_filter(reference_size, reference_size, pixel_format);
        filters.push_str(&pad_filter(
            reference_width,
            reference_height,
            canvas_width,
            canvas_height,
            true,
        ));
        filters
    } else {
        let mut filters = format_filter(pixel_format);
        filters.push_str(&pad_filter(
            reference_width,
            reference_height,
            canvas_width,
            canvas_height,
            false,
        ));
        filters
    };
    VmafPreprocessing {
        distorted,
        reference,
    }
}

/// 居中补黑到画布（3FUI `构建补边滤镜`：偏移取整除法）。
fn pad_filter(
    source_width: u32,
    source_height: u32,
    width: u32,
    height: u32,
    use_cuda: bool,
) -> String {
    if source_width == width && source_height == height {
        return String::new();
    }
    let x = width.saturating_sub(source_width) / 2;
    let y = height.saturating_sub(source_height) / 2;
    let filter = if use_cuda { "pad_cuda" } else { "pad" };
    format!(",{filter}={width}:{height}:{x}:{y}:color=black")
}

fn has_odd_size((width, height): (u32, u32)) -> bool {
    width % 2 != 0 || height % 2 != 0
}

/// 4:4:4 回退像素格式（3FUI 的深度规则）。
///
/// CUDA 固定 `yuv444p16le`（libvmaf_cuda 的输入格式；3FUI `250a15a`）；
/// 非 CUDA 按位深选择 `yuv444p`/`yuv444p10le`/`yuv444p12le`/`yuv444p16le`。
fn vmaf_444_pixel_format(
    final_format: Option<&str>,
    reference_format: Option<&str>,
    use_cuda: bool,
) -> &'static str {
    if use_cuda {
        return "yuv444p16le";
    }
    let depth = pixel_format_bit_depth(final_format.or(reference_format));
    if depth > 12 {
        "yuv444p16le"
    } else if depth > 10 {
        "yuv444p12le"
    } else if depth > 8 {
        "yuv444p10le"
    } else {
        "yuv444p"
    }
}

/// 像素格式位深：匹配 `(p|gray)<9|10|12|14|16>(le|be)?$`；无法识别返回 0。
fn pixel_format_bit_depth(format: Option<&str>) -> u32 {
    let Some(format) = format else {
        return 0;
    };
    let lower = format.trim().to_ascii_lowercase();
    for depth in [16u32, 14, 12, 10, 9] {
        let tag = depth.to_string();
        for suffix in [
            format!("p{tag}"),
            format!("p{tag}le"),
            format!("p{tag}be"),
            format!("gray{tag}"),
            format!("gray{tag}le"),
            format!("gray{tag}be"),
        ] {
            if lower.ends_with(&suffix) {
                return depth;
            }
        }
    }
    0
}

/// 3FUI 像素格式：同格式不插入 format；不同格式统一 `yuv420p10le`。
/// CUDA 高位深使用 `yuv444p16le`（libvmaf_cuda 输入格式，3FUI `250a15a`），
/// 8bit 使用 `yuv420p`。
fn metric_pixel_format(
    _metric: QualityMetric,
    reference_format: Option<&str>,
    candidate_format: Option<&str>,
    use_cuda: bool,
) -> Option<&'static str> {
    let reference = clean_pix_fmt(reference_format);
    let candidate = clean_pix_fmt(candidate_format);
    if use_cuda {
        let high_bit = [reference.as_deref(), candidate.as_deref()]
            .into_iter()
            .flatten()
            .any(|value| {
                ["10", "12", "16", "p010", "p016"]
                    .iter()
                    .any(|needle| value.to_ascii_lowercase().contains(needle))
            });
        return Some(if high_bit { "yuv444p16le" } else { "yuv420p" });
    }
    if reference.is_some() && reference == candidate {
        None
    } else {
        Some("yuv420p10le")
    }
}

fn clean_pix_fmt(value: Option<&str>) -> Option<String> {
    let text = value?.trim().to_ascii_lowercase();
    if text.is_empty()
        || text == "unknown"
        || !text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some(text)
}

/// HDR 模型要求两路视频都有完整色彩标记；缺失时按 3FUI 行为报错而不是猜测。
fn hdr_setparams(stream: &StreamInfo) -> Result<String, ToolError> {
    let range = stream.color_range.as_deref().map(clean_color_value);
    let primaries = stream.color_primaries.as_deref().map(clean_color_value);
    let transfer = stream.color_transfer.as_deref().map(clean_color_value);
    let matrix = stream.color_space.as_deref().map(clean_color_value);
    let (Some(range), Some(primaries), Some(transfer), Some(matrix)) =
        (range, primaries, transfer, matrix)
    else {
        return Err(ToolError::InvalidArgument(
            "HDR VMAF 需要两路视频完整的色彩范围、原色、传递函数和矩阵信息；当前输入缺少标记，不能猜测。请检查源文件和 FFmpeg/libvmaf 的 HDR 支持。"
                .to_string(),
        ));
    };
    let range = match range.as_str() {
        "pc" => "full".to_string(),
        "tv" => "limited".to_string(),
        other => other.to_string(),
    };
    Ok(format!(
        ",setparams=range={range}:color_primaries={primaries}:color_trc={transfer}:colorspace={matrix}"
    ))
}

fn clean_color_value(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn model_is_hdr(model: &VmafModel) -> bool {
    match &model.source {
        VmafModelSource::Builtin(version) => version.to_ascii_lowercase().starts_with("hdr_vmaf_"),
        VmafModelSource::File(_) => false,
    }
}

/// 滤镜参数中的路径文本：反斜杠 → `/`。
fn filter_path_value(path: &Path) -> String {
    path_arg(path).replace('\\', "/")
}

/// 滤镜参数值转义：FFmpeg 滤镜图需要**两层**转义（filtergraph 层 + 选项值层）。
///
/// - 盘符冒号：最终图里必须是 `\\:`（两个反斜杠），例如 `stats_file=C\\:/…`；
/// - 单引号：最终图里必须是 `\\\'`（三个反斜杠）；
/// - 空格无需转义（滤镜选项值允许空格）；
/// - 路径分隔符已由 [`filter_path_value`] 统一为 `/`，无需再处理反斜杠。
///
/// 旧实现用单引号包裹整值（`'C:/…'`），FFmpeg 9 会报
/// `No option name near '…'`（Windows 实机回归：`--self-test` 质量评测失败）。
fn filter_escape_arg(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        match ch {
            ':' => escaped.push_str("\\\\:"),
            '\'' => escaped.push_str("\\\\\\'"),
            other => escaped.push(other),
        }
    }
    escaped
}

fn size_of(stream: &StreamInfo) -> Option<(u32, u32)> {
    // ffmpeg 默认应用 display matrix 自动旋转，滤镜链尺寸是旋转后的显示尺寸。
    stream.display_size()
}

/// 解析指标输出。
///
/// `stats_text` 为 stats 文件内容（PSNR/SSIM/XPSNR），`stderr` 为 ffmpeg stderr；
/// VMAF 时 `stats_text` 传 JSON 日志内容（或空），`stderr` 传 stderr。
/// `pool` 为 VMAF 汇总池化方式（对齐 3FUI：先取所选 pool，再依次回退
/// mean/harmonic_mean/min）。
pub fn parse_stats(
    metric: QualityMetric,
    stats_text: &str,
    stderr: &str,
    pool: VmafPool,
) -> QualityResult {
    match metric {
        QualityMetric::Psnr => {
            let frames = parse_keyed_frames(stats_text, "psnr_avg:");
            let summary = summary_or_average(stderr_field(stderr, "average:"), &frames);
            QualityResult::basic(summary, frames, None)
        }
        QualityMetric::Ssim => {
            let frames = parse_keyed_frames(stats_text, "All:");
            // stderr 中 `SSIM ... All:0.955201 (13.487322)`，取 `All:` 后数值。
            let summary = summary_or_average(stderr_field(stderr, "All:"), &frames);
            QualityResult::basic(summary, frames, None)
        }
        QualityMetric::Xpsnr => {
            let frames = parse_xpsnr_frames(stats_text);
            let summary = summary_or_average(xpsnr_summary(stderr, stats_text), &frames);
            QualityResult::basic(summary, frames, None)
        }
        QualityMetric::Vmaf => parse_vmaf_json(stats_text, pool),
    }
}

/// 解析一行完整的逐帧 stats（PSNR/SSIM/XPSNR）；VMAF 不使用逐行文本。
///
/// 帧号转为 0 基；非有限分数、缺字段或未写完的行返回 `None`。
pub fn parse_stats_frame_line(metric: QualityMetric, line: &str) -> Option<(u32, f64)> {
    match metric {
        QualityMetric::Psnr => parse_keyed_frame_line(line, "psnr_avg:"),
        QualityMetric::Ssim => parse_keyed_frame_line(line, "All:"),
        QualityMetric::Xpsnr => parse_xpsnr_frame_line(line),
        QualityMetric::Vmaf => None,
    }
}

/// 解析运行中的部分 stats：只采纳完整的行/完整的 VMAF 帧对象，且不提前产生汇总。
///
/// PSNR/SSIM/XPSNR 的 stats 是按行追加的文本；末尾尚未换行的半行会留到下一次读取。
/// VMAF JSON 在官方 libvmaf 滤镜中通常到进程结束才写出，这里仍容忍被截断的 JSON 尾部，
/// 以便兼容会增量写 JSON 的测试替身或将来版本。
pub fn parse_partial_stats(metric: QualityMetric, stats_text: &str) -> QualityResult {
    if metric == QualityMetric::Vmaf {
        return parse_partial_vmaf_json(stats_text);
    }
    let complete = stats_text
        .rsplit_once('\n')
        .map(|(head, _)| head)
        .unwrap_or("");
    let frames = match metric {
        QualityMetric::Psnr => parse_keyed_frames(complete, "psnr_avg:"),
        QualityMetric::Ssim => parse_keyed_frames(complete, "All:"),
        QualityMetric::Xpsnr => parse_xpsnr_frames(complete),
        QualityMetric::Vmaf => unreachable!("VMAF 已在上方分支处理"),
    };
    QualityResult::basic(None, frames, None)
}

/// 解析 `n:<序号> ... <key>:<值>` 形式的逐帧 stats（PSNR/SSIM）。
fn parse_keyed_frames(stats_text: &str, key: &str) -> Vec<(u32, f64)> {
    let mut frames: Vec<(u32, f64)> = stats_text
        .lines()
        .filter_map(|line| parse_keyed_frame_line(line, key))
        .collect();
    frames.sort_by_key(|(index, _)| *index);
    frames
}

fn parse_keyed_frame_line(line: &str, key: &str) -> Option<(u32, f64)> {
    let index = field_number_after(line, "n:")?;
    let value = field_number_after(line, key)?;
    let index = u32::try_from(index.max(0.0).round() as u64).ok()?;
    Some((index.saturating_sub(1), value))
}

/// 解析 XPSNR stats：每帧 `XPSNR y/u/v`，按 `(4Y+U+V)/6` 加权。
fn parse_xpsnr_frames(stats_text: &str) -> Vec<(u32, f64)> {
    let mut frames: Vec<(u32, f64)> = stats_text
        .lines()
        .filter_map(parse_xpsnr_frame_line)
        .collect();
    frames.sort_by_key(|(index, _)| *index);
    frames
}

fn parse_xpsnr_frame_line(line: &str) -> Option<(u32, f64)> {
    let index = field_number_after(line, "n:")?;
    let y = field_number_after(line, "XPSNR y:")?;
    let u = field_number_after(line, "XPSNR u:")?;
    let v = field_number_after(line, "XPSNR v:")?;
    let weighted = xpsnr_weighted(y, u, v)?;
    let index = u32::try_from(index.max(0.0).round() as u64).ok()?;
    Some((index.saturating_sub(1), weighted))
}

/// XPSNR 加权：`(4Y + U + V) / 6`；任一分量非有限则无结果。
fn xpsnr_weighted(y: f64, u: f64, v: f64) -> Option<f64> {
    if !y.is_finite() || !u.is_finite() || !v.is_finite() {
        return None;
    }
    let weighted = (4.0 * y + u + v) / 6.0;
    weighted.is_finite().then_some(weighted)
}

/// XPSNR 汇总：优先 stderr 的 `XPSNR y: u: v:`，其次 stats 末行 `XPSNR average ... y: u: v:`。
fn xpsnr_summary(stderr: &str, stats_text: &str) -> Option<f64> {
    for source in [stderr, stats_text] {
        for line in source.lines().rev() {
            let (Some(y), Some(u), Some(v)) = (
                field_number_after(line, "y:"),
                field_number_after(line, "u:"),
                field_number_after(line, "v:"),
            ) else {
                continue;
            };
            if let Some(weighted) = xpsnr_weighted(y, u, v) {
                return Some(weighted);
            }
        }
    }
    None
}

/// VMAF 汇总键优先级：所选 pool 优先，其后依次回退 mean / harmonic_mean / min
/// （逐字对齐 3FUI `Form_v6_集成工具_质量评测.vb` 的 `poolKeys` 逻辑）。
fn vmaf_pool_keys(pool: VmafPool) -> Vec<&'static str> {
    let mut keys = vec![pool.as_str()];
    for key in ["mean", "harmonic_mean", "min"] {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// 解析 VMAF JSON：`frames[].metrics.vmaf` 与 `pooled_metrics.vmaf.<pool>`。
fn parse_vmaf_json(stats_text: &str, pool: VmafPool) -> QualityResult {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(stats_text) else {
        return QualityResult::default();
    };
    let mut frames: Vec<(u32, f64)> = value
        .get("frames")
        .and_then(|frames| frames.as_array())
        .into_iter()
        .flatten()
        .filter_map(vmaf_point_from_entry)
        .collect();
    frames.sort_by_key(|(index, _)| *index);
    let pooled = value
        .get("pooled_metrics")
        .and_then(|pooled| pooled.get("vmaf"))
        .and_then(|vmaf| {
            vmaf_pool_keys(pool)
                .into_iter()
                .find_map(|key| vmaf.get(key).and_then(|value| value.as_f64()))
        });
    let summary = summary_or_average(pooled, &frames);
    let model_note = value
        .get("version")
        .and_then(|version| version.as_str())
        .map(|version| format!("libvmaf {version}"));
    QualityResult::basic(summary, frames, model_note)
}

fn vmaf_point_from_entry(entry: &serde_json::Value) -> Option<(u32, f64)> {
    let frame = entry.get("frameNum")?.as_u64()?;
    let metric = entry
        .get("metrics")?
        .get("vmaf")?
        .as_f64()
        .filter(|value| value.is_finite())?;
    Some((u32::try_from(frame).unwrap_or(u32::MAX), metric))
}

/// 从可能被截断的 VMAF JSON 前缀中提取已完整写出的帧对象。
fn parse_partial_vmaf_json(stats_text: &str) -> QualityResult {
    let model_note =
        json_string_field(stats_text, "version").map(|version| format!("libvmaf {version}"));
    let mut frames: Vec<(u32, f64)> = vmaf_frame_array_prefix(stats_text)
        .map(complete_json_objects)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|object| serde_json::from_str::<serde_json::Value>(object).ok())
        .filter_map(|entry| vmaf_point_from_entry(&entry))
        .collect();
    frames.sort_by_key(|(index, _)| *index);
    frames.dedup_by_key(|(index, _)| *index);
    QualityResult::basic(None, frames, model_note)
}

fn vmaf_frame_array_prefix(text: &str) -> Option<&str> {
    let key = "\"frames\"";
    let key_start = text.find(key)?;
    let after_key = &text[key_start + key.len()..];
    let colon = after_key.find(':')?;
    let after_colon = &after_key[colon + 1..];
    let bracket = after_colon.find('[')?;
    Some(&after_colon[bracket + 1..])
}

fn complete_json_objects(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut objects = Vec::new();
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor] != b'{' {
            if bytes[cursor] == b']' {
                break;
            }
            cursor += 1;
            continue;
        }
        let start = cursor;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut completed = None;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
            } else {
                match byte {
                    b'"' => in_string = true,
                    b'{' => depth += 1,
                    b'}' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            completed = Some(&text[start..=cursor]);
                            cursor += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            cursor += 1;
        }
        match completed {
            Some(object) => objects.push(object),
            None => break,
        }
    }
    objects
}

fn json_string_field(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = text.find(&needle)?;
    let after_key = &text[start + needle.len()..];
    let colon = after_key.find(':')?;
    let mut chars = after_key[colon + 1..]
        .trim_start()
        .strip_prefix('"')?
        .chars();
    let mut value = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(value),
            '\\' => value.push(chars.next()?),
            other => value.push(other),
        }
    }
    None
}

/// 汇总值：有限则用 `preferred`，否则回退帧平均。
fn summary_or_average(preferred: Option<f64>, frames: &[(u32, f64)]) -> Option<f64> {
    if let Some(value) = preferred
        && value.is_finite()
    {
        return Some(value);
    }
    if frames.is_empty() {
        return None;
    }
    let sum: f64 = frames.iter().map(|(_, value)| *value).sum();
    let average = sum / frames.len() as f64;
    average.is_finite().then_some(average)
}

/// 在文本行里找 `prefix` 后第一个数值（如 `average:35.07`、`All:0.955 (..)`）。
fn field_number_after(line: &str, prefix: &str) -> Option<f64> {
    let start = line.find(prefix)? + prefix.len();
    let rest = line[start..].trim_start();
    let number: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+' | 'e' | 'E'))
        .collect();
    if number.is_empty() || number == "-" || number == "+" {
        return None;
    }
    let value = number.parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

/// 从 stderr 中提取指标汇总值（对同一行要求能解析出数值）。
fn stderr_field(stderr: &str, prefix: &str) -> Option<f64> {
    stderr
        .lines()
        .rev()
        .find_map(|line| field_number_after(line, prefix))
}

/// 探测 VMAF 模型：解析 `ffmpeg -h filter=libvmaf` 输出。
///
/// 返回：帮助里的默认模型（`model` 选项 `(default "version=...")`）排在首位的
/// 内置版本列表；本地模型文件由 UI 文件选择器另外提供（[`VmafModel::file`]）。
/// 调用方应先用 `ffmpeg -hide_banner -h filter=libvmaf`（见 [`vmaf_help_args`]）捕获输出。
pub fn detect_vmaf_models(filter_help: &str) -> Vec<VmafModel> {
    detect_vmaf_models_with_names(filter_help, &[])
}

/// 探测 VMAF 模型（含从 ffmpeg 二进制/运行库扫描到的模型名）。
///
/// `filter_help` 仍用于取默认模型（`-h filter=libvmaf`）；
/// `detected_names` 由平台层扫描 ffmpeg 可执行文件与 libavfilter/libvmaf 得到，
/// 这样 `vmaf_v1.0.16_*`、`hdr_vmaf_v1.1.8_*` 等未出现在帮助文本里的内置模型也能列出。
/// 当平台层未提供模型名时（例如非 Linux/测试），回退到旧的内置候选列表。
pub fn detect_vmaf_models_with_names(
    filter_help: &str,
    detected_names: &[String],
) -> Vec<VmafModel> {
    const BUILTIN_VERSIONS: &[&str] = &[
        "vmaf_v0.6.1",
        "vmaf_v0.6.1neg",
        "vmaf_4k_v0.6.1",
        "vmaf_4k_v0.6.1neg",
        "vmaf_b_v0.6.3",
        "vmaf_4k_b_v0.6.3",
    ];
    let mut models: Vec<VmafModel> = Vec::new();
    if let Some(default) = parse_default_vmaf_model(filter_help) {
        models.push(VmafModel::builtin(default));
    }
    if detected_names.is_empty() {
        for version in BUILTIN_VERSIONS {
            if !models
                .iter()
                .any(|model| model.label.eq_ignore_ascii_case(version))
            {
                models.push(VmafModel::builtin(*version));
            }
        }
    } else {
        for version in detected_names {
            let version = version.trim();
            if !version.is_empty()
                && !models
                    .iter()
                    .any(|model| model.label.eq_ignore_ascii_case(version))
            {
                models.push(VmafModel::builtin(version));
            }
        }
    }
    models
}

/// 解析 `ffmpeg -h filter=libvmaf` 里的默认模型（`(default "version=vmaf_v0.6.1")`）。
fn parse_default_vmaf_model(filter_help: &str) -> Option<String> {
    for line in filter_help.lines() {
        if !line.contains("model") || !line.contains("default") {
            continue;
        }
        let start = line.find("default \"")? + "default \"".len();
        let rest = &line[start..];
        let end = rest.find('"')?;
        let default = &rest[..end];
        let version = default.strip_prefix("version=").unwrap_or(default).trim();
        if !version.is_empty() {
            return Some(version.to_string());
        }
    }
    None
}

/// 捕获 libvmaf 帮助信息的 ffmpeg 参数（调用方：`ffmpeg` + 这些参数）。
pub fn vmaf_help_args() -> Vec<String> {
    vec![
        "-hide_banner".to_string(),
        "-h".to_string(),
        "filter=libvmaf".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("读取 {name} 失败：{err}"))
    }

    fn media(name: &str) -> MediaInfo {
        crate::probe::parse_media_info_json(&fixture(name)).expect("fixture 应可解析")
    }

    fn sample_job(metrics: Vec<QualityMetric>) -> QualityJob {
        let media = media("tools_quality_media.json");
        QualityJob {
            reference: PathBuf::from("/videos/参考.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![
                QualityCandidate::new("/videos/对比A.mkv", Some(media.clone())),
                QualityCandidate::new("/videos/对比B.mkv", Some(media)),
            ],
            metrics,
            model: None,
            subsample: 2,
            pool: VmafPool::Mean,
            start: 0.5,
            duration: Some(1.0),
            stats_dir: PathBuf::from("/tmp/quality-stats"),
            threads: Some(4),
            vmaf_cuda: false,
            sampling: QualitySampling::full(),
            trim: QualityTrim::default(),
            seed: None,
            unified: false,
        }
    }

    /// 用指定视频几何/像素格式/传递函数覆盖 fixture。
    fn media_with_video(
        width: u32,
        height: u32,
        pix_fmt: &str,
        transfer: Option<&str>,
    ) -> MediaInfo {
        let mut media = media("tools_quality_media.json");
        for stream in &mut media.streams {
            if stream.codec_type == "video" {
                stream.width = Some(width);
                stream.height = Some(height);
                stream.pix_fmt = Some(pix_fmt.to_owned());
                stream.color_transfer = transfer.map(str::to_owned);
            }
        }
        media
    }

    /// 单对比文件任务（参考/对比各自几何）。
    fn geometry_job(
        reference: (u32, u32),
        candidate: (u32, u32),
        metrics: Vec<QualityMetric>,
    ) -> QualityJob {
        let mut job = sample_job(metrics);
        job.start = 0.0;
        job.reference_media = Some(media_with_video(reference.0, reference.1, "yuv420p", None));
        job.candidates = vec![QualityCandidate::new(
            "/videos/对比.mkv",
            Some(media_with_video(candidate.0, candidate.1, "yuv420p", None)),
        )];
        job
    }

    fn graph_of_argv(argv: &[String]) -> String {
        let index = argv
            .iter()
            .position(|arg| arg == "-lavfi")
            .expect("质量评测命令应包含 -lavfi")
            + 1;
        argv[index].clone()
    }

    fn graph_of(command: &QualityCommand) -> String {
        graph_of_argv(&command.command.argv)
    }

    fn hwaccel_values(argv: &[String]) -> Vec<&str> {
        argv.windows(2)
            .filter(|pair| pair[0] == "-hwaccel")
            .map(|pair| pair[1].as_str())
            .collect()
    }

    fn argv_index_after(command: &QualityCommand, option: &str) -> Option<String> {
        let argv = &command.command.argv;
        argv.iter()
            .position(|arg| arg == option)
            .and_then(|index| argv.get(index + 1).cloned())
    }

    #[test]
    fn parse_psnr_ssim_stats_and_summary() {
        let psnr = parse_stats(
            QualityMetric::Psnr,
            &fixture("tools_quality_psnr_stats.txt"),
            &fixture("tools_quality_psnr_stderr.txt"),
            VmafPool::Mean,
        );
        assert_eq!(psnr.frames.len(), 75);
        assert_eq!(psnr.frames[0].0, 0, "1 基帧号应转 0 基");
        assert!((psnr.frames[0].1 - 36.73).abs() < 1e-6);
        let summary = psnr.summary.expect("应解析出 PSNR 汇总");
        assert!((summary - 35.072576).abs() < 1e-6);
        assert!(psnr.model_note.is_none());
        assert!(!psnr.summary_text().is_empty());

        let ssim = parse_stats(
            QualityMetric::Ssim,
            &fixture("tools_quality_ssim_stats.txt"),
            &fixture("tools_quality_ssim_stderr.txt"),
            VmafPool::Mean,
        );
        assert_eq!(ssim.frames.len(), 75);
        assert!((ssim.frames[0].1 - 0.971360).abs() < 1e-6);
        let summary = ssim.summary.expect("应解析出 SSIM 汇总");
        assert!((summary - 0.955201).abs() < 1e-6);
    }

    #[test]
    fn parse_xpsnr_weighting() {
        let result = parse_stats(
            QualityMetric::Xpsnr,
            &fixture("tools_quality_xpsnr_stats.txt"),
            &fixture("tools_quality_xpsnr_stderr.txt"),
            VmafPool::Mean,
        );
        assert_eq!(result.frames.len(), 75);
        // 第 1 帧 (4*41.0927 + 37.9153 + 37.0982)/6。
        let expected = (4.0 * 41.0927 + 37.9153 + 37.0982) / 6.0;
        assert!((result.frames[0].1 - expected).abs() < 1e-6);
        // 汇总取 stderr：y 30.9503 u 25.4099 v 24.6218。
        let expected_summary = (4.0 * 30.9503 + 25.4099 + 24.6218) / 6.0;
        let summary = result.summary.expect("应解析出 XPSNR 汇总");
        assert!((summary - expected_summary).abs() < 1e-6);
    }

    #[test]
    fn parse_vmaf_json_frames_and_pool() {
        let result = parse_stats(
            QualityMetric::Vmaf,
            &fixture("tools_quality_vmaf.json"),
            &fixture("tools_quality_vmaf_stderr.txt"),
            VmafPool::Mean,
        );
        assert_eq!(result.frames.len(), 3);
        assert_eq!(result.frames[0].0, 0, "VMAF frameNum 已是 0 基");
        assert!((result.frames[0].1 - 93.499911).abs() < 1e-6);
        let summary = result.summary.expect("应解析 pooled mean");
        assert!((summary - 90.933796).abs() < 1e-6);
        assert_eq!(result.model_note.as_deref(), Some("libvmaf 3.0.0"));
    }

    #[test]
    fn parse_vmaf_pooled_value_follows_selected_pool_like_3fui() {
        // 3FUI 按所选 pool 取 pooled_metrics.vmaf.<pool>，缺失时依次回退
        // mean → harmonic_mean → min。
        let json = concat!(
            r#"{"frames":[],"pooled_metrics":{"vmaf":{"#,
            r#""mean":90.5,"harmonic_mean":85.25,"min":70.0}}}"#,
        );
        let mean = parse_stats(QualityMetric::Vmaf, json, "", VmafPool::Mean)
            .summary
            .expect("mean 汇总");
        let harmonic = parse_stats(QualityMetric::Vmaf, json, "", VmafPool::HarmonicMean)
            .summary
            .expect("harmonic_mean 汇总");
        let min = parse_stats(QualityMetric::Vmaf, json, "", VmafPool::Min)
            .summary
            .expect("min 汇总");
        assert!((mean - 90.5).abs() < 1e-6);
        assert!((harmonic - 85.25).abs() < 1e-6);
        assert!((min - 70.0).abs() < 1e-6);

        // 所选键缺失：按顺序回退到 mean（3FUI 行为），而不是整项失败。
        let json_without_min = r#"{"frames":[],"pooled_metrics":{"vmaf":{"mean":90.5}}}"#;
        let fallback = parse_stats(QualityMetric::Vmaf, json_without_min, "", VmafPool::Min)
            .summary
            .expect("缺 min 时应回退 mean");
        assert!((fallback - 90.5).abs() < 1e-6);

        // 无 pooled_metrics：回退逐帧平均。
        let json_frames_only = r#"{"frames":[{"frameNum":0,"metrics":{"vmaf":80.0}},{"frameNum":1,"metrics":{"vmaf":90.0}}]}"#;
        let average = parse_stats(QualityMetric::Vmaf, json_frames_only, "", VmafPool::Min)
            .summary
            .expect("无 pooled 时应回退帧平均");
        assert!((average - 85.0).abs() < 1e-6);
    }

    #[test]
    fn parse_stats_handles_inf_and_nan_with_fallback() {
        let stats = "n:1 psnr_avg:40.0\nn:2 psnr_avg:inf\nn:3 psnr_avg:44.0\n";
        let result = parse_stats(
            QualityMetric::Psnr,
            stats,
            "PSNR average:inf",
            VmafPool::Mean,
        );
        assert_eq!(result.frames.len(), 2, "非有限帧应剔除");
        let summary = result.summary.expect("应回退帧平均");
        assert!((summary - 42.0).abs() < 1e-6);

        let result = parse_stats(QualityMetric::Ssim, "", "", VmafPool::Mean);
        assert!(result.summary.is_none());
        assert!(result.frames.is_empty());
    }

    #[test]
    fn parse_partial_stats_ignores_incomplete_stats_lines_and_has_no_summary() {
        let psnr = "n:1 psnr_avg:40.0\nn:2 psnr_avg:41.5\nn:3 psnr_avg:4";
        let result = parse_partial_stats(QualityMetric::Psnr, psnr);
        assert_eq!(result.frames, vec![(0, 40.0), (1, 41.5)]);
        assert!(result.summary.is_none(), "运行中不应提前给出汇总");
        assert!(
            parse_stats_frame_line(
                QualityMetric::Psnr,
                "n:4 mse_avg:1.0 psnr_avg:43.25 psnr_y:44.0 "
            )
            .is_some_and(|(frame, value)| frame == 3 && (value - 43.25).abs() < 1e-9)
        );

        let ssim = "n:1 Y:0.9 All:0.95 (10.0)\nn:2 All:0.9";
        let result = parse_partial_stats(QualityMetric::Ssim, ssim);
        assert_eq!(result.frames, vec![(0, 0.95)]);
        assert!(result.summary.is_none());

        let xpsnr = "n:    1  XPSNR y: 30.0  XPSNR u: 24.0  XPSNR v: 18.0\nn:    2  XPSNR y: 31.0  XPSNR u: 24.0  XPSNR v: ";
        let result = parse_partial_stats(QualityMetric::Xpsnr, xpsnr);
        assert_eq!(result.frames.len(), 1);
        assert!((result.frames[0].1 - 27.0).abs() < 1e-9);
        assert!(result.summary.is_none());
    }

    #[test]
    fn parse_partial_vmaf_json_tolerates_truncated_tail_and_keeps_complete_frames() {
        let json = concat!(
            r#"{"version":"3.0.0","frames":["#,
            r#"{"frameNum":0,"metrics":{"vmaf":93.5}}"#,
            r#",{"frameNum":2,"metrics":{"vmaf":88.25}}"#,
            r#",{"frameNum":4,"metrics":{"vmaf":"#,
        );
        let result = parse_partial_stats(QualityMetric::Vmaf, json);
        assert_eq!(result.frames, vec![(0, 93.5), (2, 88.25)]);
        assert!(result.summary.is_none(), "半段 JSON 不应产生汇总");
        assert_eq!(result.model_note.as_deref(), Some("libvmaf 3.0.0"));

        // 完整 JSON 的逐帧结果应与最终 parser 一致。
        let complete = fixture("tools_quality_vmaf.json");
        let partial = parse_partial_stats(QualityMetric::Vmaf, &complete);
        let final_result = parse_stats(QualityMetric::Vmaf, &complete, "", VmafPool::Mean);
        assert_eq!(partial.frames, final_result.frames);
        assert!(partial.summary.is_none());
    }

    #[test]
    fn vmaf_model_metadata_and_auto_selection_match_3fui() {
        let names = [
            "vmaf_v0.6.1".to_owned(),
            "vmaf_v0.6.1neg".to_owned(),
            "vmaf_4k_v0.6.1".to_owned(),
            "vmaf_v1.0.16_3d0h".to_owned(),
            "vmaf_v1.0.16_5d0h".to_owned(),
            "vmaf_v1.0.16_3d0h_2160".to_owned(),
            "hdr_vmaf_v1.1.8_3d0h".to_owned(),
            "hdr_vmaf_v1.1.8_3d0h_2160".to_owned(),
            "vmaf_float_v0.6.1".to_owned(),
            "vmaf_b_v0.6.3".to_owned(),
        ];
        let items = build_vmaf_model_items(&names, false);
        assert!(items[0].is_auto);
        // float/bootstrap 分支不进入普通列表。
        assert!(
            !items
                .iter()
                .any(|item| item.model.label.contains("float") || item.model.label.contains("_b_"))
        );
        let v1 = items
            .iter()
            .find(|item| item.model.label == "vmaf_v1.0.16_3d0h")
            .expect("应有 V1 3H 模型");
        assert_eq!(v1.display_text(), "V1 · 3H");
        assert!(v1.is_runtime_detected);
        let hdr = items
            .iter()
            .find(|item| item.model.label == "hdr_vmaf_v1.1.8_3d0h")
            .expect("应有 HDR 模型");
        assert!(hdr.is_hdr);

        // 1080p / 25fps / SDR → V1 3H。
        let (selected, _) =
            select_auto_vmaf_model(&items, 1920, 1080, 25.0, false).expect("应自动选择模型");
        assert_eq!(selected.model.label, "vmaf_v1.0.16_3d0h");
        // 4K → 4K V1 模型。
        let (selected, _) =
            select_auto_vmaf_model(&items, 3840, 2160, 25.0, false).expect("应自动选择 4K 模型");
        assert!(selected.is_4k);
        assert_eq!(selected.model.label, "vmaf_v1.0.16_3d0h_2160");
        // HDR → 同档 HDR 模型。
        let (selected, _) =
            select_auto_vmaf_model(&items, 1920, 1080, 25.0, true).expect("应自动选择 HDR 模型");
        assert!(selected.is_hdr);

        // （7c6c99f）：长边 > 2560 或短边 > 1440 才选 4K 档。
        let (selected, _) = select_auto_vmaf_model(&items, 2560, 1440, 25.0, false)
            .expect("2560×1440 应自动选择普通档");
        assert!(
            !selected.is_4k,
            "3FUI 规则：2560×1440 恰好不选 4K，实际 {}",
            selected.model.label
        );
        assert_eq!(selected.model.label, "vmaf_v1.0.16_3d0h");
        let (selected, _) =
            select_auto_vmaf_model(&items, 2561, 1440, 25.0, false).expect("长边 2561 应选 4K");
        assert!(selected.is_4k, "长边 > 2560 应选 4K");
        let (selected, _) =
            select_auto_vmaf_model(&items, 1920, 1441, 25.0, false).expect("短边 1441 应选 4K");
        assert!(selected.is_4k, "短边 > 1440 应选 4K");
        let (selected, _) =
            select_auto_vmaf_model(&items, 3440, 1440, 25.0, false).expect("带鱼屏应选 4K");
        assert!(selected.is_4k, "3440×1440 长边 > 2560 应选 4K");
        // 1440p 竖屏（短边 1440、长边 2560）同样不选 4K。
        let (selected, _) = select_auto_vmaf_model(&items, 1440, 2560, 25.0, false)
            .expect("竖屏 1440×2560 应选普通档");
        assert!(!selected.is_4k);
    }

    #[test]
    fn metric_failure_text_matches_3fui() {
        // 表格：非 HDR → 非HDR；奇数边 → ERROR；其他失败 → 失败。
        assert_eq!(
            metric_failure_text(QualityMetric::Vmaf, VMAF_NON_HDR_ERROR, false),
            "非HDR"
        );
        assert_eq!(
            metric_failure_text(QualityMetric::Vmaf, VMAF_ODD_EDGE_ERROR, false),
            "ERROR"
        );
        assert_eq!(
            metric_failure_text(QualityMetric::Vmaf, "ffmpeg 失败", false),
            "失败"
        );
        // 日志/导出：奇数边回落为「失败」，非 HDR 仍显示「非HDR」（3FUI 获取指标文本）。
        assert_eq!(
            metric_failure_text(QualityMetric::Vmaf, VMAF_ODD_EDGE_ERROR, true),
            "失败"
        );
        assert_eq!(
            metric_failure_text(QualityMetric::Vmaf, VMAF_NON_HDR_ERROR, true),
            "非HDR"
        );
        // 非 VMAF 指标不套用 VMAF 专用状态。
        assert_eq!(
            metric_failure_text(QualityMetric::Psnr, VMAF_NON_HDR_ERROR, false),
            "失败"
        );
    }

    #[test]
    fn vmaf_other_candidates_trim_dedupe_and_sort() {
        let scanned = vec![
            " vmaf_v0.6.1 ".to_owned(),
            "".to_owned(),
            "vmaf_v0.6.1".to_owned(),
            "VMAF_V0.6.1".to_owned(),
            "vmaf_v0.6.1neg".to_owned(),
            "hdr_vmaf_v1.1.8_3d0h".to_owned(),
        ];
        let listed = build_vmaf_model_items(&scanned, false);
        let other = vmaf_other_candidates(&scanned, &listed);
        // 已列出的 neg 模型/官方 HDR 模型被排除；仅保留非 NEG 的 vmaf_v0.6.1 原名一条。
        assert_eq!(other, vec!["vmaf_v0.6.1".to_owned()]);

        // 去重后保持 OrdinalIgnoreCase 升序。
        let other = vmaf_other_candidates(
            &[
                "vmaf_b_v0.6.3".to_owned(),
                "vmaf_float_v0.6.1".to_owned(),
                "Vmaf_B_V0.6.3".to_owned(),
            ],
            &[],
        );
        assert_eq!(
            other,
            vec!["vmaf_b_v0.6.3".to_owned(), "vmaf_float_v0.6.1".to_owned()]
        );
    }

    #[test]
    fn build_vmaf_model_items_follows_3fui_list_rules() {
        let names = vec![
            "vmaf_v0.6.1".to_owned(),
            "vmaf_v0.6.1neg".to_owned(),
            "vmaf_v1.0.16_3d0h".to_owned(),
            "vmaf_float_v0.6.1".to_owned(),
        ];
        let items = build_vmaf_model_items(&names, false);
        // 非 NEG 旧模型不进入主列表；neg 保留。
        assert!(
            !items
                .iter()
                .any(|item| !item.is_auto && item.model.label == "vmaf_v0.6.1")
        );
        assert!(
            items
                .iter()
                .any(|item| item.model.label == "vmaf_v0.6.1neg")
        );
        // 官方 HDR 目录项始终显示，但标记为运行库未检测到。
        for name in OFFICIAL_HDR_VMAF_MODELS {
            let item = items
                .iter()
                .find(|item| item.model.label == *name)
                .unwrap_or_else(|| panic!("缺少官方 HDR 目录项 {name}"));
            assert!(item.is_hdr);
            assert!(!item.is_runtime_detected);
        }
        // 排序：V1 在 V0 之前。
        let first_model = items
            .iter()
            .find(|item| !item.is_auto)
            .expect("应有内置模型");
        assert_eq!(first_model.version_major, 1);
    }

    #[test]
    fn validate_vmaf_model_stage_matches_3fui_argv() {
        let stage = build_validate_vmaf_model_stage("vmaf_v0.6.1");
        assert_eq!(
            stage.command_line,
            "-nostdin -hide_banner -v error -f lavfi -i color=c=gray:s=192x192:r=1:d=1 \
             -filter_complex \"[0:v]split=2[dist][ref];[dist][ref]libvmaf=model=version=vmaf_v0.6.1:n_threads=1\" \
             -frames:v 1 -f null -"
        );
        assert_eq!(
            validate_vmaf_model_args("vmaf_v0.6.1"),
            vec![
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=gray:s=192x192:r=1:d=1",
                "-filter_complex",
                "[0:v]split=2[dist][ref];[dist][ref]libvmaf=model=version=vmaf_v0.6.1:n_threads=1",
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ]
        );
        assert_eq!(VMAF_MODEL_VALIDATE_TIMEOUT.as_secs(), 10);
    }

    #[test]
    fn time_and_hdr_helpers_match_3fui() {
        assert_eq!(parse_time_seconds("12.5"), Some(12.5));
        assert_eq!(parse_time_seconds("01:30"), Some(90.0));
        assert_eq!(parse_time_seconds("1:02:03"), Some(3723.0));
        assert_eq!(parse_time_seconds("-1"), None);
        assert_eq!(parse_time_seconds("abc"), None);
        assert!(is_hdr_transfer(Some("smpte2084")));
        assert!(is_hdr_transfer(Some("arib-std-b67")));
        assert!(!is_hdr_transfer(Some("bt709")));
        assert_eq!(parse_frame_rate_text("30000/1001"), 29.970_029_970_029_97);
        assert_eq!(parse_frame_rate_text("0/0"), 0.0);
    }

    #[test]
    fn start_micros_snaps_binary_noise_like_decimal_parse() {
        assert_eq!(start_pts_micros(0.0), 0);
        assert_eq!(start_pts_micros(-1.0), 0);
        // 0.1/1.234567 的 f64 乘积可能略高于整数；应吸附回十进制值。
        assert_eq!(start_pts_micros(0.1), 100_000);
        assert_eq!(start_pts_micros(1.234_567), 1_234_567);
        assert_eq!(start_pts_micros(12.5), 12_500_000);
        // 真正的亚微秒（十进制 0.0000001s）仍向上取整到 1 微秒。
        assert_eq!(start_pts_micros(0.000_000_1), 1);
        assert_eq!(seek_seconds_text(1.234_567), "1.234567");
        assert_eq!(seek_seconds_text(0.1), "0.1");
        assert_eq!(seek_seconds_text(0.0), "");
    }

    #[test]
    fn plan_vmaf_uses_reference_canvas_not_model_resolution() {
        // 3FUI 6.6.6：VMAF 不再缩放到模型分辨率（旧实现 320x240 会缩到 1920x1080）。
        let mut job = geometry_job((320, 240), (320, 240), vec![QualityMetric::Vmaf]);
        job.model = Some(VmafModel::builtin("vmaf_v1.0.16_3d0h"));
        let commands = plan_jobs(&job).expect("应规划成功");
        let graph = graph_of(&commands[0]);
        assert!(graph.contains("libvmaf="));
        assert!(graph.contains("model=version=vmaf_v1.0.16_3d0h"));
        assert!(!graph.contains("scale="), "不应缩放到模型分辨率：{graph}");
        assert!(!graph.contains("pad="), "同尺寸无需补边：{graph}");
        assert!(
            graph.starts_with("[0:v]settb=AVTB,setpts=PTS-STARTPTS[dist]"),
            "{graph}"
        );
    }

    #[test]
    fn plan_vmaf_scales_distorted_to_reference_width() {
        // 对比 4K、参考 1080p：宽高都不同 → 按参考宽度等比缩放到 1920x1080（画布一致，无需补边）。
        let job = geometry_job((1920, 1080), (3840, 2160), vec![QualityMetric::Vmaf]);
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(
            graph.contains(
                "[0:v]settb=AVTB,setpts=PTS-STARTPTS,scale=1920:1080:flags=bicubic[dist]"
            ),
            "{graph}"
        );
        assert!(
            graph.contains("[1:v]settb=AVTB,setpts=PTS-STARTPTS[ref]"),
            "{graph}"
        );
        assert!(!graph.contains("pad="), "{graph}");
    }

    #[test]
    fn plan_vmaf_pads_centered_to_common_canvas() {
        // 参考 4:3 1920x1080、对比 1440x1080：只有宽不同，不缩放；补黑居中 (1920-1440)/2=240。
        let job = geometry_job((1920, 1080), (1440, 1080), vec![QualityMetric::Vmaf]);
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(
            graph.contains(
                "[0:v]settb=AVTB,setpts=PTS-STARTPTS,pad=1920:1080:240:0:color=black[dist]"
            ),
            "{graph}"
        );
        assert!(
            graph.contains("[1:v]settb=AVTB,setpts=PTS-STARTPTS[ref]"),
            "{graph}"
        );

        // 对比 16:9 1920x1080、参考 1920x800：参考上下各补 (1080-800)/2=140。
        let job = geometry_job((1920, 800), (1920, 1080), vec![QualityMetric::Vmaf]);
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(
            graph.contains("[0:v]settb=AVTB,setpts=PTS-STARTPTS[dist]"),
            "{graph}"
        );
        assert!(
            graph.contains(
                "[1:v]settb=AVTB,setpts=PTS-STARTPTS,pad=1920:1080:0:140:color=black[ref]"
            ),
            "{graph}"
        );
    }

    #[test]
    fn plan_vmaf_odd_edges_use_444_pixel_format() {
        // 参考奇数边 → 4:2:0 无法表示奇数画布，回退 4:4:4（8bit → yuv444p）。
        let job = geometry_job((321, 241), (321, 241), vec![QualityMetric::Vmaf]);
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(
            graph.contains("[0:v]settb=AVTB,setpts=PTS-STARTPTS,format=yuv444p[dist]"),
            "{graph}"
        );
        assert!(
            graph.contains("[1:v]settb=AVTB,setpts=PTS-STARTPTS,format=yuv444p[ref]"),
            "{graph}"
        );

        // 10bit 奇数边 → yuv444p10le。
        let mut job = sample_job(vec![QualityMetric::Vmaf]);
        job.start = 0.0;
        job.reference_media = Some(media_with_video(321, 241, "yuv420p10le", None));
        job.candidates = vec![QualityCandidate::new(
            "/videos/对比.mkv",
            Some(media_with_video(321, 241, "yuv420p10le", None)),
        )];
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(graph.contains("format=yuv444p10le"), "{graph}");
    }

    #[test]
    fn plan_vmaf_pad_offset_not_multiple_of_four_uses_444() {
        // 参考 1920x1080、对比 1914x1080：补边偏移 (1920-1914)/2=3，不是 4 的倍数 → 4:4:4。
        let job = geometry_job((1920, 1080), (1914, 1080), vec![QualityMetric::Vmaf]);
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(graph.contains("pad=1920:1080:3:0:color=black"), "{graph}");
        assert!(graph.contains("format=yuv444p"), "{graph}");
    }

    #[test]
    fn vmaf_preprocess_rounds_distorted_height_away_from_zero() {
        // 721 * 1920 / 1280 = 1081.5 → 1082（3FUI MidpointRounding.AwayFromZero）。
        let preprocessing =
            build_vmaf_preprocessing((1920, 1080), (1280, 721), Some("yuv420p"), None, false);
        assert!(
            preprocessing
                .distorted
                .contains("scale=1920:1082:flags=bicubic"),
            "{}",
            preprocessing.distorted
        );
    }

    #[test]
    fn plan_vmaf_seek_trim_precedes_scale_and_pad() {
        //  与 组合：settb → trim(start_pts) → setpts → scale/format/pad → libvmaf。
        let mut job = geometry_job((1920, 1080), (1440, 1080), vec![QualityMetric::Vmaf]);
        job.start = 12.5;
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(
            graph.starts_with(
                "[0:v]settb=AVTB,trim=start_pts=12500000,setpts=PTS-STARTPTS,pad=1920:1080:240:0:color=black[dist]"
            ),
            "{graph}"
        );
    }

    #[test]
    fn plan_quality_commands_shapes() {
        let job = sample_job(vec![
            QualityMetric::Psnr,
            QualityMetric::Ssim,
            QualityMetric::Vmaf,
            QualityMetric::Xpsnr,
        ]);
        let commands = plan_jobs(&job).expect("应规划成功");
        assert_eq!(commands.len(), 2 * 4, "2 个对比文件 × 4 项指标");
        for command in &commands {
            assert_eq!(command.command.program, ToolProgram::Ffmpeg);
            assert!(command.prefailed.is_none());
            let argv = &command.command.argv;
            assert_eq!(argv[0], "-hide_banner");
            assert_eq!(argv[1], "-nostdin");
            assert_eq!(argv[2], "-probesize");
            assert_eq!(argv[3], "50M");
            // 起点 0.5s：-copyts -start_at_zero，两路输入各 -ss 0.5 -noaccurate_seek，无 -r。
            assert_eq!(argv[4], "-copyts");
            assert_eq!(argv[5], "-start_at_zero");
            // 普通指标硬解优先：两路输入各 `-hwaccel auto`。
            assert_eq!(argv[6], "-hwaccel");
            assert_eq!(argv[7], "auto");
            assert_eq!(argv[8], "-ss");
            assert_eq!(argv[9], "0.5");
            assert_eq!(argv[10], "-noaccurate_seek");
            assert_eq!(argv[11], "-i");
            assert!(argv[12].contains("对比"));
            assert_eq!(argv[13], "-hwaccel");
            assert_eq!(argv[14], "auto");
            assert_eq!(argv[15], "-ss");
            assert_eq!(argv[16], "0.5");
            assert_eq!(argv[17], "-noaccurate_seek");
            assert_eq!(argv[18], "-i");
            assert!(argv[19].contains("参考"));
            assert!(!argv.iter().any(|arg| arg == "-r"));
            assert_eq!(argv[20], "-frames:v");
            assert_eq!(argv[21], "25", "ceil(1.0 * 25fps)");
            assert_eq!(argv[22], "-lavfi");
            assert!(argv[24..].starts_with(&[
                "-f".to_string(),
                "null".to_string(),
                "-".to_string()
            ]));
            let graph = &argv[23];
            assert!(graph.starts_with("[0:v]settb=AVTB,trim=start_pts=500000,setpts=PTS-STARTPTS"));
            assert!(graph.contains("[1:v]settb=AVTB,trim=start_pts=500000"));
            match command.metric {
                QualityMetric::Psnr => {
                    assert!(graph.contains("[dist][ref]psnr=eof_action=endall:stats_file="));
                    assert!(
                        command
                            .stats_path
                            .as_ref()
                            .unwrap()
                            .to_string_lossy()
                            .contains("psnr")
                    );
                    assert!(command.vmaf_log_path.is_none());
                }
                QualityMetric::Ssim => assert!(graph.contains("[dist][ref]ssim=")),
                QualityMetric::Xpsnr => assert!(graph.contains("[ref][dist]xpsnr=")),
                QualityMetric::Vmaf => {
                    assert!(graph.contains("[dist][ref]libvmaf="));
                    assert!(graph.contains("n_threads=4"));
                    assert!(graph.contains("n_subsample=2"));
                    assert!(graph.contains("pool=mean"));
                    assert!(graph.contains("model=version=vmaf_v0.6.1"));
                    // 参考与对比同为 320x240：不再缩放到模型 1920x1080。
                    assert!(!graph.contains("scale="), "{graph}");
                    assert!(!graph.contains("pad="), "{graph}");
                    assert!(
                        command
                            .vmaf_log_path
                            .as_ref()
                            .unwrap()
                            .to_string_lossy()
                            .contains("vmaf")
                    );
                    assert!(command.stats_path.is_none());
                }
            }
            assert!(
                command
                    .command
                    .description()
                    .contains(command.metric.label())
            );
            // 普通指标预生成软件回退命令：除硬解参数外与主命令一致。
            let fallback = command
                .fallback
                .as_ref()
                .expect("普通指标应生成软件回退命令");
            assert_eq!(hwaccel_values(&fallback.argv), vec!["none", "none"]);
            assert_eq!(graph_of_argv(&fallback.argv), graph.as_str());
        }
    }

    #[test]
    fn plan_quality_commands_prefer_hwaccel_and_have_software_fallback() {
        let job = sample_job(vec![QualityMetric::Psnr]);
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        assert_eq!(hwaccel_values(&command.command.argv), vec!["auto", "auto"]);
        let fallback = command
            .fallback
            .as_ref()
            .expect("普通指标应生成软件解码回退命令");
        assert_eq!(hwaccel_values(&fallback.argv), vec!["none", "none"]);
        assert_eq!(graph_of_argv(&fallback.argv), graph_of(&command));
        assert!(fallback.description().contains("软件"));
    }

    #[test]
    fn plan_cuda_vmaf_main_command_has_software_fallback() {
        let mut job = geometry_job((1920, 1080), (1920, 1080), vec![QualityMetric::Vmaf]);
        job.vmaf_cuda = true;
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        assert_eq!(hwaccel_values(&command.command.argv), vec!["cuda", "cuda"]);
        assert_eq!(
            argv_index_after(&command, "-hwaccel_output_format").as_deref(),
            Some("cuda")
        );
        let main_graph = graph_of(&command);
        assert!(
            main_graph.contains("[dist][ref]libvmaf_cuda="),
            "{main_graph}"
        );
        assert!(main_graph.contains("scale_cuda="), "{main_graph}");

        let fallback = command
            .fallback
            .as_ref()
            .expect("CUDA VMAF 应生成软件解码回退命令");
        assert_eq!(hwaccel_values(&fallback.argv), vec!["none", "none"]);
        assert!(
            !fallback.argv.iter().any(|arg| arg == "cuda"),
            "软件回退不应残留 CUDA 硬解参数：{:?}",
            fallback.argv
        );
        let fallback_graph = graph_of_argv(&fallback.argv);
        assert!(
            fallback_graph.contains("[dist][ref]libvmaf="),
            "{fallback_graph}"
        );
        assert!(!fallback_graph.contains("libvmaf_cuda"), "{fallback_graph}");
        assert!(!fallback_graph.contains("scale_cuda"), "{fallback_graph}");
        // 回退命令复用主命令的统计路径。
        let vmaf_log_path = command
            .vmaf_log_path
            .as_ref()
            .expect("VMAF 应有 JSON 日志路径");
        // 滤镜图里的路径经过 `/` 归一化 + 两层转义（Windows 盘符冒号），不能直接比较原始路径。
        let vmaf_log_graph_value = filter_escape_arg(&filter_path_value(vmaf_log_path));
        assert!(main_graph.contains(&vmaf_log_graph_value), "{main_graph}");
        assert!(
            fallback_graph.contains(&vmaf_log_graph_value),
            "{fallback_graph}"
        );
        assert!(command.stats_path.is_none());
    }

    #[test]
    fn plan_cuda_vmaf_uses_yuv444p16le_for_libvmaf_cuda_input() {
        // 高位深 CUDA VMAF：libvmaf_cuda 的输入像素格式应为 yuv444p16le。
        let mut job = sample_job(vec![QualityMetric::Vmaf]);
        job.start = 0.0;
        job.vmaf_cuda = true;
        let high_bit_media = media_with_video(320, 240, "yuv420p10le", None);
        job.reference_media = Some(high_bit_media.clone());
        job.candidates = vec![QualityCandidate::new(
            "/videos/对比.mkv",
            Some(high_bit_media),
        )];
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(graph.contains("libvmaf_cuda="), "{graph}");
        assert!(graph.contains("format=yuv444p16le"), "{graph}");

        // 8bit 奇数边触发 4:4:4 回退时，CUDA 同样使用 yuv444p16le。
        let mut job = geometry_job((321, 241), (321, 241), vec![QualityMetric::Vmaf]);
        job.vmaf_cuda = true;
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(graph.contains("libvmaf_cuda="), "{graph}");
        assert!(graph.contains("format=yuv444p16le"), "{graph}");
    }

    #[test]
    fn filter_escape_arg_uses_two_level_escaping_for_windows_paths() {
        // Windows 盘符冒号：最终图里为 `\\:`（两个反斜杠），不能用单引号包裹
        // （FFmpeg 9 会报 "No option name near ..."）。
        assert_eq!(
            filter_escape_arg("C:/Users/测试/quality/psnr.log"),
            r"C\\:/Users/测试/quality/psnr.log"
        );
        // 单引号：最终图里为 `\\\'`（三个反斜杠 + 单引号）。
        assert_eq!(filter_escape_arg("C:/a'b/x.log"), r"C\\:/a\\\'b/x.log");
        // Unix 路径不受影响。
        assert_eq!(
            filter_escape_arg("/tmp/quality/psnr.log"),
            "/tmp/quality/psnr.log"
        );
    }

    #[test]
    fn plan_uses_each_source_frame_rate_like_3fui() {
        let mut job = sample_job(vec![QualityMetric::Psnr]);
        job.start = 0.0;
        let mut candidate_media = media("tools_quality_media.json");
        for stream in &mut candidate_media.streams {
            if stream.codec_type == "video" {
                stream.fps = Some(30.0);
                stream.avg_frame_rate = Some("30/1".to_owned());
            }
        }
        job.candidates[0].media = Some(candidate_media);
        job.duration = Some(2.0);
        let commands = plan_jobs(&job).expect("应规划成功");
        let argv = &commands[0].command.argv;
        // 严格对齐 3FUI：无 seek 时候选 30.00 / 参考 25.00，各自写自己的源帧率。
        assert_eq!(argv[4], "-hwaccel");
        assert_eq!(argv[5], "auto");
        assert_eq!(argv[6], "-r");
        assert_eq!(argv[7], "30.00");
        assert_eq!(argv[8], "-i");
        assert_eq!(argv[10], "-hwaccel");
        assert_eq!(argv[11], "auto");
        assert_eq!(argv[12], "-r");
        assert_eq!(argv[13], "25.00");
        assert_eq!(argv[14], "-i");
        let frames = argv
            .iter()
            .position(|arg| arg == "-frames:v")
            .map(|index| argv[index + 1].clone());
        assert_eq!(frames.as_deref(), Some("60"));
    }

    #[test]
    fn plan_without_start_keeps_input_frame_rate_and_no_seek() {
        let mut job = sample_job(vec![QualityMetric::Psnr]);
        job.start = 0.0;
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        let argv = &command.command.argv;
        assert!(
            !argv
                .iter()
                .any(|arg| arg == "-copyts" || arg == "-ss" || arg == "-start_at_zero")
        );
        assert_eq!(argv_index_after(&command, "-r").as_deref(), Some("25.00"));
        let graph = graph_of(&command);
        assert!(!graph.contains("trim="), "{graph}");
        assert!(!graph.contains("start_pts"), "{graph}");
    }

    #[test]
    fn plan_with_start_uses_precise_seek_microseconds() {
        let mut job = sample_job(vec![QualityMetric::Psnr]);
        job.start = 12.5;
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        let argv = &command.command.argv;
        // 输入侧 seek 参数在 -i 之前，且不再写 -r。
        assert!(!argv.iter().any(|arg| arg == "-r"));
        assert_eq!(argv_index_after(&command, "-ss").as_deref(), Some("12.5"));
        assert!(argv.iter().any(|arg| arg == "-noaccurate_seek"));
        assert!(argv.iter().any(|arg| arg == "-copyts"));
        assert!(argv.iter().any(|arg| arg == "-start_at_zero"));
        let graph = graph_of(&command);
        assert!(
            graph.starts_with("[0:v]settb=AVTB,trim=start_pts=12500000,setpts=PTS-STARTPTS"),
            "{graph}"
        );
        assert!(
            graph.contains("[1:v]settb=AVTB,trim=start_pts=12500000,setpts=PTS-STARTPTS"),
            "{graph}"
        );

        // 小数秒按微秒向上取整（3FUI Decimal.Ceiling 语义），-ss 最多 6 位小数；
        // 6 位十进制输入不应因 f64 误差多跳 1 微秒。
        job.start = 1.234_567;
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        assert_eq!(
            argv_index_after(&command, "-ss").as_deref(),
            Some("1.234567")
        );
        assert!(graph_of(&command).contains("trim=start_pts=1234567,"));

        job.start = 1.234567_8;
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        assert_eq!(
            argv_index_after(&command, "-ss").as_deref(),
            Some("1.234568")
        );
        assert!(graph_of(&command).contains("trim=start_pts=1234568,"));

        // 极小正数也至少 seek 到 1 微秒。
        job.start = 0.000_000_1;
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        assert_eq!(
            argv_index_after(&command, "-ss").as_deref(),
            Some("0.000001")
        );
    }

    #[test]
    fn plan_vmaf_hdr_model_with_non_hdr_source_prefails_only_vmaf() {
        let mut job = geometry_job(
            (1920, 1080),
            (1920, 1080),
            vec![QualityMetric::Psnr, QualityMetric::Vmaf],
        );
        job.model = Some(VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h"));
        // fixture 没有 color_transfer → 已探测为非 HDR 源。
        let commands = plan_jobs(&job).expect("应规划成功");
        assert_eq!(commands.len(), 2);
        let psnr = commands
            .iter()
            .find(|command| command.metric == QualityMetric::Psnr)
            .expect("应有 PSNR");
        assert!(psnr.prefailed.is_none());
        assert!(!psnr.command.argv.is_empty());
        let vmaf = commands
            .iter()
            .find(|command| command.metric == QualityMetric::Vmaf)
            .expect("应有 VMAF");
        assert_eq!(vmaf.prefailed.as_deref(), Some(VMAF_NON_HDR_ERROR));
        assert!(vmaf.command.argv.is_empty(), "预失败项不应生成 ffmpeg 参数");
    }

    #[test]
    fn plan_vmaf_model_error_prefails_only_vmaf() {
        let job = geometry_job(
            (1920, 1080),
            (1920, 1080),
            vec![QualityMetric::Ssim, QualityMetric::Vmaf],
        );
        let commands = plan_jobs_with_vmaf_error(&job, Some("VMAF 模型准备失败：未找到模型"))
            .expect("应规划成功");
        assert_eq!(commands.len(), 2);
        let ssim = commands
            .iter()
            .find(|command| command.metric == QualityMetric::Ssim)
            .expect("应有 SSIM");
        assert!(ssim.prefailed.is_none());
        let vmaf = commands
            .iter()
            .find(|command| command.metric == QualityMetric::Vmaf)
            .expect("应有 VMAF");
        assert_eq!(
            vmaf.prefailed.as_deref(),
            Some("VMAF 模型准备失败：未找到模型")
        );
    }

    #[test]
    fn plan_vmaf_odd_edges_prefail_when_reference_not_multiple() {
        // 参考 320x241 有奇数边，且 241 不是对比 240 的整数倍 → 该 VMAF 项失败。
        let mut job = geometry_job((320, 240), (320, 240), vec![QualityMetric::Vmaf]);
        job.reference_media = Some(media_with_video(320, 241, "yuv420p", None));
        let commands = plan_jobs(&job).expect("应规划成功");
        assert_eq!(commands[0].prefailed.as_deref(), Some(VMAF_ODD_EDGE_ERROR));
    }

    #[test]
    fn plan_vmaf_missing_size_prefails_only_vmaf() {
        let mut job = geometry_job(
            (1920, 1080),
            (1920, 1080),
            vec![QualityMetric::Psnr, QualityMetric::Vmaf],
        );
        job.reference_media.as_mut().unwrap().streams[0].width = None;
        let commands = plan_jobs(&job).expect("应规划成功");
        let psnr = commands
            .iter()
            .find(|command| command.metric == QualityMetric::Psnr)
            .expect("应有 PSNR");
        assert!(psnr.prefailed.is_none());
        let vmaf = commands
            .iter()
            .find(|command| command.metric == QualityMetric::Vmaf)
            .expect("应有 VMAF");
        assert_eq!(vmaf.prefailed.as_deref(), Some(VMAF_MISSING_SIZE_ERROR));
    }

    #[test]
    fn plan_without_duration_does_not_limit_full_video() {
        let mut job = sample_job(vec![QualityMetric::Psnr]);
        job.duration = None;
        let commands = plan_jobs(&job).expect("应规划成功");
        assert!(
            !commands[0]
                .command
                .argv
                .iter()
                .any(|arg| arg == "-frames:v")
        );
    }

    #[test]
    fn plan_quality_commands_handle_format_and_size_differences() {
        let mut job = sample_job(vec![QualityMetric::Psnr]);
        let mut candidate_media = job.reference_media.clone().unwrap();
        candidate_media.streams[0].width = Some(1920);
        candidate_media.streams[0].height = Some(1080);
        candidate_media.streams[0].pix_fmt = Some("yuv420p10le".to_string());
        job.candidates = vec![QualityCandidate::new(
            "/videos/大.mkv",
            Some(candidate_media),
        )];
        let command = plan_jobs(&job).expect("应规划成功").remove(0);
        let graph = graph_of(&command);
        // 非 VMAF 保持原行为：候选缩放到参考尺寸；像素格式不同 → 统一 yuv420p10le。
        assert!(graph.contains("[0:v]settb=AVTB,trim=start_pts=500000,setpts=PTS-STARTPTS,scale=320:240:flags=bicubic,format=yuv420p10le[dist]"), "{graph}");
        assert!(
            graph.contains(
                "[1:v]settb=AVTB,trim=start_pts=500000,setpts=PTS-STARTPTS,format=yuv420p10le[ref]"
            ),
            "{graph}"
        );
    }

    #[test]
    fn plan_quality_requires_media_info() {
        let mut job = sample_job(vec![QualityMetric::Psnr]);
        job.reference_media = None;
        let err = plan_jobs(&job).expect_err("缺参考信息应报错");
        assert!(matches!(err, ToolError::MissingMediaInfo(_)));

        let mut job = sample_job(vec![QualityMetric::Psnr]);
        job.candidates[0].media = None;
        let err = plan_jobs(&job).expect_err("缺对比信息应报错");
        assert!(matches!(err, ToolError::MissingMediaInfo(_)));

        let mut job = sample_job(vec![]);
        job.metrics.clear();
        assert!(plan_jobs(&job).is_err());
    }

    #[test]
    fn detect_vmaf_models_merges_scanned_binary_names() {
        let help = fixture("tools_quality_libvmaf_help.txt");
        let names = vec![
            "hdr_vmaf_v1.1.8_3d0h".to_owned(),
            "vmaf_v0.6.1".to_owned(),
            "vmaf_v1.0.16_3d0h".to_owned(),
            "vmaf_v1.0.16_3d0h_2160".to_owned(),
        ];
        let models = detect_vmaf_models_with_names(&help, &names);
        assert_eq!(
            models[0].label, DEFAULT_VMAF_MODEL,
            "帮助中的默认模型应排第一"
        );
        for expected in &names {
            assert!(
                models.iter().any(|model| model.label == *expected),
                "缺少扫描到的模型 {expected}"
            );
        }
        // 模型参数仍按 3FUI：内置版本 → version=...。
        assert_eq!(
            models[0].model_arg(),
            format!("version={DEFAULT_VMAF_MODEL}")
        );
        assert!(
            models
                .iter()
                .any(|model| model.label == "vmaf_v1.0.16_3d0h_2160")
        );
    }

    #[test]
    fn detect_vmaf_models_from_filter_help() {
        let models = detect_vmaf_models(&fixture("tools_quality_libvmaf_help.txt"));
        assert!(!models.is_empty());
        assert_eq!(models[0].label, DEFAULT_VMAF_MODEL);
        assert_eq!(models[0].model_arg(), "version=vmaf_v0.6.1");
        assert!(
            models.iter().any(|model| model.label.contains("4k")),
            "应包含 4K 内置模型"
        );

        let custom = VmafModel::file("/models/custom.json");
        assert!(custom.model_arg().starts_with("path=/models/custom.json"));

        assert_eq!(
            vmaf_help_args(),
            vec![
                "-hide_banner".to_string(),
                "-h".to_string(),
                "filter=libvmaf".to_string()
            ]
        );
    }

    #[test]
    fn pixel_format_bit_depth_matches_3fui_regex() {
        assert_eq!(pixel_format_bit_depth(Some("yuv420p")), 0);
        assert_eq!(pixel_format_bit_depth(Some("yuv420p10le")), 10);
        assert_eq!(pixel_format_bit_depth(Some("yuv444p10be")), 10);
        assert_eq!(pixel_format_bit_depth(Some("yuv420p12le")), 12);
        assert_eq!(pixel_format_bit_depth(Some("gray14le")), 14);
        assert_eq!(pixel_format_bit_depth(Some("gray16be")), 16);
        // 3FUI 正则只要求 `(p|gray)<depth>(le|be)?$`，gbrp10le 也会命中深度 10。
        assert_eq!(pixel_format_bit_depth(Some("gbrp10le")), 10);
        assert_eq!(pixel_format_bit_depth(None), 0);
    }

    #[test]
    fn plan_vmaf_ignores_model_resolution_for_local_and_builtin_models() {
        // 本地 4K 模型名不再改变评测目标尺寸：仍以参考画布为准。
        let mut job = geometry_job((1280, 720), (1920, 1080), vec![QualityMetric::Vmaf]);
        job.model = Some(VmafModel::file("/models/custom_2160.json"));
        let graph = graph_of(&plan_jobs(&job).expect("应规划成功")[0]);
        assert!(graph.contains("scale=1280:720:flags=bicubic"), "{graph}");
        assert!(
            !graph.contains("scale=3840"),
            "不应缩放到 4K 模型尺寸：{graph}"
        );
        assert!(!graph.contains("pad="), "{graph}");
    }

    #[test]
    fn vmaf_model_parse_filters_and_display_match_3fui() {
        for name in [
            "vmaf_float_v1.0.0",
            "VMAF_FLOAT_v1.0.0",
            "vmaf_b_v1.0.0",
            "vmaf_float_b_v1.0.0",
            "hdr_vmaf_b_v1.0.0",
            "hdr_vmaf_float_v1.0.0",
            "vmaf_neg",
            "vmaf_saliency_map",
            "",
            "   ",
        ] {
            assert!(parse_vmaf_model_item(name).is_none(), "应过滤 {name:?}");
        }
        let non_neg = parse_vmaf_model_item(" vmaf_4k_v0.6.1 ").expect("可解析非 NEG 旧模型");
        assert!(non_neg.is_non_neg);
        assert_eq!(non_neg.model.label, "vmaf_4k_v0.6.1");
        // 3FUI：IsOtherModel OrElse IsNonNeg → 直接显示 ModelValue，不显示胶囊。
        assert_eq!(non_neg.display_text(), "vmaf_4k_v0.6.1");

        let hdr = parse_vmaf_model_item("HDR_VMAF_V1.1.8_HFR_1D5H_2160").expect("HDR 模型");
        assert!(hdr.is_hdr && hdr.is_hfr && hdr.is_4k);
        assert_eq!(hdr.viewing_distance, "1.5H");
        assert_eq!(hdr.version_label, "V1");
        assert_eq!(hdr.display_text(), "V1 · 4K · 1.5H · HFR · HDR");
        let dist = parse_vmaf_model_item("vmaf_v1.0.16_3d0h").expect("距离模型");
        assert_eq!(dist.viewing_distance, "3H");
        let dist = parse_vmaf_model_item("vmaf_v1.0.16_1d5h").expect("距离模型");
        assert_eq!(dist.viewing_distance, "1.5H");
    }

    #[test]
    fn vmaf_build_items_trims_dedupes_official_hdr_and_cuda_like_3fui() {
        let names: Vec<String> = [
            " vmaf_v0.6.1 ",
            "VMAF_V0.6.1",
            "vmaf_neg",
            "vmaf_v0.6.1neg",
            "VMAF_V0.6.1NEG",
            "vmaf_4k_v0.6.1neg",
            "vmaf_v1.0.16_3d0h",
            "vmaf_v1.0.16_3d0h_2160",
            "hdr_vmaf_v1.1.8_3d0h",
            "HDR_VMAF_V1.1.8_3D0H",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let items = build_vmaf_model_items(&names, true);
        assert!(items[0].is_auto);
        assert_eq!(
            items
                .iter()
                .filter(
                    |item| !item.is_auto && item.model.label.eq_ignore_ascii_case("vmaf_v0.6.1neg")
                )
                .count(),
            2,
            "同名 NEG 模型只保留普通项与一个 CUDA 项"
        );
        assert!(
            !items
                .iter()
                .any(|item| !item.is_auto && item.model.label.eq_ignore_ascii_case("vmaf_v0.6.1")),
            "非 NEG 旧模型不进入主列表"
        );
        assert!(!items.iter().any(|item| item.model.label == "vmaf_neg"));
        // CUDA 项仅由 V0 非 HDR 模型生成，保留胶囊字段和运行库检测标记。
        let cuda: Vec<&VmafModelItem> = items.iter().filter(|item| item.use_cuda).collect();
        assert_eq!(cuda.len(), 2, "两个 V0 NEG 各生成一个 CUDA 项：{items:?}");
        for item in &cuda {
            assert!(vmaf_major_version(&item.model.label) == 0 && !item.is_hdr);
            assert!(!item.is_auto && !item.is_other && !item.is_non_neg);
        }
        let cuda_4k = cuda
            .iter()
            .find(|item| item.is_4k)
            .expect("4K V0 NEG 的 CUDA 项");
        assert_eq!(cuda_4k.model.label, "vmaf_4k_v0.6.1neg");
        assert!(cuda_4k.display_text().ends_with(" · CUDA"));

        let detected_hdr = items
            .iter()
            .find(|item| item.model.label == "hdr_vmaf_v1.1.8_3d0h")
            .expect("运行库检测到的 HDR 模型");
        assert!(detected_hdr.is_runtime_detected);
        assert_eq!(
            items
                .iter()
                .filter(|item| item.model.label == "hdr_vmaf_v1.1.8_3d0h")
                .count(),
            1
        );
        for official in OFFICIAL_HDR_VMAF_MODELS {
            if *official == "hdr_vmaf_v1.1.8_3d0h" {
                continue;
            }
            let item = items
                .iter()
                .find(|item| item.model.label == *official)
                .unwrap_or_else(|| panic!("缺少官方 HDR 目录项 {official}"));
            assert!(!item.is_runtime_detected);
            assert!(item.is_hdr);
            assert!(!item.use_cuda);
        }
    }

    #[test]
    fn vmaf_auto_falls_back_to_same_tier_v0_neg_and_excludes_other_models() {
        let names: Vec<String> = [
            "vmaf_v0.6.1",
            "vmaf_v0.6.1neg",
            "vmaf_4k_v0.6.1nonneg",
            "vmaf_4k_v0.6.1neg",
            "vmaf_4k_v0.6.2neg",
            "vmaf_v1.0.16_hfr_3d0h",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let mut items = build_vmaf_model_items(&names, false);
        // 非 4K 档无 V1 → 回退 V0 NEG。
        let (selected, note) =
            select_auto_vmaf_model(&items, 1920, 1080, 25.0, false).expect("非 4K 回退");
        assert_eq!(selected.model.label, "vmaf_v0.6.1neg");
        assert_eq!(
            note,
            "AUTO → V0（vmaf_v0.6.1neg）；同分辨率缺少适用 V1，已回退 V0 NEG"
        );
        // 4K 档无 V1 → 回退同档 V0 NEG，按版本降序（不选非 4K、不选非 NEG）。
        let (selected, note) =
            select_auto_vmaf_model(&items, 3840, 2160, 25.0, false).expect("4K 回退");
        assert_eq!(selected.model.label, "vmaf_4k_v0.6.2neg");
        assert_eq!(
            note,
            "AUTO → V0 · 4K（vmaf_4k_v0.6.2neg）；同分辨率缺少适用 V1，已回退 V0 NEG"
        );
        // 通过「检查其他 VMAF 模型」验证的 V1 仍为 is_other=true：
        // 3FUI 的 AUTO 候选显式排除 IsOtherModel，不能抢占普通回退。
        let mut other = parse_vmaf_model_item("vmaf_v1.0.16_1d5h_2160").expect("构造其他模型");
        other.is_other = true;
        items.push(other);
        let (selected, _) =
            select_auto_vmaf_model(&items, 3840, 2160, 25.0, false).expect("其他模型不参与");
        assert_eq!(selected.model.label, "vmaf_4k_v0.6.2neg");
        assert!(!selected.is_other);
        // 即使只有 is_other 的 4K V1，其他模型也不能被 AUTO 选中。
        let items = vec![
            VmafModelItem::auto(),
            parse_vmaf_model_item("vmaf_v1.0.16_1d5h_2160")
                .map(|mut item| {
                    item.is_other = true;
                    item
                })
                .expect("其他模型"),
        ];
        let error = select_auto_vmaf_model(&items, 3840, 2160, 25.0, false)
            .expect_err("其他模型不参与 AUTO");
        assert!(error.starts_with("未找到4K档适用的 V1 或 V0 NEG 模型"));
    }

    #[test]
    fn vmaf_auto_prefers_v1_hfr_distance_and_version_like_3fui() {
        let names: Vec<String> = [
            "vmaf_v1.0.16_3d0h",
            "vmaf_v1.0.16_5d0h",
            "vmaf_v1.0.16_hfr_5d0h",
            "vmaf_v1.2.0_3d0h",
            "vmaf_v1.0.16_1d5h_2160",
            "vmaf_v1.0.16_3d0h_2160",
            "vmaf_v1.0.16_hfr_3d0h_2160",
            "vmaf_v1.0.16_hfr_5d0h_2160",
            "vmaf_v1.0.16_hfr_1d5h_2160",
            "vmaf_4k_v0.6.1neg",
            "vmaf_v0.6.1neg",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let items = build_vmaf_model_items(&names, false);
        // 同档 SDR：3H 优先于 5H；同距离版本 1.2.0 > 1.0.16。
        let (selected, note) =
            select_auto_vmaf_model(&items, 1920, 1080, 25.0, false).expect("1080p V1");
        assert_eq!(selected.model.label, "vmaf_v1.2.0_3d0h");
        assert_eq!(note, "AUTO → V1 · 3H（vmaf_v1.2.0_3d0h）");
        // <48 fps 排除 HFR；>=48 fps 优先 HFR（即使其距离非首选），HFR 中再选首选距离。
        let (selected, _) =
            select_auto_vmaf_model(&items, 1920, 1080, 47.999, false).expect("低于 48 普通");
        assert_eq!(selected.model.label, "vmaf_v1.2.0_3d0h");
        let (selected, note) =
            select_auto_vmaf_model(&items, 1920, 1080, 48.0, false).expect("48fps HFR");
        assert_eq!(selected.model.label, "vmaf_v1.0.16_hfr_5d0h");
        assert_eq!(note, "AUTO → V1 · 5H · HFR（vmaf_v1.0.16_hfr_5d0h）");
        // 4K：无 HFR 时先 1.5H 再看 3H；高帧率时 HFR 优先并在 HFR 内选 1.5H。
        let (selected, _) =
            select_auto_vmaf_model(&items, 3840, 2160, 25.0, false).expect("4K 1.5H");
        assert_eq!(selected.model.label, "vmaf_v1.0.16_1d5h_2160");
        let (selected, note) =
            select_auto_vmaf_model(&items, 3840, 2160, 50.0, false).expect("4K HFR");
        assert_eq!(selected.model.label, "vmaf_v1.0.16_hfr_1d5h_2160");
        assert_eq!(
            note,
            "AUTO → V1 · 4K · 1.5H · HFR（vmaf_v1.0.16_hfr_1d5h_2160）"
        );
        let (selected, note) = select_auto_vmaf_model(&items, 3840, 2160, 120.0, true)
            .expect("HDR 缺少同档 HDR → SDR 回退");
        assert_eq!(selected.model.label, "vmaf_v1.0.16_hfr_1d5h_2160");
        assert!(note.contains("；警告：原视频为 HDR，但缺少同档 HDR 模型，已回退 SDR；"));
        assert!(note.contains(
            "；HFR 比普通版更合理，但已超出其明确的约 50/60 fps 校准区间，结果仅供参考。"
        ));
    }

    #[test]
    fn vmaf_major_version_helper_matches_3fui_reparse_semantics() {
        assert_eq!(vmaf_major_version("vmaf_v1.0.16_3d0h"), 1);
        assert_eq!(vmaf_major_version("HDR_VMAF_V1.1.8_3d0h_2160"), 1);
        assert_eq!(vmaf_major_version("vmaf_4k_v0.6.1neg"), 0);
        assert_eq!(vmaf_major_version("vmaf_neg"), -1);
        // 解析显示项取完整三元组所在的主版本 1；上游排序/选择重新取首个 `vN.` → 2。
        let odd = parse_vmaf_model_item("vmaf_v2.0_v1.0.0").expect("可解析");
        assert_eq!(odd.version_major, 1);
        assert_eq!(vmaf_major_version(&odd.model.label), 2);
        let items = vec![VmafModelItem::auto(), odd];
        let error = select_auto_vmaf_model(&items, 1920, 1080, 25.0, false)
            .expect_err("主版本重读为 2，不属于 V1/V0 候选");
        assert!(error.starts_with("未找到非4K档"));
    }

    #[test]
    fn vmaf_name_ordering_uses_ordinal_ignore_case_like_dotnet() {
        // .NET OrdinalIgnoreCase 先转大写：'N'(78) 排在下划线 '_'(95) 前；
        // 若按小写排序，'_'(95) 会错误地排在 'n'(110) 前。
        let names = vec!["vmaf_v1.0.0_b".to_owned(), "vmaf_v1.0.0neg".to_owned()];
        let items = build_vmaf_model_items(&names, false);
        let built: Vec<&str> = items
            .iter()
            .filter(|item| !item.is_auto)
            .map(|item| item.model.label.as_str())
            .collect();
        assert_eq!(
            &built[..2],
            &["vmaf_v1.0.0neg", "vmaf_v1.0.0_b"],
            "完整顺序：{built:?}"
        );
        assert_eq!(
            vmaf_other_candidates(&names, &[]),
            vec!["vmaf_v1.0.0neg".to_owned(), "vmaf_v1.0.0_b".to_owned()]
        );
        let (selected, _) = select_auto_vmaf_model(&items, 1920, 1080, 25.0, false)
            .expect("同版本同名序 Tie-break");
        assert_eq!(selected.model.label, "vmaf_v1.0.0neg");
    }
}
