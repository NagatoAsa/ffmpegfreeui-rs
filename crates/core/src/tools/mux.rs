//! 混流工具：多输入按流选择合并，`-c copy` 不转码。
//!
//! 对照 3FUI `Form_v6_集成工具_混流.vb`：
//! ```text
//! ffmpeg -hide_banner -nostdin -i f0 -i f1 ... \
//!   -map <in>:v:<idx>? -map <in>:a:<idx>? -map <in>:s:<idx>? \
//!   [-map_chapters N] [-map_metadata N] \
//!   [-disposition:v 0 -disposition:v:<outIdx> default] ... -c copy "<out>" -y
//! ```
//! 流索引是**文本**（与 3FUI 一致：`文件序号:类型:类型内序号`、`类型:类型内序号` 或
//! 单独的类型内序号），因此生成命令不依赖 ffprobe；媒体信息仅用于额外的缺失流警告。
//! 3FUI 只映射视频/音频/字幕六列，不做附件/语言标题透传。

use std::path::{Path, PathBuf};

use crate::probe::MediaInfo;

use super::{ToolCommand, ToolError, ToolProgram, path_arg};

/// 混流列类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MuxStreamKind {
    /// 视频（`v`）。
    Video,
    /// 音频（`a`）。
    Audio,
    /// 字幕（`s`）。
    Subtitle,
}

impl MuxStreamKind {
    /// `-map`/`-disposition` 使用的短名。
    pub fn short(self) -> &'static str {
        match self {
            Self::Video => "v",
            Self::Audio => "a",
            Self::Subtitle => "s",
        }
    }

    /// 中文列名（3FUI 列表列头）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Subtitle => "字幕",
        }
    }

    /// ffprobe `codec_type`。
    pub fn codec_type(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Subtitle => "subtitle",
        }
    }
}

/// 一条流映射（3FUI 列表单元格里的一个 token）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxStreamRef {
    /// 源输入序号（`None` = 当前行的输入序号）。
    pub input: Option<usize>,
    /// 同类型内序号（0 起）。
    pub index: usize,
}

impl MuxStreamRef {
    /// 显式输入序号的映射。
    pub fn new(input: usize, index: usize) -> Self {
        Self {
            input: Some(input),
            index,
        }
    }

    /// 当前行输入的映射。
    pub fn local(index: usize) -> Self {
        Self { input: None, index }
    }
}

/// 一个混流输入文件与选中的流。
#[derive(Debug, Clone, PartialEq)]
pub struct MuxInput {
    /// 输入文件路径。
    pub path: PathBuf,
    /// 该文件的媒体信息（可选：只用于缺失流警告，命令生成不依赖）。
    pub media: Option<MediaInfo>,
    /// 选中的视频流。
    pub video: Vec<MuxStreamRef>,
    /// 选中的音频流。
    pub audio: Vec<MuxStreamRef>,
    /// 选中的字幕流。
    pub subtitle: Vec<MuxStreamRef>,
}

impl MuxInput {
    /// 新建输入（媒体信息可选；默认不选任何流）。
    pub fn new(path: impl Into<PathBuf>, media: Option<MediaInfo>) -> Self {
        Self {
            path: path.into(),
            media,
            video: Vec::new(),
            audio: Vec::new(),
            subtitle: Vec::new(),
        }
    }

    /// 新建输入并按媒体信息选中全部视频/音频/字幕流（真实执行测试用）。
    pub fn with_all_streams(path: impl Into<PathBuf>, media: MediaInfo) -> Self {
        let mut input = Self::new(path, Some(media));
        for kind in [
            MuxStreamKind::Video,
            MuxStreamKind::Audio,
            MuxStreamKind::Subtitle,
        ] {
            let text = media_stream_tokens(input.media.as_ref().expect("媒体信息"), kind, 0);
            let refs = parse_stream_list(&text, 0).unwrap_or_default();
            input.set_streams(kind, refs);
        }
        input
    }

