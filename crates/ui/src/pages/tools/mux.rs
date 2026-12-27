//! 混流工具页（对齐 3FUI 6.6.8 `Form_v6_集成工具_混流`）。
//!
//! 结构按 Designer：标题 → 工具栏（添加文件 100 / 上移 60 / 下移 60 / 移除选中 100 /
//! 移除全部 100 + 说明）→ 6 列列表（文件 300 / 视频 80 / 音频 80 / 字幕 80 / 章节 80 /
//! 元数据 80，高 375）→ 设定默认流行（标签 120 + 三个 200 下拉）→ 底部行（选择位置 110 →
//! 输出目标文件 Fill → 启动混流 110）。
//!
//! 与 3FUI 的差异：流索引/章节/元数据在列表列内直接编辑（3FUI 为列表下方「先选中一个文件」
//! 行统一编辑）。
//!
//! 章节与元数据用互斥的「使用此」标记。流索引直接按文本编辑（`文件:类型:序号` / `类型:序号` / `序号`），
//! 不强制 ffprobe；双击文件名可探测并填入全部流（对应 3FUI 双击打开可视化选择器）。
//! 默认流下拉选项由已映射流生成（3FUI `构建默认流选项`）。只加入编码队列、不自动调度。

use std::path::{Path, PathBuf};

use eframe::egui;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::tools::mux::{
    MuxDefaultOption, MuxDefaults, MuxInput, MuxStreamKind, default_stream_options,
    media_stream_tokens,
};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::tools::mux::{build_mux_command, validate_mux_inputs};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::tools::tool_task_name;

#[cfg(not(target_arch = "wasm32"))]
use crate::pages::tools::submit_queue;
#[cfg(target_arch = "wasm32")]
use crate::pages::tools::{ServerToolRequest, submit_server_tool};
use crate::pages::tools::{
    action_disabled_reason, host, is_probe_pending, record_action_anchor, record_anchor,
    status_line, take_dropped_paths,
};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 混流输入文件行。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MuxFileUi {
    /// 文件路径。
    pub path: String,
    /// 视频流索引文本。
    pub video: String,
    /// 音频流索引文本。
    pub audio: String,
    /// 字幕流索引文本。
    pub subtitle: String,
    /// 该文件提供章节（互斥）。
    pub chapters: bool,
    /// 该文件提供元数据（互斥）。
    pub metadata: bool,
    /// ffprobe 媒体信息（可选，仅用于缺失流警告/双击填流）。
    pub media: Option<MediaInfo>,
}

/// 混流页状态。
#[derive(Debug, Clone, Default)]
pub struct MuxPageState {
    /// 输入文件列表。
    pub files: Vec<MuxFileUi>,
    /// 输出文件路径（3FUI 初始为空）。
    pub output: String,
    /// 默认视频流输出序号。
    pub default_video: Option<usize>,
    /// 默认音频流输出序号。
    pub default_audio: Option<usize>,
    /// 默认字幕流输出序号。
    pub default_subtitle: Option<usize>,
    /// 状态文本。
    pub status: String,
    /// 阻断错误。
    pub errors: Vec<String>,
    /// 非阻断警告（缺失流等）。
    pub warnings: Vec<String>,
    /// 当前操作行（工具栏上移/下移/移除选中用；点文件名或 Tab 进该行字段即选中）。
    pub selected: Option<usize>,
    /// Web 端远程文件选择器（`FilePicker`；原生不使用）。
    pub web_picker: Option<crate::file_picker::FilePicker>,
    /// Web 端选择器目标（添加文件/选择输出目录）。
    pub web_picker_target: Option<MuxPickerTarget>,
    /// Web 端双击探测正在等待异步探测结果（下一帧重试）。
    pub web_probe_index: Option<usize>,
}

/// Web 端混流页文件选择器目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxPickerTarget {
    /// 添加输入文件（媒体根多选）。
    AddFiles,
    /// 选择输出所在目录（保存在该目录下 `mux_output.mkv`）。
    OutputDir,
}

