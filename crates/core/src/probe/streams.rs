//! 3FUI `Form_v6_媒体流选择器` 的 ffprobe 紧凑文本解析与写回。
//!
//! 事实源：`FFmpegFreeUI/界面 v6 参数面板/Form_v6_媒体流选择器.vb:420-616`
//! （`媒体信息解析器`）。这里逐行复刻其行为：
//! - 命令是 3FUI 原样的 `ffprobe -hide_banner <file>`（不是 JSON），文本来自
//!   stderr 与 stdout 的合并（调用方负责 stderr 在前）；
//! - 流行匹配 `Stream #\d+:\d+(?:\[0x..\])?(?:\((\w+)\))?: (Video|Audio|Subtitle): (.+)`；
//! - `title:` / `encoder:` 元数据归属「当前流类型」的最近一条流；
//! - 详情按**括号深度 0 的逗号**切分；视频取像素格式/分辨率/帧率/码率，音频取
//!   声道布局/采样率/码率，字幕只取编码器；
//! - 列表文本/写回格式逐字对齐 `显示流信息` 与 `写回`。
//!
//! 与现有 [`super::StreamInfo`]（ffprobe JSON 模型）不复用：3FUI 选择器解析的是
//! 人类可读文本，字段与展示口径不同。公开类型放在 `probe::streams` 命名空间下，
//! 避免与 JSON 模型重名。

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

/// 选择器支持的流类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StreamKind {
    /// 视频流(`v`)。
    #[default]
    Video,
    /// 音频流(`a`)。
    Audio,
    /// 字幕流(`s`)。
    Subtitle,
}

impl StreamKind {
    /// ffmpeg `-map` 中的类型字母（3FUI `写回` 的 kind 参数）。
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Video => "v",
            Self::Audio => "a",
            Self::Subtitle => "s",
        }
    }

    /// 分组标题（3FUI `添加分组` / 列表分组名，逐字）。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "视频流",
            Self::Audio => "音频流",
            Self::Subtitle => "字幕流",
        }
    }
}

/// 一条选择器流信息（对应 3FUI 媒体信息解析器的三个内部类）。
///
/// 字段命名覆盖 3FUI 属性：`encoder_library` = `编码器库`，`channels` = `声道布局`
/// （ffprobe 文本里的 `stereo`/`5.1` 等布局文本，不是声道数）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamInfo {
    /// 同类型流内序号（0 起，对应 `0:v:<index>`）。
    pub index: usize,
    /// 流类型。
    pub kind: StreamKind,
    /// 流语言（流行 `(eng)` 括号内的值；无则空）。
    pub language: String,
    /// 元数据 `title`（列表底部副行；无则空）。
    pub title: String,
    /// 编码器文本（详情第一段经 `提取带括号内容`，如 `h264 (High)`）。
    pub codec: String,
    /// 元数据 `encoder`（3FUI 解析但选择器列表不展示）。
    pub encoder_library: String,
    /// 视频分辨率（如 `1920x1080`）。
    pub resolution: String,
    /// 视频帧率（已带 `fps` 后缀，如 `30fps`）。
    pub fps: String,
    /// 视频/音频码率（已带 `kbps` 后缀，如 `3000kbps`）。
    pub bitrate: String,
    /// 视频像素格式（3FUI 解析但选择器列表不展示）。
    pub pixel_format: String,
    /// 音频声道布局文本（如 `stereo`、`5.1`、`5.1(side)`）。
    pub channels: String,
    /// 音频采样率（已带 `Hz` 后缀，如 `48000Hz`）。
    pub sample_rate: String,
}

/// 选择器三类流的分组结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamSelectorData {
    /// 视频流。
    pub video: Vec<StreamInfo>,
    /// 音频流。
    pub audio: Vec<StreamInfo>,
    /// 字幕流。
    pub subtitle: Vec<StreamInfo>,
}

impl StreamSelectorData {
    /// 三类流总数。
    #[must_use]
    pub fn stream_count(&self) -> usize {
        self.video.len() + self.audio.len() + self.subtitle.len()
    }

    /// 是否没有任何可选择的流。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stream_count() == 0
    }

    /// 指定类型的分组。
    #[must_use]
    pub fn group(&self, kind: StreamKind) -> &[StreamInfo] {
        match kind {
            StreamKind::Video => &self.video,
            StreamKind::Audio => &self.audio,
            StreamKind::Subtitle => &self.subtitle,
        }
    }
}

