//! Whisper 字幕生成页（对齐 3FUI 6.6.8 `Form_v6_集成工具_Whisper生成字幕`）。
//!
//! 结构按 Designer：标题 → 顶部按钮（添加到编码队列 150 / 重置页面 100 / 输出文件另存为
//! 150）→ 输入/音频流索引 → 模型/GPU 加速/GPU 设备索引 → 语言/音频缓存长度/字幕片段最大
//! 字符数/翻译成英语 → VAD 模型 → VAD 三参数 → 输出类型/输出文件。
//!
//! 「添加到编码队列」是唯一执行方式（3FUI `使用命令行添加任务到编码队列`）。缺 `whisper`
//! 滤镜时禁止提交并给出中文提示；`ExcellentTrackBar` 用 `DragValue` 等价。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use eframe::egui;
use ffmpegfreeui_rs_core::tools::whisper::{
    build_whisper_command, extension_for_format, validate_whisper_options, with_format_extension,
    WhisperFormat, WhisperGpu, WhisperLanguage, WhisperOptions,
};

use crate::pages::tools::{enum_combo, status_line, submit_queue_scheduled, take_dropped_paths};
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

/// 3FUI `MB_重置页面`：恢复默认参数并给出状态提示。
fn reset_page(page: &mut WhisperPageState) {
    *page = WhisperPageState::default();
    page.status = "已重置页面".to_owned();
}

