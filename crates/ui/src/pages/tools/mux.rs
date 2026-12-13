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
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::tools::mux::{
    build_mux_command, default_stream_options, media_stream_tokens, validate_mux_inputs,
    MuxDefaultOption, MuxDefaults, MuxInput, MuxStreamKind,
};
use ffmpegfreeui_rs_core::tools::tool_task_name;

use crate::pages::tools::{host, status_line, submit_queue, take_dropped_paths};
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

/// 渲染混流页（3FUI 6.6.8 `Form_v6_集成工具_混流` 结构）。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut MuxPageState) {
    let _ = app;
    let theme = theme::current(ui.ctx());

    let dropped = take_dropped_paths(ui);
    if !dropped.is_empty() {
        page.add_files(dropped);
        page.status = "已拖入文件".to_owned();
    }

    // 页标题 + 说明（3FUI HCL_*标题）。
    widgets::param_group_title(ui, "拆出各文件的指定流进行合成");
    widgets::wrapped_label(
        ui,
        "如果你的需求不是这个，那么你可能需要的是合并。",
        theme.text_secondary,
        theme.font_small,
    );

    // 3FUI `Panel1` 工具栏：添加文件 100 / 上移 60 / 下移 60 / 移除选中 100 / 移除全部 100。
    super::tool_row(ui, |ui| {
        if super::tool_button(ui, "添加文件", 100.0).clicked() {
            if let Some(paths) = rfd::FileDialog::new()
                .set_title("添加要混流的文件")
                .add_filter("所有文件", &["*"])
                .pick_files()
            {
                page.add_files(paths);
            }
        }
        if super::tool_button(ui, "上移", 60.0).clicked() {
            move_selected(page, true);
        }
        if super::tool_button(ui, "下移", 60.0).clicked() {
            move_selected(page, false);
        }
        if super::tool_button(ui, "移除选中", 100.0).clicked() {
            remove_selected(page);
        }
        if super::tool_button(ui, "移除全部", 100.0).clicked() {
            page.files.clear();
            page.selected = None;
        }
        super::inline_note(ui, "操作同理，双击使用可视化选择器");
    });

    // 3FUI `UltraDetailListView1`（6 列 300/80/80/80/80/80，Designer 高 375）。
    const COL_FILE: f32 = 300.0;
    const COL_STREAM: f32 = 80.0;
    let mut probe = None;
    let mut chapter_clicked = None;
    let mut metadata_clicked = None;
    #[cfg(test)]
    if crate::layout_probe::is_enabled() {
        if let Ok(mut slot) = TEST_LIST_HEIGHT.lock() {
            *slot = Some(375.0);
        }
    }
    egui::ScrollArea::vertical()
        .id_salt("mux-table-scroll")
        .max_height(375.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("mux-table")
                .striped(true)
                .min_col_width(COL_STREAM)
                .show(ui, |ui| {
                    for (label, width) in [
                        ("文件", COL_FILE),
                        ("视频", COL_STREAM),
                        ("音频", COL_STREAM),
                        ("字幕", COL_STREAM),
                        ("章节", COL_STREAM),
                        ("元数据", COL_STREAM),
                    ] {
                        super::cell(ui, width, 30.0, |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(label)
                                        .size(theme.font_small)
                                        .color(theme.text_secondary)
                                        .strong(),
                                )
                                .truncate(),
                            );
                        });
                    }
                    ui.end_row();
                    for (index, file) in page.files.iter_mut().enumerate() {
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
                        let is_selected = page.selected == Some(index);
                        super::cell(ui, COL_FILE, 32.0, |ui| {
                            let response = ui
                                .selectable_label(
                                    is_selected,
                                    egui::RichText::new(label).size(theme.font_small),
                                )
                                .on_hover_text(format!(
                                    "{}\n双击：用 ffprobe 探测并填入全部流（打开可视化流选择器）",
                                    file.path
                                ));
                            if response.clicked() {
                                page.selected = Some(index);
                            }
                            if response.double_clicked() {
                                probe = Some(index);
                            }
                        });
                        let mut gained_focus = false;
                        for (kind, value) in [
                            (MuxStreamKind::Video, &mut file.video),
                            (MuxStreamKind::Audio, &mut file.audio),
                            (MuxStreamKind::Subtitle, &mut file.subtitle),
                        ] {
                            super::cell(ui, COL_STREAM, 32.0, |ui| {
                                let response = widgets::text_field(
                                    ui,
                                    ("mux-streams", index, kind.short()),
                                    value,
                                    kind.label(),
                                    COL_STREAM,
                                );
                                if response.gained_focus() {
                                    gained_focus = true;
                                }
                            });
                        }
                        if gained_focus {
                            page.selected = Some(index);
                        }
                        for (is_metadata, checked) in
                            [(false, &mut file.chapters), (true, &mut file.metadata)]
                        {
                            super::cell(ui, COL_STREAM, 32.0, |ui| {
                                if widgets::param_checkbox(ui, "", checked).changed() {
                                    if is_metadata {
                                        metadata_clicked = Some(index);
                                    } else {
                                        chapter_clicked = Some(index);
                                    }
                                }
                            });
                        }
                        ui.end_row();
                    }
                });
            if page.files.is_empty() {
                widgets::wrapped_label(
                    ui,
                    "还没有输入文件；点击「添加文件」或把文件拖到本页。",
                    theme.text_weak,
                    theme.font_small,
                );
            }
        });
    if let Some(index) = chapter_clicked {
        let checked = page.files.get(index).is_some_and(|file| file.chapters);
        for file in &mut page.files {
            file.chapters = false;
        }
        if checked {
            if let Some(file) = page.files.get_mut(index) {
                file.chapters = true;
            }
        }
    }
    if let Some(index) = metadata_clicked {
        let checked = page.files.get(index).is_some_and(|file| file.metadata);
        for file in &mut page.files {
            file.metadata = false;
        }
        if checked {
            if let Some(file) = page.files.get_mut(index) {
                file.metadata = true;
            }
        }
    }
    if let Some(index) = probe {
        probe_file(page, index);
    }

    // 3FUI `ModernPanel2` 设定默认流（120 + 三个 200 下拉，同一行）。
    let inputs = build_inputs(&page.files).unwrap_or_default();
    super::tool_row(ui, |ui| {
        super::inline_label(ui, "设定默认流");
        if page.files.is_empty() {
            super::inline_note(
                ui,
                "添加文件并填写要映射的流后，可从已映射流中选择默认视频/音频/字幕轨。",
            );
        } else {
            let video = default_stream_options(&inputs, MuxStreamKind::Video);
            let audio = default_stream_options(&inputs, MuxStreamKind::Audio);
            let subtitle = default_stream_options(&inputs, MuxStreamKind::Subtitle);
            default_combo(
                ui,
                "mux-default-video",
                "设定默认的视频轨",
                &mut page.default_video,
                &video,
            );
            default_combo(
                ui,
                "mux-default-audio",
                "设定默认的音频轨",
                &mut page.default_audio,
                &audio,
            );
            default_combo(
                ui,
                "mux-default-subtitle",
                "设定默认的字幕轨",
                &mut page.default_subtitle,
                &subtitle,
            );
        }
    });

    // 3FUI `Panel2` 底部行：选择位置 110 → 输出目标文件 Fill → 启动混流 110。
    super::tool_row(ui, |ui| {
        if super::tool_button(ui, "选择位置", 110.0).clicked() {
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择输出位置")
                .add_filter("所有文件", &["*"])
                .save_file()
            {
                page.output = path.to_string_lossy().into_owned();
            }
        }
        let field_width = (super::visible_width(ui) - 120.0).max(160.0);
        widgets::text_field(
            ui,
            "mux-output",
            &mut page.output,
            "输出目标文件路径",
            field_width,
        );
        if super::tool_button(ui, "启动混流", 110.0).clicked() {
            page.errors.clear();
            page.warnings.clear();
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
                if submit_queue(&tool_task_name("混流任务"), input, vec![command]) {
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
        super::inline_note(ui, "混流只加入编码队列，不会自动开始（不参与自动调度）。");
    });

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
}

/// 默认流下拉（选项只来自已映射流；空 = 不改动）。
fn default_combo(
    ui: &mut egui::Ui,
    id: &'static str,
    hint: &str,
    current: &mut Option<usize>,
    options: &[MuxDefaultOption],
) {
    let selected = current
        .and_then(|index| options.get(index))
        .map(|option| option.display.clone())
        .unwrap_or_else(|| "(不改动)".to_owned());
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .width(200.0)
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
    match host.probe_media(Path::new(&path)) {
        Ok(media) => {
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
        Err(error) => page.status = format!("探测失败：{error}"),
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
        // 流索引输入框宽 80，与 3FUI 列宽一致。
        let widths: Vec<f32> = records
            .iter()
            .filter(|record| {
                record.kind == crate::layout_probe::KIND_TEXT_FIELD
                    && record.label.contains("mux-streams")
            })
            .map(|record| record.rect.width())
            .collect();
        assert!(!widths.is_empty(), "应记录流索引输入框");
        for width in widths {
            assert!(
                (width - 80.0).abs() < 1.0,
                "流索引输入框应为 80，实际 {width}"
            );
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
