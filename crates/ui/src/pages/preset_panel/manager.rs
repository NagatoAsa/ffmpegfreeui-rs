//! 预设管理：来源、保存新预设/覆盖保存、导入/导出、拖拽排序、变更名称/备注、
//! 重置整个面板与只读预览。
//!
//! 对齐 3FUI 6.6.8 `Form_v6_参数面板_预设管理(.Designer).vb`：
//! - 工具条两行：来源 + `保存新预设` + `额外保存输出位置` + `导入` + `导出` +
//!   `重置整个面板`；第二行：`覆盖保存当前` + 预设名称 + `变更名称`；底部：预设备注 + `变更备注`；
//! - 单击列表项 = 预览（右侧参数总览/命令行预览），双击 = 读取到参数面板；
//! - `保存新预设` 永远创建新文件：重名自动追加 `-2`、`-3`…，绝不覆盖已有文件；
//! - `覆盖保存当前` 只对“用户自定义”来源且已选中项可用，执行前二次确认；
//! - 用户来源可拖拽排序（顺序写入 `.preset-order.txt`）；内置/社区来源顺序固定；
//! - 用户/社区预设选中后按 Delete 删除；Linux 无回收站，本实现永久删除且删除前确认。
//!
//! 移植差异：三栏比例、提示条位置、Linux 永久删除语义（见 合理差异）。
//! 上游 6.6.8 已移除旧“读取”按钮，加载改为双击列表项；本实现同步移除。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_core::preset::io::PresetStore;
use ffmpegfreeui_rs_core::preset::overview::OverviewDocument;

use crate::components::overview::{OverviewSurface, OverviewViewConfig, show_document};
use crate::events::UiCommand;
use crate::pages::preset_panel::{preset_command_preview, preset_overview_lines};
use crate::state::{AppState, PresetListEntry, PresetSource};
use crate::theme::Theme;
use crate::widgets;

/// 预览缓存 key（egui 临时存储，不写入 `AppState`）。
const PREVIEW_KEY: &str = "preset-manager-preview";
/// 待确认操作 key（保存新预设/覆盖保存/重置整个面板/删除）。
const PENDING_KEY: &str = "preset-manager-pending";
/// 拖拽排序临时状态 key（仅用户来源）。
const DRAG_KEY: &str = "preset-manager-drag";

/// 页面说明（语义对齐上游 Designer:437，按平台差异重写，不照抄文案）。
const PAGE_DESC: &str = "先选择预设来源，双击列表项加载（Tab 聚焦行后 Enter/Space 同效）；用户预设可拖拽排序或 Alt+↑/↓ 调整顺序；Delete 删除选中项（Linux 为永久删除，删除前确认；仅在文本输入框聚焦时不响应）";
/// 保存按钮说明（保存新预设与覆盖保存的语义差异）。
const NOTE_SAVE: &str = "保存新预设会创建新文件（重名自动追加序号，不会覆盖）；覆盖保存当前会改写选中的用户预设文件，需确认";
/// 名称输入框水印。
const WATER_NAME: &str = "这里显示选中的预设项名称，主用于显示完整名称，也可在此直接重命名";
/// 备注输入框水印。
const WATER_NOTE: &str =
    "这里显示选中的预设项备注，备注会在鼠标移上时显示在侧边，如果有相同的名称则会显示一样的";
/// 参数总览预览空态/无选择回退文本。
const PREVIEW_EMPTY_TEXT: &str = "选择预设后显示参数总览";

/// 行 B 名称输入框的最小宽度（再窄就无法辨认完整名称）。
const NAME_ROW_MIN_WIDTH: f32 = 160.0;
/// 行 B 相邻控件间距：item_spacing.x(8)+ 显式 `add_space(8)`。
const NAME_ROW_GAP: f32 = 16.0;
/// 宽度预算的安全余量（文字 galley 的亚像素取整）。
const NAME_ROW_SAFETY: f32 = 4.0;
/// 主区三栏间距（逻辑像素；水平布局已清零 item_spacing，不会重复叠加）。
const MANAGER_COLUMN_GAP: f32 = 10.0;
/// 三栏并排的最小栏宽；低于三栏最小总宽时回退为纵向堆叠。
const MANAGER_MIN_COLUMN_WIDTH: f32 = 180.0;

/// 3FUI `MCB_预设来源` 三项文案(Designer:418-420)。
#[must_use]
pub fn source_label(source: PresetSource) -> &'static str {
    match source {
        PresetSource::Builtin => "开发者内置",
        PresetSource::User => "用户自定义",
        PresetSource::Community => "从社区下载",
    }
}

/// 待确认操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PendingKind {
    /// 保存新预设（确认框显示最终唯一名）。
    SaveNew,
    /// 覆盖保存当前预设。
    Overwrite,
    /// 重置整个参数面板（`Default` 仅为 egui 临时数据移除所需的占位值）。
    #[default]
    Reset,
    /// 删除选中预设。
    Delete,
}

/// 待确认操作（确认框正文 + 目标名称）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct PendingConfirm {
    kind: PendingKind,
    /// 目标预设名称（重置整个面板时无意义，为空）。
    name: String,
}

impl PendingConfirm {
    /// 确认框正文（语义对齐上游，中文自写）。
    fn message(&self) -> String {
        match self.kind {
            PendingKind::SaveNew => format!("确认新建用户预设：{}？", self.name),
            PendingKind::Overwrite => format!("确认覆盖当前预设：{}？", self.name),
            PendingKind::Reset => "确认重置当前参数面板的全部参数？".to_owned(),
            PendingKind::Delete => {
                format!(
                    "确认删除预设：{}？（Linux 为永久删除，不可恢复）",
                    self.name
                )
            }
        }
    }
}

/// 拖拽排序临时状态：`from` 为拖动项下标，`insert_at` 为插入位置（0..=列表长度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DragState {
    from: usize,
    insert_at: usize,
}

fn pending_id() -> egui::Id {
    egui::Id::unique(PENDING_KEY)
}

fn drag_id() -> egui::Id {
    egui::Id::unique(DRAG_KEY)
}

fn load_pending(ui: &egui::Ui) -> Option<PendingConfirm> {
    ui.data(|data| data.get_temp(pending_id()))
}

fn store_pending(ui: &egui::Ui, pending: Option<PendingConfirm>) {
    ui.data_mut(|data| match pending {
        Some(pending) => {
            data.insert_temp(pending_id(), pending);
        }
        None => {
            data.remove_temp::<PendingConfirm>(pending_id());
        }
    });
}

fn clear_drag(ui: &egui::Ui) {
    ui.data_mut(|data| data.remove_temp::<DragState>(drag_id()));
}

/// 给按钮/复选框加 tooltip：启用时提示用途，禁用时说明原因。
fn button_tooltip(
    response: egui::Response,
    enabled_text: &str,
    disabled_text: &str,
) -> egui::Response {
    if response.enabled() {
        response.on_hover_text(enabled_text)
    } else {
        response.on_disabled_hover_text(disabled_text)
    }
}

/// 行 B「预设名称」输入框的布局。
#[derive(Debug, Clone, Copy, PartialEq)]
struct NameRowLayout {
    /// 名称输入框宽度。
    name_width: f32,
    /// 名称输入框与「变更名称」是否另起一行（窄窗口兜底，绝不裁掉按钮）。
    on_own_row: bool,
}

/// 计算行 B 名称输入框布局（纯函数，供几何回归测试）。
///
/// - `available_width`：行 B 当前行剩余宽度（`available_rect_before_wrap`；注意
///   `horizontal_wrapped` 的 `available_width` 返回整行最大宽度，不能直接用）；
/// - `content_width`：整行可用宽度（另起一行时使用）；
/// - `rename_width`：「变更名称」按钮的实际测量宽度。
fn name_row_layout(available_width: f32, content_width: f32, rename_width: f32) -> NameRowLayout {
    let available_width = available_width.max(0.0);
    let same_row_name = available_width - rename_width - NAME_ROW_GAP - NAME_ROW_SAFETY;
    if same_row_name >= NAME_ROW_MIN_WIDTH {
        NameRowLayout {
            name_width: same_row_name.min(1200.0),
            on_own_row: false,
        }
    } else {
        NameRowLayout {
            name_width: (content_width - rename_width - NAME_ROW_GAP - NAME_ROW_SAFETY)
                .clamp(120.0, 1200.0),
            on_own_row: true,
        }
    }
}

/// 估算按钮宽度（文本 galley + theme 的按钮水平 padding），用于名称行宽度预算。
fn button_width_for(ui: &egui::Ui, text: &str, font_size: f32) -> f32 {
    let padding = ui.style().spacing.button_padding.x;
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(font_size),
        crate::theme::current(ui.ctx()).text,
    );
    galley.size().x + padding * 2.0
}

/// 在折行工具条中放置一项：当前行剩余宽度不足（含前置显式间距）时先 `end_row`。
///
/// `add_enabled_ui`/`scope` 内的控件是子 `Ui`，不会触发 `horizontal_wrapped` 的自动折行，
/// 而是被剩余窄宽度压成竖排文字并撑出右界；窄窗按实测/估算宽度显式折行。
fn wrapped_row_item<R>(
    ui: &mut egui::Ui,
    gap_before: f32,
    width: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let left = ui.max_rect().left();
    let right = ui.max_rect().right();
    let cursor = ui.cursor().min.x;
    let at_row_start = cursor <= left + 0.5;
    if !at_row_start && right - cursor + 0.5 < gap_before + width {
        ui.end_row();
    } else if gap_before > 0.0 {
        ui.add_space(gap_before);
    }
    add_contents(ui)
}

/// 复选框估算宽度（与 `widgets::param_checkbox` 的 size + gap + galley 同口径）。
fn checkbox_width_for(ui: &egui::Ui, text: &str, theme: &Theme) -> f32 {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(theme.font_body),
        theme.text,
    );
    theme.checkbox_size + widgets::CHECKBOX_TEXT_GAP + galley.size().x
}

