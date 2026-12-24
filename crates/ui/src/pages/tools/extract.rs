//! 抽流工具页（对齐 3FUI 6.6.8 `Form_v6_集成工具_抽流`）。
//!
//! 结构按 Designer：标题 → 工具栏（打开文件 100 / 提取所选 100 / 清除页面 100 /
//! 输出位置 Fill）→ 流列表（高 480）。源文件路径行是本项目扩展（键盘/无拖放兜底）。
//!
//! 打开/拖入媒体 → ffprobe 流列表（勾选）→ 输出位置（默认源目录）→「提取所选」直接
//! 执行：单选弹保存对话框，多选按 `源_类型序号_编码器.扩展名` 自动命名（附件用原文件名，
//! 重名追加 `_1`）；执行中按钮显示百分比并可点击取消（3FUI `MB_提取所选` 同款行为）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::extract::{
    ExtractKind, ExtractTarget, build_extract_command, suggest_extension, suggest_output_name,
    validate_extract,
};

use crate::pages::tools::{host, status_line, take_dropped_paths};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 抽流运行快照。
#[derive(Debug, Clone, Default)]
pub struct ExtractRunSnapshot {
    /// 是否正在运行。
    pub running: bool,
    /// 是否已结束。
    pub finished: bool,
    /// 是否被取消。
    pub cancelled: bool,
    /// 总进度百分比（0–100）。
    pub percent: f64,
    /// 当前输出文件名/说明。
    pub current: String,
    /// 已完成的流数量。
    pub completed: usize,
    /// 总流数量。
    pub total: usize,
    /// 错误文本（空 = 无错误）。
    pub error: String,
}

/// app 宿主抽流线程与 UI 之间的共享状态。
#[derive(Debug, Default)]
pub struct ExtractRunState {
    snapshot: Mutex<ExtractRunSnapshot>,
    cancel: AtomicBool,
}

impl ExtractRunState {
    /// 新状态。
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 读取快照。
    pub fn snapshot(&self) -> ExtractRunSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 是否请求取消。
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 请求取消。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 开始一轮（`total` = 待抽取流数量）。
    pub fn begin(&self, total: usize) {
        self.cancel.store(false, Ordering::SeqCst);
        if let Ok(mut snapshot) = self.snapshot.lock() {
            *snapshot = ExtractRunSnapshot {
                running: true,
                total,
                ..ExtractRunSnapshot::default()
            };
        }
    }

    /// 开始某个流（`index` 0 起）。
    pub fn begin_stream(&self, index: usize, current: impl Into<String>, percent: f64) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.current = current.into();
            snapshot.percent = percent.clamp(0.0, 100.0);
            snapshot.completed = index;
        }
    }

    /// 设置进度百分比。
    pub fn set_percent(&self, percent: f64) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.percent = percent.clamp(0.0, 100.0);
        }
    }

    /// 标记某个流完成。
    pub fn finish_stream(&self, completed: usize) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.completed = completed;
            snapshot.percent = if snapshot.total == 0 {
                100.0
            } else {
                (completed as f64 / snapshot.total as f64 * 100.0).clamp(0.0, 100.0)
            };
        }
    }

    /// 失败。
    pub fn fail(&self, error: impl Into<String>) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.running = false;
            snapshot.finished = true;
            snapshot.error = error.into();
        }
    }

    /// 结束一轮。
    pub fn finish(&self, cancelled: bool) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            snapshot.running = false;
            snapshot.finished = true;
            snapshot.cancelled = cancelled;
            if !cancelled && snapshot.error.is_empty() {
                snapshot.percent = 100.0;
                snapshot.completed = snapshot.total;
            }
        }
    }
}

