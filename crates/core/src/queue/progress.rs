//! ffmpeg 进度解析与展示公式（Task 21）。
//!
//! 逐条复刻 3FUI `编码进度_v6`（`功能/编码进度_v6.vb`）：
//! - 老式 stderr stats 行（`frame=... time=... size=... bitrate=... speed=...`）；
//! - `-progress` 风格的 `key=value` 键值行（`out_time_us` / `total_size` / `progress=end` …）；
//! - `Duration:` 兜底获取媒体总时长；
//! - 百分比 clamp、ETA 上下限、输出大小/预估大小、效率/质量/比特率的显示公式。
//!
//! 正则与公式原样对应 VB（见 `项目设计说明` §4），不要随意简化。
//! 面向 Task 23 引擎的用法：
//! 1. 每阶段创建新解析器并 `set_effective_total(calculate_effective_total(...))`；
//! 2. 读到的每行文本先 `parse_line`（进度），再用 [`is_progress_line`] 判断日志类别。

use std::sync::LazyLock;

use regex::Regex;

use crate::preset::enums::EditMethod;
use crate::preset::PresetV6;

/// `time=` / `Duration:` 的 `H:MM:SS(.fff)` 形式（VB `TimePattern` / `DurationPattern`）。
const TIME_CLOCK_PATTERN: &str = r"(?<value>\d+:[0-5]\d:[0-5]\d(?:\.\d+)?)";

/// `Duration:\s*(\d+:\d{2}:\d{2}(?:\.\d+)?)`（VB `DurationPattern`）。
static DURATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("Duration:\\s*{TIME_CLOCK_PATTERN}")).expect("Duration 正则必须有效")
});

/// `size=\s*(?<value>\d+)\s*(?<unit>[KMG]iB|kB)`（VB `SizePattern`，忽略大小写）。
static SIZE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)size=\s*(?<value>\d+)\s*(?<unit>[KMG]iB|kB)").expect("size 正则必须有效")
});

/// `time=\s*(?<value>\d+:\d{2}:\d{2}(?:\.\d+)?)`（VB `TimePattern`）。
static TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("time=\\s*{TIME_CLOCK_PATTERN}")).expect("time 正则必须有效")
});

/// `^(?<hours>\d+):(?<minutes>[0-5]\d):(?<seconds>[0-5]\d(?:\.\d+)?)$`（VB `ClockPattern`）。
static CLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?<hours>\d+):(?<minutes>[0-5]\d):(?<seconds>[0-5]\d(?:\.\d+)?)$")
        .expect("时钟正则必须有效")
});

/// `q=\s*(?<value>[\d.\-]+)`（VB `QPattern`）。
static Q_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"q=\s*(?<value>[\d.\-]+)").expect("q 正则必须有效"));

/// `bitrate=\s*(?<value>[\d.]+)\s*kbits/s`（VB `BitratePattern`）。
static BITRATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"bitrate=\s*(?<value>[\d.]+)\s*kbits/s").expect("bitrate 正则必须有效")
});

/// `speed=\s*(?<value>[\d.eE+\-]+)\s*x`（VB `SpeedPattern`）。
static SPEED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"speed=\s*(?<value>[\d.eE+-]+)\s*x").expect("speed 正则必须有效"));

/// 老式 stats 行识别（VB `FFmpeg状态进度输出正则`，原样）。
static STATS_PROGRESS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:frame|size)\s*=\s*\S+.*\b(?:time|bitrate|speed)\s*=")
        .expect("stats 进度正则必须有效")
});

/// `-progress` 键值行识别（VB `FFmpegProgress键值输出正则`，原样）。
static PROGRESS_KEY_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:frame|fps|stream_\d+_\d+_q|bitrate|total_size|out_time(?:_ms|_us)?|dup_frames|drop_frames|speed|progress)\s*=",
    )
    .expect("progress 键值正则必须有效")
});

/// 3FUI `TimeSpan.MaxValue.TotalSeconds`，用于格式化时防溢出。
const MAX_TIMESPAN_SECONDS: f64 = 922_337_203_685.477_5;

/// 3FUI `最低有效速度`：低于该值的 speed 不用于 ETA。
const MIN_VALID_SPEED: f64 = 0.01;

