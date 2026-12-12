//! Whisper 字幕生成（Task 36）：用 ffmpeg `whisper` 音频滤镜从视频/音频生成字幕。
//!
//! 对照 research `tools-and-monitoring.md` §Whisper：
//! ```text
//! ffmpeg -hide_banner -nostdin -y -i "<in>" [-map 0:a:<idx>] -vn -sn -dn \
//!   -af "whisper=model='<model>':language=<lang>:translate=<true|false>:queue=<n>\
//!   [:use_gpu=true:gpu_device=<n>|:use_gpu=false]:destination='<out>':format=<srt|text|json>\
//!   [:max_len=<n>][:vad_model='<vad>':vad_threshold=...\
//!   :vad_min_speech_duration=...:vad_min_silence_duration=...]" -f null -
//! ```
//! - 模型文件（whisper.cpp ggml `.bin`）由用户自备；
//! - `queue` 1–60（默认 20）、`max_len` 0–100（0 = 不限，不写参数）；
//! - VAD 模型未设置时阈值/最短语音/最短静音全部不写（3FUI 同样忽略）；
//! - GPU：自动不写 `use_gpu`；启用写 `use_gpu=true:gpu_device=N`；禁用写 `use_gpu=false`；
//! - **能力探测**：本机 ffmpeg 没有 `whisper` 滤镜时返回中文错误（[`ToolError::CapabilityMissing`]），
//!   由调用方用 `platform::ffmpeg::FfmpegCapabilities.filters` 判断；
//! - 可选 srt → vtt 后处理（[`srt_to_vtt`]，3FUI 不做、Rust 增强）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::{path_arg, ToolCommand, ToolError, ToolProgram};

/// Whisper 字幕语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhisperLanguage {
    /// 自动检测。
    Auto,
    /// 中文。
    Zh,
    /// 英语。
    En,
    /// 日语。
    Ja,
    /// 韩语。
    Ko,
    /// 法语。
    Fr,
    /// 德语。
    De,
    /// 西班牙语。
    Es,
    /// 俄语。
    Ru,
    /// 意大利语。
    It,
    /// 葡萄牙语。
    Pt,
    /// 越南语。
    Vi,
}

impl WhisperLanguage {
    /// 滤镜参数值。
    pub fn as_arg(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Zh => "zh",
            Self::En => "en",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::Fr => "fr",
            Self::De => "de",
            Self::Es => "es",
            Self::Ru => "ru",
            Self::It => "it",
            Self::Pt => "pt",
            Self::Vi => "vi",
        }
    }

    /// 3FUI 界面列出的全部语言（顺序与 research 一致）。
    pub fn all() -> &'static [Self] {
        &[
            Self::Auto,
            Self::Zh,
            Self::En,
            Self::Ja,
            Self::Ko,
            Self::Fr,
            Self::De,
            Self::Es,
            Self::Ru,
            Self::It,
            Self::Pt,
            Self::Vi,
        ]
    }
}

/// 字幕输出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhisperFormat {
    /// SubRip（.srt）。
    Srt,
    /// 纯文本（.txt）。
    Text,
    /// JSON（.json）。
    Json,
}