/// 单条可抽取流的展示行。
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractStreamRow {
    /// 全局流索引。
    pub index: i32,
    /// 同类型内序号（自动命名用，0 起）。
    pub type_index: usize,
    /// 类型。
    pub kind: ExtractKind,
    /// 编码器名。
    pub codec: String,
    /// 推荐扩展名（不含点）。
    pub extension: String,
    /// 建议输出文件名（3FUI 自动命名）。
    pub output_name: String,
    /// 是否为附件（-dump_attachment 路径）。
    pub attachment: bool,
}

/// 抽流页状态。
#[derive(Debug, Clone, Default)]
pub struct ExtractPageState {
    /// 源文件路径。
    pub source: String,
    /// 输出目录（空 = 输出到源目录）。
    pub output_dir: String,
    /// 探测到的媒体信息。
    pub media: Option<MediaInfo>,
    /// 勾选的全局流索引。
    pub selected: HashSet<i32>,
    /// 流展示行。
    pub rows: Vec<ExtractStreamRow>,
    /// 状态文本。
    pub status: String,
    /// 错误/警告。
    pub warnings: Vec<String>,
}

/// 由媒体信息 + 源文件生成抽流展示行（按流顺序）。
pub fn build_rows(media: &MediaInfo, source: &str) -> Vec<ExtractStreamRow> {
    let source_path = Path::new(source);
    let mut rows = Vec::new();
    for stream in &media.streams {
        let Some(target) = ExtractTarget::from_media(media, stream.index as usize) else {
            continue;
        };
        let kind = target.kind();
        let extension = suggest_extension(stream);
        rows.push(ExtractStreamRow {
            index: stream.index,
            type_index: target.type_index,
            kind,
            codec: stream.codec_name.clone().unwrap_or_default(),
            extension,
            output_name: suggest_output_name(source_path, &target),
            attachment: kind == ExtractKind::Attachment,
        });
    }
    rows
}

/// 输出目录：空/“输出到原目录” → 源文件所在目录。
pub fn resolved_output_dir(output_dir: &str, source: &str) -> PathBuf {
    let text = output_dir.trim();
    if text.is_empty() || text == "输出到原目录" || text == "浏览 ..." {
        return Path::new(source.trim())
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
    }
    PathBuf::from(text)
}

/// 某条流的输出路径（输出目录 + 3FUI 自动文件名）。
pub fn output_path_for(output_dir: &str, source: &str, row: &ExtractStreamRow) -> PathBuf {
    let dir = resolved_output_dir(output_dir, source);
    if dir.as_os_str().is_empty() {
        PathBuf::from(&row.output_name)
    } else {
        dir.join(&row.output_name)
    }
}

/// 3FUI `获取唯一输出路径`：文件已存在或本轮已占用时追加 `_1`、`_2`…
pub fn unique_output_path(path: &Path, used: &mut HashSet<PathBuf>) -> PathBuf {
    if !path.exists() && !used.contains(path) {
        used.insert(path.to_path_buf());
        return path.to_path_buf();
    }
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "stream".to_owned());
    let mut counter = 1;
    loop {
        let candidate = path.with_file_name(format!("{stem}_{counter}{extension}"));
        if !candidate.exists() && !used.contains(&candidate) {
            used.insert(candidate.clone());
            return candidate;
        }
        counter += 1;
    }
}