/// 行 B 的「预设名称输入框 + 变更名称按钮」片段（同一行或独立一行复用）。
fn preset_name_and_rename(
    ui: &mut egui::Ui,
    state: &mut AppState,
    store: &PresetStore,
    builtin: bool,
    name_width: f32,
) {
    // 内置来源下名称只读（3FUI `更新操作可用状态`），避免误以为可改名。
    ui.add_enabled_ui(!builtin, |ui| {
        widgets::text_field(
            ui,
            "preset-name",
            &mut state.preset_name_input,
            WATER_NAME,
            name_width,
        );
    });
    ui.add_space(8.0);
    let rename = ui
        .add_enabled_ui(!builtin, |ui| widgets::secondary_button(ui, "变更名称"))
        .inner;
    let rename = button_tooltip(
        rename,
        "把选中预设重命名为名称输入框中的名称",
        "内置预设只读：切换到“用户自定义”后可改名",
    );
    if rename.clicked() {
        rename_preset(state, ui, store);
    }
}

/// 覆盖保存是否可用：仅“用户自定义”来源且已选中文件。
fn can_overwrite(state: &AppState) -> bool {
    state.preset_source == PresetSource::User && state.selected_preset_name.is_some()
}

/// `保存新预设` 的基名：取名称输入框（3FUI `Trim` 后作为基名）。
///
/// 输入框为空时返回空串，由 `safe_file_name` 回退时间戳名 `预设-yyyyMMdd-HHmmss`
/// （选中列表项时名称输入框会自动回填，因此常规路径仍以选中项名称为基名并自动避让）。
fn requested_save_name(state: &AppState) -> String {
    state.preset_name_input.trim().to_owned()
}

/// 预设管理页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let store = PresetStore::new(state.data.preset_dir.clone());
    if state.preset_list_dirty {
        // 列表内容变化（来源切换/刷新/保存后）时取消进行中的拖拽，避免用旧下标写排序文件。
        clear_drag(ui);
        refresh_list(state, &store);
    }
    // 选中项的预览只依赖预设文件；选择变化时按需读取一次（与 3FUI 选中即预览一致）。
    ensure_preview(ui, state, &store);
    if state.selected_preset_name.is_none() {
        clear_preview(ui);
    }
    let preview = load_preview(ui);
    let theme = state.theme;
    let mut pending = load_pending(ui);

    widgets::page_scroll(ui, "param-manager", |ui| {
        let viewport = ui.available_size();
        // 内容占满滚动区可用宽；与滚动条的间距由全局 `bar_inner_margin` 统一提供。
        let content_width = viewport.x.max(1.0);
        ui.allocate_ui_with_layout(
            egui::vec2(content_width, viewport.y.max(1.0)),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(content_width);
                ui.set_max_width(content_width);
        widgets::inline_title_description(
            ui,
            "预设管理",
            "先选择预设来源，双击列表加载，拖拽可排序，Delete 删除选中项",
        )
        .on_hover_text(PAGE_DESC);

        // ---- 工具条（3FUI `Panel1` 两行）----
        widgets::param_flat_card(ui, |ui| {
            let builtin = state.preset_source == PresetSource::Builtin;

            // 行 A：来源 → 保存新预设 → 额外保存输出位置 → 导入 → 导出 → 重置整个面板。
            // 窄窗口下按剩余宽度整项折行（960×540@2.0 不越界）：`add_enabled_ui`
            // 内的按钮是子 Ui，不会触发 egui 自动折行，必须显式 `end_row`。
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
                let response = wrapped_row_item(ui, 0.0, 150.0, |ui| {
                    widgets::combo_enum_field(
                        ui,
                        "preset-source",
                        &mut source,
                        &sources,
                        150.0,
                        Some("选择预设来源：开发者内置只读；用户自定义可保存、覆盖与拖拽排序；从社区下载只读"),
                    )
                });
                if response.changed && source != state.preset_source {
                    state.preset_source = source;
                    state.preset_list_dirty = true;
                    state.selected_preset_name = None;
                    state.preset_name_input.clear();
                    pending = None;
                    store_pending(ui, None);
                    clear_preview(ui);
                }

                // 保存新预设（永不覆盖，重名自动避让）。
                let save_new_width = button_width_for(ui, "保存新预设", theme.font_button);
                let save_new = wrapped_row_item(ui, 8.0, save_new_width, |ui| {
                    ui.add_enabled_ui(!builtin, |ui| widgets::secondary_button(ui, "保存新预设"))
                        .inner
                });
                let save_new = button_tooltip(
                    save_new,
                    "创建新的用户预设文件：重名自动追加 -2/-3…，绝不覆盖已有文件",
                    "内置预设只读：切换到“用户自定义”后可保存",
                );
                if save_new.clicked() {
                    pending = request_save_new(state, &store);
                }

                // 额外保存输出位置（复选框语义：是否把输出目录/起始点/机器名写入预设）。
                let extra_width = checkbox_width_for(ui, "额外保存输出位置", &theme);
                let extra = wrapped_row_item(ui, 0.0, extra_width, |ui| {
                    ui.add_enabled_ui(!builtin, |ui| {
                        widgets::param_checkbox(
                            ui,
                            "额外保存输出位置",
                            &mut state.preset.extra_save_output_location,
                        )
                    })
                    .inner
                });
                let _ = button_tooltip(
                    extra,
                    "把输出目录、保留子文件夹结构的起始点与计算机名一并写入预设",
                    "内置预设只读：切换到“用户自定义”后可修改",
                );

                let import_width = button_width_for(ui, "导入", theme.font_button);
                let import = wrapped_row_item(ui, 0.0, import_width, |ui| {
                    ui.add_enabled_ui(!builtin, |ui| widgets::secondary_button(ui, "导入"))
                        .inner
                });
                let import = button_tooltip(
                    import,
                    "从 3FUI 预设 JSON 导入到用户目录（同名自动追加序号，不覆盖）",
                    "内置预设只读：切换到“用户自定义”后可导入",
                );
                if import.clicked() {
                    import_preset(state, ui, &store);
                }

                let export_width = button_width_for(ui, "导出", theme.font_button);
                let export = wrapped_row_item(ui, 0.0, export_width, |ui| {
                    ui.add_enabled_ui(!builtin, |ui| widgets::secondary_button(ui, "导出"))
                        .inner
                });
                let export = button_tooltip(
                    export,
                    "把选中的用户/社区预设复制导出为 JSON 文件",
                    "内置预设只读：切换到“用户自定义”后可导出",
                );
                if export.clicked() {
                    export_preset(state, &store);
                }

                let reset_width = button_width_for(ui, "重置整个面板", theme.font_button);
                let reset = wrapped_row_item(ui, 0.0, reset_width, |ui| {
                    widgets::secondary_button(ui, "重置整个面板")
                });
                let reset = button_tooltip(
                    reset,
                    "把当前参数面板的全部参数页恢复默认值，并清空预设名称（重置前需确认）",
                    "",
                );
                if reset.clicked() {
                    pending = Some(PendingConfirm {
                        kind: PendingKind::Reset,
                        name: String::new(),
                    });
                }
            });

            // 行 B：覆盖保存当前 → 预设名称 → 变更名称。
            // `horizontal_wrapped` 的 `available_width` 返回整行最大宽度（不是当前行
            // 剩余宽度），不能用来算名称框；改用 `available_rect_before_wrap` + 按钮实测
            // 宽度，窄窗口让名称输入与「变更名称」独立成行，保证按钮始终可见。
            ui.add_space(2.0);
            let content_width = ui.available_width();
            let rename_width = button_width_for(ui, "变更名称", theme.font_button);
            let mut row_layout = NameRowLayout {
                name_width: NAME_ROW_MIN_WIDTH,
                on_own_row: false,
            };
            ui.horizontal_wrapped(|ui| {
                let overwrite = ui
                    .add_enabled_ui(can_overwrite(state), |ui| {
                        widgets::secondary_button(ui, "覆盖保存当前")
                    })
                    .inner;
                let overwrite = button_tooltip(
                    overwrite,
                    "用当前参数面板内容覆盖选中的用户预设文件（需二次确认）",
                    "仅“用户自定义”预设可覆盖：请先在左侧列表选择一个用户预设",
                );
                if overwrite.clicked() {
                    pending = request_overwrite(state);
                }
                ui.add_space(8.0);
                row_layout = name_row_layout(
                    ui.available_rect_before_wrap().width(),
                    content_width,
                    rename_width,
                );
                if !row_layout.on_own_row {
                    preset_name_and_rename(ui, state, &store, builtin, row_layout.name_width);
                }
            });
            if row_layout.on_own_row {
                ui.horizontal_wrapped(|ui| {
                    preset_name_and_rename(ui, state, &store, builtin, row_layout.name_width);
                });
            }
            widgets::wrapped_label(ui, NOTE_SAVE, theme.text_secondary, theme.font_small);

            // 二次确认区（保存新预设 / 覆盖保存 / 重置整个面板；删除确认也在列表触发后显示）。
            if let Some(confirm) = pending.clone() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    widgets::wrapped_label(ui, confirm.message(), theme.warning, theme.font_small);
                    let confirmed = match confirm.kind {
                        PendingKind::SaveNew => widgets::secondary_button(ui, "保存").clicked(),
                        PendingKind::Overwrite => widgets::danger_button(ui, "覆盖").clicked(),
                        PendingKind::Reset => widgets::danger_button(ui, "重置").clicked(),
                        PendingKind::Delete => widgets::danger_button(ui, "删除").clicked(),
                    };
                    if confirmed {
                        match confirm.kind {
                            PendingKind::SaveNew => {
                                perform_save_new(state, ui, &store, &confirm.name);
                            }
                            PendingKind::Overwrite => {
                                perform_overwrite(state, ui, &store, &confirm.name);
                            }
                            PendingKind::Reset => reset_panel(state),
                            PendingKind::Delete => {
                                delete_preset(state, ui, &store, &confirm.name);
                            }
                        }
                        pending = None;
                    }
                    if widgets::secondary_button(ui, "取消").clicked() {
                        pending = None;
                    }
                });
            }
        });
        store_pending(ui, pending.clone());
        ui.add_space(10.0);

        // ---- 主区三栏：预设列表 | 参数总览（只读） | 命令行预览（只读）----
        let available = ui.available_size();
        let column_height = (available.y - 110.0).max(300.0);
        let total_gap = MANAGER_COLUMN_GAP * 2.0;
        let three_columns =
            available.x >= 3.0 * MANAGER_MIN_COLUMN_WIDTH + total_gap;
        if three_columns {
            // 三栏等宽等高；间距只由 MANAGER_COLUMN_GAP 提供（清零父级 item_spacing，
            // 避免 add_space + 默认 item_spacing 双重叠加把第三栏顶出右界）。
            let column_width = ((available.x - total_gap) / 3.0).max(1.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.allocate_ui_with_layout(
                    egui::vec2(column_width, column_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| list_column(ui, state, &store, theme, column_height),
                );
                ui.add_space(MANAGER_COLUMN_GAP);
                ui.allocate_ui_with_layout(
                    egui::vec2(column_width, column_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| overview_preview_card(ui, preview.as_ref(), theme, column_height),
                );
                ui.add_space(MANAGER_COLUMN_GAP);
                ui.allocate_ui_with_layout(
                    egui::vec2(column_width, column_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| command_preview_card(ui, preview.as_ref(), theme, column_height),
                );
            });
        } else {
            // 窄窗口无法容纳三栏时纵向堆叠，各栏占满可用宽并保留相同内容高度。
            let column_width = ui.available_width().max(1.0);
            ui.vertical(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(column_width, column_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| list_column(ui, state, &store, theme, column_height),
                );
                ui.add_space(MANAGER_COLUMN_GAP);
                ui.allocate_ui_with_layout(
                    egui::vec2(column_width, column_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| overview_preview_card(ui, preview.as_ref(), theme, column_height),
                );
                ui.add_space(MANAGER_COLUMN_GAP);
                ui.allocate_ui_with_layout(
                    egui::vec2(column_width, column_height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| command_preview_card(ui, preview.as_ref(), theme, column_height),
                );
            });
        }
        ui.add_space(10.0);

        // ---- 底部行：预设备注（Fill，单行水印）+ 变更备注(3FUI Panel4)----
        widgets::param_flat_card(ui, |ui| {
            let builtin = state.preset_source == PresetSource::Builtin;
            let row_height = theme.row_height;
            let row_width = ui.available_width();
            let gap = 10.0;
            let note_button_width = button_width_for(ui, "变更备注", theme.font_button);
            let min_field_width = 120.0;
            if row_width >= min_field_width + gap + note_button_width {
                let note_width = (row_width - gap - note_button_width).clamp(120.0, 1200.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(row_width, row_height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        // 内置来源下备注只读（3FUI `更新操作可用状态`）；水印语义见 WATER_NOTE。
                        ui.add_enabled_ui(!builtin, |ui| {
                            widgets::text_field(
                                ui,
                                "preset-note",
                                &mut state.preset.preset_note,
                                WATER_NOTE,
                                note_width,
                            );
                        });
                        ui.add_space(gap);
                        let note = ui
                            .add_enabled_ui(!builtin, |ui| widgets::secondary_button(ui, "变更备注"))
                            .inner;
                        let note = button_tooltip(
                            note,
                            "把备注写回选中的用户/社区预设文件",
                            "内置预设只读：切换到“用户自定义”后可修改备注",
                        );
                        if note.clicked() {
                            update_note(state, ui, &store);
                        }
                    },
                );
            } else {
                ui.vertical(|ui| {
                    ui.add_enabled_ui(!builtin, |ui| {
                        widgets::text_field(
                            ui,
                            "preset-note",
                            &mut state.preset.preset_note,
                            WATER_NOTE,
                            row_width.max(48.0),
                        );
                    });
                    ui.add_space(4.0);
                    let note = ui
                        .add_enabled_ui(!builtin, |ui| widgets::secondary_button(ui, "变更备注"))
                        .inner;
                    let note = button_tooltip(
                        note,
                        "把备注写回选中的用户/社区预设文件",
                        "内置预设只读：切换到“用户自定义”后可修改备注",
                    );
                    if note.clicked() {
                        update_note(state, ui, &store);
                    }
                });
            }
        });
            },
        );
    });
}