impl MuxPageState {
    /// 章节来源行（0 起）。
    pub fn chapters_from(&self) -> Option<usize> {
        self.files.iter().position(|file| file.chapters)
    }

    /// 元数据来源行（0 起）。
    pub fn metadata_from(&self) -> Option<usize> {
        self.files.iter().position(|file| file.metadata)
    }

    /// 添加文件（去重，保留顺序）。
    pub fn add_files(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            let text = path.to_string_lossy().into_owned();
            if text.is_empty() || self.files.iter().any(|file| file.path == text) {
                continue;
            }
            self.files.push(MuxFileUi {
                path: text,
                ..MuxFileUi::default()
            });
        }
    }
}

/// 由 UI 行构造 core `MuxInput` 列表（文本索引格式无效时报错）。
pub fn build_inputs(files: &[MuxFileUi]) -> Result<Vec<MuxInput>, String> {
    if files.is_empty() {
        return Err("请先添加要混流的文件".to_owned());
    }
    let mut inputs = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let path = file.path.trim();
        if path.is_empty() {
            return Err(format!("第 {} 个输入文件路径为空", index + 1));
        }
        let mut input = MuxInput::from_text(
            path,
            file.media.clone(),
            &file.video,
            &file.audio,
            &file.subtitle,
        )
        .map_err(|error| format!("输入 #{}：{error}", index + 1))?;
        input.retarget(index);
        inputs.push(input);
    }
    Ok(inputs)
}

#[cfg(test)]
pub(crate) static TEST_LIST_HEIGHT: std::sync::Mutex<Option<f32>> = std::sync::Mutex::new(None);

/// 3FUI `MB_上移` / `MB_下移`：移动当前选中行并保持选中。
fn move_selected(page: &mut MuxPageState, up: bool) {
    let Some(index) = page.selected else {
        return;
    };
    if up && index > 0 && index < page.files.len() {
        page.files.swap(index - 1, index);
        page.selected = Some(index - 1);
    } else if !up && index + 1 < page.files.len() {
        page.files.swap(index, index + 1);
        page.selected = Some(index + 1);
    }
}

/// 3FUI `MB_移除选中`。
fn remove_selected(page: &mut MuxPageState) {
    if let Some(index) = page.selected.filter(|index| *index < page.files.len()) {
        page.files.remove(index);
        page.selected = None;
    }
}

/// 空态或越界索引均不允许绑定映射字段；渲染层据此显示禁用占位而不是丢弃临时输入。
fn selected_file_index(page: &MuxPageState) -> Option<usize> {
    page.selected
        .filter(|_| stream_binding_enabled(page.selected, page.files.len()))
}

fn stream_binding_enabled(selected: Option<usize>, file_count: usize) -> bool {
    selected.is_some_and(|index| index < file_count)
}