/// 解析失败原因（当前只有 3FUI 的「未输出任何信息」分支）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StreamParseError {
    /// 合并后的输出没有任何非空行（3FUI `输出内容.Count = 0`）。
    ///
    /// UI 对应文案：`ffprobe 未输出任何信息`（3FUI 用 IndianRed 列表项显示）。
    #[error("ffprobe 未输出任何信息")]
    EmptyOutput,
}

/// 解析 3FUI `ffprobe -hide_banner <file>` 的合并输出（stderr 在前、stdout 在后）。
///
/// 空输出返回 [`StreamParseError::EmptyOutput`]；输出非空但没有流时返回空的
/// [`StreamSelectorData`]（3FUI 由 UI 追加「未找到可选择的媒体流」）。
pub fn parse_ffprobe_stream_output(text: &str) -> Result<StreamSelectorData, StreamParseError> {
    // 3FUI：`Split({vbCrLf, vbLf, vbCr}, RemoveEmptyEntries)`。
    let lines: Vec<&str> = text
        .split(['\r', '\n'])
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return Err(StreamParseError::EmptyOutput);
    }

    let mut data = StreamSelectorData::default();
    let mut current_kind: Option<StreamKind> = None;

    for raw_line in lines {
        let line = raw_line.trim();

        if let Some(captures) = stream_regex().captures(line) {
            let language = captures
                .get(1)
                .map(|group| group.as_str().to_owned())
                .unwrap_or_default();
            let kind = match &captures[2] {
                "Video" => StreamKind::Video,
                "Audio" => StreamKind::Audio,
                "Subtitle" => StreamKind::Subtitle,
                _ => continue,
            };
            let details = &captures[3];
            let mut info = match kind {
                StreamKind::Video => parse_video_stream(details, &language),
                StreamKind::Audio => parse_audio_stream(details, &language),
                StreamKind::Subtitle => parse_subtitle_stream(details, &language),
            };
            info.index = match kind {
                StreamKind::Video => data.video.len(),
                StreamKind::Audio => data.audio.len(),
                StreamKind::Subtitle => data.subtitle.len(),
            };
            current_kind = Some(kind);
            match kind {
                StreamKind::Video => data.video.push(info),
                StreamKind::Audio => data.audio.push(info),
                StreamKind::Subtitle => data.subtitle.push(info),
            }
            continue;
        }

        if let Some(captures) = title_regex().captures(line) {
            let title = captures[1].trim().to_owned();
            match current_kind {
                Some(StreamKind::Video) => {
                    if let Some(stream) = data.video.last_mut() {
                        stream.title = title;
                    }
                }
                Some(StreamKind::Audio) => {
                    if let Some(stream) = data.audio.last_mut() {
                        stream.title = title;
                    }
                }
                Some(StreamKind::Subtitle) => {
                    if let Some(stream) = data.subtitle.last_mut() {
                        stream.title = title;
                    }
                }
                None => {}
            }
        }

        if let Some(captures) = encoder_regex().captures(line) {
            let encoder = captures[1].trim().to_owned();
            match current_kind {
                Some(StreamKind::Video) => {
                    if let Some(stream) = data.video.last_mut() {
                        stream.encoder_library = encoder;
                    }
                }
                Some(StreamKind::Audio) => {
                    if let Some(stream) = data.audio.last_mut() {
                        stream.encoder_library = encoder;
                    }
                }
                Some(StreamKind::Subtitle) => {
                    if let Some(stream) = data.subtitle.last_mut() {
                        stream.encoder_library = encoder;
                    }
                }
                None => {}
            }
        }
    }

    Ok(data)
}

/// 3FUI `显示流信息` 的视频列表文本。
///
/// `{文件索引}:v:{i}  [lang] codec | 分辨率 | 帧率 | 比特率`；空的段不追加。
#[must_use]
pub fn format_video_item(file_index: &str, index: usize, info: &StreamInfo) -> String {
    let mut text = format!(
        "{file_index}:v:{index}  {}{}",
        language_prefix(&info.language),
        info.codec
    );
    append_segment(&mut text, &info.resolution);
    append_segment(&mut text, &info.fps);
    append_segment(&mut text, &info.bitrate);
    text
}

