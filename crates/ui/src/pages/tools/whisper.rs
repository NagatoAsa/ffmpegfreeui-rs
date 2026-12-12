//! Whisper 字幕生成页（对齐 3FUI `Form_v6_集成工具_Whisper生成字幕`）。
//!
//! 输入/模型/VAD/输出路径 + 语言/GPU/队列/VAD 子参数；「添加到编码队列」是唯一执行方式
//! （3FUI `使用命令行添加任务到编码队列`）。缺 `whisper` 滤镜时禁止提交并给出中文提示。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use eframe::egui;
use ffmpegfreeui_rs_core::tools::whisper::{
    build_whisper_command, extension_for_format, validate_whisper_options, with_format_extension,
    WhisperFormat, WhisperGpu, WhisperLanguage, WhisperOptions,
};

use crate::pages::tools::{
    enum_combo, path_row, path_row_with_picker, status_line, submit_queue_scheduled,
    take_dropped_paths,
};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// GPU 选择（UI 三态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuChoice {
    /// 自动（不写 use_gpu）。
    #[default]
    Auto,
    /// 强制启用并指定设备。
    Enabled {
        /// 设备号。
        device: u32,
    },
    /// 强制禁用。
    Disabled,
}

/// Whisper 页状态。
#[derive(Debug, Clone)]
pub struct WhisperPageState {
    /// 输入视频/音频文件。
    pub input: String,
    /// 音频流（同类型内序号，空=不显式 map）。
    pub audio_stream: String,
    /// whisper.cpp ggml 模型路径。
    pub model: String,
    /// 输出文件路径。
    pub destination: String,
    /// 上次自动生成的输出路径（用于像 3FUI 一样跟随输入/格式更新）。
    pub last_auto_destination: String,
    /// 语言。
    pub language: WhisperLanguage,
    /// 翻译为英语。
    pub translate: bool,
    /// 并行队列长度（1–60）。
    pub queue: i64,
    /// GPU 策略。
    pub gpu: GpuChoice,
    /// GPU 设备号（启用时有效）。
    pub gpu_device: i64,
    /// 输出格式。
    pub format: WhisperFormat,
    /// 单行最大长度（0–100）。
    pub max_len: i64,
    /// VAD 模型路径（可选）。
    pub vad_model: String,
    /// VAD 阈值（仅 VAD 模型存在时生效）。
    pub vad_threshold: String,
    /// VAD 最短语音持续时间（秒）。
    pub vad_min_speech_duration: String,
    /// VAD 最短静音持续时间（秒）。
    pub vad_min_silence_duration: String,
    /// 错误/警告。
    pub errors: Vec<String>,
    /// 状态文本。
    pub status: String,
}

impl Default for WhisperPageState {
    fn default() -> Self {
        Self {
            input: String::new(),
            audio_stream: "0".to_owned(),
            model: String::new(),
            destination: String::new(),
            last_auto_destination: String::new(),
            language: WhisperLanguage::Auto,
            translate: false,
            queue: 20,
            gpu: GpuChoice::Auto,
            gpu_device: 0,
            format: WhisperFormat::Srt,
            max_len: 42,
            vad_model: String::new(),
            vad_threshold: "0.5".to_owned(),
            vad_min_speech_duration: "0.1".to_owned(),
            vad_min_silence_duration: "0.5".to_owned(),
            errors: Vec::new(),
            status: String::new(),
        }
    }
}

/// 语言中文标签。
pub fn language_label(language: WhisperLanguage) -> &'static str {
    match language {
        WhisperLanguage::Auto => "自动检测",
        WhisperLanguage::Zh => "中文",
        WhisperLanguage::En => "英语",
        WhisperLanguage::Ja => "日语",
        WhisperLanguage::Ko => "韩语",
        WhisperLanguage::Fr => "法语",
        WhisperLanguage::De => "德语",
        WhisperLanguage::Es => "西班牙语",
        WhisperLanguage::Ru => "俄语",
        WhisperLanguage::It => "意大利语",
        WhisperLanguage::Pt => "葡萄牙语",
        WhisperLanguage::Vi => "越南语",
    }
}