impl WhisperFormat {
    /// 滤镜 `format=` 参数值。
    pub fn as_arg(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

/// GPU 使用策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhisperGpu {
    /// 自动（不写 `use_gpu`，由滤镜/驱动决定）。
    Auto,
    /// 强制启用并指定设备。
    Enabled {
        /// GPU 设备号。
        device: u32,
    },
    /// 强制禁用。
    Disabled,
}

/// Whisper 字幕生成参数。
#[derive(Debug, Clone, PartialEq)]
pub struct WhisperOptions {
    /// 输入视频/音频文件。
    pub input: PathBuf,
    /// 音频流在本类型内的序号（`-map 0:a:<idx>`；`None` = 不显式 map）。
    pub audio_stream: Option<usize>,
    /// whisper.cpp ggml 模型路径。
    pub model: PathBuf,
    /// 语言。
    pub language: WhisperLanguage,
    /// 是否翻译成英语。
    pub translate: bool,
    /// 并行队列长度（1–60，超范围截断）。
    pub queue: u32,
    /// GPU 策略。
    pub gpu: WhisperGpu,
    /// 输出文件路径（不能与输入相同）。
    pub destination: PathBuf,
    /// 输出格式。
    pub format: WhisperFormat,
    /// 单行最大长度（0–100，0 = 不限，超范围截断）。
    pub max_len: u32,
    /// VAD 模型路径（可选；不设置时不写任何 VAD 参数）。
    pub vad_model: Option<PathBuf>,
    /// VAD 阈值（0–1，默认 0.5；仅 VAD 模型存在时写入）。
    pub vad_threshold: Option<f64>,
    /// VAD 最短语音持续时间（秒，0–5，默认 0.1；仅 VAD 模型存在时写入）。
    pub vad_min_speech_duration: Option<f64>,
    /// VAD 最短静音持续时间（秒，0–5，默认 0.5；仅 VAD 模型存在时写入）。
    pub vad_min_silence_duration: Option<f64>,
}

impl WhisperOptions {
    /// 新建参数（其余字段用推荐默认值：自动语言 / 不翻译 / queue 20 / max_len 42 / 自动 GPU）。
    pub fn new(
        input: impl Into<PathBuf>,
        model: impl Into<PathBuf>,
        destination: impl Into<PathBuf>,
        format: WhisperFormat,
    ) -> Self {
        Self {
            input: input.into(),
            audio_stream: None,
            model: model.into(),
            language: WhisperLanguage::Auto,
            translate: false,
            queue: 20,
            gpu: WhisperGpu::Auto,
            destination: destination.into(),
            format,
            max_len: 42,
            vad_model: None,
            vad_threshold: Some(0.5),
            vad_min_speech_duration: Some(0.1),
            vad_min_silence_duration: Some(0.5),
        }
    }
}

/// 构造 Whisper 字幕命令。
///
/// `available_filters` 为本机 ffmpeg 的滤镜集合（`FfmpegCapabilities.filters`）；
/// 缺少 `whisper` 时返回 [`ToolError::CapabilityMissing`]（中文提示）。
pub fn build_whisper_command(
    options: &WhisperOptions,
    available_filters: &HashSet<String>,
) -> Result<ToolCommand, ToolError> {
    if !available_filters.contains("whisper") {
        return Err(ToolError::CapabilityMissing {
            filter: "whisper",
            feature: "Whisper 字幕生成",
        });
    }
    if options.input.as_os_str().is_empty() {
        return Err(ToolError::InvalidArgument("输入文件路径为空".to_string()));
    }
    if options.model.as_os_str().is_empty() {
        return Err(ToolError::InvalidArgument(
            "Whisper 模型路径为空".to_string(),
        ));
    }
    if options.destination.as_os_str().is_empty() {
        return Err(ToolError::InvalidArgument("输出文件路径为空".to_string()));
    }
    if path_arg(&options.input) == path_arg(&options.destination) {
        return Err(ToolError::InvalidArgument(
            "字幕输出不能覆盖输入文件".to_string(),
        ));
    }
    let queue = options.queue.clamp(1, 60);
    let max_len = options.max_len.min(100);
    let filter = build_filter_string(options, queue, max_len);

    let mut argv: Vec<String> = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-y".to_string(),
        "-i".to_string(),
        path_arg(&options.input),
    ];
    if let Some(stream_index) = options.audio_stream {
        argv.push("-map".to_string());
        argv.push(format!("0:a:{stream_index}"));
    }
    argv.extend([
        "-vn".to_string(),
        "-sn".to_string(),
        "-dn".to_string(),
        "-af".to_string(),
        filter,
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ]);
    let description = format!(
        "Whisper 字幕：{} → {}（{}，语言 {}）",
        options.input.display(),
        options.destination.display(),
        options.format.as_arg(),
        options.language.as_arg()
    );
    Ok(ToolCommand::new(
        ToolProgram::Ffmpeg,
        argv,
        description,
        Some(options.destination.clone()),
    ))
}

/// 按 3FUI `验证任务参数` 校验路径（存在性/输出目录/覆盖输入）。
///
/// 纯文件系统校验，与命令构造分离，便于 UI 在入队前给出与 3FUI 相同的中文提示。
pub fn validate_whisper_options(options: &WhisperOptions) -> Result<(), ToolError> {
    let input = path_arg(&options.input);
    if input.trim().is_empty() {
        return Err(ToolError::InvalidArgument("请先选择输入文件".to_string()));
    }
    if !options.input.is_file() {
        return Err(ToolError::InvalidArgument("输入文件不存在".to_string()));
    }
    if path_arg(&options.model).trim().is_empty() {
        return Err(ToolError::InvalidArgument(
            "请选择 Whisper 模型文件".to_string(),
        ));
    }
    if !options.model.is_file() {
        return Err(ToolError::InvalidArgument(
            "Whisper 模型文件不存在".to_string(),
        ));
    }
    if let Some(vad_model) = &options.vad_model {
        if !path_arg(vad_model).trim().is_empty() && !vad_model.is_file() {
            return Err(ToolError::InvalidArgument(
                "VAD 模型文件不存在；不使用 VAD 可以留空".to_string(),
            ));
        }
    }
    if path_arg(&options.destination).trim().is_empty() {
        return Err(ToolError::InvalidArgument("请设置输出文件".to_string()));
    }
    if let Some(parent) = options.destination.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err(ToolError::InvalidArgument("输出目录不存在".to_string()));
        }
    }
    if path_arg(&options.input) == path_arg(&options.destination) {
        return Err(ToolError::InvalidArgument(
            "输出文件不能覆盖输入文件".to_string(),
        ));
    }
    Ok(())
}