/// 3FUI `显示流信息` 的音频列表文本。
///
/// `{文件索引}:a:{i}  [lang] codec | 声道布局 | 采样率 | 比特率`；空的段不追加。
#[must_use]
pub fn format_audio_item(file_index: &str, index: usize, info: &StreamInfo) -> String {
    let mut text = format!(
        "{file_index}:a:{index}  {}{}",
        language_prefix(&info.language),
        info.codec
    );
    append_segment(&mut text, &info.channels);
    append_segment(&mut text, &info.sample_rate);
    append_segment(&mut text, &info.bitrate);
    text
}

/// 3FUI `显示流信息` 的字幕列表文本（仅 `{文件索引}:s:{i}  [lang] codec`）。
#[must_use]
pub fn format_subtitle_item(file_index: &str, index: usize, info: &StreamInfo) -> String {
    format!(
        "{file_index}:s:{index}  {}{}",
        language_prefix(&info.language),
        info.codec
    )
}

/// 按流类型格式化列表文本。
#[must_use]
pub fn format_stream_item(
    file_index: &str,
    index: usize,
    kind: StreamKind,
    info: &StreamInfo,
) -> String {
    match kind {
        StreamKind::Video => format_video_item(file_index, index, info),
        StreamKind::Audio => format_audio_item(file_index, index, info),
        StreamKind::Subtitle => format_subtitle_item(file_index, index, info),
    }
}

/// 3FUI `解析已选`：把当前文本解析为「已选索引集合 + 是否全选」。
///
/// - 以英文逗号分隔、去空、`trim`、转小写；
/// - `0:v` 或 `0:v?`(`file_index:kind` / `file_index:kind?`)表示全选；
/// - 其他项只取最后一个冒号后的整数（与 3FUI `tail = s.Split(":"c).LastOrDefault` 一致），
///   不校验文件索引前缀；无法解析为无符号整数的项忽略。
#[must_use]
pub fn parse_selection(value: &str, file_index: &str, kind: StreamKind) -> (HashSet<usize>, bool) {
    let mut selected = HashSet::new();
    let mut all_selected = false;
    if value.trim().is_empty() {
        return (selected, all_selected);
    }
    let all_marker = format!("{file_index}:{}", kind.code());
    let all_marker_optional = format!("{all_marker}?");
    for raw in value.split(',') {
        let item = raw.trim().to_lowercase();
        if item.is_empty() {
            continue;
        }
        if item == all_marker || item == all_marker_optional {
            all_selected = true;
            continue;
        }
        if let Some(tail) = item.split(':').next_back() {
            if let Ok(index) = tail.parse::<usize>() {
                selected.insert(index);
            }
        }
    }
    (selected, all_selected)
}

/// 3FUI `写回`：把勾选的同类流索引拼成 `0:v:0,0:v:1`（空集合返回空字符串）。
#[must_use]
pub fn build_selection(file_index: &str, kind: StreamKind, checked: &[usize]) -> String {
    checked
        .iter()
        .map(|index| format!("{file_index}:{}:{index}", kind.code()))
        .collect::<Vec<_>>()
        .join(",")
}

fn language_prefix(language: &str) -> String {
    if language.is_empty() {
        String::new()
    } else {
        format!("[{language}] ")
    }
}

fn append_segment(text: &mut String, value: &str) {
    if !value.is_empty() {
        text.push_str(" | ");
        text.push_str(value);
    }
}

fn stream_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"Stream #\d+:\d+(?:\[0x[0-9a-fA-F]+\])?(?:\((\w+)\))?: (Video|Audio|Subtitle): (.+)",
        )
        .expect("3FUI 流行正则必须可编译")
    })
}

fn title_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^\s*title\s*:\s*(.+)$").expect("3FUI title 正则必须可编译")
    })
}

fn encoder_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^\s*encoder\s*:\s*(.+)$").expect("3FUI encoder 正则必须可编译")
    })
}

fn pixel_format_start_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^(yuv|rgb|bgr|gray|p0|nv)\w*").expect("3FUI 像素格式正则必须可编译")
    })
}

