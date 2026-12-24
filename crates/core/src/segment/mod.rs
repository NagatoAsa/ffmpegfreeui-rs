//! 分段编码与断点续编的纯逻辑（预设字段、冲突、布局、校验、检查点）。
//!
//! 本模块只做纯计算：不写日志、不读文件、不启动进程、不依赖 `command`/UI。
//! 命令生成由 `command::segment` 消费本模块，引擎运行时由 `queue` 接入。

#![allow(clippy::field_reassign_with_default)] // 测试里逐字段构造预设更直观

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::encoder::find_video_encoder;
use crate::preset::normalize::normalize;
use crate::preset::{
    EditMethod, FilterIdentifier, FilterStreamType, OutputFileParamUsage, PresetV6,
    QualityControlMode, VideoEncoderType,
};

/// 分段时长选项（分钟）：`关闭`、每 1/2/3/5/10/15/20/30/60 分钟。
pub const MINUTE_OPTIONS: [i32; 10] = [0, 1, 2, 3, 5, 10, 15, 20, 30, 60];

/// 输入要求选项（分钟）：0 = 任何长度，其余为原片最低时长。
pub const MIN_INPUT_OPTIONS: [i32; 5] = [0, 10, 20, 30, 60];

/// `.NET TimeSpan.MaxValue.TotalSeconds`（`i64::MAX` ticks，每 tick 100ns）。
pub const MAX_TIMESPAN_SECONDS: f64 = i64::MAX as f64 / 10_000_000.0;

/// 分段开关：`视频参数_分段分钟 != 0`。
pub fn enabled(preset: &PresetV6) -> bool {
    preset.video_segment_minutes != 0
}

// ---------------------------------------------------------------------------
// 冲突检查
// ---------------------------------------------------------------------------

/// 分段编码与其它预设设置的冲突。
///
/// 顺序与上游 `分段冲突` 一致：剪辑区间 → 选项非法 → 非标准单次 → 位置参数 →
/// 覆盖开关 → 自定义滤镜 → 视频编码器/流控制 → 帧率 → 排序系统滤镜。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentConflict {
    /// 1. 剪辑区间已设置。
    ClipRange,
    /// 2. 分段时长或输入要求不在合法选项内。
    InvalidOptions,
    /// 3. 帧服务器 / 二次编码 TPE / 特殊输出。
    NonStandardEncode,
    /// 4. 完全自己写或指定位置参数。
    PositionalArguments,
    /// 5. 质量/流参数中出现覆盖输入输出、时间轴或滤镜的开关（保留原大小写）。
    OverrideFlag(String),
    /// 6/9. 自定义滤镜（旧字段或排序系统条目）。
    CustomFilter,
    /// 7. 编码器为空/禁用/复制/图片，或视频流控制冲突。
    UnsupportedVideoEncoder,
    /// 8. 输出帧率或帧率模式非空。
    FixedFrameRate,
    /// 9. 排序系统中的滤镜不在分段白名单内（按标识符显示名）。
    UnsupportedFilter(String),
}

impl SegmentConflict {
    /// 用户可读的冲突原因与解决方向（不含总览 `警告：` 前缀）。
    pub fn message(&self) -> String {
        match self {
            Self::ClipRange => {
                "分段编码不能同时设置剪辑区间，请关闭分段编码或清空剪辑入点/出点。".to_owned()
            }
            Self::InvalidOptions => {
                "分段时长或输入要求无效，请重新选择分段时长和输入要求。".to_owned()
            }
            Self::NonStandardEncode => {
                "分段编码仅支持标准单次编码，不支持帧服务器、二次编码（TPE）或特殊输出（不附加输出/声明丢弃输出）。"
                    .to_owned()
            }
            Self::PositionalArguments => {
                "分段编码不支持完全自写命令或在指定位置插入参数，请使用质量控制或音视频流参数。"
                    .to_owned()
            }
            Self::OverrideFlag(flag) => format!(
                "分段参数不能覆盖输入输出、时间轴或滤镜：{flag}；请移除该参数。"
            ),
            Self::CustomFilter => {
                "分段编码暂不支持自定义滤镜，请使用内置滤镜。".to_owned()
            }
            Self::UnsupportedVideoEncoder => {
                "分段编码需要重编码第一路视频，不能复制流、禁用编码器、使用图片编码器、保留其他视频流或指定视频流。"
                    .to_owned()
            }
            Self::FixedFrameRate => {
                "分段编码需要保留原始帧率和时间轴，请清空输出帧率与帧率模式。".to_owned()
            }
            Self::UnsupportedFilter(name) => format!(
                "滤镜「{name}」不支持直接分段编码，请移除该滤镜或关闭分段编码。"
            ),
        }
    }
}