/// VB `TimeSpan.FromDays(30).TotalSeconds`：ETA 的固定下限上限。
const SECONDS_30_DAYS: f64 = 30.0 * 24.0 * 60.0 * 60.0;

/// 媒体总时长提示（来自 ffprobe / 预设 / `Duration:` 行）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum MediaDurationHint {
    /// 未知。
    #[default]
    Unknown,
    /// 已知总时长（秒，> 0 才有效）。
    Seconds(f64),
}

impl MediaDurationHint {
    /// 由 `Option<f64>` 构造（None/非正/非有限 → `Unknown`）。
    pub fn from_seconds(seconds: Option<f64>) -> Self {
        match seconds {
            Some(seconds) if seconds.is_finite() && seconds > 0.0 => Self::Seconds(seconds),
            _ => Self::Unknown,
        }
    }

    /// 取有效秒数。
    pub fn seconds(self) -> Option<f64> {
        match self {
            Self::Seconds(seconds) if seconds.is_finite() && seconds > 0.0 => Some(seconds),
            _ => None,
        }
    }
}

/// 剪辑方法（与 3FUI `剪辑方法` 枚举中影响总时长公式的语义对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipMethod {
    /// 未知：不调整总时长。
    #[default]
    Unknown,
    /// 掐头去尾：输出时长 = min(总时长, 出点) - min(总时长, 入点)。
    CutBothEnds,
    /// 剔除中间：输出时长 = 总时长 - (出点 - 入点)。
    RemoveMiddle,
    /// 其它剪辑方法（粗剪/精剪/Trim 滤镜等）：按 ffmpeg 输出侧公式（出点-入点 / 总时长-入点）。
    Other,
}

/// 预设中的剪辑区间信息（借用预设里的字符串，避免复制）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipInfo<'a> {
    /// 剪辑方法。
    pub method: ClipMethod,
    /// 入点文本（秒数或 `H:MM:SS`）。
    pub start: &'a str,
    /// 出点文本（秒数或 `H:MM:SS`）。
    pub end: &'a str,
}

impl<'a> ClipInfo<'a> {
    /// 直接构造。
    pub fn new(method: ClipMethod, start: &'a str, end: &'a str) -> Self {
        Self { method, start, end }
    }

    /// 由 3FUI 兼容预设构造（Task 23 引擎 / 参数总览使用）。
    pub fn from_preset(preset: &'a PresetV6) -> Self {
        let method = match preset.clip_method {
            EditMethod::UnknownMethod => ClipMethod::Unknown,
            EditMethod::CutBothEnds => ClipMethod::CutBothEnds,
            EditMethod::RemoveMiddle => ClipMethod::RemoveMiddle,
            _ => ClipMethod::Other,
        };
        Self {
            method,
            start: preset.clip_start.as_str(),
            end: preset.clip_end.as_str(),
        }
    }
}

/// 单个任务的进度状态（3FUI `编码进度_v6` 的字段映射）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Progress {
    /// 当前阶段显示名（如「编码」「二次编码 1/2」）。
    pub stage: String,
    /// 总时长（秒；按剪辑公式重算后的值）。
    pub total_seconds: f64,
    /// 当前已处理时长（秒）。
    pub current_seconds: f64,
    /// 百分比（0.0..=1.0）。
    pub percent: f64,
    /// 百分比文本（`F1%`，如 `42.5%`）。
    pub percent_text: String,
    /// 速度倍数（`speed=`）。
    pub speed: f64,
    /// 效率文本（≥100x 显示 `F0x`，否则 `F0%`）。
    pub speed_text: String,
    /// ETA 文本（`1h2m3s`，不可用时为空）。
    pub eta_text: String,
    /// 输出大小（KB）。
    pub size_kb: u64,
    /// 输出大小文本（如 `123 MB`）。
    pub size_text: String,
    /// 预估最终大小文本（仅在 0 < 百分比 < 1 时非空）。
    pub estimate_text: String,
    /// 质量文本（`q=`）。
    pub quality: String,
    /// 比特率数值（kbits/s）。
    pub bitrate: f64,
    /// 比特率文本（如 `1500 kbps` / `1.50 Mbps`）。
    pub bitrate_text: String,
    /// 是否收到过 `progress=end`。
    pub finished: bool,
}

