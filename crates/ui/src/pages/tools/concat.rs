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
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::tools::concat::check_consistency;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::tools::concat::{
    build_concat_command, build_concat_list, new_concat_manifest_path, new_manifest_id,
    validate_concat_request,
};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::tools::tool_task_name;

#[cfg(not(target_arch = "wasm32"))]
use crate::pages::tools::{ExtraFile, submit_queue_with_files, tmp_dir};
#[cfg(target_arch = "wasm32")]
use crate::pages::tools::{ServerToolRequest, submit_server_tool};
use crate::pages::tools::{
    ToolsHost, action_disabled_reason, host, is_probe_pending, record_action_anchor, record_anchor,
    status_line, take_dropped_paths,
};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

/// 底栏两侧按钮宽（3FUI：选择位置 100 / 启动合并 100）。
const CONCAT_FOOTER_BUTTON_WIDTH: f32 = 100.0;
/// 底栏按钮与输出框之间的间距。
const CONCAT_FOOTER_GAP: f32 = 10.0;
/// 输出框最小可读宽度；更窄时由 `horizontal_wrapped` 把尾部按钮换到下一行。
const CONCAT_FOOTER_FIELD_MIN_WIDTH: f32 = 120.0;
/// 工具栏按钮/说明间距与「一致性校验…」按钮宽度（与 3FUI 工具行口径一致）。
const CONCAT_TOOLBAR_GAP: f32 = 10.0;
const CONCAT_CONSISTENCY_BUTTON_WIDTH: f32 = 116.0;
/// 工具栏说明保留的最小可折行宽度；低于它时整项换到下一行。
const CONCAT_TOOLBAR_NOTE_MIN_WIDTH: f32 = 96.0;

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
    /// 正在双击行内编辑的路径行（None = 只读展示）。
    pub editing: Option<usize>,
    /// 编辑缓冲；与 `files[editing]` 同步提交。
    pub edit_buffer: String,
    /// 行拖拽重排起点（跨帧保存到释放）。
    pub drag_from: Option<usize>,
    /// 次级“一致性校验”窗口的显隐。
    pub consistency_open: bool,
    /// Web 端远程文件选择器（`FilePicker`；原生不使用）。
    pub web_picker: Option<crate::file_picker::FilePicker>,
    /// Web 端选择器目标（添加文件/选择输出目录）。
    pub web_picker_target: Option<ConcatPickerTarget>,
    /// Web 端一致性校验正在等待异步探测结果（下一帧重试）。
    pub web_consistency_pending: bool,
}

/// Web 端合并页文件选择器目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConcatPickerTarget {
    /// 添加输入文件（媒体根多选）。
    AddFiles,
    /// 选择输出所在目录（保存在该目录下 `concat_output.mkv`）。
    OutputDir,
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

/// 底栏输出框宽度：宽窗填满两侧固定按钮之外的剩余宽度；
/// 窄窗保持最小可读宽度，尾部按钮由外层换行，避免横向溢出。
fn footer_field_width(content_width: f32) -> f32 {
    (content_width - 2.0 * CONCAT_FOOTER_BUTTON_WIDTH - 2.0 * CONCAT_FOOTER_GAP)
        .max(CONCAT_FOOTER_FIELD_MIN_WIDTH)
}

/// 流式单行项槽：在 `horizontal_wrapped` 中预留明确宽度，避免内部 `scope` 控件绕过换行判断。
fn flow_slot<R>(ui: &mut egui::Ui, width: f32, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let width = width.max(1.0);
    ui.allocate_ui_with_layout(
        egui::vec2(width, 32.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            add_contents(ui)
        },
    )
    .inner
}

// 测试用：列表高度（线程局部，避免与并行渲染互覆盖）。
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_LIST_HEIGHT: std::cell::Cell<Option<f32>> =
        const { std::cell::Cell::new(None) };
    static TEST_CONTENT_RECT: std::cell::Cell<Option<egui::Rect>> =
        const { std::cell::Cell::new(None) };
    static TEST_TABLE_RECT: std::cell::Cell<Option<egui::Rect>> =
        const { std::cell::Cell::new(None) };
    static TEST_FOOTER_RECTS: std::cell::RefCell<[Option<egui::Rect>; 3]> =
        const { std::cell::RefCell::new([None, None, None]) };
}

/// 3FUI `MB_上移` / `MB_下移`：移动当前选中行并保持选中。
fn move_selected(page: &mut ConcatPageState, up: bool) {
    page.editing = None;
    page.edit_buffer.clear();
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
    page.editing = None;
    page.edit_buffer.clear();
    if let Some(index) = page.selected.filter(|index| *index < page.files.len()) {
        page.files.remove(index);
        page.selected = None;
    }
}