fn resolution_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(\d{2,5}x\d{2,5})").expect("3FUI 分辨率正则必须可编译"))
}

fn fps_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"([\d.]+)\s*fps").expect("3FUI 帧率正则必须可编译"))
}

fn bitrate_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)(\d+)\s*kb/s(?:\s*\([^)]*\))?").expect("3FUI 比特率正则必须可编译")
    })
}

fn sample_rate_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"(\d+)\s*Hz").expect("3FUI 采样率正则必须可编译"))
}

/// 声道布局判定：`mono` / `stereo` / 数字布局(`5.1`)/ 带括号侧置布局（`5.1(side)`、`7.1(side)`）。
///
/// 整段锚定，避免把 `48000 Hz`、`fltp`、`aac (LC)` 等普通详情文本误判为声道布局；
/// 大小写不敏感（真实 ffprobe 输出 `5.1(side)`，个别版本/自定义输出可能出现大写）。
fn channel_layout_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?i)^(mono|stereo|[\d.]+|[a-z0-9.]+\(side\))$")
            .expect("3FUI 声道布局正则必须可编译")
    })
}

fn bracketed_prefix_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"^(\w+(?:\s*\([^)]*\))?)").expect("3FUI 编码器文本正则必须可编译")
    })
}

fn parse_video_stream(details: &str, language: &str) -> StreamInfo {
    let mut info = StreamInfo {
        kind: StreamKind::Video,
        language: language.to_owned(),
        ..StreamInfo::default()
    };
    let parts = split_stream_details(details);
    if let Some(first) = parts.first() {
        info.codec = extract_parenthesized(first);
    }
    for part in &parts {
        let part = part.trim();
        if pixel_format_start_regex().is_match(part) {
            info.pixel_format = extract_parenthesized(part);
        }
        if let Some(captures) = resolution_regex().captures(part) {
            if info.resolution.is_empty() {
                info.resolution = captures[1].to_owned();
            }
        }
        if let Some(captures) = fps_regex().captures(part) {
            if let Ok(value) = captures[1].parse::<f64>() {
                if value.is_finite() {
                    // 3FUI：CInt(Math.Round（帧率值）)（.NET 默认银行家舍入）。
                    info.fps = format!("{}fps", value.round_ties_even() as i64);
                }
            }
        }
        if let Some(captures) = bitrate_regex().captures(part) {
            info.bitrate = format!("{}kbps", &captures[1]);
        }
    }
    info
}

fn parse_audio_stream(details: &str, language: &str) -> StreamInfo {
    let mut info = StreamInfo {
        kind: StreamKind::Audio,
        language: language.to_owned(),
        ..StreamInfo::default()
    };
    let parts = split_stream_details(details);
    if let Some(first) = parts.first() {
        info.codec = extract_parenthesized(first);
    }
    for part in &parts {
        let part = part.trim();
        if let Some(captures) = sample_rate_regex().captures(part) {
            info.sample_rate = format!("{}Hz", &captures[1]);
        }
        if channel_layout_regex().is_match(part) {
            info.channels = part.to_owned();
        }
        if let Some(captures) = bitrate_regex().captures(part) {
            info.bitrate = format!("{}kbps", &captures[1]);
        }
    }
    info
}

fn parse_subtitle_stream(details: &str, language: &str) -> StreamInfo {
    let mut info = StreamInfo {
        kind: StreamKind::Subtitle,
        language: language.to_owned(),
        ..StreamInfo::default()
    };
    let parts = split_stream_details(details);
    if let Some(first) = parts.first() {
        info.codec = extract_parenthesized(first);
    }
    info
}

