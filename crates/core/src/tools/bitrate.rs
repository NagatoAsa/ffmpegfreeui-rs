//! 比特率可视化：聚合 ffprobe 包数据为每秒/每帧/每关键帧码率点。
//!
//! 对照 3FUI `比特率可视化数据核心.vb`：
//! - 包命令：`ffprobe -v error -show_packets -show_entries packet=stream_index,
//!   pts_time,dts_time,duration_time,size,flags -of compact=p=0:nk=0 <file>`；
//! - 时间戳 `pts_time` 优先、回退 `dts_time`；`flags` 含 `K` 为关键帧；
//! - 每秒：`floor(pts - origin + 1e-7)` 分桶、补齐空秒、跨度 > 1e7 秒报错；
//! - 每帧：按精确 `pts_time` 分组；图表 x = 帧序号，y = 区间总码量（kbit）；
//! - 每关键帧：各流 GOP 独立划分后按开始时间合并；
//! - **音频只在「每秒」且查看类型不是「仅视频」时参与**；`仅音频 + 非每秒` 被拦截；
//! - 最低/最高码率取**全部每秒桶**（非降采样后的点），播放时长未被秒桶覆盖时最低补 0；
//! - 3FUI 全量缓存包；本实现边解析边聚合，不引入 3FUI 没有的点数降采样选项。

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::probe::{MediaInfo, PacketInfo, parse_packets_compact};

use super::{ToolCommand, ToolError, ToolProgram};

/// 超过该时间跨度视为异常数据（对应 3FUI 1e7 秒上限）。
pub const MAX_SPAN_SECONDS: f64 = 1e7;

/// 单文件采样点数上限（超过时显式失败，不静默截断；与 service/Web 共享的能力边界）。
pub const MAX_POINTS_PER_FILE: usize = 600_000;

/// 单次运行的采样点数上限；core 只定义常量，运行级预算由 service 判定。
pub const MAX_POINTS_PER_RUN: usize = 1_200_000;

/// 时间戳分桶精度（1 µs，用于"每帧"精确合并同一时间戳）。
const PACKET_TIME_SCALE: f64 = 1_000_000.0;

/// 聚合精度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitratePrecision {
    /// 每秒一个点。
    PerSecond,
    /// 每帧一个点。
    PerFrame,
    /// 每个视频关键帧一个点。
    PerKeyframe,
}

impl BitratePrecision {
    /// 中文名（UI 展示）。
    pub fn label(self) -> &'static str {
        match self {
            Self::PerSecond => "每秒",
            Self::PerFrame => "每帧",
            Self::PerKeyframe => "每关键帧",
        }
    }
}

/// 查看类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateView {
    /// 视频和音频。
    Both,
    /// 仅视频。
    VideoOnly,
    /// 仅音频（只能配合"每秒"精度）。
    AudioOnly,
}

impl BitrateView {
    /// 中文名（UI 展示）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Both => "视频和音频",
            Self::VideoOnly => "仅视频",
            Self::AudioOnly => "仅音频",
        }
    }
}

/// 一个码率采样点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BitratePoint {
    /// 时间轴位置（秒）。
    pub time: f64,
    /// 码率（kbit/s；每秒桶按实际桶时长折算）。
    pub kbps: f64,
    /// 本桶总码量（kbit）。
    pub kilobits: f64,
    /// 本桶时长（秒，每秒=1 或末段不足 1；每帧=1/fps；每关键帧=GOP 时长）。
    pub duration: f64,
    /// 本桶视频帧数。
    pub video_frames: u64,
    /// 本桶音频包数。
    pub audio_packets: u64,
    /// 本桶关键帧数。
    pub keyframes: u64,
}

/// 一次比特率分析结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BitrateAnalysis {
    /// 采样点（按时间升序）。
    pub points: Vec<BitratePoint>,
    /// 平均码率（kbit/s，参与包总码量 / 总时长）。
    pub avg_kbps: f64,
    /// 最低码率（kbit/s，来自全部每秒桶；覆盖不足时补 0）。
    pub min_kbps: f64,
    /// 最高码率（kbit/s，来自全部每秒桶）。
    pub max_kbps: f64,
    /// 分析用的总时长（秒）。
    pub duration: f64,
    /// 媒体是否包含视频流（用于 UI 视图选项）。
    pub has_video: bool,
    /// 媒体是否包含音频流。
    pub has_audio: bool,
}

impl BitrateAnalysis {
    /// 是否没有任何采样点。
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// 单个时间桶的累计值。
#[derive(Debug, Clone, Default)]
struct Bucket {
    time: f64,
    duration: f64,
    kilobits: f64,
    video_frames: u64,
    audio_packets: u64,
    keyframes: u64,
}

impl Bucket {
    fn into_point(self) -> BitratePoint {
        let kbps = if self.duration > 0.0 {
            self.kilobits / self.duration
        } else {
            self.kilobits
        };
        BitratePoint {
            time: self.time,
            kbps: if kbps.is_finite() { kbps } else { 0.0 },
            kilobits: self.kilobits,
            duration: self.duration,
            video_frames: self.video_frames,
            audio_packets: self.audio_packets,
            keyframes: self.keyframes,
        }
    }

    fn rate(&self) -> Option<f64> {
        (self.duration > 0.0 && self.kilobits.is_finite())
            .then_some(self.kilobits / self.duration)
            .filter(|rate| rate.is_finite())
    }
}

/// 每关键帧精度只保留的精简包样本（时间戳/大小/流索引/关键帧），不持有完整
/// [`PacketInfo`]（其字符串字段与原始输出内存由 service 的包输出字节上限约束）。
#[derive(Debug, Clone, Copy)]
struct PacketSample {
    timestamp: f64,
    size: u64,
    stream_index: i32,
    is_keyframe: bool,
}

/// 比特率流式累加器。
///
/// - `PerSecond` / `PerFrame` 真正增量聚合（不保留全量包）；`PerKeyframe` 只保留精简包
///   样本，在 [`finish`](Self::finish) 复用现有 GOP 划分算法。
/// - 全部公开分析入口（[`analyze_selected`]、[`analyze_packets`]、[`analyze`]）都经由本类型，
///   保证过滤、origin、min/max、空秒补齐、末秒时长等语义只有一份实现。
/// - `max_points` 为单文件点数上限；超过时在累加期间返回
///   [`ToolError::BitratePointLimitExceeded`]（`PerKeyframe` 在 finish 判定），不静默截断。
/// - 点数限制只约束输出点数：所有精度都维护每秒桶（仅用于 min/max/覆盖率），
///   `PerFrame` 的每秒桶键数不超过帧桶键数，`PerKeyframe` 的样本缓冲由调用方的
///   包输出字节上限约束。
pub struct BitrateAccumulator {
    precision: BitratePrecision,
    max_points: usize,
    video_streams: Vec<i32>,
    audio_streams: Vec<i32>,
    media_duration: f64,
    video_fps: f64,
    has_video: bool,
    has_audio: bool,
    origin: Option<f64>,
    participating: bool,
    end_time: f64,
    total_kilobits: f64,
    second_buckets: BTreeMap<i64, Bucket>,
    frame_buckets: BTreeMap<i64, Bucket>,
    keyframe_samples: Vec<PacketSample>,
}

impl BitrateAccumulator {
    /// 构造累加器：执行与旧实现相同的合法性校验并确定流集合/媒体回退值。
    ///
    /// `selected` 为参与分析的全局流索引（空 = 使用全部视频/音频流）。
    /// `max_points` 为单文件点数上限（通常传 [`MAX_POINTS_PER_FILE`]）。
    pub fn new(
        media: &MediaInfo,
        precision: BitratePrecision,
        view: BitrateView,
        selected: &[i32],
        max_points: usize,
    ) -> Result<Self, ToolError> {
        if precision != BitratePrecision::PerSecond && view == BitrateView::AudioOnly {
            return Err(ToolError::InvalidArgument(
                "仅音频不支持「每帧/每关键帧」精度，请改用「每秒」".to_string(),
            ));
        }
        let (video_streams, audio_streams) = effective_streams(media, precision, view, selected);
        if video_streams.is_empty() && audio_streams.is_empty() {
            return Err(ToolError::InvalidArgument(format!(
                "没有可分析的{}流",
                view.label()
            )));
        }
        let origin = media_origin(media, &video_streams, &audio_streams);
        Ok(Self {
            precision,
            max_points,
            video_streams,
            audio_streams,
            media_duration: media.duration_seconds().unwrap_or(0.0),
            video_fps: media
                .primary_video()
                .and_then(|stream| stream.frame_rate())
                .unwrap_or(0.0),
            has_video: media.video_streams().next().is_some(),
            has_audio: media.audio_streams().next().is_some(),
            origin,
            participating: false,
            end_time: f64::MIN,
            total_kilobits: 0.0,
            second_buckets: BTreeMap::new(),
            frame_buckets: BTreeMap::new(),
            keyframe_samples: Vec::new(),
        })
    }

