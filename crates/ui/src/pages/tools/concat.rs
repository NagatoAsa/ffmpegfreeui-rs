//! 合并工具页（对齐 3FUI `Form_v6_集成工具_合并`）。
//!
//! 文件列表（按拼接顺序）→ 输出文件（初始为空）→「启动合并」：按 3FUI 校验
//!（≥2 个文件、文件存在、输出非空、输出目录存在）后生成 GUID concat 清单并只加入
//! 编码队列（不自动调度）。清单文件名 `ffmpeg_concat_demuxer_v6_<GUID>.txt`，
//! 写在本程序数据目录（3FUI 为程序目录）。

use std::path::{Path, PathBuf};

use eframe::egui;
use ffmpegfreeui_rs_core::tools::concat::{
    build_concat_command, build_concat_list, check_consistency, new_concat_manifest_path,
    new_manifest_id, validate_concat_request,
};
use ffmpegfreeui_rs_core::tools::tool_task_name;

use crate::pages::tools::{
    editable_paths, host, path_row_with_picker, status_line, submit_queue_with_files,
    take_dropped_paths, ExtraFile,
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

/// 渲染合并页。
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

    super::flat_group(ui, |ui| {
        widgets::section_title(ui, "输入文件（按拼接顺序）");
        editable_paths(ui, "concat-files", "文件列表", &mut page.files, 200.0);
    });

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
        if widgets::primary_button(ui, "启动合并").clicked() {
            page.problems.clear();
            let files = normalized_paths(&page.files);
            let output = PathBuf::from(page.output.trim());
            if let Err(error) = validate_concat_request(&files, &output) {
                page.status = error
                    .to_string()
                    .trim_start_matches("参数无效：")
                    .to_owned();
                return;
            }
            let manifest = new_concat_manifest_path(&app.data.root, new_manifest_id());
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
        widgets::wrapped_label(
            ui,
            "合并只加入编码队列，不会自动开始（不参与自动调度）。",
            theme.text_weak,
            theme.font_small,
        );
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
}
