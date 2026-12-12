//! 附加内容与容器能力（Task 14）：元数据/章节/附件/自动混流/封面。
//!
//! 复刻 3FUI v6.2.42 `功能/预设系统/预设区段_高级流控制_v6.vb` 的
//! `生成元数据章节附件片段`、`添加自动混流字幕片段`、`获取容器兼容字幕编码`、
//! `获取附件Mimetype`、`输出容器支持附件/附加封面图`，以及 `预设命令行核心_v6.vb` 的
//! `附加输出片段` 序号重排逻辑（`重设附加封面图视频序号` / `重设自动混流字幕序号`）。
//!
//! 纯函数：返回 [`ExtraFragments`]（额外输入 + 输出前参数 + 显式流映射统计），
//! 由 Task 15 总装在九桶「额外输入 / 输出前」位置使用；序号重排由总装按是否补默认
//! 主视频/字幕决定。
//!
//! TODO(naming)：`Q()`/占位符/路径工具在 Task 8 的 `command::naming`（core-model-dev
//! 负责）；本模块暂用局部 helper 复刻，待 naming 就绪后替换。

use std::path::Path;

use crate::encoder::{
    capabilities, compatible_subtitle_codec, mime_for_attachment_with_kind, AttachmentMimeKind,
    SubtitleCodecPolicy,
};
use crate::preset::{
    AttachmentOption, AttachmentType, ChapterOption, ChapterSource, MetadataOption, PresetV6,
};

/// 附加内容片段（对应 VB `附加输出片段`；由 Task 15 总装进九桶）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtraFragments {
    /// 额外输入（章节文件/自动混流字幕/封面图输入，按 `-i` 形式成对存放）。
    pub extra_inputs: Vec<String>,
    /// 输出前参数（`-map_metadata`/`-metadata`/`-map_chapters`/`-map 0:t?`/`-attach`/
    /// 自动混流 `-map`/`-c:s:N`/封面 `-map`/`-disposition` 等）。
    pub output_args: Vec<String>,
    /// 是否包含显式流映射（总装据此判断是否需要补默认主视频/主音频映射）。
    pub explicit_map: bool,
    /// 附加封面图数量。
    pub cover_count: usize,
    /// 自动混流字幕数量。
    pub autosub_count: usize,
}

impl ExtraFragments {
    /// 总装补默认主视频映射后，把封面图视频流序号整体重排到 `start_index` 起
    /// （VB `重设附加封面图视频序号`）。
    pub fn renumber_cover_video_streams(&mut self, start_index: i32) {
        if self.cover_count == 0 {
            return;
        }
        let mut index = 0usize;
        for line in &mut self.output_args {
            if line.starts_with("-c:v:") {
                *line = format!("-c:v:{} copy", start_index + index as i32);
            } else if line.starts_with("-disposition:v:") {
                *line = format!("-disposition:v:{} attached_pic", start_index + index as i32);
                index += 1;
                if index >= self.cover_count {
                    return;
                }
            }
        }
    }

    /// 总装补默认字幕序号后，把自动混流字幕 `-c:s:N` 序号整体重排到 `start_index` 起
    /// （VB `重设自动混流字幕序号`）。
    pub fn renumber_autosub_streams(&mut self, start_index: i32) {
        if self.autosub_count == 0 {
            return;
        }
        let mut index = 0usize;
        for line in &mut self.output_args {
            if !line.starts_with("-c:s:") {
                continue;
            }
            let Some(space) = line.find(' ') else {
                continue;
            };
            let tail = line[space..].to_owned();
            *line = format!("-c:s:{}{tail}", start_index + index as i32);
            index += 1;
            if index >= self.autosub_count {
                return;
            }
        }
    }
}

/// 输入占位符：`<输入文件>` 或 `<InputFile>`。
const INPUT_PLACEHOLDER_CN: &str = "<输入文件>";
/// 输出占位符：`<输出文件>` 或 `<OutputFile>`。
const OUTPUT_PLACEHOLDER_CN: &str = "<输出文件>";

