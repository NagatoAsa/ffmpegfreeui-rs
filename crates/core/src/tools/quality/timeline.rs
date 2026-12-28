//! 质量评测时间轴：用 ffprobe 逐包索引视频的呈现时间/时长/大小/关键帧，
//! 供自适应抽样的可配对判定、长片掐头去尾的共同区间与自动切点使用。
//!
//! 只保留紧凑的包索引，不保留画面或整段探测日志；仅用于图表横坐标与内存预算的
//! 估算帧号不能用来选帧或限制解码帧数。

use std::path::{Path, PathBuf};

use crate::probe::PacketInfo;

use super::stats::is_image_extension;

/// 时间轴错误（中文可读）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimelineError {
    /// 无法取得视频包的呈现时间。
    #[error("无法取得视频包的呈现时间")]
    NoPackets,
    /// 有效视频时长未知。
    #[error("有效视频时长未知")]
    UnknownDuration,
    /// 可用内存不足，无法继续读取视频包索引。
    #[error("可用内存不足，无法继续读取视频包索引")]
    MemoryLimit,
    /// 公共区间为空。
    #[error("片头与片尾之间没有可评测的公共画面")]
    EmptyRange,
    /// 图片与视频不能共用评测区间。
    #[error("图片与视频不能共用评测区间")]
    ImageMismatch,
}

/// 视频包索引项（呈现时间单位为微秒，相对文件开头）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelinePacket {
    /// 呈现时间（微秒）。
    pub time_us: i64,
    /// 包时长（微秒，未知为 0）。
    pub duration_us: i64,
    /// 包字节数。
    pub size: u64,
    /// 是否关键帧。
    pub keyframe: bool,
}

/// 单个输入文件的评测时间轴。
#[derive(Debug, Clone, PartialEq)]
pub struct QualityTimeline {
    /// 文件路径。
    pub path: PathBuf,
    /// 视频帧率（未知为 0）。
    pub fps: f64,
    /// 按呈现时间排序的包索引。
    pub packets: Vec<TimelinePacket>,
    /// 关键帧时间（微秒，相对开头，升序）。
    pub keyframes: Vec<i64>,
    /// 是否存在缺失/回退到 DTS 的呈现时间。
    pub missing_time: bool,
    /// 有效视频时长（微秒）。
    pub duration_us: i64,
    /// 源时间戳原点（首个视频包的绝对呈现时间，微秒；相对时间 = 绝对时间 - 原点）。
    pub origin_us: i64,
    /// 是否为图片。
    pub is_image: bool,
    /// 是否可按帧配对/抽样（时间戳完整、帧率已知、时间戳近似恒定）。
    pub sampleable: bool,
}

/// 时间轴包数量上限（约 100 万包；按 512 字节/包估算，防止长片索引失控，
/// 与上游时间轴缓存限额一致）。core 保持可移植，不做平台内存探测。
const PACKET_LIMIT: usize = 1_000_000;

fn packet_limit() -> usize {
    PACKET_LIMIT
}

impl QualityTimeline {
    /// 仅元数据时间轴（不扫描逐包索引）：不可抽样，仅用于无抽样/无掐头去尾的连续评测。
    #[must_use]
    pub fn metadata_only(path: &Path, fps: f64, duration_us: i64) -> Self {
        Self {
            path: path.to_path_buf(),
            fps: if fps.is_finite() && fps > 0.0 {
                fps
            } else {
                0.0
            },
            packets: Vec::new(),
            keyframes: Vec::new(),
            missing_time: false,
            duration_us: duration_us.max(0),
            origin_us: 0,
            is_image: is_image_extension(path),
            sampleable: false,
        }
    }

