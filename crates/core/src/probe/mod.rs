//! ffprobe 输出模型与解析（Task 17）。
//!
//! 本模块是纯逻辑层：只做 JSON / 紧凑文本的解析、命令参数构造与媒体信息查询，
//! 不负责启动进程（进程由 `ffmpegfreeui_rs_platform` 提供）。
//!
//! 设计依据：
//! - `项目设计说明` §抽流 / §比特率可视化 / §ffprobe 媒体信息页
//! - `项目设计说明` §进度解析（`Duration:` 行与 ffprobe 时长 stdout）
//!
//! 容错约定（与 3FUI 对齐并做少量增强）：
//! - ffprobe JSON 里 `duration`/`size`/`bit_rate`/`sample_rate` 等数值字段是**字符串**，
//!   本模块同时接受字符串与数字；`"N/A"` 视为 `None`。
//! - 未知字段忽略；缺失的 `streams` / `chapters` 视为空集合，不让整份输出解析失败。
//! - 包（packet）紧凑行里除 `stream_index` / `size` 外都可能缺失；时间戳优先级
//!   `pts_time` → `dts_time`，非有限值视为缺失。

use std::collections::HashMap;
use std::io::BufRead;

use serde::{Deserialize, Deserializer, Serialize};

pub mod commands;
pub mod streams;

pub use streams::{
    build_selection, format_audio_item, format_stream_item, format_subtitle_item,
    format_video_item, parse_ffprobe_stream_output, parse_selection, StreamKind, StreamParseError,
    StreamSelectorData,
};

// ---------------------------------------------------------------------------
// 公开类型
// ---------------------------------------------------------------------------

/// `ffprobe -show_format -show_streams -show_chapters -of json` 的完整结果。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaInfo {
    /// 容器级信息（时长/码率/格式/全局标签）。
    pub format: FormatInfo,
    /// 全部流（视频/音频/字幕/附件/数据）。
    pub streams: Vec<StreamInfo>,
    /// 章节列表。
    pub chapters: Vec<ChapterInfo>,
}

/// 容器级信息（对应 ffprobe JSON 的 `format` 对象）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FormatInfo {
    /// 探测的媒体文件路径（ffprobe 原样给出）。
    pub filename: String,
    /// 逗号分隔的格式名，如 `matroska,webm`。
    pub format_name: String,
    /// 可读格式名，如 `Matroska / WebM`。
    pub format_long_name: String,
    /// 起始时间（秒）。
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub start_time: Option<f64>,
    /// 容器时长（秒）；直播/损坏文件可能缺失。
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub duration: Option<f64>,
    /// 文件大小（字节）。
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub size: Option<u64>,
    /// 容器总码率（bit/s）。
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub bit_rate: Option<u64>,
    /// 流数量。
    pub nb_streams: Option<u32>,
    /// 全局标签（键名大小写由容器决定，如 `title`、`ARTIST`、`ENCODER`）。
    pub tags: HashMap<String, String>,
}