/// 左侧预设列表栏（单击预览、双击加载、用户来源拖拽排序、Delete 删除）。
fn list_column(
    ui: &mut egui::Ui,
    state: &mut AppState,
    store: &PresetStore,
    theme: Theme,
    height: f32,
) {
    widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height((height - 20.0).max(160.0));
            widgets::param_group_title(
                ui,
                format!(
                    "{}预设（{}）",
                    source_label(state.preset_source),
                    state.preset_list.len()
                ),
            );
            ui.add_space(4.0);
            let can_drag = state.preset_source == PresetSource::User;
            let list_height = (height - 92.0).max(180.0);
            let mut drag = ui.data(|data| data.get_temp::<DragState>(drag_id()));
            let mut drag_released = false;
            let preset_scroll = egui::ScrollArea::vertical()
                .id_salt("preset-list")
                .auto_shrink([false, false])
                .max_height(list_height)
                .show(ui, |ui| {
                    let entries = state.preset_list.clone();
                    let mut row_rects: Vec<egui::Rect> = Vec::with_capacity(entries.len());
                    for (index, entry) in entries.iter().enumerate() {
                        let selected = state
                            .selected_preset_name
                            .as_deref()
                            .is_some_and(|name| name == entry.name);
                        let name_text =
                            widgets::ellipsize(ui, &entry.name, ui.available_width() - 12.0, None);
                        let mut button = egui::Button::selectable(
                            selected,
                            egui::RichText::new(name_text).size(theme.font_body),
                        );
                        if can_drag {
                            button = button.sense(egui::Sense::click_and_drag());
                        }
                        let response = ui.add(button);
                        let response = if entry.note.trim().is_empty() {
                            response
                        } else {
                            response.on_hover_text(entry.note.trim())
                        };
                        row_rects.push(response.rect);
                        if can_drag {
                            if response.drag_started() {
                                drag = Some(DragState {
                                    from: index,
                                    insert_at: index,
                                });
                            }
                            if response.drag_stopped() {
                                drag_released = true;
                            }
                        }
                        // Enter/Space 在焦点行上 = 选中 + 加载（等价双击）。egui 按钮对 Enter/Space
                        // 的假点击只等价单击，所以这里显式补“加载”，与双击语义一致。
                        let keyboard_activate = response.has_focus()
                            && ui.input(|input| {
                                input.key_pressed(egui::Key::Enter)
                                    || input.key_pressed(egui::Key::Space)
                            });
                        if response.double_clicked() || keyboard_activate {
                            select_entry(ui, state, store, entry);
                            load_preset(state, ui, store);
                        } else if response.clicked() {
                            select_entry(ui, state, store, entry);
                        }
                        ui.add_space(2.0);
                    }

                    // 拖拽落点指示与排序落盘（仅用户来源；顺序写入 `.preset-order.txt`）。
                    if can_drag && let Some(mut active) = drag {
                        if let Some(pointer_y) = ui
                            .ctx()
                            .input(|input| input.pointer.interact_pos())
                            .map(|pos| pos.y)
                        {
                            active.insert_at = drop_index(pointer_y, &row_rects);
                        }
                        if let Some(first) = row_rects.first() {
                            let boundary = row_rects.get(active.insert_at).map_or_else(
                                || {
                                    row_rects
                                        .last()
                                        .map_or_else(|| first.bottom(), |rect| rect.bottom())
                                },
                                |rect| rect.top(),
                            );
                            ui.painter().hline(
                                first.x_range(),
                                boundary,
                                egui::Stroke::new(2.0, theme.accent),
                            );
                        }
                        if drag_released {
                            if !reorder_is_noop(active.from, active.insert_at) {
                                let reordered = reordered_entries(
                                    &state.preset_list,
                                    active.from,
                                    active.insert_at,
                                );
                                commit_reorder(state, store, reordered);
                            }
                            drag = None;
                        } else {
                            drag = Some(active);
                        }
                    }
                });
            crate::wheel::record_scroll_target(
                ui,
                &preset_scroll,
                crate::wheel::TargetKind::Rows,
                theme.item_height,
            );
            ui.data_mut(|data| match drag {
                Some(active) => {
                    data.insert_temp(drag_id(), active);
                }
                None => {
                    data.remove_temp::<DragState>(drag_id());
                }
            });

            // 3FUI `MLB_预设列表.KeyDown`：Delete 删除选中项。
            // 守卫收窄为「文本输入获得焦点」（名称/备注框等）：预设列表行自身持有键盘焦点时
            // Delete/Alt+↑/↓ 仍然可用；拖拽中不响应。
            let typing = ui.ctx().text_edit_focused();
            if !typing
                && drag.is_none()
                && ui.input(|input| input.key_pressed(egui::Key::Delete))
                && let Some(confirm) = request_delete(state)
            {
                store_pending(ui, Some(confirm));
            }
            // 拖拽排序的键盘替代：用户来源下 Alt+↑/↓ 移动选中预设（写入同一排序文件）。
            if can_drag && !typing && drag.is_none() {
                let alt_up = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp));
                let alt_down = ui.input_mut(|input| {
                    input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown)
                });
                if alt_up || alt_down {
                    ui.ctx()
                        .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
                    let index = state.selected_preset_name.as_deref().and_then(|name| {
                        state
                            .preset_list
                            .iter()
                            .position(|entry| entry.name == name)
                    });
                    if let Some(from) = index
                        && let Some(insert_at) =
                            keyboard_reorder_insert_at(from, state.preset_list.len(), alt_up)
                    {
                        let reordered = reordered_entries(&state.preset_list, from, insert_at);
                        commit_reorder(state, store, reordered);
                    }
                }
            }
        });
}

/// 参数总览只读预览栏：经共享 `components::overview` 渲染（类别着色、无行号、`surface=None`）。
fn overview_preview_card(
    ui: &mut egui::Ui,
    preview: Option<&PresetPreview>,
    theme: Theme,
    height: f32,
) {
    widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height((height - 20.0).max(160.0));
            widgets::param_group_title(ui, "参数总览");
            if let Some(error) = preview.and_then(|preview| preview.error.as_ref()) {
                widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
                return;
            }
            let empty = OverviewDocument::from_lines(Vec::new(), PREVIEW_EMPTY_TEXT);
            let document = preview.map_or(&empty, |preview| &preview.overview);
            let view_height = (height - 74.0).max(140.0);
            let view_width = ui.available_width().max(1.0);
            let (view_rect, _) =
                ui.allocate_exact_size(egui::vec2(view_width, view_height), egui::Sense::hover());
            let mut view_ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("preset-overview-preview-ui")
                    .max_rect(view_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            view_ui.set_clip_rect(view_rect);
            let _ = show_document(
                &mut view_ui,
                theme,
                document,
                "preset-overview-preview",
                OverviewViewConfig {
                    show_line_numbers: false,
                    surface: OverviewSurface::None,
                    padding: egui::Margin::ZERO,
                    font: egui::FontId::proportional(theme.font_small),
                    line_height: None,
                    wrap: true,
                    gutter_min_width: 29.0,
                    gutter_gap: 10.0,
                },
            );
        });
}