/// 构建附加内容片段（VB `生成元数据章节附件片段` + `添加自动混流字幕片段`）。
///
/// - `input`/`output` 可为真实路径或占位符（`<InputFile>`/`<OutputFile>`），
///   用于同名自动混流字幕文件推导与占位符替换；
/// - `video_out_count`：当前视频输出数量（`< 0` 表示无法静态确定，跳过 MP4 封面）；
/// - `sub_out_count`：当前字幕输出数量（`< 0` 时自动混流字幕写全局 `-c:s`）。
pub fn build_extras(
    preset: &PresetV6,
    input: &str,
    output: &str,
    video_out_count: i32,
    sub_out_count: i32,
) -> ExtraFragments {
    let mut result = ExtraFragments::default();

    // 元数据选项。
    match preset.metadata_option {
        MetadataOption::Keep => result.output_args.push("-map_metadata 0".to_owned()),
        MetadataOption::Clear => result.output_args.push("-map_metadata -1".to_owned()),
        MetadataOption::KeepMore => result
            .output_args
            .push("-map_metadata 0 -movflags +use_metadata_tags".to_owned()),
        MetadataOption::NotSelected | MetadataOption::Unknown(_) => {}
    }
    // 用户元数据（字段=值，占位符替换后按需加引号）。
    for item in &preset.metadata_items {
        let field = item.field_name.trim();
        if field.is_empty() {
            continue;
        }
        let expression = apply_placeholders(&format!("{field}={}", item.value), input, output);
        result
            .output_args
            .push(format!("-metadata {}", quote_metadata(&expression)));
    }

    // 章节选项。
    match preset.chapter_option {
        ChapterOption::Keep => result.output_args.push("-map_chapters 0".to_owned()),
        ChapterOption::Clear => result.output_args.push("-map_chapters -1".to_owned()),
        ChapterOption::NotSelected | ChapterOption::Unknown(_) => {}
    }
    // 章节文件额外输入（序号 = 1 + 已有 `-i` 数量）。
    let chapter_path = preset.chapter_file_path.trim();
    if preset.chapter_source != ChapterSource::NotSelected && !chapter_path.is_empty() {
        let input_index = extra_input_index(&result.extra_inputs);
        match preset.chapter_source {
            ChapterSource::TextFile => {
                result.extra_inputs.push("-f ffmetadata".to_owned());
                result.extra_inputs.push("-i".to_owned());
                result.extra_inputs.push(quote_3fui(chapter_path));
                result
                    .output_args
                    .push(format!("-map_metadata {input_index}"));
                result
                    .output_args
                    .push(format!("-map_chapters {input_index}"));
            }
            ChapterSource::MediaFile => {
                result.extra_inputs.push("-i".to_owned());
                result.extra_inputs.push(quote_3fui(chapter_path));
                result
                    .output_args
                    .push(format!("-map_chapters {input_index}"));
            }
            ChapterSource::NotSelected | ChapterSource::Unknown(_) => {}
        }
    }

    // 容器能力（输出后缀优先，其次预设输出容器）。
    let output_ext = output_extension(preset, output);
    let caps = capabilities(&output_ext);

    // 保留附件。
    if preset.attachment_option == AttachmentOption::Keep && caps.attachments {
        result.output_args.push("-map 0:t? -c:t copy".to_owned());
        result.explicit_map = true;
    }

    // 自动混流字幕。
    if preset.stream_auto_mux_srt || preset.stream_auto_mux_ass || preset.stream_auto_mux_ssa {
        add_auto_mux_subtitles(preset, input, output, sub_out_count, &mut result);
    }

    // 附件（MP4 封面 / MKV 封面 / 图片 / 字体 / 文本）。
    let mut attachment_index = 0usize;
    for item in &preset.attachment_items {
        let file_path = item.file_path.trim();
        if file_path.is_empty() || item.attachment_type == AttachmentType::NotSelected {
            continue;
        }
        match item.attachment_type {
            AttachmentType::Mp4Cover => {
                if !caps.attached_pic || video_out_count < 0 {
                    continue;
                }
                let input_index = extra_input_index(&result.extra_inputs);
                result.extra_inputs.push("-i".to_owned());
                result.extra_inputs.push(quote_3fui(file_path));
                let video_stream = format!("{input_index}:v:0");
                let output_video_index = video_out_count + result.cover_count as i32;
                result
                    .output_args
                    .push(format!("-map {}", optional_input_stream_map(&video_stream)));
                result
                    .output_args
                    .push(format!("-c:v:{output_video_index} copy"));
                result
                    .output_args
                    .push(format!("-disposition:v:{output_video_index} attached_pic"));
                result.explicit_map = true;
                result.cover_count += 1;
            }
            AttachmentType::MkvCover
            | AttachmentType::Image
            | AttachmentType::FontFile
            | AttachmentType::TextFile => {
                if !caps.attachments {
                    continue;
                }
                result
                    .output_args
                    .push(format!("-attach {}", quote_3fui(file_path)));
                let mime_kind = match item.attachment_type {
                    AttachmentType::FontFile => AttachmentMimeKind::Font,
                    AttachmentType::TextFile => AttachmentMimeKind::Text,
                    _ => AttachmentMimeKind::Other,
                };
                result.output_args.push(format!(
                    "-metadata:s:t:{attachment_index} mimetype={}",
                    mime_for_attachment_with_kind(file_path, mime_kind)
                ));
                if item.attachment_type == AttachmentType::MkvCover {
                    result.output_args.push(format!(
                        "-metadata:s:t:{attachment_index} filename=cover{}",
                        path_extension_keep_separator(file_path)
                    ));
                } else {
                    result.output_args.push(format!(
                        "-metadata:s:t:{attachment_index} {}",
                        quote_metadata(&format!(
                            "filename={}",
                            path_file_name_keep_separator(file_path)
                        ))
                    ));
                }
                attachment_index += 1;
            }
            AttachmentType::NotSelected | AttachmentType::Unknown(_) => {}
        }
    }

    result
}