/// 渲染 Whisper 页（3FUI 6.6.8 `Form_v6_集成工具_Whisper生成字幕` 结构）。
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

    // 能力探测提示（项目扩展：入队前会再次校验 whisper 滤镜）。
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

    // 页标题 + 说明（3FUI HCL_*标题）。
    widgets::param_group_title(ui, "Whisper 音频滤镜生成字幕");
    widgets::wrapped_label(
        ui,
        "如果有批量生成需求，可以直接使用标准流程的「完全自己写」模式。",
        theme.text_secondary,
        theme.font_small,
    );

    let input_before = page.input.clone();
    let format_before = page.format;

    // 3FUI `Panel13` 顶部按钮行：添加到编码队列 150 / 重置页面 100 / 输出文件另存为 150。
    super::tool_row(ui, |ui| {
        let clickable = available != Some(false);
        if ui
            .add_enabled(
                clickable,
                egui::Button::new("添加到编码队列").fill(theme.accent),
            )
            .on_hover_text("校验 whisper 参数并加入编码队列（不直接执行）")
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
        if super::tool_button(ui, "重置页面", 100.0).clicked() {
            reset_page(page);
        }
        if super::tool_button(ui, "输出文件另存为", 150.0).clicked() {
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择字幕输出文件")
                .add_filter("所有文件", &["*"])
                .set_file_name(
                    Path::new(&page.destination)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                )
                .save_file()
            {
                page.destination = path.to_string_lossy().into_owned();
            }
        }
        if available == Some(false) {
            widgets::chip(ui, "缺少 whisper 滤镜：无法添加", theme.error);
        }
    });

    // 3FUI `Panel4/Panel2`：输入文件(Fill)+ 音频流索引(120)。
    super::label_row(ui, |ui| {
        let width = super::visible_width(ui).max(200.0);
        super::cell(ui, (width - 120.0).max(120.0), 30.0, |ui| {
            super::inline_label(ui, "输入文件");
        });
        super::cell(ui, 120.0, 30.0, |ui| {
            super::inline_label(ui, "音频流索引");
        });
    });
    super::tool_row(ui, |ui| {
        let width = (super::visible_width(ui) - 120.0).max(120.0);
        widgets::text_field(
            ui,
            "whisper-input",
            &mut page.input,
            "视频或音频文件（可拖入文件/目录）",
            width,
        );
        super::cell(ui, 120.0, 32.0, |ui| {
            widgets::text_field(
                ui,
                "whisper-audio-stream",
                &mut page.audio_stream,
                "0",
                120.0,
            );
        });
    });

    // 3FUI `Panel3/Panel1`：选择模型文件(Fill)/ GPU 加速(120)/ GPU 设备索引(120)。
    super::label_row(ui, |ui| {
        let width = super::visible_width(ui).max(200.0);
        super::cell(ui, (width - 240.0).max(120.0), 30.0, |ui| {
            super::inline_label(ui, "选择模型文件");
        });
        super::cell(ui, 120.0, 30.0, |ui| {
            super::inline_label(ui, "GPU 加速");
        });
        super::cell(ui, 120.0, 30.0, |ui| {
            super::inline_label(ui, "GPU 设备索引");
        });
    });
    super::tool_row(ui, |ui| {
        let width = (super::visible_width(ui) - 240.0).max(120.0);
        widgets::text_field(
            ui,
            "whisper-model",
            &mut page.model,
            "/models/ggml-medium.bin",
            width,
        );
        super::cell(ui, 120.0, 32.0, |ui| {
            widgets::combo_enum_field(
                ui,
                "whisper-gpu",
                &mut page.gpu,
                &[
                    (GpuChoice::Auto, "自动"),
                    (GpuChoice::Enabled { device: 0 }, "启用"),
                    (GpuChoice::Disabled, "禁用"),
                ],
                120.0,
                None,
            );
        });
        super::cell(ui, 120.0, 32.0, |ui| {
            if ui
                .add_enabled(
                    matches!(page.gpu, GpuChoice::Enabled { .. }),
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
        });
    });

    // 3FUI `Panel5/Panel6`：语言 150 / 音频缓存长度 160 / 字幕片段最大字符数 160 / 翻译成英语。
    super::label_row(ui, |ui| {
        super::cell(ui, 150.0, 30.0, |ui| {
            super::inline_label(ui, "要识别的语言");
        });
        super::cell(ui, 160.0, 30.0, |ui| {
            super::inline_label(ui, "音频缓存长度");
        });
        super::cell(ui, 160.0, 30.0, |ui| {
            super::inline_label(ui, "字幕片段最大字符数");
        });
    });
    super::tool_row(ui, |ui| {
        super::cell(ui, 150.0, 32.0, |ui| {
            enum_combo(
                ui,
                "whisper-language",
                &mut page.language,
                &WhisperLanguage::all()
                    .iter()
                    .map(|language| (*language, language_label(*language)))
                    .collect::<Vec<_>>(),
                150.0,
            );
        });
        super::cell(ui, 160.0, 32.0, |ui| {
            ui.add_sized(
                egui::vec2(160.0, theme.control_height),
                egui::DragValue::new(&mut page.queue)
                    .range(1..=60)
                    .speed(1.0),
            );
        });
        super::cell(ui, 160.0, 32.0, |ui| {
            ui.add_sized(
                egui::vec2(160.0, theme.control_height),
                egui::DragValue::new(&mut page.max_len)
                    .range(0..=100)
                    .speed(1.0),
            );
        });
        widgets::param_checkbox(ui, "翻译成英语", &mut page.translate);
    });
    if (page.input != input_before || page.format != format_before) && !page.input.trim().is_empty()
    {
        sync_auto_destination(page);
    }

    // 3FUI `Panel10/Panel9`：VAD 模型文件（单列 Fill）。
    super::label_row(ui, |ui| {
        super::inline_label(ui, "VAD 语音活动检测模型文件");
    });
    super::tool_row(ui, |ui| {
        let width = super::visible_width(ui);
        widgets::text_field(
            ui,
            "whisper-vad-model",
            &mut page.vad_model,
            "/models/ggml-silero-v6.2.0.bin",
            width,
        );
        let vad_enabled = !page.vad_model.trim().is_empty();
        if !vad_enabled {
            super::inline_note(ui, "留空 = 不使用 VAD");
        }
    });

    // 3FUI `Panel8/Panel7`：VAD 阈值 / 最短语音持续时间 / 最短静音持续时间（各 200）。
    let vad_enabled = !page.vad_model.trim().is_empty();
    super::label_row(ui, |ui| {
        for (label, width) in [
            ("VAD 阈值", 200.0),
            ("VAD 最短语音持续时间", 200.0),
            ("VAD 最短静音持续时间", 200.0),
        ] {
            super::cell(ui, width, 30.0, |ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(label)
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                    )
                    .truncate(),
                );
            });
        }
    });
    super::tool_row(ui, |ui| {
        ui.add_enabled_ui(vad_enabled, |ui| {
            for (id, value, placeholder) in [
                ("whisper-vad-threshold", &mut page.vad_threshold, "0.5"),
                (
                    "whisper-vad-min-speech",
                    &mut page.vad_min_speech_duration,
                    "0.1",
                ),
                (
                    "whisper-vad-min-silence",
                    &mut page.vad_min_silence_duration,
                    "0.5",
                ),
            ] {
                super::cell(ui, 200.0, 32.0, |ui| {
                    widgets::text_field(ui, id, value, placeholder, 200.0);
                });
            }
        });
    });

    // 3FUI `Panel12/Panel11`：输出类型 150 + 输出文件 Fill。
    super::label_row(ui, |ui| {
        super::cell(ui, 150.0, 30.0, |ui| {
            super::inline_label(ui, "输出类型");
        });
        super::inline_label(ui, "输出文件");
    });
    super::tool_row(ui, |ui| {
        super::cell(ui, 150.0, 32.0, |ui| {
            enum_combo(
                ui,
                "whisper-format",
                &mut page.format,
                &[
                    (WhisperFormat::Srt, format_label(WhisperFormat::Srt)),
                    (WhisperFormat::Text, format_label(WhisperFormat::Text)),
                    (WhisperFormat::Json, format_label(WhisperFormat::Json)),
                ],
                150.0,
            );
        });
        let width = super::visible_width(ui);
        widgets::text_field(
            ui,
            "whisper-destination",
            &mut page.destination,
            "输出文件",
            width,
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

    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_app() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-whisper-{}", line!())),
            ),
            Settings::default(),
        )
    }

    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn whisper_layout_matches_3fui_668() {
        // 3FUI 6.6.8 顺序：标题 → 顶部按钮 → 输入/音频流 → 模型/GPU/GPU 设备 →
        // 语言/缓存长度/字幕片段 → VAD 模型 → VAD 三参数 → 输出类型/输出文件。
        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = WhisperPageState::default();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        let mut records = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            texts = collect_texts(&output);
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let pos = |needle: &str| -> usize {
            texts
                .iter()
                .position(|text| text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        for pair in [
            ("Whisper 音频滤镜生成字幕", "添加到编码队列"),
            ("添加到编码队列", "重置页面"),
            ("重置页面", "输出文件另存为"),
            ("输出文件另存为", "输入文件"),
            ("输入文件", "音频流索引"),
            ("音频流索引", "选择模型文件"),
            ("选择模型文件", "GPU 加速"),
            ("GPU 加速", "GPU 设备索引"),
            ("GPU 设备索引", "要识别的语言"),
            ("要识别的语言", "音频缓存长度"),
            ("音频缓存长度", "字幕片段最大字符数"),
            ("字幕片段最大字符数", "翻译成英语"),
            ("翻译成英语", "VAD 语音活动检测模型文件"),
            ("VAD 语音活动检测模型文件", "VAD 阈值"),
            ("VAD 阈值", "VAD 最短语音持续时间"),
            ("VAD 最短语音持续时间", "VAD 最短静音持续时间"),
            ("VAD 最短静音持续时间", "输出类型"),
        ] {
            assert!(
                pos(pair.0) < pos(pair.1),
                "顺序应为「{}」在「{}」之前",
                pair.0,
                pair.1
            );
        }
        let field_width = |needle: &str| -> f32 {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_TEXT_FIELD
                        && record.label.contains(needle)
                })
                .map(|record| record.rect.width())
                .unwrap_or_else(|| {
                    panic!(
                        "缺少输入框「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        assert!(field_width("whisper-input") > 500.0);
        assert!((field_width("whisper-audio-stream") - 120.0).abs() < 1.0);
        assert!(field_width("whisper-model") > 400.0);
        for id in [
            "whisper-vad-threshold",
            "whisper-vad-min-speech",
            "whisper-vad-min-silence",
        ] {
            assert!((field_width(id) - 200.0).abs() < 1.0, "{id} 应为 200");
        }
        assert!(field_width("whisper-destination") > 500.0);
    }

    #[test]
    fn whisper_page_controls_are_tab_focusable() {
        // 全局键盘：工具页控件均为原生 egui 交互控件（按钮/输入框/下拉/复选框），
        // Tab 能把焦点移入页面（随后 Enter/Space 激活按钮、Esc 关闭弹层由全局焦点链提供）。
        let app = test_app();
        let mut page = WhisperPageState::default();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            output.textures_delta.clear();
        }
        let tab = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..raw.clone()
        };
        let mut output = ctx.run_ui(tab, |ui| render(&app, ui, &mut page));
        output.textures_delta.clear();
        assert!(
            ctx.memory(|memory| memory.focused()).is_some(),
            "Tab 后应有页面控件获得焦点（全局焦点链）"
        );
    }

    #[test]
    fn whisper_reset_page_restores_defaults() {
        let mut page = WhisperPageState {
            input: "/videos/a.mkv".to_owned(),
            model: "/models/ggml.bin".to_owned(),
            status: "已添加到编码队列".to_owned(),
            ..WhisperPageState::default()
        };
        reset_page(&mut page);
        assert!(page.input.is_empty());
        assert!(page.model.is_empty());
        assert_eq!(page.status, "已重置页面");
    }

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
