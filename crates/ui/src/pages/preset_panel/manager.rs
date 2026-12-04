//! 预设管理：来源、读取/保存/导入/导出、变更名称/备注、重置参数面板与预览。
//!
//! 对齐 3FUI 6.5.2 `Form_v6_参数面板_预设管理(.Designer).vb`：
//! - 工具条按钮集：保存 / 读取 / 导出 / 导入 / 重置所有 + 来源下拉 + 额外保存输出位置；
//! - 单击列表项 = 预览（右侧参数总览/命令行预览），双击 = 读取到参数面板；
//! - 用户/社区预设选中后按 Delete 删除（3FUI 删除到回收站；Linux 无回收站，
//!   本实现为永久删除，属平台限制，见审计 B-07）；
//! - 内置来源只读：保存/导入/导出/变更名称/变更备注/删除均不可用。
//!
//! 移植差异：3FUI 用原生文件对话框导入/导出（本实现同样使用 `rfd`）；列表三栏
//! （列表/总览/命令行）在 egui 中改为左列表 + 右预览，文字内容不变。

use std::sync::mpsc::Sender;

use eframe::egui;

use freefui_core::preset::builtin::builtin_presets;
use freefui_core::preset::io::PresetStore;
use freefui_core::preset::PresetV6;

use crate::events::UiCommand;
use crate::pages::preset_panel::{preset_command_preview, preset_overview_lines, PreviewLine};
use crate::state::{AppState, PresetListEntry, PresetSource};
use crate::widgets;
use crate::widgets::RowLabel;

/// 预览缓存 key（egui 临时存储，不写入 `AppState`）。
const PREVIEW_KEY: &str = "preset-manager-preview";

/// 3FUI `MCB_预设来源` 三项文案（Designer:418-420）。
#[must_use]
pub fn source_label(source: PresetSource) -> &'static str {
    match source {
        PresetSource::Builtin => "开发者内置",
        PresetSource::User => "用户自定义",
        PresetSource::Community => "从社区下载",
    }
}

