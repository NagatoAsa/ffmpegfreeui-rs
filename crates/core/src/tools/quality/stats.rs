//! 质量评测统计：自适应分层抽样的帧表、误差域汇总、有限总体方差与 2SE，
//! 以及 5 位有效数字 / 阈值文本 / 成绩文本格式化。
//!
//! 输入是未舍入、未经图表限幅的原始逐帧值；帧号相对于有效评测区间的第一帧。
//! XPSNR 同时保留 Y/U/V 三通道线性化值，汇总与误差都在误差域中联合计算。

use super::{QualityMetric, VmafPool};

/// 4 个指标共享的帧成绩（未舍入）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FrameScore {
    /// 帧号（评测区间内 0 基）。
    pub frame: u32,
    /// 主值（PSNR/SSIM/VMAF；XPSNR 为 Y 通道）。
    pub value: f64,
    /// XPSNR U 通道。
    pub u: f64,
    /// XPSNR V 通道。
    pub v: f64,
    /// XPSNR 是否有色度通道。
    pub has_chroma: bool,
}

impl FrameScore {
    /// 正用于计分的分数（XPSNR 三通道加权；其它指标即主值）。
    #[must_use]
    pub fn score(&self) -> f64 {
        if self.has_chroma {
            (4.0 * self.value + self.u + self.v) / 6.0
        } else {
            self.value
        }
    }
}

/// 汇总结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SummaryResult {
    /// 汇总分数。
    pub score: f64,
    /// 2 倍标准误（抽样且可估计时）；全量或不可估计时为 `None`。
    pub error: Option<f64>,
    /// 是否已评完全部帧（普查）。
    pub full: bool,
}

impl SummaryResult {
    /// 是否满足停止条件：普查，或误差为有限正数且**严格小于**上限。
    ///
    /// 零方差不能提前宣称误差为零；上限为 0 时不能靠误差提前停止，只能等普查。
    #[must_use]
    pub fn can_stop(&self, upper: f64) -> bool {
        self.full
            || (self
                .error
                .is_some_and(|error| error.is_finite() && error > 0.0 && error < upper))
    }
}

/// 统计/汇总错误（数据缺失、权重不一致等）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StatsError {
    /// 计分帧数异常（空或超过总体）。
    #[error("计分帧数异常")]
    FrameCount,
    /// 指标帧数据缺失/不一致。
    #[error("指标帧数据缺失")]
    MissingData,
    /// 分层样本权重与有效帧数不符。
    #[error("分层样本权重与有效帧数不符")]
    WeightMismatch,
    /// 无法汇总计分帧。
    #[error("无法汇总计分帧")]
    Unsummarizable,
}

/// 有效位数：`floor(log10(|value|))`；0 视为 0。
#[must_use]
pub fn significant_exponent(value: f64) -> i32 {
    if value == 0.0 {
        return 0;
    }
    value.abs().log10().floor() as i32
}

/// 十进制四舍五入（中点远离零），`places` 可为负（按 10 的幂取整）。
fn round_half_away(value: f64, places: i32) -> f64 {
    if !value.is_finite() || value == 0.0 {
        return value;
    }
    let scale = 10f64.powi(places);
    if !scale.is_finite() || scale == 0.0 {
        return value;
    }
    let scaled = value * scale;
    if !scaled.is_finite() {
        return value;
    }
    // 先用十进制字符串表示规避二进制乘法在 x.5 附近的微小偏差，
    // 再按中点远离零取整。
    let rounded = if scaled >= 0.0 {
        (scaled + 0.5).floor()
    } else {
        -((-scaled + 0.5).floor())
    };
    rounded / scale
}

/// 取有效位（`取有效位`）：最多 `digits` 位有效数字、最多 `max_decimals` 位小数。
///
/// +∞ 显示 `∞`，非有限值显示 `不可用`。
#[must_use]
pub fn format_significant(value: f64, digits: i32, max_decimals: i32) -> String {
    if value == f64::INFINITY {
        return "∞".to_owned();
    }
    if !value.is_finite() {
        return "不可用".to_owned();
    }
    let mut places = max_decimals.min(digits - 1 - significant_exponent(value));
    if places < 0 {
        let unit = 10f64.powi(-places);
        let rounded = round_half_away(value / unit, 0) * unit;
        return format!("{rounded:.0}");
    }
    let rounded = round_half_away(value, places);
    if rounded == 0.0 {
        return format!("{:.*}", places.max(0) as usize, 0.0);
    }
    places = (digits - 1 - significant_exponent(rounded)).clamp(0, places);
    format!("{:.*}", places as usize, rounded)
}

/// 阈值文本（`阈值文本`）：把 2SE 上限规范化为约 2 位有效数字的文本。
///
/// 0 保留为 `"0"`（表示逐帧全量）。
#[must_use]
pub fn format_threshold(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let places = 1 - significant_exponent(value);
    if (0..=15).contains(&places) {
        let rounded = round_half_away(value, places);
        return format_trim_zeros(rounded, 0, 15);
    }
    let mut value = value;
    if places < 0 {
        let step = 10f64.powi(-places);
        value = round_half_away(value / step, 0) * step;
    }
    // 大数用约 2 位有效数字的紧凑写法。
    format_general_two(value)
}