    /// 由文本单元格构造输入（`Err` = 流索引格式无效）。
    pub fn from_text(
        path: impl Into<PathBuf>,
        media: Option<MediaInfo>,
        video: &str,
        audio: &str,
        subtitle: &str,
    ) -> Result<Self, ToolError> {
        let mut input = Self::new(path, media);
        input.video = parse_stream_list(video, 0)?;
        input.audio = parse_stream_list(audio, 0)?;
        input.subtitle = parse_stream_list(subtitle, 0)?;
        Ok(input)
    }

    /// 可选流列表。
    pub fn streams(&self, kind: MuxStreamKind) -> &[MuxStreamRef] {
        match kind {
            MuxStreamKind::Video => &self.video,
            MuxStreamKind::Audio => &self.audio,
            MuxStreamKind::Subtitle => &self.subtitle,
        }
    }

    /// 设置某类型流列表。
    pub fn set_streams(&mut self, kind: MuxStreamKind, refs: Vec<MuxStreamRef>) {
        match kind {
            MuxStreamKind::Video => self.video = refs,
            MuxStreamKind::Audio => self.audio = refs,
            MuxStreamKind::Subtitle => self.subtitle = refs,
        }
    }

    /// 列表行移动后重写行内显式输入序号（3FUI 会刷新为新的文件序号）。
    pub fn retarget(&mut self, row: usize) {
        for kind in [
            MuxStreamKind::Video,
            MuxStreamKind::Audio,
            MuxStreamKind::Subtitle,
        ] {
            let mut refs = self.streams(kind).to_vec();
            for reference in &mut refs {
                if reference.input.is_some() {
                    reference.input = Some(row);
                }
            }
            self.set_streams(kind, refs);
        }
    }
}

/// 默认流设置：值为**输出侧**该类型内的序号（0 起），`None` 表示不改动。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MuxDefaults {
    /// 默认视频流输出序号。
    pub video: Option<usize>,
    /// 默认音频流输出序号。
    pub audio: Option<usize>,
    /// 默认字幕流输出序号。
    pub subtitle: Option<usize>,
}

/// 默认流下拉框的一项（3FUI `默认流选项`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxDefaultOption {
    /// 展示文本（`文件序号:类型:类型内序号`）。
    pub display: String,
    /// 该流在输出侧同类型中的序号。
    pub output_index: usize,
    /// 来源行序号。
    pub input_index: usize,
    /// 同类型内序号。
    pub stream_index: usize,
}

/// 解析一个流索引 token（3FUI `解析流索引`）。
///
/// 接受 `文件:类型:序号`、`类型:序号`、`序号`；类型仅接受 `v/a/s`（大小写不敏感），
/// 但 3FUI 生成 `-map` 时使用的是**列类型**，因此这里不保留 token 内的类型。
pub fn parse_stream_token(token: &str) -> Result<MuxStreamRef, String> {
    let token = token.trim().to_ascii_lowercase();
    if token.is_empty() {
        return Err("流索引为空".to_string());
    }
    let parts: Vec<&str> = token.split(':').collect();
    let parse_index = |text: &str| -> Result<usize, String> {
        text.parse::<usize>()
            .map_err(|_| format!("流索引「{token}」格式无效"))
    };
    match parts.as_slice() {
        [single] => Ok(MuxStreamRef::local(parse_index(single)?)),
        [kind, index] if is_kind(kind) => Ok(MuxStreamRef::local(parse_index(index)?)),
        [input, kind, index] if is_kind(kind) => Ok(MuxStreamRef::new(
            input
                .parse::<usize>()
                .map_err(|_| format!("流索引「{token}」格式无效"))?,
            parse_index(index)?,
        )),
        _ => Err(format!("流索引「{token}」格式无效")),
    }
}