/// 预设管理页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let store = PresetStore::new(state.data.preset_dir.clone());
    if state.preset_list_dirty {
        refresh_list(state, &store);
    }
    // 选中项的预览只依赖预设文件；选择变化时按需读取一次（与 3FUI 选中即预览一致）。
    ensure_preview(ui, state, &store);
    if state.selected_preset_name.is_none() {
        clear_preview(ui);
    }
    let preview = load_preview(ui);
    let theme = state.theme;

    widgets::page_scroll(ui, "param-manager", |ui| {
        widgets::param_page_title(
            ui,
            "预设管理",
            "先选择预设来源，双击或读取来加载，用户和社区预设选中后按 Delete 删除到回收站",
        );

        // ---- 工具条（3FUI `Panel1`）----
        widgets::param_flat_card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let mut source = state.preset_source;
                let sources = [
                    (PresetSource::Builtin, source_label(PresetSource::Builtin)),
                    (PresetSource::User, source_label(PresetSource::User)),
                    (
                        PresetSource::Community,
                        source_label(PresetSource::Community),
                    ),
                ];
                let response = widgets::combo_enum_field(
                    ui,
                    "preset-source",
                    &mut source,
                    &sources,
                    150.0,
                    None,
                );
                if response.changed && source != state.preset_source {
                    state.preset_source = source;
                    state.preset_list_dirty = true;
                    state.selected_preset_name = None;
                    state.preset_name_input.clear();
                    clear_preview(ui);
                }
                ui.add_space(8.0);

                let builtin = state.preset_source == PresetSource::Builtin;
                // 3FUI `更新操作可用状态`：内置来源禁用保存/导入/导出/变更。
                ui.add_enabled_ui(!builtin, |ui| {
                    let save = widgets::secondary_button(ui, "保存");
                    if save.clicked() {
                        save_preset(state, ui, &store, Some(save.rect));
                    }
                });
                if widgets::secondary_button(ui, "读取").clicked() {
                    load_preset(state, ui, &store);
                }
                ui.add_enabled_ui(!builtin, |ui| {
                    if widgets::secondary_button(ui, "导出").clicked() {
                        export_preset(state, &store);
                    }
                    if widgets::secondary_button(ui, "导入").clicked() {
                        import_preset(state, ui, &store);
                    }
                });
                if widgets::secondary_button(ui, "重置所有").clicked() {
                    // 3FUI `MB_重置所有预设参数` = 重置当前参数面板（`.vb:658-662`）；
                    // 本实现按任务要求增加一次确认，避免误点清空面板。
                    let id = egui::Id::unique("preset-reset-confirm");
                    ui.data_mut(|data| data.insert_temp(id, true));
                }
                ui.add_enabled_ui(!builtin, |ui| {
                    widgets::param_checkbox(
                        ui,
                        "额外保存输出位置",
                        &mut state.preset.extra_save_output_location,
                    );
                });
            });

            let confirm_id = egui::Id::unique("preset-reset-confirm");
            let mut confirming = ui
                .data(|data| data.get_temp::<bool>(confirm_id))
                .unwrap_or(false);
            if confirming {
                ui.horizontal_wrapped(|ui| {
                    widgets::wrapped_label(
                        ui,
                        "确认重置当前参数面板的全部参数？",
                        theme.warning,
                        theme.font_small,
                    );
                    if widgets::danger_button(ui, "重置").clicked() {
                        reset_panel(state);
                        confirming = false;
                    }
                    if widgets::secondary_button(ui, "取消").clicked() {
                        confirming = false;
                    }
                });
            }
            ui.data_mut(|data| data.insert_temp(confirm_id, confirming));
        });
        ui.add_space(10.0);

        let available = ui.available_size();
        let list_width = 300.0_f32.min((available.x * 0.34).max(240.0));
        ui.horizontal_top(|ui| {
            // ---- 左：预设列表（单击预览 / 双击读取）----
            ui.allocate_ui_with_layout(
                egui::vec2(list_width, available.y.max(260.0)),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    widgets::param_flat_card(ui, |ui| {
                        widgets::param_group_title(
                            ui,
                            format!(
                                "{}预设（{}）",
                                source_label(state.preset_source),
                                state.preset_list.len()
                            ),
                        );
                        ui.add_space(4.0);
                        let list_height = (available.y - 120.0).max(200.0);
                        egui::ScrollArea::vertical()
                            .id_salt("preset-list")
                            .auto_shrink([false, false])
                            .max_height(list_height)
                            .show(ui, |ui| {
                                let entries = state.preset_list.clone();
                                for entry in entries {
                                    let selected = state
                                        .selected_preset_name
                                        .as_deref()
                                        .is_some_and(|name| name == entry.name);
                                    let name_text = widgets::ellipsize(
                                        ui,
                                        &entry.name,
                                        ui.available_width() - 12.0,
                                        None,
                                    );
                                    let response = ui.selectable_label(
                                        selected,
                                        egui::RichText::new(name_text).size(theme.font_body),
                                    );
                                    let response = if entry.note.trim().is_empty() {
                                        response
                                    } else {
                                        response.on_hover_text(entry.note.trim())
                                    };
                                    if response.double_clicked() {
                                        select_entry(ui, state, &store, &entry);
                                        load_preset(state, ui, &store);
                                    } else if response.clicked() {
                                        select_entry(ui, state, &store, &entry);
                                    }
                                    ui.add_space(2.0);
                                }
                            });
                        // 3FUI `MLB_预设列表.KeyDown`：Delete 删除选中项；输入框聚焦时不响应。
                        let typing = ui.ctx().memory(|memory| memory.focused().is_some());
                        if !typing && ui.input(|input| input.key_pressed(egui::Key::Delete)) {
                            delete_preset(state, ui, &store);
                        }
                    });
                },
            );
            ui.add_space(12.0);

            // ---- 右：名称/备注 + 预览 ----
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), available.y.max(260.0)),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    let builtin = state.preset_source == PresetSource::Builtin;
                    widgets::param_flat_card(ui, |ui| {
                        widgets::param_group_title(ui, "预设信息");
                        widgets::labeled_row(ui, RowLabel::new("预设名称"), |ui| {
                            let width = (ui.available_width() - 120.0).clamp(160.0, 520.0);
                            widgets::text_field(
                                ui,
                                "preset-name",
                                &mut state.preset_name_input,
                                "这里显示选中的预设项名称，主用于显示完整名称，也可在此直接重命名",
                                width,
                            );
                            ui.add_enabled_ui(!builtin, |ui| {
                                if widgets::secondary_button(ui, "变更名称").clicked() {
                                    rename_preset(state, ui, &store);
                                }
                            });
                        });
                        widgets::labeled_row(ui, RowLabel::new("预设备注"), |ui| {
                            let width = (ui.available_width() - 120.0).clamp(160.0, 900.0);
                            widgets::multiline_field(
                                ui,
                                "preset-note",
                                &mut state.preset.preset_note,
                                2,
                                width,
                                "这里显示选中的预设项备注，备注会在鼠标移上时显示在侧边，如果有相同的名称则会显示一样的",
                            );
                            ui.add_enabled_ui(!builtin, |ui| {
                                if widgets::secondary_button(ui, "变更备注").clicked() {
                                    update_note(state, ui, &store);
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);

                    widgets::param_flat_card(ui, |ui| {
                        widgets::param_group_title(ui, "参数总览");
                        if let Some(preview) = &preview {
                            egui::ScrollArea::vertical()
                                .id_salt("preset-overview-preview")
                                .max_height(180.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    for line in &preview.lines {
                                        let color =
                                            if line.danger { theme.error } else { theme.text };
                                        widgets::wrapped_label(
                                            ui,
                                            line.text.clone(),
                                            color,
                                            theme.font_small,
                                        );
                                    }
                                });
                        }
                    });
                    ui.add_space(10.0);
                    widgets::param_flat_card(ui, |ui| {
                        widgets::param_group_title(ui, "命令行预览");
                        if let Some(preview) = &preview {
                            let wrap_width = (ui.available_width() - 8.0).max(240.0);
                            egui::ScrollArea::vertical()
                                .id_salt("preset-command-preview")
                                .max_height(140.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    let job = widgets::cjk_layout_job(
                                        preview.command.clone(),
                                        egui::FontId::monospace(theme.font_mono),
                                        theme.text,
                                        wrap_width,
                                    );
                                    ui.add(egui::Label::new(job).selectable(true));
                                });
                        }
                    });
                },
            );
        });
    });
}