    /// 推入一个包。无时间戳或不属于有效参与流的包会被忽略（与旧实现一致）。
    /// 点数超限或时间跨度过大时返回显式错误；错误发生在修改本次状态之前，失败后累加器状态不变。
    ///
    /// 错误优先级：同一次 push 同时触发 `MAX_SPAN_SECONDS` 与点数上限时返回跨度错误
    /// （与旧实现先校验跨度、后构建点的顺序一致）。但若点数上限在更早的 push 命中，
    /// 会立即返回而不继续读取后续包——这是流式点上限的有界语义（无法在读完整文件后才
    /// 发现更晚的跨度错误）；旧实现在读完全部包后总是先报跨度。
    pub fn push(&mut self, packet: PacketInfo) -> Result<(), ToolError> {
        let Some(timestamp) = packet.timestamp() else {
            return Ok(());
        };
        let is_video = self.video_streams.contains(&packet.stream_index);
        let is_audio = self.audio_streams.contains(&packet.stream_index);
        if !is_video && !is_audio {
            return Ok(());
        }
        let origin = self.origin.unwrap_or(timestamp);
        let bucket_index = (timestamp - origin + 1e-7).floor().max(0.0) as i64;
        let frame_key = (timestamp * PACKET_TIME_SCALE).round() as i64;
        let end_time = self
            .end_time
            .max(timestamp + packet.duration_time.unwrap_or(0.0));
        let span = end_time - origin;
        // 同一次 push 同时触发跨度与点数上限时优先跨度（旧实现同样在构建点前校验 span）。
        if span > MAX_SPAN_SECONDS {
            return Err(span_error(span));
        }

        match self.precision {
            BitratePrecision::PerSecond => {
                let needed = (bucket_index as u64).saturating_add(1);
                if needed > self.max_points as u64 {
                    return Err(point_limit_error(self.max_points, needed));
                }
            }
            BitratePrecision::PerFrame => {
                if !self.frame_buckets.contains_key(&frame_key) {
                    let needed = (self.frame_buckets.len() as u64).saturating_add(1);
                    if needed > self.max_points as u64 {
                        return Err(point_limit_error(self.max_points, needed));
                    }
                }
            }
            BitratePrecision::PerKeyframe => {}
        }

        if self.origin.is_none() {
            self.origin = Some(timestamp);
        }
        self.participating = true;
        self.end_time = end_time;
        let kilobits = packet.size as f64 * 8.0 / 1000.0;
        self.total_kilobits += kilobits;
        let is_keyframe = packet.is_keyframe();

        let second = self
            .second_buckets
            .entry(bucket_index)
            .or_insert_with(|| Bucket {
                time: origin + bucket_index as f64,
                duration: 0.0,
                ..Bucket::default()
            });
        accumulate_bucket(second, kilobits, is_video, is_audio, is_keyframe);

        match self.precision {
            BitratePrecision::PerSecond => {}
            BitratePrecision::PerFrame => {
                let frame_duration = if self.video_fps > 0.0 {
                    1.0 / self.video_fps
                } else {
                    0.0
                };
                let frame = self
                    .frame_buckets
                    .entry(frame_key)
                    .or_insert_with(|| Bucket {
                        time: frame_key as f64 / PACKET_TIME_SCALE,
                        duration: frame_duration,
                        ..Bucket::default()
                    });
                accumulate_bucket(frame, kilobits, is_video, is_audio, is_keyframe);
            }
            BitratePrecision::PerKeyframe => {
                self.keyframe_samples.push(PacketSample {
                    timestamp,
                    size: packet.size,
                    stream_index: packet.stream_index,
                    is_keyframe,
                });
            }
        }
        Ok(())
    }

    /// 结束累加并重建与旧实现逐字段等价的 [`BitrateAnalysis`]。
    ///
    /// `PerSecond` 在此补齐空秒、按最终 `end_time` 修正末秒/各秒桶时长；`PerKeyframe` 在此
    /// 判关键帧点数上限并走 GOP 划分。`MAX_SPAN_SECONDS` 与空输入回退语义保持不变。
    pub fn finish(self) -> Result<BitrateAnalysis, ToolError> {
        if !self.participating {
            return Ok(empty_analysis(
                self.media_duration,
                self.has_video,
                self.has_audio,
            ));
        }
        let origin = self.origin.unwrap_or(0.0);
        let span = self.end_time - origin;
        if span > MAX_SPAN_SECONDS {
            return Err(span_error(span));
        }
        let duration = if span > 0.0 {
            span
        } else {
            self.media_duration
        };
        let mut second_buckets = self.second_buckets;
        for (index, bucket) in &mut second_buckets {
            let start = origin + *index as f64;
            bucket.duration = (self.end_time.min(start + 1.0) - start).max(0.0);
        }
        let points = match self.precision {
            BitratePrecision::PerSecond => {
                let Some(max_bucket) = second_buckets.keys().next_back().copied() else {
                    return Ok(empty_analysis(duration, self.has_video, self.has_audio));
                };
                (0..=max_bucket)
                    .map(|index| {
                        second_buckets
                            .get(&index)
                            .cloned()
                            .unwrap_or_else(|| Bucket {
                                time: origin + index as f64,
                                duration: 1.0,
                                ..Bucket::default()
                            })
                            .into_point()
                    })
                    .collect()
            }
            BitratePrecision::PerFrame => self
                .frame_buckets
                .into_values()
                .map(Bucket::into_point)
                .collect(),
            BitratePrecision::PerKeyframe => {
                let starts = keyframe_starts(&self.keyframe_samples, &self.video_streams, origin);
                if starts.len() as u64 > self.max_points as u64 {
                    return Err(point_limit_error(self.max_points, starts.len() as u64));
                }
                aggregate_per_keyframe(
                    &self.keyframe_samples,
                    &starts,
                    &self.video_streams,
                    &self.audio_streams,
                    self.end_time,
                )
                .into_iter()
                .map(Bucket::into_point)
                .collect()
            }
        };

        let avg_kbps = if duration > 0.0 {
            self.total_kilobits / duration
        } else {
            0.0
        };
        let mut min_kbps = f64::INFINITY;
        let mut max_kbps = f64::NEG_INFINITY;
        for bucket in second_buckets.values() {
            if let Some(rate) = bucket.rate() {
                min_kbps = min_kbps.min(rate);
                max_kbps = max_kbps.max(rate);
            }
        }
        let covered_seconds = second_buckets.keys().filter(|index| **index >= 0).count();
        if covered_seconds < duration.ceil().max(0.0) as usize {
            min_kbps = 0.0;
        }
        Ok(BitrateAnalysis {
            points,
            avg_kbps: finite_or_zero(avg_kbps),
            min_kbps: if min_kbps.is_finite() { min_kbps } else { 0.0 },
            max_kbps: if max_kbps.is_finite() { max_kbps } else { 0.0 },
            duration,
            has_video: self.has_video,
            has_audio: self.has_audio,
        })
    }
}

/// 生成读取包数据的 ffprobe 命令（交给 `platform::process` 执行，stdout 喂给 [`analyze`]）。
pub fn sample_packets_command(path: &Path) -> ToolCommand {
    let argv = crate::probe::commands::packets_args(path);
    ToolCommand::new(
        ToolProgram::Ffprobe,
        argv,
        format!("读取包数据（比特率分析）：{}", path.display()),
        None,
    )
}

/// 兼容旧调用方的包分析入口（第 5 个参数为历史 `max_points`，已按 3FUI 移除
/// 点数降采样，因此**忽略**该参数；新代码请用 [`analyze_selected`]）。
pub fn analyze<R: BufRead>(
    reader: R,
    media: &MediaInfo,
    precision: BitratePrecision,
    view: BitrateView,
    _max_points: usize,
) -> Result<BitrateAnalysis, ToolError> {
    analyze_selected(reader, media, precision, view, &[])
}

/// 分析包数据（读流式紧凑格式），返回码率点序列。
///
/// `selected` 为参与分析的全局流索引（空 = 使用全部视频/音频流，3FUI 默认选择
/// 第一条视频 + 第一条音频；由调用方按该规则生成）。
///
/// 使用默认单文件点数上限 [`MAX_POINTS_PER_FILE`]，逐包喂给 [`BitrateAccumulator`]，
/// 不再先收集全部 [`PacketInfo`]。
pub fn analyze_selected<R: BufRead>(
    reader: R,
    media: &MediaInfo,
    precision: BitratePrecision,
    view: BitrateView,
    selected: &[i32],
) -> Result<BitrateAnalysis, ToolError> {
    analyze_selected_with_limit(
        reader,
        media,
        precision,
        view,
        selected,
        MAX_POINTS_PER_FILE,
    )
}

/// 同 [`analyze_selected`]，可注入单文件点数上限（供测试/内部调用）。
pub fn analyze_selected_with_limit<R: BufRead>(
    reader: R,
    media: &MediaInfo,
    precision: BitratePrecision,
    view: BitrateView,
    selected: &[i32],
    max_points: usize,
) -> Result<BitrateAnalysis, ToolError> {
    let mut accumulator = BitrateAccumulator::new(media, precision, view, selected, max_points)?;
    let mut packets = parse_packets_compact(reader);
    for packet in &mut packets {
        accumulator.push(packet)?;
    }
    // `PacketIter` 的 `Iterator` 无法返回 `Result`，读取/解码错误记在 `last_error`；
    // 不检查会把读到一半的错误数据当成功结果返回。
    let read_error = packets
        .last_error()
        .map(|error| ToolError::Parse(format!("读取 ffprobe 包数据失败：{error}")));
    // push/finish 已判定的点数上限等显式错误优先于读取错误（部分数据已超限时完整数据
    // 也必然超限）；读取错误只在聚合本身可成功时上报，同样不会返回部分成功结果。
    let analysis = accumulator.finish()?;
    if let Some(error) = read_error {
        return Err(error);
    }
    Ok(analysis)
}

/// 对已解析的包序列做聚合（便于单测与增量来源复用）。
///
/// 与 [`analyze_selected`] 共用 [`BitrateAccumulator`] 与默认单文件点数上限。
///
/// 注意：本入口接收已解析的包，自身没有读取错误通道；若直接传入
/// [`crate::probe::PacketIter`]，其 [`last_error`](crate::probe::PacketIter::last_error)
/// 无法被检查。读取压缩包输出请使用 [`analyze_selected`]。
pub fn analyze_packets<I>(
    packets: I,
    media: &MediaInfo,
    precision: BitratePrecision,
    view: BitrateView,
    selected: &[i32],
) -> Result<BitrateAnalysis, ToolError>
where
    I: IntoIterator<Item = PacketInfo>,
{
    analyze_packets_with_limit(
        packets,
        media,
        precision,
        view,
        selected,
        MAX_POINTS_PER_FILE,
    )
}

/// 同 [`analyze_packets`]，可注入单文件点数上限（供测试/内部调用）。
///
/// 读取错误通道的限制同 [`analyze_packets`]：本入口只消费已解析的包。
pub fn analyze_packets_with_limit<I>(
    packets: I,
    media: &MediaInfo,
    precision: BitratePrecision,
    view: BitrateView,
    selected: &[i32],
    max_points: usize,
) -> Result<BitrateAnalysis, ToolError>
where
    I: IntoIterator<Item = PacketInfo>,
{
    let mut accumulator = BitrateAccumulator::new(media, precision, view, selected, max_points)?;
    for packet in packets {
        accumulator.push(packet)?;
    }
    accumulator.finish()
}

fn empty_analysis(duration: f64, has_video: bool, has_audio: bool) -> BitrateAnalysis {
    BitrateAnalysis {
        points: Vec::new(),
        avg_kbps: 0.0,
        min_kbps: 0.0,
        max_kbps: 0.0,
        duration,
        has_video,
        has_audio,
    }
}

/// 3FUI `获取有效流`：视频排除「仅音频」；音频只在「每秒」且非「仅视频」时参与。
/// `selected` 为空时使用全部流；否则只保留选中的全局索引。
fn effective_streams(
    media: &MediaInfo,
    precision: BitratePrecision,
    view: BitrateView,
    selected: &[i32],
) -> (Vec<i32>, Vec<i32>) {
    let is_selected = |index: i32| selected.is_empty() || selected.contains(&index);
    let video = if view == BitrateView::AudioOnly {
        Vec::new()
    } else {
        media
            .video_streams()
            .map(|stream| stream.index)
            .filter(|index| is_selected(*index))
            .collect()
    };
    let audio = if precision == BitratePrecision::PerSecond && view != BitrateView::VideoOnly {
        media
            .audio_streams()
            .map(|stream| stream.index)
            .filter(|index| is_selected(*index))
            .collect()
    } else {
        Vec::new()
    };
    (video, audio)
}

/// 3FUI 默认选择：第一条视频 + 第一条音频（`读取流Async`）。
pub fn default_selection(media: &MediaInfo) -> Vec<i32> {
    let mut selected = Vec::new();
    if let Some(video) = media.primary_video() {
        selected.push(video.index);
    }
    if let Some(audio) = media.audio_streams().next()
        && !selected.contains(&audio.index)
    {
        selected.push(audio.index);
    }
    selected
}

/// 3FUI 选择符文本（`选择流` 列）：`v:0, a:0`。
pub fn stream_selection_text(media: &MediaInfo, selected: &[i32]) -> String {
    let mut video_ordinal = 0usize;
    let mut audio_ordinal = 0usize;
    let mut parts = Vec::new();
    for stream in &media.streams {
        match stream.codec_type.as_str() {
            "video" => {
                if selected.contains(&stream.index) {
                    parts.push(format!("v:{video_ordinal}"));
                }
                video_ordinal += 1;
            }
            "audio" => {
                if selected.contains(&stream.index) {
                    parts.push(format!("a:{audio_ordinal}"));
                }
                audio_ordinal += 1;
            }
            _ => {}
        }
    }
    parts.join(", ")
}

/// 全部可选流的 3FUI 选择符文本（可视化选择器/提示用）。
pub fn available_selection_text(media: &MediaInfo) -> String {
    let mut video_ordinal = 0usize;
    let mut audio_ordinal = 0usize;
    let mut parts = Vec::new();
    for stream in &media.streams {
        match stream.codec_type.as_str() {
            "video" => {
                parts.push(format!("v:{video_ordinal}"));
                video_ordinal += 1;
            }
            "audio" => {
                parts.push(format!("a:{audio_ordinal}"));
                audio_ordinal += 1;
            }
            _ => {}
        }
    }
    parts.join(", ")
}

/// 解析 3FUI 选择符文本（`0:v:0` / `v:0` / 裸全局索引）为全局流索引。
pub fn parse_stream_selector(text: &str, media: &MediaInfo) -> Result<Vec<i32>, String> {
    let mut result = Vec::new();
    for token in text.split(',') {
        let token = token.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        let parts: Vec<&str> = token.split(':').collect();
        let index = match parts.as_slice() {
            [kind, ordinal] if matches!(*kind, "v" | "a") => {
                let ordinal = ordinal
                    .parse::<usize>()
                    .map_err(|_| format!("流选择「{token}」格式无效"))?;
                let codec_type = if *kind == "v" { "video" } else { "audio" };
                media
                    .streams
                    .iter()
                    .filter(|stream| stream.codec_type == codec_type)
                    .nth(ordinal)
                    .map(|stream| stream.index)
                    .ok_or_else(|| format!("流选择「{token}」不存在"))?
            }
            [input, kind, ordinal] if matches!(*kind, "v" | "a") => {
                if input
                    .parse::<usize>()
                    .map_err(|_| format!("流选择「{token}」格式无效"))?
                    != 0
                {
                    return Err(format!("流选择「{token}」只支持输入 0"));
                }
                let ordinal = ordinal
                    .parse::<usize>()
                    .map_err(|_| format!("流选择「{token}」格式无效"))?;
                let codec_type = if *kind == "v" { "video" } else { "audio" };
                media
                    .streams
                    .iter()
                    .filter(|stream| stream.codec_type == codec_type)
                    .nth(ordinal)
                    .map(|stream| stream.index)
                    .ok_or_else(|| format!("流选择「{token}」不存在"))?
            }
            [single] => single
                .parse::<i32>()
                .map_err(|_| format!("流选择「{token}」格式无效"))?,
            _ => return Err(format!("流选择「{token}」格式无效")),
        };
        if !media.streams.iter().any(|stream| stream.index == index) {
            return Err(format!("流 {index} 不存在"));
        }
        if !result.contains(&index) {
            result.push(index);
        }
    }
    if result.is_empty() {
        return Err("未选择任何流".to_string());
    }
    Ok(result)
}

fn accumulate_bucket(
    bucket: &mut Bucket,
    kilobits: f64,
    is_video: bool,
    is_audio: bool,
    is_keyframe: bool,
) {
    bucket.kilobits += kilobits;
    if is_video {
        bucket.video_frames += 1;
        if is_keyframe {
            bucket.keyframes += 1;
        }
    }
    if is_audio {
        bucket.audio_packets += 1;
    }
}

fn point_limit_error(limit: usize, points: u64) -> ToolError {
    ToolError::BitratePointLimitExceeded {
        scope: "单文件",
        limit,
        points: usize::try_from(points).unwrap_or(usize::MAX),
    }
}

fn span_error(span: f64) -> ToolError {
    ToolError::InvalidArgument(format!(
        "包时间跨度 {span:.0} 秒超过 {MAX_SPAN_SECONDS:.0} 秒上限，数据可能损坏"
    ))
}

/// 分析起点（不含首包回退）：参与流起始时间最小值 → 容器起始时间；都没有时由首个
/// 参与包的 push 回退。
fn media_origin(media: &MediaInfo, video_streams: &[i32], audio_streams: &[i32]) -> Option<f64> {
    let stream_start = media
        .streams
        .iter()
        .filter(|stream| {
            video_streams.contains(&stream.index) || audio_streams.contains(&stream.index)
        })
        .filter_map(|stream| stream.start_time)
        .filter(|start| start.is_finite())
        .fold(f64::INFINITY, f64::min);
    if stream_start.is_finite() {
        return Some(stream_start);
    }
    media.format.start_time.filter(|start| start.is_finite())
}

/// 每关键帧 GOP 的起始时间：视频关键帧时间排序去重；无关键帧时回退 origin。
fn keyframe_starts(samples: &[PacketSample], video_streams: &[i32], origin: f64) -> Vec<f64> {
    let mut starts: Vec<f64> = samples
        .iter()
        .filter(|sample| video_streams.contains(&sample.stream_index) && sample.is_keyframe)
        .map(|sample| sample.timestamp)
        .collect();
    starts.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    starts.dedup_by(|left, right| (*left - *right).abs() < 1e-9);
    if starts.is_empty() {
        starts.push(origin);
    }
    starts
}

/// 每关键帧：各流独立划分 GOP，关键帧属于它开启的 GOP；最后 GOP 保留；
/// 同一开始时间的 GOP 合并为一点（3FUI `每关键帧` 分支）。
fn aggregate_per_keyframe(
    samples: &[PacketSample],
    starts: &[f64],
    video_streams: &[i32],
    audio_streams: &[i32],
    end_time: f64,
) -> Vec<Bucket> {
    let mut buckets: Vec<Bucket> = starts
        .iter()
        .enumerate()
        .map(|(index, start)| {
            let end = starts
                .get(index + 1)
                .copied()
                .unwrap_or_else(|| end_time.max(*start));
            Bucket {
                time: *start,
                duration: (end - start).max(0.0),
                ..Bucket::default()
            }
        })
        .collect();
    for sample in samples {
        let position = starts.partition_point(|start| *start <= sample.timestamp + 1e-9);
        let index = position.saturating_sub(1);
        let Some(bucket) = buckets.get_mut(index) else {
            continue;
        };
        let is_video = video_streams.contains(&sample.stream_index);
        let is_audio = audio_streams.contains(&sample.stream_index);
        accumulate_bucket(
            bucket,
            sample.size as f64 * 8.0 / 1000.0,
            is_video,
            is_audio,
            sample.is_keyframe,
        );
    }
    buckets
}

fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{StreamInfo, parse_media_info_json};
    use std::io::{self, BufRead, Cursor, Read};