/// `ToString("0.###############")`：最多 15 位小数并去掉尾随 0。
fn format_trim_zeros(value: f64, min_decimals: usize, max_decimals: usize) -> String {
    let mut text = format!("{:.*}", max_decimals, value);
    if let Some(dot) = text.find('.') {
        while text.len() > dot + 1 + min_decimals && text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') && min_decimals == 0 {
            text.pop();
        }
    }
    text
}

/// 约 2 位有效数字的通用格式（对应 VB `ToString("G2")` 的常见输出）。
fn format_general_two(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        return format!("{value}");
    }
    let exponent = significant_exponent(value);
    let places = 1 - exponent;
    if places <= 0 {
        format!("{:.0}", round_half_away(value, 0))
    } else {
        format_trim_zeros(round_half_away(value, places), 0, places as usize)
    }
}

/// 成绩文本（`成绩文本`）：5 位有效数字；有 2SE 时显示 `分数 ± 误差`
/// （误差约 2 位有效数字，分数末位与误差对齐）。
///
/// 0.5 或更小的误差、精度超过 5 位有效数字的误差会被省略。
#[must_use]
pub fn format_score_text(value: f64, half: Option<f64>) -> String {
    let Some(half) = half else {
        return format_significant(value, 5, 5);
    };
    if !value.is_finite() || !half.is_finite() || half <= 0.0 {
        return format_significant(value, 5, 5);
    }
    if half < 10f64.powi(-4 + significant_exponent(value)) {
        return format_significant(value, 5, 5);
    }
    let mut error_text = format_significant(half, 2, 5);
    if error_text.contains('.') {
        error_text = error_text
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned();
    }
    if error_text == "0" {
        return format_significant(value, 5, 5);
    }
    let places = match error_text.find('.') {
        Some(dot) => error_text.len() - 1 - dot,
        None => 0,
    };
    let rounded = round_half_away(value, places as i32);
    format!("{:.*} ± {error_text}", places, rounded)
}

/// 大小/码率文本（`大小文本`）：5 位有效数字 + 单位。
#[must_use]
pub fn format_size_text(value: f64, image: bool) -> String {
    if !value.is_finite() || value < 0.0 {
        return "不可用".to_owned();
    }
    let units = if image {
        ["B", "KiB", "MiB", "GiB", "TiB"]
    } else {
        ["bit/s", "kbit/s", "Mbit/s", "Gbit/s", "Tbit/s"]
    };
    let step = if image { 1024.0 } else { 1000.0 };
    let mut value = value;
    let mut index = 0;
    while value >= step && index < units.len() - 1 {
        value /= step;
        index += 1;
    }
    format!("{} {}", format_significant(value, 5, 5), units[index])
}

/// 图片扩展名判定（图片与视频不能共用评测区间；图片不做掐头去尾/去极值）。
#[must_use]
pub fn is_image_extension(path: &std::path::Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "png", "jpg", "jpeg", "webp", "bmp", "avif", "tif", "tiff", "heif", "heic", "gif", "jxl",
        "exr", "jp2", "j2k", "ppm", "pgm", "tga", "dpx", "qoi", "ico",
    ];
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// 逐帧值规范化（FFMetrics 帧值限幅）：SSIM 限 [0,1]，其它限 [0,100]；
/// +∞ 取上限、-∞ 取下限。
#[must_use]
pub fn normalize_ffmetrics_value(metric: QualityMetric, value: f64) -> f64 {
    let minimum = 0.0;
    let maximum = if metric == QualityMetric::Ssim {
        1.0
    } else {
        100.0
    };
    if value == f64::INFINITY {
        return maximum;
    }
    if value == f64::NEG_INFINITY {
        return minimum;
    }
    value.clamp(minimum, maximum)
}

/// 分层帧表（`分层帧表`）：各项共享固定层与层内随机顺序，仅推进各自抽样深度。
///
/// 层宽 = max(2, 银行家舍入(min(2*fps, sqrt(帧数) * 0.1 * min(2, VMAF 上限 / 0.1))))；
/// 每层内用本次运行种子洗牌；第一轮每层抽 2 帧，后续按补样深度继续抽未评帧。
#[derive(Debug, Clone, PartialEq)]
pub struct StratifiedFrameTable {
    /// 层宽。
    pub width: u32,
    /// 总帧数。
    pub total: u32,
    /// 洗牌后的全局帧顺序（按层分段）。
    pub order: Vec<u32>,
    /// 本次种子。
    pub seed: u32,
}

/// 分层帧表构造参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StratifiedTableParams {
    /// 有效区间总帧数。
    pub count: u32,
    /// 参考帧率。
    pub fps: f64,
    /// 层宽公式使用的 VMAF 2SE 上限（没有 VMAF 抽样时按 0.1）。
    pub vmaf_goal: f64,
    /// 随机种子；交给 PRNG 时按补码解释为 `i32`（`>= 2^31` 时为负种子）。
    pub seed: u32,
}