/// 渲染抽流页（3FUI 6.6.8 `Form_v6_集成工具_抽流` 结构）。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut ExtractPageState) {
    let _ = app;
    let theme = theme::current(ui.ctx());

    let run_state = host().and_then(|host| host.extract_run_state());
    let snapshot = run_state.as_ref().map(|state| state.snapshot());
    let running = snapshot.as_ref().is_some_and(|snapshot| snapshot.running);

    // 拖放：3FUI 在文件放下时直接打开（探测）第一个文件。
    let dropped = take_dropped_paths(ui);
    if !running && let Some(path) = dropped.first() {
        page.source = path.to_string_lossy().into_owned();
        probe_source(page);
    }

    // 标题与说明同一行（原版单个 HtmlColorLabel）。
    super::page_title(
        ui,
        "将指定的流单独输出到文件",
        "多选时按流类型自动命名；单选时用左键点提取会打开另存为，右键是提取到原目录。",
    );
    ui.add_space(6.0);

    // 3FUI `Panel1` 工具栏：打开文件 100 → 提取所选 100 → 清除页面 100 → 输出位置 Fill。
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        let toolbar_width = ui.available_width();
        if super::tone_button(ui, "打开文件", widgets::ButtonTone::Positive, 100.0).clicked()
            && !running
            && let Some(path) = rfd::FileDialog::new()
                .set_title("选择要抽流的媒体文件")
                .add_filter("所有文件", &["*"])
                .pick_file()
        {
            page.source = path.to_string_lossy().into_owned();
            probe_source(page);
        }
        if running {
            let percent = snapshot
                .as_ref()
                .map(|snapshot| snapshot.percent)
                .unwrap_or(0.0);
            if widgets::danger_button(ui, &format!("{percent:.1}%")).clicked() {
                if let Some(host) = host() {
                    host.cancel_extract();
                }
                page.status = "已请求取消".to_owned();
            }
        } else if super::tone_button(ui, "提取所选", widgets::ButtonTone::Positive, 100.0).clicked()
        {
            extract_selected(page, &run_state, ui, theme);
        }
        if super::tone_button(ui, "清除页面", widgets::ButtonTone::Neutral, 100.0).clicked()
            && !running
        {
            clear_page(page);
        }
        // 3FUI `MCB_输出位置`（可编辑下拉：输出到原目录 / 浏览 ...）。
        let mut output = page.output_dir.clone();
        let options = ["输出到原目录".to_owned(), "浏览 ...".to_owned()];
        // 用当前行真实剩余宽度，含箭头/内边距均不得越出内容右界。
        let combo_width = (toolbar_width - 330.0).max(120.0);
        let response = widgets::editable_combo(
            ui,
            "extract-output",
            &mut output,
            &options,
            combo_width,
            "输出到原目录",
        );
        if response.changed {
            if output == "输出到原目录" {
                page.output_dir.clear();
            } else if output == "浏览 ..." {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("选择抽流输出目录")
                    .pick_folder()
                {
                    page.output_dir = path.to_string_lossy().into_owned();
                }
            } else {
                page.output_dir = output;
            }
        }
    });

    // 3FUI `UltraDetailListView1`：隐藏表头、单列铺满；空态也保留整块灰圆角面板。
    let list_width = ui.available_width();
    // 状态/错误不在列表壳内绘制；先从 Fill 高度扣除估算的换行消息区，避免贴底被裁切。
    let messages_reserved = message_area_height(&page.status, &page.warnings);
    let list_height = (ui.available_height() - messages_reserved).max(120.0);
    #[cfg(test)]
    if crate::layout_probe::is_enabled()
        && let Ok(mut slot) = TEST_LIST_HEIGHT.lock()
    {
        *slot = Some(list_height);
    }
    ui.allocate_ui_with_layout(
        egui::vec2(list_width, list_height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_min_size(egui::vec2(list_width, list_height));
            widgets::list_shell_frame(&theme).show(ui, |ui| {
                ui.set_min_size(egui::vec2(list_width, list_height));
                ui.set_max_width(list_width);
                let extract_scroll = egui::ScrollArea::vertical()
                    .id_salt("extract-list")
                    .max_height(list_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for row in &page.rows {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.add_space(10.0);
                                ui.set_min_height(32.0);
                                let mut checked = page.selected.contains(&row.index);
                                let response = ui.add_enabled_ui(!running, |ui| {
                                    widgets::list_checkbox(ui, "", &mut checked)
                                });
                                if response.inner.changed() {
                                    if checked {
                                        page.selected.insert(row.index);
                                    } else {
                                        page.selected.remove(&row.index);
                                    }
                                }
                                let summary = format!(
                                    "{}    #{} · {}    .{}    {}",
                                    row.kind.label(),
                                    row.index,
                                    row.codec,
                                    row.extension,
                                    row.output_name
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(summary)
                                            .size(theme.font_body)
                                            .color(theme.text),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&row.output_name);
                            });
                        }
                    });
                crate::wheel::record_scroll_target(
                    ui,
                    &extract_scroll,
                    crate::wheel::TargetKind::Rows,
                    32.0 + ui.spacing().item_spacing.y,
                );
            });
        },
    );

    if let Some(snapshot) = &snapshot
        && snapshot.finished
        && (page.status == "开始提取" || page.status == "已请求取消")
    {
        if !snapshot.error.is_empty() {
            page.status = format!("提取失败：{}", snapshot.error);
        } else if snapshot.cancelled {
            page.status = "已取消".to_owned();
        } else {
            page.status = format!("已提取 {} 个流", snapshot.completed);
        }
    }

    status_line(ui, theme, &page.status);
    for warning in &page.warnings {
        widgets::wrapped_label(ui, warning.clone(), theme.error, theme.font_small);
    }
}

