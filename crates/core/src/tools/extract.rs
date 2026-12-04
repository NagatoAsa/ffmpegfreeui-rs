//! 抽流工具（Task 34）：从容器中抽取单条视频/音频/字幕/附件流。
//!
//! 对照 3FUI `Form_v6_集成工具_抽流.vb`：
//! - 普通流：`ffmpeg -hide_banner -nostdin -i "<src>" -map 0:<globalIndex> -c copy
//!   -map_metadata -1 "<out>" -y`；
//! - mov_text 字幕例外：`-c:s srt`（其余容器兼容策略由 `encoder::container` 提供映射表）；
//! - 附件：`ffmpeg -hide_banner -nostdin -y -dump_attachment:t:<typeIndex> "<out>"
//!   -i "<src>" -t 0 -f null -`（只写附件字节，不重新封装）；
//! - 自动命名：`源_类型短名{类型序号}_{编码器}.扩展名`（3FUI `获取自动文件名`；
//!   类型短名 `v/a/s/t`，序号 0 起）；附件用原文件名；
//! - 扩展名映射：视频/音频/字幕查 `encoder::container` 的编码器→扩展名表，附件优先原扩展名，
//!   其次 MIME 表，兜底 `.bin`。
//!
//! 输出不能覆盖源文件（返回 [`ToolError`]）。

use std::path::Path;

use crate::encoder::container;
use crate::probe::{MediaInfo, StreamInfo};

use super::{file_stem, path_arg, ToolCommand, ToolError, ToolProgram};

/// 抽流类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractKind {
    /// 视频流。
    Video,
    /// 音频流。
    Audio,
    /// 字幕流。
    Subtitle,
    /// 附件流。
    Attachment,
    /// 其他/数据流。
    Other,
}

impl ExtractKind {
    /// 中文名（UI 展示用）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "视频流",
            Self::Audio => "音频流",
            Self::Subtitle => "字幕流",
            Self::Attachment => "附件",
            Self::Other => "数据流",
        }
    }
}

/// 抽流目标：流信息 + 该类型内序号（`-map 0:v:N` / `-dump_attachment:t:N` 用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractTarget {
    /// 流信息（来自 ffprobe）。
    pub stream: StreamInfo,
    /// 同类型内序号（0 起）。
    pub type_index: usize,
}

impl ExtractTarget {
    /// 从媒体信息按全局流索引定位抽流目标。
    pub fn from_media(media: &MediaInfo, global_index: usize) -> Option<Self> {
        let stream = media
            .streams
            .iter()
            .find(|stream| stream.index as usize == global_index)?
            .clone();
        let type_index = super::type_index_of(media, global_index)?;
        Some(Self { stream, type_index })
    }

    /// 抽流类型。
    pub fn kind(&self) -> ExtractKind {
        match self.stream.codec_type.as_str() {
            "video" => ExtractKind::Video,
            "audio" => ExtractKind::Audio,
            "subtitle" => ExtractKind::Subtitle,
            "attachment" => ExtractKind::Attachment,
            _ => ExtractKind::Other,
        }
    }
}