impl StratifiedFrameTable {
    /// 构造分层帧表（与上游相同的层宽与“每层洗牌”规则）。
    #[must_use]
    pub fn new(params: StratifiedTableParams) -> Self {
        let count = params.count;
        let goal = if params.vmaf_goal.is_finite() && params.vmaf_goal > 0.0 {
            params.vmaf_goal
        } else {
            0.1
        };
        let fps = if params.fps.is_finite() && params.fps > 0.0 {
            params.fps
        } else {
            0.0
        };
        let raw = (2.0 * fps).min((f64::from(count)).sqrt() * 0.1 * (2.0f64).min(goal / 0.1));
        let width = (raw.round_ties_even() as u32).max(2);
        let mut order: Vec<u32> = (0..count).collect();
        let mut rng = CompatPrng::new(params.seed as i32);
        let mut offset = 0u32;
        while offset < count {
            let layer_end = (offset + width).min(count);
            let mut i = layer_end.saturating_sub(1);
            while i > offset {
                let j = rng.next_bounded(offset as i32, (i + 1) as i32) as u32;
                order.swap(i as usize, j as usize);
                i -= 1;
            }
            offset += width;
        }
        Self {
            width,
            total: count,
            order,
            seed: params.seed,
        }
    }

    /// 新增目标（`新增目标`）：各层从上一深度到本次深度取未评帧，按帧号升序。
    #[must_use]
    pub fn new_targets(&self, previous: u32, depth: u32) -> Vec<u32> {
        let mut result = Vec::new();
        let mut offset = 0u32;
        while offset < self.total {
            let layer_end = (offset + self.width).min(self.total);
            let start = (offset + previous).min(layer_end);
            let end = (offset + depth).min(layer_end);
            if start < end {
                for index in start..end {
                    result.push(self.order[index as usize]);
                }
            }
            offset += self.width;
        }
        result.sort_unstable();
        result
    }

    /// 补样深度（`补样深度`）：按实测 2SE 与目标上限估算下一深度。
    #[must_use]
    pub fn next_depth(&self, depth: u32, half: Option<f64>, goal: f64) -> u32 {
        let Some(half) = half.filter(|half| half.is_finite() && *half > 0.0) else {
            return self.width.min(depth.saturating_mul(2));
        };
        if depth == 0 || self.width == 0 {
            return self.width.min(depth.saturating_mul(2).max(1));
        }
        let width = f64::from(self.width);
        let depth_f = f64::from(depth);
        let ratio = 0.85 * goal / half;
        let inverse = 1.0 / width + ratio * ratio * (1.0 / depth_f - 1.0 / width);
        if !inverse.is_finite() || inverse <= 0.0 {
            return self.width;
        }
        let next = (1.0 / inverse).ceil();
        let next = if next.is_finite() && next >= 0.0 {
            next as u32
        } else {
            self.width
        };
        self.width.min(next.max(depth.saturating_add(1)))
    }
}

/// .NET `Random(seed)` 兼容的确定性随机数生成器（Knuth subtractive，56 项种子数组）。
///
/// 与 .NET Framework 4.x 及 .NET 6+ 的 seeded `Random(int)` 序列一致：初始化与采样中的
/// `i32` 运算按未检查回绕，种子 `i32::MIN` 视作 `i32::MAX` 的绝对值，种子大于
/// `161803398` 时初始化会回绕。仅用于分层随机顺序，不用于安全场景。
struct CompatPrng {
    seed_array: [i32; 56],
    inext: usize,
    inextp: usize,
}

const PRNG_MAX: i32 = i32::MAX;
const PRNG_SEED: i32 = 161_803_398;

impl CompatPrng {
    fn new(seed: i32) -> Self {
        let mut seed_array = [0i32; 56];
        let subtraction = if seed == i32::MIN {
            i32::MAX
        } else {
            seed.abs()
        };
        let mut mj = PRNG_SEED.wrapping_sub(subtraction);
        seed_array[55] = mj;
        let mut mk = 1i32;
        let mut i = 1i32;
        while i < 55 {
            let ii = (21 * i) % 55;
            seed_array[ii as usize] = mk;
            mk = mj.wrapping_sub(mk);
            if mk < 0 {
                mk = mk.wrapping_add(PRNG_MAX);
            }
            mj = seed_array[ii as usize];
            i += 1;
        }
        for _ in 0..4 {
            let mut i = 1i32;
            while i < 56 {
                let n = (i + 30) % 55;
                let value = seed_array[i as usize].wrapping_sub(seed_array[(1 + n) as usize]);
                seed_array[i as usize] = if value < 0 {
                    value.wrapping_add(PRNG_MAX)
                } else {
                    value
                };
                i += 1;
            }
        }
        Self {
            seed_array,
            inext: 0,
            inextp: 21,
        }
    }

    /// `Random.Next()`：一个 `[0, i32::MAX]` 内的样本。
    fn next(&mut self) -> i32 {
        let mut inext = self.inext + 1;
        if inext >= 56 {
            inext = 1;
        }
        let mut inextp = self.inextp + 1;
        if inextp >= 56 {
            inextp = 1;
        }
        let mut sample = self.seed_array[inext].wrapping_sub(self.seed_array[inextp]);
        if sample == PRNG_MAX {
            sample = sample.wrapping_sub(1);
        }
        if sample < 0 {
            sample = sample.wrapping_add(PRNG_MAX);
        }
        self.seed_array[inext] = sample;
        self.inext = inext;
        self.inextp = inextp;
        sample
    }