/// 估算列表下方状态/警告实际需要的高度（约56字符一行、每行24px，另留8px间距）。
pub(super) fn message_area_height(status: &str, warnings: &[String]) -> f32 {
    let wrapped_lines = |text: &str| text.chars().count().div_ceil(56).max(1);
    let mut lines = 0usize;
    if !status.is_empty() {
        lines += wrapped_lines(status);
    }
    for warning in warnings {
        lines += wrapped_lines(warning);
    }
    if lines == 0 {
        0.0
    } else {
        8.0 + lines as f32 * 24.0
    }
}

#[cfg(test)]
pub(crate) static TEST_LIST_HEIGHT: std::sync::Mutex<Option<f32>> = std::sync::Mutex::new(None);

/// 3FUI `MB_清除页面`：清空源文件、输出目录、流列表与状态。
fn clear_page(page: &mut ExtractPageState) {
    page.source.clear();
    page.output_dir.clear();
    page.media = None;
    page.selected.clear();
    page.rows.clear();
    page.status.clear();
    page.warnings.clear();
}

fn probe_source(page: &mut ExtractPageState) {
    let source = page.source.trim().to_owned();
    if source.is_empty() {
        page.status = "请先选择媒体文件".to_owned();
        return;
    }
    if !Path::new(&source).is_file() {
        page.status = "文件不存在".to_owned();
        return;
    }
    let Some(host) = host() else {
        page.status = "工具运行器不可用，无法用 ffprobe 读取流".to_owned();
        return;
    };
    match host.probe_media(FfmpegFeature::Extract, Path::new(&source)) {
        Ok(media) => {
            page.rows = build_rows(&media, &source);
            page.selected = page
                .rows
                .iter()
                .filter(|row| !row.attachment)
                .map(|row| row.index)
                .collect();
            page.media = Some(media);
            page.warnings.clear();
            page.status = format!("已读取 {} 个流", page.rows.len());
        }
        Err(error) => page.status = format!("读取失败：{error}"),
    }
}