/// 单条流信息（对应 ffprobe JSON 的 `streams[]`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamInfo {
    /// 全局流索引（`-map 0:<index>` 使用）。
    pub index: i32,
    /// 流类型：`video` / `audio` / `subtitle` / `attachment` / `data`。
    pub codec_type: String,
    /// 编码器名（如 `h264`、`aac`、`subrip`）；附件流通常缺失。
    pub codec_name: Option<String>,
    /// 编码器可读名。
    pub codec_long_name: Option<String>,
    /// profile（如 `Main`、`LC`）。
    pub profile: Option<String>,
    /// 视频宽。
    pub width: Option<u32>,
    /// 视频高。
    pub height: Option<u32>,
    /// 像素格式。
    pub pix_fmt: Option<String>,
    /// 视频 level。
    pub level: Option<i64>,
    /// 色彩范围（`tv` / `pc`）。
    pub color_range: Option<String>,
    /// 色彩空间。
    pub color_space: Option<String>,
    /// 色彩原色。
    pub color_primaries: Option<String>,
    /// 色彩传递特性（HDR 判定用：`smpte2084` / `arib-std-b67` 等）。
    pub color_transfer: Option<String>,
    /// 场序（`progressive` / `tt` 等）。
    pub field_order: Option<String>,
    /// 采样宽高比字符串（如 `1:1`）。
    pub sample_aspect_ratio: Option<String>,
    /// 显示宽高比字符串（如 `4:3`）。
    pub display_aspect_ratio: Option<String>,
    /// 帧率原始表达式（如 `30000/1001`）。
    pub r_frame_rate: Option<String>,
    /// 平均帧率原始表达式；`0/0` 表示未知。
    pub avg_frame_rate: Option<String>,
    /// 时基（如 `1/1000`）。
    pub time_base: Option<String>,
    /// 流起始时间（秒）。
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub start_time: Option<f64>,
    /// 流时长（秒）。
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub duration: Option<f64>,
    /// 流码率（bit/s）；很多容器不提供。
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub bit_rate: Option<u64>,
    /// 时长内的帧数；部分容器不提供。
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub nb_frames: Option<u64>,
    /// 音频采样率（Hz）。
    #[serde(default, deserialize_with = "de_opt_u32")]
    pub sample_rate: Option<u32>,
    /// 音频声道数。
    pub channels: Option<u32>,
    /// 音频声道布局（如 `stereo`、`5.1`）。
    pub channel_layout: Option<String>,
    /// 音频采样格式（如 `fltp`）。
    pub sample_fmt: Option<String>,
    /// 流标签（`language` / `title` / 附件 `filename`、`mimetype` 等）。
    pub tags: HashMap<String, String>,
    /// disposition 标志位（默认流/封面图等）。
    pub disposition: Disposition,
    /// 由 `avg_frame_rate`（回退 `r_frame_rate`）解析出的帧率；解析期计算。
    #[serde(skip)]
    pub fps: Option<f64>,
    /// `disposition.default` 的布尔便利值；解析期计算。
    #[serde(skip)]
    pub disposition_default: bool,
    /// 附件流原始文件名（来自 tags.filename）；解析期计算。
    #[serde(skip)]
    pub attachment_filename: Option<String>,
    /// 附件流 MIME 类型（来自 tags.mimetype）；解析期计算（如 `text/plain`）。
    #[serde(skip)]
    pub attachment_mimetype: Option<String>,
    /// ffprobe `side_data_list`（含竖屏视频的 rotation 等）。
    ///
    /// ffmpeg 默认按 display matrix 自动旋转：带 rotation ±90 的视频在滤镜链里的
    /// 宽高是旋转后的显示尺寸，质量评测需要按这个尺寸规划缩放。
    pub side_data_list: Vec<StreamSideData>,
}

/// ffprobe 流的 side_data 条目（只关心旋转角度）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamSideData {
    /// 旋转角度（度，ffprobe `side_data_list[].rotation`）。
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub rotation: Option<f64>,
}

/// 流的 disposition 标志位（ffprobe 用 0/1 整数表示）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Disposition {
    /// 默认流。
    pub default: u8,
    /// 配音。
    pub dub: u8,
    /// 原始语言。
    pub original: u8,
    /// 评论。
    pub comment: u8,
    /// 歌词。
    pub lyrics: u8,
    /// 卡拉 OK。
    pub karaoke: u8,
    /// 强制字幕。
    pub forced: u8,
    /// 听障辅助。
    pub hearing_impaired: u8,
    /// 视障辅助。
    pub visual_impaired: u8,
    /// 无修饰。
    pub clean_effects: u8,
    /// 封面图（mp3/mp4 的 attached picture）。
    pub attached_pic: u8,
    /// 缩略图。
    pub timed_thumbnails: u8,
}

/// 章节信息（对应 ffprobe JSON 的 `chapters[]`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChapterInfo {
    /// 章节序号（从 1 开始）。
    pub id: Option<i64>,
    /// 时基字符串（如 `1/1000000000`）。
    pub time_base: Option<String>,
    /// 起始时间（时基单位）。
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub start: Option<i64>,
    /// 起始时间（秒）。
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub start_time: Option<f64>,
    /// 结束时间（时基单位）。
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub end: Option<i64>,
    /// 结束时间（秒）。
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub end_time: Option<f64>,
    /// 章节标签（通常含 `title`）。
    pub tags: HashMap<String, String>,
}