/// 解析逗号分隔的流索引单元格。
pub fn parse_stream_list(
    text: &str,
    fallback_input: usize,
) -> Result<Vec<MuxStreamRef>, ToolError> {
    let mut result = Vec::new();
    for token in text.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let mut reference = parse_stream_token(token).map_err(ToolError::InvalidArgument)?;
        if reference.input.is_none() {
            reference.input = Some(fallback_input);
        }
        if !result.contains(&reference) {
            result.push(reference);
        }
    }
    Ok(result)
}

fn is_kind(text: &str) -> bool {
    matches!(text, "v" | "a" | "s")
}

/// 由媒体信息生成某类型的完整流索引文本（可选 ffprobe 后一键填入）。
pub fn media_stream_tokens(media: &MediaInfo, kind: MuxStreamKind, input_index: usize) -> String {
    let mut result = Vec::new();
    let mut type_index = 0usize;
    for stream in &media.streams {
        if stream.codec_type == kind.codec_type() {
            result.push(format!("{input_index}:{}:{type_index}", kind.short()));
            type_index += 1;
        }
    }
    result.join(",")
}

/// 由列表行生成默认流下拉选项（3FUI `构建默认流选项`）。
pub fn default_stream_options(files: &[MuxInput], kind: MuxStreamKind) -> Vec<MuxDefaultOption> {
    let mut result = Vec::new();
    let mut output_index = 0usize;
    for (row, input) in files.iter().enumerate() {
        for reference in input.streams(kind) {
            let input_index = reference.input.unwrap_or(row);
            result.push(MuxDefaultOption {
                display: format!("{input_index}:{}:{}", kind.short(), reference.index),
                output_index,
                input_index,
                stream_index: reference.index,
            });
            output_index += 1;
        }
    }
    result
}

/// 构造混流命令。
///
/// 不做流存在性/类型校验（3FUI 生成阶段只校验索引文本格式，`-map …?` 允许缺失）。
/// 返回 [`ToolError`]：输入为空、输出为空。
pub fn build_mux_command(
    files: &[MuxInput],
    output: &Path,
    chapters_from: Option<usize>,
    metadata_from: Option<usize>,
    defaults: &MuxDefaults,
) -> Result<ToolCommand, ToolError> {
    if files.is_empty() {
        return Err(ToolError::InvalidArgument(
            "混流至少需要一个输入文件".to_string(),
        ));
    }
    if output.as_os_str().is_empty() {
        return Err(ToolError::InvalidArgument("输出文件路径为空".to_string()));
    }

    let mut argv: Vec<String> = vec!["-hide_banner".to_string(), "-nostdin".to_string()];
    for input in files {
        argv.push("-i".to_string());
        argv.push(path_arg(&input.path));
    }

    let mut counts = [0usize; 3];
    for (input_index, input) in files.iter().enumerate() {
        for (kind_index, kind) in [
            MuxStreamKind::Video,
            MuxStreamKind::Audio,
            MuxStreamKind::Subtitle,
        ]
        .into_iter()
        .enumerate()
        {
            for reference in input.streams(kind) {
                let source = reference.input.unwrap_or(input_index);
                argv.push("-map".to_string());
                argv.push(format!("{source}:{}:{}?", kind.short(), reference.index));
                counts[kind_index] += 1;
            }
        }
    }

    if let Some(index) = chapters_from {
        argv.push("-map_chapters".to_string());
        argv.push(index.to_string());
    }
    if let Some(index) = metadata_from {
        argv.push("-map_metadata".to_string());
        argv.push(index.to_string());
    }

    // 3FUI：先清空该类型全部 disposition，再对指定输出序号设置 default；
    // 输出序号必须小于该类型实际映射数量，否则不写（静默跳过）。
    push_dispositions(&mut argv, MuxStreamKind::Video, defaults.video, counts[0]);
    push_dispositions(&mut argv, MuxStreamKind::Audio, defaults.audio, counts[1]);
    push_dispositions(
        &mut argv,
        MuxStreamKind::Subtitle,
        defaults.subtitle,
        counts[2],
    );

    argv.push("-c".to_string());
    argv.push("copy".to_string());
    argv.push(path_arg(output));
    argv.push("-y".to_string());

    let description = format!(
        "混流：{} 个输入 → {}（视频 {}、音频 {}、字幕 {}）",
        files.len(),
        output.display(),
        counts[0],
        counts[1],
        counts[2]
    );
    Ok(ToolCommand::new(
        ToolProgram::Ffmpeg,
        argv,
        description,
        Some(output.to_path_buf()),
    ))
}

