//! 准备文件页：添加文件/文件夹、排序、拖放、加入编码队列。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode, FilePickerOutcome};
use crate::native_picker::{NativePickMode, NativePickOutcome, NativePicker};
use crate::pages::queue::{bridge, QueueUiCommand};
use crate::state::{
    human_bytes, AppState, Page, PlatformBackend, PrepareSort, PreparedFile, TaskSummary,
    TaskSummaryState,
};
use crate::widgets;
use ffmpegfreeui_rs_core::preset::PresetV6;

/// 准备文件页。
/// U4b：3FUI 平铺分组（无卡片边框，内容直接铺在页面 20 padding 上）。
fn flat_group(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    add_contents(ui);
    ui.add_space(8.0);
}

/// U4b：3FUI 工具条按钮尺寸（加入编码队列 100 / 移除选中 130 / 移除全部 170）。
fn sized_button(ui: &mut egui::Ui, text: &str, width: f32, primary: bool) -> egui::Response {
    let theme = crate::theme::current(ui.ctx());
    let mut button = egui::Button::new(egui::RichText::new(text).size(theme.font_button))
        .min_size(egui::vec2(width, 32.0))
        .corner_radius(theme.corner_sm());
    if primary {
        button = button
            .fill(theme.accent)
            .stroke(egui::Stroke::NONE)
            .min_size(egui::vec2(width, 32.0));
    } else {
        button = button.fill(theme.button_bg);
    }
    ui.add(button)
}

pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    // 键盘 Delete：删除选中行。
    if state.prepared_selected.is_some() && ui.ctx().input(|i| i.key_pressed(egui::Key::Delete)) {
        remove_selected(state);
    }
    // 截图/自动化钩子：验证「准备文件 → 加入编码队列 → 引擎任务」链路。
    maybe_run_queue_demo(state, ui.ctx());
    // 系统原生文件选择器：后台线程结果轮询（非阻塞）。
    poll_native_picker(state);
    maybe_open_native_picker_demo(state, ui.ctx());
    // 「粘贴路径」剪贴板结果（Wayland 原生不支持拖拽时的替代入口）。
    handle_paste_paths(state, ui.ctx());

    widgets::page_scroll(ui, "prepare-page", |ui| {
        // Wayland 原生窗口无法接收文件管理器拖放（winit 0.30 限制），给出明确替代方式。
        if state.platform_backend == PlatformBackend::Wayland {
            flat_group(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    widgets::chip(ui, "Wayland 原生模式", theme.warning);
                    widgets::wrapped_label(
                        ui,
                        "系统不支持把文件拖进窗口（winit 0.30 的 Wayland 后端限制）。\
                         请用「浏览文件…/浏览文件夹…」或「粘贴路径」；也可在\
                         「软件设置 → 界面显示 → 窗口后端」改用 X11 后端后重启。",
                        theme.text_secondary,
                        theme.font_small,
                    );
                });
            });
            ui.add_space(8.0);
        }

        // ---- 工具条（3FUI `Panel` 857×40：按钮行限宽 857、行高 32 + 上下 4） ----
        flat_group(ui, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(0, 4))
                .show(ui, |ui| {
                    // 3FUI 工具条基准宽 857；窗口更宽时按可用宽度铺开，避免计数文本被裁切。
                    ui.set_min_width(857.0_f32.min(ui.available_width()));
                    ui.set_min_height(32.0);
                    ui.horizontal_wrapped(|ui| {
                        if sized_button(ui, "加入编码队列", 100.0, true).clicked() {
                            add_to_queue(state);
                        }
                        if sized_button(ui, "移除选中", 130.0, false).clicked() {
                            remove_selected(state);
                        }
                        if sized_button(ui, "移除全部", 170.0, false).clicked() {
                            state.prepared_files.clear();
                            state.prepared_selected = None;
                            state.info("已清空准备文件列表");
                        }
                        if widgets::secondary_button(ui, "粘贴路径").clicked() {
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                            ui.ctx().data_mut(|data| {
                                data.insert_temp(egui::Id::unique(PASTE_PENDING_KEY), true);
                            });
                        }
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new("排序：")
                                .size(theme.font_body)
                                .color(theme.text),
                        );
                        let current = state.prepare_sort;
                        let mut next = current;
                        egui::ComboBox::from_id_salt("prepare-sort")
                            .width(207.0)
                            .selected_text(current.title())
                            .show_ui(ui, |ui| {
                                widgets::apply_popup_item_visuals(
                                    ui,
                                    &crate::theme::current(ui.ctx()),
                                );
                                for sort in PrepareSort::ALL {
                                    if ui
                                        .selectable_value(&mut next, *sort, sort.title())
                                        .changed()
                                    {
                                        state.prepare_sort = *sort;
                                        sort_files(state);
                                        state.prepared_selected = None;
                                    }
                                }
                            });
                        ui.add_space(12.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "共 {} 个文件，合计 {}",
                                state.prepared_files.len(),
                                human_bytes(
                                    state
                                        .prepared_files
                                        .iter()
                                        .map(|file| file.size_bytes)
                                        .sum::<u64>()
                                )
                            ))
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                        );
                    });
                });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("添加：")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
                if widgets::secondary_button(ui, "浏览文件…").clicked() {
                    open_picker(state, FilePickerMode::OpenFiles);
                }
                if widgets::secondary_button(ui, "浏览文件夹…").clicked() {
                    open_picker(state, FilePickerMode::OpenFolder);
                }
                ui.label(
                    egui::RichText::new("支持多选文件；文件夹会递归添加")
                        .size(theme.font_small)
                        .color(theme.text_weak),
                );
            });
            egui::CollapsingHeader::new("手动输入路径")
                .id_salt("prepare-manual-paths")
                .default_open(false)
                .show(ui, |ui| {
                    // 保留文本输入作为回退方式（不放宽原功能）。
                    let available = ui.available_width();
                    if available >= 940.0 {
                        ui.horizontal(|ui| {
                            let field_width = ((available - 320.0) * 0.5).clamp(220.0, 460.0);
                            widgets::text_field(
                                ui,
                                "prepare-file-input",
                                &mut state.prepare_path_input,
                                "输入要添加的文件路径",
                                field_width,
                            );
                            if widgets::secondary_button(ui, "添加文件").clicked() {
                                add_file_by_path(state);
                            }
                            ui.add_space(8.0);
                            widgets::text_field(
                                ui,
                                "prepare-dir-input",
                                &mut state.prepare_dir_input,
                                "输入要递归添加的文件夹路径",
                                field_width,
                            );
                            if widgets::secondary_button(ui, "添加文件夹及子目录").clicked()
                            {
                                add_dir_by_path(state);
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            let field_width = (available - 130.0).clamp(160.0, 640.0);
                            widgets::text_field(
                                ui,
                                "prepare-file-input",
                                &mut state.prepare_path_input,
                                "输入要添加的文件路径",
                                field_width,
                            );
                            if widgets::secondary_button(ui, "添加文件").clicked() {
                                add_file_by_path(state);
                            }
                        });
                        ui.horizontal(|ui| {
                            let field_width = (available - 220.0).clamp(160.0, 640.0);
                            widgets::text_field(
                                ui,
                                "prepare-dir-input",
                                &mut state.prepare_dir_input,
                                "输入要递归添加的文件夹路径",
                                field_width,
                            );
                            if widgets::secondary_button(ui, "添加文件夹及子目录").clicked()
                            {
                                add_dir_by_path(state);
                            }
                        });
                    }
                });
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(
                    "也可以把文件直接拖进窗口任意位置追加；列表选中行后按 Delete 删除。",
                )
                .size(theme.font_small)
                .color(theme.text_weak),
            );
        });
        ui.add_space(10.0);

        // ---- 文件表格 ----
        flat_group(ui, |ui| {
            widgets::section_title(ui, "待处理文件");
            if state.prepared_files.is_empty() {
                ui.add_space(12.0);
                widgets::wrapped_label(
                    ui,
                    "列表为空：点「浏览文件…」选择，或把文件拖进窗口。",
                    theme.text_secondary,
                    theme.font_body,
                );
            } else {
                let columns = [
                    widgets::TableColumn::initial("文件名", 300.0),
                    widgets::TableColumn::remainder("路径"),
                    widgets::TableColumn::fixed("后缀", 70.0),
                    widgets::TableColumn::fixed("大小", 100.0),
                ];
                let row_height = theme.table_row_height;
                let selected = state.prepared_selected;
                let mut new_selected = selected;
                let mut opened: Option<usize> = None;
                let outcome = widgets::dyn_table(
                    ui,
                    "prepare-files",
                    &columns,
                    state.prepared_files.len(),
                    row_height,
                    selected,
                    |index, row| {
                        let Some(file) = state.prepared_files.get(index) else {
                            return;
                        };
                        let name = file.name.clone();
                        let path = file.path_display();
                        let ext = file.ext_upper.clone();
                        let size = file.size_text();
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&name).size(theme.font_body))
                                    .truncate(),
                            );
                        });
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&path)
                                        .size(theme.font_small)
                                        .color(theme.text_secondary),
                                )
                                .truncate(),
                            );
                        });
                        row.col(|ui| {
                            ui.label(
                                egui::RichText::new(&ext)
                                    .size(theme.font_small)
                                    .color(theme.text_secondary),
                            );
                        });
                        row.col(|ui| {
                            ui.label(
                                egui::RichText::new(&size)
                                    .size(theme.font_small)
                                    .color(theme.text),
                            );
                        });
                    },
                );
                if let Some(index) = outcome.clicked.or(outcome.keyboard_move) {
                    new_selected = Some(index);
                }
                // Enter/Space 主操作与双击同义（选中的同时提示当前文件）。
                if let Some(index) = outcome.double_clicked.or(outcome.activated) {
                    new_selected = Some(index);
                    opened = Some(index);
                }
                state.prepared_selected = new_selected;
                if let Some(index) = opened {
                    if let Some(file) = state.prepared_files.get(index) {
                        state.info(format!("已选中：{}", file.path_display()));
                    }
                }
            }
        });
        ui.add_space(10.0);

        flat_group(ui, |ui| {
            widgets::section_title(ui, "使用说明");
            let drop_line = if state.platform_backend == PlatformBackend::Wayland {
                "Wayland 原生模式不能整页拖放；可用「浏览文件…」「粘贴路径」，或切到 X11 后端后重启。"
            } else {
                "支持整页拖放；文件夹递归时会跳过隐藏文件与系统保留目录。"
            };
            for line in [
                drop_line,
                "「加入编码队列」会使用当前预设（参数面板中的设置）为每个文件创建任务，可在编码队列页查看进度。",
                "排序下拉会清空当前选中行。",
            ] {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("•")
                            .size(theme.font_small)
                            .color(theme.accent),
                    );
                    widgets::wrapped_label(ui, line, theme.text_secondary, theme.font_small);
                });
            }
        });
    });

    // 内置文件/文件夹选择器（状态保存在 AppState，跨帧保持打开）。
    render_file_picker(state, ui.ctx());
}