/// 命令行预览只读栏。
fn command_preview_card(
    ui: &mut egui::Ui,
    preview: Option<&PresetPreview>,
    theme: Theme,
    height: f32,
) {
    widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height((height - 20.0).max(160.0));
            widgets::param_group_title(ui, "命令行预览");
            let Some(preview) = preview else {
                widgets::wrapped_label(
                    ui,
                    "选择预设后显示命令行预览",
                    theme.text_secondary,
                    theme.font_small,
                );
                return;
            };
            if let Some(error) = &preview.error {
                widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
                return;
            }
            let wrap_width = (ui.available_width() - 8.0).max(120.0);
            let preview_line_height =
                ui.fonts_mut(|fonts| fonts.row_height(&egui::FontId::monospace(theme.font_mono)));
            let preview_scroll = egui::ScrollArea::vertical()
                .id_salt("preset-command-preview")
                .auto_shrink([false, false])
                .max_height((height - 74.0).max(140.0))
                .show(ui, |ui| {
                    let job = widgets::cjk_layout_job(
                        preview.command.clone(),
                        egui::FontId::monospace(theme.font_mono),
                        theme.text,
                        wrap_width,
                    );
                    ui.add(egui::Label::new(job).selectable(true));
                });
            crate::wheel::record_scroll_target(
                ui,
                &preview_scroll,
                crate::wheel::TargetKind::Text,
                preview_line_height,
            );
        });
}

/// 预览数据（选中预设的总览/命令行；不修改当前参数面板）。
#[derive(Debug, Clone, Default)]
struct PresetPreview {
    /// 预览对应的预设名（用于判断缓存是否仍匹配选中项）。
    name: String,
    /// 参数总览文档（行 + 回退文本；类别/警告元数据来自 core）。
    overview: OverviewDocument,
    /// 命令行预览。
    command: String,
    /// 读取失败原因（成功时为 `None`）。
    error: Option<String>,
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
            overview: OverviewDocument::from_lines(
                preset_overview_lines(&preset),
                PREVIEW_EMPTY_TEXT,
            ),
            command: preset_command_preview(&preset),
            error: None,
        },
        Err(error) => PresetPreview {
            name: name.to_owned(),
            overview: OverviewDocument::from_lines(Vec::new(), PREVIEW_EMPTY_TEXT),
            command: String::new(),
            error: Some(format!("读取失败：{error}")),
        },
    }
}

/// 预览来自当前 `state.preset`（读取成功后使用，避免再次读盘）。
fn preview_from_current(state: &AppState, name: &str) -> PresetPreview {
    PresetPreview {
        name: name.to_owned(),
        overview: OverviewDocument::from_lines(
            preset_overview_lines(&state.preset),
            PREVIEW_EMPTY_TEXT,
        ),
        command: preset_command_preview(&state.preset),
        error: None,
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
    if let Some(selected) = state.selected_preset_name.clone()
        && !state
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

/// 载入预设到参数面板（双击）。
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

/// “保存新预设”点击：计算最终唯一名并请求确认。
fn request_save_new(state: &mut AppState, store: &PresetStore) -> Option<PendingConfirm> {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return None;
    }
    let base = requested_save_name(state);
    match store.unique_user_name(&base) {
        Ok(name) => Some(PendingConfirm {
            kind: PendingKind::SaveNew,
            name,
        }),
        Err(error) => {
            state.error(format!("无法为预设生成唯一名称：{error}"));
            None
        }
    }
}

/// 确认后创建新用户预设（绝不覆盖；成功后切到用户来源并选中新项）。
fn perform_save_new(state: &mut AppState, ui: &egui::Ui, store: &PresetStore, name: &str) {
    match store.save_new(name, &state.preset, state.preset.extra_save_output_location) {
        Ok(saved_name) => {
            state.preset_source = PresetSource::User;
            state.selected_preset_name = Some(saved_name.clone());
            state.preset_name_input = saved_name.clone();
            state.preset_modified = false;
            state.preset_list_dirty = true;
            refresh_list(state, store);
            store_preview(ui, build_preview(store, &saved_name, PresetSource::User));
            state.info(format!("已新建预设：{saved_name}"));
        }
        Err(error) => state.error(format!("新建预设失败：{error}")),
    }
}

/// “覆盖保存当前”点击：只允许用户来源且已选中，请求二次确认。
fn request_overwrite(state: &mut AppState) -> Option<PendingConfirm> {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return None;
    }
    if state.preset_source == PresetSource::Community {
        state.error("社区预设只读：请先用“保存新预设”另存到用户自定义，再修改");
        return None;
    }
    let name = state.selected_preset_name.clone()?;
    Some(PendingConfirm {
        kind: PendingKind::Overwrite,
        name,
    })
}

/// 确认后覆盖选中用户预设（文件已不存在时刷新列表并提示）。
fn perform_overwrite(state: &mut AppState, ui: &egui::Ui, store: &PresetStore, name: &str) {
    if !store.user_preset_path(name).is_file() {
        state.preset_list_dirty = true;
        refresh_list(state, store);
        state.error("选中的预设文件已不存在，列表已刷新");
        return;
    }
    match store.save_with_output_location(
        name,
        &state.preset,
        state.preset.extra_save_output_location,
    ) {
        Ok(saved_name) => {
            state.preset_source = PresetSource::User;
            state.selected_preset_name = Some(saved_name.clone());
            state.preset_name_input = saved_name.clone();
            state.preset_modified = false;
            state.preset_list_dirty = true;
            refresh_list(state, store);
            store_preview(ui, build_preview(store, &saved_name, PresetSource::User));
            state.info(format!("已覆盖保存预设：{saved_name}"));
        }
        Err(error) => state.error(format!("覆盖保存失败：{error}")),
    }
}

/// 删除请求：只做校验并返回待确认操作（Linux 永久删除前确认）。
fn request_delete(state: &mut AppState) -> Option<PendingConfirm> {
    let Some(name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择要删除的预设");
        return None;
    };
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设不能删除");
        return None;
    }
    Some(PendingConfirm {
        kind: PendingKind::Delete,
        name,
    })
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