/// 可选的一致性校验（项目扩展，主界面只保留紧凑次级入口；结果显示在独立窗口）。
fn run_consistency_check(page: &mut ConcatPageState) {
    let host = host();
    run_consistency_check_with(page, host.as_deref());
}

fn run_consistency_check_with(page: &mut ConcatPageState, host: Option<&dyn ToolsHost>) {
    page.problems.clear();
    let paths = normalized_paths(&page.files);
    if paths.len() < 2 {
        page.problems.push("合并至少需要两个文件".to_owned());
        page.status = "合并至少需要两个文件".to_owned();
        return;
    }
    let Some(host) = host else {
        page.problems
            .push("工具运行器不可用，暂时不能用 ffprobe 做一致性校验".to_owned());
        page.status = "一致性校验未执行".to_owned();
        return;
    };
    let mut infos = Vec::with_capacity(paths.len());
    for path in &paths {
        match host.probe_media(FfmpegFeature::Concat, path) {
            Ok(info) => infos.push(info),
            Err(error) if is_probe_pending(&error) => {
                // Web: sync probe cache miss -> async request in flight; retry next frame.
                page.status = "正在读取媒体信息…".to_owned();
                page.web_consistency_pending = true;
                return;
            }
            Err(error) => {
                page.web_consistency_pending = false;
                page.problems = vec![format!("{}：{error}", path.display())];
                page.status = "一致性校验发现问题".to_owned();
                return;
            }
        }
    }
    page.web_consistency_pending = false;
    page.problems = check_consistency(&infos);
    page.status = if page.problems.is_empty() {
        "一致性校验通过".to_owned()
    } else {
        "一致性校验发现问题".to_owned()
    };
}

/// 行拖排/工具栏上移下移共用：把 from 行移动到 to，并保持选中移动项、退出编辑态。
fn reorder_row(page: &mut ConcatPageState, from: usize, to: usize) -> bool {
    if from == to || from >= page.files.len() || to >= page.files.len() {
        return false;
    }
    let item = page.files.remove(from);
    page.files.insert(to, item);
    page.selected = Some(to);
    page.editing = None;
    page.edit_buffer.clear();
    true
}

/// 提交行内路径编辑；保留精确用户输入（是否可用由启动合并时的校验决定）。
fn commit_path_edit(page: &mut ConcatPageState, text: &str) {
    if let Some(index) = page.editing
        && let Some(slot) = page.files.get_mut(index)
    {
        *slot = text.to_owned();
    }
}