impl ChapterInfo {
    /// 章节标题（`tags.title`）。
    pub fn title(&self) -> Option<&str> {
        self.tags.get("title").map(String::as_str)
    }

    /// 章节时长（秒）。
    pub fn duration_seconds(&self) -> Option<f64> {
        let start = self.start_time?;
        let end = self.end_time?;
        let len = end - start;
        (len.is_finite() && len > 0.0).then_some(len)
    }
}

/// 校验不通过时返回的错误（中文可读）。
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// JSON 反序列化失败（通常是命令没加 `-of json` 或媒体损坏）。
    #[error("ffprobe JSON 解析失败（请确认 ffprobe 使用了 `-of json`）：{0}")]
    Json(#[from] serde_json::Error),
    /// 输出为空。
    #[error("ffprobe 输出为空，无法解析媒体信息（请确认 ffprobe 路径正确且文件可读）")]
    Empty,
}

/// 单个包（packet）信息，供比特率可视化/抽流统计使用。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PacketInfo {
    /// 包所属流的全局索引。
    pub stream_index: i32,
    /// 显示时间戳（秒），可能缺失。
    pub pts_time: Option<f64>,
    /// 解码时间戳（秒），可能缺失。
    pub dts_time: Option<f64>,
    /// 包时长（秒），仅正有限值保留。
    pub duration_time: Option<f64>,
    /// 包字节数。
    pub size: u64,
    /// 标志位原始串（如 `K__` / `___`）。
    pub flags: String,
}

impl PacketInfo {
    /// 用于时间轴的时间戳：优先 pts，缺失/非有限回退 dts。
    pub fn timestamp(&self) -> Option<f64> {
        self.pts_time
            .filter(|v| v.is_finite())
            .or_else(|| self.dts_time.filter(|v| v.is_finite()))
    }

    /// 是否为关键帧（flags 含 `K`）。
    pub fn is_keyframe(&self) -> bool {
        self.flags.contains('K')
    }
}

// ---------------------------------------------------------------------------
// 解析入口
// ---------------------------------------------------------------------------

/// 解析 `ffprobe -show_format -show_streams -show_chapters -of json` 的输出。
///
/// 允许 UTF-8 BOM 与缺失的 `streams`/`chapters`；解析完成后补齐派生字段
/// （`fps` / `disposition_default` / 附件 filename+mimetype）。
pub fn parse_media_info_json(text: &str) -> Result<MediaInfo, ProbeError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Err(ProbeError::Empty);
    }
    let mut media: MediaInfo = serde_json::from_str(text)?;
    postprocess_media_info(&mut media);
    Ok(media)
}

/// 把 `avg_frame_rate` / `r_frame_rate` 表达式解析为帧率。
///
/// 支持 `30000/1001` 与纯小数（`23.976`）；`0/0`、`N/A`、分母为 0 返回 `None`。
pub fn parse_rate(rate: &str) -> Option<f64> {
    let rate = rate.trim();
    if rate.is_empty() || rate.eq_ignore_ascii_case("N/A") {
        return None;
    }
    let (num, den) = match rate.split_once('/') {
        Some((num, den)) => (
            num.trim().parse::<f64>().ok()?,
            den.trim().parse::<f64>().ok()?,
        ),
        None => (rate.parse::<f64>().ok()?, 1.0),
    };
    if !num.is_finite() || !den.is_finite() || num <= 0.0 || den <= 0.0 {
        return None;
    }
    let value = num / den;
    (value.is_finite() && value > 0.0).then_some(value)
}