/// 构造 `-af` 滤镜字符串。
fn build_filter_string(options: &WhisperOptions, queue: u32, max_len: u32) -> String {
    let mut filter = format!(
        "whisper=model={}:language={}:translate={}:queue={queue}",
        filter_single_quote(&path_arg(&options.model)),
        options.language.as_arg(),
        if options.translate { "true" } else { "false" }
    );
    match options.gpu {
        WhisperGpu::Auto => {}
        WhisperGpu::Enabled { device } => {
            filter.push_str(":use_gpu=true");
            filter.push_str(&format!(":gpu_device={device}"));
        }
        WhisperGpu::Disabled => filter.push_str(":use_gpu=false"),
    }
    filter.push_str(&format!(
        ":destination={}:format={}",
        filter_single_quote(&path_arg(&options.destination)),
        options.format.as_arg()
    ));
    if max_len > 0 {
        filter.push_str(&format!(":max_len={max_len}"));
    }
    if let Some(vad_model) = &options.vad_model {
        filter.push_str(&format!(
            ":vad_model={}",
            filter_single_quote(&path_arg(vad_model))
        ));
        // 3FUI：VAD 模型存在时固定写阈值/最短语音/最短静音三个子参数。
        if let Some(threshold) = options.vad_threshold {
            if threshold.is_finite() && (0.0..=1.0).contains(&threshold) {
                filter.push_str(&format!(":vad_threshold={}", format_number(threshold)));
            }
        }
        if let Some(duration) = options.vad_min_speech_duration {
            if duration.is_finite() && (0.0..=5.0).contains(&duration) {
                filter.push_str(&format!(
                    ":vad_min_speech_duration={}",
                    format_number(duration)
                ));
            }
        }
        if let Some(duration) = options.vad_min_silence_duration {
            if duration.is_finite() && (0.0..=5.0).contains(&duration) {
                filter.push_str(&format!(
                    ":vad_min_silence_duration={}",
                    format_number(duration)
                ));
            }
        }
    }
    filter
}

/// 滤镜值单引号转义（`'` → `'\''`，反斜杠 → `/` 以兼容 filtergraph 解析）。
fn filter_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "/").replace('\'', "'\\''"))
}