impl fmt::Display for SegmentConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

/// 分段参数黑名单（文本扫描，不解析引号/语义；大小写不敏感）。
const OVERRIDE_FLAGS: [&str; 35] = [
    "-i",
    "-ss",
    "-sseof",
    "-to",
    "-t",
    "-itsoffset",
    "-itsscale",
    "-copyts",
    "-r",
    "-fpsmax",
    "-fps_mode",
    "-vsync",
    "-frames",
    "-vframes",
    "-aframes",
    "-shortest",
    "-pass",
    "-passlogfile",
    "-map",
    "-filter",
    "-filter_complex",
    "-vf",
    "-af",
    "-lavfi",
    "-vn",
    "-an",
    "-c",
    "-codec",
    "-vcodec",
    "-acodec",
    "-f",
    "-enc_time_base",
    "-video_track_timescale",
    "-bsf",
    "-timestamp",
];

/// 覆盖开关提取正则：`(?:^|\s)(-[a-zA-Z0-9_]+)`；后随 `[:=\s]` 或行尾的校验在
/// [`flag_is_terminated`] 中完成（Rust `regex` 不支持 lookahead）。
static OVERRIDE_FLAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\s)(-[a-zA-Z0-9_]+)").expect("覆盖开关正则必须合法"));

/// 开关后必须紧跟 `:`、`=`、空白或文本结束（等价 VB 正则 lookahead `(?=[:=\s]|$)`）。
fn flag_is_terminated(text: &str, end: usize) -> bool {
    match text[end..].chars().next() {
        None => true,
        Some(next) => next == ':' || next == '=' || next.is_whitespace(),
    }
}

/// 滤镜白名单：视频可逐帧独立处理的内置滤镜（目标流必须为视频）。
fn filter_allowed(identifier: FilterIdentifier, target: FilterStreamType) -> bool {
    match identifier {
        FilterIdentifier::Crop
        | FilterIdentifier::Scale
        | FilterIdentifier::Sharpen
        | FilterIdentifier::Flip
        | FilterIdentifier::ColorConvert
        | FilterIdentifier::ColorAdjust
        | FilterIdentifier::PixelFormatPreconvert => target == FilterStreamType::Video,
        FilterIdentifier::AudioLoudnorm
        | FilterIdentifier::AudioFormatConvert
        | FilterIdentifier::AudioResample => target == FilterStreamType::Audio,
        _ => false,
    }
}