fn push_dispositions(
    argv: &mut Vec<String>,
    kind: MuxStreamKind,
    default_index: Option<usize>,
    mapped_count: usize,
) {
    let Some(index) = default_index else {
        return;
    };
    if mapped_count == 0 || index >= mapped_count {
        return;
    }
    argv.push(format!("-disposition:{}", kind.short()));
    argv.push("0".to_string());
    argv.push(format!("-disposition:{}:{index}", kind.short()));
    argv.push("default".to_string());
}

/// 混流校验结果：`errors` 阻止提交，`warnings` 只提示（缺失流等）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MuxValidation {
    /// 阻断错误（3FUI 弹窗拒绝的条件）。
    pub errors: Vec<String>,
    /// 非阻断警告（有媒体信息时才可能出现的缺失流提示）。
    pub warnings: Vec<String>,
}

impl MuxValidation {
    /// 是否可提交。
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// 按 3FUI `验证任务参数` 校验混流参数。
///
/// 阻断项：无文件、文件不存在、输出为空、输出目录不存在、一个流都没映射。
/// 警告项：提供了媒体信息但索引不存在（`-map …?` 会忽略）；章节/元数据序号越界。
pub fn validate_mux_inputs(
    files: &[MuxInput],
    output: &Path,
    chapters_from: Option<usize>,
    metadata_from: Option<usize>,
) -> MuxValidation {
    let mut validation = MuxValidation::default();
    if files.is_empty() {
        validation.errors.push("请先添加要混流的文件".to_string());
        return validation;
    }
    for input in files {
        if !input.path.is_file() {
            validation
                .errors
                .push(format!("文件不存在：{}", input.path.display()));
            return validation;
        }
    }
    let mut mapped = 0usize;
    for input in files {
        for kind in [
            MuxStreamKind::Video,
            MuxStreamKind::Audio,
            MuxStreamKind::Subtitle,
        ] {
            for reference in input.streams(kind) {
                mapped += 1;
                if let Some(media) = &input.media {
                    let type_count = media
                        .streams
                        .iter()
                        .filter(|stream| stream.codec_type == kind.codec_type())
                        .count();
                    if reference.index >= type_count {
                        validation.warnings.push(format!(
                            "{}：{}流索引 {} 不存在（-map 带 ?，缺失时将被忽略）",
                            input.path.display(),
                            kind.label(),
                            reference.index
                        ));
                    }
                }
            }
        }
    }
    let output_text = path_arg(output).trim().to_string();
    if output_text.is_empty() {
        validation.errors.push("请设置输出目标文件".to_string());
        return validation;
    }
    if let Some(parent) = Path::new(&output_text).parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        validation.errors.push("输出目录不存在".to_string());
        return validation;
    }
    if mapped == 0 {
        validation
            .errors
            .push("请至少指定一个要混流的媒体流".to_string());
    }
    if chapters_from.is_some_and(|index| index >= files.len()) {
        validation
            .warnings
            .push(format!("章节来源输入序号越界（共 {} 个输入）", files.len()));
    }
    if metadata_from.is_some_and(|index| index >= files.len()) {
        validation.warnings.push(format!(
            "元数据来源输入序号越界（共 {} 个输入）",
            files.len()
        ));
    }
    validation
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

    fn input(path: &str, video: &str, audio: &str, subtitle: &str) -> MuxInput {
        MuxInput::from_text(path, None, video, audio, subtitle).expect("流索引应有效")
    }