impl Progress {
    /// 输出大小展示文本：有预估时 `当前 - 预估`，否则仅当前大小。
    pub fn size_display(&self) -> String {
        if self.estimate_text.is_empty() {
            self.size_text.clone()
        } else if self.size_text.is_empty() {
            self.estimate_text.clone()
        } else {
            format!("{} - {}", self.size_text, self.estimate_text)
        }
    }

    /// 重置为初始状态。
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// 解析器：逐行喂入 ffmpeg 输出并更新 [`Progress`]。
#[derive(Debug, Clone, Default)]
pub struct ProgressParser {
    progress: Progress,
    media_hint: MediaDurationHint,
    effective_total: Option<f64>,
}

impl ProgressParser {
    /// 新建解析器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 带媒体总时长提示新建（来自 ffprobe 或预设已知时长）。
    pub fn with_media_duration(seconds: Option<f64>) -> Self {
        Self {
            media_hint: MediaDurationHint::from_seconds(seconds),
            ..Self::default()
        }
    }

    /// 当前进度。
    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    /// 可变进度（引擎设置阶段名等）。
    pub fn progress_mut(&mut self) -> &mut Progress {
        &mut self.progress
    }

    /// 取出进度（阶段结束时）。
    pub fn into_progress(self) -> Progress {
        self.progress
    }

    /// 重置进度值（保留媒体时长提示与阶段总时长）。
    pub fn reset(&mut self) {
        let stage = std::mem::take(&mut self.progress.stage);
        self.progress = Progress::default();
        self.progress.stage = stage;
    }

    /// 设置媒体总时长提示（ffprobe 获取到时长后调用）。
    pub fn set_media_duration_hint(&mut self, hint: MediaDurationHint) {
        self.media_hint = hint;
        if self.progress.total_seconds <= 0.0 {
            if let Some(seconds) = hint.seconds() {
                self.progress.total_seconds = seconds;
            }
        }
    }

    /// 设置本阶段有效总时长（已按剪辑公式计算；Engine 每阶段调用）。
    ///
    /// 非正/非有限值视为未知（清零）。
    pub fn set_effective_total(&mut self, total_seconds: f64) {
        let total = if total_seconds.is_finite() && total_seconds > 0.0 {
            total_seconds
        } else {
            0.0
        };
        self.effective_total = if total > 0.0 { Some(total) } else { None };
        self.progress.total_seconds = total;
    }

    /// 解析一行 ffmpeg 输出；返回是否识别为有效进度信息（含 `Duration:` 行）。
    ///
    /// 自动兼容 `\r`/`\n` 结尾（ffmpeg 进度行以 `\r` 分隔），空行返回 `false`。
    pub fn parse_line(&mut self, line: &str) -> bool {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            return false;
        }

        self.apply_total_hint();

        // 1) `-progress` 键值优先（VB：命中后只更新百分比/大小文本并直接返回）。
        if self.parse_progress_key_value(line) {
            self.update_percent();
            self.update_size_text();
            return true;
        }

        let mut recognized = false;

        // 2) Duration 兜底总时长。
        if let Some(duration) = extract_duration_seconds(line) {
            recognized = true;
            if self.progress.total_seconds <= 0.0 {
                self.progress.total_seconds = duration;
            }
        }

        // 3) time= 当前时间。
        if let Some(captures) = TIME_RE.captures(line) {
            if let Some(value) = captures.name("value") {
                if let Some(seconds) = parse_time_seconds(value.as_str()) {
                    self.progress.current_seconds = seconds;
                    recognized = true;
                }
            }
        }

        self.update_percent();

        // 4) size=。
        if let Some(captures) = SIZE_RE.captures(line) {
            let value = captures
                .name("value")
                .and_then(|m| m.as_str().parse::<u64>().ok());
            let unit = captures.name("unit").map_or("kB", |m| m.as_str());
            if let Some(value) = value {
                self.progress.size_kb = convert_to_kb(value, unit);
                recognized = true;
            }
        }
        self.update_size_text();

        // 5) q= 质量。
        if let Some(captures) = Q_RE.captures(line) {
            if let Some(value) = captures.name("value") {
                self.progress.quality = format_quality(value.as_str());
                recognized = true;
            }
        }