/// 检查分段编码冲突；`视频参数_分段分钟 == 0` 时直接通过。
///
/// 在私有副本上执行 `normalize`，绝不修改调用方预设（队列可能共享只读快照）。
/// 第 6 条自定义滤镜预检读取调用方原始字段（`normalize` 会把旧字段迁入排序系统），
/// 第 9 条遍历规范化后的排序系统；两条路径都拒绝。
pub fn conflict(preset: &PresetV6) -> Option<SegmentConflict> {
    if !enabled(preset) {
        return None;
    }

    let mut normalized = preset.clone();
    normalize(&mut normalized);
    let a = &normalized;

    // 1. 剪辑区间（向前解码秒不参与）。
    if a.clip_method != EditMethod::UnknownMethod
        || !a.clip_start.trim().is_empty()
        || !a.clip_end.trim().is_empty()
    {
        return Some(SegmentConflict::ClipRange);
    }

    // 2. 选项合法性（分钟已非 0）。
    if !MINUTE_OPTIONS.contains(&a.video_segment_minutes)
        || !MIN_INPUT_OPTIONS.contains(&a.video_segment_min_minutes)
    {
        return Some(SegmentConflict::InvalidOptions);
    }

    // 3. 仅标准单次编码（帧服务器/TPE/特殊输出）。
    if a.output_file_param_usage != OutputFileParamUsage::Normal
        || a.frameserver_use_avisynth
        || a.frameserver_use_vapoursynth
        || a.video_quality_control_mode == QualityControlMode::Tpe
    {
        return Some(SegmentConflict::NonStandardEncode);
    }

    // 4. 完全自己写或指定位置参数。
    if [
        &a.custom_full_command,
        &a.custom_leading_params,
        &a.custom_before_input_params,
        &a.custom_after_params,
        &a.custom_trailing_params,
    ]
    .iter()
    .any(|value| !value.trim().is_empty())
    {
        return Some(SegmentConflict::PositionalArguments);
    }

    // 5. 文本扫描覆盖输入输出/时间轴/滤镜的开关。
    for text in [
        &a.video_quality_advanced_params,
        &a.custom_video_params,
        &a.custom_audio_params,
    ] {
        for captures in OVERRIDE_FLAG_RE.captures_iter(text) {
            let Some(matched) = captures.get(1) else {
                continue;
            };
            if !flag_is_terminated(text, matched.end()) {
                continue;
            }
            let flag = matched.as_str();
            let lower = flag.to_ascii_lowercase();
            if OVERRIDE_FLAGS.contains(&lower.as_str()) {
                return Some(SegmentConflict::OverrideFlag(flag.to_owned()));
            }
        }
    }

    // 6. 自定义滤镜独立预检（原始字段；旧字段会被 normalize 迁入排序系统）。
    if !preset.custom_video_filters.trim().is_empty()
        || !preset.custom_audio_filters.trim().is_empty()
        || !preset.subtitle_custom_filter.trim().is_empty()
        || !a.subtitle_custom_filter.trim().is_empty()
    {
        return Some(SegmentConflict::CustomFilter);
    }

    // 7. 必须能重编码第一路视频。
    if a.video_encoder_codec.trim().is_empty() {
        return Some(SegmentConflict::UnsupportedVideoEncoder);
    }
    let encoder = find_video_encoder(&a.video_encoder_codec);
    let encoder_data = encoder.data();
    if encoder_data.is_disabled
        || encoder_data.is_copy
        || a.video_encoder_type == VideoEncoderType::Image
        || a.stream_keep_other_video
        || !a.stream_video_map.is_empty()
    {
        return Some(SegmentConflict::UnsupportedVideoEncoder);
    }

    // 8. 帧率/帧率模式必须为空（仅空白也算非空）。
    if !a.video_frame_rate.is_empty() || !a.video_frame_rate_mode.is_empty() {
        return Some(SegmentConflict::FixedFrameRate);
    }

    // 9. 排序系统：自定义滤镜拒绝；其余按标识符 + 目标流白名单放行。
    for item in &a.filter_order {
        if item.is_custom
            || item.filter_identifier == FilterIdentifier::CustomVideoFilter
            || item.filter_identifier == FilterIdentifier::CustomAudioFilter
        {
            return Some(SegmentConflict::CustomFilter);
        }
        if !filter_allowed(item.filter_identifier, item.target_stream_type) {
            return Some(SegmentConflict::UnsupportedFilter(
                item.filter_identifier.display_name().to_owned(),
            ));
        }
    }

    None
}

// ---------------------------------------------------------------------------
// 错误类型
// ---------------------------------------------------------------------------

/// 分段纯逻辑错误（中文原因由 `Display` 提供；引擎负责补步骤/日志上下文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentError {
    /// 扫描前置条件不满足（时长、帧率、从零起始）。
    ScanPrecondition,
    /// 第 `frame_index + 1` 帧偏离恒帧率时间轴。
    FrameDeviation {
        /// 0 起的帧序号（基于排序后的 PTS）。
        frame_index: usize,
    },
    /// 分段时长不在合法选项内。
    InvalidSegmentMinutes(i32),
    /// 帧率分子/分母无效。
    InvalidFrameRate,
    /// 某段不足一帧（`last <= first`）。
    SegmentTooShort,
    /// 分段时间轴不连续或帧数异常（`count/expected`）。
    TimelineMismatch {
        /// 通过唯一槽校验的帧数。
        count: u64,
        /// 期望帧数。
        expected: u64,
    },
    /// 分段编码头缺失或与已有编码头不一致。
    CodecHeader,
    /// 索引本身无效（如总帧/分母为 0）。
    InvalidIndex,
    /// 无法得到绝对路径（当前目录不可用）。
    InvalidPath,
}