/// 解析 ffprobe `-show_entries format=duration -of default=noprint_wrappers=1:nokey=1`
/// 的 stdout（3FUI `提取FFprobe时长`：逐行 Trim、解析为 Double 且 > 0）。
///
/// 正常输出形如 `3.023000`；空行/`N/A`/非正数/非有限值跳过。
pub fn parse_duration_seconds_stdout(stdout: &str) -> Option<f64> {
    stdout.lines().find_map(|line| {
        let value = line.trim().parse::<f64>().ok()?;
        (value.is_finite() && value > 0.0).then_some(value)
    })
}

/// 从 ffmpeg stderr 的 `Duration: HH:MM:SS.xx` 行解析总时长（秒）。
///
/// 行内不含 `Duration:`、值为 `N/A` 或格式非法时返回 `None`；
/// 支持 `Duration: 01:02:03.456, start: ...` 这类真实输出。
pub fn parse_ffmpeg_duration_line(line: &str) -> Option<f64> {
    let marker = "Duration:";
    let start = line.find(marker)?;
    let rest = &line[start + marker.len()..];
    let candidate = rest.split(',').next()?.trim();
    parse_timecode_hms(candidate)
}

/// 解析 `HH:MM:SS[.fff]` 时间码为秒。
pub fn parse_timecode_hms(text: &str) -> Option<f64> {
    let mut parts = text.trim().split(':');
    let hours = parts.next()?.trim().parse::<u64>().ok()?;
    let minutes = parts.next()?.trim().parse::<u64>().ok()?;
    let seconds = parts.next()?.trim().parse::<f64>().ok()?;
    if parts.next().is_some()
        || minutes >= 60
        || !seconds.is_finite()
        || !(0.0..60.0).contains(&seconds)
    {
        return None;
    }
    Some(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds)
}

/// 流式解析 `-show_packets ... -of compact=p=0:nk=0` 输出。
///
/// 返回惰性迭代器：每行解析一个 [`PacketInfo`]，无法解析（缺 `stream_index`/`size`）的行跳过。
/// 与 3FUI 的差别：没有有效时间戳的包也会产出（时间戳字段为 `None`），
/// 需要时间轴的调用方应使用 [`PacketInfo::timestamp`] 过滤。
pub fn parse_packets_compact<R: BufRead>(reader: R) -> PacketIter<R> {
    PacketIter {
        lines: reader.lines(),
        error: None,
        finished: false,
    }
}

/// [`parse_packets_compact`] 的迭代器；读取错误可通过 [`PacketIter::last_error`] 查询。
#[derive(Debug)]
pub struct PacketIter<R> {
    lines: std::io::Lines<R>,
    error: Option<std::io::Error>,
    finished: bool,
}

impl<R: BufRead> PacketIter<R> {
    /// 迭代结束后读取错误（若有）。`Iterator` 无法返回 `Result`，因此在这里暴露。
    pub fn last_error(&self) -> Option<&std::io::Error> {
        self.error.as_ref()
    }
}

impl<R: BufRead> Iterator for PacketIter<R> {
    type Item = PacketInfo;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        loop {
            match self.lines.next()? {
                Ok(line) => {
                    if let Some(packet) = parse_packet_compact_line(&line) {
                        return Some(packet);
                    }
                }
                Err(err) => {
                    self.error = Some(err);
                    self.finished = true;
                    return None;
                }
            }
        }
    }
}

/// 解析单行 packet compact 输出（`key=value|key=value|...`）。
///
/// - 必需：`stream_index`（整数）、`size`（非负整数），否则返回 `None`。
/// - 可选：`pts_time` / `dts_time`（非有限值视为缺失）、`duration_time`（仅正有限值）、`flags`。
/// - 行尾可能带 `side_data...` 等额外字段（ffprobe 行为），不认识的键忽略。
pub fn parse_packet_compact_line(line: &str) -> Option<PacketInfo> {
    let stream_index = compact_field(line, "stream_index")?.parse::<i32>().ok()?;
    let size = compact_field(line, "size")?.parse::<u64>().ok()?;
    let pts_time = compact_field(line, "pts_time").and_then(parse_finite);
    let dts_time = compact_field(line, "dts_time").and_then(parse_finite);
    let duration_time = compact_field(line, "duration_time")
        .and_then(parse_finite)
        .filter(|value| *value > 0.0);
    let flags = compact_field(line, "flags").unwrap_or("").to_string();
    Some(PacketInfo {
        stream_index,
        pts_time,
        dts_time,
        duration_time,
        size,
        flags,
    })
}

