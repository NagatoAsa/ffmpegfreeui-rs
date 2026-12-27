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
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::tools::whisper::{
    WhisperFormat, WhisperGpu, WhisperLanguage, WhisperOptions, extension_for_format,
    with_format_extension,
};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::tools::whisper::{build_whisper_command, validate_whisper_options};

#[cfg(not(target_arch = "wasm32"))]
use crate::pages::tools::submit_queue_scheduled;
#[cfg(target_arch = "wasm32")]
use crate::pages::tools::{ServerToolRequest, submit_server_tool};
use crate::pages::tools::{
    action_disabled_reason, enum_combo, record_action_anchor, record_anchor, status_line,
    take_dropped_paths, whisper_filter_disabled_reason,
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
        WhisperLanguage::Auto => "auto",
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

/// 工具字段行标签：可带可见 ⓘ 信息图标；固定宽高保证所有列在1200×700同一行。
fn field_label(
    ui: &mut egui::Ui,
    theme: &theme::Theme,
    text: &str,
    width: f32,
    tooltip: Option<&str>,
) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.spacing_mut().item_spacing.x = 4.0;
            let response = ui.label(
                egui::RichText::new(text)
                    .size(theme.font_body)
                    .color(theme.text_description),
            );
            if let Some(tip) = tooltip {
                response.on_hover_text(tip);
                widgets::info_icon(ui, tip);
            }
        },
    );
}

/// VAD 三参数仅在填有模型路径时启用；纯空白等同未填写。
fn vad_enabled_for(model: &str) -> bool {
    !model.trim().is_empty()
}

/// 滑块显示用数值：仅对合法有限值夹到范围；非法/越界旧字符串不被写回或舍入，
/// 由旁侧精确数字框原样持有，提交时仍交给 `build_options` 报校验错误。
fn slider_value_from_text(text: &str, default: f64, min: f64, max: f64) -> f64 {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(min, max))
        .unwrap_or(default)
}