/// 自动混流同名字幕（VB `添加自动混流字幕片段`）。
fn add_auto_mux_subtitles(
    preset: &PresetV6,
    input: &str,
    output: &str,
    sub_out_count: i32,
    result: &mut ExtraFragments,
) {
    let codec = auto_mux_subtitle_codec(preset, output);
    let candidates = auto_mux_subtitle_files(preset, input);
    for (autosub_seq, candidate) in candidates.into_iter().enumerate() {
        let autosub_seq = autosub_seq as i32;
        let input_index = extra_input_index(&result.extra_inputs);
        result.extra_inputs.push("-i".to_owned());
        result.extra_inputs.push(quote_3fui(&candidate));
        result.output_args.push(format!(
            "-map {}",
            optional_input_stream_map(&format!("{input_index}:0"))
        ));
        result.explicit_map = true;
        if sub_out_count >= 0 && !codec.is_empty() {
            result
                .output_args
                .push(format!("-c:s:{} {codec}", sub_out_count + autosub_seq));
            result.autosub_count += 1;
        } else if sub_out_count < 0 && !codec.is_empty() {
            result.output_args.push(format!("-c:s {codec}"));
            result.autosub_count += 1;
        }
    }
}

/// 自动混流字幕编码（VB `获取自动混流字幕编码`）。
fn auto_mux_subtitle_codec(preset: &PresetV6, output: &str) -> String {
    let output_ext = output_extension(preset, output);
    let caps = capabilities(&output_ext);
    match caps.subtitle_codec {
        SubtitleCodecPolicy::MovText => "mov_text".to_owned(),
        SubtitleCodecPolicy::WebVtt => "webvtt".to_owned(),
        SubtitleCodecPolicy::Passthrough => {
            let requested = if preset.stream_auto_mux_to_movtext {
                "mov_text"
            } else {
                "copy"
            };
            compatible_subtitle_codec(&output_ext, requested, true)
        }
    }
}

/// 自动混流字幕候选文件列表（VB `获取自动混流字幕文件`：SRT→ASS→SSA、去重、存在性检查）。
fn auto_mux_subtitle_files(preset: &PresetV6, input: &str) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    let mut push = |enabled: bool, ext: &str| {
        if !enabled {
            return;
        }
        let Some(path) = derived_subtitle_path(input, ext) else {
            return;
        };
        if !is_input_placeholder(input) && !Path::new(&path).is_file() {
            return;
        }
        if result
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&path))
        {
            return;
        }
        result.push(path);
    };
    push(preset.stream_auto_mux_srt, ".srt");
    push(preset.stream_auto_mux_ass, ".ass");
    push(preset.stream_auto_mux_ssa, ".ssa");
    result
}