/// 「粘贴路径」等待剪贴板内容的临时标记。
const PASTE_PENDING_KEY: &str = "ffmpegfreeui-rs-prepare-paste-pending";

/// 剪贴板粘贴：把多行文本解析为路径（支持引号、`file://` URI、空行去重）。
fn clipboard_paths(text: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim().trim_matches('"').trim_matches('\'').trim();
        if line.is_empty() {
            continue;
        }
        let path = match line.strip_prefix("file://") {
            Some(rest) => PathBuf::from(rest),
            None => PathBuf::from(line),
        };
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// 处理「粘贴路径」的剪贴板结果（egui 的 Paste 事件在按下按钮后的下一帧到达）。
fn handle_paste_paths(state: &mut AppState, ctx: &egui::Context) {
    let pending = ctx
        .data(|data| data.get_temp::<bool>(egui::Id::unique(PASTE_PENDING_KEY)))
        .unwrap_or(false);
    if !pending {
        return;
    }
    let pasted = ctx.input(|input| {
        input.events.iter().find_map(|event| match event {
            egui::Event::Paste(text) => Some(text.clone()),
            _ => None,
        })
    });
    if let Some(text) = pasted {
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::unique(PASTE_PENDING_KEY), false);
        });
        add_paths_from_text(state, &text);
    }
}

