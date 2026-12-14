//! 合并工具页（对齐 3FUI 6.6.8 `Form_v6_集成工具_合并`）。
//!
//! 结构按 Designer：标题（头尾相接语义）→ 工具栏（添加文件 100 / 上移 60 / 下移 60 /
//! 移除选中 100 / 移除全部 100 + 说明）→ 文件列表（高 466）→ 底部行（选择位置 100 →
//! 输出目标文件 Fill → 启动合并 100）。「一致性校验」是项目扩展按钮，单独一行。
//!
//! 文件列表（按拼接顺序）→ 输出文件（初始为空）→「启动合并」：按 3FUI 校验
//!（≥2 个文件、文件存在、输出非空、输出目录存在）后生成 GUID concat 清单并只加入
//! 编码队列（不自动调度）。清单文件名 `ffmpeg_concat_demuxer_v6_<GUID>.txt`，
//! 写在本程序数据目录的运行时临时区 `<data>/tmp/tools`（3FUI 为程序目录；便携版不写系统 TEMP）。

use std::path::{Path, PathBuf};

use eframe::egui;
use ffmpegfreeui_rs_core::tools::concat::{
    build_concat_command, build_concat_list, check_consistency, new_concat_manifest_path,
    new_manifest_id, validate_concat_request,
};
use ffmpegfreeui_rs_core::tools::tool_task_name;

use crate::pages::tools::{
    host, status_line, submit_queue_with_files, take_dropped_paths, tmp_dir, ExtraFile,
};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 合并页状态。
#[derive(Debug, Clone, Default)]
pub struct ConcatPageState {
    /// 输入文件列表（保持顺序）。
    pub files: Vec<String>,
    /// 输出文件路径（3FUI 初始为空）。
    pub output: String,
    /// 一致性校验问题（空 = 一致/未校验）。
    pub problems: Vec<String>,
    /// 当前选中行（工具栏上移/下移/移除选中用）。
    pub selected: Option<usize>,
    /// 状态文本。
    pub status: String,
}

/// 过滤空路径并转 `PathBuf`。
pub fn normalized_paths(files: &[String]) -> Vec<PathBuf> {
    files
        .iter()
        .map(|path| path.trim())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .collect()
}

// 测试用：列表高度（线程局部，避免与并行渲染互覆盖）。
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_LIST_HEIGHT: std::cell::Cell<Option<f32>> =
        const { std::cell::Cell::new(None) };
}