/// 构造抽流命令。
pub fn build_extract_command(
    source: &Path,
    target: &ExtractTarget,
    output: &Path,
) -> Result<ToolCommand, ToolError> {
    let source_text = path_arg(source);
    let output_text = path_arg(output);
    if source_text == output_text {
        return Err(ToolError::InvalidArgument(format!(
            "输出文件不能覆盖源文件：{}",
            source.display()
        )));
    }
    if source.as_os_str().is_empty() {
        return Err(ToolError::InvalidArgument("源文件路径为空".to_string()));
    }
    if output.as_os_str().is_empty() {
        return Err(ToolError::InvalidArgument("输出文件路径为空".to_string()));
    }
    let global_index = target.stream.index;
    let mut argv: Vec<String> = vec!["-hide_banner".to_string(), "-nostdin".to_string()];
    let description = match target.kind() {
        ExtractKind::Attachment => {
            argv.push("-y".to_string());
            argv.push(format!("-dump_attachment:t:{}", target.type_index));
            argv.push(output_text.clone());
            argv.push("-i".to_string());
            argv.push(source_text.clone());
            argv.extend([
                "-t".to_string(),
                "0".to_string(),
                "-f".to_string(),
                "null".to_string(),
                "-".to_string(),
            ]);
            format!(
                "抽流：附件「{}」→ {}",
                target
                    .stream
                    .attachment_filename
                    .as_deref()
                    .unwrap_or("(未命名)"),
                output.display()
            )
        }
        ExtractKind::Subtitle if is_mov_text(target) => {
            argv.extend([
                "-i".to_string(),
                source_text.clone(),
                "-map".to_string(),
                format!("0:{global_index}"),
                "-c:s".to_string(),
                "srt".to_string(),
                "-map_metadata".to_string(),
                "-1".to_string(),
                output_text.clone(),
                "-y".to_string(),
            ]);
            format!(
                "抽流：{} {}（mov_text → srt）→ {}",
                target.kind().label(),
                global_index,
                output.display()
            )
        }
        _ => {
            argv.extend([
                "-i".to_string(),
                source_text.clone(),
                "-map".to_string(),
                format!("0:{global_index}"),
                "-c".to_string(),
                "copy".to_string(),
                "-map_metadata".to_string(),
                "-1".to_string(),
                output_text.clone(),
                "-y".to_string(),
            ]);
            format!(
                "抽流：{} {} → {}",
                target.kind().label(),
                global_index,
                output.display()
            )
        }
    };
    Ok(ToolCommand::new(
        ToolProgram::Ffmpeg,
        argv,
        description,
        Some(output.to_path_buf()),
    ))
}

/// 该流是否为 mov_text 字幕（抽流时转为 srt）。
fn is_mov_text(target: &ExtractTarget) -> bool {
    target.kind() == ExtractKind::Subtitle
        && target
            .stream
            .codec_name
            .as_deref()
            .is_some_and(|codec| codec.eq_ignore_ascii_case("mov_text"))
}

/// 推荐输出扩展名（不带点），按 research §抽流 的规则：
///
/// - 视频/音频/字幕查 `encoder::container` 映射表；
/// - 附件优先原文件名扩展名，其次 MIME 表，兜底 `bin`；
/// - 未知/其他 → `bin`。
pub fn suggest_extension(stream: &StreamInfo) -> String {
    match stream.codec_type.as_str() {
        "video" => {
            container::video_ext_for_codec(stream.codec_name.as_deref().unwrap_or("")).to_string()
        }
        "audio" => {
            container::audio_ext_for_codec(stream.codec_name.as_deref().unwrap_or("")).to_string()
        }
        "subtitle" => container::subtitle_ext_for_codec(stream.codec_name.as_deref().unwrap_or(""))
            .to_string(),
        "attachment" => suggest_attachment_extension(stream),
        _ => "bin".to_string(),
    }
}

/// 附件推荐扩展名：原文件名扩展名 > MIME 表 > `bin`。
pub fn suggest_attachment_extension(stream: &StreamInfo) -> String {
    if let Some(filename) = &stream.attachment_filename {
        // 只认文件名里真实存在的 `.ext`；无点文件名（如 `font`）不是扩展名。
        let file_name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
        if let Some((_, extension)) = file_name.rsplit_once('.') {
            let extension = extension.trim().to_ascii_lowercase();
            if !extension.is_empty() {
                return extension;
            }
        }
    }
    if let Some(mimetype) = &stream.attachment_mimetype {
        if let Some(extension) = container::attachment_ext_for_mime(mimetype) {
            return extension.to_string();
        }
    }
    "bin".to_string()
}