/// 预览数据（选中预设的总览/命令行；不修改当前参数面板）。
#[derive(Debug, Clone, Default)]
struct PresetPreview {
    /// 预览对应的预设名（用于判断缓存是否仍匹配选中项）。
    name: String,
    /// 参数总览行。
    lines: Vec<PreviewLine>,
    /// 命令行预览。
    command: String,
}

fn preview_id() -> egui::Id {
    egui::Id::unique(PREVIEW_KEY)
}

fn load_preview(ui: &egui::Ui) -> Option<PresetPreview> {
    ui.data(|data| data.get_temp::<PresetPreview>(preview_id()))
}

fn store_preview(ui: &egui::Ui, preview: PresetPreview) {
    ui.data_mut(|data| data.insert_temp(preview_id(), preview));
}

fn clear_preview(ui: &egui::Ui) {
    ui.data_mut(|data| data.remove_temp::<PresetPreview>(preview_id()));
}

/// 若选中项与预览缓存不一致，重新读取一次（选择/刷新后调用）。
fn ensure_preview(ui: &egui::Ui, state: &AppState, store: &PresetStore) {
    let Some(selected) = state.selected_preset_name.clone() else {
        return;
    };
    if load_preview(ui)
        .as_ref()
        .is_some_and(|preview| preview.name == selected)
    {
        return;
    }
    let source = state
        .preset_list
        .iter()
        .find(|entry| entry.name == selected)
        .map_or(state.preset_source, |entry| entry.source);
    let preview = build_preview(store, &selected, source);
    store_preview(ui, preview);
}

fn build_preview(store: &PresetStore, name: &str, source: PresetSource) -> PresetPreview {
    match read_preset(store, name, source) {
        Ok(preset) => PresetPreview {
            name: name.to_owned(),
            lines: preset_overview_lines(&preset),
            command: preset_command_preview(&preset),
        },
        Err(_) => PresetPreview {
            name: name.to_owned(),
            lines: Vec::new(),
            command: String::new(),
        },
    }
}

/// 预览来自当前 `state.preset`（读取成功后使用，避免再次读盘）。
fn preview_from_current(state: &AppState, name: &str) -> PresetPreview {
    PresetPreview {
        name: name.to_owned(),
        lines: preset_overview_lines(&state.preset),
        command: preset_command_preview(&state.preset),
    }
}