    /// `Random.NextDouble()` 所用的 `Sample()`：`InternalSample() * (1.0 / int.MaxValue)`。
    fn sample(&mut self) -> f64 {
        f64::from(self.next()) * (1.0 / f64::from(PRNG_MAX))
    }

    /// `Random.Next(min, max)`（跨度不超过 `i32::MAX`）：先按 double 缩放，再向零截断。
    fn next_bounded(&mut self, min: i32, max: i32) -> i32 {
        let range = max.wrapping_sub(min);
        ((self.sample() * f64::from(range)) as i32).wrapping_add(min)
    }
}

/// 误差域向量（XPSNR 三通道；其它指标只用 Y）。
#[derive(Debug, Clone, Copy, Default)]
struct ErrorVector {
    y: f64,
    u: f64,
    v: f64,
}

impl ErrorVector {
    fn accumulate(&mut self, sample: Self, weight: f64) {
        self.y += sample.y * weight;
        self.u += sample.u * weight;
        self.v += sample.v * weight;
    }
}

/// 统计所需指标类型（与 [`QualityMetric`] 对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsMetric {
    /// PSNR（均方误差域）。
    Psnr,
    /// SSIM（直接算术域）。
    Ssim,
    /// VMAF（按 Pooling 变换）。
    Vmaf,
    /// XPSNR（Y/U/V 三通道线性化）。
    Xpsnr,
}

impl From<QualityMetric> for StatsMetric {
    fn from(metric: QualityMetric) -> Self {
        match metric {
            QualityMetric::Psnr => Self::Psnr,
            QualityMetric::Ssim => Self::Ssim,
            QualityMetric::Vmaf => Self::Vmaf,
            QualityMetric::Xpsnr => Self::Xpsnr,
        }
    }
}

fn convert(row: &FrameScore, metric: StatsMetric, pool: VmafPool) -> ErrorVector {
    match metric {
        StatsMetric::Psnr => ErrorVector {
            y: 10f64.powf(-row.value / 10.0),
            ..ErrorVector::default()
        },
        StatsMetric::Xpsnr => ErrorVector {
            y: 10f64.powf(-row.value / 20.0),
            u: 10f64.powf(-row.u / 20.0),
            v: 10f64.powf(-row.v / 20.0),
        },
        StatsMetric::Vmaf if pool == VmafPool::HarmonicMean => ErrorVector {
            y: 1.0 / (1.0 + row.value),
            ..ErrorVector::default()
        },
        _ => ErrorVector {
            y: row.value,
            ..ErrorVector::default()
        },
    }
}

fn score_from_average(
    average: ErrorVector,
    metric: StatsMetric,
    has_chroma: bool,
    pool: VmafPool,
) -> f64 {
    match metric {
        StatsMetric::Psnr => -10.0 * average.y.log10(),
        StatsMetric::Xpsnr => {
            let y = -20.0 * average.y.log10();
            if !has_chroma {
                return y;
            }
            (4.0 * y - 20.0 * average.u.log10() - 20.0 * average.v.log10()) / 6.0
        }
        StatsMetric::Vmaf if pool == VmafPool::HarmonicMean => 1.0 / average.y - 1.0,
        _ => average.y,
    }
}