// ---------------------------------------------------------------------------
// MediaInfo / StreamInfo 便利查询
// ---------------------------------------------------------------------------

impl MediaInfo {
    /// 视频流（含封面图）。
    pub fn video_streams(&self) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(|stream| stream.is_video())
    }

    /// 音频流。
    pub fn audio_streams(&self) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(|stream| stream.is_audio())
    }

    /// 字幕流。
    pub fn subtitle_streams(&self) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(|stream| stream.is_subtitle())
    }

    /// 附件流。
    pub fn attachment_streams(&self) -> impl Iterator<Item = &StreamInfo> {
        self.streams.iter().filter(|stream| stream.is_attachment())
    }

    /// 主视频流：优先第一个非封面图的视频流（如 mp3 里的封面不应被当作主视频）。
    pub fn primary_video(&self) -> Option<&StreamInfo> {
        self.video_streams()
            .find(|stream| !stream.is_attached_pic())
            .or_else(|| self.video_streams().next())
    }

    /// 主音频流（第一个音频流）。
    pub fn primary_audio(&self) -> Option<&StreamInfo> {
        self.audio_streams().next()
    }

    /// 媒体总时长（秒）：容器时长优先，缺失时取流时长最大值。
    pub fn duration_seconds(&self) -> Option<f64> {
        self.format
            .duration
            .filter(|value| value.is_finite() && *value > 0.0)
            .or_else(|| {
                self.streams
                    .iter()
                    .filter_map(|stream| stream.duration)
                    .filter(|value| value.is_finite() && *value > 0.0)
                    .fold(None, |max: Option<f64>, value| {
                        Some(max.map_or(value, |m| m.max(value)))
                    })
            })
    }

    /// 媒体总码率（bit/s）：容器码率优先，缺失时由大小/时长估算。
    pub fn bit_rate(&self) -> Option<u64> {
        self.format.bit_rate.or_else(|| {
            let size = self.format.size?;
            let duration = self.duration_seconds()?;
            (duration > 0.0).then(|| (size as f64 * 8.0 / duration).round() as u64)
        })
    }

    /// 容器格式是否为图片（封面用图片容器时避免走编码流程）。
    pub fn is_image_container(&self) -> bool {
        const IMAGE_FORMATS: &[&str] = &[
            "image2",
            "png_pipe",
            "jpeg_pipe",
            "webp_pipe",
            "gif",
            "apng",
            "bmp_pipe",
            "tiff_pipe",
        ];
        self.format
            .format_name
            .split(',')
            .any(|name| IMAGE_FORMATS.contains(&name.trim()))
    }
}

impl StreamInfo {
    /// 是否视频流。
    pub fn is_video(&self) -> bool {
        self.codec_type == "video"
    }

    /// 是否音频流。
    pub fn is_audio(&self) -> bool {
        self.codec_type == "audio"
    }

    /// 是否字幕流。
    pub fn is_subtitle(&self) -> bool {
        self.codec_type == "subtitle"
    }

    /// 是否附件流。
    pub fn is_attachment(&self) -> bool {
        self.codec_type == "attachment"
    }

    /// 是否封面图（视频流 + disposition.attached_pic 或 mp3 式封面）。
    pub fn is_attached_pic(&self) -> bool {
        self.disposition.attached_pic != 0
    }

    /// 是否默认流。
    pub fn is_default(&self) -> bool {
        self.disposition_default || self.disposition.default != 0
    }

    /// 分辨率文本（`320x240`），缺失宽或高时返回 `None`。
    pub fn resolution(&self) -> Option<String> {
        Some(format!("{}x{}", self.width?, self.height?))
    }

    /// 帧率（解析期已计算；这里按需再算一次，供手工构造的实例使用）。
    pub fn frame_rate(&self) -> Option<f64> {
        self.fps
            .or_else(|| self.avg_frame_rate.as_deref().and_then(parse_rate))
            .or_else(|| self.r_frame_rate.as_deref().and_then(parse_rate))
    }