/// 建议输出文件名（3FUI `获取自动文件名`）。
///
/// 普通流：`源_类型短名{类型序号}_{编码器}.扩展名`，例如 `sample_a0_aac.aac`；
/// 附件优先使用原文件名（无扩展名时补建议扩展名）。
pub fn suggest_output_name(source: &Path, target: &ExtractTarget) -> String {
    if target.kind() == ExtractKind::Attachment {
        if let Some(filename) = &target.stream.attachment_filename {
            let name = sanitize_file_name(
                filename
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(filename.as_str()),
            );
            if !name.is_empty() {
                if std::path::Path::new(&name).extension().is_none() {
                    return format!("{name}.{}", suggest_extension(&target.stream));
                }
                return name;
            }
        }
    }
    let stem = sanitize_file_name(&file_stem(source));
    let type_name = match target.kind() {
        ExtractKind::Video => "v",
        ExtractKind::Audio => "a",
        ExtractKind::Subtitle => "s",
        ExtractKind::Attachment => "t",
        ExtractKind::Other => "x",
    };
    let codec = sanitize_file_name(
        &target
            .stream
            .codec_name
            .as_deref()
            .map(normalize_codec_name)
            .filter(|codec| !codec.is_empty())
            .unwrap_or_else(|| "unknown".to_string()),
    );
    format!(
        "{stem}_{type_name}{}_{codec}.{}",
        target.type_index,
        suggest_extension(&target.stream)
    )
}

/// 规范化编码器名（3FUI `规范化编码器`）：取第一个空格/括号/逗号前，转小写。
pub fn normalize_codec_name(codec: &str) -> String {
    let value = codec.trim().to_ascii_lowercase();
    if value.is_empty() {
        return String::new();
    }
    let end = value
        .find([' ', '(', ','])
        .filter(|index| *index > 0)
        .unwrap_or(value.len());
    value[..end].trim().to_string()
}

/// 文件名清理（3FUI `清理文件名`：Windows 非法字符 → `_`）。
pub fn sanitize_file_name(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                ch
            }
        })
        .collect()
}

/// 从 ffmpeg stderr 文本中解析最后一条 `time=HH:MM:SS.xx`（抽流进度用）。
pub fn parse_progress_time(text: &str) -> Option<f64> {
    let mut latest = None;
    let mut rest = text;
    while let Some(position) = rest.find("time=") {
        rest = &rest[position + "time=".len()..];
        let token: String = rest
            .chars()
            .take_while(|ch| ch.is_ascii_digit() || matches!(ch, ':' | '.'))
            .collect();
        if let Some(seconds) = parse_clock_time(&token) {
            latest = Some(seconds);
        }
    }
    latest
}

/// `HH:MM:SS(.ms)` → 秒。
fn parse_clock_time(text: &str) -> Option<f64> {
    let mut parts = text.split(':');
    let hours = parts.next()?.parse::<f64>().ok()?;
    let minutes = parts.next()?.parse::<f64>().ok()?;
    let seconds = parts.next()?.parse::<f64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let value = hours * 3600.0 + minutes * 60.0 + seconds;
    (value.is_finite() && value >= 0.0).then_some(value)
}

/// 抽流总进度百分比：文件序号 + 当前文件时间 / 总时长，按文件数均分。
pub fn extract_percent(
    file_index: usize,
    file_count: usize,
    elapsed_seconds: Option<f64>,
    duration_seconds: f64,
) -> f64 {
    if file_count == 0 {
        return 0.0;
    }
    let within = elapsed_seconds
        .filter(|_| duration_seconds > 0.0)
        .map(|elapsed| (elapsed / duration_seconds).clamp(0.0, 1.0))
        .unwrap_or(0.0);
    (((file_index as f64 + within) / file_count as f64) * 100.0).clamp(0.0, 100.0)
}