/// 删除指定用户/社区预设（内置只读；确认后调用）。
///
/// 3FUI 删除到 Windows 回收站；Linux 没有等价回收站且本仓库未引入回收站依赖，
/// 因此这里调用 `PresetStore::delete` 永久删除（平台限制）。
fn delete_preset(state: &mut AppState, ui: &egui::Ui, store: &PresetStore, name: &str) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设不能删除");
        return;
    }
    let old_index = state
        .preset_list
        .iter()
        .position(|entry| entry.name == name)
        .unwrap_or(0);
    match store.delete(name) {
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

/// 从原生文件对话框导入 3FUI 预设（可多选；同名自动追加序号，不覆盖）。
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

/// 导出选中的用户/社区预设文件(3FUI `.vb:499-512`)。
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

/// `重置整个面板`：把当前参数面板恢复为默认预设并清空名称（3FUI `重置面板`：
/// 重置所有参数页 + 清空名称输入，列表选中项与预览保持不变）。
fn reset_panel(state: &mut AppState) {
    state.preset = PresetV6::default();
    state.preset_name_input.clear();
    state.preset_modified = true;
    state.info("已重置参数面板");
}

/// 拖拽落点下标（`0..=行数`）：按指针纵坐标与各行中心比较。
fn drop_index(pointer_y: f32, rows: &[egui::Rect]) -> usize {
    rows.iter()
        .position(|rect| pointer_y < rect.center().y)
        .unwrap_or(rows.len())
}

/// 键盘排序（Alt+↑/↓）在 `reordered_entries` 里的落点；越界返回 `None`。
///
/// `insert_at` 是“删除前坐标”：上移落到 `from-1`，下移落到 `from+2`（等价于向后一位）。
fn keyboard_reorder_insert_at(from: usize, len: usize, up: bool) -> Option<usize> {
    if len == 0 || from >= len {
        return None;
    }
    if up {
        from.checked_sub(1)
    } else {
        (from + 2 <= len).then_some(from + 2)
    }
}

/// 落点是否为“无变化”（落在自身之前或之后紧邻位置）。
fn reorder_is_noop(from: usize, insert_at: usize) -> bool {
    insert_at == from || insert_at == from + 1
}

/// 按拖拽结果重排列表（`insert_at` 为删除前坐标，`0..=len`）。
fn reordered_entries(
    entries: &[PresetListEntry],
    from: usize,
    insert_at: usize,
) -> Vec<PresetListEntry> {
    if from >= entries.len() || reorder_is_noop(from, insert_at) {
        return entries.to_vec();
    }
    let mut result = entries.to_vec();
    let item = result.remove(from);
    let target = if insert_at > from {
        insert_at - 1
    } else {
        insert_at
    };
    result.insert(target.min(result.len()), item);
    result
}

/// 排序文件行格式：每行一个含扩展名的文件名（上游 `.preset-order.txt`）。
fn order_file_names(entries: &[PresetListEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| format!("{}.json", entry.name))
        .collect()
}

/// 把重排结果写回 `.preset-order.txt` 并更新内存列表（拖拽与键盘 Alt+↑/↓ 共用）。
fn commit_reorder(state: &mut AppState, store: &PresetStore, reordered: Vec<PresetListEntry>) {
    match store.write_order(&order_file_names(&reordered)) {
        Ok(()) => {
            state.preset_list = reordered;
            state.info("已更新用户预设排序");
        }
        Err(error) => {
            state.error(format!("保存预设排序失败：{error}"));
            // 失败时回退为磁盘顺序（下一次刷新重新读取排序文件）。
            state.preset_list_dirty = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-{tag}-{}",
            std::process::id()
        ));
        // 保证默认“用户自定义”来源下的用户目录为空，避免历史残留影响列表断言。
        let _ = std::fs::remove_dir_all(&root);
        AppState::new(DataPaths::from_root(&root), Settings::default())
    }

    /// 跑两帧无输入事件的管理器页（用于默认来源/列表刷新断言）。
    fn render_manager_two_frames(state: &mut AppState) {
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<crate::events::UiCommand>();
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
                render(state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
    }

    fn entry(name: &str, source: PresetSource) -> PresetListEntry {
        PresetListEntry {
            name: name.to_owned(),
            note: String::new(),
            source,
        }
    }

    #[test]
    fn source_labels_match_3fui_designer() {
        assert_eq!(source_label(PresetSource::Builtin), "开发者内置");
        assert_eq!(source_label(PresetSource::User), "用户自定义");
        assert_eq!(source_label(PresetSource::Community), "从社区下载");
    }

    #[test]
    fn pending_confirm_messages_are_actionable() {
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::SaveNew,
                name: "我的预设-2".to_owned(),
            }
            .message(),
            "确认新建用户预设：我的预设-2？"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::Overwrite,
                name: "我的预设".to_owned(),
            }
            .message(),
            "确认覆盖当前预设：我的预设？"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::Reset,
                name: String::new(),
            }
            .message(),
            "确认重置当前参数面板的全部参数？"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::Delete,
                name: "旧预设".to_owned(),
            }
            .message(),
            "确认删除预设：旧预设？（Linux 为永久删除，不可恢复）"
        );
    }

    #[test]
    fn can_overwrite_only_for_user_source_with_selection() {
        let mut state = test_state("overwrite-gate");
        state.preset_source = PresetSource::User;
        assert!(!can_overwrite(&state), "未选中时不可覆盖");
        state.selected_preset_name = Some("甲".to_owned());
        assert!(can_overwrite(&state));
        state.preset_source = PresetSource::Community;
        assert!(!can_overwrite(&state), "社区预设只读");
        state.preset_source = PresetSource::Builtin;
        assert!(!can_overwrite(&state), "内置预设只读");
        assert_eq!(
            requested_save_name(&state),
            "",
            "名称输入为空时交给 safe_file_name 回退时间戳名"
        );
        state.preset_name_input = "  新名字  ".to_owned();
        assert_eq!(
            requested_save_name(&state),
            "新名字",
            "名称输入优先并清理空白"
        );
    }

    #[test]
    fn drop_index_maps_pointer_to_insert_position() {
        let rows: Vec<egui::Rect> = (0..3)
            .map(|index| {
                egui::Rect::from_min_size(
                    egui::pos2(0.0, index as f32 * 22.0),
                    egui::vec2(200.0, 20.0),
                )
            })
            .collect();
        assert_eq!(drop_index(-5.0, &rows), 0, "列表上方 → 最前");
        assert_eq!(drop_index(5.0, &rows), 0, "第一行上半 → 最前");
        assert_eq!(drop_index(15.0, &rows), 1, "第一行下半 → 第二行之前");
        assert_eq!(drop_index(35.0, &rows), 2);
        assert_eq!(drop_index(100.0, &rows), 3, "列表下方 → 末尾");
        assert_eq!(drop_index(0.0, &[]), 0, "空列表 → 0");
    }

    #[test]
    fn reordered_entries_moves_item_to_drop_position() {
        let entries = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
            entry("丙", PresetSource::User),
            entry("丁", PresetSource::User),
        ];
        fn names(entries: &[PresetListEntry]) -> Vec<&str> {
            entries.iter().map(|entry| entry.name.as_str()).collect()
        }
        // 甲 拖到 丙 之前（落点在原始列表下标 2）。
        let moved = reordered_entries(&entries, 0, 2);
        assert_eq!(names(&moved), vec!["乙", "甲", "丙", "丁"]);
        // 丁 拖到最前。
        let moved = reordered_entries(&entries, 3, 0);
        assert_eq!(names(&moved), vec!["丁", "甲", "乙", "丙"]);
        // 乙 拖到末尾。
        let moved = reordered_entries(&entries, 1, 4);
        assert_eq!(names(&moved), vec!["甲", "丙", "丁", "乙"]);
        // 落在自身前后 = 无变化。
        assert_eq!(names(&reordered_entries(&entries, 1, 1)), names(&entries));
        assert_eq!(names(&reordered_entries(&entries, 1, 2)), names(&entries));
        assert!(reorder_is_noop(3, 4));
        assert!(!reorder_is_noop(0, 4));
        // 排序文件行格式：含扩展名的文件名。
        assert_eq!(
            order_file_names(&entries),
            vec!["甲.json", "乙.json", "丙.json", "丁.json"]
        );
    }

    /// 拖拽重排后的顺序写入 `.preset-order.txt`，重新读取列表时保持。
    #[test]
    fn drag_order_is_persisted_and_reloaded() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-drag-order-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        for name in ["甲", "乙", "丙"] {
            store
                .save(name, &PresetV6::default())
                .expect("保存排序测试预设");
        }
        let list: Vec<PresetListEntry> = store
            .list_user()
            .expect("列出用户预设")
            .into_iter()
            .map(|entry| PresetListEntry {
                name: entry.name,
                note: entry.note,
                source: PresetSource::User,
            })
            .collect();
        assert_eq!(
            list.iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["甲", "乙", "丙"]
        );
        // 把“丙”拖到最前并落盘。
        let reordered = reordered_entries(&list, 2, 0);
        store
            .write_order(&order_file_names(&reordered))
            .expect("写入排序");
        let reloaded = store.list_user().expect("重新列出用户预设");
        assert_eq!(
            reloaded
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["丙", "甲", "乙"]
        );
        // 新建预设仍追加到排序末尾，不破坏拖拽结果。
        store
            .save_new("丁", &PresetV6::default(), false)
            .expect("保存新预设");
        let after_new = store.list_user().expect("新建后列表");
        assert_eq!(
            after_new
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["丙", "甲", "乙", "丁"]
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn save_new_flow_uses_unique_name_and_selects_it() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-save-new-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        store
            .save("甲", &PresetV6::default())
            .expect("保存既有预设");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.preset.preset_note = "新内容".to_owned();
        state.preset_name_input = "甲".to_owned();

        let (_cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<crate::events::UiCommand>();
        let ctx = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        let mut pending = None;
        let mut output = ctx.run_ui(raw(), |_ui| {
            pending = request_save_new(&mut state, &store);
        });
        output.textures_delta.clear();
        let pending = pending.expect("保存新预设应进入确认流程");
        assert_eq!(pending.kind, PendingKind::SaveNew);
        assert_eq!(pending.name, "甲-2", "确认框应显示最终唯一名");
        assert!(store.user_dir().join("甲.json").is_file());
        assert!(
            !store.user_dir().join("甲-2.json").exists(),
            "确认前不得写入"
        );

        let mut output = ctx.run_ui(raw(), |ui| {
            perform_save_new(&mut state, ui, &store, &pending.name);
        });
        output.textures_delta.clear();
        assert!(store.user_dir().join("甲-2.json").is_file());
        assert_eq!(
            store.load("甲-2").expect("读取新预设").preset_note,
            "新内容"
        );
        assert_eq!(state.selected_preset_name.as_deref(), Some("甲-2"));
        assert_eq!(state.preset_source, PresetSource::User);
        assert!(!state.preset_modified);
        assert!(state.preset_list.iter().any(|entry| entry.name == "甲-2"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn delete_waits_for_confirmation_and_removes_after() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-delete-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        store.save("待删", &PresetV6::default()).expect("保存预设");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.selected_preset_name = Some("待删".to_owned());
        state.preset_name_input = "待删".to_owned();
        state.preset_list = vec![entry("待删", PresetSource::User)];

        let (_cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<crate::events::UiCommand>();
        let ctx = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        let mut pending = None;
        let mut output = ctx.run_ui(raw(), |_ui| {
            pending = request_delete(&mut state);
        });
        output.textures_delta.clear();
        let pending = pending.expect("删除应进入确认流程");
        assert_eq!(pending.kind, PendingKind::Delete);
        assert_eq!(pending.name, "待删");
        assert!(
            store.user_dir().join("待删.json").is_file(),
            "确认前不得删除"
        );

        let mut output = ctx.run_ui(raw(), |ui| {
            delete_preset(&mut state, ui, &store, &pending.name);
        });
        output.textures_delta.clear();
        assert!(!store.user_dir().join("待删.json").exists());
        assert!(state.preset_list.is_empty());
        assert!(state.selected_preset_name.is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn overwrite_missing_file_refreshes_list_and_reports_error() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-overwrite-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.selected_preset_name = Some("已消失".to_owned());

        let (_cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<crate::events::UiCommand>();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| {
                perform_overwrite(&mut state, ui, &store, "已消失");
            },
        );
        output.textures_delta.clear();
        assert!(!store.user_dir().join("已消失.json").exists());
        assert!(!state.preset_list_dirty, "刷新列表后清空脏标记");
        let last = state.notifications.back().expect("应提示文件已不存在");
        assert!(last.text.contains("已不存在"), "提示：{}", last.text);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 断损坏的预设文件时，预览区显示“读取失败：…”而不是静默空白。
    #[test]
    fn broken_preset_preview_reports_read_failure() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-broken-preview-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        std::fs::create_dir_all(store.user_dir()).expect("创建用户目录");
        std::fs::write(store.user_dir().join("损坏.json"), b"{ not json").expect("写坏文件");
        let preview = build_preview(&store, "损坏", PresetSource::User);
        let error = preview.error.expect("应报告读取失败");
        assert!(error.starts_with("读取失败："), "提示：{error}");
        assert!(preview.overview.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    /// 默认来源“用户自定义”+ 空用户目录：首帧列表为空、无选中、不 panic。
    #[test]
    fn renders_manager_page_with_default_user_source_and_empty_dir() {
        let mut state = test_state("ui-user-empty");
        assert_eq!(state.preset_source, PresetSource::User);
        render_manager_two_frames(&mut state);
        assert!(
            state.preset_list.is_empty(),
            "空用户目录应显示空列表：{:?}",
            state.preset_list
        );
        assert!(!state.preset_list_dirty, "渲染后应完成列表刷新");
        // 首次刷新列表不自动选中（3FUI 空白选择 + 空预览）。
        assert!(state.selected_preset_name.is_none());
    }

    /// 内置来源：列表加载开发者内置预设、不自动选中；只读门控仍生效。
    #[test]
    fn renders_manager_page_with_builtin_source_read_only() {
        let mut state = test_state("ui-builtin");
        state.preset_source = PresetSource::Builtin;
        render_manager_two_frames(&mut state);
        assert_eq!(state.preset_source, PresetSource::Builtin);
        assert!(!state.preset_list.is_empty(), "内置来源应有开发者内置预设");
        assert!(
            state
                .preset_list
                .iter()
                .all(|entry| entry.source == PresetSource::Builtin)
        );
        assert!(state.selected_preset_name.is_none(), "首帧不自动选中");
        assert!(!can_overwrite(&state), "内置来源不可覆盖");
    }

    #[test]
    fn reset_panel_restores_default_preset_and_clears_name() {
        let mut state = test_state("reset");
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
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-user-test-{}",
            std::process::id()
        ));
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
            assert!(!preview.overview.is_empty());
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
            delete_preset(&mut state, ui, &store, "乙");
        });
        output.textures_delta.clear();
        assert!(!store.user_dir().join("乙.json").exists());
        assert!(state.preset_list.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    /// 收集一帧中所有文本形状的文本 + 实际矩形（布局几何断言用）。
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
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// 名称行布局预算——1184×661 最小窗口下名称框 ≥160 且名称+按钮+间距不超行宽。
    #[test]
    fn name_row_layout_keeps_rename_button_inside_row() {
        const CONTENT_WIDTH: f32 = 734.0; // 1184 窗口 - 侧栏 200 - 二级导航 210 - 边距 40
        const OVERWRITE_WIDTH: f32 = 100.0;
        const RENAME_WIDTH: f32 = 74.0;
        let available = CONTENT_WIDTH - OVERWRITE_WIDTH - NAME_ROW_GAP;
        let layout = name_row_layout(available, CONTENT_WIDTH, RENAME_WIDTH);
        assert!(!layout.on_own_row, "最小窗口下名称框仍可与按钮同行");
        assert!(
            layout.name_width >= NAME_ROW_MIN_WIDTH,
            "名称框过窄：{}",
            layout.name_width
        );
        assert!(
            OVERWRITE_WIDTH + NAME_ROW_GAP + layout.name_width + NAME_ROW_GAP + RENAME_WIDTH
                <= CONTENT_WIDTH,
            "名称行总宽超出可用宽度：{:?}",
            layout
        );

        // 极窄窗口：名称输入与按钮独立成行，按钮不得被裁掉。
        let layout = name_row_layout(140.0, 300.0, RENAME_WIDTH);
        assert!(layout.on_own_row);
        assert!(layout.name_width >= 120.0);
        assert!(layout.name_width + NAME_ROW_GAP + RENAME_WIDTH <= 300.0);
    }

    /// 渲染回归：1184×661 最小窗口（内容宽 734）下「变更名称」按钮仍在可视区内。
    #[test]
    fn rename_button_stays_visible_at_min_window_width() {
        const CONTENT_WIDTH: f32 = 734.0;
        let mut state = test_state("rename-visible");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 661.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(CONTENT_WIDTH, 661.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        let (_, rename_rect) = texts
            .iter()
            .find(|(text, _)| text == "变更名称")
            .expect("预设管理行 B 应渲染「变更名称」按钮");
        assert!(
            rename_rect.right() <= CONTENT_WIDTH,
            "「变更名称」被挤出可视区：{rename_rect:?}，内容宽 {CONTENT_WIDTH}"
        );
        assert!(rename_rect.width() > 20.0, "「变更名称」宽度异常");
        assert!(
            texts.iter().any(|(text, _)| text == WATER_NAME),
            "名称输入框水印应可见（保证名称控件已渲染）"
        );
    }

    /// 960×540@2.0 等效逻辑宽：工具条按钮整项折行，不压成竖排、不越出右安全区。
    #[test]
    fn toolbar_buttons_wrap_inside_at_960_logical_width() {
        for theme in [Theme::dark(), Theme::light()] {
            let output = render_manager_shell(theme, 960.0, 1400.0, "dpi200", |_| {});
            let texts = collect_text_rects(&output);
            let reserve = theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
            let limit = 960.0 - 20.0 - reserve;
            let find = |needle: &str| -> egui::Rect {
                texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
            };
            // 底部「变更备注」在 960 宽时因三栏纵向堆叠落到滚动区下方，由
            // layout_probe 矩阵 B（完整记录控件矩形）覆盖；这里验证首屏工具条按钮。
            for button in ["保存新预设", "重置整个面板", "变更名称", "导出"] {
                let rect = find(button);
                assert!(
                    rect.right() <= limit,
                    "按钮「{button}」超出右安全区：{rect:?}（上限 {limit}）"
                );
                assert!(
                    rect.height() <= 30.0,
                    "按钮「{button}」文字不应被压成竖排多行：{rect:?}"
                );
            }
            // 行 A 在窄窗必须折行：导出/重置整项落到第二行，顺序仍为 导出 → 重置。
            let save = find("保存新预设");
            let export = find("导出");
            let reset = find("重置整个面板");
            assert!(
                export.center().y > save.center().y + 10.0,
                "行 A 应在窄窗折行：{save:?} vs {export:?}"
            );
            assert!(
                (reset.center().y - export.center().y).abs() <= 2.0
                    && reset.left() > export.right(),
                "折行后「重置整个面板」应紧随「导出」同行：{export:?} vs {reset:?}"
            );
        }
    }

    /// 6.6.8 §5.1：行 A「来源 → 保存新预设 → 额外保存输出位置 → 导入 → 导出 → 重置整个面板」
    /// 与行 B「覆盖保存当前 → 名称 → 变更名称」各一行；底部备注行「备注(Fill)→ 变更备注」。
    #[test]
    fn toolbar_row_order_matches_6_6_8_spec() {
        const CONTENT_WIDTH: f32 = 734.0;
        let mut state = test_state("toolbar-order");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(CONTENT_WIDTH, 900.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        let find = |needle: &str| -> egui::Rect {
            texts
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        // 行 A：6.6.8 指定顺序（保存新预设 → 额外保存输出位置 → 导入 → 导出 → 重置整个面板）。
        let row_a = [
            find("保存新预设"),
            find("额外保存输出位置"),
            find("导入"),
            find("导出"),
            find("重置整个面板"),
        ];
        for pair in row_a.windows(2) {
            assert!(
                (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                "行 A 控件应同行：{pair:?}"
            );
            assert!(
                pair[1].left() > pair[0].right(),
                "行 A 顺序应为 保存新预设→额外保存输出位置→导入→导出→重置整个面板：{pair:?}"
            );
        }
        // 行 B：覆盖保存当前 → 名称(Fill)→ 变更名称。
        let overwrite = find("覆盖保存当前");
        let name = find(WATER_NAME);
        let rename = find("变更名称");
        for (left, right) in [(&overwrite, &name), (&name, &rename)] {
            assert!(
                (right.center().y - left.center().y).abs() <= 2.0,
                "行 B 控件应同行：{left:?} vs {right:?}"
            );
            assert!(
                right.left() > left.right(),
                "行 B 顺序错误：{left:?} vs {right:?}"
            );
        }
        assert!(
            name.width() > 200.0,
            "名称输入框应为 Fill 宽（>200），实际 {}",
            name.width()
        );
        assert!(
            row_a[0].top() < overwrite.top()
                && (overwrite.center().y - name.center().y).abs() <= 2.0,
            "行 A 应在行 B 之上且行 B 内控件同行：保存新预设={:?} 覆盖保存当前={:?} 名称={:?}",
            row_a[0],
            overwrite,
            name
        );
        // 底部备注行：备注(Fill)→ 变更备注；在行 B 之下。
        let note = find(WATER_NOTE);
        let note_button = {
            let mut rect = None;
            for (text, rect_) in &texts {
                if text == "变更备注" {
                    rect = Some(*rect_);
                    break;
                }
            }
            rect.expect("应渲染「变更备注」按钮")
        };
        assert!(
            (note.center().y - note_button.center().y).abs() <= 2.0,
            "备注行应同行：{note:?} vs {note_button:?}"
        );
        assert!(
            note.left() < note_button.left() && note.right() < note_button.left(),
            "备注输入应在变更备注左侧"
        );
        assert!(
            note.top() > rename.bottom(),
            "备注行应在行 B 之下：{note:?} vs {rename:?}"
        );
    }

    /// 备注行宽度预算：1184×661 最小窗口下备注框为 Fill(>400)，「变更备注」完整可见。
    #[test]
    fn note_row_keeps_remark_button_visible_at_min_window() {
        use crate::layout_probe::{KIND_SECONDARY_BUTTON, KIND_TEXT_FIELD, ProbeSession};
        use crate::state::{Page, ParamPage};

        let mut state = test_state("note-probe");
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Manager;
        let session = ProbeSession::new(1.0);
        let records = session.render(&mut state, 1184.0, 661.0);
        let note = records
            .iter()
            .find(|record| record.kind == KIND_TEXT_FIELD && record.label.contains("preset-note"))
            .expect("备注输入框应记录到 probe");
        let button = records
            .iter()
            .find(|record| {
                record.kind == KIND_SECONDARY_BUTTON && record.label.contains("变更备注")
            })
            .expect("变更备注按钮应记录到 probe");
        assert!(
            note.rect.width() > 400.0,
            "备注输入框应为 Fill 宽，实际 {}",
            note.rect.width()
        );
        assert!(
            (note.rect.center().y - button.rect.center().y).abs() <= 2.0,
            "备注输入框与变更备注应同行：{:?} vs {:?}",
            note.rect,
            button.rect
        );
        assert!(
            note.rect.right() < button.rect.left(),
            "变更备注应在备注输入框右侧且不重叠"
        );
        assert!(
            button.rect.right() <= 1184.0,
            "变更备注被挤出窗口：{:?}",
            button.rect
        );
    }

    #[test]
    fn keyboard_reorder_insert_at_moves_one_step_and_writes_same_order() {
        // 上移 insert_at=from-1；下移 insert_at=from+2（删除前坐标）；首尾越界不移动。
        assert_eq!(keyboard_reorder_insert_at(0, 4, true), None);
        assert_eq!(keyboard_reorder_insert_at(3, 4, false), None);
        assert_eq!(keyboard_reorder_insert_at(2, 4, true), Some(1));
        assert_eq!(keyboard_reorder_insert_at(2, 4, false), Some(4));
        assert_eq!(keyboard_reorder_insert_at(0, 0, true), None);
        // 与拖拽共用 reordered_entries：Alt+↑/↓ 的顺序结果与落盘数据一致。
        let entries = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
            entry("丙", PresetSource::User),
        ];
        fn names(entries: &[PresetListEntry]) -> Vec<&str> {
            entries.iter().map(|entry| entry.name.as_str()).collect()
        }
        let insert = keyboard_reorder_insert_at(2, 3, true).expect("丙可上移");
        let moved = reordered_entries(&entries, 2, insert);
        assert_eq!(names(&moved), vec!["甲", "丙", "乙"]);
        let insert = keyboard_reorder_insert_at(0, 3, false).expect("甲可下移");
        let moved = reordered_entries(&entries, 0, insert);
        assert_eq!(names(&moved), vec!["乙", "甲", "丙"]);
        // 键盘排序提示写进页面说明（可发现性）。
        assert!(PAGE_DESC.contains("Alt+↑/↓"));
    }

    // -----------------------------------------------------------------------
    // 键盘无障碍：预设行 Enter/Space 加载、Delete/Alt 守卫、事件级断言
    // -----------------------------------------------------------------------

    fn keyboard_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events,
            ..egui::RawInput::default()
        }
    }

    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// 只渲染左侧预设列表一帧（注入键盘事件）；返回本帧读到的待确认操作。
    ///
    /// `focus_text_edit=true` 时在列表前放一个聚焦的文本框，用于验证「文本输入焦点」守卫。
    fn render_list_frame(
        ctx: &egui::Context,
        state: &mut AppState,
        store: &PresetStore,
        events: Vec<egui::Event>,
        focus_text_edit: bool,
    ) -> Option<PendingConfirm> {
        let theme = state.theme;
        let mut pending_after = None;
        let mut text = String::new();
        let mut output = ctx.run_ui(keyboard_input(events), |ui| {
            if focus_text_edit {
                let edit = ui.add(egui::TextEdit::singleline(&mut text));
                edit.request_focus();
            }
            list_column(ui, state, store, theme, 420.0);
            pending_after = load_pending(ui);
        });
        output.textures_delta.clear();
        pending_after
    }

    fn builtin_entries(count: usize) -> Vec<PresetListEntry> {
        builtin_presets()
            .into_iter()
            .take(count)
            .map(|(name, _)| PresetListEntry {
                name: name.to_owned(),
                note: String::new(),
                source: PresetSource::Builtin,
            })
            .collect()
    }

    fn builtin_preset(name: &str) -> PresetV6 {
        builtin_presets()
            .into_iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, preset)| preset)
            .expect("内置预设应存在")
    }

    #[test]
    fn preset_row_enter_loads_preset_and_updates_preview() {
        let ctx = egui::Context::default();
        let mut state = test_state("enter-load");
        let store = PresetStore::new(state.data.preset_dir.clone());
        let entries = builtin_entries(2);
        let first = entries[0].name.clone();
        state.preset_source = PresetSource::Builtin;
        state.preset_list = entries;
        state.preset = PresetV6::default();
        let before = state.preset.clone();
        // 帧 1：Tab 聚焦列表首行；帧 2：Enter = 选中 + 加载（不是只选中）。
        render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        assert!(
            ctx.memory(|memory| memory.focused().is_some()),
            "Tab 应把焦点移到预设行"
        );
        assert_eq!(state.preset, before, "仅聚焦不应加载预设");
        render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            false,
        );
        assert_eq!(
            state.selected_preset_name.as_deref(),
            Some(first.as_str()),
            "Enter 应选中焦点行"
        );
        assert_eq!(state.preset, builtin_preset(&first), "Enter 应真正加载预设");
        assert_ne!(state.preset, before);
        let preview: Option<PresetPreview> = ctx.data(|data| data.get_temp(preview_id()));
        let preview = preview.expect("加载后应写入预览缓存");
        assert_eq!(preview.name, first);
        assert!(
            !preview.overview.is_empty() || !preview.command.is_empty(),
            "预览内容应随加载更新：{preview:?}"
        );
    }

    #[test]
    fn preset_row_space_loads_focused_second_row() {
        let ctx = egui::Context::default();
        let mut state = test_state("space-load");
        let store = PresetStore::new(state.data.preset_dir.clone());
        let entries = builtin_entries(2);
        let second = entries[1].name.clone();
        state.preset_source = PresetSource::Builtin;
        state.preset_list = entries;
        state.preset = PresetV6::default();
        // Tab 两次：焦点落到第二行；Space = 选中 + 加载。
        render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Space, egui::Modifiers::NONE)],
            false,
        );
        assert_eq!(state.selected_preset_name.as_deref(), Some(second.as_str()));
        assert_eq!(state.preset, builtin_preset(&second));
    }

    #[test]
    fn preset_row_delete_requests_confirm_when_row_focused() {
        let ctx = egui::Context::default();
        let mut state = test_state("delete-focused");
        let store = PresetStore::new(state.data.preset_dir.clone());
        state.preset_source = PresetSource::User;
        state.preset_list = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
        ];
        state.selected_preset_name = Some("甲".to_owned());
        // 行获得焦点后 Delete 仍应可用（守卫只针对文本输入焦点）。
        render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        let pending = render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Delete, egui::Modifiers::NONE)],
            false,
        );
        let pending = pending.expect("预设行聚焦时 Delete 应请求删除确认");
        assert_eq!(pending.kind, PendingKind::Delete);
        assert_eq!(pending.name, "甲");
    }

    #[test]
    fn preset_delete_ignored_while_text_edit_focused() {
        let ctx = egui::Context::default();
        let mut state = test_state("delete-guard");
        let store = PresetStore::new(state.data.preset_dir.clone());
        state.preset_source = PresetSource::User;
        state.preset_list = vec![entry("甲", PresetSource::User)];
        state.selected_preset_name = Some("甲".to_owned());
        // 文本输入框持有焦点：Delete 交给文本框，不触发删除确认。
        let pending = render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Delete, egui::Modifiers::NONE)],
            true,
        );
        assert!(pending.is_none(), "文本输入聚焦时 Delete 不应删除预设");
        assert_eq!(state.selected_preset_name.as_deref(), Some("甲"));
    }

    #[test]
    fn preset_row_alt_down_writes_order_file() {
        let ctx = egui::Context::default();
        let mut state = test_state("alt-order");
        let store = PresetStore::new(state.data.preset_dir.clone());
        state.preset_source = PresetSource::User;
        state.preset_list = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
        ];
        state.selected_preset_name = Some("甲".to_owned());
        // 焦点在预设行时 Alt+↓ 仍可用，并真正写回排序文件。
        render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        let pending = render_list_frame(
            &ctx,
            &mut state,
            &store,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::ALT),
                key_event(egui::Key::ArrowDown, egui::Modifiers::ALT),
            ],
            false,
        );
        assert!(pending.is_none());
        let names: Vec<&str> = state
            .preset_list
            .iter()
            .map(|item| item.name.as_str())
            .collect();
        assert_eq!(names, vec!["乙", "甲"], "Alt+↓ 应把选中预设下移一位");
        let content =
            std::fs::read_to_string(store.order_file()).expect("应写入 .preset-order.txt");
        assert_eq!(content.trim(), "乙.json\n甲.json");
    }

    fn render_manager_shell(
        theme: Theme,
        width: f32,
        height: f32,
        tag: &str,
        configure: impl FnOnce(&mut AppState),
    ) -> egui::FullOutput {
        use crate::state::{Page, ParamPage};
        let mut state = test_state(&format!("shell-{tag}-{width}-{height}"));
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Manager;
        state.theme = theme;
        configure(&mut state);
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        let mut output = None;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..egui::RawInput::default()
            };
            let mut frame = ctx.run_ui(input, |ui| {
                egui::Panel::top("manager-test-titlebar")
                    .exact_size(42.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::Panel::left("manager-test-sidebar")
                    .exact_size(200.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::ZERO))
                    .show(ui, |ui| {
                        crate::pages::render_page(state.page, &mut state, ui, &cmd_tx);
                    });
            });
            frame.textures_delta.clear();
            output = Some(frame);
        }
        output.expect("manager shell should render two frames")
    }

    #[derive(Default)]
    struct ManagerRightGeometry {
        content_right: f32,
        card_rects: Vec<egui::Rect>,
        scrollbar_rects: Vec<egui::Rect>,
    }

    fn manager_right_geometry(
        output: &egui::FullOutput,
        theme: &Theme,
        width: f32,
    ) -> ManagerRightGeometry {
        fn walk(shape: &egui::Shape, theme: &Theme, width: f32, out: &mut ManagerRightGeometry) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    if rect.left() >= 410.0 && rect.top() >= 42.0 {
                        out.content_right = out.content_right.max(rect.right());
                    }
                }
                egui::Shape::Rect(rect_shape) => {
                    let rect = rect_shape.rect;
                    let fill = rect_shape.fill;
                    if fill.a() == 0 {
                        return;
                    }
                    let is_scrollbar = rect.width() <= theme.scrollbar_width + 2.0
                        && rect.height() >= 20.0
                        && rect.left() >= width - 20.0 - theme.scrollbar_width - 12.0;
                    if is_scrollbar {
                        out.scrollbar_rects.push(rect);
                        return;
                    }
                    if rect.left() >= 410.0 && rect.top() >= 42.0 {
                        out.content_right = out.content_right.max(rect.right());
                    }
                    if fill == theme.list_surface
                        && rect.left() >= 420.0
                        && rect.width() > 120.0
                        && rect.height() > 150.0
                    {
                        out.card_rects.push(rect);
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, theme, width, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = ManagerRightGeometry::default();
        for clipped in &output.shapes {
            walk(&clipped.shape, theme, width, &mut out);
        }
        out
    }

    /// 回归（用户追加）：预设管理内容与滚动条之间只保留全局统一的内容间距
    /// （已移除页面本地右留白）；宽窗三栏等宽等高且不再因间距重复叠加顶出右界；
    /// 按钮/空态/预览内容都留在右安全区内；窄窗纵向堆叠。
    #[test]
    fn manager_content_keeps_right_safe_gutter_and_equal_columns() {
        for theme in [Theme::dark(), Theme::light()] {
            // 关闭滚动条入场动画，确保滚动槽出现时测量到完整的全局内容间距。
            let mut theme = theme;
            theme.animations = false;
            let reserve = theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
            for (width, height) in [(1200.0_f32, 700.0_f32), (1184.0, 661.0)] {
                let output = render_manager_shell(theme, width, height, "empty", |_| {});
                let geometry = manager_right_geometry(&output, &theme, width);
                // 无滚动条时内容可用满页内宽；出现滚动条时只让出滚动槽总宽（bar + 全局间距）。
                let limit = if geometry.scrollbar_rects.is_empty() {
                    width - 20.0
                } else {
                    width - 20.0 - reserve
                };
                assert!(
                    geometry.content_right <= limit + 0.75,
                    "预设管理内容右缘 {} 应留在上限 {limit} 内（滚动条={}，{width}×{height} light={}）",
                    geometry.content_right,
                    !geometry.scrollbar_rects.is_empty(),
                    theme.is_light()
                );
                assert_eq!(
                    geometry.card_rects.len(),
                    3,
                    "空用户来源应渲染三栏壳（{width}×{height} light={}）：{:?}",
                    theme.is_light(),
                    geometry.card_rects
                );
                let cards = &geometry.card_rects;
                for card in cards {
                    assert!((card.top() - cards[0].top()).abs() <= 1.0, "三栏应顶部对齐");
                    assert!(
                        (card.width() - cards[0].width()).abs() <= 1.0,
                        "三栏应等宽：{:?}",
                        cards
                    );
                    assert!(
                        (card.height() - cards[0].height()).abs() <= 1.0,
                        "三栏应等高：{:?}",
                        cards
                    );
                    assert!(card.right() <= limit + 0.75, "栏体超出右安全区：{card:?}");
                }
                assert!(cards[0].left() < cards[1].left() && cards[1].left() < cards[2].left());
                for button in ["保存新预设", "重置整个面板", "变更名称", "变更备注"]
                {
                    let texts = collect_text_rects(&output);
                    let (_, rect) = texts
                        .iter()
                        .find(|(text, _)| text == button)
                        .unwrap_or_else(|| panic!("缺少按钮「{button}」"));
                    assert!(
                        rect.right() <= limit + 0.75,
                        "按钮「{button}」超出右安全区：{rect:?}"
                    );
                }
            }
        }

        // 窄窗：三栏无法并排时纵向堆叠，宽度收缩且所有内容仍留在右安全区内。
        // 移除本页右留白后 1024 宽已可并排三栏（见下方不变量），此处用更窄的 1000 宽触发堆叠。
        let narrow_width = 1000.0;
        let mut narrow_theme = Theme::dark();
        narrow_theme.animations = false;
        let narrow = render_manager_shell(narrow_theme, narrow_width, 640.0, "narrow", |_| {});
        let geometry = manager_right_geometry(&narrow, &narrow_theme, narrow_width);
        let narrow_reserve = narrow_theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
        let limit = if geometry.scrollbar_rects.is_empty() {
            narrow_width - 20.0
        } else {
            narrow_width - 20.0 - narrow_reserve
        };
        assert!(
            geometry.content_right <= limit + 0.75,
            "窄窗内容右缘 {} 超出安全区上限 {limit}；栏={:?}",
            geometry.content_right,
            geometry.card_rects
        );
        assert!(
            geometry.card_rects.len() >= 2,
            "窄窗至少应渲染前两栏纵向堆叠：{:?}",
            geometry.card_rects
        );
        for pair in geometry.card_rects.windows(2) {
            assert!(
                pair[1].top() > pair[0].top(),
                "窄窗三栏应纵向堆叠：{:?}",
                geometry.card_rects
            );
            assert!((pair[1].width() - pair[0].width()).abs() <= 1.0);
        }
        // 有列表与预览内容（内置来源 + 选中首项）时，三栏内部文本/命令也守右安全区。
        let first_builtin = builtin_entries(1)
            .into_iter()
            .next()
            .expect("应有内置预设")
            .name;
        let mut populated_theme = Theme::dark();
        populated_theme.animations = false;
        let populated = render_manager_shell(populated_theme, 1200.0, 700.0, "preview", |state| {
            state.preset_source = PresetSource::Builtin;
            state.preset_list_dirty = true;
            state.selected_preset_name = Some(first_builtin);
        });
        let geometry = manager_right_geometry(&populated, &populated_theme, 1200.0);
        let populated_reserve =
            populated_theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
        let populated_limit = if geometry.scrollbar_rects.is_empty() {
            1200.0 - 20.0
        } else {
            1200.0 - 20.0 - populated_reserve
        };
        assert!(
            geometry.content_right <= populated_limit + 0.75,
            "预览内容超出右安全区上限 {populated_limit}：{}",
            geometry.content_right
        );
        assert_eq!(geometry.card_rects.len(), 3, "{:?}", geometry.card_rects);
    }

    /// 绘制文本：全文、`LayoutJob` 分段（片段文本, 颜色）与矩形。
    type RenderedTextSections = (String, Vec<(String, egui::Color32)>, egui::Rect);

    /// 收集绘制文本及其 `LayoutJob` 分段与矩形。
    fn collect_text_sections(output: &egui::FullOutput) -> Vec<RenderedTextSections> {
        fn walk(shape: &egui::Shape, out: &mut Vec<RenderedTextSections>) {
            match shape {
                egui::Shape::Text(text) => {
                    let sections = text
                        .galley
                        .job
                        .sections
                        .iter()
                        .map(|section| {
                            let range = section.byte_range.start.0..section.byte_range.end.0;
                            (
                                text.galley
                                    .job
                                    .text
                                    .get(range)
                                    .unwrap_or_default()
                                    .to_owned(),
                                section.format.color,
                            )
                        })
                        .collect::<Vec<_>>();
                    out.push((
                        text.galley.text().to_owned(),
                        sections,
                        egui::Rect::from_min_size(text.pos, text.galley.size()),
                    ));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// 预设管理预览：左栏类别着色 + 无行号（surface=None），右栏命令行保持纯文本。
    #[test]
    fn manager_preview_colors_overview_by_category_and_keeps_command_plain() {
        use ffmpegfreeui_rs_core::preset::overview::OverviewCategory;

        let preset = PresetV6 {
            output_container: String::new(),
            video_encoder_codec: "libx264".to_owned(),
            ..PresetV6::default()
        };
        let expected_lines = preset_overview_lines(&preset);
        let expected_command = preset_command_preview(&preset);
        let video_line = expected_lines
            .iter()
            .find(|line| {
                line.category == OverviewCategory::Video && line.label_len > 0 && !line.warning
            })
            .expect("预设总览应包含视频类别的前缀行");
        let warning_line = expected_lines
            .iter()
            .find(|line| line.warning)
            .expect("空输出容器应产生警告行");
        assert!(!expected_command.is_empty(), "预设应生成命令行预览");

        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let output = render_manager_shell(
                theme,
                1200.0,
                700.0,
                &format!("preview-colors-{theme_name}"),
                |state| {
                    let store = PresetStore::new(state.data.preset_dir.clone());
                    store.save("预览色", &preset).expect("保存预览测试预设");
                    state.preset_source = PresetSource::User;
                    state.preset_list_dirty = true;
                    state.selected_preset_name = Some("预览色".to_owned());
                },
            );
            let texts = collect_text_sections(&output);
            let shapes = &output.shapes;
            let card_rects = {
                fn walk(shape: &egui::Shape, theme: &Theme, cards: &mut Vec<egui::Rect>) {
                    match shape {
                        egui::Shape::Rect(rect) => {
                            if rect.fill == theme.list_surface
                                && rect.rect.left() >= 420.0
                                && rect.rect.width() > 120.0
                                && rect.rect.height() > 150.0
                            {
                                cards.push(rect.rect);
                            }
                        }
                        egui::Shape::Vec(shapes) => {
                            for shape in shapes {
                                walk(shape, theme, cards);
                            }
                        }
                        _ => {}
                    }
                }
                let mut cards = Vec::new();
                for clipped in shapes {
                    walk(&clipped.shape, &theme, &mut cards);
                }
                cards.sort_by(|left, right| left.left().total_cmp(&right.left()));
                cards
            };
            assert_eq!(
                card_rects.len(),
                3,
                "{theme_name} 预设管理应有三栏卡片：{card_rects:?}"
            );
            let overview_card = card_rects[1];
            let command_card = card_rects[2];

            let (_, video_sections, video_rect) = texts
                .iter()
                .find(|(text, _, _)| text == &video_line.text)
                .unwrap_or_else(|| panic!("{theme_name} 左栏缺少总览行「{}」", video_line.text));
            assert!(
                overview_card.contains(video_rect.center()),
                "{theme_name} 类别行应位于参数总览卡片内：{video_rect:?} vs {overview_card:?}"
            );
            let prefix = &video_line.text[..video_line.label_len];
            let rest = &video_line.text[video_line.label_len..];
            assert_eq!(
                video_sections,
                &vec![
                    (
                        prefix.to_owned(),
                        crate::components::overview::category_color(&theme, video_line.category),
                    ),
                    (rest.to_owned(), theme.text),
                ],
                "{theme_name} 管理预览左栏应按类别给名称前缀着色"
            );

            let (_, warning_sections, warning_rect) = texts
                .iter()
                .find(|(text, _, _)| text == &warning_line.text)
                .unwrap_or_else(|| panic!("{theme_name} 左栏缺少警告行「{}」", warning_line.text));
            assert!(overview_card.contains(warning_rect.center()));
            assert_eq!(
                warning_sections,
                &vec![(
                    warning_line.text.clone(),
                    crate::components::overview::warning_color(&theme)
                )],
                "{theme_name} 管理预览警告行应整行使用共享警告色"
            );

            assert!(
                !texts.iter().any(|(text, _, rect)| {
                    overview_card.contains(rect.center()) && text.parse::<usize>().is_ok()
                }),
                "{theme_name} 管理预览左栏不得显示行号"
            );

            let (_, command_sections, command_rect) = texts
                .iter()
                .find(|(text, _, _)| text == &expected_command)
                .unwrap_or_else(|| panic!("{theme_name} 右栏缺少命令行预览"));
            assert!(
                command_card.contains(command_rect.center()),
                "{theme_name} 命令行应位于命令行预览卡片内：{command_rect:?} vs {command_card:?}"
            );
            assert_eq!(
                command_sections,
                &vec![(expected_command.clone(), theme.text)],
                "{theme_name} 管理预览右栏命令行必须保持纯文本（不高亮分段）"
            );
        }
    }
}