    type OriginCase = (Option<f64>, Option<f64>, Option<f64>, f64);

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("读取 {name} 失败：{err}"))
    }

    fn media(name: &str) -> MediaInfo {
        parse_media_info_json(&fixture(name)).expect("fixture 应可解析")
    }

    fn bitrate_media() -> MediaInfo {
        media("tools_bitrate_media.json")
    }

    fn analyze_fixture(
        precision: BitratePrecision,
        view: BitrateView,
        selected: &[i32],
    ) -> BitrateAnalysis {
        let packets = fixture("tools_bitrate_packets_compact.txt");
        analyze_selected(
            Cursor::new(packets.into_bytes()),
            &bitrate_media(),
            precision,
            view,
            selected,
        )
        .expect("分析应成功")
    }

    /// 先正常产出给定字节，随后读取返回 I/O 错误（模拟 ffprobe stdout 中途读错）。
    struct FailingReader {
        pending: Vec<u8>,
        error: Option<io::Error>,
    }

    impl FailingReader {
        fn after(bytes: &[u8], message: &str) -> Self {
            Self {
                pending: bytes.to_vec(),
                error: Some(io::Error::other(message.to_owned())),
            }
        }
    }

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = self.fill_buf()?.len().min(buf.len());
            buf[..count].copy_from_slice(&self.pending[..count]);
            self.consume(count);
            Ok(count)
        }
    }

    impl BufRead for FailingReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if !self.pending.is_empty() {
                Ok(&self.pending)
            } else if let Some(error) = self.error.take() {
                Err(error)
            } else {
                Ok(&[])
            }
        }

        fn consume(&mut self, amount: usize) {
            let amount = amount.min(self.pending.len());
            self.pending.drain(..amount);
        }
    }

    const ONE_VIDEO_PACKET_LINE: &str = "stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=1000|flags=K__\n";

    #[test]
    fn bitrate_aggregates_per_second_buckets() {
        let analysis = analyze_fixture(BitratePrecision::PerSecond, BitrateView::Both, &[]);
        assert_eq!(
            analysis.points.len(),
            3,
            "包覆盖 0..≈2.96s → 三个秒桶（末段无包）"
        );
        assert!(analysis.has_video && analysis.has_audio);
        assert!((analysis.duration - 3.018).abs() < 1e-6);
        let video_frames: u64 = analysis.points.iter().map(|point| point.video_frames).sum();
        let audio_packets: u64 = analysis
            .points
            .iter()
            .map(|point| point.audio_packets)
            .sum();
        assert_eq!(video_frames, 75);
        assert_eq!(audio_packets, 131);
        // 3FUI：秒桶未覆盖完整播放时长（ceil(3.023)=4 > 3）→ 最低码率补 0。
        assert_eq!(analysis.min_kbps, 0.0);
        assert!(analysis.max_kbps > 0.0);
        let packets: Vec<PacketInfo> = parse_packets_compact(Cursor::new(
            fixture("tools_bitrate_packets_compact.txt").into_bytes(),
        ))
        .collect();
        let total_kilobits: f64 = packets
            .iter()
            .map(|packet| packet.size as f64 * 8.0 / 1000.0)
            .sum();
        let expected_avg = total_kilobits / 3.018;
        assert!((analysis.avg_kbps - expected_avg).abs() < 1e-6);

        for (index, point) in analysis.points.iter().enumerate() {
            assert!((point.time - index as f64).abs() < 1e-6);
            assert!(point.duration > 0.0);
            assert!(point.kbps.is_finite() && point.kbps >= 0.0);
        }
    }

    #[test]
    fn bitrate_min_max_use_all_second_buckets_not_chart_points() {
        let per_frame = analyze_fixture(BitratePrecision::PerFrame, BitrateView::Both, &[]);
        // 每帧精度不参与音频：音频包数必须为 0（3FUI 获取有效流规则）。
        assert_eq!(
            per_frame
                .points
                .iter()
                .map(|point| point.audio_packets)
                .sum::<u64>(),
            0,
            "非每秒精度不应计入音频"
        );
        let per_second = analyze_fixture(BitratePrecision::PerSecond, BitrateView::Both, &[]);
        // 最低/最高来自各自精度的秒桶（不是每帧点）：视频流覆盖完整时最低为正；
        // 每秒（含音频）末段不足整秒 → 播放时长未被秒桶覆盖，最低补 0。
        assert!(per_frame.min_kbps > 0.0);
        assert_eq!(per_second.min_kbps, 0.0);
        assert!(per_frame.max_kbps > 0.0);
        assert!(per_second.max_kbps > 0.0);
        // 每帧点的 time 升序。
        let mut previous = f64::NEG_INFINITY;
        for point in &per_frame.points {
            assert!(point.time >= previous);
            previous = point.time;
        }
    }

    #[test]
    fn bitrate_respects_views_and_stream_selection() {
        let audio_only = analyze_fixture(BitratePrecision::PerSecond, BitrateView::AudioOnly, &[]);
        assert!(audio_only.has_video, "has_video 反映媒体本身");
        assert_eq!(
            audio_only
                .points
                .iter()
                .map(|point| point.video_frames)
                .sum::<u64>(),
            0,
            "仅音频视图中不应统计视频帧"
        );

        let video_only = analyze_fixture(BitratePrecision::PerSecond, BitrateView::VideoOnly, &[]);
        assert_eq!(
            video_only
                .points
                .iter()
                .map(|point| point.audio_packets)
                .sum::<u64>(),
            0,
            "仅视频视图中不应统计音频包"
        );

        // 只选视频流（全局索引 0）：音频包不参与。
        let selected = analyze_fixture(BitratePrecision::PerSecond, BitrateView::Both, &[0]);
        assert_eq!(
            selected
                .points
                .iter()
                .map(|point| point.audio_packets)
                .sum::<u64>(),
            0
        );
    }

    #[test]
    fn bitrate_per_frame_merges_same_pts() {
        let both = analyze_fixture(BitratePrecision::PerFrame, BitrateView::Both, &[]);
        assert_eq!(both.points.len(), 75, "每帧精度只聚合视频包");
        assert!(both.points.iter().all(|point| point.video_frames == 1));

        let video_only = analyze_fixture(BitratePrecision::PerFrame, BitrateView::VideoOnly, &[]);
        assert_eq!(video_only.points.len(), 75);
        assert!(video_only.points[0].time <= video_only.points[1].time);
    }

    #[test]
    fn bitrate_per_keyframe_groups_gops() {
        let analysis = analyze_fixture(BitratePrecision::PerKeyframe, BitrateView::Both, &[]);
        // fixture 用 -g 10 重新编码：25fps × 3s = 75 帧 → 8 个关键帧。
        assert_eq!(analysis.points.len(), 8);
        let keyframes: u64 = analysis.points.iter().map(|point| point.keyframes).sum();
        assert_eq!(keyframes, 8);
        for point in &analysis.points {
            assert!(point.duration > 0.0);
            assert!(point.kbps > 0.0);
        }
    }

    #[test]
    fn audio_only_rejects_frame_precisions() {
        let media = bitrate_media();
        let err = analyze_selected(
            Cursor::new(Vec::new()),
            &media,
            BitratePrecision::PerFrame,
            BitrateView::AudioOnly,
            &[],
        )
        .expect_err("仅音频+每帧应被拦截");
        assert!(matches!(err, ToolError::InvalidArgument(_)));
        assert!(err.to_string().contains("每秒"), "{err}");
    }

    #[test]
    fn empty_packets_return_empty_analysis() {
        let analysis = analyze_selected(
            Cursor::new(Vec::new()),
            &bitrate_media(),
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect("空输入不应报错");
        assert!(analysis.is_empty());
        assert_eq!(analysis.avg_kbps, 0.0);
    }

    #[test]
    fn stream_selector_parsing_and_text() {
        let media = bitrate_media();
        assert_eq!(default_selection(&media), vec![0, 1]);
        assert_eq!(stream_selection_text(&media, &[0, 1]), "v:0, a:0");
        assert_eq!(available_selection_text(&media), "v:0, a:0");
        assert_eq!(
            parse_stream_selector("v:0, a:0", &media).unwrap(),
            vec![0, 1]
        );
        assert_eq!(
            parse_stream_selector("0:v:0,0:a:0", &media).unwrap(),
            vec![0, 1]
        );
        assert_eq!(parse_stream_selector("1", &media).unwrap(), vec![1]);
        assert!(parse_stream_selector("v:9", &media).is_err());
        assert!(parse_stream_selector("", &media).is_err());
    }

    #[test]
    fn sample_packets_command_uses_ffprobe_packet_args() {
        let command = sample_packets_command(Path::new("/videos/sample.mkv"));
        assert_eq!(command.program, ToolProgram::Ffprobe);
        assert_eq!(
            command.argv,
            crate::probe::commands::packets_args("/videos/sample.mkv")
        );
        assert!(command.display().starts_with("ffprobe "));
        assert!(command.description().contains("比特率"));
    }

    #[test]
    fn analysis_roundtrips_json_for_web_runs() {
        let analysis = analyze_selected(
            Cursor::new(
                b"stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\n\
                  stream_index=1|pts_time=0.000000|dts_time=0.000000|duration_time=0.023000|size=278|flags=K__\n",
            ),
            &bitrate_media(),
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect("样例包数据应可分析");
        let json = serde_json::to_string(&analysis).expect("BitrateAnalysis 应可序列化为 JSON");
        let parsed: BitrateAnalysis =
            serde_json::from_str(&json).expect("BitrateAnalysis 应可从 JSON 解析");
        assert_eq!(parsed, analysis);
        assert!(!parsed.points.is_empty());
        assert!(parsed.avg_kbps > 0.0);
    }

    /// 改动前的聚合实现副本，仅测试使用，作为流式累加器的等价性 oracle。
    mod reference {
        use std::collections::BTreeMap;

        use crate::probe::{MediaInfo, PacketInfo};
        use crate::tools::ToolError;

        use super::super::{
            BitrateAnalysis, BitratePrecision, BitrateView, Bucket, MAX_SPAN_SECONDS,
            PACKET_TIME_SCALE,
        };

        pub fn analyze_packets<I>(
            packets: I,
            media: &MediaInfo,
            precision: BitratePrecision,
            view: BitrateView,
            selected: &[i32],
        ) -> Result<BitrateAnalysis, ToolError>
        where
            I: IntoIterator<Item = PacketInfo>,
        {
            if precision != BitratePrecision::PerSecond && view == BitrateView::AudioOnly {
                return Err(ToolError::InvalidArgument(
                    "仅音频不支持「每帧/每关键帧」精度，请改用「每秒」".to_string(),
                ));
            }
            let (video_streams, audio_streams) =
                effective_streams(media, precision, view, selected);
            if video_streams.is_empty() && audio_streams.is_empty() {
                return Err(ToolError::InvalidArgument(format!(
                    "没有可分析的{}流",
                    view.label()
                )));
            }

            let participating_packets: Vec<PacketInfo> = packets
                .into_iter()
                .filter(|packet| {
                    packet.timestamp().is_some()
                        && (video_streams.contains(&packet.stream_index)
                            || audio_streams.contains(&packet.stream_index))
                })
                .collect();
            let participating: Vec<(f64, &PacketInfo)> = participating_packets
                .iter()
                .filter_map(|packet| packet.timestamp().map(|timestamp| (timestamp, packet)))
                .collect();

            let origin = packet_origin(media, &video_streams, &audio_streams, &participating);
            if participating.is_empty() {
                return Ok(empty_analysis(
                    media,
                    media.duration_seconds().unwrap_or(0.0),
                ));
            }
            let end_time = participating
                .iter()
                .map(|(timestamp, packet)| timestamp + packet.duration_time.unwrap_or(0.0))
                .fold(f64::MIN, f64::max);
            let span = end_time - origin;
            if span > MAX_SPAN_SECONDS {
                return Err(ToolError::InvalidArgument(format!(
                    "包时间跨度 {span:.0} 秒超过 {MAX_SPAN_SECONDS:.0} 秒上限，数据可能损坏"
                )));
            }
            let duration = if span > 0.0 {
                span
            } else {
                media.duration_seconds().unwrap_or(0.0)
            };
            let video_fps = media
                .primary_video()
                .and_then(|stream| stream.frame_rate())
                .unwrap_or(0.0);

            let second_buckets = aggregate_per_second(
                &participating,
                &audio_streams,
                &video_streams,
                origin,
                end_time,
            );
            let points = match precision {
                BitratePrecision::PerSecond => {
                    let Some(max_bucket) = second_buckets.keys().next_back().copied() else {
                        return Ok(empty_analysis(media, duration));
                    };
                    (0..=max_bucket)
                        .map(|index| {
                            second_buckets
                                .get(&index)
                                .cloned()
                                .unwrap_or_else(|| Bucket {
                                    time: origin + index as f64,
                                    duration: 1.0,
                                    ..Bucket::default()
                                })
                                .into_point()
                        })
                        .collect::<Vec<_>>()
                }
                BitratePrecision::PerFrame => {
                    aggregate_per_frame(&participating, &video_streams, &audio_streams, video_fps)
                        .into_values()
                        .map(Bucket::into_point)
                        .collect()
                }
                BitratePrecision::PerKeyframe => aggregate_per_keyframe(
                    &participating,
                    &video_streams,
                    &audio_streams,
                    origin,
                    end_time,
                )
                .into_iter()
                .map(Bucket::into_point)
                .collect(),
            };

            let total_kilobits: f64 = participating
                .iter()
                .map(|(_, packet)| packet.size as f64 * 8.0 / 1000.0)
                .sum();
            let avg_kbps = if duration > 0.0 {
                total_kilobits / duration
            } else {
                0.0
            };

            let mut min_kbps = f64::INFINITY;
            let mut max_kbps = f64::NEG_INFINITY;
            for bucket in second_buckets.values() {
                if let Some(rate) = bucket.rate() {
                    min_kbps = min_kbps.min(rate);
                    max_kbps = max_kbps.max(rate);
                }
            }
            let covered_seconds = second_buckets.keys().filter(|index| **index >= 0).count();
            if covered_seconds < duration.ceil().max(0.0) as usize {
                min_kbps = 0.0;
            }
            Ok(BitrateAnalysis {
                points,
                avg_kbps: finite_or_zero(avg_kbps),
                min_kbps: if min_kbps.is_finite() { min_kbps } else { 0.0 },
                max_kbps: if max_kbps.is_finite() { max_kbps } else { 0.0 },
                duration,
                has_video: media.video_streams().next().is_some(),
                has_audio: media.audio_streams().next().is_some(),
            })
        }

        fn empty_analysis(media: &MediaInfo, duration: f64) -> BitrateAnalysis {
            BitrateAnalysis {
                points: Vec::new(),
                avg_kbps: 0.0,
                min_kbps: 0.0,
                max_kbps: 0.0,
                duration,
                has_video: media.video_streams().next().is_some(),
                has_audio: media.audio_streams().next().is_some(),
            }
        }

        fn effective_streams(
            media: &MediaInfo,
            precision: BitratePrecision,
            view: BitrateView,
            selected: &[i32],
        ) -> (Vec<i32>, Vec<i32>) {
            let is_selected = |index: i32| selected.is_empty() || selected.contains(&index);
            let video = if view == BitrateView::AudioOnly {
                Vec::new()
            } else {
                media
                    .video_streams()
                    .map(|stream| stream.index)
                    .filter(|index| is_selected(*index))
                    .collect()
            };
            let audio =
                if precision == BitratePrecision::PerSecond && view != BitrateView::VideoOnly {
                    media
                        .audio_streams()
                        .map(|stream| stream.index)
                        .filter(|index| is_selected(*index))
                        .collect()
                } else {
                    Vec::new()
                };
            (video, audio)
        }

        fn aggregate_per_second(
            packets: &[(f64, &PacketInfo)],
            audio_streams: &[i32],
            video_streams: &[i32],
            origin: f64,
            end_time: f64,
        ) -> BTreeMap<i64, Bucket> {
            let mut buckets: BTreeMap<i64, Bucket> = BTreeMap::new();
            for (timestamp, packet) in packets {
                let bucket_index = (timestamp - origin + 1e-7).floor().max(0.0) as i64;
                let start = origin + bucket_index as f64;
                let entry = buckets.entry(bucket_index).or_insert_with(|| Bucket {
                    time: start,
                    duration: (end_time.min(start + 1.0) - start).max(0.0),
                    ..Bucket::default()
                });
                entry.kilobits += packet.size as f64 * 8.0 / 1000.0;
                if video_streams.contains(&packet.stream_index) {
                    entry.video_frames += 1;
                    if packet.is_keyframe() {
                        entry.keyframes += 1;
                    }
                }
                if audio_streams.contains(&packet.stream_index) {
                    entry.audio_packets += 1;
                }
            }
            buckets
        }

        fn aggregate_per_frame(
            packets: &[(f64, &PacketInfo)],
            video_streams: &[i32],
            audio_streams: &[i32],
            video_fps: f64,
        ) -> BTreeMap<i64, Bucket> {
            let mut buckets: BTreeMap<i64, Bucket> = BTreeMap::new();
            for (timestamp, packet) in packets {
                let key = (timestamp * PACKET_TIME_SCALE).round() as i64;
                let entry = buckets.entry(key).or_insert_with(|| Bucket {
                    time: key as f64 / PACKET_TIME_SCALE,
                    duration: if video_fps > 0.0 {
                        1.0 / video_fps
                    } else {
                        0.0
                    },
                    ..Bucket::default()
                });
                entry.kilobits += packet.size as f64 * 8.0 / 1000.0;
                if video_streams.contains(&packet.stream_index) {
                    entry.video_frames += 1;
                    if packet.is_keyframe() {
                        entry.keyframes += 1;
                    }
                }
                if audio_streams.contains(&packet.stream_index) {
                    entry.audio_packets += 1;
                }
            }
            buckets
        }

        fn aggregate_per_keyframe(
            packets: &[(f64, &PacketInfo)],
            video_streams: &[i32],
            audio_streams: &[i32],
            origin: f64,
            end_time: f64,
        ) -> Vec<Bucket> {
            let mut keyframe_times: Vec<f64> = packets
                .iter()
                .filter(|(_, packet)| {
                    video_streams.contains(&packet.stream_index) && packet.is_keyframe()
                })
                .map(|(timestamp, _)| *timestamp)
                .collect();
            keyframe_times.sort_by(|left, right| {
                left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal)
            });
            keyframe_times.dedup_by(|left, right| (*left - *right).abs() < 1e-9);
            if keyframe_times.is_empty() {
                keyframe_times.push(origin);
            }

            let mut buckets: Vec<Bucket> = keyframe_times
                .iter()
                .enumerate()
                .map(|(index, start)| {
                    let end = keyframe_times
                        .get(index + 1)
                        .copied()
                        .unwrap_or_else(|| end_time.max(*start));
                    Bucket {
                        time: *start,
                        duration: (end - start).max(0.0),
                        ..Bucket::default()
                    }
                })
                .collect();
            for (timestamp, packet) in packets {
                let position = keyframe_times.partition_point(|start| *start <= *timestamp + 1e-9);
                let index = position.saturating_sub(1);
                let Some(bucket) = buckets.get_mut(index) else {
                    continue;
                };
                bucket.kilobits += packet.size as f64 * 8.0 / 1000.0;
                if video_streams.contains(&packet.stream_index) {
                    bucket.video_frames += 1;
                    if packet.is_keyframe() {
                        bucket.keyframes += 1;
                    }
                }
                if audio_streams.contains(&packet.stream_index) {
                    bucket.audio_packets += 1;
                }
            }
            buckets
        }

        fn packet_origin(
            media: &MediaInfo,
            video_streams: &[i32],
            audio_streams: &[i32],
            packets: &[(f64, &PacketInfo)],
        ) -> f64 {
            let stream_start = media
                .streams
                .iter()
                .filter(|stream| {
                    video_streams.contains(&stream.index) || audio_streams.contains(&stream.index)
                })
                .filter_map(|stream| stream.start_time)
                .filter(|start| start.is_finite())
                .fold(f64::INFINITY, f64::min);
            if stream_start.is_finite() {
                return stream_start;
            }
            if let Some(format_start) = media.format.start_time.filter(|start| start.is_finite()) {
                return format_start;
            }
            packets
                .first()
                .map(|(timestamp, _)| *timestamp)
                .unwrap_or(0.0)
        }

        fn finite_or_zero(value: f64) -> f64 {
            if value.is_finite() { value } else { 0.0 }
        }
    }

    fn make_packet(stream_index: i32, timestamp: f64, size: u64, keyframe: bool) -> PacketInfo {
        PacketInfo {
            stream_index,
            pts_time: Some(timestamp),
            dts_time: Some(timestamp),
            duration_time: None,
            size,
            flags: if keyframe { "K__" } else { "___" }.to_string(),
        }
    }

    fn media_with_starts(
        video_start: Option<f64>,
        audio_start: Option<f64>,
        format_start: Option<f64>,
    ) -> MediaInfo {
        let mut media = bitrate_media();
        for stream in &mut media.streams {
            match stream.codec_type.as_str() {
                "video" => stream.start_time = video_start,
                "audio" => stream.start_time = audio_start,
                _ => {}
            }
        }
        media.format.start_time = format_start;
        media
    }

    fn run_accumulator(
        packets: &[PacketInfo],
        media: &MediaInfo,
        precision: BitratePrecision,
        view: BitrateView,
        selected: &[i32],
        max_points: usize,
    ) -> Result<BitrateAnalysis, ToolError> {
        let mut accumulator =
            BitrateAccumulator::new(media, precision, view, selected, max_points)?;
        for packet in packets {
            accumulator.push(packet.clone())?;
        }
        accumulator.finish()
    }

    #[derive(Debug, PartialEq)]
    struct BucketSnapshot {
        key: i64,
        time: f64,
        duration: f64,
        kilobits: f64,
        video_frames: u64,
        audio_packets: u64,
        keyframes: u64,
    }

    #[derive(Debug, PartialEq)]
    struct SampleSnapshot {
        timestamp: f64,
        size: u64,
        stream_index: i32,
        is_keyframe: bool,
    }

    #[derive(Debug, PartialEq)]
    struct AccumulatorSnapshot {
        origin: Option<f64>,
        participating: bool,
        end_time: f64,
        total_kilobits: f64,
        second_buckets: Vec<BucketSnapshot>,
        frame_buckets: Vec<BucketSnapshot>,
        keyframe_samples: Vec<SampleSnapshot>,
    }

    fn bucket_snapshot(key: i64, bucket: &Bucket) -> BucketSnapshot {
        BucketSnapshot {
            key,
            time: bucket.time,
            duration: bucket.duration,
            kilobits: bucket.kilobits,
            video_frames: bucket.video_frames,
            audio_packets: bucket.audio_packets,
            keyframes: bucket.keyframes,
        }
    }

    fn accumulator_snapshot(accumulator: &BitrateAccumulator) -> AccumulatorSnapshot {
        AccumulatorSnapshot {
            origin: accumulator.origin,
            participating: accumulator.participating,
            end_time: accumulator.end_time,
            total_kilobits: accumulator.total_kilobits,
            second_buckets: accumulator
                .second_buckets
                .iter()
                .map(|(key, bucket)| bucket_snapshot(*key, bucket))
                .collect(),
            frame_buckets: accumulator
                .frame_buckets
                .iter()
                .map(|(key, bucket)| bucket_snapshot(*key, bucket))
                .collect(),
            keyframe_samples: accumulator
                .keyframe_samples
                .iter()
                .map(|sample| SampleSnapshot {
                    timestamp: sample.timestamp,
                    size: sample.size,
                    stream_index: sample.stream_index,
                    is_keyframe: sample.is_keyframe,
                })
                .collect(),
        }
    }

    #[test]
    fn accumulator_matches_reference_for_fixture_across_precisions() {
        let media = bitrate_media();
        let packets: Vec<PacketInfo> = parse_packets_compact(Cursor::new(
            fixture("tools_bitrate_packets_compact.txt").into_bytes(),
        ))
        .collect();
        let video_selected = [0i32];
        let cases: [(BitratePrecision, BitrateView, &[i32]); 8] = [
            (BitratePrecision::PerSecond, BitrateView::Both, &[]),
            (BitratePrecision::PerSecond, BitrateView::VideoOnly, &[]),
            (BitratePrecision::PerSecond, BitrateView::AudioOnly, &[]),
            (
                BitratePrecision::PerSecond,
                BitrateView::Both,
                &video_selected,
            ),
            (BitratePrecision::PerFrame, BitrateView::Both, &[]),
            (BitratePrecision::PerFrame, BitrateView::VideoOnly, &[]),
            (BitratePrecision::PerKeyframe, BitrateView::Both, &[]),
            (BitratePrecision::PerKeyframe, BitrateView::VideoOnly, &[]),
        ];
        for (precision, view, selected) in cases {
            let expected = reference::analyze_packets(
                packets.iter().cloned(),
                &media,
                precision,
                view,
                selected,
            )
            .expect("参考实现应成功");
            let actual = run_accumulator(
                &packets,
                &media,
                precision,
                view,
                selected,
                MAX_POINTS_PER_FILE,
            )
            .expect("累加器应成功");
            assert_eq!(
                actual, expected,
                "精度 {precision:?} 视图 {view:?} 选择 {selected:?}"
            );
            let streamed = analyze_selected(
                std::io::BufReader::with_capacity(
                    7,
                    Cursor::new(fixture("tools_bitrate_packets_compact.txt").into_bytes()),
                ),
                &media,
                precision,
                view,
                selected,
            )
            .expect("流式读取分析应成功");
            assert_eq!(
                streamed, expected,
                "reader 路径应得到相同结果：{precision:?}/{view:?}/{selected:?}"
            );
        }

        for precision in [BitratePrecision::PerFrame, BitratePrecision::PerKeyframe] {
            let error = run_accumulator(
                &packets,
                &media,
                precision,
                BitrateView::AudioOnly,
                &[],
                MAX_POINTS_PER_FILE,
            )
            .unwrap_err();
            assert!(matches!(error, ToolError::InvalidArgument(_)));
            assert!(error.to_string().contains("每秒"));
        }
        let error = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerSecond,
            BitrateView::AudioOnly,
            &video_selected,
            MAX_POINTS_PER_FILE,
        )
        .unwrap_err();
        assert!(matches!(error, ToolError::InvalidArgument(_)));
        assert!(error.to_string().contains("仅音频"));
    }

    #[test]
    fn origin_fallback_chain_matches_reference() {
        let cases: [OriginCase; 4] = [
            (Some(5.0), Some(5.0), Some(1.0), 5.0),
            (None, None, Some(2.5), 2.5),
            (None, None, None, 8.0),
            (Some(f64::NAN), Some(f64::INFINITY), Some(2.5), 2.5),
        ];
        for (video_start, audio_start, format_start, expected_origin) in cases {
            let media = media_with_starts(video_start, audio_start, format_start);
            let packets = vec![
                make_packet(0, expected_origin, 100, true),
                make_packet(0, expected_origin + 1.2, 50, false),
                make_packet(1, expected_origin + 0.1, 20, true),
            ];
            for precision in [
                BitratePrecision::PerSecond,
                BitratePrecision::PerFrame,
                BitratePrecision::PerKeyframe,
            ] {
                let expected = reference::analyze_packets(
                    packets.clone(),
                    &media,
                    precision,
                    BitrateView::Both,
                    &[],
                )
                .expect("参考实现应成功");
                let actual = run_accumulator(
                    &packets,
                    &media,
                    precision,
                    BitrateView::Both,
                    &[],
                    MAX_POINTS_PER_FILE,
                )
                .expect("累加器应成功");
                assert_eq!(
                    actual, expected,
                    "origin 场景 {video_start:?}/{audio_start:?}/{format_start:?} 精度 {precision:?}"
                );
                if precision == BitratePrecision::PerSecond {
                    assert!((actual.points[0].time - expected_origin).abs() < 1e-9);
                }
            }
        }
    }

    #[test]
    fn per_second_reconstructs_empty_seconds_and_tail_duration() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let mut packets = vec![make_packet(0, 0.0, 1000, true)];
        let mut tail = make_packet(0, 5.0, 2000, false);
        tail.duration_time = Some(0.5);
        packets.push(tail);
        let expected = reference::analyze_packets(
            packets.clone(),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        let analysis = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("累加器应成功");
        assert_eq!(analysis, expected);
        assert_eq!(analysis.points.len(), 6);
        assert_eq!(analysis.points[0].time, 0.0);
        assert_eq!(analysis.points[5].time, 5.0);
        for point in &analysis.points[1..5] {
            assert_eq!(point.duration, 1.0);
            assert_eq!(point.kbps, 0.0);
            assert_eq!(point.kilobits, 0.0);
            assert_eq!(point.video_frames, 0);
        }
        assert_eq!(analysis.points[5].duration, 0.5);
        assert_eq!(analysis.points[5].kilobits, 16.0);
        assert_eq!(analysis.points[5].kbps, 32.0);
        assert_eq!(analysis.duration, 5.5);
        assert_eq!(analysis.min_kbps, 0.0);
    }

    #[test]
    fn per_frame_out_of_order_and_multistream_matches_reference() {
        let mut media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        media.streams.push(StreamInfo {
            index: 2,
            codec_type: "subtitle".to_string(),
            ..StreamInfo::default()
        });
        let packets = vec![
            make_packet(0, 2.0, 100, true),
            make_packet(1, 2.0, 999, true),
            make_packet(0, 0.0, 50, false),
            make_packet(0, 0.0, 70, true),
            make_packet(0, 1.0, 30, false),
            make_packet(1, 0.0, 888, true),
            make_packet(2, 1.5, 5000, true),
            make_packet(0, 0.5, 60, true),
        ];
        let expected = reference::analyze_packets(
            packets.clone(),
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        let analysis = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("累加器应成功");
        assert_eq!(analysis, expected);
        assert_eq!(analysis.points.len(), 4);
        assert_eq!(analysis.points[0].time, 0.0);
        assert_eq!(analysis.points[0].video_frames, 2);
        assert_eq!(analysis.points[0].keyframes, 1);
        assert!((analysis.points[0].kilobits - 0.96).abs() < 1e-12);
        assert_eq!(analysis.points[0].duration, 0.04);
        assert!(analysis.points.iter().all(|point| point.audio_packets == 0));
    }

    #[test]
    fn per_keyframe_matches_reference_for_reordered_duplicate_and_missing_keyframes() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let mut multi_video = media.clone();
        multi_video.streams.push(StreamInfo {
            index: 2,
            codec_type: "video".to_string(),
            r_frame_rate: Some("25/1".to_string()),
            start_time: Some(0.0),
            ..StreamInfo::default()
        });
        let reordered_packets = vec![
            make_packet(0, 2.0, 200, true),
            make_packet(0, 3.0, 100, false),
            make_packet(1, 0.5, 500, true),
            make_packet(0, 1.0, 50, false),
            make_packet(2, 2.0, 300, true),
            make_packet(2, 2.5, 60, false),
            make_packet(0, 0.0, 100, true),
            make_packet(2, 0.2, 20, false),
            make_packet(0, -0.5, 10, false),
            make_packet(0, 4.0, 400, true),
            make_packet(2, 5.0, 30, false),
        ];
        let expected = reference::analyze_packets(
            reordered_packets.clone(),
            &multi_video,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        let analysis = run_accumulator(
            &reordered_packets,
            &multi_video,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("累加器应成功");
        assert_eq!(analysis, expected);
        assert_eq!(analysis.points.len(), 3);
        assert_eq!(analysis.points[0].time, 0.0);
        assert_eq!(analysis.points[0].duration, 2.0);
        assert_eq!(analysis.points[0].keyframes, 1);
        assert_eq!(analysis.points[1].time, 2.0);
        assert_eq!(analysis.points[1].duration, 2.0);
        assert_eq!(analysis.points[1].keyframes, 2);
        assert_eq!(analysis.points[2].time, 4.0);
        assert_eq!(analysis.points[2].duration, 1.0);
        assert_eq!(analysis.points[2].keyframes, 1);
        assert_eq!(analysis.points.iter().map(|p| p.keyframes).sum::<u64>(), 4);

        let no_start_media = media_with_starts(None, None, None);
        let no_keyframes = vec![
            make_packet(0, 0.3, 100, false),
            make_packet(1, 0.9, 999, true),
            make_packet(0, 1.8, 200, false),
        ];
        let expected = reference::analyze_packets(
            no_keyframes.clone(),
            &no_start_media,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        let analysis = run_accumulator(
            &no_keyframes,
            &no_start_media,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("累加器应成功");
        assert_eq!(analysis, expected);
        assert_eq!(analysis.points.len(), 1);
        assert_eq!(analysis.points[0].time, 0.3);
        assert_eq!(analysis.points[0].duration, 1.5);
        assert_eq!(analysis.points[0].video_frames, 2);
        assert_eq!(analysis.points[0].keyframes, 0);
    }

    #[test]
    fn per_second_point_limit_is_checked_on_push() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            10,
        )
        .expect("构造应成功");
        accumulator
            .push(make_packet(0, 9.0, 10, false))
            .expect("第 10 个点应恰好达到上限");
        accumulator
            .push(make_packet(0, 9.5, 10, false))
            .expect("同一桶不应新增点数");
        let analysis = accumulator.finish().expect("恰好 10 点应成功");
        assert_eq!(analysis.points.len(), 10);

        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            10,
        )
        .expect("构造应成功");
        let error = accumulator
            .push(make_packet(0, 10.0, 10, false))
            .expect_err("第 11 个点应超限");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                scope: "单文件",
                limit: 10,
                points: 11
            }
        ));
        assert!(error.to_string().contains("单文件上限 10"));
        assert!(!error.to_string().contains("参数无效"));

        let error = analyze_packets_with_limit(
            vec![make_packet(0, 10.0, 10, false)],
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            10,
        )
        .expect_err("无上限 wrapper 入口也应报错");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                limit: 10,
                points: 11,
                ..
            }
        ));
        let error = analyze_selected_with_limit(
            Cursor::new(
                b"stream_index=0|pts_time=10.000000|dts_time=10.000000|size=10|flags=___\n"
                    .to_vec(),
            ),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            10,
        )
        .expect_err("reader 路径也应报错");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                limit: 10,
                points: 11,
                ..
            }
        ));
    }

    #[test]
    fn per_frame_point_limit_counts_unique_timestamps() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
            2,
        )
        .expect("构造应成功");
        accumulator
            .push(make_packet(0, 0.0, 10, false))
            .expect("第一个唯一时间戳应成功");
        accumulator
            .push(make_packet(0, 1.0, 10, false))
            .expect("第二个唯一时间戳应达到上限");
        accumulator
            .push(make_packet(0, 0.0, 20, true))
            .expect("同一时间戳合并时不应误报");
        accumulator
            .push(make_packet(1, 5.0, 10, false))
            .expect("非每秒精度不参与音频，音频包不应消耗点数");
        let error = accumulator
            .push(make_packet(0, 2.0, 10, false))
            .expect_err("第三个唯一时间戳应超限");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                limit: 2,
                points: 3,
                ..
            }
        ));
        assert!(error.to_string().contains("单文件上限 2"));

        let analysis = run_accumulator(
            &[
                make_packet(0, 0.0, 10, false),
                make_packet(0, 1.0, 10, false),
                make_packet(1, 5.0, 10, false),
            ],
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
            2,
        )
        .expect("恰好 2 个唯一点应成功");
        assert_eq!(analysis.points.len(), 2);
    }

    #[test]
    fn per_keyframe_point_limit_is_checked_at_finish() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
            2,
        )
        .expect("构造应成功");
        for packet in [
            make_packet(0, 0.0, 10, true),
            make_packet(0, 1.0, 10, true),
            make_packet(0, 1.0, 10, true),
            make_packet(0, 1.5, 10, false),
        ] {
            accumulator.push(packet).expect("关键帧上限在 finish 判定");
        }
        let analysis = accumulator.finish().expect("2 个唯一关键帧应成功");
        assert_eq!(analysis.points.len(), 2);

        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
            2,
        )
        .expect("构造应成功");
        for timestamp in [0.0, 1.0, 2.0] {
            accumulator
                .push(make_packet(0, timestamp, 10, true))
                .expect("关键帧上限在 finish 判定");
        }
        let error = accumulator.finish().expect_err("3 个唯一关键帧应超限");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                scope: "单文件",
                limit: 2,
                points: 3
            }
        ));
        assert!(error.to_string().contains("单文件上限 2"));

        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
            0,
        )
        .expect("构造应成功");
        accumulator
            .push(make_packet(0, 0.0, 10, false))
            .expect("push 不在关键帧上限处报错");
        let error = accumulator
            .finish()
            .expect_err("无关键帧时仍产生一个 GOP 点");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                limit: 0,
                points: 1,
                ..
            }
        ));
    }

    #[test]
    fn zero_point_limit_allows_empty_input() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        for precision in [
            BitratePrecision::PerSecond,
            BitratePrecision::PerFrame,
            BitratePrecision::PerKeyframe,
        ] {
            let expected = reference::analyze_packets(
                std::iter::empty(),
                &media,
                precision,
                BitrateView::Both,
                &[],
            )
            .expect("参考空输入应成功");
            let accumulator = BitrateAccumulator::new(&media, precision, BitrateView::Both, &[], 0)
                .expect("构造应成功");
            let analysis = accumulator.finish().expect("空输入的 0 点不应误报");
            assert_eq!(analysis, expected);
            assert!(analysis.points.is_empty());
            assert_eq!(analysis.duration, media.duration_seconds().unwrap());

            let mut accumulator =
                BitrateAccumulator::new(&media, precision, BitrateView::Both, &[], 0)
                    .expect("构造应成功");
            let packet = make_packet(0, 0.0, 10, false);
            match precision {
                BitratePrecision::PerKeyframe => {
                    accumulator.push(packet).expect("关键帧上限在 finish 判定");
                    let error = accumulator.finish().expect_err("1 点应超限");
                    assert!(matches!(
                        error,
                        ToolError::BitratePointLimitExceeded {
                            limit: 0,
                            points: 1,
                            ..
                        }
                    ));
                }
                _ => {
                    let error = accumulator.push(packet).expect_err("1 点应超限");
                    assert!(matches!(
                        error,
                        ToolError::BitratePointLimitExceeded {
                            limit: 0,
                            points: 1,
                            ..
                        }
                    ));
                }
            }
        }
    }

    #[test]
    fn max_span_is_still_rejected() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let packets = vec![
            make_packet(0, 0.0, 10, false),
            make_packet(0, MAX_SPAN_SECONDS + 1.0, 10, false),
        ];
        let expected = reference::analyze_packets(
            packets.clone(),
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
        )
        .expect_err("参考实现应按时间跨度拒绝");
        let error = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect_err("时间跨度过大应报错");
        assert_eq!(error, expected);
        assert!(matches!(error, ToolError::InvalidArgument(_)));
        assert!(error.to_string().contains("时间跨度"));
        assert!(error.to_string().contains("数据可能损坏"));

        // 每秒精度在默认点数上限下也应优先报时间跨度错误（span 校验先于点数上限）。
        let error = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect_err("每秒精度也应按跨度拒绝");
        assert!(matches!(error, ToolError::InvalidArgument(_)));
        assert!(error.to_string().contains("时间跨度"));
    }

    #[test]
    fn default_file_point_limit_is_enforced_for_sparse_and_large_streams() {
        assert_eq!(MAX_POINTS_PER_FILE, 600_000);
        assert_eq!(MAX_POINTS_PER_RUN, 1_200_000);
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let error = analyze_selected(
            Cursor::new(
                b"stream_index=0|pts_time=600000.000000|dts_time=600000.000000|size=10|flags=___\n"
                    .to_vec(),
            ),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect_err("默认单文件上限应拒绝 600001 点的稀疏输入");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                limit: 600_000,
                points: 600_001,
                ..
            }
        ));
        assert!(error.to_string().contains("单文件上限 600000"));

        let packets = (0..50_000u64).map(|index| make_packet(0, index as f64 / 25.0, 100, false));
        let analysis = analyze_packets_with_limit(
            packets,
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
            50_000,
        )
        .expect("恰好 50000 点应成功");
        assert_eq!(analysis.points.len(), 50_000);

        let packets = (0..=50_000u64).map(|index| make_packet(0, index as f64 / 25.0, 100, false));
        let error = analyze_packets_with_limit(
            packets,
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
            50_000,
        )
        .expect_err("50001 个唯一点应超限");
        assert!(matches!(
            error,
            ToolError::BitratePointLimitExceeded {
                limit: 50_000,
                points: 50_001,
                ..
            }
        ));
    }

    #[test]
    fn accumulator_filters_packets_without_timestamps_and_unselected_streams() {
        let mut media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        media.streams.push(StreamInfo {
            index: 2,
            codec_type: "subtitle".to_string(),
            ..StreamInfo::default()
        });
        let mut dts_only = make_packet(0, 0.0, 100, true);
        dts_only.pts_time = None;
        dts_only.dts_time = Some(0.5);
        let mut no_timestamp = make_packet(0, 1.0, 10, false);
        no_timestamp.pts_time = None;
        no_timestamp.dts_time = None;
        let packets = vec![
            dts_only,
            no_timestamp,
            make_packet(1, 0.0, 50, true),
            make_packet(2, 0.0, 500, true),
            make_packet(0, 0.2, 20, false),
        ];
        let expected = reference::analyze_packets(
            packets.clone(),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        let analysis = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("累加器应成功");
        assert_eq!(analysis, expected);
        assert_eq!(
            analysis
                .points
                .iter()
                .map(|point| point.audio_packets)
                .sum::<u64>(),
            1
        );
        assert_eq!(
            analysis
                .points
                .iter()
                .map(|point| point.video_frames)
                .sum::<u64>(),
            2
        );
        assert_eq!(
            analysis
                .points
                .iter()
                .map(|point| point.keyframes)
                .sum::<u64>(),
            1
        );

        let expected = reference::analyze_packets(
            packets.clone(),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[0],
        )
        .expect("参考实现应成功");
        let video_only = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[0],
            MAX_POINTS_PER_FILE,
        )
        .expect("只选视频流应成功");
        assert_eq!(video_only, expected);
        assert!(
            video_only
                .points
                .iter()
                .all(|point| point.audio_packets == 0)
        );

        let expected = reference::analyze_packets(
            packets.clone(),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[1],
        )
        .expect("参考实现应成功");
        let audio_only = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[1],
            MAX_POINTS_PER_FILE,
        )
        .expect("只选音频流应成功");
        assert_eq!(audio_only, expected);
        assert!(
            audio_only
                .points
                .iter()
                .all(|point| point.video_frames == 0)
        );

        let error = run_accumulator(
            &packets,
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[2],
            MAX_POINTS_PER_FILE,
        )
        .expect_err("只选字幕流应报无可用流");
        assert!(matches!(error, ToolError::InvalidArgument(_)));
    }

    #[test]
    fn span_error_precedes_point_limit_when_same_push_triggers_both() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let spanning = MAX_SPAN_SECONDS + 1.0;

        for precision in [
            BitratePrecision::PerSecond,
            BitratePrecision::PerFrame,
            BitratePrecision::PerKeyframe,
        ] {
            let mut accumulator =
                BitrateAccumulator::new(&media, precision, BitrateView::Both, &[], 0)
                    .expect("构造应成功");
            let error = accumulator
                .push(make_packet(0, spanning, 10, true))
                .expect_err("超跨度包应被拒绝");
            assert!(
                matches!(error, ToolError::InvalidArgument(_)),
                "{precision:?}: {error}"
            );
            assert!(
                error.to_string().contains("时间跨度"),
                "{precision:?}: {error}"
            );
        }

        // 默认 600000 点上限：单个超跨度包同时使秒桶点数需求超过上限，仍报跨度。
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("构造应成功");
        let error = accumulator
            .push(make_packet(0, spanning, 10, true))
            .expect_err("超跨度包应被拒绝");
        assert!(matches!(error, ToolError::InvalidArgument(_)), "{error}");
        assert!(error.to_string().contains("时间跨度"), "{error}");
        let reference_error = reference::analyze_packets(
            vec![make_packet(0, spanning, 10, true)],
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect_err("旧实现应报时间跨度");
        assert_eq!(error, reference_error);

        // 默认上限下先达到 600000 点的秒桶跨度（最大桶 599999），再推同时超跨度/超点数的包。
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("构造应成功");
        accumulator
            .push(make_packet(0, 599_999.0, 10, false))
            .expect("恰好 600000 点容量的桶应成功");
        let error = accumulator
            .push(make_packet(0, spanning, 10, false))
            .expect_err("已满 600000 点后再推超跨度包应拒绝");
        assert!(matches!(error, ToolError::InvalidArgument(_)), "{error}");
        assert!(error.to_string().contains("时间跨度"), "{error}");

        // 先恰好达到上限，再推入同时超跨度/超点数的包：仍报跨度。
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            10,
        )
        .expect("构造应成功");
        for second in 0..10 {
            accumulator
                .push(make_packet(0, second as f64, 10, false))
                .expect("达到上限前的点应成功");
        }
        let error = accumulator
            .push(make_packet(0, spanning, 10, false))
            .expect_err("同时触发跨度与点数上限时应拒绝");
        assert!(matches!(error, ToolError::InvalidArgument(_)), "{error}");
        assert!(error.to_string().contains("时间跨度"), "{error}");
    }

    #[test]
    fn streaming_point_limit_preempts_span_only_detectable_later() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));
        let packets = vec![
            make_packet(0, 600_000.0, 10, false),
            make_packet(0, MAX_SPAN_SECONDS + 1.0, 10, false),
        ];
        let reference_error = reference::analyze_packets(
            packets.clone(),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect_err("旧实现读完所有包后应报时间跨度");
        assert!(
            reference_error.to_string().contains("时间跨度"),
            "{reference_error}"
        );

        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            MAX_POINTS_PER_FILE,
        )
        .expect("构造应成功");
        let error = accumulator
            .push(packets[0].clone())
            .expect_err("第 600001 个秒桶点应在 push 时被点数上限拒绝");
        assert!(
            matches!(
                error,
                ToolError::BitratePointLimitExceeded {
                    limit: 600_000,
                    points: 600_001,
                    ..
                }
            ),
            "{error}"
        );
        assert!(!error.to_string().contains("时间跨度"), "{error}");
        // 流式点上限命中即返回，不会为了发现后续包才构成的跨度错误而读完整文件；
        // 同一 push 同时触发两者的优先级由
        // span_error_precedes_point_limit_when_same_push_triggers_both 锁定。
    }

    #[test]
    fn failed_push_leaves_accumulator_state_unchanged_and_usable() {
        let media = media_with_starts(Some(0.0), Some(0.0), Some(0.0));

        // PerSecond：点数上限失败，点/秒桶/统计不变，仍可 finish。
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            2,
        )
        .expect("构造应成功");
        for packet in [
            make_packet(0, 0.0, 100, true),
            make_packet(1, 0.0, 20, true),
            make_packet(0, 1.5, 50, false),
        ] {
            accumulator.push(packet).expect("合法包应成功");
        }
        let before = accumulator_snapshot(&accumulator);
        let error = accumulator
            .push(make_packet(0, 2.5, 70, false))
            .expect_err("第 3 个秒桶点应超限");
        assert!(
            matches!(
                error,
                ToolError::BitratePointLimitExceeded {
                    limit: 2,
                    points: 3,
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(accumulator_snapshot(&accumulator), before);
        let expected = reference::analyze_packets(
            vec![
                make_packet(0, 0.0, 100, true),
                make_packet(1, 0.0, 20, true),
                make_packet(0, 1.5, 50, false),
            ],
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        assert_eq!(accumulator.finish().expect("失败后仍可 finish"), expected);

        // PerFrame：失败不改变帧桶/秒桶/统计；之后继续 push 仍正常。
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
            2,
        )
        .expect("构造应成功");
        accumulator
            .push(make_packet(0, 0.0, 10, false))
            .expect("合法包应成功");
        accumulator
            .push(make_packet(0, 1.0, 20, false))
            .expect("合法包应成功");
        let before = accumulator_snapshot(&accumulator);
        let error = accumulator
            .push(make_packet(0, 2.0, 30, false))
            .expect_err("第 3 个唯一时间戳应超限");
        assert!(
            matches!(
                error,
                ToolError::BitratePointLimitExceeded {
                    limit: 2,
                    points: 3,
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(accumulator_snapshot(&accumulator), before);
        accumulator
            .push(make_packet(0, 0.0, 40, true))
            .expect("失败后推入已存在的时间戳应成功");
        let expected = reference::analyze_packets(
            vec![
                make_packet(0, 0.0, 10, false),
                make_packet(0, 1.0, 20, false),
                make_packet(0, 0.0, 40, true),
            ],
            &media,
            BitratePrecision::PerFrame,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        assert_eq!(
            accumulator.finish().expect("继续 push 后应可 finish"),
            expected
        );

        // PerKeyframe：跨度失败不改变精简样本/秒桶/统计；之后继续 push 合法关键帧正常。
        let mut accumulator = BitrateAccumulator::new(
            &media,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
            10,
        )
        .expect("构造应成功");
        for packet in [
            make_packet(0, 0.0, 100, true),
            make_packet(0, 1.0, 50, false),
            make_packet(0, 2.0, 200, true),
        ] {
            accumulator.push(packet).expect("合法包应成功");
        }
        let before = accumulator_snapshot(&accumulator);
        let error = accumulator
            .push(make_packet(0, MAX_SPAN_SECONDS + 1.0, 999, true))
            .expect_err("超跨度包应失败");
        assert!(matches!(error, ToolError::InvalidArgument(_)), "{error}");
        assert!(error.to_string().contains("时间跨度"), "{error}");
        assert_eq!(accumulator_snapshot(&accumulator), before);
        accumulator
            .push(make_packet(0, 3.0, 300, true))
            .expect("跨度失败后推入合法关键帧应成功");
        let expected = reference::analyze_packets(
            vec![
                make_packet(0, 0.0, 100, true),
                make_packet(0, 1.0, 50, false),
                make_packet(0, 2.0, 200, true),
                make_packet(0, 3.0, 300, true),
            ],
            &media,
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
        )
        .expect("参考实现应成功");
        assert_eq!(
            accumulator.finish().expect("继续 push 后应可 finish"),
            expected
        );
    }

    #[test]
    fn analyze_selected_reports_read_error_instead_of_partial_success() {
        let error = analyze_selected(
            FailingReader::after(ONE_VIDEO_PACKET_LINE.as_bytes(), "模拟读取失败"),
            &bitrate_media(),
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect_err("首个包后读错必须返回 Err，不能返回部分结果");
        assert!(matches!(error, ToolError::Parse(_)), "{error}");
        let message = error.to_string();
        assert!(message.contains("读取 ffprobe 包数据失败"), "{message}");
        assert!(message.contains("模拟读取失败"), "{message}");

        let error = analyze_selected(
            FailingReader::after(b"", "模拟读取失败"),
            &bitrate_media(),
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect_err("首读即失败也不能当作空结果成功");
        assert!(matches!(error, ToolError::Parse(_)), "{error}");
        assert!(error.to_string().contains("模拟读取失败"), "{error}");
    }

    #[test]
    fn analyze_selected_reports_invalid_utf8_instead_of_partial_success() {
        let mut bytes = ONE_VIDEO_PACKET_LINE.as_bytes().to_vec();
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        let error = analyze_selected(
            Cursor::new(bytes),
            &bitrate_media(),
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
        )
        .expect_err("合法包后的非法 UTF-8 行必须返回 Err，不能只返回已读部分");
        assert!(matches!(error, ToolError::Parse(_)), "{error}");
        let message = error.to_string();
        assert!(message.contains("读取 ffprobe 包数据失败"), "{message}");
        assert!(message.contains("UTF-8"), "{message}");
    }

    #[test]
    fn reader_entry_points_report_read_errors() {
        let media = bitrate_media();
        let error = analyze(
            FailingReader::after(ONE_VIDEO_PACKET_LINE.as_bytes(), "模拟读取失败"),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            0,
        )
        .expect_err("旧 analyze 入口也应报告读取错误");
        assert!(matches!(error, ToolError::Parse(_)), "{error}");

        let error = analyze_selected_with_limit(
            FailingReader::after(ONE_VIDEO_PACKET_LINE.as_bytes(), "模拟读取失败"),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            10,
        )
        .expect_err("可注入上限入口也应报告读取错误");
        assert!(matches!(error, ToolError::Parse(_)), "{error}");
    }

    #[test]
    fn point_limit_error_takes_priority_over_later_read_error() {
        // 首包需要 11 个秒桶点 > 上限 10；后续读取才发生的错误不应覆盖已命中的上限错误。
        let error = analyze_selected_with_limit(
            FailingReader::after(
                b"stream_index=0|pts_time=10.000000|dts_time=10.000000|duration_time=0.040000|size=10|flags=___\n",
                "模拟读取失败",
            ),
            &bitrate_media(),
            BitratePrecision::PerSecond,
            BitrateView::Both,
            &[],
            10,
        )
        .expect_err("点数上限应失败");
        assert!(
            matches!(
                error,
                ToolError::BitratePointLimitExceeded {
                    limit: 10,
                    points: 11,
                    ..
                }
            ),
            "{error}"
        );
        assert!(error.to_string().contains("单文件上限 10"), "{error}");
        assert!(!error.to_string().contains("读取 ffprobe"), "{error}");

        // PerKeyframe 的点数上限在 finish 判定，也必须优先于读取错误。
        let error = analyze_selected_with_limit(
            FailingReader::after(ONE_VIDEO_PACKET_LINE.as_bytes(), "模拟读取失败"),
            &bitrate_media(),
            BitratePrecision::PerKeyframe,
            BitrateView::Both,
            &[],
            0,
        )
        .expect_err("关键帧点数上限应失败");
        assert!(
            matches!(
                error,
                ToolError::BitratePointLimitExceeded {
                    limit: 0,
                    points: 1,
                    ..
                }
            ),
            "{error}"
        );
        assert!(!error.to_string().contains("读取 ffprobe"), "{error}");
    }
}