/// 输出格式中文标签。
pub fn format_label(format: WhisperFormat) -> &'static str {
    match format {
        WhisperFormat::Srt => "SRT 字幕（.srt）",
        WhisperFormat::Text => "纯文本（.txt）",
        WhisperFormat::Json => "JSON（.json）",
    }
}

/// 本机 ffmpeg 是否包含 whisper 滤镜。
pub fn whisper_filter_available(filters: &HashSet<String>) -> bool {
    filters.contains("whisper")
}

/// 按输出格式同步输出文件后缀（空路径保持空）。
pub fn sync_destination_extension(destination: &mut String, format: WhisperFormat) {
    let trimmed = destination.trim();
    if trimmed.is_empty() {
        return;
    }
    let path = with_format_extension(Path::new(trimmed), format);
    *destination = path.to_string_lossy().into_owned();
}

/// 3FUI `生成自动输出文件名`：源目录 + 源词干 + 格式扩展名；用户手填后不覆盖。
pub fn sync_auto_destination(page: &mut WhisperPageState) {
    let input = page.input.trim();
    if input.is_empty() {
        return;
    }
    let current = page.destination.trim();
    let should_update = current.is_empty()
        || current == page.last_auto_destination.trim()
        || page.last_auto_destination.is_empty() && current.is_empty();
    if !should_update {
        return;
    }
    let stem = Path::new(input)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "whisper".to_owned());
    let destination = Path::new(input)
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(format!("{stem}.{}", extension_for_format(page.format)))
        .to_string_lossy()
        .into_owned();
    if destination == current && !current.is_empty() {
        return;
    }
    page.last_auto_destination = destination.clone();
    page.destination = destination;
}

/// 由 UI 状态构造 `WhisperOptions`（不依赖文件系统）。
pub fn build_options(page: &WhisperPageState) -> Result<WhisperOptions, String> {
    let input = page.input.trim();
    if input.is_empty() {
        return Err("请先选择输入文件".to_owned());
    }
    let model = page.model.trim();
    if model.is_empty() {
        return Err("请选择 Whisper 模型文件".to_owned());
    }
    let destination = page.destination.trim();
    if destination.is_empty() {
        return Err("请设置输出文件".to_owned());
    }
    let audio_stream = if page.audio_stream.trim().is_empty() {
        None
    } else {
        Some(
            page.audio_stream
                .trim()
                .parse::<usize>()
                .map_err(|_| "音频流索引必须是 0 或更大的整数".to_owned())?,
        )
    };
    let gpu = match page.gpu {
        GpuChoice::Auto => WhisperGpu::Auto,
        GpuChoice::Enabled { device } => WhisperGpu::Enabled { device },
        GpuChoice::Disabled => WhisperGpu::Disabled,
    };
    let vad_model = {
        let text = page.vad_model.trim();
        (!text.is_empty()).then(|| PathBuf::from(text))
    };
    // VAD 关闭时阈值/最短语音/最短静音全部忽略（不写参数）。
    let (vad_threshold, vad_min_speech_duration, vad_min_silence_duration) = if vad_model.is_some()
    {
        (
            Some(parse_vad_number(&page.vad_threshold, "VAD 阈值", 0.0, 1.0)?),
            Some(parse_vad_number(
                &page.vad_min_speech_duration,
                "VAD 最短语音持续时间",
                0.0,
                5.0,
            )?),
            Some(parse_vad_number(
                &page.vad_min_silence_duration,
                "VAD 最短静音持续时间",
                0.0,
                5.0,
            )?),
        )
    } else {
        (None, None, None)
    };
    Ok(WhisperOptions {
        input: PathBuf::from(input),
        audio_stream,
        model: PathBuf::from(model),
        language: page.language,
        translate: page.translate,
        queue: page.queue.clamp(1, 60) as u32,
        gpu,
        destination: PathBuf::from(destination),
        format: page.format,
        max_len: page.max_len.clamp(0, 100) as u32,
        vad_model,
        vad_threshold,
        vad_min_speech_duration,
        vad_min_silence_duration,
    })
}