    /// 由视频包索引构建时间轴。
    ///
    /// `packets` 为视频流全部包（顺序不限）；超过内存上限时返回 [`TimelineError::MemoryLimit`]。
    ///
    /// # Errors
    /// 无包、时间戳/时长为空或超出内存上限时返回错误。
    pub fn from_packets(
        path: &Path,
        fps: f64,
        packets: impl IntoIterator<Item = PacketInfo>,
    ) -> Result<Self, TimelineError> {
        let limit = packet_limit();
        let mut video: Vec<(i64, i64, u64, bool, bool)> = Vec::new();
        for packet in packets {
            if video.len() >= limit {
                return Err(TimelineError::MemoryLimit);
            }
            let Some(seconds) = packet.timestamp() else {
                // 与上游一致：缺少时间/回退 DTS 标记缺时间，但该包仍以 0 时间占位。
                video.push((0, 0, packet.size, packet.is_keyframe(), true));
                continue;
            };
            let missing = packet.pts_time.is_none_or(|pts| !pts.is_finite());
            let duration_us = packet
                .duration_time
                .filter(|duration| duration.is_finite() && *duration > 0.0)
                .map_or(0, |duration| (duration * 1_000_000.0).round() as i64);
            video.push((
                (seconds * 1_000_000.0).round() as i64,
                duration_us,
                packet.size,
                packet.is_keyframe(),
                missing,
            ));
        }
        let mut timeline = Self {
            path: path.to_path_buf(),
            fps: if fps.is_finite() && fps > 0.0 {
                fps
            } else {
                0.0
            },
            packets: Vec::new(),
            keyframes: Vec::new(),
            missing_time: false,
            duration_us: 0,
            origin_us: 0,
            is_image: false,
            sampleable: true,
        };
        let count = video.len();
        timeline.is_image = count <= 1 && is_image_extension(path);
        if timeline.is_image && count == 0 {
            video.push((0, 0, 0, true, false));
        }
        if video.is_empty() {
            return Err(TimelineError::NoPackets);
        }
        video.sort_by_key(|(time, ..)| *time);
        let origin = video[0].0;
        timeline.origin_us = origin;
        let count = video.len();
        timeline.packets = video
            .into_iter()
            .map(|(time, duration_us, size, keyframe, missing)| {
                if missing {
                    timeline.missing_time = true;
                }
                TimelinePacket {
                    time_us: time - origin,
                    duration_us,
                    size,
                    keyframe,
                }
            })
            .collect();
        timeline.keyframes = timeline
            .packets
            .iter()
            .filter(|packet| packet.keyframe)
            .map(|packet| packet.time_us)
            .collect();
        let tick = if timeline.fps > 0.0 {
            1_000_000.0 / timeline.fps
        } else {
            0.0
        };
        let mut sampleable = !timeline.missing_time && tick > 0.0;
        if sampleable {
            let tolerance = (0.25 * tick).min(1500.0);
            for (index, packet) in timeline.packets.iter().enumerate() {
                let expected = index as f64 * tick;
                if ((packet.time_us as f64) - expected).abs() > tolerance {
                    sampleable = false;
                    break;
                }
            }
        }
        timeline.sampleable = sampleable;
        let last = *timeline.packets.last().expect("非空包索引");
        let tail = if last.duration_us > 0 {
            last.duration_us
        } else {
            tick as i64
        };
        let mut duration_us = last.time_us + tail;
        if timeline.is_image {
            duration_us = 1_000_000;
        }
        if duration_us <= 0 {
            return Err(TimelineError::UnknownDuration);
        }
        timeline.duration_us = duration_us;
        let _ = count;
        Ok(timeline)
    }

    /// 包数量。
    #[must_use]
    pub fn packet_count(&self) -> usize {
        self.packets.len()
    }

    /// 是否仅元数据（未扫描逐包索引）。
    #[must_use]
    pub fn is_metadata_only(&self) -> bool {
        self.packets.is_empty()
    }

    /// 文件开头时间（相对时间原点，恒为 0；保留以表达“时间轴相对开头”的语义）。
    #[must_use]
    pub fn start_us(&self) -> i64 {
        0
    }