/// 从剪贴板文本添加文件/递归添加文件夹。
fn add_paths_from_text(state: &mut AppState, text: &str) {
    let paths = clipboard_paths(text);
    let before = state.prepared_files.len();
    let mut folders = 0usize;
    let mut invalid = 0usize;
    for path in paths {
        if path.is_dir() {
            folders += 1;
            let mut files = Vec::new();
            collect_files(&path, &mut files, 0);
            for file in files {
                append_file(state, file);
            }
        } else if path.is_file() {
            append_file(state, path);
        } else {
            invalid += 1;
        }
    }
    sort_files(state);
    let added = state.prepared_files.len() - before;
    if added == 0 {
        state.error(format!(
            "剪贴板中没有可添加的文件/文件夹（{invalid} 个路径无效）"
        ));
    } else if folders > 0 {
        state.info(format!(
            "已从剪贴板添加 {added} 个文件（含 {folders} 个文件夹）"
        ));
    } else {
        state.info(format!("已从剪贴板添加 {added} 个文件"));
    }
}

/// 去重追加单个文件到准备列表。
fn append_file(state: &mut AppState, path: PathBuf) {
    if !state
        .prepared_files
        .iter()
        .any(|existing| existing.path == path)
    {
        state.prepared_files.push(PreparedFile::from_path(path));
    }
}

/// 添加文件（路径输入）。
fn add_file_by_path(state: &mut AppState) {
    let text = state.prepare_path_input.trim().to_owned();
    if text.is_empty() {
        state.error("请输入要添加的文件路径");
        return;
    }
    let path = PathBuf::from(text);
    if !path.is_file() {
        state.error(format!("文件不存在或不是普通文件：{}", path.display()));
        return;
    }
    push_file(state, path);
    state.prepare_path_input.clear();
}

/// 递归添加文件夹。
fn add_dir_by_path(state: &mut AppState) {
    let text = state.prepare_dir_input.trim().to_owned();
    if text.is_empty() {
        state.error("请输入要添加的文件夹路径");
        return;
    }
    let dir = PathBuf::from(text);
    if !dir.is_dir() {
        state.error(format!("文件夹不存在：{}", dir.display()));
        return;
    }
    let mut files = Vec::new();
    collect_files(&dir, &mut files, 0);
    let added = merge_prepared_files(state, files);
    state.info(format!("已从文件夹添加 {added} 个文件（跳过隐藏/系统项）"));
    state.prepare_dir_input.clear();
}

/// 打开文件/文件夹选择器：默认使用系统原生对话框（KDE Dolphin/GNOME/Windows 资源管理器），
/// 仅在显式设置 `FFMPEGFREEUI_RS_INTERNAL_PICKER=1` 或原生不可用时降级到内置选择器。
fn open_picker(state: &mut AppState, mode: FilePickerMode) {
    if std::env::var_os("FFMPEGFREEUI_RS_INTERNAL_PICKER").is_some() {
        open_picker_at(state, mode, FilePicker::default_start_dir());
        return;
    }
    if state.native_picker.is_some() {
        state.info("系统文件选择器已打开，请先完成或取消当前对话框");
        return;
    }
    let native_mode = match mode {
        FilePickerMode::OpenFiles => NativePickMode::Files,
        FilePickerMode::OpenFolder => NativePickMode::Folder,
    };
    let start_dir = std::env::current_dir()
        .ok()
        .or_else(|| Some(state.data.root.clone()));
    match NativePicker::open(native_mode, start_dir) {
        Ok(picker) => state.native_picker = Some(picker),
        Err(error) => state.error(format!(
            "无法打开系统文件选择器：{error}（可设置 FFMPEGFREEUI_RS_INTERNAL_PICKER=1 使用内置选择器）"
        )),
    }
}

/// 轮询系统原生选择器结果（每帧调用，非阻塞）。
fn poll_native_picker(state: &mut AppState) {
    let Some(picker) = state.native_picker.take() else {
        return;
    };
    match picker.poll() {
        None => state.native_picker = Some(picker),
        Some(NativePickOutcome::Picked(paths)) => apply_native_picked(state, picker.mode(), paths),
        Some(NativePickOutcome::Cancelled) => {}
        Some(NativePickOutcome::Failed(error)) => state.error(format!(
            "系统文件选择器失败：{error}（可设置 FFMPEGFREEUI_RS_INTERNAL_PICKER=1 使用内置选择器）"
        )),
    }
}

