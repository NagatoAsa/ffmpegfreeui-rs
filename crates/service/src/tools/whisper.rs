//! Whisper 字幕：请求 DTO → core `WhisperOptions`、参数校验与命令构建。
//!
//! 命令经 FFmpeg `whisper` 滤镜执行（需要当前 ffmpeg 具备 `whisper` 滤镜）；任务经
//! `AddCommandLineTask` 入队（Primary 功能、允许参与自动调度）。Whisper 模型/VAD 模型为
//! 只读素材，不设媒体根限制，但必须是存在文件（`validate_whisper_options`）。

use std::collections::HashSet;
use std::path::PathBuf;

use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::whisper::{
    WhisperFormat, WhisperGpu, WhisperLanguage, WhisperOptions,
};

use crate::api::tools::{WhisperFormatDto, WhisperGpuDto, WhisperLanguageDto, WhisperRequest};

/// Whisper 规划结果（不写文件、不入队）。
#[derive(Debug, Clone)]
pub struct WhisperPlan {
    /// 转换后的 core 参数（校验失败时仍尽量保留，便于诊断）。
    pub options: Option<WhisperOptions>,
    /// 规划出的命令（校验/构建失败时为 `None`）。
    pub command: Option<ToolCommand>,
    /// 建议任务名（`Whisper 生成字幕 {stem}`）。
    pub task_name: String,
    /// 输入文件。
    pub input: Option<PathBuf>,
    /// 输出文件路径。
    pub destination: PathBuf,
    /// 非阻断警告。
    pub warnings: Vec<String>,
    /// 阻断错误（非空时不入队）。
    pub errors: Vec<String>,
}

impl Default for WhisperPlan {
    fn default() -> Self {
        Self {
            options: None,
            command: None,
            task_name: String::new(),
            input: None,
            destination: PathBuf::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
        }
    }
}

/// API 语言 DTO → core 语言。
pub fn map_language(dto: WhisperLanguageDto) -> WhisperLanguage {
    match dto {
        WhisperLanguageDto::Auto => WhisperLanguage::Auto,
        WhisperLanguageDto::Zh => WhisperLanguage::Zh,
        WhisperLanguageDto::En => WhisperLanguage::En,
        WhisperLanguageDto::Ja => WhisperLanguage::Ja,
        WhisperLanguageDto::Ko => WhisperLanguage::Ko,
        WhisperLanguageDto::Fr => WhisperLanguage::Fr,
        WhisperLanguageDto::De => WhisperLanguage::De,
        WhisperLanguageDto::Es => WhisperLanguage::Es,
        WhisperLanguageDto::Ru => WhisperLanguage::Ru,
        WhisperLanguageDto::It => WhisperLanguage::It,
        WhisperLanguageDto::Pt => WhisperLanguage::Pt,
        WhisperLanguageDto::Vi => WhisperLanguage::Vi,
    }
}

/// API 格式 DTO → core 格式。
pub fn map_format(dto: WhisperFormatDto) -> WhisperFormat {
    match dto {
        WhisperFormatDto::Srt => WhisperFormat::Srt,
        WhisperFormatDto::Text => WhisperFormat::Text,
        WhisperFormatDto::Json => WhisperFormat::Json,
    }
}

/// API GPU DTO → core GPU 策略。
pub fn map_gpu(dto: WhisperGpuDto) -> WhisperGpu {
    match dto {
        WhisperGpuDto::Auto => WhisperGpu::Auto,
        WhisperGpuDto::Enabled { device } => WhisperGpu::Enabled { device },
        WhisperGpuDto::Disabled => WhisperGpu::Disabled,
    }
}

/// API 请求 → core `WhisperOptions`。
pub fn options_from_request(request: &WhisperRequest) -> WhisperOptions {
    WhisperOptions {
        input: PathBuf::from(request.input.trim()),
        audio_stream: request.audio_stream,
        model: PathBuf::from(request.model.trim()),
        language: map_language(request.language),
        translate: request.translate,
        queue: request.queue,
        gpu: map_gpu(request.gpu),
        destination: PathBuf::from(request.destination.trim()),
        format: map_format(request.format),
        max_len: request.max_len,
        vad_model: request
            .vad_model
            .as_ref()
            .map(|model| PathBuf::from(model.trim()))
            .filter(|model| !model.as_os_str().is_empty()),
        vad_threshold: request.vad_threshold,
        vad_min_speech_duration: request.vad_min_speech_duration,
        vad_min_silence_duration: request.vad_min_silence_duration,
    }
}

/// 纯规划 Whisper 请求：不读盘/不探测。
///
/// `filters` 为注入的当前 ffmpeg 滤镜集合；`None` = 纯规划未注入（按具备 `whisper` 滤镜
/// 生成命令，能力与文件存在性由 `prepare`/`run` 校验）。
pub fn plan_whisper(request: &WhisperRequest, filters: Option<&HashSet<String>>) -> WhisperPlan {
    let options = options_from_request(request);
    let stem = options
        .destination
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "字幕".to_owned());
    let mut plan = WhisperPlan {
        input: Some(options.input.clone()),
        destination: options.destination.clone(),
        task_name: format!("Whisper 生成字幕 {stem}"),
        options: Some(options.clone()),
        ..WhisperPlan::default()
    };
    // 纯结构校验（文件存在性/输出目录/滤镜能力由 prepare/run 校验）。
    if options.input.as_os_str().is_empty() {
        plan.errors.push("请先选择输入文件".to_owned());
        return plan;
    }
    if options.model.as_os_str().is_empty() {
        plan.errors.push("请选择 Whisper 模型文件".to_owned());
        return plan;
    }
    if options.destination.as_os_str().is_empty() {
        plan.errors.push("请设置输出文件".to_owned());
        return plan;
    }
    if options.input == options.destination {
        plan.errors.push("输出文件不能覆盖输入文件".to_owned());
        return plan;
    }
    let synthetic;
    let filters = match filters {
        Some(filters) => filters,
        None => {
            synthetic = HashSet::from(["whisper".to_owned()]);
            &synthetic
        }
    };
    match ffmpegfreeui_rs_core::tools::whisper::build_whisper_command(&options, filters) {
        Ok(command) => plan.command = Some(command),
        Err(error) => plan.errors.push(error.to_string()),
    }
    plan
}