/// 渲染混流页（3FUI `Form_v6_集成工具_混流`）：灰圆角六列表格占主区；
/// 表下三组映射控件即使空态也常驻；底栏同行。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut MuxPageState) {
    let theme = theme::current(ui.ctx());
    let web_block = action_disabled_reason(app);
    let web_blocked = web_block.is_some();
    let web_reason = web_block.clone().unwrap_or_default();

    // Web: double-click probe waiting on the async probe cache -> retry next frame.
    if let Some(index) = page.web_probe_index {
        if index < page.files.len() {
            probe_file(page, index);
        } else {
            page.web_probe_index = None;
        }
    }

    let dropped = take_dropped_paths(ui);
    if !dropped.is_empty() {
        page.add_files(dropped);
        page.status = "已拖入文件".to_owned();
    }

    super::page_title(
        ui,
        "拆出各文件的指定流进行合成",
        "如果你的需求不是这个，那么你可能需要的是合并。",
    );
    ui.add_space(6.0);

    super::tool_row(ui, |ui| {
        let add_response = super::tone_button(ui, "添加文件", widgets::ButtonTone::Positive, 100.0);
        record_anchor(add_response.rect, "tools.mux.add_files");
        let add_files_clicked = add_response.clicked();
        #[cfg(target_arch = "wasm32")]
        if add_files_clicked {
            page.web_picker_target = Some(MuxPickerTarget::AddFiles);
            crate::pages::tools::open_remote_picker(
                &mut page.web_picker,
                crate::file_picker::FilePickerMode::OpenFiles,
            );
        }
        if let Some(paths) = crate::native_picker::pick_paths(
            ui.ctx(),
            egui::Id::unique("tools-mux-add-files"),
            crate::native_picker::FallbackPickKind::Files,
            "添加要混流的文件",
            &[("所有文件", &["*"])],
            None,
            None,
            add_files_clicked,
        ) {
            page.add_files(paths);
        }
        if super::tone_button(ui, "上移", widgets::ButtonTone::Move, 60.0).clicked() {
            move_selected(page, true);
        }
        if super::tone_button(ui, "下移", widgets::ButtonTone::Move, 60.0).clicked() {
            move_selected(page, false);
        }
        if super::tone_button(ui, "移除选中", widgets::ButtonTone::Danger, 100.0).clicked() {
            remove_selected(page);
        }
        if super::tone_button(ui, "移除全部", widgets::ButtonTone::Danger, 100.0).clicked() {
            page.files.clear();
            page.selected = None;
        }
        super::inline_note(ui, crate::components::notice::VISUAL_SELECTOR_HINT);
    });

    let columns = [
        widgets::TableColumn::fixed("文件", 300.0),
        widgets::TableColumn::fixed("视频", 80.0),
        widgets::TableColumn::fixed("音频", 80.0),
        widgets::TableColumn::fixed("字幕", 80.0),
        widgets::TableColumn::fixed("章节", 80.0),
        widgets::TableColumn::fixed("元数据", 80.0),
    ];
    #[cfg(test)]
    if crate::layout_probe::is_enabled()
        && let Ok(mut slot) = TEST_LIST_HEIGHT.lock()
    {
        *slot = Some(375.0);
    }
    // 为表下三行映射/默认控件、底栏和非空状态/错误消息预留高度；空态也保留完整灰壳。
    let below_reserved = 3.0 * 42.0 + 42.0 + 12.0;
    let message_lines =
        usize::from(!page.status.is_empty()) + page.errors.len() + page.warnings.len();
    let messages_reserved = if message_lines == 0 {
        0.0
    } else {
        24.0 + message_lines as f32 * 24.0
    };
    let table_height = if ui.available_height().is_finite() {
        (ui.available_height() - below_reserved - messages_reserved).clamp(110.0, 375.0)
    } else {
        375.0
    };
    let table_width = ui.available_width();
    #[cfg(test)]
    if crate::layout_probe::is_enabled() {
        crate::layout_probe::record_bounds("mux_table", || "混流列表".to_owned(), {
            egui::Rect::from_min_size(ui.cursor().min, egui::vec2(table_width, table_height))
        });
    }
    let outcome = ui
        .allocate_ui_with_layout(
            egui::vec2(table_width, table_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(table_width);
                widgets::dyn_table_with_style(
                    ui,
                    "mux-table",
                    &columns,
                    page.files.len(),
                    32.0,
                    page.selected,
                    widgets::ListTableStyle::new(),
                    |index, row| {
                        let Some(file) = page.files.get(index) else {
                            return;
                        };
                        let label = Path::new(&file.path)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| {
                                if file.path.trim().is_empty() {
                                    "(未选择文件)".to_owned()
                                } else {
                                    file.path.clone()
                                }
                            });
                        for value in [
                            label,
                            file.video.clone(),
                            file.audio.clone(),
                            file.subtitle.clone(),
                            if file.chapters {
                                "✓".to_owned()
                            } else {
                                String::new()
                            },
                            if file.metadata {
                                "✓".to_owned()
                            } else {
                                String::new()
                            },
                        ] {
                            row.col(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(value)
                                            .size(theme.font_body)
                                            .color(theme.text),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&file.path);
                            });
                        }
                        record_anchor(row.response().rect, &format!("tools.mux.row.{index}"));
                    },
                )
            },
        )
        .inner;
    if outcome.background_clicked {
        page.selected = None;
    } else if let Some(clicked) = outcome
        .clicked
        .or(outcome.double_clicked)
        .or(outcome.keyboard_move)
        .or(outcome.activated)
    {
        page.selected = Some(clicked);
    }
    let probe = outcome.double_clicked.or(outcome.activated);

    let selected_index = selected_file_index(page);
    ui.add_space(4.0);

    // 1) 先选中一个文件：有选中行才可编辑；空态/越界选中明确禁用并显示“先选中文件”，
    // 不再把输入绑到临时变量后静默丢弃。
    let triple_control_width = mux_triple_control_width(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        super::cell(ui, 120.0, 32.0, |ui| {
            super::inline_label(ui, "先选中一个文件");
        });
        if let Some(index) = selected_index {
            for (kind, placeholder) in [(0u8, "视频流"), (1u8, "音频流"), (2u8, "字幕流")]
            {
                let file = &mut page.files[index];
                let (buffer, id) = match kind {
                    0 => (&mut file.video, "mux-video-stream"),
                    1 => (&mut file.audio, "mux-audio-stream"),
                    _ => (&mut file.subtitle, "mux-subtitle-stream"),
                };
                widgets::text_field(ui, id, buffer, placeholder, triple_control_width);
            }
        } else {
            ui.add_enabled_ui(false, |ui| {
                for kind in 0u8..3 {
                    let mut empty = String::new();
                    widgets::text_field(
                        ui,
                        ("mux-stream-needs-selection", kind),
                        &mut empty,
                        "先选中文件",
                        triple_control_width,
                    );
                }
            });
        }
    });

    // 2) 章节和元数据：两枚工具复选框，选中行互斥借用。
    let mut chapters_changed = false;
    let mut metadata_changed = false;
    let triple_control_width = mux_triple_control_width(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        super::cell(ui, 120.0, 32.0, |ui| {
            super::inline_label(ui, "章节和元数据");
        });
        if let Some(index) = selected_index {
            let file = &mut page.files[index];
            chapters_changed =
                widgets::param_checkbox(ui, "使用此文件的章节", &mut file.chapters).changed();
            ui.add_space(10.0);
            metadata_changed =
                widgets::param_checkbox(ui, "使用此文件的元数据", &mut file.metadata).changed();
        } else {
            ui.add_enabled_ui(false, |ui| {
                let mut checked = false;
                let _ = widgets::param_checkbox(ui, "使用此文件的章节", &mut checked);
                ui.add_space(10.0);
                let _ = widgets::param_checkbox(ui, "使用此文件的元数据", &mut checked);
            });
        }
    });
    if let Some(index) = selected_index {
        if chapters_changed && page.files[index].chapters {
            for (other, file) in page.files.iter_mut().enumerate() {
                if other != index {
                    file.chapters = false;
                }
            }
        }
        if metadata_changed && page.files[index].metadata {
            for (other, file) in page.files.iter_mut().enumerate() {
                if other != index {
                    file.metadata = false;
                }
            }
        }
    }

    // 3) 设定默认流：三个 200 宽下拉始终显示，选项来自已映射流。
    let inputs = build_inputs(&page.files).unwrap_or_default();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        super::cell(ui, 120.0, 32.0, |ui| {
            super::inline_label(ui, "设定默认流");
        });
        let video = default_stream_options(&inputs, MuxStreamKind::Video);
        let audio = default_stream_options(&inputs, MuxStreamKind::Audio);
        let subtitle = default_stream_options(&inputs, MuxStreamKind::Subtitle);
        default_combo(
            ui,
            "mux-default-video",
            "设定默认的视频轨",
            &mut page.default_video,
            &video,
            triple_control_width,
        );
        default_combo(
            ui,
            "mux-default-audio",
            "设定默认的音频轨",
            &mut page.default_audio,
            &audio,
            triple_control_width,
        );
        default_combo(
            ui,
            "mux-default-subtitle",
            "设定默认的字幕轨",
            &mut page.default_subtitle,
            &subtitle,
            triple_control_width,
        );
    });

    // 底栏同行：选择位置 110 → 输出 Fill → 启动混流 110。
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        let choose_output =
            super::tone_button(ui, "选择位置", widgets::ButtonTone::Positive, 110.0);
        record_anchor(choose_output.rect, "tools.mux.select_output");
        let choose_output_clicked = choose_output.clicked();
        #[cfg(target_arch = "wasm32")]
        if choose_output_clicked {
            page.web_picker_target = Some(MuxPickerTarget::OutputDir);
            crate::pages::tools::open_remote_picker(
                &mut page.web_picker,
                crate::file_picker::FilePickerMode::OpenFolder,
            );
        }
        if let Some(paths) = crate::native_picker::pick_paths(
            ui.ctx(),
            egui::Id::unique("tools-mux-output"),
            crate::native_picker::FallbackPickKind::Save,
            "选择输出位置",
            &[("所有文件", &["*"])],
            None,
            None,
            choose_output_clicked,
        ) && let Some(path) = paths.into_iter().next()
        {
            page.output = path.to_string_lossy().into_owned();
        }
        let field_width = (ui.available_width() - 120.0).max(120.0);
        let output_field = widgets::text_field(
            ui,
            "mux-output",
            &mut page.output,
            "输出目标文件路径",
            field_width,
        );
        record_anchor(output_field.rect, "tools.mux.output");
        let start_button = ui
            .add_enabled_ui(!web_blocked, |ui| {
                super::tone_button(ui, "启动混流", widgets::ButtonTone::Positive, 110.0)
            })
            .inner
            .on_disabled_hover_text(web_reason.as_str());
        record_action_anchor(start_button.rect, "tools.mux.start", !web_blocked);
        #[cfg(test)]
        if crate::layout_probe::is_enabled() {
            crate::layout_probe::record_bounds(
                "mux_footer",
                || "启动混流".to_owned(),
                start_button.rect,
            );
        }
        if start_button.clicked() && !web_blocked {
            page.errors.clear();
            page.warnings.clear();
            #[cfg(target_arch = "wasm32")]
            {
                // Web: server validates paths/streams and builds the mux command.
                let result = (|| -> Result<(), String> {
                    let inputs = build_inputs(&page.files)?;
                    let output = PathBuf::from(page.output.trim());
                    let submitted = submit_server_tool(ServerToolRequest::Mux {
                        files: inputs,
                        output,
                        defaults: MuxDefaults {
                            video: page.default_video,
                            audio: page.default_audio,
                            subtitle: page.default_subtitle,
                        },
                        chapters_from: page.chapters_from(),
                        metadata_from: page.metadata_from(),
                    });
                    if submitted {
                        page.status = "正在提交…".to_owned();
                    } else {
                        page.status = crate::components::notice::TOOL_RUNNER_UNAVAILABLE.to_owned();
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    page.errors.push(error);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let result = (|| -> Result<(), String> {
                    let inputs = build_inputs(&page.files)?;
                    let output = PathBuf::from(page.output.trim());
                    let validation = validate_mux_inputs(
                        &inputs,
                        &output,
                        page.chapters_from(),
                        page.metadata_from(),
                    );
                    page.warnings = validation.warnings.clone();
                    if !validation.is_ok() {
                        page.errors = validation.errors;
                        return Ok(());
                    }
                    let command = build_mux_command(
                        &inputs,
                        &output,
                        page.chapters_from(),
                        page.metadata_from(),
                        &MuxDefaults {
                            video: page.default_video,
                            audio: page.default_audio,
                            subtitle: page.default_subtitle,
                        },
                    )
                    .map_err(|error| error.to_string())?;
                    let input = inputs.first().map(|input| input.path.clone());
                    if submit_queue(
                        FfmpegFeature::Mux,
                        &tool_task_name("混流任务"),
                        input,
                        vec![command],
                    ) {
                        page.status = "已添加到编码队列".to_owned();
                    } else {
                        page.status = crate::components::notice::TOOL_RUNNER_UNAVAILABLE.to_owned();
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    page.errors.push(error);
                }
            }
        }
    });

    if let Some(index) = probe {
        probe_file(page, index);
    }
    status_line(ui, theme, &page.status);
    for error in &page.errors {
        widgets::wrapped_label(ui, format!("错误：{error}"), theme.error, theme.font_small);
    }
    for warning in &page.warnings {
        widgets::wrapped_label(
            ui,
            format!("提示：{warning}"),
            theme.warning,
            theme.font_small,
        );
    }

    // Web: drive the remote file picker (FilePicker) and apply the outcome.
    #[cfg(target_arch = "wasm32")]
    if let Some(outcome) =
        crate::pages::tools::show_remote_picker(&mut page.web_picker, ui.ctx(), &theme)
    {
        match page.web_picker_target.take() {
            Some(MuxPickerTarget::AddFiles) => page.add_files(outcome.paths),
            Some(MuxPickerTarget::OutputDir) => {
                if let Some(dir) = outcome.paths.first() {
                    page.output = dir.join("mux_output.mkv").to_string_lossy().into_owned();
                }
            }
            None => {}
        }
    }
}

/// 行内「标签 120 + 三个等宽控件」的单个控件宽度：在统一页内边距后的内容宽内求解，
/// 宽窗保持 200px，窄窗等比收缩（三项之和 + 标签 + 间距不超过内容右缘）。
fn mux_triple_control_width(ui: &egui::Ui) -> f32 {
    const LABEL_WIDTH: f32 = 120.0;
    const GAP: f32 = 10.0;
    const MAX_WIDTH: f32 = 200.0;
    const MIN_WIDTH: f32 = 72.0;
    let available = ui.available_width() - LABEL_WIDTH - GAP * 3.0;
    (available / 3.0).clamp(MIN_WIDTH, MAX_WIDTH)
}

/// 默认流下拉（选项只来自已映射流；空 = 不改动）。
fn default_combo(
    ui: &mut egui::Ui,
    id: &'static str,
    hint: &str,
    current: &mut Option<usize>,
    options: &[MuxDefaultOption],
    width: f32,
) {
    let selected = current
        .and_then(|index| options.get(index))
        .map(|option| option.display.clone())
        .unwrap_or_else(|| "(不改动)".to_owned());
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .width(width)
        .show_ui(ui, |ui| {
            widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
            if ui
                .selectable_label(current.is_none(), hint)
                .on_hover_text("不修改默认流标记")
                .clicked()
            {
                *current = None;
            }
            for (index, option) in options.iter().enumerate() {
                if ui
                    .selectable_label(*current == Some(index), &option.display)
                    .clicked()
                {
                    *current = Some(index);
                }
            }
        });
}

/// 探测单个输入并填入全部流（双击文件名）。
fn probe_file(page: &mut MuxPageState, index: usize) {
    let Some(file) = page.files.get(index) else {
        return;
    };
    let path = file.path.trim().to_owned();
    if path.is_empty() {
        page.status = "文件路径为空".to_owned();
        return;
    }
    let Some(host) = host() else {
        page.status = "工具运行器不可用，无法用 ffprobe 探测媒体信息".to_owned();
        return;
    };
    match host.probe_media(FfmpegFeature::Mux, Path::new(&path)) {
        Ok(media) => {
            page.web_probe_index = None;
            let video = media_stream_tokens(&media, MuxStreamKind::Video, index);
            let audio = media_stream_tokens(&media, MuxStreamKind::Audio, index);
            let subtitle = media_stream_tokens(&media, MuxStreamKind::Subtitle, index);
            if let Some(file) = page.files.get_mut(index) {
                file.video = video;
                file.audio = audio;
                file.subtitle = subtitle;
                file.media = Some(media);
            }
            page.status = format!("已探测输入 #{}", index + 1);
        }
        Err(error) if is_probe_pending(&error) => {
            page.status = "正在读取媒体信息…".to_owned();
            page.web_probe_index = Some(index);
        }
        Err(error) => {
            page.web_probe_index = None;
            page.status = format!("探测失败：{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_app() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-mux-{}", line!())),
            ),
            Settings::default(),
        )
    }

    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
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
    fn mux_layout_matches_3fui_668() {
        // 3FUI 6.6.8：标题 → 工具栏 → 6 列表格（文件/视频/音频/字幕/章节/元数据）→
        // 设定默认流 → 底部行（选择位置 → 输出目标文件 → 启动混流）。
        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = MuxPageState::default();
        page.add_files([
            PathBuf::from("/videos/a.mkv"),
            PathBuf::from("/videos/b.mkv"),
        ]);
        page.selected = Some(0);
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
            texts = collect_text_rects(&output);
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let labels: Vec<&str> = texts.iter().map(|(text, _)| text.as_str()).collect();
        let pos = |needle: &str| -> usize {
            labels
                .iter()
                .position(|text| *text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{labels:#?}"))
        };
        for pair in [
            ("拆出各文件的指定流进行合成", "添加文件"),
            ("添加文件", "上移"),
            ("上移", "下移"),
            ("下移", "移除选中"),
            ("移除选中", "移除全部"),
            ("移除全部", "文件"),
            ("文件", "视频"),
            ("视频", "音频"),
            ("音频", "字幕"),
            ("字幕", "章节"),
            ("章节", "元数据"),
            ("元数据", "设定默认流"),
            ("设定默认流", "选择位置"),
            ("选择位置", "启动混流"),
        ] {
            assert!(
                pos(pair.0) < pos(pair.1),
                "顺序应为「{}」在「{}」之前",
                pair.0,
                pair.1
            );
        }
        // 6 列表头同一行（左→右）。
        let header_y = |needle: &str| {
            texts
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| rect.center().y)
                .unwrap()
        };
        for header in ["视频", "音频", "字幕", "章节", "元数据"] {
            assert!((header_y(header) - header_y("文件")).abs() < 8.0);
        }
        // 表下三流索引输入框始终存在，固定 200×32，与 3FUI 原版下部编辑行一致。
        let widths: Vec<f32> = records
            .iter()
            .filter(|record| {
                record.kind == crate::layout_probe::KIND_TEXT_FIELD
                    && [
                        "mux-video-stream",
                        "mux-audio-stream",
                        "mux-subtitle-stream",
                    ]
                    .iter()
                    .any(|id| record.label.contains(id))
            })
            .map(|record| record.rect.width())
            .collect();
        assert!(!widths.is_empty(), "应记录流索引输入框");
        for width in widths {
            assert!(
                (width - 200.0).abs() < 1.0,
                "流索引输入框应为 200，实际 {width}"
            );
        }
        for text in [
            "先选中一个文件",
            "章节和元数据",
            "使用此文件的章节",
            "使用此文件的元数据",
        ] {
            assert!(labels.contains(&text), "空选中行也应常显「{text}」");
        }
        // 输出路径为 Fill。
        let output_width = records
            .iter()
            .find(|record| {
                record.kind == crate::layout_probe::KIND_TEXT_FIELD
                    && record.label.contains("mux-output")
            })
            .map(|record| record.rect.width())
            .expect("应记录输出路径输入框");
        assert!(
            output_width > 500.0,
            "输出路径应填满剩余宽度，实际 {output_width}"
        );
    }

    #[test]
    fn mux_toolbar_selection_actions_match_3fui() {
        let mut page = MuxPageState::default();
        page.add_files([PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")]);
        page.selected = Some(1);
        move_selected(&mut page, true);
        assert_eq!(page.files[0].path, "b");
        assert_eq!(page.selected, Some(0));
        move_selected(&mut page, false);
        assert_eq!(page.files[0].path, "a");
        remove_selected(&mut page);
        assert_eq!(page.files.len(), 2);
        assert_eq!(page.selected, None);
    }

    #[test]
    fn mux_stream_controls_are_disabled_until_a_valid_row_is_selected() {
        assert!(!stream_binding_enabled(None, 0));
        assert!(!stream_binding_enabled(Some(0), 0));
        assert!(!stream_binding_enabled(Some(2), 2));
        assert!(stream_binding_enabled(Some(1), 2));

        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = MuxPageState::default();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 700.0),
            )),
            ..egui::RawInput::default()
        };
        let mut records = Vec::new();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            texts = collect_text_rects(&output)
                .into_iter()
                .map(|(text, _)| text)
                .collect();
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let disabled_inputs = records
            .iter()
            .filter(|record| {
                record.kind == crate::layout_probe::KIND_TEXT_FIELD
                    && record.label.contains("mux-stream-needs-selection")
            })
            .count();
        assert_eq!(disabled_inputs, 3, "未选行时三条流输入应为独立禁用占位");
        assert!(
            records.iter().all(|record| {
                !record.label.contains("mux-video-stream")
                    && !record.label.contains("mux-audio-stream")
                    && !record.label.contains("mux-subtitle-stream")
            }),
            "空态不能生成可编辑的临时绑定字段"
        );
        assert!(texts.iter().any(|text| text == "先选中文件"));
        assert!(page.files.is_empty());
    }

    fn file(path: &str, video: &str, audio: &str, subtitle: &str) -> MuxFileUi {
        MuxFileUi {
            path: path.to_owned(),
            video: video.to_owned(),
            audio: audio.to_owned(),
            subtitle: subtitle.to_owned(),
            ..MuxFileUi::default()
        }
    }

    #[test]
    fn build_inputs_parses_text_and_retargets_rows() {
        let files = vec![
            file("/videos/a.mkv", "0:v:0", "0:a:0", ""),
            file("/videos/b.mkv", "v:1", "", ""),
        ];
        let inputs = build_inputs(&files).expect("应可构造");
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].video.len(), 1);
        assert_eq!(inputs[1].video[0].index, 1);
        assert_eq!(inputs[1].video[0].input, Some(1));
        assert!(build_inputs(&[]).is_err());
        let mut invalid = files;
        invalid[0].video = "x".to_owned();
        assert!(build_inputs(&invalid).is_err());
    }

    #[test]
    fn chapters_and_metadata_are_exclusive_markers() {
        let mut page = MuxPageState {
            files: vec![
                file("/v/a.mkv", "v:0", "", ""),
                file("/v/b.mkv", "v:0", "", ""),
            ],
            ..MuxPageState::default()
        };
        page.files[0].chapters = true;
        page.files[1].chapters = true;
        // UI 会在点击时清掉其他行；这里只验证来源查找取第一个标记行。
        assert_eq!(page.chapters_from(), Some(0));
        page.files[0].chapters = false;
        assert_eq!(page.chapters_from(), Some(1));
        assert_eq!(page.metadata_from(), None);
    }

    #[test]
    fn real_sample_mux_preview_builds_map_command() {
        let Some((path, media)) = crate::pages::tools::test_sample_media() else {
            return;
        };
        let mut file = file(&path.to_string_lossy(), "", "", "");
        file.media = Some(media.clone());
        file.video = media_stream_tokens(&media, MuxStreamKind::Video, 0);
        file.audio = media_stream_tokens(&media, MuxStreamKind::Audio, 0);
        let inputs = build_inputs(&[file]).expect("应由真实媒体构造混流输入");
        assert!(
            !inputs[0].video.is_empty() || !inputs[0].audio.is_empty(),
            "真实样本应至少含一条视频/音频流"
        );
        let output = std::path::Path::new("/tmp/ffmpegfreeui-rs-mux-preview.mkv");
        let command = build_mux_command(&inputs, output, None, None, &MuxDefaults::default())
            .expect("应生成混流命令");
        assert!(
            command.display().contains("-map"),
            "命令：{}",
            command.display()
        );
        assert!(command.display().contains("-c copy"));
    }
}