fn format_number(value: f64) -> String {
    let text = format!("{value:.6}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 可选后处理：srt → vtt（保留 cue 文本、时间戳 `,` 改 `.`、去掉纯序号行）。
pub fn srt_to_vtt(srt: &str) -> String {
    let mut output = String::from("WEBVTT\n\n");
    let mut block_lines: Vec<&str> = Vec::new();
    let flush = |block_lines: &mut Vec<&str>, output: &mut String| {
        if block_lines.is_empty() {
            return;
        }
        // 第一个纯数字行是 SRT 序号，WebVTT 可省略。
        let mut lines = block_lines.iter().copied().peekable();
        if let Some(first) = lines.peek() {
            if first.trim().chars().all(|ch| ch.is_ascii_digit()) && !first.trim().is_empty() {
                lines.next();
            }
        }
        let mut body: Vec<String> = lines.map(|line| line.to_string()).collect();
        if let Some(timestamp) = body.first_mut() {
            *timestamp = timestamp.replace(',', ".");
        }
        if !body.is_empty() {
            output.push_str(&body.join("\n"));
            output.push_str("\n\n");
        }
        block_lines.clear();
    };
    for line in srt.lines() {
        if line.trim().is_empty() {
            flush(&mut block_lines, &mut output);
        } else {
            block_lines.push(line);
        }
    }
    flush(&mut block_lines, &mut output);
    output
}

/// 输出格式对应的扩展名（UI 自动补后缀）。
pub fn extension_for_format(format: WhisperFormat) -> &'static str {
    match format {
        WhisperFormat::Srt => "srt",
        WhisperFormat::Text => "txt",
        WhisperFormat::Json => "json",
    }
}

/// 把输出路径的扩展名改成指定格式（若路径无扩展名或扩展名不匹配）。
pub fn with_format_extension(path: &Path, format: WhisperFormat) -> PathBuf {
    path.with_extension(extension_for_format(format))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whisper_caps() -> HashSet<String> {
        ["whisper", "scale", "trim"]
            .iter()
            .map(|name| name.to_string())
            .collect()
    }

    fn sample_options() -> WhisperOptions {
        WhisperOptions::new(
            "/videos/输入.mkv",
            "/models/ggml-medium.bin",
            "/outputs/输入字幕.srt",
            WhisperFormat::Srt,
        )
    }

    #[test]
    fn whisper_command_arguments_and_capability_error() {
        let options = sample_options();
        let command = build_whisper_command(&options, &whisper_caps()).expect("应生成命令");
        assert_eq!(command.program, ToolProgram::Ffmpeg);
        assert_eq!(command.argv[0], "-hide_banner");
        assert_eq!(command.argv[1], "-nostdin");
        assert_eq!(command.argv[2], "-y");
        assert_eq!(command.argv[3], "-i");
        assert_eq!(command.argv[4], "/videos/输入.mkv");
        assert!(
            !command.argv.iter().any(|arg| arg == "-map"),
            "未指定音频流时不写 -map"
        );
        let af_position = command
            .argv
            .iter()
            .position(|arg| arg == "-af")
            .expect("应有 -af");
        let filter = &command.argv[af_position + 1];
        assert!(filter.starts_with("whisper=model='/models/ggml-medium.bin'"));
        assert!(filter.contains(":language=auto"));
        assert!(filter.contains(":translate=false"));
        assert!(filter.contains(":queue=20"));
        assert!(filter.contains(":destination='/outputs/输入字幕.srt'"));
        assert!(filter.contains(":format=srt"));
        assert!(filter.contains(":max_len=42"));
        assert!(!filter.contains("use_gpu"), "自动模式不写 use_gpu");
        assert_eq!(command.argv.last().map(String::as_str), Some("-"));
        assert!(command.argv.windows(2).any(|pair| pair == ["-vn", "-sn"]));
        assert!(command.argv.iter().any(|arg| arg == "-dn"));
        assert!(command.argv.windows(2).any(|pair| pair == ["-f", "null"]));
        assert!(command.description().contains("Whisper"));

        // 能力缺失：中文错误。
        let err = build_whisper_command(&options, &HashSet::new()).expect_err("缺 whisper 应报错");
        assert!(matches!(
            err,
            ToolError::CapabilityMissing {
                filter: "whisper",
                ..
            }
        ));
        let message = err.to_string();
        assert!(message.contains("whisper"));
        assert!(message.contains("缺少"));
    }

    #[test]
    fn whisper_maps_audio_stream_and_gpu_modes() {
        let mut options = sample_options();
        options.audio_stream = Some(1);
        options.translate = true;
        options.queue = 999; // 截断到 60
        options.max_len = 200; // 截断到 100
        options.gpu = WhisperGpu::Enabled { device: 2 };
        let command = build_whisper_command(&options, &whisper_caps()).unwrap();
        assert!(command
            .argv
            .windows(2)
            .any(|pair| pair == ["-map", "0:a:1"]));
        let filter = &command.argv[command.argv.iter().position(|arg| arg == "-af").unwrap() + 1];
        assert!(filter.contains(":queue=60"));
        assert!(filter.contains(":max_len=100"));
        assert!(filter.contains(":translate=true"));
        assert!(filter.contains(":use_gpu=true:gpu_device=2"));

        options.gpu = WhisperGpu::Disabled;
        let command = build_whisper_command(&options, &whisper_caps()).unwrap();
        let filter = &command.argv[command.argv.iter().position(|arg| arg == "-af").unwrap() + 1];
        assert!(filter.contains(":use_gpu=false"));
        assert!(!filter.contains("gpu_device"));
    }

    #[test]
    fn whisper_vad_options_and_escaping() {
        let mut options = sample_options();
        options.model = PathBuf::from("/models/带 空格/ggml's.bin");
        options.vad_model = Some(PathBuf::from("/models/vad.bin"));
        options.vad_threshold = Some(0.5);
        options.vad_min_speech_duration = Some(0.1);
        options.vad_min_silence_duration = Some(0.5);
        let command = build_whisper_command(&options, &whisper_caps()).unwrap();
        let filter = &command.argv[command.argv.iter().position(|arg| arg == "-af").unwrap() + 1];
        assert!(filter.contains("model='/models/带 空格/ggml'\\''s.bin'"));
        assert!(filter.contains(":vad_model='/models/vad.bin'"));
        assert!(filter.contains(":vad_threshold=0.5"));
        assert!(filter.contains(":vad_min_speech_duration=0.1"));
        assert!(filter.contains(":vad_min_silence_duration=0.5"));

        // VAD 关闭时阈值/最短语音/最短静音都不写（3FUI 忽略未启用的参数）。
        options.vad_model = None;
        let command = build_whisper_command(&options, &whisper_caps()).unwrap();
        let filter = &command.argv[command.argv.iter().position(|arg| arg == "-af").unwrap() + 1];
        assert!(
            !filter.contains("vad_"),
            "VAD 关闭时不应写 VAD 参数：{filter}"
        );
    }

    #[test]
    fn whisper_omits_zero_max_len_like_3fui() {
        let mut options = sample_options();
        options.max_len = 0;
        let command = build_whisper_command(&options, &whisper_caps()).unwrap();
        let filter = &command.argv[command.argv.iter().position(|arg| arg == "-af").unwrap() + 1];
        assert!(
            !filter.contains("max_len"),
            "max_len=0 不应写参数：{filter}"
        );
    }

    #[test]
    fn whisper_validation_checks_paths_and_output_dir() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-whisper-validate-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let input = dir.join("in.mkv");
        let model = dir.join("ggml.bin");
        let vad = dir.join("vad.bin");
        std::fs::write(&input, b"x").expect("写输入");
        std::fs::write(&model, b"x").expect("写模型");
        std::fs::write(&vad, b"x").expect("写 VAD");

        let mut options =
            WhisperOptions::new(&input, &model, dir.join("out.srt"), WhisperFormat::Srt);
        assert!(validate_whisper_options(&options).is_ok());
        options.input = dir.join("missing.mkv");
        assert_eq!(
            validate_whisper_options(&options).unwrap_err().to_string(),
            "参数无效：输入文件不存在"
        );
        options.input = input.clone();
        options.model = dir.join("missing.bin");
        assert_eq!(
            validate_whisper_options(&options).unwrap_err().to_string(),
            "参数无效：Whisper 模型文件不存在"
        );
        options.model = model.clone();
        options.vad_model = Some(dir.join("missing-vad.bin"));
        assert!(validate_whisper_options(&options)
            .unwrap_err()
            .to_string()
            .contains("VAD 模型文件不存在"));
        options.vad_model = None;
        options.destination = PathBuf::new();
        assert_eq!(
            validate_whisper_options(&options).unwrap_err().to_string(),
            "参数无效：请设置输出文件"
        );
        options.destination = dir.join("no-dir").join("out.srt");
        assert_eq!(
            validate_whisper_options(&options).unwrap_err().to_string(),
            "参数无效：输出目录不存在"
        );
        options.destination = input.clone();
        assert_eq!(
            validate_whisper_options(&options).unwrap_err().to_string(),
            "参数无效：输出文件不能覆盖输入文件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whisper_rejects_overwriting_input() {
        let mut options = sample_options();
        options.destination = options.input.clone();
        let err = build_whisper_command(&options, &whisper_caps()).expect_err("覆盖输入应报错");
        assert!(matches!(err, ToolError::InvalidArgument(_)));
        assert!(err.to_string().contains("覆盖"));
    }

    #[test]
    fn srt_to_vtt_converts_timestamps_and_drops_indices() {
        let srt = "1\n00:00:00,000 --> 00:00:01,500\n你好，世界\n\n2\n00:00:01,600 --> 00:00:02,900\n第二行\n";
        let vtt = srt_to_vtt(srt);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:00.000 --> 00:00:01.500"));
        assert!(vtt.contains("你好，世界"));
        assert!(!vtt.contains("\n1\n"), "SRT 序号应去掉：{vtt}");
        assert!(vtt.trim_end().ends_with("第二行"));
    }

    #[test]
    fn format_extensions() {
        assert_eq!(extension_for_format(WhisperFormat::Srt), "srt");
        assert_eq!(extension_for_format(WhisperFormat::Text), "txt");
        let path = with_format_extension(Path::new("/o/字幕.txt"), WhisperFormat::Srt);
        assert_eq!(path, PathBuf::from("/o/字幕.srt"));
    }
}