/// 渲染 Whisper 页（3FUI `Form_v6_集成工具_Whisper生成字幕`）。
/// 无能力横幅，标题说明同行；字段成对/成组单行；数字参数使用彩色 TrackBar。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut WhisperPageState) {
    let theme = theme::current(ui.ctx());
    let web_block = action_disabled_reason(app);
    let web_blocked = web_block.is_some();
    let web_reason = web_block.clone().unwrap_or_default();

    let dropped = take_dropped_paths(ui);
    if let Some(path) = dropped.first() {
        let previous = page.input.clone();
        page.input = path.to_string_lossy().into_owned();
        if previous != page.input {
            sync_auto_destination(page);
        }
    }

    // 能力探测结果只用于是否可入队，不再在主界面常驻横幅/状态胶囊。
    let filters = app.capabilities.as_ref().map(|caps| caps.filters.clone());
    let available = filters.as_ref().map(whisper_filter_available);
    let filter_block = whisper_filter_disabled_reason(available);
    let add_disabled_reason = if web_blocked {
        web_reason.clone()
    } else {
        filter_block.unwrap_or("").to_owned()
    };
    let clickable = available != Some(false) && !web_blocked;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.label(
            egui::RichText::new("Whisper 音频滤镜生成字幕")
                .size(theme.font_section)
                .color(theme.text),
        );
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(
            egui::RichText::new("如果有批量生成需求，可以直接使用标准流程的「完全自己写」模式。")
                .size(theme.font_body)
                .color(theme.text_description),
        );
        widgets::info_icon(
            ui,
            "Whisper 滤镜入队前会再次校验当前 ffmpeg 构建；如缺少滤镜会给出原因。",
        );
    });
    if let Some(reason) = filter_block {
        widgets::wrapped_label(ui, reason, theme.error, theme.font_small);
    }
    ui.add_space(8.0);

    let input_before = page.input.clone();
    let format_before = page.format;

    // 顶部三钮：150 / 100 / 150，均灰底 Silver。
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        let add = ui.add_enabled_ui(clickable, |ui| {
            widgets::semantic_button(ui, "添加到编码队列", widgets::ButtonTone::Neutral, 150.0)
                .on_hover_text("校验 whisper 参数并加入编码队列（不直接执行）")
        });
        record_action_anchor(add.inner.rect, "tools.whisper.add_queue", clickable);
        let add = add
            .inner
            .on_disabled_hover_text(add_disabled_reason.as_str());
        if add.clicked() {
            page.errors.clear();
            let result = (|| -> Result<(), String> {
                let options = build_options(page)?;
                #[cfg(target_arch = "wasm32")]
                {
                    // Web: server validates paths/models/filters and builds the
                    // command; the browser cannot inspect local files.
                    if submit_server_tool(ServerToolRequest::Whisper {
                        options: Box::new(options),
                    }) {
                        page.status = "正在提交…".to_owned();
                    } else {
                        page.status = crate::components::notice::TOOL_RUNNER_UNAVAILABLE.to_owned();
                    }
                    return Ok(());
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    validate_whisper_options(&options).map_err(|error| {
                        error
                            .to_string()
                            .trim_start_matches("参数无效：")
                            .to_owned()
                    })?;
                    let filters = filters.clone().ok_or_else(|| {
                        "尚未完成 ffmpeg 能力探测，无法校验 whisper 滤镜".to_owned()
                    })?;
                    let command = build_whisper_command(&options, &filters)
                        .map_err(|error| error.to_string())?;
                    let stem = Path::new(&options.destination)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "字幕".to_owned());
                    let task_name = format!("Whisper 生成字幕 {stem}");
                    if task_name.is_empty() {
                        return Err("任务名为空".to_owned());
                    }
                    if submit_queue_scheduled(
                        FfmpegFeature::PrimaryEncode,
                        &task_name,
                        Some(options.input.clone()),
                        vec![command],
                    ) {
                        page.status = "已添加到编码队列".to_owned();
                    } else {
                        page.status = crate::components::notice::TOOL_RUNNER_UNAVAILABLE.to_owned();
                    }
                    Ok(())
                }
            })();
            if let Err(error) = result {
                page.errors.push(error);
            }
        }
        let reset_button = super::tone_button(ui, "重置页面", widgets::ButtonTone::Neutral, 100.0);
        record_anchor(reset_button.rect, "tools.whisper.reset");
        if reset_button.clicked() {
            reset_page(page);
        }
        // 桌面专属「另存为」系统对话框：Web 无等价（输出路径可直接在文本框中填写），静默隐藏。
        #[cfg(not(target_arch = "wasm32"))]
        {
            let save_as_button =
                super::tone_button(ui, "输出文件另存为", widgets::ButtonTone::Neutral, 150.0);
            record_anchor(save_as_button.rect, "tools.whisper.save_as");
            let save_as_clicked = save_as_button.clicked();
            let default_name = Path::new(&page.destination)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(paths) = crate::native_picker::pick_paths(
                ui.ctx(),
                egui::Id::unique("tools-whisper-save"),
                crate::native_picker::FallbackPickKind::Save,
                "选择字幕输出文件",
                &[("所有文件", &["*"])],
                None,
                Some(&default_name),
                save_as_clicked,
            ) && let Some(path) = paths.into_iter().next()
            {
                page.destination = path.to_string_lossy().into_owned();
            }
        }
    });
    ui.add_space(8.0);

    let total_width = ui.available_width().max(320.0);

    // 输入文件（Fill）＋音频流索引（120）。
    let input_width = (total_width - 120.0 - 10.0).max(120.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        field_label(ui, &theme, "输入文件", input_width, None);
        field_label(ui, &theme, "音频流索引", 120.0, None);
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let input_field = widgets::text_field(
            ui,
            "whisper-input",
            &mut page.input,
            "视频或音频文件（可拖入文件/目录）",
            input_width,
        );
        record_anchor(input_field.rect, "tools.whisper.input");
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
    ui.add_space(8.0);

    // 模型（Fill）＋GPU 加速（120）＋GPU 设备索引（120）。
    let model_width = (total_width - 120.0 - 120.0 - 20.0).max(120.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        field_label(
            ui,
            &theme,
            "选择模型文件",
            model_width,
            Some("选择 whisper.cpp 的 GGML 模型文件"),
        );
        field_label(
            ui,
            &theme,
            "GPU 加速",
            120.0,
            Some("自动：不显式写入 use_gpu；启用时使用指定 GPU 设备索引"),
        );
        field_label(ui, &theme, "GPU 设备索引", 120.0, None);
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let model_field = widgets::text_field(
            ui,
            "whisper-model",
            &mut page.model,
            "/models/ggml-medium.bin",
            model_width,
        );
        record_anchor(model_field.rect, "tools.whisper.model");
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
        let mut device_text = page.gpu_device.to_string();
        super::cell(ui, 120.0, 32.0, |ui| {
            let response =
                widgets::text_field(ui, "whisper-gpu-device", &mut device_text, "0", 120.0);
            if response.changed()
                && let Ok(parsed) = device_text.trim().parse::<i64>()
            {
                let device = parsed.clamp(0, 64);
                page.gpu_device = device;
                page.gpu = GpuChoice::Enabled {
                    device: device as u32,
                };
            }
        });
    });
    ui.add_space(8.0);

    // 语言 150 / 音频缓存 160 / 字幕最大字符 160 / 翻译成英语。
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        field_label(
            ui,
            &theme,
            "要识别的语言",
            150.0,
            Some("auto 自动识别；也可指定语言以获得更稳定的结果"),
        );
        field_label(
            ui,
            &theme,
            "音频缓存长度",
            160.0,
            Some("并行解码时的音频缓存队列长度，范围 1–60"),
        );
        field_label(
            ui,
            &theme,
            "字幕片段最大字符数",
            160.0,
            Some("单个字幕片段的最大字符数，0 表示不限制"),
        );
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(32.0);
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
        let mut queue = page.queue.clamp(1, 60) as f64;
        super::cell(ui, 160.0, 32.0, |ui| {
            let response = widgets::param_slider(
                ui,
                "whisper-audio-cache",
                &mut queue,
                1.0..=60.0,
                widgets::ParamSliderOptions::horizontal(widgets::SliderTone::OliveDrab, 160.0)
                    .with_decimals(0)
                    .with_step(1.0),
            );
            if response.changed() {
                page.queue = queue.round() as i64;
            }
        });
        let mut max_len = page.max_len.clamp(0, 100) as f64;
        super::cell(ui, 160.0, 32.0, |ui| {
            let response = widgets::param_slider(
                ui,
                "whisper-subtitle-max-chars",
                &mut max_len,
                0.0..=100.0,
                widgets::ParamSliderOptions::horizontal(widgets::SliderTone::CornflowerBlue, 160.0)
                    .with_decimals(0)
                    .with_step(1.0),
            );
            if response.changed() {
                page.max_len = max_len.round() as i64;
            }
        });
        widgets::param_checkbox(ui, "翻译成英语", &mut page.translate);
    });
    if (page.input != input_before || page.format != format_before) && !page.input.trim().is_empty()
    {
        sync_auto_destination(page);
    }
    ui.add_space(8.0);

    // VAD 模型整行，随后是三只 200 宽彩色 TrackBar。
    field_label(
        ui,
        &theme,
        "VAD 语音活动检测模型文件",
        total_width,
        Some("Voice Activity Detection 模型；留空时不启用 VAD"),
    );
    widgets::text_field(
        ui,
        "whisper-vad-model",
        &mut page.vad_model,
        "/models/ggml-silero-v6.2.0.bin",
        total_width,
    );
    ui.add_space(8.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        field_label(
            ui,
            &theme,
            "VAD 阈值",
            200.0,
            Some("VAD 语音概率阈值，范围 0.0–1.0"),
        );
        field_label(
            ui,
            &theme,
            "VAD 最短语音持续时间",
            200.0,
            Some("短于该时长的语音片段会被过滤，范围 0.0–5.0 秒"),
        );
        field_label(
            ui,
            &theme,
            "VAD 最短静音持续时间",
            200.0,
            Some("短于该时长的静音不会切断字幕片段，范围 0.0–5.0 秒"),
        );
    });
    let vad_enabled = vad_enabled_for(&page.vad_model);
    let mut threshold = slider_value_from_text(&page.vad_threshold, 0.5, 0.0, 1.0);
    let mut min_speech = slider_value_from_text(&page.vad_min_speech_duration, 0.1, 0.0, 5.0);
    let mut min_silence = slider_value_from_text(&page.vad_min_silence_duration, 0.5, 0.0, 5.0);
    ui.add_enabled_ui(vad_enabled, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            ui.set_min_height(68.0);
            ui.allocate_ui_with_layout(
                egui::vec2(200.0, 68.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    let response = widgets::param_slider(
                        ui,
                        "whisper-vad-threshold",
                        &mut threshold,
                        0.0..=1.0,
                        widgets::ParamSliderOptions::horizontal(
                            widgets::SliderTone::IndianRed,
                            200.0,
                        )
                        .with_decimals(1)
                        .with_step(0.1),
                    );
                    if response.changed() {
                        page.vad_threshold = format!("{threshold:.1}");
                    }
                    widgets::text_field(
                        ui,
                        "whisper-vad-threshold-exact",
                        &mut page.vad_threshold,
                        "0.5",
                        86.0,
                    )
                    .on_hover_text(
                        "精确数值（可输入多位小数）；滑块拖动按 0.1 步进，此框保持原值/自由精度",
                    );
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(200.0, 68.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    let response = widgets::param_slider(
                        ui,
                        "whisper-vad-min-speech",
                        &mut min_speech,
                        0.0..=5.0,
                        widgets::ParamSliderOptions::horizontal(
                            widgets::SliderTone::OliveDrab,
                            200.0,
                        )
                        .with_decimals(1)
                        .with_step(0.1),
                    );
                    if response.changed() {
                        page.vad_min_speech_duration = format!("{min_speech:.1}");
                    }
                    widgets::text_field(
                        ui,
                        "whisper-vad-min-speech-exact",
                        &mut page.vad_min_speech_duration,
                        "0.1",
                        86.0,
                    )
                    .on_hover_text("精确数值（0.0–5.0，可多位小数）；越界值提交时报告校验错误");
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(200.0, 68.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    let response = widgets::param_slider(
                        ui,
                        "whisper-vad-min-silence",
                        &mut min_silence,
                        0.0..=5.0,
                        widgets::ParamSliderOptions::horizontal(
                            widgets::SliderTone::CornflowerBlue,
                            200.0,
                        )
                        .with_decimals(1)
                        .with_step(0.1),
                    );
                    if response.changed() {
                        page.vad_min_silence_duration = format!("{min_silence:.1}");
                    }
                    widgets::text_field(
                        ui,
                        "whisper-vad-min-silence-exact",
                        &mut page.vad_min_silence_duration,
                        "0.5",
                        86.0,
                    )
                    .on_hover_text("精确数值（0.0–5.0，可多位小数）；越界值提交时报告校验错误");
                },
            );
        });
    });
    ui.add_space(8.0);

    // 输出类型 150 ＋ 输出文件 Fill。
    let destination_width = (total_width - 150.0 - 10.0).max(120.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        field_label(
            ui,
            &theme,
            "输出类型",
            150.0,
            Some("字幕输出格式：SRT 字幕、纯文本或 JSON"),
        );
        field_label(
            ui,
            &theme,
            "输出文件",
            destination_width,
            Some("字幕输出目标路径；随输入与格式自动更新，可另存为修改"),
        );
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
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
        let destination_field = widgets::text_field(
            ui,
            "whisper-destination",
            &mut page.destination,
            "输出文件",
            destination_width,
        );
        record_anchor(destination_field.rect, "tools.whisper.destination");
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
        // VAD 三参数与音频缓存/字幕字符数使用彩色 TrackBar，不再是文本框；
        // 这里确认其标签 + auto 显示仍存在，交互宽度由 param_slider 单测覆盖。
        for label in [
            "音频缓存长度",
            "字幕片段最大字符数",
            "VAD 阈值",
            "VAD 最短语音持续时间",
            "VAD 最短静音持续时间",
            "auto",
        ] {
            assert!(
                texts.iter().any(|text| text == label),
                "缺少标签「{label}」"
            );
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

    #[test]
    fn vad_gating_requires_nonblank_model_and_exact_values_survive_render() {
        assert!(!vad_enabled_for(""));
        assert!(!vad_enabled_for("   \t"));
        assert!(vad_enabled_for("/models/vad.bin"));

        let app = test_app();
        let mut page = WhisperPageState {
            input: "/videos/in.mkv".to_owned(),
            model: "/models/ggml.bin".to_owned(),
            destination: "/outputs/out.srt".to_owned(),
            audio_stream: "0".to_owned(),
            vad_model: "/models/vad.bin".to_owned(),
            vad_threshold: "0.123456789".to_owned(),
            vad_min_speech_duration: "0.2500".to_owned(),
            vad_min_silence_duration: "1.234567891".to_owned(),
            ..WhisperPageState::default()
        };
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 700.0),
            )),
            ..egui::RawInput::default()
        };
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            output.textures_delta.clear();
        }
        assert_eq!(
            page.vad_threshold, "0.123456789",
            "渲染不得静默舍入旧高精度值"
        );
        assert_eq!(page.vad_min_speech_duration, "0.2500");
        assert_eq!(page.vad_min_silence_duration, "1.234567891");
        let options = build_options(&page).expect("合法范围的高精度值应无损进入选项");
        assert_eq!(options.vad_threshold, Some(0.123456789));
        assert_eq!(options.vad_min_speech_duration, Some(0.25));
        assert_eq!(options.vad_min_silence_duration, Some(1.234567891));

        // 越界/不可解析的旧值原样保留给提交校验报错，滑块只做显示回退，不能覆盖文本。
        page.vad_threshold = "1.0000001".to_owned();
        page.vad_min_speech_duration = "not-a-number".to_owned();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            output.textures_delta.clear();
        }
        assert_eq!(page.vad_threshold, "1.0000001");
        assert_eq!(page.vad_min_speech_duration, "not-a-number");
        assert!(build_options(&page).is_err(), "越界阈值提交必须报错");
    }
}