    /// ffmpeg 滤镜链实际看到的显示尺寸。
    ///
    /// ffmpeg 默认按 display matrix 自动旋转：rotation 为 ±90/±270 时交换宽高。
    /// 质量评测的缩放/比对必须使用这个尺寸，否则竖屏视频会因宽高不一致全部失败。
    #[must_use]
    pub fn display_size(&self) -> Option<(u32, u32)> {
        let width = self.width?;
        let height = self.height?;
        let rotation = self
            .side_data_list
            .iter()
            .filter_map(|side_data| side_data.rotation)
            .next()
            .map(|rotation| (rotation.round() as i64).rem_euclid(360))
            .unwrap_or(0);
        if rotation % 180 == 90 {
            Some((height, width))
        } else {
            Some((width, height))
        }
    }
}

// ---------------------------------------------------------------------------
// 内部实现
// ---------------------------------------------------------------------------

/// 解析期补齐派生字段。
fn postprocess_media_info(media: &mut MediaInfo) {
    for stream in &mut media.streams {
        stream.fps = stream
            .avg_frame_rate
            .as_deref()
            .and_then(parse_rate)
            .or_else(|| stream.r_frame_rate.as_deref().and_then(parse_rate));
        stream.disposition_default = stream.disposition.default != 0;
        if stream.is_attachment() {
            stream.attachment_filename = stream.tags.get("filename").cloned();
            stream.attachment_mimetype = stream.tags.get("mimetype").cloned();
        }
    }
}

/// 紧凑格式里查找某个键的值（`|` 分隔、首个 `=` 分隔键值）。
fn compact_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split('|').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        (name == key).then_some(value)
    })
}

/// 解析有限浮点（`N/A`、`nan`、`inf` 返回 `None`）。
fn parse_finite(value: &str) -> Option<f64> {
    let value = value.trim().parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

/// `Option<f64>`：接受 JSON 数字或字符串，`N/A`/空串视为缺失。
fn de_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<JsonScalar>::deserialize(deserializer)? {
        None | Some(JsonScalar::Null) => Ok(None),
        Some(JsonScalar::Str(text)) => match text.trim() {
            "" | "N/A" => Ok(None),
            trimmed => trimmed
                .parse::<f64>()
                .map(Some)
                .map_err(serde::de::Error::custom),
        },
        Some(JsonScalar::Num(num)) => Ok(Some(num)),
    }
}

/// `Option<u64>`：接受 JSON 数字或字符串。
fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<JsonScalar>::deserialize(deserializer)? {
        None | Some(JsonScalar::Null) => Ok(None),
        Some(JsonScalar::Str(text)) => match text.trim() {
            "" | "N/A" => Ok(None),
            trimmed => trimmed
                .parse::<u64>()
                .map(Some)
                .map_err(serde::de::Error::custom),
        },
        Some(JsonScalar::Num(num)) => {
            if num < 0.0 || !num.is_finite() {
                return Ok(None);
            }
            Ok(Some(num.round() as u64))
        }
    }
}

/// `Option<u32>`：接受 JSON 数字或字符串。
fn de_opt_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    de_opt_u64(deserializer)?
        .map(|value| u32::try_from(value).map_err(serde::de::Error::custom))
        .transpose()
}

/// `Option<i64>`：接受 JSON 数字或字符串。
fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<JsonScalar>::deserialize(deserializer)? {
        None | Some(JsonScalar::Null) => Ok(None),
        Some(JsonScalar::Str(text)) => match text.trim() {
            "" | "N/A" => Ok(None),
            trimmed => trimmed
                .parse::<i64>()
                .map(Some)
                .map_err(serde::de::Error::custom),
        },
        Some(JsonScalar::Num(num)) => Ok(Some(num.round() as i64)),
    }
}