    /// 相对时间（微秒）：`index >= 数量` 时返回时长。
    #[must_use]
    pub fn relative_time(&self, index: usize) -> i64 {
        self.packets
            .get(index)
            .map_or(self.duration_us, |packet| packet.time_us)
    }

    /// 仅用于图表横坐标与内存预算的估算帧号（不能用它对选帧/限制解码帧数）。
    #[must_use]
    pub fn estimated_frame(&self, us: i64) -> u32 {
        if us == i64::MAX || self.fps <= 0.0 || us <= 0 {
            return 0;
        }
        let frames = (us as f64 / 1_000_000.0 * self.fps).ceil();
        if frames.is_finite() && frames > 0.0 {
            frames.min(f64::from(u32::MAX)) as u32
        } else {
            0
        }
    }

    /// 下界（首个相对时间 ≥ `stamp` 的包序号；不存在时返回包数量）。
    #[must_use]
    pub fn lower_bound(&self, stamp_us: i64) -> usize {
        let mut left = 0usize;
        let mut right = self.packets.len();
        while left < right {
            let mid = left + (right - left) / 2;
            if self.relative_time(mid) < stamp_us {
                left = mid + 1;
            } else {
                right = mid;
            }
        }
        left
    }

    /// 添加切点关键帧（去重升序；供只读切点附近的 GOP 探测使用）。
    pub fn add_keyframe(&mut self, stamp_us: i64) {
        match self.keyframes.binary_search(&stamp_us) {
            Ok(_) => {}
            Err(index) => self.keyframes.insert(index, stamp_us),
        }
    }

    /// 不晚于 `stamp` 的最近关键帧时间（没有则 0）。
    #[must_use]
    pub fn previous_keyframe(&self, stamp_us: i64) -> i64 {
        match self.keyframes.binary_search(&stamp_us) {
            Ok(index) => self.keyframes[index],
            Err(index) => {
                if index == 0 {
                    0
                } else {
                    self.keyframes[index - 1]
                }
            }
        }
    }

    /// 自动切点（`自动切点`）：切点所在关键帧组短于 6 分钟时继续跳到下/上一个关键帧。
    #[must_use]
    pub fn auto_cut(&self, stamp_us: i64, head: bool) -> i64 {
        let index = match self.keyframes.binary_search(&stamp_us) {
            Ok(index) => index,
            Err(index) => {
                if index == 0 {
                    return stamp_us;
                }
                index - 1
            }
        };
        let current = self.keyframes[index];
        let tail = self
            .keyframes
            .get(index + 1)
            .copied()
            .unwrap_or(self.duration_us);
        if tail - current >= 360_000_000 {
            return stamp_us;
        }
        if head { tail } else { current }
    }

    /// 包区间码率（bit/s；缺时间或区间为空返回 `None`）。
    #[must_use]
    pub fn bitrate(&self, start_us: i64, end_us: i64) -> Option<f64> {
        if self.missing_time || end_us <= start_us {
            return None;
        }
        let first = self.lower_bound(start_us);
        let last = self.lower_bound(end_us);
        let mut total = 0u64;
        for packet in self.packets.get(first..last).unwrap_or(&[]) {
            total = total.saturating_add(packet.size);
        }
        Some(total as f64 * 8_000_000.0 / (end_us - start_us) as f64)
    }