fn parse_vad_number(text: &str, label: &str, min: f64, max: f64) -> Result<f64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    let value = text
        .parse::<f64>()
        .map_err(|_| format!("{label}不是有效数字"))?;
    if !value.is_finite() || value < min || value > max {
        return Err(format!("{label}必须在 {min} 到 {max} 之间"));
    }
    Ok(value)
}

/// 渲染 Whisper 页。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut WhisperPageState) {
    let theme = theme::current(ui.ctx());

    // 拖放：第一个文件作为输入并同步自动输出名。
    let dropped = take_dropped_paths(ui);
    if let Some(path) = dropped.first() {
        let previous = page.input.clone();
        page.input = path.to_string_lossy().into_owned();
        if previous != page.input {
            sync_auto_destination(page);
        }
    }

    // 能力探测提示。
    let filters = app.capabilities.as_ref().map(|caps| caps.filters.clone());
    let available = filters.as_ref().map(whisper_filter_available);
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(
            if available == Some(false) {
                theme.error.r()
            } else {
                theme.success.r()
            },
            if available == Some(false) {
                theme.error.g()
            } else {
                theme.success.g()
            },
            if available == Some(false) {
                theme.error.b()
            } else {
                theme.success.b()
            },
            28,
        ))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| match available {
            Some(true) => {
                widgets::chip(ui, "whisper 滤镜可用", theme.success);
            }
            Some(false) => {
                widgets::chip(ui, "缺少 whisper 滤镜", theme.error);
                widgets::wrapped_label(
                    ui,
                    "当前 ffmpeg 不包含 whisper 滤镜（通常需要带 whisper.cpp 支持的构建）：\
                         无法添加到队列；请安装/升级 ffmpeg 后重新探测。",
                    theme.error,
                    theme.font_small,
                );
            }
            None => {
                widgets::chip(ui, "能力未探测", theme.warning);
                widgets::wrapped_label(
                    ui,
                    "尚未完成 ffmpeg 能力探测（启动时自动探测）：入队前会再次校验 whisper 滤镜。",
                    theme.text_secondary,
                    theme.font_small,
                );
            }
        });
    ui.add_space(6.0);

    let input_before = page.input.clone();
    let format_before = page.format;
    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "输入与输出");
        path_row(
            ui,
            "输入文件",
            "视频或音频文件（可拖入文件/目录）",
            &mut page.input,
            "/videos/in.mkv",
        );
        path_row(
            ui,
            "音频流序号",
            "同类型内序号（0 起；空=不显式 -map）",
            &mut page.audio_stream,
            "0",
        );
        path_row(
            ui,
            "Whisper 模型",
            "whisper.cpp ggml 模型文件（如 ggml-medium.bin）",
            &mut page.model,
            "/models/ggml-medium.bin",
        );
        path_row_with_picker(
            ui,
            "输出文件",
            "选择输入后自动填为源目录/源词干 + 格式后缀，可手动修改",
            &mut page.destination,
            "输出目标文件路径",
            widgets::PathPickMode::SaveFile,
        );
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("输出类型")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            enum_combo(
                ui,
                "whisper-format",
                &mut page.format,
                &[
                    (WhisperFormat::Srt, format_label(WhisperFormat::Srt)),
                    (WhisperFormat::Text, format_label(WhisperFormat::Text)),
                    (WhisperFormat::Json, format_label(WhisperFormat::Json)),
                ],
                190.0,
            );
        });
    });
    if (page.input != input_before || page.format != format_before) && !page.input.trim().is_empty()
    {
        sync_auto_destination(page);
    }

    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "识别参数");
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("语言")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            enum_combo(
                ui,
                "whisper-language",
                &mut page.language,
                &WhisperLanguage::all()
                    .iter()
                    .map(|language| (*language, language_label(*language)))
                    .collect::<Vec<_>>(),
                160.0,
            );
            ui.checkbox(&mut page.translate, "翻译成英语");
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new("队列长度")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            ui.add(
                egui::DragValue::new(&mut page.queue)
                    .range(1..=60)
                    .speed(1.0),
            );
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new("字幕片段最大字符数")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            ui.add(
                egui::DragValue::new(&mut page.max_len)
                    .range(0..=100)
                    .speed(1.0),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("GPU")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            widgets::combo_enum_field(
                ui,
                "whisper-gpu",
                &mut page.gpu,
                &[
                    (GpuChoice::Auto, "自动"),
                    (GpuChoice::Enabled { device: 0 }, "启用（指定设备）"),
                    (GpuChoice::Disabled, "禁用"),
                ],
                180.0,
                None,
            );
            if matches!(page.gpu, GpuChoice::Enabled { .. }) {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("设备")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                if ui
                    .add(
                        egui::DragValue::new(&mut page.gpu_device)
                            .range(0..=64)
                            .speed(1.0),
                    )
                    .changed()
                {
                    page.gpu = GpuChoice::Enabled {
                        device: page.gpu_device.max(0) as u32,
                    };
                }
            }
        });
    });

    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "VAD（可选）");
        path_row(
            ui,
            "VAD 模型",
            "留空 = 不使用 VAD；设置后阈值/最短语音/最短静音参与滤镜参数",
            &mut page.vad_model,
            "/models/ggml-silero-v6.2.0.bin",
        );
        let vad_enabled = !page.vad_model.trim().is_empty();
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(vad_enabled, |ui| {
                ui.label(
                    egui::RichText::new("阈值")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                widgets::text_field(
                    ui,
                    "whisper-vad-threshold",
                    &mut page.vad_threshold,
                    "0.5",
                    80.0,
                );
                ui.label(
                    egui::RichText::new("最短语音（秒）")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                widgets::text_field(
                    ui,
                    "whisper-vad-min-speech",
                    &mut page.vad_min_speech_duration,
                    "0.1",
                    80.0,
                );
                ui.label(
                    egui::RichText::new("最短静音（秒）")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                widgets::text_field(
                    ui,
                    "whisper-vad-min-silence",
                    &mut page.vad_min_silence_duration,
                    "0.5",
                    80.0,
                );
            });
        });
        if !vad_enabled {
            widgets::wrapped_label(
                ui,
                "未设置 VAD 模型：VAD 阈值与最短语音/静音参数被忽略（本程序同样不写这些参数）。",
                theme.text_weak,
                theme.font_small,
            );
        }
    });

    ui.horizontal(|ui| {
        let clickable = available != Some(false);
        if ui
            .add_enabled(
                clickable,
                egui::Button::new("添加到编码队列").fill(theme.accent),
            )
            .clicked()
        {
            page.errors.clear();
            let result = (|| -> Result<(), String> {
                let options = build_options(page)?;
                validate_whisper_options(&options).map_err(|error| {
                    error
                        .to_string()
                        .trim_start_matches("参数无效：")
                        .to_owned()
                })?;
                let filters = filters
                    .clone()
                    .ok_or_else(|| "尚未完成 ffmpeg 能力探测，无法校验 whisper 滤镜".to_owned())?;
                let command =
                    build_whisper_command(&options, &filters).map_err(|error| error.to_string())?;
                let stem = Path::new(&options.destination)
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "字幕".to_owned());
                let task_name = format!("Whisper 生成字幕 {stem}");
                if task_name.is_empty() {
                    return Err("任务名为空".to_owned());
                }
                if submit_queue_scheduled(&task_name, Some(options.input.clone()), vec![command]) {
                    page.status = "已添加到编码队列".to_owned();
                } else {
                    page.status = "工具运行器不可用：命令未提交".to_owned();
                }
                Ok(())
            })();
            if let Err(error) = result {
                page.errors.push(error);
            }
        }
        if available == Some(false) {
            widgets::chip(ui, "缺少 whisper 滤镜：无法添加", theme.error);
        }
        widgets::wrapped_label(
            ui,
            "Whisper 只加入编码队列，不直接执行。",
            theme.text_weak,
            theme.font_small,
        );
    });
    status_line(ui, theme, &page.status);
    for error in &page.errors {
        widgets::wrapped_label(ui, format!("错误：{error}"), theme.error, theme.font_small);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_labels_cover_all_and_unique() {
        let mut labels = HashSet::new();
        for language in WhisperLanguage::all() {
            let label = language_label(*language);
            assert!(!label.is_empty());
            assert!(labels.insert(label), "语言标签重复：{label}");
        }
        assert_eq!(WhisperLanguage::all().len(), labels.len());
    }

    #[test]
    fn whisper_filter_availability() {
        let mut filters = HashSet::new();
        assert!(!whisper_filter_available(&filters));
        filters.insert("whisper".to_owned());
        assert!(whisper_filter_available(&filters));
    }

    #[test]
    fn destination_extension_sync_and_auto_name() {
        let mut destination = "out.srt".to_owned();
        sync_destination_extension(&mut destination, WhisperFormat::Json);
        assert!(destination.ends_with(".json"), "实际：{destination}");
        let mut empty = String::new();
        sync_destination_extension(&mut empty, WhisperFormat::Text);
        assert!(empty.is_empty());

        let mut page = WhisperPageState {
            input: "/videos/sample.mkv".to_owned(),
            ..WhisperPageState::default()
        };
        sync_auto_destination(&mut page);
        // 组装使用 Path::join，Windows 分隔符为 `\`，断言按平台路径构造。
        let expected_srt = Path::new("/videos")
            .join("sample.srt")
            .to_string_lossy()
            .into_owned();
        assert_eq!(page.destination, expected_srt);
        page.format = WhisperFormat::Json;
        sync_auto_destination(&mut page);
        let expected_json = Path::new("/videos")
            .join("sample.json")
            .to_string_lossy()
            .into_owned();
        assert_eq!(page.destination, expected_json);
        // 用户手填后不再覆盖。
        page.destination = "/outputs/custom.srt".to_owned();
        page.last_auto_destination.clear();
        page.format = WhisperFormat::Text;
        sync_auto_destination(&mut page);
        assert_eq!(page.destination, "/outputs/custom.srt");
    }

    #[test]
    fn build_options_validates_and_maps_gpu_and_vad() {
        let mut page = WhisperPageState::default();
        assert!(build_options(&page).is_err(), "空输入应报错");
        page.input = "/videos/in.mkv".to_owned();
        assert!(build_options(&page).is_err(), "空模型应报错");
        page.model = "/models/ggml.bin".to_owned();
        page.destination = "/outputs/out.srt".to_owned();
        page.queue = 100;
        page.max_len = 200;
        let options = build_options(&page).expect("应可构造");
        assert_eq!(options.queue, 60, "队列长度应 clamp 到 60");
        assert_eq!(options.max_len, 100, "单行长度应 clamp 到 100");
        assert_eq!(options.gpu, WhisperGpu::Auto);
        assert_eq!(options.audio_stream, Some(0));
        assert_eq!(options.vad_threshold, None, "VAD 关闭时不生效");
        assert_eq!(options.vad_min_speech_duration, None);
        assert_eq!(options.vad_min_silence_duration, None);

        page.gpu = GpuChoice::Enabled { device: 2 };
        page.audio_stream = "1".to_owned();
        page.vad_model = "/models/vad.bin".to_owned();
        page.vad_threshold = "0.5".to_owned();
        page.vad_min_speech_duration = "0.1".to_owned();
        page.vad_min_silence_duration = "0.5".to_owned();
        let options = build_options(&page).expect("应可构造");
        assert_eq!(options.gpu, WhisperGpu::Enabled { device: 2 });
        assert_eq!(options.audio_stream, Some(1));
        assert_eq!(options.vad_threshold, Some(0.5));
        assert_eq!(options.vad_min_speech_duration, Some(0.1));
        assert_eq!(options.vad_min_silence_duration, Some(0.5));
        page.audio_stream = "x".to_owned();
        assert!(build_options(&page).is_err());
        page.audio_stream = "0".to_owned();
        page.vad_threshold = "2".to_owned();
        assert!(build_options(&page).is_err(), "阈值超出 0..1 应报错");
        page.vad_threshold = "0.5".to_owned();
        page.vad_min_speech_duration = "9".to_owned();
        assert!(build_options(&page).is_err(), "最短语音超出 0..5 应报错");
    }
}