impl fmt::Display for SegmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScanPrecondition => {
                formatter.write_str("分段编码需要时长、帧率已知且从零开始的视频。")
            }
            Self::FrameDeviation { frame_index } => write!(
                formatter,
                "第 {} 帧偏离恒帧率时间轴，已拒绝分段，请改用普通编码。",
                frame_index + 1
            ),
            Self::InvalidSegmentMinutes(minutes) => {
                write!(formatter, "分段时长 {minutes} 分钟无效，请重新选择。")
            }
            Self::InvalidFrameRate => formatter.write_str("分段索引帧率无效。"),
            Self::SegmentTooShort => formatter.write_str("分段时长不足一帧。"),
            Self::TimelineMismatch { count, expected } => write!(
                formatter,
                "分段时间轴不连续或帧数异常（{count}/{expected}），拒绝合并。"
            ),
            Self::CodecHeader => formatter.write_str("分段编码头缺失或不一致，拒绝合并。"),
            Self::InvalidIndex => formatter.write_str("分段索引无效。"),
            Self::InvalidPath => formatter.write_str("无法解析当前目录，不能得到绝对路径。"),
        }
    }
}

impl std::error::Error for SegmentError {}

// ---------------------------------------------------------------------------
// 最短输入判断
// ---------------------------------------------------------------------------

/// 输入是否短于最低分钟要求（`duration < min * 60`；`min=0` 恒 false）。
pub fn is_short_input(duration_secs: f64, min_minutes: i32) -> bool {
    if min_minutes <= 0 {
        return false;
    }
    duration_secs < f64::from(min_minutes) * 60.0
}

// ---------------------------------------------------------------------------
// 索引与可复用判定
// ---------------------------------------------------------------------------

/// 检查点索引（`index.json` 的语义结构；JSON 键为中文）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentIndex {
    /// 帧率分子（正整数）。
    #[serde(rename = "分子")]
    pub numerator: u32,
    /// 帧率分母（正整数）。
    #[serde(rename = "分母")]
    pub denominator: u32,
    /// 总帧数（正整数）。
    #[serde(rename = "总帧")]
    pub total_frames: u64,
    /// 媒体时长（秒，有限正数）。
    #[serde(rename = "时长")]
    pub duration_seconds: f64,
    /// 首次校验得到的 `extradata_hash=` 整行；无/缺失为 `None`。
    #[serde(rename = "编码头", default)]
    pub codec_header: Option<String>,
    /// 已正式落盘段的 SHA-256（大写十六进制，按段序号）；缺失/null 非法。
    #[serde(rename = "校验")]
    pub checksums: Vec<String>,
}

/// 索引是否可复用（全部条件）。
pub fn index_reusable(index: &SegmentIndex) -> bool {
    if index.total_frames == 0 || index.numerator == 0 || index.denominator == 0 {
        return false;
    }
    let duration = index.duration_seconds;
    if !duration.is_finite() || duration <= 0.0 || duration >= MAX_TIMESPAN_SECONDS {
        return false;
    }
    if index.checksums.len() as u64 > index.total_frames {
        return false;
    }
    if index.checksums.is_empty() {
        return true;
    }
    index
        .codec_header
        .as_deref()
        .is_some_and(|header| !header.trim().is_empty())
}

// ---------------------------------------------------------------------------
// 布局与清单
// ---------------------------------------------------------------------------

/// 分段跨度：绝对帧号区间 `[first_frame, last_frame)` 与对应秒数。
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentSpan {
    /// 段序号（0 起；文件名 `{index:D6}.mp4`）。
    pub index: usize,
    /// 首帧绝对帧号（含）。
    pub first_frame: u64,
    /// 末帧绝对帧号（不含）。
    pub last_frame: u64,
    /// 段起点秒 = `first * den / num`。
    pub begin_seconds: f64,
    /// 段终点秒 = `last * den / num`。
    pub end_seconds: f64,
    /// 输入 seek 秒 = `max(0, (first - 0.5) * den / num)`。
    pub seek_seconds: f64,
}