    #[test]
    fn parse_stream_tokens_accepts_3fui_forms() {
        assert_eq!(
            parse_stream_token("0:v:1").unwrap(),
            MuxStreamRef::new(0, 1)
        );
        assert_eq!(parse_stream_token("v:1").unwrap(), MuxStreamRef::local(1));
        assert_eq!(parse_stream_token("2").unwrap(), MuxStreamRef::local(2));
        assert_eq!(
            parse_stream_token("1:A:0").unwrap(),
            MuxStreamRef::new(1, 0)
        );
        assert!(parse_stream_token("x:1").is_err());
        assert!(parse_stream_token("").is_err());
        assert!(parse_stream_token("v:-1").is_err());

        assert_eq!(
            parse_stream_list("0:v:0, v:1,2", 3).unwrap(),
            vec![
                MuxStreamRef::new(0, 0),
                MuxStreamRef::new(3, 1),
                MuxStreamRef::new(3, 2)
            ]
        );
    }

    #[test]
    fn mux_command_maps_textual_streams_and_dispositions() {
        let files = vec![
            input("/videos/输入 0.mkv", "0:v:0", "0:a:1", "0:s:0"),
            input("/videos/输入 1.mkv", "1:v:0", "1:a:0", ""),
        ];
        let defaults = MuxDefaults {
            video: Some(0),
            audio: Some(1),
            subtitle: Some(0),
        };
        let command = build_mux_command(
            &files,
            Path::new("/outputs/混流 输出.mkv"),
            Some(1),
            Some(0),
            &defaults,
        )
        .expect("应生成混流命令");

        assert_eq!(command.program, ToolProgram::Ffmpeg);
        assert_eq!(
            command.argv,
            vec![
                "-hide_banner",
                "-nostdin",
                "-i",
                "/videos/输入 0.mkv",
                "-i",
                "/videos/输入 1.mkv",
                "-map",
                "0:v:0?",
                "-map",
                "0:a:1?",
                "-map",
                "0:s:0?",
                "-map",
                "1:v:0?",
                "-map",
                "1:a:0?",
                "-map_chapters",
                "1",
                "-map_metadata",
                "0",
                "-disposition:v",
                "0",
                "-disposition:v:0",
                "default",
                "-disposition:a",
                "0",
                "-disposition:a:1",
                "default",
                "-disposition:s",
                "0",
                "-disposition:s:0",
                "default",
                "-c",
                "copy",
                "/outputs/混流 输出.mkv",
                "-y",
            ]
        );
        assert!(command.display().starts_with("ffmpeg -hide_banner"));
        assert!(command.description().contains("混流"));
    }

    #[test]
    fn mux_uses_column_kind_and_fallback_input_like_3fui() {
        // token 内类型与列不一致时，3FUI 仍按列类型生成；行内 token 使用 fallback 行号。
        let mut second = input("/videos/b.mkv", "v:2", "", "");
        // 3FUI `更新文件索引号`：行内 token 的输入序号刷新为当前行号。
        second.retarget(1);
        let files = vec![input("/videos/a.mkv", "v:1", "0:a:0", ""), second];
        let command = build_mux_command(
            &files,
            Path::new("/o.mkv"),
            None,
            None,
            &MuxDefaults::default(),
        )
        .unwrap();
        assert!(
            command
                .argv
                .windows(2)
                .any(|pair| pair == ["-map", "0:v:1?"])
        );
        assert!(
            command
                .argv
                .windows(2)
                .any(|pair| pair == ["-map", "0:a:0?"])
        );
        assert!(
            command
                .argv
                .windows(2)
                .any(|pair| pair == ["-map", "1:v:2?"])
        );
        assert!(!command.argv.iter().any(|arg| arg == "-map_chapters"));
    }