/// 抽流参数检查，返回中文警告（空 Vec = 无问题）。
pub fn validate_extract(source: &Path, target: &ExtractTarget, output: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    if path_arg(source) == path_arg(output) {
        warnings.push("输出文件不能覆盖源文件".to_string());
    }
    if target.kind() == ExtractKind::Other {
        warnings.push(format!(
            "流 {} 是数据流（{}），抽流结果可能无法直接播放",
            target.stream.index, target.stream.codec_type
        ));
    }
    let extension = container::normalize_extension(&output.to_string_lossy());
    if extension.is_empty() {
        warnings.push("输出文件缺少扩展名，建议补上（如 .h264/.aac/.srt/.bin）".to_string());
    }
    warnings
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

    #[test]
    fn extract_video_command_copies_stream() {
        let media = media("probe_media_info.json");
        let target = ExtractTarget::from_media(&media, 0).expect("视频流 0 应存在");
        assert_eq!(target.kind(), ExtractKind::Video);
        assert_eq!(target.type_index, 0);
        let command = build_extract_command(
            Path::new("/videos/输入.mkv"),
            &target,
            Path::new("/outputs/输入.视频1.ivf"),
        )
        .expect("应生成抽流命令");
        assert_eq!(
            command.argv,
            vec![
                "-hide_banner",
                "-nostdin",
                "-i",
                "/videos/输入.mkv",
                "-map",
                "0:0",
                "-c",
                "copy",
                "-map_metadata",
                "-1",
                "/outputs/输入.视频1.ivf",
                "-y",
            ]
        );
        assert_eq!(suggest_extension(&target.stream), "ivf");
        assert_eq!(
            suggest_output_name(Path::new("/videos/sample.mkv"), &target),
            "sample_v0_av1.ivf"
        );
    }

    #[test]
    fn extract_audio_and_mov_text_subtitle() {
        let media = media("probe_chapters_tags.json");
        // 音频流 index 1 → 类型内序号 0，aac → .aac。
        let audio = ExtractTarget::from_media(&media, 1).expect("音频流应存在");
        assert_eq!(audio.type_index, 0);
        let command = build_extract_command(
            Path::new("/v/input.mkv"),
            &audio,
            Path::new("/o/input.音频1.aac"),
        )
        .unwrap();
        assert!(command.argv.windows(2).any(|pair| pair == ["-map", "0:1"]));
        assert_eq!(super::suggest_extension(&audio.stream), "aac");

        // 字幕流 index 2（subrip）→ 类型内序号 0，.srt。
        let subtitle = ExtractTarget::from_media(&media, 2).expect("字幕流应存在");
        assert_eq!(subtitle.kind(), ExtractKind::Subtitle);
        assert_eq!(super::suggest_extension(&subtitle.stream), "srt");

        // mov_text 字幕例外：-c:s srt。
        let mut mov_text = subtitle.clone();
        mov_text.stream.codec_name = Some("mov_text".to_string());
        assert!(is_mov_text(&mov_text));
        let command = build_extract_command(
            Path::new("/v/input.mp4"),
            &mov_text,
            Path::new("/o/input.字幕1.srt"),
        )
        .unwrap();
        assert!(command.argv.windows(2).any(|pair| pair == ["-c:s", "srt"]));
        assert!(!command.argv.windows(2).any(|pair| pair == ["-c", "copy"]));
        assert_eq!(super::suggest_extension(&mov_text.stream), "srt");
    }

    #[test]
    fn extract_attachment_command_bytes_limited() {
        let media = media("probe_chapters_tags.json");
        let target = ExtractTarget::from_media(&media, 3).expect("附件流应存在");
        assert_eq!(target.kind(), ExtractKind::Attachment);
        assert_eq!(target.type_index, 0);
        let command = build_extract_command(
            Path::new("/videos/source.mkv"),
            &target,
            Path::new("/outputs/notes.txt"),
        )
        .expect("应生成附件抽流命令");
        assert!(command.description().contains("附件"));
        assert_eq!(
            command.argv,
            vec![
                "-hide_banner",
                "-nostdin",
                "-y",
                "-dump_attachment:t:0",
                "/outputs/notes.txt",
                "-i",
                "/videos/source.mkv",
                "-t",
                "0",
                "-f",
                "null",
                "-",
            ]
        );
        // 附件扩展名优先原文件名；自动命名直接使用原文件名。
        assert_eq!(suggest_extension(&target.stream), "txt");
        assert!(command.display().contains("-dump_attachment:t:0"));
        assert_eq!(
            suggest_output_name(Path::new("/videos/source.mkv"), &target),
            "notes.txt"
        );
    }

    #[test]
    fn attachment_extension_falls_back_to_mime_then_bin() {
        let mut stream = StreamInfo {
            index: 5,
            codec_type: "attachment".to_string(),
            attachment_mimetype: Some("font/ttf".to_string()),
            ..StreamInfo::default()
        };
        assert_eq!(suggest_attachment_extension(&stream), "ttf");
        stream.attachment_filename = Some("font.otf".to_string());
        assert_eq!(suggest_attachment_extension(&stream), "otf");
        stream.attachment_filename = Some("font".to_string());
        stream.attachment_mimetype = Some("application/x-unknown".to_string());
        assert_eq!(suggest_attachment_extension(&stream), "bin");
    }

    #[test]
    fn extract_rejects_overwriting_source() {
        let media = media("probe_media_info.json");
        let target = ExtractTarget::from_media(&media, 0).unwrap();
        let err = build_extract_command(
            Path::new("/videos/same.mkv"),
            &target,
            Path::new("/videos/same.mkv"),
        )
        .expect_err("输出覆盖源应报错");
        assert!(matches!(err, ToolError::InvalidArgument(_)));
        assert_eq!(
            validate_extract(Path::new("/v/a.mkv"), &target, Path::new("/v/a.mkv")),
            vec!["输出文件不能覆盖源文件".to_string()]
        );
    }

    #[test]
    fn from_media_handles_missing_index() {
        let media = media("probe_media_info.json");
        assert!(ExtractTarget::from_media(&media, 99).is_none());
    }

    #[test]
    fn auto_name_matches_3fui_type_and_codec_rules() {
        let media = media("probe_chapters_tags.json");
        let video = ExtractTarget::from_media(&media, 0).unwrap();
        assert_eq!(
            suggest_output_name(Path::new("/videos/name with space.mkv"), &video),
            "name with space_v0_mpeg4.m4v"
        );
        let audio = ExtractTarget::from_media(&media, 1).unwrap();
        assert_eq!(
            suggest_output_name(Path::new("/videos/name.mkv"), &audio),
            "name_a0_aac.aac"
        );
        let subtitle = ExtractTarget::from_media(&media, 2).unwrap();
        assert_eq!(
            suggest_output_name(Path::new("/videos/name.mkv"), &subtitle),
            "name_s0_subrip.srt"
        );
        assert_eq!(normalize_codec_name("AAC (Advanced Audio Coding)"), "aac");
        assert_eq!(sanitize_file_name("a/b:c*?.mkv"), "a_b_c__.mkv");
    }

    #[test]
    fn progress_parsing_and_percent_follow_file_count() {
        let stderr = "frame= 10 fps=0.0 time=00:00:01.50 bitrate=1.0kbits/s\r\
                      frame= 20 fps=0.0 time=00:00:03.00 bitrate=1.0kbits/s\r";
        assert_eq!(parse_progress_time(stderr), Some(3.0));
        assert_eq!(parse_progress_time("time=N/A"), None);
        assert_eq!(
            parse_progress_time("time=-00:00:01.00"),
            None,
            "负时间不应解析"
        );
        assert_eq!(extract_percent(0, 2, Some(3.0), 6.0), 25.0);
        assert_eq!(extract_percent(1, 2, Some(6.0), 6.0), 100.0);
        assert_eq!(extract_percent(0, 2, None, 6.0), 0.0);
        assert_eq!(extract_percent(0, 0, Some(1.0), 1.0), 0.0);
    }
}