/// 应用系统选择器结果：文件夹递归收集，文件直接追加（去重 + 排序）。
fn apply_native_picked(state: &mut AppState, mode: NativePickMode, paths: Vec<PathBuf>) {
    let mut files: Vec<PathBuf> = Vec::new();
    match mode {
        NativePickMode::Files => {
            for path in paths {
                if path.is_file() {
                    files.push(path);
                }
            }
        }
        NativePickMode::Folder => {
            for dir in paths {
                if dir.is_dir() {
                    let mut collected = Vec::new();
                    collect_files(&dir, &mut collected, 0);
                    files.extend(collected);
                }
            }
        }
    }
    let added = merge_prepared_files(state, files);
    match mode {
        NativePickMode::Files => {
            if added > 0 {
                state.info(format!("已从系统文件选择器添加 {added} 个文件"));
            } else {
                state.error("未添加文件（所选路径不是普通文件或已存在）");
            }
        }
        NativePickMode::Folder => {
            if added > 0 {
                state.info(format!(
                    "已从系统文件选择器添加 {added} 个文件（递归文件夹）"
                ));
            } else {
                state.error("文件夹中没有可添加的文件（或已存在）");
            }
        }
    }
}

/// 截图钩子：`FFMPEGFREEUI_RS_NATIVE_PICKER_DEMO=1` 时自动打开一次系统选择器（供桌面截图验收）。
fn maybe_open_native_picker_demo(state: &mut AppState, ctx: &egui::Context) {
    if !std::env::var("FFMPEGFREEUI_RS_NATIVE_PICKER_DEMO").is_ok_and(|value| value.trim() == "1") {
        return;
    }
    let key = egui::Id::unique("ffmpegfreeui-rs-native-picker-demo-opened");
    if ctx.data(|data| data.get_temp::<bool>(key)).unwrap_or(false) {
        return;
    }
    ctx.data_mut(|data| data.insert_temp(key, true));
    if state.native_picker.is_some() {
        return;
    }
    let start_dir = std::env::current_dir().ok();
    match NativePicker::open(NativePickMode::Files, start_dir) {
        Ok(picker) => state.native_picker = Some(picker),
        Err(error) => state.error(format!("无法打开系统文件选择器：{error}")),
    }
}

/// 从指定目录打开内置选择器。
fn open_picker_at(state: &mut AppState, mode: FilePickerMode, start_dir: PathBuf) {
    if state.file_picker.is_some() {
        return;
    }
    state.file_picker =
        Some(FilePicker::new(mode, start_dir).with_data_dir(state.data.root.clone()));
}

/// 渲染选择器并消费结果（在 prepare 页 render 末尾调用）。
fn render_file_picker(state: &mut AppState, ctx: &egui::Context) {
    // 截图演示钩子：FFMPEGFREEUI_RS_PICKER_DEMO=1 时自动打开一次文件选择器。
    if state.file_picker.is_none() && picker_demo_active() && !picker_demo_consumed(ctx) {
        mark_picker_demo_consumed(ctx);
        open_picker_at(state, FilePickerMode::OpenFiles, picker_demo_start_dir());
    }

    let Some(mut picker) = state.file_picker.take() else {
        return;
    };
    match picker.show(ctx, &state.theme) {
        FilePickerAction::Open => state.file_picker = Some(picker),
        FilePickerAction::Cancelled => {}
        FilePickerAction::Confirmed(outcome) => apply_picker_outcome(state, outcome),
    }
}

/// 演示钩子是否开启。
fn picker_demo_active() -> bool {
    std::env::var("FFMPEGFREEUI_RS_PICKER_DEMO").is_ok_and(|value| value.trim() == "1")
}

/// 演示钩子只自动打开一次（取消后不会每帧重新弹出）。
fn picker_demo_consumed(ctx: &egui::Context) -> bool {
    ctx.data(|data| {
        data.get_temp::<bool>(egui::Id::unique("ffmpegfreeui-rs-file-picker-demo-opened"))
            .unwrap_or(false)
    })
}

/// 标记演示钩子已打开。
fn mark_picker_demo_consumed(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.insert_temp(
            egui::Id::unique("ffmpegfreeui-rs-file-picker-demo-opened"),
            true,
        );
    });
}