/// 同名字幕路径（VB `派生同名字幕路径`）：占位符输入 → 占位符输出。
fn derived_subtitle_path(input: &str, ext: &str) -> Option<String> {
    if is_input_placeholder(input) {
        return Some(format!("<InputFileWithOutExtension>{ext}"));
    }
    let stem = path_without_extension_keep_separator(input);
    if stem.trim().is_empty() {
        return None;
    }
    Some(format!("{stem}{ext}"))
}

/// 额外输入序号（VB `1 + 额外输入中 -i 的数量`）。
fn extra_input_index(extra_inputs: &[String]) -> i32 {
    1 + extra_inputs
        .iter()
        .filter(|entry| entry.as_str() == "-i")
        .count() as i32
}

/// 输出容器扩展名（VB `获取输出容器扩展名`）：路径后缀优先，占位符/空时用预设输出容器。
fn output_extension(preset: &PresetV6, output: &str) -> String {
    let trimmed = output.trim();
    let placeholder = trimmed == "<OutputFile>" || trimmed == OUTPUT_PLACEHOLDER_CN;
    let extension = if placeholder {
        String::new()
    } else {
        Path::new(trimmed)
            .extension()
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default()
    };
    if extension.is_empty() {
        preset
            .output_container
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
    } else {
        extension
    }
}

/// 输入是否占位符（VB `是输入文件占位符`）。
fn is_input_placeholder(input: &str) -> bool {
    let value = input.trim();
    value == INPUT_PLACEHOLDER_CN || value == "<InputFile>"
}

/// 可选输入流映射（VB `可选输入流映射`）：`[label]` → `[label]?`；`[-0:v:0]` 保留排除语义。
fn optional_input_stream_map(stream: &str) -> String {
    let value = stream.trim();
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with('[') && value.ends_with(']') {
        return format!("{value}?");
    }
    let excluded = value.starts_with('-');
    let mut value = if excluded {
        value[1..].trim_start().to_owned()
    } else {
        value.to_owned()
    };
    value = value.trim_end_matches('?').to_owned();
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with('[') && value.ends_with(']') {
        return format!("{}{value}?", if excluded { "-" } else { "" });
    }
    format!("{}{value}?", if excluded { "-" } else { "" })
}

/// 复刻 3FUI `Q()`：`<...>` 占位符原样；其余加双引号且只转义 `"`。
///
/// TODO(naming)：Task 8 的 `command::naming::quote_windows` 就绪后替换。
fn quote_3fui(value: &str) -> String {
    if value.starts_with('<') && value.ends_with('>') {
        return value.to_owned();
    }
    format!("\"{}\"", value.replace('"', "\\\""))
}

/// 复刻 3FUI `QMetadata()`：空 → `""`；含空白/引号/反斜杠 → `Q()`；否则原样。
fn quote_metadata(value: &str) -> String {
    if value.is_empty() {
        return "\"\"".to_owned();
    }
    if value
        .chars()
        .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\\')
    {
        return quote_3fui(value);
    }
    value.to_owned()
}

/// 复刻 3FUI `应用自定义参数通配字符串`（10 个占位符按固定顺序替换）。
///
/// TODO(naming)：占位符实现归 Task 8 `command::naming::Placeholders`；本模块暂用局部实现，
/// 转译模式（Settings 级）由调用方在传入路径前处理。
fn apply_placeholders(value: &str, input: &str, output: &str) -> String {
    let input_is_placeholder = is_input_placeholder(input);
    let input_without_extension = if input_is_placeholder {
        "<InputFileWithOutExtension>".to_owned()
    } else {
        path_without_extension_keep_separator(input)
    };
    let input_path_only = if input_is_placeholder {
        "<InputFilePath>".to_owned()
    } else {
        path_directory_keep_separator(input)
    };
    let input_file_name = if input_is_placeholder {
        "<InputFileName>".to_owned()
    } else {
        path_file_name_keep_separator(input)
    };
    let input_file_name_without_extension = if input_is_placeholder {
        "<InputFileNameWithOutExtension>".to_owned()
    } else {
        path_file_stem_keep_separator(input)
    };
    let escaped_input_without_extension = if input_is_placeholder {
        "<\\InputFileWithOutExtension>".to_owned()
    } else {
        filter_path(&input_without_extension)
    };
    let escaped_input_path = if input_is_placeholder {
        "<\\InputFilePath>".to_owned()
    } else {
        filter_path(&input_path_only)
    };

    value
        .replace(
            "<\\InputFileWithOutExtension>",
            &escaped_input_without_extension,
        )
        .replace("<\\InputFilePath>", &escaped_input_path)
        .replace("<InputFileWithOutExtension>", &input_without_extension)
        .replace(
            "<InputFileNameWithOutExtension>",
            &input_file_name_without_extension,
        )
        .replace("<InputFilePath>", &input_path_only)
        .replace("<InputFileName>", &input_file_name)
        .replace("<InputFile>", input)
        .replace("<OutputFile>", output)
        .replace(INPUT_PLACEHOLDER_CN, input)
        .replace(OUTPUT_PLACEHOLDER_CN, output)
}