fn extract_selected(
    page: &mut ExtractPageState,
    run_state: &Option<Arc<ExtractRunState>>,
    ui: &mut egui::Ui,
    theme: theme::Theme,
) {
    page.warnings.clear();
    let source = page.source.trim().to_owned();
    if !Path::new(&source).is_file() {
        page.status = "请先打开存在的媒体文件".to_owned();
        return;
    }
    let Some(media) = page.media.clone() else {
        page.status = "请先读取流列表".to_owned();
        return;
    };
    let mut selected: Vec<i32> = page.selected.iter().copied().collect();
    selected.sort_unstable();
    if selected.is_empty() {
        page.status = "请勾选要提取的流".to_owned();
        return;
    }
    let dir = resolved_output_dir(&page.output_dir, &source);
    if dir.as_os_str().is_empty() {
        page.status = "未设置有效输出目录".to_owned();
        return;
    }
    if !dir.is_dir() {
        page.status = "输出目录不存在".to_owned();
        return;
    }

    let mut targets = Vec::new();
    for index in &selected {
        let Some(target) = ExtractTarget::from_media(&media, *index as usize) else {
            page.warnings.push(format!("流 #{index} 不存在"));
            continue;
        };
        let row = page.rows.iter().find(|row| row.index == *index).cloned();
        let name = row
            .as_ref()
            .map(|row| row.output_name.clone())
            .unwrap_or_else(|| suggest_output_name(Path::new(&source), &target));
        targets.push((target, name));
    }

    let mut outputs: Vec<(ExtractTarget, PathBuf)> = Vec::new();
    if targets.len() == 1 {
        let (target, name) = targets.remove(0);
        let picked = rfd::FileDialog::new()
            .set_title("保存抽取的流")
            .set_directory(&dir)
            .set_file_name(&name)
            .save_file();
        let Some(path) = picked else {
            page.status = "已取消".to_owned();
            return;
        };
        outputs.push((target, path));
    } else {
        let mut used = HashSet::new();
        for (target, name) in targets {
            let path = unique_output_path(&dir.join(name), &mut used);
            outputs.push((target, path));
        }
    }

    let mut commands: Vec<ToolCommand> = Vec::new();
    for (target, output) in &outputs {
        page.warnings
            .extend(validate_extract(Path::new(&source), target, output));
        if output == Path::new(&source) {
            page.status = "输出文件不能覆盖源文件".to_owned();
            return;
        }
        match build_extract_command(Path::new(&source), target, output) {
            Ok(command) => commands.push(command),
            Err(error) => {
                page.status = format!("无法生成抽流命令：{error}");
                return;
            }
        }
    }

    let Some(host) = host() else {
        page.status = "工具运行器不可用：命令未提交".to_owned();
        return;
    };
    if run_state.is_none() {
        page.status = "抽流运行器不可用".to_owned();
        return;
    }
    let duration = media.duration_seconds().unwrap_or(0.0);
    match host.start_extract(PathBuf::from(&source), commands, duration) {
        Ok(()) => page.status = "开始提取".to_owned(),
        Err(error) => page.status = format!("无法开始提取：{error}"),
    }
    let _ = (ui, theme);
}