/// ffprobe JSON 里"数字可能是字符串"的通用标量。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum JsonScalar {
    Null,
    Str(String),
    Num(f64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_fields_accept_string_and_number() {
        let json = r#"{
            "format": {"duration": "12.5", "size": 100, "bit_rate": "800", "nb_streams": 1},
            "streams": [
                {"index": 0, "codec_type": "video", "width": 1920, "height": 1080,
                 "avg_frame_rate": "24000/1001", "sample_rate": "48000", "channels": 2}
            ]
        }"#;
        let media = parse_media_info_json(json).unwrap();
        assert_eq!(media.format.duration, Some(12.5));
        assert_eq!(media.format.size, Some(100));
        assert_eq!(media.format.bit_rate, Some(800));
        let stream = &media.streams[0];
        let fps = stream.fps.unwrap();
        assert!((fps - 24000.0 / 1001.0).abs() < 1e-12);
        assert_eq!(stream.sample_rate, Some(48_000));
    }

    #[test]
    fn na_strings_become_none() {
        let json = r#"{"format": {"duration": "N/A", "size": "N/A", "bit_rate": "N/A"}}"#;
        let media = parse_media_info_json(json).unwrap();
        assert_eq!(media.format.duration, None);
        assert_eq!(media.format.size, None);
        assert_eq!(media.format.bit_rate, None);
        assert_eq!(media.duration_seconds(), None);
    }

    #[test]
    fn display_size_applies_rotation_side_data() {
        let json = r#"{"streams":[{"index":0,"codec_type":"video","width":1320,"height":2868,"side_data_list":[{"rotation":90}]}]}"#;
        let media = parse_media_info_json(json).expect("解析媒体信息");
        let video = media.primary_video().expect("视频流");
        assert_eq!(video.display_size(), Some((2868, 1320)));
        let json = r#"{"streams":[{"index":0,"codec_type":"video","width":1920,"height":1080,"side_data_list":[{"rotation":-90}]}]}"#;
        let media = parse_media_info_json(json).expect("解析媒体信息");
        assert_eq!(
            media.primary_video().unwrap().display_size(),
            Some((1080, 1920))
        );
        let json = r#"{"streams":[{"index":0,"codec_type":"video","width":1920,"height":1080}]}"#;
        let media = parse_media_info_json(json).expect("解析媒体信息");
        assert_eq!(
            media.primary_video().unwrap().display_size(),
            Some((1920, 1080))
        );
    }

    #[test]
    fn compact_field_parsing_handles_side_data_tail() {
        let line = "stream_index=1|pts_time=0.5|size=10|flags=K__|side_data_type=Skip Samples|x=y";
        assert_eq!(compact_field(line, "stream_index"), Some("1"));
        assert_eq!(compact_field(line, "side_data_type"), Some("Skip Samples"));
        assert_eq!(compact_field(line, "missing"), None);
    }

    #[test]
    fn duration_falls_back_to_streams_and_bitrate_estimate() {
        let json = r#"{"format": {"size": "1000", "duration": "N/A"},
            "streams": [{"index": 0, "codec_type": "video", "duration": "4.0"}]}"#;
        let media = parse_media_info_json(json).unwrap();
        assert_eq!(media.duration_seconds(), Some(4.0));
        assert_eq!(media.bit_rate(), Some(2000));
    }

    #[test]
    fn attached_pic_is_not_primary_video() {
        let json = r#"{"streams": [
            {"index": 0, "codec_type": "video", "disposition": {"attached_pic": 1}},
            {"index": 1, "codec_type": "video"}
        ]}"#;
        let media = parse_media_info_json(json).unwrap();
        assert_eq!(media.primary_video().map(|s| s.index), Some(1));
        assert_eq!(media.video_streams().count(), 2);
    }

    #[test]
    fn timecode_validation() {
        assert_eq!(parse_timecode_hms("00:00:59.999"), Some(59.999));
        assert_eq!(parse_timecode_hms("00:60:00.0"), None);
        assert_eq!(parse_timecode_hms("00:00:60.0"), None);
        assert_eq!(parse_timecode_hms("10:00"), None);
        assert_eq!(parse_timecode_hms("-1:00:00"), None);
        assert_eq!(parse_timecode_hms("N/A"), None);
    }
}
