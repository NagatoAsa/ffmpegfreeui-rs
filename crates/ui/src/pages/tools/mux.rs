//! 混流工具页（对齐 3FUI `Form_v6_集成工具_混流`）。
//!
//! 6 列输入列表：文件 / 视频 / 音频 / 字幕 / 章节 / 元数据；章节与元数据用互斥的
//! 「使用此」标记。流索引直接按文本编辑（`文件:类型:序号` / `类型:序号` / `序号`），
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

use crate::pages::tools::{
    host, path_row_with_picker, status_line, submit_queue, take_dropped_paths,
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

/// 渲染混流页。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut MuxPageState) {
    let _ = app;
    let theme = theme::current(ui.ctx());

    let dropped = take_dropped_paths(ui);
    if !dropped.is_empty() {
        page.add_files(dropped);
        page.status = "已拖入文件".to_owned();
    }

    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "输入文件与流索引");
        widgets::wrapped_label(
            ui,
            "流索引可填 `文件序号:类型:序号`、`类型:序号` 或 `序号`（如 `0:v:0` / `v:0` / `0`），\
             逗号分隔；双击文件名可用 ffprobe 填入全部流。",
            theme.text_secondary,
            theme.font_small,
        );
        let mut remove = None;
        let mut probe = None;
        let mut move_up = None;
        let mut move_down = None;
        let mut chapter_clicked = None;
        let mut metadata_clicked = None;
        let file_count = page.files.len();
        egui::Grid::new("mux-table")
            .striped(true)
            .min_col_width(70.0)
            .show(ui, |ui| {
                for header in ["文件", "视频", "音频", "字幕", "章节", "元数据"] {
                    ui.label(
                        egui::RichText::new(header)
                            .size(theme.font_small)
                            .color(theme.text_secondary)
                            .strong(),
                    );
                }
                ui.label("");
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
                    let response = ui
                        .add(egui::Label::new(label).sense(egui::Sense::click()))
                        .on_hover_text(format!(
                            "{}\n双击：用 ffprobe 探测并填入全部流（打开可视化流选择器）",
                            file.path
                        ));
                    if response.double_clicked() {
                        probe = Some(index);
                    }
                    for (kind, value) in [
                        (MuxStreamKind::Video, &mut file.video),
                        (MuxStreamKind::Audio, &mut file.audio),
                        (MuxStreamKind::Subtitle, &mut file.subtitle),
                    ] {
                        widgets::text_field(
                            ui,
                            ("mux-streams", index, kind.short()),
                            value,
                            kind.label(),
                            100.0,
                        );
                    }
                    if ui
                        .radio(file.chapters, "使用此")
                        .on_hover_text("使用此文件的章节")
                        .clicked()
                    {
                        file.chapters = !file.chapters;
                        chapter_clicked = Some(index);
                    }
                    if ui
                        .radio(file.metadata, "使用此")
                        .on_hover_text("使用此文件的元数据")
                        .clicked()
                    {
                        file.metadata = !file.metadata;
                        metadata_clicked = Some(index);
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(index > 0, egui::Button::new("↑").small())
                            .on_hover_text("上移")
                            .clicked()
                        {
                            move_up = Some(index);
                        }
                        if ui
                            .add_enabled(index + 1 < file_count, egui::Button::new("↓").small())
                            .on_hover_text("下移")
                            .clicked()
                        {
                            move_down = Some(index);
                        }
                        if widgets::danger_button(ui, "移除").clicked() {
                            remove = Some(index);
                        }
                    });
                    ui.end_row();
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
        if let Some(index) = move_up {
            if index > 0 && index < page.files.len() {
                page.files.swap(index - 1, index);
            }
        }
        if let Some(index) = move_down {
            if index + 1 < page.files.len() {
                page.files.swap(index, index + 1);
            }
        }
        if let Some(index) = remove {
            page.files.remove(index);
        }
        if let Some(index) = probe {
            probe_file(page, index);
        }
        ui.horizontal(|ui| {
            if widgets::secondary_button(ui, "添加文件…").clicked() {
                if let Some(paths) = rfd::FileDialog::new()
                    .set_title("添加要混流的文件")
                    .add_filter("所有文件", &["*"])
                    .pick_files()
                {
                    page.add_files(paths);
                }
            }
            if widgets::secondary_button(ui, "移除全部").clicked() {
                page.files.clear();
            }
            widgets::wrapped_label(
                ui,
                "列表顺序决定 -map 的输入序号；拖动排序请在路径框内调整顺序。",
                theme.text_weak,
                theme.font_small,
            );
        });
    });

    let inputs = build_inputs(&page.files).unwrap_or_default();
    if page.files.is_empty() {
        super::flat_group(ui, |ui| {
            widgets::section_title(ui, "设定默认流");
            widgets::wrapped_label(
                ui,
                "添加文件并填写要映射的流后，可从已映射流中选择默认视频/音频/字幕轨。",
                theme.text_secondary,
                theme.font_small,
            );
        });
    } else {
        super::flat_group(ui, |ui| {
            widgets::section_title(ui, "设定默认流");
            let video = default_stream_options(&inputs, MuxStreamKind::Video);
            let audio = default_stream_options(&inputs, MuxStreamKind::Audio);
            let subtitle = default_stream_options(&inputs, MuxStreamKind::Subtitle);
            ui.horizontal_wrapped(|ui| {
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
            });
        });
    }

    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "输出");
        path_row_with_picker(
            ui,
            "输出文件",
            "输出容器由后缀决定（初始为空，必须填写）",
            &mut page.output,
            "输出目标文件路径",
            widgets::PathPickMode::SaveFile,
        );
    });

    ui.horizontal(|ui| {
        if widgets::primary_button(ui, "启动混流").clicked() {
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
        widgets::wrapped_label(
            ui,
            "混流只加入编码队列，不会自动开始（不参与自动调度）。",
            theme.text_weak,
            theme.font_small,
        );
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