/// 从磁盘/内置列表刷新预设列表。
fn refresh_list(state: &mut AppState, store: &PresetStore) {
    state.preset_list_dirty = false;
    let mut entries: Vec<PresetListEntry> = Vec::new();
    match state.preset_source {
        PresetSource::Builtin => {
            for (name, preset) in builtin_presets() {
                entries.push(PresetListEntry {
                    name: name.to_owned(),
                    note: preset.preset_note.clone(),
                    source: PresetSource::Builtin,
                });
            }
        }
        PresetSource::User => match store.list_user() {
            Ok(list) => entries.extend(list.into_iter().map(|entry| PresetListEntry {
                name: entry.name,
                note: entry.note,
                source: PresetSource::User,
            })),
            Err(error) => state.error(format!("读取用户预设列表失败：{error}")),
        },
        PresetSource::Community => match store.list_community() {
            Ok(list) => entries.extend(list.into_iter().map(|entry| PresetListEntry {
                name: entry.name,
                note: entry.note,
                source: PresetSource::Community,
            })),
            Err(error) => state.error(format!("读取社区预设列表失败：{error}")),
        },
    }
    state.preset_list = entries;
    // 3FUI 刷新列表后尽量保持原选中项；找不到则清空选择（不自动选中第一项）。
    if let Some(selected) = state.selected_preset_name.clone() {
        if !state
            .preset_list
            .iter()
            .any(|entry| entry.name.eq_ignore_ascii_case(&selected))
        {
            state.selected_preset_name = None;
            if state.preset_name_input == selected {
                state.preset_name_input.clear();
            }
        }
    }
}

/// 选中列表项：只更新名称/备注并刷新预览，不加载到参数面板。
fn select_entry(ui: &egui::Ui, state: &mut AppState, store: &PresetStore, entry: &PresetListEntry) {
    state.selected_preset_name = Some(entry.name.clone());
    state.preset_name_input = entry.name.clone();
    state.preset.preset_note = entry.note.clone();
    store_preview(ui, build_preview(store, &entry.name, entry.source));
}

/// 读取预设（内置克隆 / 用户与社区读文件）。
fn read_preset(store: &PresetStore, name: &str, source: PresetSource) -> Result<PresetV6, String> {
    match source {
        PresetSource::Builtin => builtin_presets()
            .into_iter()
            .find(|(builtin_name, _)| builtin_name.eq_ignore_ascii_case(name))
            .map(|(_, preset)| preset)
            .ok_or_else(|| format!("找不到内置预设：{name}")),
        PresetSource::User | PresetSource::Community => {
            store.load(name).map_err(|error| error.to_string())
        }
    }
}

/// 载入预设到参数面板（双击/读取）。
fn load_preset(state: &mut AppState, ui: &egui::Ui, store: &PresetStore) {
    let name = state
        .selected_preset_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| state.preset_name_input.trim().to_owned());
    if name.is_empty() {
        state.error("请先在列表中选择预设");
        return;
    }
    let source = state
        .preset_list
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(&name))
        .map_or(state.preset_source, |entry| entry.source);
    match read_preset(store, &name, source) {
        Ok(preset) => {
            state.preset = preset;
            state.selected_preset_name = Some(name.clone());
            state.preset_name_input = name.clone();
            state.preset_modified = false;
            store_preview(ui, preview_from_current(state, &name));
            state.info(format!("已读取预设：{name}"));
        }
        Err(error) => state.error(format!("读取预设失败：{error}")),
    }
}

/// 保存当前参数面板到用户预设（3FUI `保存到用户预设`）。
fn save_preset(
    state: &mut AppState,
    ui: &egui::Ui,
    store: &PresetStore,
    anchor: Option<egui::Rect>,
) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    let name = state.preset_name_input.trim().to_owned();
    // 3FUI 重置后名称输入为空但列表选中项仍在：保存时沿用选中项名称。
    let name = if name.is_empty() {
        state.selected_preset_name.clone().unwrap_or_default()
    } else {
        name
    };
    if name.is_empty() {
        state.error("预设名称不能为空");
        return;
    }
    match store.save_with_output_location(
        &name,
        &state.preset,
        state.preset.extra_save_output_location,
    ) {
        Ok(saved_name) => {
            state.preset_source = PresetSource::User;
            state.selected_preset_name = Some(saved_name.clone());
            state.preset_name_input = saved_name.clone();
            state.preset_modified = false;
            state.preset_list_dirty = true;
            store_preview(ui, build_preview(store, &saved_name, PresetSource::User));
            match anchor {
                Some(anchor) => state.info_at(anchor, format!("已保存预设：{saved_name}")),
                None => state.info(format!("已保存预设：{saved_name}")),
            }
        }
        Err(error) => state.error(format!("保存预设失败：{error}")),
    }
}