#[cfg(test)]
mod tests {
    use super::*;

    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_app() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-extract-{}", line!())),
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
    fn extract_layout_matches_3fui_668() {
        // 3FUI 6.6.8：标题 → 工具栏（打开文件/提取所选/清除页面/输出位置）→ 流列表。
        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = ExtractPageState::default();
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
            ("将指定的流单独输出到文件", "打开文件"),
            ("打开文件", "提取所选"),
            ("提取所选", "清除页面"),
        ] {
            assert!(
                pos(pair.0) < pos(pair.1),
                "顺序应为「{}」在「{}」之前",
                pair.0,
                pair.1
            );
        }
        assert!(
            !texts.iter().any(|text| text == "源文件"),
            "源文件行已移出主界面"
        );
        assert!(
            !texts.iter().any(|text| text == "/videos/in.mkv"),
            "不再常显手输源路径"
        );
        assert!(!texts.iter().any(|text| text == "读取流"));
        assert!(texts.iter().any(|text| text == "输出到原目录"));
        let combo_width = records
            .iter()
            .find(|record| {
                record.kind == crate::layout_probe::KIND_EDITABLE_COMBO
                    && record.label.contains("extract-output")
            })
            .map(|record| record.rect.width())
            .expect("应记录输出位置下拉");
        assert!(
            combo_width > 300.0,
            "输出位置应填满剩余宽度，实际 {combo_width}"
        );
    }

    #[test]
    fn extract_clear_page_resets_state() {
        let mut page = ExtractPageState {
            source: "/videos/a.mkv".to_owned(),
            output_dir: "/out".to_owned(),
            rows: vec![ExtractStreamRow {
                index: 0,
                type_index: 0,
                kind: ExtractKind::Video,
                codec: "h264".to_owned(),
                extension: "h264".to_owned(),
                output_name: "a_video_0.h264".to_owned(),
                attachment: false,
            }],
            ..ExtractPageState::default()
        };
        page.selected.insert(0);
        page.status = "已读取 1 个流".to_owned();
        clear_page(&mut page);
        assert!(page.source.is_empty());
        assert!(page.output_dir.is_empty());
        assert!(page.rows.is_empty());
        assert!(page.selected.is_empty());
        assert!(page.media.is_none());
        assert!(page.status.is_empty());
    }

    fn row(index: i32, output_name: &str) -> ExtractStreamRow {
        ExtractStreamRow {
            index,
            type_index: 0,
            kind: ExtractKind::Audio,
            codec: "aac".to_owned(),
            extension: "aac".to_owned(),
            output_name: output_name.to_owned(),
            attachment: false,
        }
    }

    #[test]
    fn real_sample_extract_preview_builds_commands() {
        let Some((path, media)) = crate::pages::tools::test_sample_media() else {
            return;
        };
        let rows = build_rows(&media, &path.to_string_lossy());
        assert!(!rows.is_empty(), "真实样本应有可抽取的流");
        let row = rows
            .iter()
            .find(|row| !row.attachment)
            .expect("真实样本应有非附件流");
        let target = ExtractTarget::from_media(&media, row.index as usize).expect("目标流应存在");
        let output = output_path_for("", &path.to_string_lossy(), row);
        assert_eq!(output.parent(), path.parent(), "默认输出到源目录");
        let command = build_extract_command(&path, &target, &output).expect("应生成抽流命令");
        assert!(
            command.display().contains("-map 0:"),
            "命令：{}",
            command.display()
        );
        let warnings = validate_extract(&path, &target, &output);
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("输出文件不能覆盖源文件")),
            "警告：{warnings:?}"
        );
    }

    #[test]
    fn output_path_defaults_to_source_directory_and_3fui_name() {
        let row = row(2, "sample_a0_aac.aac");
        let path = output_path_for("/outputs", "/videos/sample.mkv", &row);
        assert_eq!(path, PathBuf::from("/outputs/sample_a0_aac.aac"));
        let relative = output_path_for("", "/videos/sample.mkv", &row);
        assert_eq!(relative, PathBuf::from("/videos/sample_a0_aac.aac"));
        assert_eq!(
            resolved_output_dir("输出到原目录", "/videos/sample.mkv"),
            PathBuf::from("/videos")
        );
    }

    #[test]
    fn unique_output_path_appends_counter_for_existing_and_used() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-extract-name-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let used_path = dir.join("sample_a0_aac.aac");
        std::fs::write(&used_path, b"x").expect("写文件");
        let mut used = HashSet::new();
        let first = unique_output_path(&used_path, &mut used);
        assert_eq!(first, dir.join("sample_a0_aac_1.aac"));
        let second = unique_output_path(&used_path, &mut used);
        assert_eq!(second, dir.join("sample_a0_aac_2.aac"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_state_progress_and_cancel() {
        let state = ExtractRunState::new();
        state.begin(2);
        state.begin_stream(0, "a.aac", 0.0);
        assert_eq!(state.snapshot().percent, 0.0);
        state.set_percent(32.5);
        assert_eq!(state.snapshot().percent, 32.5);
        state.finish_stream(2);
        assert_eq!(state.snapshot().percent, 100.0);
        state.request_cancel();
        assert!(state.cancel_requested());
        state.finish(true);
        let snapshot = state.snapshot();
        assert!(snapshot.cancelled && !snapshot.running);
    }
}