/// 演示选择器的默认目录：优先截图目录，保证列表里有内容。
fn picker_demo_start_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FFMPEGFREEUI_RS_PICKER_DEMO_DIR") {
        let dir = PathBuf::from(dir);
        if dir.is_dir() {
            return dir;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let docs = cwd.join("docs/screenshots");
        if docs.is_dir() {
            return docs;
        }
    }
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/screenshots");
    if docs.is_dir() {
        return docs;
    }
    FilePicker::default_start_dir()
}

/// 合并文件到准备列表（去重 + 重新排序），返回实际新增数量。
fn merge_prepared_files(state: &mut AppState, files: impl IntoIterator<Item = PathBuf>) -> usize {
    let before = state.prepared_files.len();
    for file in files {
        if !state
            .prepared_files
            .iter()
            .any(|existing| existing.path == file)
        {
            state.prepared_files.push(PreparedFile::from_path(file));
        }
    }
    let added = state.prepared_files.len() - before;
    sort_files(state);
    added
}

/// 应用选择器结果：文件追加文件，文件夹递归收集后追加。
fn apply_picker_outcome(state: &mut AppState, outcome: FilePickerOutcome) {
    match outcome.mode {
        FilePickerMode::OpenFiles => {
            let files = outcome
                .paths
                .into_iter()
                .filter(|path| path.is_file())
                .collect::<Vec<_>>();
            let added = merge_prepared_files(state, files);
            if added == 0 {
                state.info("所选文件已在准备列表中");
            } else {
                state.info(format!("已通过浏览添加 {added} 个文件"));
            }
        }
        FilePickerMode::OpenFolder => {
            let Some(dir) = outcome.paths.into_iter().next() else {
                state.error("未选择文件夹");
                return;
            };
            if !dir.is_dir() {
                state.error(format!("文件夹不存在：{}", dir.display()));
                return;
            }
            let mut files = Vec::new();
            collect_files(&dir, &mut files, 0);
            let added = merge_prepared_files(state, files);
            state.info(format!("已从文件夹添加 {added} 个文件（跳过隐藏/系统项）"));
        }
    }
}

/// 递归收集文件（跳过隐藏项与系统目录；深度上限 32 防符号链接环）。
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 32 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.') {
            continue;
        }
        if name_text.eq_ignore_ascii_case("System Volume Information")
            || name_text.eq_ignore_ascii_case("$RECYCLE.BIN")
        {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_files(&path, out, depth + 1);
        } else if file_type.is_file() {
            out.push(path);
        }
    }
}

/// 按当前排序方式排序。
fn sort_files(state: &mut AppState) {
    match state.prepare_sort {
        PrepareSort::ListAsc => {}
        PrepareSort::ListDesc => state.prepared_files.reverse(),
        PrepareSort::SizeAsc => state.prepared_files.sort_by_key(|file| file.size_bytes),
        PrepareSort::SizeDesc => state
            .prepared_files
            .sort_by_key(|file| std::cmp::Reverse(file.size_bytes)),
    }
}

/// 追加单个文件（去重）。
fn push_file(state: &mut AppState, path: PathBuf) {
    if state
        .prepared_files
        .iter()
        .any(|existing| existing.path == path)
    {
        state.info(format!("文件已在列表中：{}", path.display()));
        return;
    }
    state.info(format!("已添加：{}", path.display()));
    state.prepared_files.push(PreparedFile::from_path(path));
    sort_files(state);
}

/// 移除选中文件。
fn remove_selected(state: &mut AppState) {
    let Some(index) = state.prepared_selected else {
        return;
    };
    if index < state.prepared_files.len() {
        let removed = state.prepared_files.remove(index);
        state.info(format!("已移除：{}", removed.name));
        state.prepared_selected = if state.prepared_files.is_empty() {
            None
        } else {
            Some(index.min(state.prepared_files.len() - 1))
        };
    }
}