/// 3FUI `分割流详情`：只在括号深度 0 的逗号处切分；保留原顺序。
fn split_stream_details(details: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    for ch in details.chars() {
        match ch {
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth -= 1;
                current.push(ch);
            }
            ',' if depth == 0 => {
                if !current.is_empty() {
                    result.push(current.trim().to_owned());
                    current.clear();
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        result.push(current.trim().to_owned());
    }
    result
}

/// 3FUI `提取带括号内容`：取开头的 `\w+`（可跟一组括号），否则回退到逗号/空格前首段。
fn extract_parenthesized(input: &str) -> String {
    let input = input.trim();
    if let Some(captures) = bracketed_prefix_regex().captures(input) {
        return captures[1].trim().to_owned();
    }
    input
        .split([',', ' '])
        .next()
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3FUI 媒体信息解析器的代表性多流输出（含语言、标题、HDR 多轨）。
    const MULTI_STREAM: &str = r#"Input #0, matroska,webm, from '/media/demo.mkv':
  Metadata:
    ENCODER         : Lavf62.12.100
  Duration: 00:01:23.45, start: 0.000000, bitrate: 12000 kb/s
  Stream #0:0(eng): Video: h264 (High), yuv420p(tv, progressive), 1920x1080, 23.98 fps, 24 tbr, 1k tbn
    Metadata:
      title           : 正片
      encoder         : Lavc62.12.100 libx264
  Stream #0:1(jpn): Video: hevc (Main 10), yuv420p10le(tv, bt2020nc/bt2020/smpte2084), 3840x2160 [SAR 1:1 DAR 16:9], 59.94 fps, 59.94 tbr
    Metadata:
      title           : HDR 演示
      encoder         : Lavc62.12.100 libx265
  Stream #0:2(eng): Audio: aac (LC), 48000 Hz, 5.1, fltp, 640 kb/s (default)
    Metadata:
      title           : 英语 5.1
      encoder         : Lavc62.12.100 aac
  Stream #0:3(chi): Audio: ac3, 44100 Hz, stereo, fltp, 192 kb/s
    Metadata:
      title           : 国语
      encoder         : Lavc62.12.100 ac3
  Stream #0:4(eng): Subtitle: subrip
    Metadata:
      title           : English
      encoder         : Lavc62.12.100 subrip
  Stream #0:5(chi): Subtitle: ass (ssa)
    Metadata:
      title           : 简体中文
      encoder         : Lavc62.12.100 ass
"#;

    #[test]
    fn parses_multi_stream_fixture() {
        let data = parse_ffprobe_stream_output(MULTI_STREAM).expect("应解析多流输出");
        assert_eq!(data.video.len(), 2);
        assert_eq!(data.audio.len(), 2);
        assert_eq!(data.subtitle.len(), 2);
        assert_eq!(data.stream_count(), 6);

        let video = &data.video[0];
        assert_eq!(video.index, 0);
        assert_eq!(video.kind, StreamKind::Video);
        assert_eq!(video.language, "eng");
        assert_eq!(video.codec, "h264 (High)");
        assert_eq!(video.pixel_format, "yuv420p(tv, progressive)");
        assert_eq!(video.resolution, "1920x1080");
        assert_eq!(video.fps, "24fps");
        assert_eq!(video.title, "正片");
        assert_eq!(video.encoder_library, "Lavc62.12.100 libx264");

        let hdr = &data.video[1];
        assert_eq!(hdr.language, "jpn");
        assert_eq!(hdr.codec, "hevc (Main 10)");
        assert_eq!(hdr.resolution, "3840x2160");
        assert_eq!(hdr.fps, "60fps");
        assert_eq!(hdr.title, "HDR 演示");
        assert!(hdr.pixel_format.starts_with("yuv420p10le"));

        let audio = &data.audio[0];
        assert_eq!(audio.index, 0);
        assert_eq!(audio.kind, StreamKind::Audio);
        assert_eq!(audio.language, "eng");
        assert_eq!(audio.codec, "aac (LC)");
        assert_eq!(audio.channels, "5.1");
        assert_eq!(audio.sample_rate, "48000Hz");
        assert_eq!(audio.bitrate, "640kbps");
        assert_eq!(audio.title, "英语 5.1");

        let subtitle = &data.subtitle[1];
        assert_eq!(subtitle.index, 1);
        assert_eq!(subtitle.kind, StreamKind::Subtitle);
        assert_eq!(subtitle.language, "chi");
        assert_eq!(subtitle.codec, "ass (ssa)");
        assert_eq!(subtitle.title, "简体中文");

        // 平铺索引：视频 2、音频 2、字幕 2。
        let audio1 = &data.audio[1];
        assert_eq!(audio1.index, 1);
        assert_eq!(audio1.channels, "stereo");
        assert_eq!(audio1.sample_rate, "44100Hz");
        assert_eq!(audio1.bitrate, "192kbps");
    }

    #[test]
    fn parser_matches_3fui_quirks() {
        // title/encoder 归属「当前流类型」的最近一条流（跨分组后不会回到旧流）。
        let text = "\
Stream #0:0: Video: h264, 100x100, 30 fps
    title           : 甲
Stream #0:1: Audio: aac, 48000 Hz, stereo
    title           : 乙
    encoder         : enc-audio
Stream #0:2: Subtitle: subrip
    title           : 丙
";
        let data = parse_ffprobe_stream_output(text).unwrap();
        assert_eq!(data.video[0].title, "甲");
        assert_eq!(data.audio[0].title, "乙");
        assert_eq!(data.audio[0].encoder_library, "enc-audio");
        assert_eq!(data.subtitle[0].title, "丙");

        // 语言括号 / 0x 前缀 / 无语言都能匹配。
        let text = "\
Stream #0:0[0x1](und): Video: av1 (libdav1d) (Main), yuv420p10le, 2868x1320, 60 fps
Stream #0:1: Audio: aac (LC), 44100 Hz, stereo, fltp
";
        let data = parse_ffprobe_stream_output(text).unwrap();
        assert_eq!(data.video[0].language, "und");
        assert_eq!(data.video[0].codec, "av1 (libdav1d)");
        assert_eq!(data.video[0].pixel_format, "yuv420p10le");
        assert_eq!(data.video[0].fps, "60fps");
        assert_eq!(data.audio[0].language, "");
    }

    #[test]
    fn empty_output_is_error_no_streams_is_empty_data() {
        assert_eq!(
            parse_ffprobe_stream_output(""),
            Err(StreamParseError::EmptyOutput)
        );
        assert_eq!(
            parse_ffprobe_stream_output("\r\n\n\r"),
            Err(StreamParseError::EmptyOutput)
        );
        let data = parse_ffprobe_stream_output("Input #0, matroska\n  Duration: 1.0\n")
            .expect("非空输出但无流");
        assert!(data.is_empty());
        assert_eq!(data.stream_count(), 0);
    }

    #[test]
    fn formats_video_item_segment_by_segment() {
        let mut info = StreamInfo {
            codec: "h264 (High)".to_owned(),
            language: "eng".to_owned(),
            ..StreamInfo::default()
        };
        assert_eq!(format_video_item("0", 0, &info), "0:v:0  [eng] h264 (High)");
        info.resolution = "1920x1080".to_owned();
        assert_eq!(
            format_video_item("0", 0, &info),
            "0:v:0  [eng] h264 (High) | 1920x1080"
        );
        info.fps = "30fps".to_owned();
        assert_eq!(
            format_video_item("0", 0, &info),
            "0:v:0  [eng] h264 (High) | 1920x1080 | 30fps"
        );
        info.bitrate = "3000kbps".to_owned();
        assert_eq!(
            format_video_item("0", 1, &info),
            "0:v:1  [eng] h264 (High) | 1920x1080 | 30fps | 3000kbps"
        );
        let bare = StreamInfo {
            codec: "hevc".to_owned(),
            ..StreamInfo::default()
        };
        assert_eq!(format_video_item("1", 2, &bare), "1:v:2  hevc");
    }

    #[test]
    fn formats_audio_and_subtitle_items_like_3fui() {
        let audio = StreamInfo {
            kind: StreamKind::Audio,
            codec: "aac (LC)".to_owned(),
            language: "jpn".to_owned(),
            channels: "stereo".to_owned(),
            sample_rate: "48000Hz".to_owned(),
            bitrate: "192kbps".to_owned(),
            ..StreamInfo::default()
        };
        assert_eq!(
            format_audio_item("0", 0, &audio),
            "0:a:0  [jpn] aac (LC) | stereo | 48000Hz | 192kbps"
        );
        let subtitle = StreamInfo {
            kind: StreamKind::Subtitle,
            codec: "subrip".to_owned(),
            ..StreamInfo::default()
        };
        assert_eq!(format_subtitle_item("0", 1, &subtitle), "0:s:1  subrip");
        assert_eq!(
            format_stream_item("0", 0, StreamKind::Audio, &audio),
            "0:a:0  [jpn] aac (LC) | stereo | 48000Hz | 192kbps"
        );
    }

    #[test]
    fn parses_and_builds_selections_like_3fui() {
        let (selected, all) = parse_selection("", "0", StreamKind::Video);
        assert!(selected.is_empty());
        assert!(!all);

        let (selected, all) = parse_selection("0:v", "0", StreamKind::Video);
        assert!(selected.is_empty());
        assert!(all);

        let (selected, all) = parse_selection(" 0:V? ", "0", StreamKind::Video);
        assert!(all);
        assert!(selected.is_empty());

        let (selected, all) = parse_selection(
            "0:v:0, 0:v:2,1:v:1 , 0:v:2,bogus,0:v:",
            "0",
            StreamKind::Video,
        );
        assert!(!all);
        assert_eq!(selected, HashSet::from([0, 1, 2]));

        // 3FUI 不校验文件索引前缀，只取最后一段整数。
        let (selected, _) = parse_selection("9:a:3", "0", StreamKind::Audio);
        assert_eq!(selected, HashSet::from([3]));

        assert_eq!(
            build_selection("0", StreamKind::Video, &[0, 2]),
            "0:v:0,0:v:2"
        );
        assert_eq!(build_selection("0", StreamKind::Audio, &[]), "");
        assert_eq!(build_selection("2", StreamKind::Subtitle, &[1]), "2:s:1");
    }

    /// t49 回归：真实 ac3 `5.1(side)` 声道布局不得为空。
    ///
    /// 真实 ffprobe 对 sample 的 compact 字段是 `channels=6|channel_layout=5.1(side)`；
    /// 选择器消费的 `ffprobe -hide_banner` 文本行把同一布局写成 `5.1(side)`。
    /// 旧正则只接受 `[a-z]+\(side\)`，数字布局 + `(side)` 会漏掉（声道显示为空）。
    #[test]
    fn parses_real_ac3_51_side_channel_layout() {
        // 真实 ffprobe compact 字段(`-of compact`)：channels=6 + channel_layout=5.1(side)。
        let compact = "channels=6|channel_layout=5.1(side)";
        let layout = compact
            .split('|')
            .find_map(|field| field.strip_prefix("channel_layout="))
            .expect("compact 行应包含 channel_layout 字段");
        assert_eq!(layout, "5.1(side)");
        assert!(
            channel_layout_regex().is_match(layout),
            "真实 compact 布局字段 {layout} 必须被识别（不得返回空声道）"
        );

        // 选择器实际解析的 ffprobe 文本行（与 compact 行是同一流）。
        let text = "\
Stream #0:1(jpn): Audio: ac3, 48000 Hz, 5.1(side), fltp, 384 kb/s
    title           : 日语 5.1(side)
";
        let data = parse_ffprobe_stream_output(text).expect("应解析 ac3 5.1(side) 文本");
        assert_eq!(data.audio.len(), 1);
        assert_eq!(
            data.audio[0].channels, "5.1(side)",
            "ac3 5.1(side) 声道布局不得为空"
        );
        assert_eq!(data.audio[0].sample_rate, "48000Hz");
        assert_eq!(data.audio[0].codec, "ac3");
        assert_eq!(data.audio[0].language, "jpn");

        // 7.1(side) 与大小写变体同样支持。
        let text = "Stream #0:2: Audio: eac3, 48000 Hz, 7.1(SIDE), fltp, 640 kb/s\n";
        let data = parse_ffprobe_stream_output(text).expect("应解析 7.1(SIDE)");
        assert_eq!(data.audio[0].channels, "7.1(SIDE)");
    }

    /// 声道布局正则只匹配整段布局文本，不得把普通详情误判为声道。
    #[test]
    fn channel_layout_regex_matches_layouts_but_not_plain_text() {
        for layout in [
            "mono",
            "stereo",
            "5.1",
            "7.1",
            "5.1(side)",
            "7.1(side)",
            "5.1(SIDE)",
        ] {
            assert!(channel_layout_regex().is_match(layout), "应匹配 {layout}");
        }
        for plain in [
            "48000 Hz",
            "fltp",
            "384 kb/s",
            "aac (LC)",
            "5.1 side",
            "side",
            "5.1(side) extra",
        ] {
            assert!(
                !channel_layout_regex().is_match(plain),
                "不应误匹配普通文本 {plain}"
            );
        }
    }
}