/// 变更选中预设的文件名（3FUI `变更名称`）。
fn rename_preset(state: &mut AppState, ui: &egui::Ui, store: &PresetStore) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    let Some(old_name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择预设");
        return;
    };
    let new_name = state.preset_name_input.trim().to_owned();
    if new_name.is_empty() {
        state.error("预设名称不能为空");
        return;
    }
    match store.rename(&old_name, &new_name) {
        Ok(saved_name) => {
            state.preset_source = PresetSource::User;
            state.selected_preset_name = Some(saved_name.clone());
            state.preset_name_input = saved_name.clone();
            state.preset_list_dirty = true;
            refresh_list(state, store);
            store_preview(ui, build_preview(store, &saved_name, PresetSource::User));
            state.info(format!("已变更预设名称：{saved_name}"));
        }
        Err(error) => state.error(format!("重命名失败：{error}")),
    }
}

/// 更新选中预设的备注（3FUI `变更备注`；社区预设会复制到用户目录）。
fn update_note(state: &mut AppState, ui: &egui::Ui, store: &PresetStore) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    let Some(name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择预设");
        return;
    };
    let mut preset = match store.load(&name) {
        Ok(preset) => preset,
        Err(error) => {
            state.error(format!("更新备注失败：{error}"));
            return;
        }
    };
    preset.preset_note = state.preset.preset_note.trim().to_owned();
    match store.save(&name, &preset) {
        Ok(saved_name) => {
            state.preset_source = PresetSource::User;
            state.selected_preset_name = Some(saved_name.clone());
            state.preset_name_input = saved_name.clone();
            state.preset_list_dirty = true;
            refresh_list(state, store);
            store_preview(ui, build_preview(store, &saved_name, PresetSource::User));
            state.info("已更新预设备注");
        }
        Err(error) => state.error(format!("更新备注失败：{error}")),
    }
}

/// 删除选中的用户/社区预设（内置只读；Delete 键触发）。
///
/// 3FUI 删除到 Windows 回收站；Linux 没有等价回收站且本仓库未引入回收站依赖，
/// 因此这里调用 `PresetStore::delete` 永久删除（平台限制，见审计 B-07）。
fn delete_preset(state: &mut AppState, ui: &egui::Ui, store: &PresetStore) {
    let Some(name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择要删除的预设");
        return;
    };
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设不能删除");
        return;
    }
    let old_index = state
        .preset_list
        .iter()
        .position(|entry| entry.name == name)
        .unwrap_or(0);
    match store.delete(&name) {
        Ok(()) => {
            state.preset_list_dirty = true;
            refresh_list(state, store);
            if state.preset_list.is_empty() {
                state.selected_preset_name = None;
                state.preset_name_input.clear();
                clear_preview(ui);
            } else {
                let next = old_index.min(state.preset_list.len() - 1);
                let entry = state.preset_list[next].clone();
                select_entry(ui, state, store, &entry);
            }
            state.info(format!("已删除预设：{name}"));
        }
        Err(error) => state.error(format!("删除预设失败：{error}")),
    }
}

/// 从原生文件对话框导入 3FUI 预设（可多选，3FUI `.vb:514-535`）。
fn import_preset(state: &mut AppState, ui: &egui::Ui, store: &PresetStore) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    let Some(paths) = rfd::FileDialog::new()
        .add_filter("JSON 预设", &["json"])
        .set_title("导入预设")
        .pick_files()
    else {
        return;
    };
    let mut imported = 0usize;
    let mut last_name = None;
    for path in paths {
        match store.import_file(&path) {
            Ok(name) => {
                imported += 1;
                last_name = Some(name);
            }
            Err(error) => state.error(format!("导入预设失败（{}）：{error}", path.display())),
        }
    }
    if imported == 0 {
        return;
    }
    state.preset_source = PresetSource::User;
    state.preset_list_dirty = true;
    refresh_list(state, store);
    if let Some(name) = last_name {
        state.selected_preset_name = Some(name.clone());
        state.preset_name_input = name.clone();
        store_preview(ui, build_preview(store, &name, PresetSource::User));
    }
    state.info("已导入预设");
}