/// 用当前预设把准备文件变成队列任务。
///
/// 正常运行时通过 [`QueueUiCommand::AddPresetFiles`] 交给 app 侧桥接层（真正创建引擎任务）；
/// 仅在没有安装引擎桥的预览/演示环境才退化为本地占位任务（否则会出现
/// 「待处理文件消失但队列没有任务」的用户可见缺陷）。
fn add_to_queue(state: &mut AppState) {
    let command = match queue_command_for_prepared(&state.prepared_files, &state.preset) {
        Ok(command) => command,
        Err(message) => {
            state.error(message);
            return;
        }
    };
    let count = state.prepared_files.len();
    match bridge() {
        Some(bridge) => {
            bridge.send(command);
            state.info(format!("已提交 {count} 个任务到编码队列（使用当前预设）"));
        }
        None => {
            add_placeholder_tasks(state);
            state.info(format!(
                "已加入编码队列：{count} 个任务（未连接编码引擎，仅本地预览）"
            ));
        }
    }
    state.prepared_files.clear();
    state.prepared_selected = None;
    state.navigate(Page::Queue);
}

/// 把准备文件列表转换为带当前预设的队列命令（纯函数，便于回归测试）。
fn queue_command_for_prepared(
    files: &[PreparedFile],
    preset: &PresetV6,
) -> Result<QueueUiCommand, String> {
    if files.is_empty() {
        return Err("准备文件列表为空：请先添加文件".to_owned());
    }
    let paths: Vec<String> = files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    let preset_json =
        serde_json::to_string(preset).map_err(|error| format!("预设序列化失败：{error}"))?;
    Ok(QueueUiCommand::AddPresetFiles { paths, preset_json })
}

/// 无引擎桥时的本地占位任务（仅用于浏览队列页；不参与编码）。
fn add_placeholder_tasks(state: &mut AppState) {
    for file in &state.prepared_files {
        state.queue.push(TaskSummary {
            name: file.name.clone(),
            state: TaskSummaryState::Pending,
            progress: 0.0,
            speed: "—".to_owned(),
            output_size: "—".to_owned(),
            estimated_size: "—".to_owned(),
            quality: "—".to_owned(),
            bitrate: "—".to_owned(),
            remaining: "—".to_owned(),
            latest_log: None,
        });
    }
}