/// 计算绝对帧号的 ties-even 舍入（对应 VB `Math.Round` 默认的银行家舍入）。
fn round_ties_even(value: f64) -> f64 {
    value.round_ties_even()
}

/// 时间文本：固定 6 位小数、与区域设置无关（对应 VB `ToString("F6", InvariantCulture)`）。
pub fn format_f6(seconds: f64) -> String {
    format!("{seconds:.6}")
}

/// 保留 6 位小数的舍入（ties-even，对应 VB `Math.Round(x, 6)`）。
fn round_6(seconds: f64) -> f64 {
    (seconds * 1_000_000.0).round_ties_even() / 1_000_000.0
}

/// 按绝对帧号计算分段布局。
///
/// `minutes` 必须为 `MINUTE_OPTIONS` 中的正选项；帧率分子/分母必须为正；
/// 总帧必须大于 0。每段从绝对帧号 `round_ties_even((k+1) * framesPerPart)`
/// 计算，禁止把舍入后的段长累加。
pub fn layout(index: &SegmentIndex, minutes: i32) -> Result<Vec<SegmentSpan>, SegmentError> {
    if minutes == 0 || !MINUTE_OPTIONS.contains(&minutes) {
        return Err(SegmentError::InvalidSegmentMinutes(minutes));
    }
    if index.numerator == 0 || index.denominator == 0 {
        return Err(SegmentError::InvalidFrameRate);
    }
    if index.total_frames == 0 {
        return Err(SegmentError::InvalidIndex);
    }

    let numerator = f64::from(index.numerator);
    let denominator = f64::from(index.denominator);
    let frames_per_part = f64::from(minutes) * 60.0 * numerator / denominator;
    let total_frames = index.total_frames;

    let mut spans = Vec::new();
    let mut first_frame = 0u64;
    let mut index = 0usize;
    while first_frame < total_frames {
        let candidate = (index as f64 + 1.0) * frames_per_part;
        let rounded = round_ties_even(candidate);
        let last_frame = (total_frames as f64).min(rounded) as u64;
        if last_frame <= first_frame {
            return Err(SegmentError::SegmentTooShort);
        }
        let first_seconds = first_frame as f64 * denominator / numerator;
        let last_seconds = last_frame as f64 * denominator / numerator;
        let seek_seconds = ((first_frame as f64 - 0.5) * denominator / numerator).max(0.0);
        spans.push(SegmentSpan {
            index,
            first_frame,
            last_frame,
            begin_seconds: first_seconds,
            end_seconds: last_seconds,
            seek_seconds,
        });
        first_frame = last_frame;
        index += 1;
    }
    Ok(spans)
}

/// 生成 `video.ffconcat` 文本（UTF-8 无 BOM；固定使用 `\n` 换行）。
///
/// 每段 `file {index:06}.mp4` + `duration`（先分别 round 到 6 位再相减，F6 文本）。
pub fn manifest_text(index: &SegmentIndex, spans: &[SegmentSpan]) -> String {
    let _ = index;
    let mut text = String::from("ffconcat version 1.0\n");
    for span in spans {
        text.push_str(&format!("file {:06}.mp4\n", span.index));
        let duration = round_6(span.end_seconds) - round_6(span.begin_seconds);
        text.push_str(&format!("duration {}\n", format_f6(duration)));
    }
    text
}

// ---------------------------------------------------------------------------
// 扫描解析
// ---------------------------------------------------------------------------

/// 原片扫描（ffprobe stdout）流式累加器。
#[derive(Debug, Default)]
pub struct ScanAccumulator {
    pts: Vec<f64>,
    fields: BTreeMap<String, String>,
}

impl ScanAccumulator {
    /// 新建空累加器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 送入一行 ffprobe stdout。
    pub fn feed(&mut self, line: &str) {
        let Some((key, value)) = line.split_once('=') else {
            return;
        };
        let value = value.trim();
        if key == "pts_time" {
            let parsed = value.parse::<f64>().unwrap_or(f64::NAN);
            self.pts.push(parsed);
        } else {
            self.fields.insert(key.to_owned(), value.to_owned());
        }
    }