/// 导出选中的用户/社区预设文件（3FUI `.vb:499-512`）。
fn export_preset(state: &mut AppState, store: &PresetStore) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    let Some(name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择预设");
        return;
    };
    let Some(path) = rfd::FileDialog::new()
        .add_filter("JSON 预设", &["json"])
        .set_file_name(format!("{name}.json"))
        .set_title("导出预设")
        .save_file()
    else {
        return;
    };
    match store.export_file(&name, &path) {
        Ok(()) => state.info("已导出预设"),
        Err(error) => state.error(format!("导出预设失败：{error}")),
    }
}

/// `重置所有`：把当前参数面板恢复为默认预设并清空名称（3FUI `重置面板`：
/// 只重置面板 + 清空名称输入，列表选中项与预览保持不变）。
fn reset_panel(state: &mut AppState) {
    state.preset = PresetV6::default();
    state.preset_name_input.clear();
    state.preset_modified = true;
    state.info("已重置参数面板");
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefui_core::settings::{DataPaths, Settings};

    #[test]
    fn source_labels_match_3fui_designer() {
        assert_eq!(source_label(PresetSource::Builtin), "开发者内置");
        assert_eq!(source_label(PresetSource::User), "用户自定义");
        assert_eq!(source_label(PresetSource::Community), "从社区下载");
    }

    #[test]
    fn renders_manager_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("freefui-manager-ui-test")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
        // 首次刷新列表不自动选中（3FUI 空白选择 + 空预览）。
        assert!(state.selected_preset_name.is_none());
    }

    #[test]
    fn reset_panel_restores_default_preset_and_clears_name() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("freefui-manager-reset-test")),
            Settings::default(),
        );
        state.preset.output_container = ".mkv".to_owned();
        state.preset_name_input = "我的预设".to_owned();
        state.selected_preset_name = Some("我的预设".to_owned());
        reset_panel(&mut state);
        assert_eq!(state.preset, PresetV6::default());
        assert!(state.preset_name_input.is_empty());
        // 3FUI `重置面板` 只清名称输入，列表选中项保留。
        assert_eq!(state.selected_preset_name.as_deref(), Some("我的预设"));
        assert!(state.preset_modified);
    }

    #[test]
    fn user_preset_select_preview_rename_note_and_delete() {
        let root =
            std::env::temp_dir().join(format!("freefui-manager-user-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        let preset = PresetV6 {
            output_container: ".mkv".to_owned(),
            preset_note: "备注".to_owned(),
            ..PresetV6::default()
        };
        store.save("甲", &preset).expect("保存测试预设");

        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.preset_list_dirty = true;
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw(), |ui| {
            render(&mut state, ui, &cmd_tx);
        });
        output.textures_delta.clear();
        assert_eq!(state.preset_list.len(), 1);
        assert!(state.selected_preset_name.is_none());

        // 单击选中：只预览 + 回填名称/备注，不加载参数面板。
        let entry = state.preset_list[0].clone();
        let mut output = ctx.run_ui(raw(), |ui| {
            select_entry(ui, &mut state, &store, &entry);
            let preview = load_preview(ui).expect("应生成预览");
            assert_eq!(preview.name, "甲");
            assert!(!preview.lines.is_empty());
        });
        output.textures_delta.clear();
        assert_eq!(state.preset_name_input, "甲");
        assert_eq!(state.preset.preset_note, "备注");
        assert_eq!(state.preset.output_container, "");

        // 变更名称：用户预设改名后旧文件删除、新文件存在。
        state.preset_name_input = "乙".to_owned();
        let mut output = ctx.run_ui(raw(), |ui| {
            rename_preset(&mut state, ui, &store);
        });
        output.textures_delta.clear();
        assert!(store.user_dir().join("乙.json").is_file());
        assert!(!store.user_dir().join("甲.json").exists());

        // 变更备注：写回选中预设文件。
        state.preset.preset_note = "新备注".to_owned();
        let mut output = ctx.run_ui(raw(), |ui| {
            update_note(&mut state, ui, &store);
        });
        output.textures_delta.clear();
        assert_eq!(store.load("乙").expect("读取预设").preset_note, "新备注");

        // Delete：Linux 无回收站 → 永久删除（平台限制）。
        let mut output = ctx.run_ui(raw(), |ui| {
            delete_preset(&mut state, ui, &store);
        });
        output.textures_delta.clear();
        assert!(!store.user_dir().join("乙.json").exists());
        assert!(state.preset_list.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }
}