/// 截图/自动化钩子：`FFMPEGFREEUI_RS_PREPARE_QUEUE_DEMO=1` 时注入演示文件并执行一次
/// 「加入编码队列」，用于端到端验证队列链路（正常运行时环境变量不存在，逻辑不触发）。
fn maybe_run_queue_demo(state: &mut AppState, ctx: &egui::Context) {
    if std::env::var_os("FFMPEGFREEUI_RS_PREPARE_QUEUE_DEMO").is_none() {
        return;
    }
    let flag = egui::Id::unique("prepare-queue-demo-ran");
    if ctx
        .data(|data| data.get_temp::<bool>(flag))
        .unwrap_or(false)
    {
        return;
    }
    ctx.data_mut(|data| data.insert_temp(flag, true));
    if state.prepared_files.is_empty() {
        let dir = std::env::var_os("FFMPEGFREEUI_RS_PREPARE_QUEUE_DEMO_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        // 优先使用演示目录中的真实媒体文件（截图/端到端验证时队列任务可真正完成），
        // 没有媒体文件时退回仓库内截图（仅用于验证「加入队列」链路）。
        let mut media: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.is_file()
                            && matches!(
                                path.extension()
                                    .and_then(|ext| ext.to_str())
                                    .map(|ext| ext.to_ascii_lowercase())
                                    .as_deref(),
                                Some("mp4" | "mkv" | "mov" | "webm" | "avi" | "ts")
                            )
                    })
                    .collect()
            })
            .unwrap_or_default();
        media.sort();
        media.truncate(3);
        for path in media {
            state.prepared_files.push(PreparedFile::from_path(path));
        }
        if state.prepared_files.is_empty() {
            for relative in [
                "docs/screenshots/page-start.png",
                "docs/screenshots/page-queue.png",
                "docs/screenshots/page-tools.png",
            ] {
                let path = dir.join(relative);
                if path.is_file() {
                    state.prepared_files.push(PreparedFile::from_path(path));
                }
            }
        }
    }
    if state.prepared_files.is_empty() {
        state.error("演示失败：未找到演示文件（可设置 FFMPEGFREEUI_RS_PREPARE_QUEUE_DEMO_DIR）");
        return;
    }
    // 默认预设未选择编码器时，演示改用本机可用的内置预设(SVT-AV1)并补 mkv 容器，
    // 让端到端验证里的任务能真正开始编码而不是因「未选择编码器」立即报错。
    if state.preset.video_encoder_codec.is_empty() {
        if let Some((_, mut preset)) = ffmpegfreeui_rs_core::preset::builtin::builtin_presets()
            .into_iter()
            .find(|(name, _)| name.contains("SVT-AV1"))
        {
            preset.output_container = "mkv".to_owned();
            state.preset = preset;
        }
    }
    sort_files(state);
    add_to_queue(state);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 系统原生选择器结果应用：文件去重追加、单选文件夹递归收集。
    #[test]
    fn native_picker_results_are_merged_into_prepared_list() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-native-pick-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("子目录")).expect("创建测试目录");
        let a = root.join("a.mp4");
        let b = root.join("b.mkv");
        let nested = root.join("子目录/c.mp4");
        for path in [&a, &b, &nested] {
            std::fs::write(path, b"x").expect("写测试文件");
        }
        let mut state = AppState::new(DataPaths::from_root(root.join("data")), Settings::default());

        apply_native_picked(
            &mut state,
            NativePickMode::Files,
            vec![a.clone(), b.clone(), root.join("不存在.mp4")],
        );
        assert_eq!(state.prepared_files.len(), 2, "应忽略不存在的文件");
        // 重复选择不应产生重复条目。
        apply_native_picked(&mut state, NativePickMode::Files, vec![a.clone()]);
        assert_eq!(state.prepared_files.len(), 2);

        apply_native_picked(
            &mut state,
            NativePickMode::Folder,
            vec![root.join("子目录")],
        );
        assert!(
            state.prepared_files.iter().any(|file| file.path == nested),
            "文件夹应递归收集子文件"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 剪贴板粘贴路径：支持多行、首尾空白/引号、`file://` URI 与空行。
    #[test]
    fn clipboard_paths_parses_lines_quotes_and_uris() {
        let text = "  /videos/a.mp4  \n\"/videos/带 空格.mkv\"\n\nfile:///videos/c.mov\n";
        let paths = clipboard_paths(text);
        assert_eq!(paths.len(), 3, "应解析出 3 条路径：{paths:?}");
        assert_eq!(paths[0], PathBuf::from("/videos/a.mp4"));
        assert_eq!(paths[1], PathBuf::from("/videos/带 空格.mkv"));
        assert_eq!(paths[2], PathBuf::from("/videos/c.mov"));
    }

    #[test]
    fn clipboard_paths_ignores_blank_and_dedups() {
        let text = "\n\n/a.mp4\n/a.mp4\n   \n";
        assert_eq!(clipboard_paths(text), vec![PathBuf::from("/a.mp4")]);
    }
    use ffmpegfreeui_rs_core::preset::PresetV6;

    fn prepared(path: &str) -> PreparedFile {
        PreparedFile::from_path(PathBuf::from(path))
    }

    /// 回归（用户反馈）：准备文件页「加入编码队列」必须生成带当前预设的
    /// `AddPresetFiles` 命令（由 app 侧桥接层真正建任务），而不是只写 UI 本地占位状态。
    #[test]
    fn queue_command_carries_preset_and_all_paths() {
        let preset = PresetV6 {
            output_container: "mkv".to_owned(),
            video_encoder_codec: "libsvtav1".to_owned(),
            ..PresetV6::default()
        };
        let files = vec![
            prepared("/videos/输入 一.mp4"),
            prepared("/videos/输入 二.mkv"),
        ];
        let command = queue_command_for_prepared(&files, &preset).expect("应生成队列命令");
        match command {
            QueueUiCommand::AddPresetFiles { paths, preset_json } => {
                assert_eq!(paths.len(), 2);
                assert!(paths[0].contains("输入 一.mp4"));
                let parsed: PresetV6 =
                    serde_json::from_str(&preset_json).expect("预设 JSON 可解析");
                assert_eq!(parsed, preset);
            }
            other => panic!("期望 AddPresetFiles，实际：{other:?}"),
        }
    }

    #[test]
    fn queue_command_empty_file_list_is_rejected() {
        assert!(queue_command_for_prepared(&[], &PresetV6::default()).is_err());
    }
}