    /// 校验时长/帧率/零起始与恒帧率时间轴，产出空索引（编码头/校验为空）。
    pub fn finish(self) -> Result<SegmentIndex, SegmentError> {
        let rate = self
            .fields
            .get("r_frame_rate")
            .map(String::as_str)
            .unwrap_or("");
        let mut rate_parts = rate.split('/');
        let numerator = rate_parts
            .next()
            .and_then(|part| part.trim().parse::<i32>().ok());
        let denominator = rate_parts
            .next()
            .and_then(|part| part.trim().parse::<i32>().ok());
        if rate_parts.next().is_some() {
            return Err(SegmentError::ScanPrecondition);
        }
        let (Some(numerator), Some(denominator)) = (numerator, denominator) else {
            return Err(SegmentError::ScanPrecondition);
        };
        if numerator <= 0 || denominator <= 0 {
            return Err(SegmentError::ScanPrecondition);
        }

        let duration = self
            .fields
            .get("duration")
            .and_then(|value| value.trim().parse::<f64>().ok());
        let Some(duration_seconds) = duration else {
            return Err(SegmentError::ScanPrecondition);
        };
        if !duration_seconds.is_finite()
            || duration_seconds <= 0.0
            || duration_seconds >= MAX_TIMESPAN_SECONDS
        {
            return Err(SegmentError::ScanPrecondition);
        }

        let start = self
            .fields
            .get("start_time")
            .and_then(|value| value.trim().parse::<f64>().ok());
        if !matches!(start, Some(value) if value == 0.0) {
            return Err(SegmentError::ScanPrecondition);
        }

        let total_frames = self.pts.len() as u64;
        if total_frames == 0 {
            return Err(SegmentError::ScanPrecondition);
        }

        let numerator_u32 = numerator as u32;
        let denominator_u32 = denominator as u32;
        let numerator_f = f64::from(numerator_u32);
        let denominator_f = f64::from(denominator_u32);
        let tolerance = 0.001_001_f64.min(denominator_f / numerator_f / 8.0);

        let mut pts = self.pts;
        // 与 .NET `List(Of Double).Sort()` 一致：NaN 排在最前，其余升序。
        pts.sort_by(|left, right| match (left.is_nan(), right.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.partial_cmp(right).unwrap_or(Ordering::Equal),
        });
        for (frame_index, &pts_time) in pts.iter().enumerate() {
            let expected = frame_index as f64 * denominator_f / numerator_f;
            if !pts_time.is_finite() || (pts_time - expected).abs() > tolerance {
                return Err(SegmentError::FrameDeviation { frame_index });
            }
        }

        Ok(SegmentIndex {
            numerator: numerator_u32,
            denominator: denominator_u32,
            total_frames,
            duration_seconds,
            codec_header: None,
            checksums: Vec::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// 分段结构校验
// ---------------------------------------------------------------------------

/// 分段校验（ffprobe stdout）流式累加器。
#[derive(Debug, Default)]
pub struct ValidateAccumulator {
    ticks: Vec<Option<i64>>,
    time_base: String,
    codec_header: String,
}

impl ValidateAccumulator {
    /// 新建空累加器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 送入一行校验 ffprobe stdout。
    pub fn feed(&mut self, line: &str) {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("pts=") {
            self.ticks.push(rest.trim().parse::<i64>().ok());
        } else if line.starts_with("extradata_hash=") {
            self.codec_header = line.to_owned();
        } else if line.starts_with("time_base=") {
            self.time_base = line.to_owned();
        }
    }

    /// 校验 `frames` 个帧槽、时基与编码头；成功后返回编码头整行。
    pub fn finish(self, frames: u64, index: &SegmentIndex) -> Result<String, SegmentError> {
        if index.denominator == 0 {
            return Err(SegmentError::InvalidIndex);
        }
        let denominator = u64::from(index.denominator);
        let mut seen = HashSet::new();
        let mut bad = false;
        for tick in self.ticks {
            let Some(tick) = tick else {
                bad = true;
                continue;
            };
            if tick < 0 {
                bad = true;
                continue;
            }
            let tick = tick as u64;
            if !tick.is_multiple_of(denominator) {
                bad = true;
                continue;
            }
            let slot = tick / denominator;
            if slot >= frames {
                bad = true;
                continue;
            }
            if !seen.insert(slot) {
                bad = true;
            }
        }
        let count = seen.len() as u64;
        let expected_time_base = format!("time_base=1/{}", index.numerator);
        if bad || count != frames || self.time_base != expected_time_base {
            return Err(SegmentError::TimelineMismatch {
                count,
                expected: frames,
            });
        }
        if self.codec_header.is_empty()
            || matches!(
                index.codec_header.as_deref(),
                Some(existing) if existing != self.codec_header
            )
        {
            return Err(SegmentError::CodecHeader);
        }
        Ok(self.codec_header)
    }
}

// ---------------------------------------------------------------------------
// 检查点键 / 目录 / 路径
// ---------------------------------------------------------------------------

/// 检查点键输入快照（全部由调用方采集；纯函数便于稳定测试）。
#[derive(Debug, Clone, Copy)]
pub struct CheckpointKeyInputs<'a> {
    /// 键序列化版本（固定为 1；格式变化时递增）。
    pub version: u32,
    /// 任务 ID（队列重载与重置保留）。
    pub task_id: &'a str,
    /// 输入文件绝对路径（GetFullPath 语义）。
    pub input_path: &'a str,
    /// 输入文件长度（字节）。
    pub input_size: u64,
    /// 输入文件最后修改时间（UTC，Unix 纪元起纳秒）。
    pub input_mtime_utc_ns: i128,
    /// 预设（内部规范化副本，排除 extra/运行时字段与滤镜实例 ID）。
    pub preset: &'a PresetV6,
    /// FFmpeg 实际路径。
    pub ffmpeg_path: &'a str,
    /// FFmpeg 文件最后修改时间（UTC，Unix 纪元起纳秒）。
    pub ffmpeg_mtime_utc_ns: i128,
}

/// 键序列化域分隔（避免与其它哈希用途混用）。
const CHECKPOINT_KEY_DOMAIN: &[u8] = b"ffmpegfreeui-rs/segment/checkpoint-key/v1\0";

fn update_length_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// 计算检查点键（SHA-256）。
///
/// 包含：版本、任务 ID、输入路径/大小/mtime、规范化持久化预设快照（清空滤镜
/// `实例ID`、清除 `extra` 与运行时字段，键序/枚举表示确定）、FFmpeg 路径/mtime。
/// 不含：输出文件名、ffprobe、进度/步骤、未知 `extra` 字段。
pub fn checkpoint_key(inputs: &CheckpointKeyInputs<'_>) -> [u8; 32] {
    let mut snapshot = inputs.preset.clone();
    normalize(&mut snapshot);
    for item in &mut snapshot.filter_order {
        item.instance_id.clear();
    }
    snapshot.extra.clear();
    let preset_bytes = serde_json::to_vec(&snapshot).expect("PresetV6 序列化不应失败");

    let mut hasher = Sha256::new();
    hasher.update(CHECKPOINT_KEY_DOMAIN);
    hasher.update(inputs.version.to_le_bytes());
    update_length_prefixed(&mut hasher, inputs.task_id.as_bytes());
    update_length_prefixed(&mut hasher, inputs.input_path.as_bytes());
    hasher.update(inputs.input_size.to_le_bytes());
    hasher.update(inputs.input_mtime_utc_ns.to_le_bytes());
    update_length_prefixed(&mut hasher, &preset_bytes);
    update_length_prefixed(&mut hasher, inputs.ffmpeg_path.as_bytes());
    hasher.update(inputs.ffmpeg_mtime_utc_ns.to_le_bytes());

    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// 检查点目录：`<输出文件绝对路径父目录>/.3fui-<key 前 32 个大写十六进制字符>`。
pub fn checkpoint_dir(output_abs: &Path, key: &[u8; 32]) -> PathBuf {
    let mut name = String::with_capacity(6 + 32);
    name.push_str(".3fui-");
    for byte in &key[..16] {
        name.push_str(&format!("{byte:02X}"));
    }
    let parent = output_abs.parent().unwrap_or_else(|| Path::new(""));
    parent.join(name)
}

/// 词法绝对路径（`Path.GetFullPath` 等价：不读取文件系统、不解析 symlink）。
///
/// 相对路径基于当前目录；消去 `.` 并以栈方式处理 `..`（越过根时保持在根）。
pub fn path_abs_lexical(path: &Path) -> Result<PathBuf, SegmentError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| SegmentError::InvalidPath)?
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if out.file_name().is_some() {
                    out.pop();
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