/// 渲染合并页（3FUI 6.6.8 `Form_v6_集成工具_合并` 结构）。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut ConcatPageState) {
    let theme = theme::current(ui.ctx());
    let web_block = action_disabled_reason(app);
    let web_blocked = web_block.is_some();
    let web_reason = web_block.clone().unwrap_or_default();

    // Web: consistency check waiting on the async probe cache -> retry each frame.
    if page.web_consistency_pending {
        run_consistency_check(page);
    }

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

    // 合并页内容占满工具页内容区（工具页外层已有 20px 内边距）；与滚动条的间距由
    // 全局 `bar_inner_margin` 统一提供，不再额外加本页右留白。
    egui::Frame::NONE.show(ui, |ui| {
            #[cfg(test)]
            {
                TEST_CONTENT_RECT.with(|slot| {
                    slot.set(Some(egui::Rect::from_min_size(
                        ui.cursor().min,
                        egui::vec2(ui.available_width(), ui.available_height()),
                    )));
                });
                TEST_TABLE_RECT.with(|slot| slot.set(None));
                TEST_FOOTER_RECTS.with(|slot| *slot.borrow_mut() = [None, None, None]);
            }

            // 页标题 + 说明同行（3FUI 单个 HtmlColorLabel）。
            super::page_title(
                ui,
                "多个文件按顺序头尾相接",
                "如果你的需求不是这个，那么你可能需要的是混流。",
            );
            ui.add_space(6.0);

            // 3FUI `Panel1` 工具栏：添加文件 100 / 上移 60 / 下移 60 / 移除选中 100 / 移除全部 100 + 说明 Fill。
            super::tool_row(ui, |ui| {
                let add_files_clicked = flow_slot(ui, 100.0, |ui| {
                    super::tone_button(ui, "添加文件", widgets::ButtonTone::Positive, 100.0)
                });
                record_anchor(add_files_clicked.rect, "tools.concat.add_files");
                let add_files_clicked = add_files_clicked.clicked();
                #[cfg(target_arch = "wasm32")]
                if add_files_clicked {
                    page.web_picker_target = Some(ConcatPickerTarget::AddFiles);
                    crate::pages::tools::open_remote_picker(
                        &mut page.web_picker,
                        crate::file_picker::FilePickerMode::OpenFiles,
                    );
                }
                if let Some(paths) = crate::native_picker::pick_paths(
                    ui.ctx(),
                    egui::Id::unique("tools-concat-add-files"),
                    crate::native_picker::FallbackPickKind::Files,
                    "添加要合并的文件",
                    &[("所有文件", &["*"])],
                    None,
                    None,
                    add_files_clicked,
                ) {
                    page.editing = None;
                    page.edit_buffer.clear();
                    for path in paths {
                        let text = path.to_string_lossy().into_owned();
                        if !page.files.contains(&text) {
                            page.files.push(text);
                        }
                    }
                }
                if flow_slot(ui, 60.0, |ui| {
                    super::tone_button(ui, "上移", widgets::ButtonTone::Move, 60.0)
                })
                .clicked()
                {
                    move_selected(page, true);
                }
                if flow_slot(ui, 60.0, |ui| {
                    super::tone_button(ui, "下移", widgets::ButtonTone::Move, 60.0)
                })
                .clicked()
                {
                    move_selected(page, false);
                }
                if flow_slot(ui, 100.0, |ui| {
                    super::tone_button(ui, "移除选中", widgets::ButtonTone::Danger, 100.0)
                })
                .clicked()
                {
                    remove_selected(page);
                }
                if flow_slot(ui, 100.0, |ui| {
                    super::tone_button(ui, "移除全部", widgets::ButtonTone::Danger, 100.0)
                })
                .clicked()
                {
                    page.files.clear();
                    page.selected = None;
                    page.editing = None;
                    page.edit_buffer.clear();
                    page.drag_from = None;
                }
                let note = "偏左侧拖动排序，偏右侧框选";
                let full_note_width = ui
                    .painter()
                    .layout_no_wrap(
                        note.to_owned(),
                        egui::FontId::proportional(theme.font_small),
                        theme.text_weak,
                    )
                    .size()
                    .x
                    .ceil()
                    .min(ui.max_rect().width().max(1.0));
                // 宽度足够时让说明在自身槽内折行，保留五个主按钮 + 一致性校验同一行，
                // 同时不越过统一内容右界；过窄时仍交给流式布局整项换行。
                let cursor_before_note = [100.0_f32, 60.0, 60.0, 100.0, 100.0]
                    .into_iter()
                    .map(|width| width + CONCAT_TOOLBAR_GAP)
                    .sum::<f32>();
                let note_budget = ui.max_rect().width()
                    - cursor_before_note
                    - CONCAT_TOOLBAR_GAP
                    - CONCAT_CONSISTENCY_BUTTON_WIDTH;
                let note_width = if note_budget >= CONCAT_TOOLBAR_NOTE_MIN_WIDTH {
                    full_note_width.min(note_budget.floor())
                } else {
                    full_note_width
                };
                flow_slot(ui, note_width, |ui| {
                    widgets::wrapped_label(ui, note, theme.text_weak, theme.font_small);
                });
                let consistency_clicked = flow_slot(ui, CONCAT_CONSISTENCY_BUTTON_WIDTH, |ui| {
                    ui.add_enabled_ui(!web_blocked, |ui| {
                        super::tone_button(
                            ui,
                            "一致性校验…",
                            widgets::ButtonTone::Neutral,
                            CONCAT_CONSISTENCY_BUTTON_WIDTH,
                        )
                    })
                    .inner
                });
                record_anchor(consistency_clicked.rect, "tools.concat.consistency");
                let consistency_clicked = consistency_clicked
                    .on_hover_text(
                        "可选：用 ffprobe 检查各文件的编码/分辨率等是否适合直接拼接；结果在独立窗口显示",
                    )
                    .on_disabled_hover_text(&web_reason)
                    .clicked();
                if consistency_clicked && !web_blocked {
                    page.consistency_open = true;
                    run_consistency_check(page);
                }
            });

    // 3FUI `UltraDetailListView1`：灰圆角双列列表，占据标题/工具条/底栏/状态之外的高度。
    // 双击一行在“完整路径”列原位编辑；按住行体拖动可重排；表头边界仍只用于调整列宽。
    let bottom_reserved = 42.0 + 10.0;
    let messages_reserved = if page.status.is_empty() { 0.0 } else { 32.0 };
    let available_height = ui.available_height();
    let table_height = if available_height.is_finite() {
        (available_height - bottom_reserved - messages_reserved).clamp(100.0, 466.0)
    } else {
        466.0
    };
    let table_width = ui.available_width();
    #[cfg(test)]
    if crate::layout_probe::is_enabled() {
        TEST_LIST_HEIGHT.with(|slot| slot.set(Some(table_height)));
    }
    let columns = [
        widgets::TableColumn::fixed("文件名", 190.0),
        widgets::TableColumn::fixed("完整路径", 520.0),
    ];
    let files_snapshot = page.files.clone();
    let editing = page.editing.filter(|index| *index < files_snapshot.len());
    let mut edit_buffer = std::mem::take(&mut page.edit_buffer);
    let mut edit_changed = false;
    let mut edit_finished = false;
    let mut drag_from = page.drag_from;
    let mut drop_to = None;
    let ctx = ui.ctx().clone();
    let table_ui = ui.allocate_ui_with_layout(
        egui::vec2(table_width, table_height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
                ui.set_width(table_width);
                widgets::dyn_table_with_style(
                    ui,
                    "concat-files-table",
                    &columns,
                    files_snapshot.len(),
                    32.0,
                    page.selected,
                    widgets::ListTableStyle::new(),
                    |index, row| {
                        let Some(path) = files_snapshot.get(index) else {
                            return;
                        };
                        let trimmed = path.trim_end_matches(['/', '\\']);
                        let name = trimmed
                            .rsplit(['/', '\\'])
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("(未选择文件)");
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(name)
                                        .size(theme.font_body)
                                        .color(theme.text),
                                )
                                .truncate(),
                            )
                            .on_hover_text(path);
                        });
                        row.col(|ui| {
                            if editing == Some(index) {
                                let width = ui.available_width().max(80.0);
                                let response = widgets::text_field(
                                    ui,
                                    "concat-edit-path",
                                    &mut edit_buffer,
                                    "完整路径",
                                    width,
                                );
                                if response.changed() {
                                    edit_changed = true;
                                }
                                if response.lost_focus() {
                                    edit_finished = true;
                                }
                            } else {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(path)
                                            .size(theme.font_body)
                                            .color(theme.text),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(format!(
                                    "{path}\n双击可编辑路径；按住行体拖动可调整顺序"
                                ));
                            }
                        });
                        if editing.is_none() {
                            let response = row.response();
                            if response.drag_started() {
                                drag_from = Some(index);
                            }
                            if drag_from.is_some()
                                && response.hovered()
                                && ctx.input(|input| input.pointer.any_released())
                            {
                                drop_to = Some(index);
                            }
                        }
                    },
                )
        },
    );
    #[cfg(test)]
    TEST_TABLE_RECT.with(|slot| slot.set(Some(table_ui.response.rect)));
    let outcome = table_ui.inner;
    let edited_text = edit_buffer.clone();
    page.edit_buffer = edit_buffer;
    if edit_changed {
        commit_path_edit(page, &edited_text);
    }
    if edit_finished {
        page.editing = None;
        page.edit_buffer.clear();
    }
    if let Some(double_clicked) = outcome.double_clicked {
        if let Some(path) = page.files.get(double_clicked) {
            page.selected = Some(double_clicked);
            page.editing = Some(double_clicked);
            page.edit_buffer = path.clone();
            drag_from = None;
        }
    } else if outcome.background_clicked {
        page.selected = None;
        page.editing = None;
        page.edit_buffer.clear();
    } else if let Some(clicked) = outcome
        .clicked
        .or(outcome.keyboard_move)
        .or(outcome.activated)
    {
        page.selected = Some(clicked);
        if page.editing != Some(clicked) {
            page.editing = None;
            page.edit_buffer.clear();
        }
    }
    if let (Some(from), Some(to)) = (drag_from, drop_to) {
        let _ = reorder_row(page, from, to);
        page.drag_from = None;
    } else if drop_to.is_some() {
        page.drag_from = None;
    } else {
        page.drag_from = drag_from;
    }
    ui.add_space(10.0);

    // 3FUI `Panel2` 底栏同一行：选择位置 100 → 输出目标文件 Fill → 启动合并 100。
    // 窄窗保持输出框最小可读宽度，尾部按钮由横向流式布局换到下一行，避免越出右缘。
    let footer_width = ui.available_width();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = CONCAT_FOOTER_GAP;
        ui.set_min_height(42.0);
        let select_response = flow_slot(ui, CONCAT_FOOTER_BUTTON_WIDTH, |ui| {
            super::tone_button(
                ui,
                "选择位置",
                widgets::ButtonTone::Positive,
                CONCAT_FOOTER_BUTTON_WIDTH,
            )
        });
        record_anchor(select_response.rect, "tools.concat.select_output");
        #[cfg(target_arch = "wasm32")]
        if select_response.clicked() {
            page.web_picker_target = Some(ConcatPickerTarget::OutputDir);
            crate::pages::tools::open_remote_picker(
                &mut page.web_picker,
                crate::file_picker::FilePickerMode::OpenFolder,
            );
        }
        #[cfg(test)]
        TEST_FOOTER_RECTS.with(|slot| slot.borrow_mut()[0] = Some(select_response.rect));
        if let Some(paths) = crate::native_picker::pick_paths(
            ui.ctx(),
            egui::Id::unique("tools-concat-output"),
            crate::native_picker::FallbackPickKind::Save,
            "选择输出位置",
            &[("所有文件", &["*"])],
            None,
            None,
            select_response.clicked(),
        ) && let Some(path) = paths.into_iter().next()
        {
            page.output = path.to_string_lossy().into_owned();
        }
        let field_width = footer_field_width(footer_width);
        let field_response = flow_slot(ui, field_width, |ui| {
            widgets::text_field(
                ui,
                "concat-output",
                &mut page.output,
                "输出目标文件路径",
                field_width,
            )
        });
        record_anchor(field_response.rect, "tools.concat.output");
        #[cfg(test)]
        TEST_FOOTER_RECTS.with(|slot| slot.borrow_mut()[1] = Some(field_response.rect));
        let start_response = flow_slot(ui, CONCAT_FOOTER_BUTTON_WIDTH, |ui| {
            ui.add_enabled_ui(!web_blocked, |ui| {
                super::tone_button(
                    ui,
                    "启动合并",
                    widgets::ButtonTone::Positive,
                    CONCAT_FOOTER_BUTTON_WIDTH,
                )
            })
            .inner
        })
        .on_disabled_hover_text(web_reason.as_str());
        record_action_anchor(start_response.rect, "tools.concat.start", !web_blocked);
        #[cfg(test)]
        TEST_FOOTER_RECTS.with(|slot| slot.borrow_mut()[2] = Some(start_response.rect));
        if start_response.clicked() && !web_blocked {
            page.problems.clear();
            let files = normalized_paths(&page.files);
            let output = PathBuf::from(page.output.trim());
            #[cfg(target_arch = "wasm32")]
            {
                // Web: server validates paths/root and builds the concat manifest
                // itself; the browser cannot inspect local files.
                if submit_server_tool(ServerToolRequest::Concat {
                    files,
                    output,
                }) {
                page.status = "正在提交…".to_owned();
                } else {
                    page.status = crate::components::notice::TOOL_RUNNER_UNAVAILABLE.to_owned();
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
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
                            FfmpegFeature::Concat,
                            &tool_task_name("合并任务"),
                            input,
                            vec![command],
                            extra,
                            false,
                        ) {
                            page.status = "已添加到编码队列".to_owned();
                        } else {
                            page.status = crate::components::notice::TOOL_RUNNER_UNAVAILABLE.to_owned();
                        }
                    }
                    Err(error) => page.status = format!("无法生成合并命令：{error}"),
                }
            }
        }
    });
    status_line(ui, theme, &page.status);

    // Web: drive the remote file picker (FilePicker) and apply the outcome.
    #[cfg(target_arch = "wasm32")]
    if let Some(outcome) =
        crate::pages::tools::show_remote_picker(&mut page.web_picker, ui.ctx(), &theme)
    {
        match page.web_picker_target.take() {
            Some(ConcatPickerTarget::AddFiles) => {
                page.editing = None;
                page.edit_buffer.clear();
                for path in outcome.paths {
                    let text = path.to_string_lossy().into_owned();
                    if !page.files.contains(&text) {
                        page.files.push(text);
                    }
                }
            }
            Some(ConcatPickerTarget::OutputDir) => {
                if let Some(dir) = outcome.paths.first() {
                    page.output = dir.join("concat_output.mkv").to_string_lossy().into_owned();
                }
            }
            None => {}
        }
    }

            // 可选校验功能的次级界面：仅用户点“一致性校验…”时出现，不占默认工具页布局。
            if page.consistency_open {
                let mut open = page.consistency_open;
                egui::Window::new("一致性校验")
                    .open(&mut open)
                    .collapsible(false)
                    .resizable(false)
                    .default_width(420.0)
                    .show(ui.ctx(), |ui| {
                        widgets::wrapped_label(
                            ui,
                            "可选检查（不阻断合并）：通过 ffprobe 比对输入文件的编码、分辨率、像素格式等参数。",
                            theme.text_description,
                            theme.font_body,
                        );
                        ui.add_space(8.0);
                        if widgets::semantic_button(
                            ui,
                            "重新校验",
                            widgets::ButtonTone::Neutral,
                            100.0,
                        )
                        .clicked()
                        {
                            run_consistency_check(page);
                        }
                        ui.add_space(8.0);
                        if page.problems.is_empty() {
                    widgets::wrapped_label(
                        ui,
                        "校验通过：未发现影响直接拼接的差异。",
                        theme.tone_positive,
                        theme.font_body,
                    );
                        } else {
                            for problem in &page.problems {
                                widgets::wrapped_label(
                                    ui,
                                    format!("• {problem}"),
                                    theme.error,
                                    theme.font_body,
                                );
                            }
                        }
                    });
                page.consistency_open = open;
            }
        });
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

    struct FeatureRecordingHost {
        probed: std::sync::Mutex<Vec<FfmpegFeature>>,
    }

    impl ToolsHost for FeatureRecordingHost {
        fn ffmpeg_display(&self, _feature: FfmpegFeature) -> String {
            "ffmpeg".to_owned()
        }
        fn ffprobe_display(&self, _feature: FfmpegFeature) -> String {
            "ffprobe".to_owned()
        }
        fn capabilities(&self) -> Option<ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities> {
            None
        }
        fn vmaf_filter_help(&self) -> Option<String> {
            None
        }
        fn probe_media(
            &self,
            feature: FfmpegFeature,
            _path: &Path,
        ) -> Result<ffmpegfreeui_rs_core::probe::MediaInfo, String> {
            self.probed.lock().expect("记录探测功能").push(feature);
            Err("测试宿主不探测媒体".to_owned())
        }
        fn submit_queue(&self, _request: crate::pages::tools::ToolRunRequest) {}
        fn notify(&self, _level: crate::pages::tools::ToolNotifyLevel, _text: String) {}
    }

    #[test]
    fn concat_ffprobe_check_uses_concat_feature() {
        let host = FeatureRecordingHost {
            probed: std::sync::Mutex::new(Vec::new()),
        };
        let mut page = ConcatPageState {
            files: vec!["/videos/a.mp4".into(), "/videos/b.mp4".into()],
            ..ConcatPageState::default()
        };
        run_consistency_check_with(&mut page, Some(&host));
        let features = host.probed.lock().expect("读取探测功能").clone();
        assert_eq!(
            features,
            vec![FfmpegFeature::Concat],
            "合并的可选 ffprobe 一致性校验必须使用「合并」功能"
        );
        assert_eq!(page.status, "一致性校验发现问题");
        assert!(!page.problems.is_empty());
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

    #[test]
    fn concat_optional_consistency_path_editing_and_row_reorder_are_preserved() {
        let app = test_app();
        let mut page = ConcatPageState {
            files: vec!["/videos/a.mp4".to_owned(), "/videos/b.mp4".to_owned()],
            selected: Some(0),
            editing: Some(0),
            edit_buffer: "/videos/a.mp4".to_owned(),
            ..ConcatPageState::default()
        };
        // 次级入口在主界面可见，且不再恢复旧的整行扩展说明。
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 700.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        assert!(texts.iter().any(|text| text == "一致性校验…"));
        assert!(!texts.iter().any(|text| text.contains("合并只加入编码队列")));
        assert!(texts.iter().any(|text| text == "文件名"));

        // 行内编辑提交到真实路径；允许暂时输入无效/空值，由提交校验给出反馈而非 UI 吞掉。
        commit_path_edit(&mut page, "/videos/edited name.mkv");
        assert_eq!(page.files[0], "/videos/edited name.mkv");
        assert_eq!(page.selected, Some(0));
        commit_path_edit(&mut page, "");
        assert_eq!(page.files[0], "");

        // 行拖动重排模型与工具栏操作同样改变真实顺序并保持选中移动行。
        let mut reorder = ConcatPageState {
            files: vec!["a".into(), "b".into(), "c".into()],
            selected: Some(0),
            ..ConcatPageState::default()
        };
        assert!(reorder_row(&mut reorder, 0, 2));
        assert_eq!(reorder.files, vec!["b", "c", "a"]);
        assert_eq!(reorder.selected, Some(2));
        assert!(!reorder_row(&mut reorder, 2, 2));
        assert!(!reorder_row(&mut reorder, 9, 0));

        // 可选校验功能真实写回 problems/status（不足两个文件无需外部 ffprobe）。
        let mut one = ConcatPageState {
            files: vec!["/videos/only.mp4".into()],
            ..ConcatPageState::default()
        };
        run_consistency_check(&mut one);
        assert_eq!(one.problems, vec!["合并至少需要两个文件"]);
        assert_eq!(one.status, "合并至少需要两个文件");
        one.consistency_open = true;
        let mut modal_texts = Vec::new();
        for _ in 0..3 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut one));
            modal_texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        // 次级校验窗口保持打开并实际展示功能结果；不同 egui 版本的标题栏可能位于单独图层，
        // 因而以窗口内容“重新校验/结果文案”作为可见性断言。
        assert!(one.consistency_open);
        assert!(
            modal_texts
                .iter()
                .any(|text| text.contains("合并至少需要两个文件")),
            "校验结果应在次级窗口可见：{modal_texts:#?}"
        );
    }

    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    text.galley.rect.translate(text.pos.to_vec2()),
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

    #[derive(Debug, Clone, Copy)]
    struct ConcatTestGeometry {
        content: egui::Rect,
        table: egui::Rect,
        footer: [egui::Rect; 3],
    }

    fn render_concat_headless(
        width: f32,
        height: f32,
        files: Vec<String>,
        status: &str,
    ) -> (Vec<(String, egui::Rect)>, ConcatTestGeometry) {
        let app = test_app();
        let mut page = ConcatPageState {
            files,
            status: status.to_owned(),
            ..ConcatPageState::default()
        };
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, height),
            )),
            ..egui::RawInput::default()
        };
        let mut rects = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(width, height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_size(egui::vec2(width, height));
                        render(&app, ui, &mut page);
                    },
                );
            });
            rects = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        let content = TEST_CONTENT_RECT
            .with(|slot| slot.get())
            .expect("应记录合并页内容矩形");
        let table = TEST_TABLE_RECT
            .with(|slot| slot.get())
            .expect("应记录合并列表矩形");
        let footer = TEST_FOOTER_RECTS.with(|slot| {
            slot.borrow()
                .map(|rect| rect.expect("应记录底栏选择位置/输出框/启动合并矩形"))
        });
        (
            rects,
            ConcatTestGeometry {
                content,
                table,
                footer,
            },
        )
    }

    #[test]
    fn concat_content_fills_available_width_without_extra_right_inset() {
        let width = 750.0_f32;
        let filled = vec![
            "/videos/a.mp4".to_owned(),
            "/videos/一个用于验证空与非空列表布局的长文件名.mp4".to_owned(),
        ];
        for (tag, files, status) in [
            ("空列表", Vec::new(), ""),
            ("非空列表", filled.clone(), ""),
            ("带状态行", filled, "已添加到编码队列"),
        ] {
            let (texts, geometry) = render_concat_headless(width, 900.0, files, status);
            let content = geometry.content;
            assert!(
                (content.right() - width).abs() <= 0.5,
                "{tag} 内容右缘应占满可用宽（不再有本页手工右留白），实际距右 {}",
                width - content.right()
            );
            assert!(
                (geometry.table.right() - content.right()).abs() <= 1.0,
                "{tag} 列表右缘应与内容右缘一致：列表 {:?}，内容 {:?}",
                geometry.table,
                content
            );
            assert!(
                geometry.table.left() >= content.left() - 0.5
                    && geometry.table.right() <= content.right() + 0.5,
                "{tag} 列表不应越出内容区：列表 {:?}，内容 {:?}",
                geometry.table,
                content
            );
            let [select, field, start] = geometry.footer;
            for (name, rect) in [("选择位置", select), ("输出框", field), ("启动合并", start)]
            {
                assert!(
                    rect.left() >= content.left() - 0.5 && rect.right() <= content.right() + 0.5,
                    "{tag} 底栏「{name}」越界：{rect:?}，内容 {content:?}"
                );
            }
            assert!(
                (select.left() - content.left()).abs() <= 0.5,
                "{tag} 选择位置应贴内容左缘"
            );
            assert!(
                (start.right() - content.right()).abs() <= 1.0,
                "{tag} 启动合并应贴统一内容右缘：按钮 {:?}，内容 {:?}",
                start,
                content
            );
            assert!(
                (width - start.right()).abs() <= 1.0,
                "{tag} 底栏右缘应贴齐可用宽右缘（无额外留白），实际距右 {}",
                width - start.right()
            );
            assert!(
                (field.width() - footer_field_width(content.width())).abs() <= 1.0,
                "{tag} 输出框应吃满剩余宽度：实际 {}，期望 {}",
                field.width(),
                footer_field_width(content.width())
            );
            assert!(
                (select.top() - field.top()).abs() <= 0.5
                    && (field.top() - start.top()).abs() <= 0.5,
                "{tag} 宽窗底栏三控件应保持同一行：{select:?} / {field:?} / {start:?}"
            );
            assert!(
                select.right() <= field.left() - CONCAT_FOOTER_GAP + 0.5
                    && field.right() <= start.left() - CONCAT_FOOTER_GAP + 0.5,
                "{tag} 底栏控件之间应保留间距且互不重叠：{select:?} / {field:?} / {start:?}"
            );
            for (text, rect) in &texts {
                assert!(
                    rect.left() >= content.left() - 1.0 && rect.right() <= content.right() + 1.0,
                    "{tag} 文本「{text}」越出内容右缘留白：{rect:?}，内容 {content:?}"
                );
            }
            assert!(
                texts
                    .iter()
                    .any(|(text, _)| text == "多个文件按顺序头尾相接"),
                "{tag} 应保留页标题"
            );
        }
    }

    #[test]
    fn concat_narrow_layout_has_no_horizontal_overflow() {
        let files = vec!["/videos/a.mp4".to_owned(), "/videos/b.mp4".to_owned()];
        for width in [420.0_f32, 360.0, 320.0] {
            for (tag, files) in [("空列表", Vec::new()), ("非空列表", files.clone())] {
                let (texts, geometry) = render_concat_headless(width, 700.0, files, "");
                let content = geometry.content;
                assert!(
                    (content.right() - width).abs() <= 0.5,
                    "窄窗 {width}（{tag}）内容右缘应占满可用宽（无额外右留白），内容 {:?}",
                    content
                );
                assert!(
                    geometry.table.left() >= content.left() - 0.5
                        && geometry.table.right() <= content.right() + 0.5,
                    "窄窗 {width}（{tag}）列表越界：列表 {:?}，内容 {:?}",
                    geometry.table,
                    content
                );
                assert!(
                    (geometry.table.right() - content.right()).abs() <= 1.0,
                    "窄窗 {width}（{tag}）列表仍应占满内容区"
                );
                let [select, field, start] = geometry.footer;
                for (name, rect) in [("选择位置", select), ("输出框", field), ("启动合并", start)]
                {
                    assert!(
                        rect.left() >= content.left() - 0.5
                            && rect.right() <= content.right() + 0.5,
                        "窄窗 {width}（{tag}）底栏「{name}」越界：{rect:?}，内容 {content:?}"
                    );
                }
                assert!(
                    select.right() <= field.left() + 0.5,
                    "窄窗 {width}（{tag}）选择位置与输出框不应重叠：{select:?} / {field:?}"
                );
                let wrapped_to_next_row = start.top() >= field.bottom() - 0.5;
                let same_row_with_gap = start.left() >= field.right() + CONCAT_FOOTER_GAP - 0.5;
                assert!(
                    wrapped_to_next_row || same_row_with_gap,
                    "窄窗 {width}（{tag}）启动合并应保持间距或换行：{field:?} / {start:?}"
                );
                if width == 320.0 {
                    assert!(
                        wrapped_to_next_row,
                        "更窄内容区中启动合并应自动换行到下一行，实际 {start:?} / {field:?}"
                    );
                }
                for (text, rect) in &texts {
                    assert!(
                        rect.left() >= content.left() - 1.0
                            && rect.right() <= content.right() + 1.0,
                        "窄窗 {width}（{tag}）文本「{text}」越出内容右缘留白：{rect:?}，内容 {content:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn concat_full_tools_page_keeps_page_right_padding() {
        use crate::state::{Page, ToolsPage};

        let _guard = crate::layout_probe::lock_page_tests();
        let screen_width = 1200.0_f32;
        let mut app = test_app();
        app.page = Page::Tools;
        app.tools_page = ToolsPage::Concat;
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(screen_width, 700.0),
            )),
            ..egui::RawInput::default()
        };
        let (cmd_tx, _cmd_rx) = crate::events::ui_command_channel();
        let mut geometry = None;
        for _ in 0..3 {
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                egui::Panel::left("concat-safe-area-test-sidebar")
                    .exact_size(200.0)
                    .show(ui, |_ui| {});
                super::super::show(&mut app, ui, &cmd_tx);
            });
            output.textures_delta.clear();
            geometry = TEST_CONTENT_RECT.with(|content| {
                let content = content.get()?;
                let table = TEST_TABLE_RECT.with(|slot| slot.get())?;
                let footer = TEST_FOOTER_RECTS
                    .with(|slot| slot.borrow().map(|rect| rect.expect("应记录底栏控件矩形")));
                Some((content, table, footer))
            });
        }
        let (content, table, footer) = geometry.expect("应记录合并页几何");
        assert!(
            (content.left() - 430.0).abs() <= 1.0,
            "1200px 客户区下内容应从一级侧栏 200 + 二级导航 210 + 工具页 20 = 430 起排，实际 {}",
            content.left()
        );
        assert!(
            (screen_width - content.right() - 20.0).abs() <= 1.0,
            "合并页内容右缘距客户区右缘应为工具页外层 20px（本页不再额外右留白），实际 {}",
            screen_width - content.right()
        );
        assert!(
            (table.right() - content.right()).abs() <= 1.0,
            "完整工具页中列表右缘应与内容右缘一致：列表 {:?}，内容 {:?}",
            table,
            content
        );
        assert!(
            (footer[2].right() - content.right()).abs() <= 1.0,
            "完整工具页中启动合并右缘应与内容右缘一致：按钮 {:?}，内容 {:?}",
            footer[2],
            content
        );
    }
}