    #[test]
    fn mux_default_options_follow_mapped_streams() {
        let files = vec![
            input("/v/a.mkv", "0:v:0,0:v:1", "0:a:0", ""),
            input("/v/b.mkv", "1:v:0", "1:a:0,1:a:1", ""),
        ];
        let video = default_stream_options(&files, MuxStreamKind::Video);
        assert_eq!(video.len(), 3);
        assert_eq!(video[0].display, "0:v:0");
        assert_eq!(video[1].display, "0:v:1");
        assert_eq!(video[2].display, "1:v:0");
        assert_eq!(video[1].output_index, 1);
        assert_eq!(video[2].input_index, 1);
        let audio = default_stream_options(&files, MuxStreamKind::Audio);
        assert_eq!(audio.len(), 3);
        assert_eq!(audio[2].display, "1:a:1");
        assert_eq!(audio[2].output_index, 2);
    }

    #[test]
    fn mux_silently_skips_out_of_range_default() {
        let files = vec![input("/v/a.mkv", "v:0", "", "")];
        let command = build_mux_command(
            &files,
            Path::new("/o.mkv"),
            None,
            None,
            &MuxDefaults {
                video: Some(5),
                ..MuxDefaults::default()
            },
        )
        .unwrap();
        assert!(
            !command
                .argv
                .iter()
                .any(|arg| arg.starts_with("-disposition"))
        );
    }

    #[test]
    fn mux_validation_matches_3fui_checks_and_warns_missing_streams() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-mux-validate-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let first = dir.join("a.mkv");
        let second = dir.join("b.mkv");
        std::fs::write(&first, b"x").expect("写文件");
        std::fs::write(&second, b"x").expect("写文件");

        let empty = validate_mux_inputs(&[], Path::new("/o.mkv"), None, None);
        assert_eq!(empty.errors, vec!["请先添加要混流的文件".to_string()]);

        let missing = validate_mux_inputs(
            &[input("/definitely/missing.mkv", "v:0", "", "")],
            Path::new("/o.mkv"),
            None,
            None,
        );
        assert!(missing.errors[0].contains("文件不存在"));

        let no_output = validate_mux_inputs(
            &[input(&first.to_string_lossy(), "v:0", "", "")],
            Path::new(""),
            None,
            None,
        );
        assert_eq!(no_output.errors, vec!["请设置输出目标文件".to_string()]);

        let bad_dir = validate_mux_inputs(
            &[input(&first.to_string_lossy(), "v:0", "", "")],
            &dir.join("no-such-dir").join("o.mkv"),
            None,
            None,
        );
        assert_eq!(bad_dir.errors, vec!["输出目录不存在".to_string()]);

        let no_streams = validate_mux_inputs(
            &[input(&first.to_string_lossy(), "", "", "")],
            &dir.join("out.mkv"),
            None,
            None,
        );
        assert_eq!(
            no_streams.errors,
            vec!["请至少指定一个要混流的媒体流".to_string()]
        );

        // 媒体信息存在时，缺失索引只警告不阻断。
        let mut with_media = MuxInput::from_text(
            second.to_string_lossy().into_owned(),
            Some(media("probe_chapters_tags.json")),
            "v:9",
            "",
            "",
        )
        .unwrap();
        with_media.retarget(0);
        let validation = validate_mux_inputs(&[with_media], &dir.join("out.mkv"), None, None);
        assert!(validation.is_ok(), "缺失流不应阻断：{validation:?}");
        assert!(
            validation
                .warnings
                .iter()
                .any(|warning| warning.contains("不存在")),
            "{validation:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mux_all_streams_helper_uses_media_order() {
        let files = vec![MuxInput::with_all_streams(
            "/videos/a.mkv",
            media("probe_chapters_tags.json"),
        )];
        assert!(!files[0].video.is_empty());
        assert!(!files[0].audio.is_empty());
        assert!(!files[0].subtitle.is_empty());
        let command = build_mux_command(
            &files,
            Path::new("/o.mkv"),
            None,
            None,
            &MuxDefaults::default(),
        )
        .unwrap();
        assert!(
            command
                .argv
                .windows(2)
                .any(|pair| pair == ["-map", "0:v:0?"])
        );
    }
}