        // 6) bitrate=。
        if let Some(captures) = BITRATE_RE.captures(line) {
            if let Some(value) = captures
                .name("value")
                .and_then(|m| m.as_str().parse::<f64>().ok())
            {
                self.set_bitrate(value);
                recognized = true;
            }
        }

        // 7) speed= + ETA。
        if let Some(captures) = SPEED_RE.captures(line) {
            if let Some(value) = captures
                .name("value")
                .and_then(|m| m.as_str().parse::<f64>().ok())
            {
                self.set_speed(value);
                recognized = true;
            }
        }

        recognized
    }

    /// 依据 `effective_total` / `media_hint` 补齐总时长。
    fn apply_total_hint(&mut self) {
        if self.progress.total_seconds > 0.0 {
            return;
        }
        if let Some(total) = self.effective_total {
            self.progress.total_seconds = total;
        } else if let Some(seconds) = self.media_hint.seconds() {
            self.progress.total_seconds = seconds;
        }
    }

    /// `-progress` 键值行（VB `解析Progress键值`）。
    fn parse_progress_key_value(&mut self, line: &str) -> bool {
        let Some(separator) = line.find('=') else {
            return false;
        };
        let key = line[..separator].trim();
        let value = line[separator + 1..].trim();
        match key {
            "out_time" => {
                if let Some(seconds) = parse_time_seconds(value) {
                    self.progress.current_seconds = seconds;
                }
                true
            }
            // 注意：ffmpeg 历史的 out_time_ms 字段同样是微秒（与 VB 原实现一致）。
            "out_time_us" | "out_time_ms" => {
                if let Ok(microseconds) = value.parse::<i64>() {
                    if (0..=i64::MAX / 10).contains(&microseconds) {
                        self.progress.current_seconds = microseconds as f64 / 1_000_000.0;
                    }
                }
                true
            }
            "total_size" => {
                if let Ok(bytes) = value.parse::<i64>() {
                    if bytes >= 0 {
                        self.progress.size_kb = (bytes / 1024) as u64;
                    }
                }
                true
            }
            "bitrate" => {
                if value == "N/A" {
                    self.progress.bitrate = 0.0;
                    self.progress.bitrate_text.clear();
                } else {
                    let number = value.replace("kbits/s", "");
                    if let Ok(kbps) = number.trim().parse::<f64>() {
                        self.set_bitrate(kbps);
                    }
                }
                true
            }
            "speed" => {
                let raw = value.trim_end_matches('x');
                match raw.parse::<f64>() {
                    Ok(speed) if speed.is_finite() && speed >= 0.0 => self.set_speed(speed),
                    _ => {
                        self.progress.speed = 0.0;
                        self.progress.speed_text.clear();
                        self.progress.eta_text.clear();
                    }
                }
                true
            }
            "progress" => {
                let finished = value == "end";
                if value == "continue" || finished {
                    self.progress.finished = finished;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// 设置比特率（kbits/s）。
    fn set_bitrate(&mut self, kbps: f64) {
        if kbps.is_finite() && kbps >= 0.0 {
            self.progress.bitrate = kbps;
            self.progress.bitrate_text = format_bitrate(kbps);
        }
    }

    /// 设置速度并更新效率/ETA（VB `格式化效率文本` + ETA 上下限规则）。
    fn set_speed(&mut self, speed: f64) {
        self.progress.speed = speed;
        self.progress.speed_text = format_efficiency(speed);
        self.progress.eta_text = calculate_eta_text(
            self.progress.total_seconds,
            self.progress.current_seconds,
            speed,
        );
    }

    /// 更新百分比与文本（VB `更新百分比`）。
    fn update_percent(&mut self) {
        if self.progress.total_seconds > 0.0 && self.progress.current_seconds > 0.0 {
            self.progress.percent =
                (self.progress.current_seconds / self.progress.total_seconds).clamp(0.0, 1.0);
            self.progress.percent_text = format!("{:.1}%", self.progress.percent * 100.0);
        } else {
            self.progress.percent = 0.0;
            self.progress.percent_text.clear();
        }
    }

    /// 更新输出大小与预估文本（VB `更新输出大小文本`）。
    fn update_size_text(&mut self) {
        if self.progress.size_kb == 0 {
            self.progress.size_text.clear();
            self.progress.estimate_text.clear();
            return;
        }
        self.progress.size_text = format_size(self.progress.size_kb);
        // 预估只在 0 < 百分比 < 1 时有意义（VB：百分比 <= 0 或 >= 1 直接退出）。
        if self.progress.percent <= 0.0 || self.progress.percent >= 1.0 {
            self.progress.estimate_text.clear();
            return;
        }
        let estimate_kb =
            (self.progress.size_kb as f64 / self.progress.percent).min(u64::MAX as f64) as u64;
        self.progress.estimate_text = format_estimate_size(estimate_kb);
    }
}

/// 从文本中提取 `Duration:` 媒体总时长（秒）。
pub fn extract_duration_seconds(line: &str) -> Option<f64> {
    let captures = DURATION_RE.captures(line)?;
    let value = captures.name("value")?.as_str();
    parse_time_seconds(value).filter(|seconds| *seconds > 0.0)
}

/// 是否为 ffmpeg 进度输出行（VB `是否进度输出`：stats 行或 `-progress` 键值行）。
pub fn is_progress_line(line: &str) -> bool {
    if line.trim().is_empty() {
        return false;
    }
    STATS_PROGRESS_RE.is_match(line) || PROGRESS_KEY_VALUE_RE.is_match(line)
}

/// 计算本阶段有效总时长（复刻 3FUI `计算当前总时长`）。
///
/// - `clip`：预设剪辑信息（`None` 表示无预设/未剪辑）；
/// - `media_duration_seconds`：ffprobe 得到的媒体总时长；
/// - `progress_total_seconds`：进度对象里已有的总时长（兜底）。
///
/// 返回值单位秒，非负；无法确定时返回 `0.0`。
pub fn calculate_effective_total(
    clip: Option<&ClipInfo<'_>>,
    media_duration_seconds: Option<f64>,
    progress_total_seconds: f64,
) -> f64 {
    let original = match media_duration_seconds {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => seconds,
        _ if progress_total_seconds.is_finite() && progress_total_seconds > 0.0 => {
            progress_total_seconds
        }
        _ => return 0.0,
    };

    let Some(clip) = clip else {
        return original;
    };
    if clip.method == ClipMethod::Unknown {
        return original;
    }

    let start_text = clip.start.trim();
    let end_text = clip.end.trim();
    if start_text.is_empty() && end_text.is_empty() {
        return original;
    }
    let start = parse_time_seconds(start_text).unwrap_or(0.0);
    let end = parse_time_seconds(end_text).unwrap_or(0.0);

    match clip.method {
        ClipMethod::Unknown => original,
        ClipMethod::CutBothEnds => {
            if original <= 0.0 {
                return original;
            }
            if !end_text.is_empty() {
                (original.min(end) - original.min(start)).max(0.0)
            } else if !start_text.is_empty() {
                (original - original.min(start)).max(0.0)
            } else {
                original
            }
        }
        ClipMethod::RemoveMiddle => {
            if original <= 0.0 {
                return original;
            }
            if !start_text.is_empty() && !end_text.is_empty() {
                (original - (end - start).max(0.0)).max(0.0)
            } else if !start_text.is_empty() {
                original.min(start.max(0.0))
            } else if !end_text.is_empty() {
                (original - end.max(0.0)).max(0.0)
            } else {
                original
            }
        }
        ClipMethod::Other => {
            if !end_text.is_empty() {
                (end - start).max(0.0)
            } else if !start_text.is_empty() && original > 0.0 {
                (original - start).max(0.0)
            } else {
                original
            }
        }
    }
}

/// 解析时间文本为秒（VB `转换时间`）：纯数字按「秒」解析，其次 `H:MM:SS(.fff)`。
///
/// 无效/负数/非有限返回 `None`。注意：不做 `MM:SS` 猜测，双方言要求写成 `0:MM:SS`。
pub fn parse_time_seconds(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<f64>() {
        if seconds.is_finite() && (0.0..MAX_TIMESPAN_SECONDS).contains(&seconds) {
            return Some(seconds);
        }
        return None;
    }
    let captures = CLOCK_RE.captures(trimmed)?;
    let hours: f64 = captures.name("hours")?.as_str().parse().ok()?;
    let minutes: f64 = captures.name("minutes")?.as_str().parse().ok()?;
    let seconds: f64 = captures.name("seconds")?.as_str().parse().ok()?;
    let total = hours * 3600.0 + minutes * 60.0 + seconds;
    if total.is_finite() && (0.0..MAX_TIMESPAN_SECONDS).contains(&total) {
        Some(total)
    } else {
        None
    }
}

/// 计算 ETA 文本（VB ETA 分支：`最大剩余 = max(30 天, 总时长*100)`）。
pub fn calculate_eta_text(total_seconds: f64, current_seconds: f64, speed: f64) -> String {
    if total_seconds <= 0.0 || current_seconds <= 0.0 {
        return String::new();
    }
    if !speed.is_finite() || speed < MIN_VALID_SPEED {
        return String::new();
    }
    let remain = ((total_seconds - current_seconds) / speed).max(0.0);
    let maximum_remain = SECONDS_30_DAYS.max(total_seconds * 100.0);
    if remain.is_finite() && remain <= maximum_remain {
        format_compact_time(remain)
    } else {
        String::new()
    }
}

/// 格式化紧凑时间：`1d2h3m4s`（VB `格式化秒`）。
pub fn format_compact_time(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return String::new();
    }
    let safe_value = seconds.min(MAX_TIMESPAN_SECONDS);
    let total_hours = (safe_value / 3600.0).floor();
    let days = (total_hours / 24.0).floor() as u64;
    let hours = (total_hours % 24.0) as u64;
    let minutes = ((safe_value - total_hours * 3600.0) / 60.0).floor() as u64;
    let secs = (safe_value - total_hours * 3600.0 - minutes as f64 * 60.0).floor() as u64;
    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 || hours > 0 || days > 0 {
        parts.push(format!("{minutes}m"));
    }
    parts.push(format!("{secs}s"));
    parts.join("")
}

/// 格式化输出大小（VB `格式化大小KB`：GB 保留 2 位、MB 0 位、KB 整数）。
pub fn format_size(size_kb: u64) -> String {
    if size_kb >= 1024 * 1024 {
        format!("{:.2} GB", size_kb as f64 / 1024.0 / 1024.0)
    } else if size_kb >= 1024 {
        format!("{:.0} MB", size_kb as f64 / 1024.0)
    } else {
        format!("{size_kb} KB")
    }
}

/// 格式化预估最终大小（VB `格式化预估大小KB`：GB 保留 1 位，与当前大小格式不同）。
pub fn format_estimate_size(size_kb: u64) -> String {
    if size_kb >= 1024 * 1024 {
        format!("{:.1} GB", size_kb as f64 / 1024.0 / 1024.0)
    } else if size_kb >= 1024 {
        format!("{:.0} MB", size_kb as f64 / 1024.0)
    } else {
        format!("{size_kb} KB")
    }
}

/// 格式化质量文本（VB `格式化质量文本`：0 与 -1 视为无质量参数）。
pub fn format_quality(value: &str) -> String {
    match value.trim().parse::<f64>() {
        Ok(quality) if quality == 0.0 || quality == -1.0 => String::new(),
        Ok(quality) => format!("{quality:.0}"),
        Err(_) => value.to_owned(),
    }
}

/// 格式化效率文本（VB `格式化效率文本`：speed*100 ≥ 10000 显示 `F0x`，否则 `F0%`）。
pub fn format_efficiency(speed: f64) -> String {
    if !speed.is_finite() || speed < 0.0 {
        return String::new();
    }
    if speed * 100.0 >= 10000.0 {
        format!("{speed:.0}x")
    } else {
        format!("{:.0}%", speed * 100.0)
    }
}

/// 格式化比特率（VB `格式化比特率文本`：≥10000 kbps 显示 Mbps 保留 2 位）。
pub fn format_bitrate(kbps: f64) -> String {
    if !kbps.is_finite() || kbps < 0.0 {
        return String::new();
    }
    if kbps >= 10000.0 {
        format!("{:.2} Mbps", kbps / 1000.0)
    } else {
        format!("{kbps:.0} kbps")
    }
}

/// `size=` 的大小单位换算为 KB（VB `转换到KB`）。
fn convert_to_kb(value: u64, unit: &str) -> u64 {
    let multiplier: u64 = match unit.to_lowercase().as_str() {
        "mib" => 1024,
        "gib" => 1024 * 1024,
        _ => 1,
    };
    value.saturating_mul(multiplier)
}