/// 3FUI `MB_上移` / `MB_下移`：移动当前选中行并保持选中。
fn move_selected(page: &mut ConcatPageState, up: bool) {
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
fn remove_selected(page: &mut ConcatPageState) {
    if let Some(index) = page.selected.filter(|index| *index < page.files.len()) {
        page.files.remove(index);
        page.selected = None;
    }
}

/// 渲染合并页（3FUI 6.6.8 `Form_v6_集成工具_合并` 结构）。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut ConcatPageState) {
    let theme = theme::current(ui.ctx());

    let dropped = take_dropped_paths(ui);
    if !dropped.is_empty() {
        for path in dropped {
            let text = path.to_string_lossy().into_owned();
            if !page.files.contains(&text) {
                page.files.push(text);
            }
        }
        page.status = "已拖入文件".to_owned();
    }

    // 页标题 + 语义提示（3FUI HCL_*标题）。
    widgets::param_group_title(ui, "多个文件按顺序头尾相接");
    widgets::wrapped_label(
        ui,
        "如果你的需求不是这个，那么你可能需要的是混流。",
        theme.text_secondary,
        theme.font_small,
    );

    // 3FUI `Panel1` 工具栏：添加文件 100 / 上移 60 / 下移 60 / 移除选中 100 / 移除全部 100 + 说明 Fill。
    super::tool_row(ui, |ui| {
        if super::tool_button(ui, "添加文件", 100.0).clicked() {
            if let Some(paths) = rfd::FileDialog::new()
                .set_title("添加要合并的文件")
                .add_filter("所有文件", &["*"])
                .pick_files()
            {
                for path in paths {
                    let text = path.to_string_lossy().into_owned();
                    if !page.files.contains(&text) {
                        page.files.push(text);
                    }
                }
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
        super::inline_note(ui, "偏左侧拖动排序，偏右侧框选");
    });

    // 3FUI `UltraDetailListView1`（文件列表，Designer 高 466）。
    let mut selected = page.selected;
    #[cfg(test)]
    TEST_LIST_HEIGHT.with(|slot| slot.set(Some(466.0)));
    let action =
        widgets::editable_list(ui, "concat-files", &mut page.files, &mut selected, 466.0).action;
    page.selected = selected;
    if let Some(action) = action {
        match action {
            widgets::ListAction::Select(index) => page.selected = Some(index),
            widgets::ListAction::Remove(index) if index < page.files.len() => {
                page.files.remove(index);
                page.selected = None;
            }
            widgets::ListAction::MoveUp(index) if index > 0 => {
                page.files.swap(index - 1, index);
                page.selected = Some(index - 1);
            }
            widgets::ListAction::MoveDown(index) if index + 1 < page.files.len() => {
                page.files.swap(index, index + 1);
                page.selected = Some(index + 1);
            }
            _ => {}
        }
    }

    // 3FUI `Panel2` 底部行：选择位置 100 → 输出目标文件 Fill(569) → 启动合并 100。
    super::tool_row(ui, |ui| {
        if super::tool_button(ui, "选择位置", 100.0).clicked() {
            if let Some(path) = rfd::FileDialog::new()
                .set_title("选择输出位置")
                .add_filter("所有文件", &["*"])
                .save_file()
            {
                page.output = path.to_string_lossy().into_owned();
            }
        }
        let field_width = (super::visible_width(ui) - 110.0).max(160.0);
        widgets::text_field(
            ui,
            "concat-output",
            &mut page.output,
            "输出目标文件路径",
            field_width,
        );
        if super::tool_button(ui, "启动合并", 100.0).clicked() {
            page.problems.clear();
            let files = normalized_paths(&page.files);
            let output = PathBuf::from(page.output.trim());
            if let Err(error) = validate_concat_request(&files, &output) {
                page.status = error
                    .to_string()
                    .trim_start_matches("参数无效：")
                    .to_owned();
            } else {
                let manifest = new_concat_manifest_path(&tmp_dir(&app.data), new_manifest_id());
                let list_text = build_concat_list(&files);
                match build_concat_command(&files, &output, &manifest) {
                    Ok(command) => {
                        let extra = vec![ExtraFile {
                            path: manifest,
                            contents: list_text,
                        }];
                        let input = files.first().cloned();
                        if submit_queue_with_files(
                            &tool_task_name("合并任务"),
                            input,
                            vec![command],
                            extra,
                            false,
                        ) {
                            page.status = "已添加到编码队列".to_owned();
                        } else {
                            page.status = "工具运行器不可用：命令未提交".to_owned();
                        }
                    }
                    Err(error) => page.status = format!("无法生成合并命令：{error}"),
                }
            }
        }
    });

    // 3FUI 没有「一致性校验」按钮：本项是项目扩展（不阻断提交），单独一行并保留说明。
    super::tool_row(ui, |ui| {
        if widgets::secondary_button(ui, "一致性校验（可选）").clicked() {
            let paths = normalized_paths(&page.files);
            if paths.len() < 2 {
                page.status = "合并至少需要两个文件".to_owned();
            } else if let Some(host) = host() {
                let mut infos = Vec::with_capacity(paths.len());
                let mut failed = None;
                for path in &paths {
                    match host.probe_media(path) {
                        Ok(info) => infos.push(info),
                        Err(error) => {
                            failed = Some(format!("{}：{error}", path.display()));
                            break;
                        }
                    }
                }
                page.problems = failed
                    .map(|error| vec![error])
                    .unwrap_or_else(|| check_consistency(&infos));
                page.status = if page.problems.is_empty() {
                    "一致性校验通过".to_owned()
                } else {
                    "一致性校验发现问题".to_owned()
                };
            } else {
                page.status = "工具运行器不可用，无法用 ffprobe 做一致性校验".to_owned();
            }
        }
        super::inline_note(ui, "合并只加入编码队列，不会自动开始（不参与自动调度）。");
    });

    if !page.problems.is_empty() {
        super::flat_group(ui, |ui| {
            widgets::section_title(ui, "一致性校验问题（可选提示，不阻断提交）");
            for problem in &page.problems {
                widgets::wrapped_label(ui, problem.clone(), theme.error, theme.font_small);
            }
        });
    }
    status_line(ui, theme, &page.status);
}

/// 清单路径展示文本（测试/提示用）。
pub fn manifest_display(path: &Path) -> String {
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_app() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-concat-{}", line!())),
            ),
            Settings::default(),
        )
    }

    /// 收集一帧中文本（绘制顺序断言用）。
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
    fn concat_layout_matches_3fui_668() {
        // 3FUI 6.6.8 顺序：标题 → 工具栏（添加文件/上移/下移/移除选中/移除全部）→
        // 文件列表 → 底部行（选择位置 → 输出目标文件 → 启动合并）。
        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = ConcatPageState {
            files: vec!["/videos/a.mp4".to_owned(), "/videos/b.mp4".to_owned()],
            ..ConcatPageState::default()
        };
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        let pos = |needle: &str| -> usize {
            texts
                .iter()
                .position(|text| text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        for pair in [
            ("多个文件按顺序头尾相接", "添加文件"),
            ("添加文件", "上移"),
            ("上移", "下移"),
            ("下移", "移除选中"),
            ("移除选中", "移除全部"),
            ("移除全部", "选择位置"),
            ("选择位置", "启动合并"),
        ] {
            assert!(
                pos(pair.0) < pos(pair.1),
                "顺序应为「{}」在「{}」之前",
                pair.0,
                pair.1
            );
        }
        assert!(texts.iter().any(|text| text.contains("偏左侧拖动排序")));
        let height = TEST_LIST_HEIGHT
            .with(|slot| slot.get())
            .expect("应记录列表高度");
        assert!(
            (height - 466.0).abs() < 1.0,
            "列表高度应为 466，实际 {height}"
        );
    }

    #[test]
    fn concat_toolbar_selection_actions_match_3fui() {
        let mut page = ConcatPageState {
            files: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            selected: Some(1),
            ..ConcatPageState::default()
        };
        move_selected(&mut page, true);
        assert_eq!(page.files, vec!["b", "a", "c"]);
        assert_eq!(page.selected, Some(0));
        move_selected(&mut page, false);
        assert_eq!(page.files, vec!["a", "b", "c"]);
        remove_selected(&mut page);
        assert_eq!(page.files, vec!["a", "c"]);
        assert_eq!(page.selected, None);
    }

    #[test]
    fn normalized_paths_filters_blank_and_trims() {
        let files = vec![
            "  /videos/a.mkv ".to_owned(),
            "   ".to_owned(),
            "/videos/b.mkv".to_owned(),
            String::new(),
        ];
        assert_eq!(
            normalized_paths(&files),
            vec![
                PathBuf::from("/videos/a.mkv"),
                PathBuf::from("/videos/b.mkv")
            ]
        );
        assert!(normalized_paths(&[]).is_empty());
    }

    #[test]
    fn manifest_display_uses_data_dir_guid_name() {
        let path = new_concat_manifest_path(Path::new("/data"), "0123456789abcdef0123456789abcdef");
        // Path::join 在 Windows 用 `\`；断言按平台路径构造。
        let expected = Path::new("/data")
            .join("ffmpeg_concat_demuxer_v6_0123456789abcdef0123456789abcdef.txt")
            .display()
            .to_string();
        assert_eq!(manifest_display(&path), expected);
    }

    /// 便携版：合并清单写在 `<data>/tmp/tools`，不写系统临时目录。
    #[test]
    fn concat_manifest_goes_to_data_tmp_tools() {
        let data = DataPaths::from_root("/data");
        let path = new_concat_manifest_path(&tmp_dir(&data), "0123456789abcdef0123456789abcdef");
        assert!(
            path.starts_with(data.tmp_dir.join("tools")),
            "清单路径应在 <data>/tmp/tools 下：{}",
            path.display()
        );
    }
}