/// 误差域线性化后的值（对同帧联合线性化，保留亮度与色度协方差）。
fn linear_value(
    value: ErrorVector,
    average: ErrorVector,
    metric: StatsMetric,
    has_chroma: bool,
) -> f64 {
    match metric {
        StatsMetric::Psnr => -10.0 / std::f64::consts::LN_10 * value.y / average.y,
        StatsMetric::Xpsnr => {
            let mut ratio = value.y / average.y;
            if has_chroma {
                ratio = (4.0 * ratio + value.u / average.u + value.v / average.v) / 6.0;
            }
            -20.0 / std::f64::consts::LN_10 * ratio
        }
        _ => value.y,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct LayerVariance {
    count: u32,
    mean: f64,
    sum_squares: f64,
}

impl LayerVariance {
    fn add(&mut self, x: f64) {
        self.count += 1;
        let delta = x - self.mean;
        self.mean += delta / f64::from(self.count);
        self.sum_squares += delta * (x - self.mean);
    }
}

/// 汇总成绩（`汇总成绩`）：按误差域/分层权重/去极值/有限总体修正汇总分数与 2SE。
///
/// - `rows`：已抽到的帧成绩（帧号区间内 0 基，不重复）；
/// - `population`：总体帧数（抽样时为有效区间总帧数；全量时为实际帧数）；
/// - `width`：层宽（全量时为 `population`）；
/// - `depth`：当前每层抽样深度（全量时可为 0）；
/// - `trim`：是否剔除最高、最低各 5% 的帧权重（需调用方按长片条件判定）；
/// - `pool`：VMAF 汇总方式（`min` 取截尾后的最低分，`harmonic_mean` 在 `1+x` 域）。
///
/// # Errors
/// 帧数异常、帧数据缺失、分层权重与有效帧数不符或无法汇总时返回错误。
pub fn summarize_scores(
    rows: &[FrameScore],
    metric: StatsMetric,
    population: u32,
    width: u32,
    depth: u32,
    trim: bool,
    pool: VmafPool,
) -> Result<SummaryResult, StatsError> {
    if rows.is_empty() || rows.len() > population as usize || population == 0 {
        return Err(StatsError::FrameCount);
    }
    let width = width.max(1);
    let census = rows.len() == population as usize;
    let mut sorted: Vec<FrameScore> = rows.to_vec();
    let cut: i64 = if trim { i64::from(population) / 20 } else { 0 };
    if cut > 0 || pool == VmafPool::Min {
        sorted.sort_by(|left, right| {
            left.score()
                .partial_cmp(&right.score())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let usable = i64::from(population) - 2 * cut;
    if usable <= 0 {
        return Err(StatsError::FrameCount);
    }
    let mut mass = 0.0f64;
    let mut average = ErrorVector::default();
    let mut low: i64 = -1;
    let mut high: i64 = -1;
    let color = sorted[0].has_chroma;
    for (index, row) in sorted.iter().enumerate() {
        if row.score().is_nan() || row.has_chroma != color {
            return Err(StatsError::MissingData);
        }
        let weight = if census {
            1.0
        } else {
            let layer_index = row.frame / width;
            let length = i64::from(width.min(population.saturating_sub(layer_index * width)));
            let denominator = length.min(i64::from(depth));
            if denominator <= 0 {
                return Err(StatsError::WeightMismatch);
            }
            length as f64 / denominator as f64
        };
        let used = (mass + weight).min((i64::from(population) - cut) as f64) - mass.max(cut as f64);
        if used > 0.000_000_1 {
            if low < 0 {
                low = index as i64;
            }
            high = index as i64;
            average.accumulate(convert(row, metric, pool), used / usable as f64);
        }
        mass += weight;
    }
    if low < 0 || (mass - f64::from(population)).abs() > 0.001 {
        return Err(StatsError::WeightMismatch);
    }
    let score = if pool == VmafPool::Min {
        sorted[low as usize].score()
    } else {
        score_from_average(average, metric, color, pool)
    };
    let full = census;
    if census || !score.is_finite() {
        return Ok(SummaryResult {
            score,
            error: None,
            full,
        });
    }
    // 按层计算联合线性化后的方差。
    let group_count = (population as usize).div_ceil(width as usize);
    let mut groups = vec![LayerVariance::default(); group_count];
    for (index, row) in sorted.iter().enumerate() {
        let clamped = (index as i64).clamp(low, high) as usize;
        let x = convert(&sorted[clamped], metric, pool);
        let linear = linear_value(x, average, metric, color);
        let group = (row.frame / width) as usize;
        if let Some(slot) = groups.get_mut(group) {
            slot.add(linear);
        } else {
            return Err(StatsError::WeightMismatch);
        }
    }
    let mut variance = 0.0f64;
    for (index, group) in groups.iter().enumerate() {
        let layer_start = (index as u32).saturating_mul(width);
        let length = f64::from(width.min(population.saturating_sub(layer_start)));
        let k = f64::from(group.count);
        if group.count as f64 == length {
            continue;
        }
        if group.count < 2 {
            return Ok(SummaryResult {
                score,
                error: None,
                full,
            });
        }
        variance += length * (length - k) * group.sum_squares / (k * (k - 1.0));
    }
    // 零方差可能只是首轮没有观察到变化，不能提前宣称误差为零。
    let error = if variance > 0.0 && variance.is_finite() {
        Some(2.0 * variance.sqrt() / usable as f64)
    } else {
        None
    };
    Ok(SummaryResult { score, error, full })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 0.000_000_000_1
    }

    #[test]
    fn score_text_aligns_estimate_to_2se_and_keeps_five_significant_digits() {
        assert_eq!(format_score_text(93.40123, Some(0.12)), "93.40 ± 0.12");
        assert_eq!(
            format_score_text(0.9876543, Some(0.0000836)),
            "0.98765 ± 0.00008"
        );
        assert_eq!(format_score_text(93.45678, Some(0.001)), "93.457 ± 0.001");
        assert_eq!(format_score_text(93.45678, Some(0.00012)), "93.457");
        assert_eq!(format_score_text(99.9996, None), "100.00");
        assert_eq!(format_score_text(0.999996, None), "1.0000");
        assert_eq!(format_score_text(f64::INFINITY, None), "∞");
    }

    #[test]
    fn threshold_text_rounds_away_from_zero_at_two_significant_digits() {
        assert_eq!(format_threshold(0.125), "0.13");
        assert_eq!(format_threshold(0.00125), "0.0013");
        assert_eq!(format_threshold(0.0), "0");
        assert_eq!(format_threshold(0.1), "0.1");
        assert_eq!(format_threshold(0.001), "0.001");
        assert_eq!(format_threshold(123.0), "120");
    }

    #[test]
    fn size_text_formats_bitrate_and_image_units() {
        assert_eq!(format_size_text(2_000_000.0, false), "2.0000 Mbit/s");
        assert_eq!(format_size_text(4096.0, true), "4.0000 KiB");
        assert_eq!(format_size_text(f64::NAN, false), "不可用");
    }

    #[test]
    fn stratified_table_fills_layers_without_duplicates_and_covers_all_frames() {
        let plan = StratifiedFrameTable::new(StratifiedTableParams {
            count: 10_003,
            fps: 30.0,
            vmaf_goal: 0.1,
            seed: 42,
        });
        // sqrt(10003) * 0.1 * 1 ≈ 10.0015 → 层宽 10。
        assert_eq!(plan.width, 10);
        let first = plan.new_targets(0, 2);
        let depth = plan.next_depth(2, Some(0.15), 0.1);
        assert!(depth > 2);
        let more = plan.new_targets(2, depth);
        assert!(
            !first.iter().any(|frame| more.contains(frame)),
            "只补未评帧"
        );
        let mut all: Vec<u32> = first
            .iter()
            .chain(more.iter())
            .chain(plan.new_targets(depth, plan.width).iter())
            .copied()
            .collect();
        all.sort_unstable();
        assert_eq!(all, (0..plan.total).collect::<Vec<_>>());
    }

    #[test]
    fn stop_condition_uses_unrounded_error_and_never_stops_on_zero_variance() {
        let result = SummaryResult {
            score: 90.0,
            error: Some(0.1),
            full: false,
        };
        assert!(!result.can_stop(0.1));
        assert!(result.can_stop(0.2));
        let smaller = SummaryResult {
            error: Some(0.09999),
            ..result
        };
        assert!(smaller.can_stop(0.1));
        let zero = SummaryResult {
            error: Some(0.0),
            ..result
        };
        assert!(!zero.can_stop(0.1));
        assert!(!zero.can_stop(0.0));
        let census = SummaryResult {
            error: None,
            full: true,
            ..result
        };
        assert!(census.can_stop(0.0));
    }

    #[test]
    fn trim_removes_global_weight_and_keeps_partial_boundary_weight() {
        // 5 层（末层 3 帧），各抽 2 帧；分数 0..9，总体 43，截尾 5% → 两端各 2 帧权重。
        let rows: Vec<FrameScore> = (0..10u32)
            .map(|i| FrameScore {
                frame: (i / 2) * 10 + i % 2,
                value: f64::from(i),
                ..FrameScore::default()
            })
            .collect();
        let trimmed = summarize_scores(&rows, StatsMetric::Vmaf, 43, 10, 2, true, VmafPool::Mean)
            .expect("汇总成功");
        assert!(close(trimmed.score, 148.0 / 39.0));
        assert!(!trimmed.full);
    }

    #[test]
    fn finite_population_correction_and_two_se_for_two_layers() {
        let rows = vec![
            FrameScore {
                frame: 0,
                value: 80.0,
                ..FrameScore::default()
            },
            FrameScore {
                frame: 2,
                value: 82.0,
                ..FrameScore::default()
            },
            FrameScore {
                frame: 4,
                value: 90.0,
                ..FrameScore::default()
            },
            FrameScore {
                frame: 7,
                value: 92.0,
                ..FrameScore::default()
            },
        ];
        let estimate = summarize_scores(&rows, StatsMetric::Vmaf, 8, 4, 2, false, VmafPool::Mean)
            .expect("汇总成功");
        assert!(close(estimate.score, 86.0));
        let error = estimate.error.expect("应可估计 2SE");
        assert!(close(error, 1.0), "2SE={error}");
        assert!(!estimate.can_stop(1.0));
        assert!(estimate.can_stop(1.1));
        assert!(!estimate.full);
    }

    #[test]
    fn constant_samples_do_not_stop_until_census() {
        let rows: Vec<FrameScore> = (0..10u32)
            .map(|i| FrameScore {
                frame: (i / 2) * 10 + i % 2,
                value: 90.0,
                ..FrameScore::default()
            })
            .collect();
        let partial = summarize_scores(&rows, StatsMetric::Vmaf, 43, 10, 2, false, VmafPool::Mean)
            .expect("汇总成功");
        assert!(partial.error.is_none());
        assert!(!partial.can_stop(1.0));
        let full: Vec<FrameScore> = (0..10u32)
            .map(|i| FrameScore {
                frame: i,
                value: f64::from(i),
                ..FrameScore::default()
            })
            .collect();
        let census = summarize_scores(&full, StatsMetric::Vmaf, 10, 10, 0, false, VmafPool::Mean)
            .expect("汇总成功");
        assert!(census.full);
        assert!(census.can_stop(0.0));
        assert!(census.error.is_none());
        assert!(close(census.score, 4.5));
    }

    #[test]
    fn vmaf_pooling_min_and_harmonic_mean_behave_like_upstream() {
        let reversed: Vec<FrameScore> = (0..20u32)
            .map(|i| FrameScore {
                frame: i,
                value: f64::from(19 - i),
                ..FrameScore::default()
            })
            .collect();
        let minimum =
            summarize_scores(&reversed, StatsMetric::Vmaf, 20, 20, 0, true, VmafPool::Min)
                .expect("汇总成功");
        assert!(close(minimum.score, 1.0));
        let two = vec![
            FrameScore {
                frame: 0,
                value: 0.0,
                ..FrameScore::default()
            },
            FrameScore {
                frame: 1,
                value: 1.0,
                ..FrameScore::default()
            },
        ];
        let harmonic = summarize_scores(
            &two,
            StatsMetric::Vmaf,
            2,
            2,
            0,
            false,
            VmafPool::HarmonicMean,
        )
        .expect("汇总成功");
        assert!(close(harmonic.score, 1.0 / 3.0));
    }

    #[test]
    fn psnr_summarizes_in_mean_square_error_domain() {
        let rows: Vec<FrameScore> = (0..4u32)
            .map(|i| FrameScore {
                frame: i,
                value: 20.0 + 10.0 * f64::from(i),
                ..FrameScore::default()
            })
            .collect();
        let result = summarize_scores(&rows, StatsMetric::Psnr, 8, 8, 4, false, VmafPool::Mean)
            .expect("汇总成功");
        let expected = -10.0 * ((0.01f64 + 0.001 + 0.0001 + 0.00001) / 4.0).log10();
        assert!(close(result.score, expected), "{}", result.score);
    }

    #[test]
    fn xpsnr_linearizes_channels_and_keeps_joint_variance() {
        let rows: Vec<FrameScore> = (0..4u32)
            .map(|i| {
                let i = f64::from(i);
                FrameScore {
                    frame: i as u32,
                    value: 20.0 + 4.0 * i,
                    u: 18.0 + 2.0 * i,
                    v: 16.0 + 2.0 * i,
                    has_chroma: true,
                }
            })
            .collect();
        let result = summarize_scores(&rows, StatsMetric::Xpsnr, 8, 8, 4, false, VmafPool::Mean)
            .expect("汇总成功");
        assert!(
            close(result.score, 23.159_128_988_922_756),
            "score={}",
            result.score
        );
        let error = result.error.expect("应可估计 2SE");
        assert!(close(error, 2.945_628_515_676_185_4), "error={error}");
    }

    #[test]
    fn summarize_rejects_inconsistent_or_missing_data() {
        assert_eq!(
            summarize_scores(&[], StatsMetric::Vmaf, 10, 10, 0, false, VmafPool::Mean),
            Err(StatsError::FrameCount)
        );
        let rows = vec![FrameScore {
            frame: 0,
            value: f64::NAN,
            ..FrameScore::default()
        }];
        assert_eq!(
            summarize_scores(&rows, StatsMetric::Vmaf, 2, 2, 0, false, VmafPool::Mean),
            Err(StatsError::MissingData)
        );
        let rows = vec![
            FrameScore {
                frame: 0,
                value: 1.0,
                ..FrameScore::default()
            },
            FrameScore {
                frame: 1,
                value: 1.0,
                has_chroma: true,
                ..FrameScore::default()
            },
        ];
        assert_eq!(
            summarize_scores(&rows, StatsMetric::Vmaf, 2, 2, 0, false, VmafPool::Mean),
            Err(StatsError::MissingData)
        );
    }

    #[test]
    fn next_depth_experimental_formula_grows_toward_layer_width() {
        let plan = StratifiedFrameTable::new(StratifiedTableParams {
            count: 10_000,
            fps: 30.0,
            vmaf_goal: 0.1,
            seed: 7,
        });
        assert_eq!(plan.width, 10);
        // 无误差估计时翻倍。
        assert_eq!(plan.next_depth(2, None, 0.1), 4);
        assert_eq!(plan.next_depth(2, Some(0.0), 0.1), 4);
        // 误差远小于目标（此时本该已满足停止条件）：补样深度至少 +1。
        assert_eq!(plan.next_depth(2, Some(0.001), 0.1), 3);
        // 误差远大于目标：估算直接到层宽上限。
        assert_eq!(plan.next_depth(2, Some(100.0), 0.1), plan.width);
    }

    #[test]
    fn table_is_deterministic_per_seed_and_top_level_groups_layer_order() {
        let params = StratifiedTableParams {
            count: 1000,
            fps: 25.0,
            vmaf_goal: 0.1,
            seed: 1234,
        };
        let first = StratifiedFrameTable::new(params);
        let second = StratifiedFrameTable::new(params);
        assert_eq!(first, second);
        let other = StratifiedFrameTable::new(StratifiedTableParams {
            seed: 1235,
            ..params
        });
        assert_ne!(first.order, other.order);
        // 第一轮每层最多 2 帧；末层不足 2 帧时取完为止。
        let targets = first.new_targets(0, 2);
        let expected: usize = (0..1000u32)
            .step_by(first.width as usize)
            .map(|offset| (1000 - offset).min(2) as usize)
            .sum();
        assert_eq!(targets.len(), expected);
    }

    #[test]
    fn stratified_width_rounds_half_to_even_without_capping_at_count() {
        let width = |count: u32| {
            StratifiedFrameTable::new(StratifiedTableParams {
                count,
                fps: 30.0,
                vmaf_goal: 0.1,
                seed: 0,
            })
            .width
        };
        // sqrt(count) * 0.1：625 → 2.5、2025 → 4.5，中点取偶。
        assert_eq!(width(625), 2);
        assert_eq!(width(2025), 4);
        // 层宽不再截断到 count：单帧视频仍为 2。
        assert_eq!(width(1), 2);
        let single = StratifiedFrameTable::new(StratifiedTableParams {
            count: 1,
            fps: 30.0,
            vmaf_goal: 0.1,
            seed: 0,
        });
        assert_eq!(single.new_targets(0, 2), vec![0]);
    }

    #[test]
    fn compat_prng_next_sequence_matches_dotnet_for_seeded_random() {
        let expected: &[(i32, [i32; 6])] = &[
            (
                0,
                [
                    1_559_595_546,
                    1_755_192_844,
                    1_649_316_166,
                    1_198_642_031,
                    442_452_829,
                    1_200_195_957,
                ],
            ),
            (
                1,
                [
                    534_011_718,
                    237_820_880,
                    1_002_897_798,
                    1_657_007_234,
                    1_412_011_072,
                    929_393_559,
                ],
            ),
            (
                -1,
                [
                    534_011_718,
                    237_820_880,
                    1_002_897_798,
                    1_657_007_234,
                    1_412_011_072,
                    929_393_559,
                ],
            ),
            (
                42,
                [
                    1_434_747_710,
                    302_596_119,
                    269_548_474,
                    1_122_627_734,
                    361_709_742,
                    563_913_476,
                ],
            ),
            (
                i32::MAX,
                [
                    1_559_595_546,
                    1_755_192_844,
                    1_649_316_172,
                    1_198_642_031,
                    442_452_829,
                    1_200_195_955,
                ],
            ),
            (
                i32::MIN,
                [
                    1_559_595_546,
                    1_755_192_844,
                    1_649_316_172,
                    1_198_642_031,
                    442_452_829,
                    1_200_195_955,
                ],
            ),
        ];
        for (seed, values) in expected {
            let mut rng = CompatPrng::new(*seed);
            let actual: Vec<i32> = (0..6).map(|_| rng.next()).collect();
            assert_eq!(actual.as_slice(), &values[..], "seed={seed}");
        }
        // 种子超过 161803398 时初始化必须按 i32 未检查回绕（第 3 项与种子 0 不同）。
        let mut max = CompatPrng::new(i32::MAX);
        max.next();
        max.next();
        assert_eq!(max.next(), 1_649_316_172);
    }

    #[test]
    fn compat_prng_next_bounded_matches_dotnet_for_one_hundred() {
        let expected: &[(i32, [i32; 10])] = &[
            (0, [72, 81, 76, 55, 20, 55, 90, 44, 97, 27]),
            (42, [66, 14, 12, 52, 16, 26, 72, 51, 17, 76]),
            (i32::MIN, [72, 81, 76, 55, 20, 55, 90, 44, 97, 27]),
        ];
        for (seed, values) in expected {
            let mut rng = CompatPrng::new(*seed);
            let actual: Vec<i32> = (0..10).map(|_| rng.next_bounded(0, 100)).collect();
            assert_eq!(actual.as_slice(), &values[..], "seed={seed}");
        }
    }

    #[test]
    fn stratified_shuffle_matches_dotnet_random_for_seed_zero() {
        let plan = StratifiedFrameTable::new(StratifiedTableParams {
            count: 10,
            fps: 30.0,
            vmaf_goal: 0.1,
            seed: 0,
        });
        assert_eq!(plan.width, 2);
        assert_eq!(plan.order, vec![0, 1, 2, 3, 4, 5, 6, 7, 9, 8]);
        assert_eq!(plan.new_targets(0, 1), vec![0, 2, 4, 6, 9]);
        assert_eq!(plan.new_targets(0, 2), (0..10).collect::<Vec<_>>());
        // u32 种子按补码进入 PRNG：0x8000_0000 = i32::MIN，与 i32::MAX 的序列相同。
        let min_seed = StratifiedFrameTable::new(StratifiedTableParams {
            count: 10,
            fps: 30.0,
            vmaf_goal: 0.1,
            seed: 0x8000_0000,
        });
        let max_seed = StratifiedFrameTable::new(StratifiedTableParams {
            count: 10,
            fps: 30.0,
            vmaf_goal: 0.1,
            seed: 0x7fff_ffff,
        });
        assert_eq!(min_seed.order, max_seed.order);
    }

    #[test]
    fn tail_layer_weight_uses_layer_length_denominator() {
        let plan = StratifiedFrameTable::new(StratifiedTableParams {
            count: 1000,
            fps: 30.0,
            vmaf_goal: 0.1,
            seed: 42,
        });
        assert_eq!(plan.width, 3);
        let targets = plan.new_targets(0, 2);
        assert_eq!(targets.len(), 667);
        let rows: Vec<FrameScore> = targets
            .iter()
            .enumerate()
            .map(|(index, frame)| FrameScore {
                frame: *frame,
                value: 0.8 + 0.0001 * index as f64,
                ..FrameScore::default()
            })
            .collect();
        // 末层只有 1 帧：分母必须是 min(length, depth)=1，权重合计才等于 1000。
        let result = summarize_scores(&rows, StatsMetric::Vmaf, 1000, 3, 2, false, VmafPool::Mean)
            .expect("末层长度 1 时权重合计应为 1000");
        assert_eq!(
            &targets[..10],
            &[0, 1, 4, 5, 7, 8, 9, 10, 13, 14],
            "首轮目标应与 .NET Random(42) 洗牌一致"
        );
        assert_eq!(&targets[targets.len() - 5..], &[993, 994, 997, 998, 999]);
        assert!(!result.full);
        assert!(close(result.score, 0.833_283_35), "score={}", result.score);
        let error = result.error.expect("应可估计 2SE");
        assert!(close(error, 3.160_696_125_855_77e-6), "2SE={error}");
    }
}
