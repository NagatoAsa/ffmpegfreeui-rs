//! 比特率可视化（Task 36）：聚合 ffprobe 包数据为每秒/每帧/每关键帧码率点。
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

use crate::probe::{parse_packets_compact, MediaInfo, PacketInfo};

use super::{ToolCommand, ToolError, ToolProgram};

/// 超过该时间跨度视为异常数据（对应 3FUI 1e7 秒上限）。
pub const MAX_SPAN_SECONDS: f64 = 1e7;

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
#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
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
pub fn analyze_selected<R: BufRead>(
    reader: R,
    media: &MediaInfo,
    precision: BitratePrecision,
    view: BitrateView,
    selected: &[i32],
) -> Result<BitrateAnalysis, ToolError> {
    let packets: Vec<PacketInfo> = parse_packets_compact(reader).collect();
    analyze_packets(packets, media, precision, view, selected)
}

/// 对已解析的包序列做聚合（便于单测与增量来源复用）。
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
    let (video_streams, audio_streams) = effective_streams(media, precision, view, selected);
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
        return Ok(BitrateAnalysis {
            points: Vec::new(),
            avg_kbps: 0.0,
            min_kbps: 0.0,
            max_kbps: 0.0,
            duration: media.duration_seconds().unwrap_or(0.0),
            has_video: media.video_streams().next().is_some(),
            has_audio: media.audio_streams().next().is_some(),
        });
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
    // 3FUI：结果时长 = 所选流最后一个包的结束时间 - 起点；若结束早于起点才回退容器时长。
    let duration = if span > 0.0 {
        span
    } else {
        media.duration_seconds().unwrap_or(0.0)
    };
    let video_fps = media
        .primary_video()
        .and_then(|stream| stream.frame_rate())
        .unwrap_or(0.0);

    // 全部每秒桶：既用于每秒图表，也用于 3FUI 口径的最低/最高码率。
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

    // 3FUI：最低/最高取全部秒桶的真实码率；播放时长未被秒桶覆盖时最低补 0。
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
    if let Some(audio) = media.audio_streams().next() {
        if !selected.contains(&audio.index) {
            selected.push(audio.index);
        }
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

/// 每秒分桶：负时间戳（音频预卷）并入第 0 桶；桶时长截断到实际结束时间。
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

/// 每帧分组：同一精确时间戳（µs 精度）的包合并为一个点。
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

/// 每关键帧：各流独立划分 GOP，关键帧属于它开启的 GOP；最后 GOP 保留；
/// 同一开始时间的 GOP 合并为一点（3FUI `每关键帧` 分支）。
fn aggregate_per_keyframe(
    packets: &[(f64, &PacketInfo)],
    video_streams: &[i32],
    audio_streams: &[i32],
    origin: f64,
    end_time: f64,
) -> Vec<Bucket> {
    let mut keyframe_times: Vec<f64> = packets
        .iter()
        .filter(|(_, packet)| video_streams.contains(&packet.stream_index) && packet.is_keyframe())
        .map(|(timestamp, _)| *timestamp)
        .collect();
    keyframe_times
        .sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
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

/// 分析起点：参与流的起始时间最小值 → 容器起始时间 → 首个包时间戳。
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
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::parse_media_info_json;
    use std::io::Cursor;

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
}