    /// 公共有效区间（`公共区间`）：手动片头/片尾优先，自动掐头去尾按关键帧对齐，
    /// 所有输入取共同有效区间。
    ///
    /// # Errors
    /// 区间为空或图片/视频混用时返回错误。
    pub fn common_range(
        inputs: &[&Self],
        first_us: Option<i64>,
        last_us: Option<i64>,
        edges: bool,
    ) -> Result<(i64, i64), TimelineError> {
        let Some(source) = inputs.first() else {
            return Err(TimelineError::EmptyRange);
        };
        if inputs.iter().any(|input| input.is_image != source.is_image) {
            return Err(TimelineError::ImageMismatch);
        }
        if source.is_image {
            return Ok((0, source.duration_us));
        }
        let mut start_us = first_us.unwrap_or(0);
        let mut end_us = last_us.unwrap_or(i64::MAX).min(
            inputs
                .iter()
                .map(|input| input.duration_us)
                .min()
                .unwrap_or(0),
        );
        if edges && source.duration_us >= 1_800_000_000 {
            if first_us.is_none() {
                start_us = inputs
                    .iter()
                    .map(|input| input.auto_cut(300_000_000, true))
                    .max()
                    .unwrap_or(0);
            }
            if last_us.is_none() {
                end_us = end_us.min(
                    inputs
                        .iter()
                        .map(|input| input.auto_cut(source.duration_us - 300_000_000, false))
                        .min()
                        .unwrap_or(end_us),
                );
            }
        }
        if end_us <= start_us {
            return Err(TimelineError::EmptyRange);
        }
        if !source.is_metadata_only() && source.lower_bound(end_us) <= source.lower_bound(start_us)
        {
            return Err(TimelineError::EmptyRange);
        }
        Ok((start_us, end_us))
    }

    /// 可按帧配对（`可按帧配对`）：两路帧数一致且逐帧时间差在容差内。
    #[must_use]
    pub fn can_pair_frames(
        reference: &Self,
        candidate: &Self,
        reference_first: usize,
        candidate_first: usize,
        frames: u32,
        end_us: i64,
    ) -> bool {
        if reference.is_image && candidate.is_image {
            return true;
        }
        if !reference.sampleable || !candidate.sampleable {
            return false;
        }
        let candidate_end = candidate.lower_bound(end_us);
        if candidate_end < candidate_first
            || (candidate_end - candidate_first) as u64 != u64::from(frames)
        {
            return false;
        }
        let max_fps = reference.fps.max(candidate.fps);
        if max_fps <= 0.0 {
            return false;
        }
        let tolerance = (250_000.0 / max_fps).min(1500.0);
        for index in 0..frames as usize {
            let a = reference.relative_time(index + reference_first);
            let b = candidate.relative_time(index + candidate_first);
            if ((a - b) as f64).abs() > tolerance {
                return false;
            }
        }
        true
    }
}

/// 逐包读取视频包的命令参数（`ffprobe -v error -select_streams v:0 -show_packets ...`）。
#[must_use]
pub fn video_packets_args(path: &Path) -> Vec<String> {
    let mut args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_packets",
        "-show_entries",
        "packet=stream_index,pts_time,dts_time,duration_time,size,flags",
        "-of",
        "compact=p=0:nk=0",
    ]
    .iter()
    .map(|argument| (*argument).to_owned())
    .collect();
    args.push(path.to_string_lossy().into_owned());
    args
}

/// 自动切点附近的 GOP 探测参数（只读切点附近 15 秒，不为自动切头建立整片索引）。
#[must_use]
pub fn cut_probe_args(path: &Path, offset_us: i64, stamp_us: i64) -> Vec<String> {
    let time = (offset_us + stamp_us) as f64 / 1_000_000.0;
    let mut args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-read_intervals",
        &format!("{time:.6}%+15"),
        "-show_entries",
        "packet=pts_time,flags",
        "-of",
        "compact=p=0:nk=1",
    ]
    .iter()
    .map(|argument| (*argument).to_owned())
    .collect();
    args.push(path.to_string_lossy().into_owned());
    args
}