/// 将路径转换为 FFmpeg 滤镜接受的格式（VB `将路径转换为FFmpeg滤镜接受的格式`）。
fn filter_path(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if let Some(rest) = value.strip_prefix("\\\\") {
        return format!("\\\\{}", rest.replace('\\', "\\\\"));
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 2 && chars[1] == ':' {
        let drive = chars[0];
        let rest: String = chars[2..].iter().collect();
        return format!("{drive}\\:{}", rest.replace('\\', "\\\\"));
    }
    value.replace('\\', "\\\\")
}

/// 最后路径分隔符索引（`/` 与 `\` 都算）。
fn last_separator_index(value: &str) -> Option<usize> {
    require_sep(value.rfind('/'), value.rfind('\\'))
}

/// 组合两个可选分隔符位置取较大者。
fn require_sep(forward: Option<usize>, backward: Option<usize>) -> Option<usize> {
    match (forward, backward) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// 保持分隔符风格的目录（VB `获取路径目录保持分隔符`）。
fn path_directory_keep_separator(value: &str) -> String {
    match last_separator_index(value) {
        None => String::new(),
        Some(0) => value[..1].to_owned(),
        Some(index) => value[..index].to_owned(),
    }
}

/// 保持分隔符风格的文件名（VB `获取路径文件名保持分隔符`）。
fn path_file_name_keep_separator(value: &str) -> String {
    match last_separator_index(value) {
        None => value.to_owned(),
        Some(index) if index + 1 >= value.len() => String::new(),
        Some(index) => value[index + 1..].to_owned(),
    }
}

/// 保持分隔符风格的文件词干（VB `获取路径文件名不含扩展名保持分隔符`）。
fn path_file_stem_keep_separator(value: &str) -> String {
    let file_name = path_file_name_keep_separator(value);
    if file_name.is_empty() {
        return file_name;
    }
    match file_name.rfind('.') {
        Some(0) | None => file_name,
        Some(dot) => file_name[..dot].to_owned(),
    }
}

/// 保持分隔符风格的路径去扩展名（VB `获取路径不含扩展名保持分隔符`）。
fn path_without_extension_keep_separator(value: &str) -> String {
    let directory = path_directory_keep_separator(value);
    let stem = path_file_stem_keep_separator(value);
    if stem.is_empty() {
        return String::new();
    }
    if directory.is_empty() {
        return stem;
    }
    join_keep_separator(&directory, &stem, value)
}

/// 扩展名（含点，保持原大小写；无扩展名为空）。
fn path_extension_keep_separator(value: &str) -> String {
    let file_name = path_file_name_keep_separator(value);
    match file_name.rfind('.') {
        Some(dot) if dot > 0 => file_name[dot..].to_owned(),
        _ => String::new(),
    }
}

/// 合并目录与文件名并保持分隔符风格（VB `合并路径保持分隔符`）。
fn join_keep_separator(directory: &str, file_name: &str, style_source: &str) -> String {
    if directory.is_empty() {
        return file_name.to_owned();
    }
    if file_name.is_empty() {
        return directory.to_owned();
    }
    if directory.ends_with('/') || directory.ends_with('\\') {
        return format!("{directory}{file_name}");
    }
    let separator = if style_source.contains('/') && !style_source.contains('\\') {
        '/'
    } else {
        '\\'
    };
    format!("{directory}{separator}{file_name}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造 3FUI 预设，可读性更好。

    use super::*;
    use crate::preset::{
        AttachmentItem, AttachmentOption, AttachmentType, ChapterOption, ChapterSource,
        MetadataItem, MetadataOption, PresetV6,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-task14-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn item(attachment_type: AttachmentType, file_path: &str) -> AttachmentItem {
        AttachmentItem {
            attachment_type,
            file_path: file_path.to_owned(),
        }
    }

    #[test]
    fn extras_attach_font_with_mimetype() {
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        // 命中附件写入不依赖「保留附件」选项（该选项只控制 `-map 0:t? -c:t copy`）。
        preset.attachment_option = AttachmentOption::NotSelected;
        preset.attachment_items = vec![
            item(AttachmentType::FontFile, "/fonts/字体.ttf"),
            item(AttachmentType::TextFile, "/docs/说明.txt"),
            item(AttachmentType::MkvCover, "/covers/cover.png"),
            item(AttachmentType::Image, "/pics/pic.webp"),
        ];
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mkv", 1, 1);
        assert!(!extras.explicit_map, "仅附件不应设置显式流映射");
        assert_eq!(extras.cover_count, 0);
        assert!(extras.extra_inputs.is_empty());
        assert_eq!(
            extras.output_args,
            vec![
                "-attach \"/fonts/字体.ttf\"",
                "-metadata:s:t:0 mimetype=application/x-truetype-font",
                "-metadata:s:t:0 filename=字体.ttf",
                "-attach \"/docs/说明.txt\"",
                "-metadata:s:t:1 mimetype=text/plain",
                "-metadata:s:t:1 filename=说明.txt",
                "-attach \"/covers/cover.png\"",
                "-metadata:s:t:2 mimetype=image/png",
                "-metadata:s:t:2 filename=cover.png",
                "-attach \"/pics/pic.webp\"",
                "-metadata:s:t:3 mimetype=image/webp",
                "-metadata:s:t:3 filename=pic.webp",
            ]
        );

        // 非 MKV 系容器不支持常规附件：只保留封面能力判断，不写 -attach/-map。
        preset.output_container = "mp4".to_owned();
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mp4", 1, 1);
        assert!(extras.output_args.is_empty());
        assert!(!extras.explicit_map);

        // 清除附件：不写「保留附件」映射，但显式配置的附件仍会写入（3FUI 行为）。
        preset.output_container = "mkv".to_owned();
        preset.attachment_option = AttachmentOption::Clear;
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mkv", 1, 1);
        assert_eq!(extras.output_args.len(), 12);
        assert!(!extras
            .output_args
            .iter()
            .any(|arg| arg.contains("-map 0:t?")));
        assert!(!extras.explicit_map);
    }

    #[test]
    fn extras_mp4_cover_disposition_and_renumber() {
        let mut preset = PresetV6::default();
        preset.output_container = "mp4".to_owned();
        preset.attachment_items = vec![
            item(AttachmentType::Mp4Cover, "/covers/a.png"),
            item(AttachmentType::Mp4Cover, "/covers/b.jpg"),
        ];
        let mut extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mp4", 1, 0);
        assert!(extras.explicit_map);
        assert_eq!(extras.cover_count, 2);
        assert_eq!(
            extras.extra_inputs,
            vec!["-i", "\"/covers/a.png\"", "-i", "\"/covers/b.jpg\""]
        );
        // 视频输出数量 1 + 封面序号：第一个封面视频流序号 1、第二个 2。
        assert_eq!(
            extras.output_args,
            vec![
                "-map 1:v:0?",
                "-c:v:1 copy",
                "-disposition:v:1 attached_pic",
                "-map 2:v:0?",
                "-c:v:2 copy",
                "-disposition:v:2 attached_pic",
            ]
        );
        // 总装在「补默认主视频」后把封面视频序号整体重排到 1 起。
        extras.renumber_cover_video_streams(1);
        assert_eq!(extras.output_args[1], "-c:v:1 copy");
        assert_eq!(extras.output_args[2], "-disposition:v:1 attached_pic");
        assert_eq!(extras.output_args[4], "-c:v:2 copy");
        assert_eq!(extras.output_args[5], "-disposition:v:2 attached_pic");
        // 不补默认主视频时从 0 起。
        extras.renumber_cover_video_streams(0);
        assert_eq!(extras.output_args[1], "-c:v:0 copy");
        assert_eq!(extras.output_args[2], "-disposition:v:0 attached_pic");
        assert_eq!(extras.output_args[4], "-c:v:1 copy");
        assert_eq!(extras.output_args[5], "-disposition:v:1 attached_pic");

        // 未知/负数视频输出数量：跳过 MP4 封面。
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mp4", -1, 0);
        assert!(extras.extra_inputs.is_empty());
        assert_eq!(extras.cover_count, 0);
    }

    #[test]
    fn extras_chapter_index_counts_inputs() {
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        preset.chapter_option = ChapterOption::Keep;
        preset.chapter_source = ChapterSource::TextFile;
        preset.chapter_file_path = "/chapters/ch.txt".to_owned();
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mkv", 0, 0);
        assert_eq!(
            extras.extra_inputs,
            vec!["-f ffmetadata", "-i", "\"/chapters/ch.txt\""]
        );
        assert_eq!(
            extras.output_args,
            vec!["-map_chapters 0", "-map_metadata 1", "-map_chapters 1"]
        );

        // 章节来源为媒体文件：只加输入与 -map_chapters。
        preset.chapter_source = ChapterSource::MediaFile;
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mkv", 0, 0);
        assert_eq!(extras.extra_inputs, vec!["-i", "\"/chapters/ch.txt\""]);
        assert_eq!(
            extras.output_args,
            vec!["-map_chapters 0", "-map_chapters 1"]
        );

        // 章节输入之后再加封面：封面输入序号连续递增（2）。
        preset.chapter_source = ChapterSource::TextFile;
        preset.attachment_items = vec![item(AttachmentType::Mp4Cover, "/covers/c.png")];
        preset.output_container = "mp4".to_owned();
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mp4", 0, 0);
        assert_eq!(extras.extra_inputs[0], "-f ffmetadata");
        assert_eq!(extras.extra_inputs[2], "\"/chapters/ch.txt\"");
        assert_eq!(extras.extra_inputs[3], "-i");
        assert_eq!(extras.extra_inputs[4], "\"/covers/c.png\"");
        assert_eq!(extras.output_args[1], "-map_metadata 1");
        assert_eq!(extras.output_args[2], "-map_chapters 1");
        assert_eq!(extras.output_args[3], "-map 2:v:0?");
        assert_eq!(extras.output_args[4], "-c:v:0 copy");
        assert_eq!(extras.output_args[5], "-disposition:v:0 attached_pic");
    }

    #[test]
    fn extras_autosub_maps_and_codec() {
        let dir = temp_dir("autosub");
        let input = dir.join("输入 视频.mp4");
        let input_text = input.to_string_lossy().into_owned();
        // 同名 srt/ass 文件存在才会自动混流。
        fs::write(dir.join("输入 视频.srt"), b"1").unwrap();
        fs::write(dir.join("输入 视频.ass"), b"[Script Info]").unwrap();

        let mut preset = PresetV6::default();
        preset.output_container = "mp4".to_owned();
        preset.stream_auto_mux_srt = true;
        preset.stream_auto_mux_ass = true;
        preset.stream_auto_mux_ssa = true;
        let extras = build_extras(&preset, &input_text, "/outputs/out.mp4", 0, 1);
        assert!(extras.explicit_map);
        assert_eq!(extras.autosub_count, 2, "ssa 文件不存在，不混流");
        assert_eq!(
            extras.extra_inputs,
            vec![
                "-i".to_owned(),
                format!("\"{}\"", dir.join("输入 视频.srt").to_string_lossy()),
                "-i".to_owned(),
                format!("\"{}\"", dir.join("输入 视频.ass").to_string_lossy()),
            ]
        );
        // MP4 容器 → mov_text；字幕序号从当前字幕输出数量 1 起。
        assert_eq!(
            extras.output_args,
            vec![
                "-map 1:0?",
                "-c:s:1 mov_text",
                "-map 2:0?",
                "-c:s:2 mov_text",
            ]
        );

        // 当前字幕输出数量 < 0：全局 -c:s。
        let extras = build_extras(&preset, &input_text, "/outputs/out.mp4", 0, -1);
        assert_eq!(
            extras.output_args,
            vec!["-map 1:0?", "-c:s mov_text", "-map 2:0?", "-c:s mov_text"]
        );
        // 总装按是否补默认主视频重排字幕序号。
        let mut extras = build_extras(&preset, &input_text, "/outputs/out.mp4", 0, 1);
        extras.renumber_autosub_streams(0);
        assert_eq!(extras.output_args[1], "-c:s:0 mov_text");
        assert_eq!(extras.output_args[3], "-c:s:1 mov_text");

        // MKV：请求 copy（不转 mov_text）→ -c:s:N copy。
        preset.output_container = "mkv".to_owned();
        let extras = build_extras(&preset, &input_text, "/outputs/out.mkv", 0, 0);
        assert_eq!(
            extras.output_args,
            vec!["-map 1:0?", "-c:s:0 copy", "-map 2:0?", "-c:s:1 copy"]
        );

        // 输入占位符：同名候选不做存在性检查，保留占位符字面量（不引用）。
        let extras = build_extras(&preset, "<InputFile>", "<OutputFile>", 0, 0);
        assert_eq!(
            extras.extra_inputs,
            vec![
                "-i",
                "\"<InputFileWithOutExtension>.srt\"",
                "-i",
                "\"<InputFileWithOutExtension>.ass\"",
                "-i",
                "\"<InputFileWithOutExtension>.ssa\"",
            ]
        );
        assert_eq!(
            extras.output_args,
            vec![
                "-map 1:0?",
                "-c:s:0 copy",
                "-map 2:0?",
                "-c:s:1 copy",
                "-map 3:0?",
                "-c:s:2 copy",
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extras_metadata_options_and_placeholders() {
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();

        // 保留元数据。
        preset.metadata_option = MetadataOption::Keep;
        assert_eq!(
            build_extras(&preset, "/videos/输入.mp4", "/outputs/out.mkv", 0, 0).output_args,
            vec!["-map_metadata 0"]
        );
        // 清除元数据。
        preset.metadata_option = MetadataOption::Clear;
        assert_eq!(
            build_extras(&preset, "/videos/输入.mp4", "/outputs/out.mkv", 0, 0).output_args,
            vec!["-map_metadata -1"]
        );
        // 保留更多元数据。
        preset.metadata_option = MetadataOption::KeepMore;
        assert_eq!(
            build_extras(&preset, "/videos/输入.mp4", "/outputs/out.mkv", 0, 0).output_args,
            vec!["-map_metadata 0 -movflags +use_metadata_tags"]
        );

        // 用户元数据：字段=值，占位符替换后按需加引号；空字段跳过。
        preset.metadata_option = MetadataOption::NotSelected;
        preset.metadata_items = vec![
            MetadataItem {
                field_name: " title ".to_owned(),
                value: "<InputFileName> 标题".to_owned(),
            },
            MetadataItem {
                field_name: "   ".to_owned(),
                value: "ignored".to_owned(),
            },
            MetadataItem {
                field_name: "comment".to_owned(),
                value: "plain".to_owned(),
            },
        ];
        assert_eq!(
            build_extras(&preset, "/videos/输入 视频.mp4", "/outputs/out.mkv", 0, 0).output_args,
            vec![
                "-metadata \"title=输入 视频.mp4 标题\"",
                "-metadata comment=plain",
            ]
        );

        // 章节保留/清除。
        preset.metadata_items = Vec::new();
        preset.chapter_option = ChapterOption::Keep;
        assert_eq!(
            build_extras(&preset, "/videos/in.mp4", "/outputs/out.mkv", 0, 0).output_args,
            vec!["-map_chapters 0"]
        );
        preset.chapter_option = ChapterOption::Clear;
        assert_eq!(
            build_extras(&preset, "/videos/in.mp4", "/outputs/out.mkv", 0, 0).output_args,
            vec!["-map_chapters -1"]
        );

        // 保留附件：MKV 系写显式附件映射；非 MKV 系不写。
        preset.chapter_option = ChapterOption::NotSelected;
        preset.attachment_option = AttachmentOption::Keep;
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mkv", 0, 0);
        assert_eq!(extras.output_args, vec!["-map 0:t? -c:t copy"]);
        assert!(extras.explicit_map);
        let extras = build_extras(&preset, "/videos/in.mp4", "/outputs/out.mp4", 0, 0);
        assert!(extras.output_args.is_empty());
        assert!(!extras.explicit_map);
    }
}