/// 解析切点探测输出：`pts_time|K__` 行 → 关键帧相对时间（微秒，扣除 `offset_us`）。
#[must_use]
pub fn parse_cut_keyframes(output: &str, offset_us: i64) -> Vec<i64> {
    let mut keyframes = Vec::new();
    for line in output.lines() {
        let mut fields = line.split('|');
        let Some(time_text) = fields.next() else {
            continue;
        };
        let Some(flags) = fields.next() else {
            continue;
        };
        if !flags.contains('K') {
            continue;
        }
        if let Ok(seconds) = time_text.trim().parse::<f64>()
            && seconds.is_finite()
            && seconds >= 0.0
        {
            keyframes.push((seconds * 1_000_000.0).round() as i64 - offset_us);
        }
    }
    keyframes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packets(times: &[f64], keyframes: &[usize]) -> Vec<PacketInfo> {
        times
            .iter()
            .enumerate()
            .map(|(index, time)| PacketInfo {
                stream_index: 0,
                pts_time: Some(*time),
                dts_time: Some(*time),
                duration_time: Some(1.0 / 30.0),
                size: 1000,
                flags: if keyframes.contains(&index) {
                    "K__".to_owned()
                } else {
                    "___".to_owned()
                },
            })
            .collect()
    }

    fn uniform_timeline(count: usize, fps: f64, keyframes: &[usize]) -> QualityTimeline {
        let times: Vec<f64> = (0..count).map(|index| index as f64 / fps).collect();
        QualityTimeline::from_packets(
            Path::new("/videos/ref.mkv"),
            fps,
            packets(&times, keyframes),
        )
        .expect("时间轴")
    }

    #[test]
    fn uniform_cfr_timeline_is_sampleable_with_expected_duration() {
        let timeline = uniform_timeline(300, 30.0, &[0, 60, 120, 180, 240]);
        assert!(timeline.sampleable);
        assert!(!timeline.is_image);
        assert_eq!(timeline.packet_count(), 300);
        // 最后一包 299/30 s + 1/30 s = 10s。
        assert_eq!(timeline.duration_us, 10_000_000);
        assert_eq!(timeline.lower_bound(0), 0);
        assert_eq!(timeline.lower_bound(5_000_000), 150);
        assert_eq!(timeline.lower_bound(10_000_000), 300);
        assert_eq!(
            timeline.keyframes,
            vec![0, 2_000_000, 4_000_000, 6_000_000, 8_000_000]
        );
    }

    #[test]
    fn vfr_or_missing_pts_is_not_sampleable() {
        // 变帧率：第 3 帧偏离平均间隔超过容差。
        let times = [0.0, 0.0333, 0.0667, 0.2, 0.2333];
        let vfr = QualityTimeline::from_packets(
            Path::new("/videos/ref.mkv"),
            30.0,
            packets(&times, &[0]),
        )
        .expect("时间轴");
        assert!(!vfr.sampleable);

        // 缺失 pts 回退 dts：标记缺时间且不可抽样。
        let mut rows = packets(&[0.0, 1.0 / 30.0], &[0]);
        rows[1].pts_time = None;
        let fallback = QualityTimeline::from_packets(Path::new("/videos/ref.mkv"), 30.0, rows)
            .expect("时间轴");
        assert!(fallback.missing_time);
        assert!(!fallback.sampleable);
    }

    #[test]
    fn can_pair_frames_requires_same_frame_count_and_close_timestamps() {
        let reference = uniform_timeline(90, 30.0, &[0]);
        let candidate = uniform_timeline(90, 30.0, &[0]);
        assert!(QualityTimeline::can_pair_frames(
            &reference, &candidate, 0, 0, 90, 3_000_000
        ));
        // 少 1 帧不可配对。
        let short = uniform_timeline(89, 30.0, &[0]);
        assert!(!QualityTimeline::can_pair_frames(
            &reference, &short, 0, 0, 90, 3_000_000
        ));
        // 帧率不同：两路各自可抽样，但逐帧时间差超出容差，不可配对。
        let uneven = uniform_timeline(90, 25.0, &[0]);
        assert!(uneven.sampleable);
        assert!(!QualityTimeline::can_pair_frames(
            &reference, &uneven, 0, 0, 90, 3_000_000
        ));
        // 时间戳漂移导致不可抽样时同样不可配对。
        let drift: Vec<f64> = (0..90)
            .map(|index| index as f64 / 30.0 + if index >= 45 { 0.01 } else { 0.0 })
            .collect();
        let drifted = QualityTimeline::from_packets(
            Path::new("/videos/dist.mkv"),
            30.0,
            packets(&drift, &[0]),
        )
        .expect("时间轴");
        assert!(!drifted.sampleable);
        assert!(!QualityTimeline::can_pair_frames(
            &reference, &drifted, 0, 0, 90, 3_000_000
        ));
    }

    #[test]
    fn common_range_applies_manual_bounds_and_common_duration() {
        let reference = uniform_timeline(300, 30.0, &[0, 60, 120, 180, 240]);
        let shorter = uniform_timeline(240, 30.0, &[0, 60, 120, 180]);
        let (start, end) =
            QualityTimeline::common_range(&[&reference, &shorter], None, None, false)
                .expect("公共区间");
        assert_eq!(start, 0);
        assert_eq!(end, 8_000_000);
        let (start, end) = QualityTimeline::common_range(
            &[&reference, &shorter],
            Some(1_000_000),
            Some(4_000_000),
            false,
        )
        .expect("公共区间");
        assert_eq!((start, end), (1_000_000, 4_000_000));
        // 空区间明确报错。
        assert_eq!(
            QualityTimeline::common_range(&[&reference], Some(3_000_000), Some(3_000_000), false),
            Err(TimelineError::EmptyRange)
        );
        // 图片与视频不能共用区间。
        let image = QualityTimeline::metadata_only(Path::new("/videos/a.png"), 0.0, 1_000_000);
        assert_eq!(
            QualityTimeline::common_range(&[&reference, &image], None, None, false),
            Err(TimelineError::ImageMismatch)
        );
    }

    #[test]
    fn cut_probe_args_and_parser_only_collect_keyframes_relative_to_offset() {
        let args = cut_probe_args(Path::new("/videos/ref.mkv"), 1_000_000, 300_000_000);
        let joined = args.join(" ");
        assert!(
            joined.contains("-read_intervals 301.000000%+15"),
            "{joined}"
        );
        assert!(joined.contains("-select_streams v:0"), "{joined}");
        let keyframes = parse_cut_keyframes(
            "300.500000|K__\n300.600000|___\n301.000000|K__\n",
            1_000_000,
        );
        assert_eq!(keyframes, vec![299_500_000, 300_000_000]);
    }

    #[test]
    fn auto_cut_jumps_past_short_gops_but_keeps_cut_inside_long_gop() {
        // 每 2 秒一个关键帧（1800 秒；GOP 2 秒 < 6 分钟）→ 切点跳过短 GOP。
        let keyframes: Vec<usize> = (0..=900).map(|index| index * 60).collect();
        let timeline = uniform_timeline(900 * 60, 30.0, &keyframes);
        // 关键帧在 0,2,4,... s；300s 附近的关键帧为 300s，GOP=120s<360s → 跳到 302s。
        assert_eq!(timeline.auto_cut(300_000_000, true), 302_000_000);
        // 尾部 1800s-300s=1500s 附近：1500s 是关键帧，下一关键帧 1502s，GOP 短 → 跳到当前关键帧 1500s。
        assert_eq!(timeline.auto_cut(1_500_000_000, false), 1_500_000_000);
    }

    #[test]
    fn image_extension_detection_is_case_insensitive() {
        assert!(is_image_extension(Path::new("/a/B.PNG")));
        assert!(is_image_extension(Path::new("/a/b.webp")));
        assert!(!is_image_extension(Path::new("/a/b.mkv")));
        assert!(!is_image_extension(Path::new("/a/b")));
    }
}
