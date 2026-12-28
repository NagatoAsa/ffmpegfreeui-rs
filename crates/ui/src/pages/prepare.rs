//! 准备文件页：添加文件/文件夹、排序、拖放、加入编码队列。

use std::cmp::Ordering;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use crate::events::{NotificationLevel, QueueBatchOrigin, UiCommand};
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode, FilePickerOutcome};
#[cfg(not(target_arch = "wasm32"))]
use crate::native_picker::{NativePickMode, NativePickOutcome, NativePicker};
use crate::pages::queue::{QueueBatchAddRequest, QueueBridge, bridge};
use crate::state::{
    AppState, BATCH_ADD_EMPTY_TIP, BATCH_ADD_EMPTY_TIP_TTL, BATCH_ADD_FAILURE_TIP_TTL,
    BATCH_ADD_PENDING_TIP, FilePickerOwner, Page, PrepareSort, PreparedFile, TaskSummary,
    TaskSummaryState, batch_add_failure_tip,
};
use crate::table_layout::{ColumnLayoutState, ColumnSpec};
use crate::theme::Theme;
#[cfg(target_arch = "wasm32")]
use crate::time::Duration;
use crate::widgets;

/// 3FUI 工具条按钮宽度（对照 1200×700 的 3FUI 截图实测：加入编码队列 130 /
/// 添加文件 100 / 添加文件夹及子目录 170 / 移除选中 100 / 移除全部 100）。
const BTN_ADD_TO_QUEUE_WIDTH: f32 = 130.0;
/// 「添加文件」按钮宽度（3FUI 实测 100）。
const BTN_ADD_FILES_WIDTH: f32 = 100.0;
/// 「添加文件夹及子目录」按钮宽度（3FUI 实测 170）。
const BTN_ADD_DIR_WIDTH: f32 = 170.0;
/// 「移除选中」按钮宽度（3FUI 实测 100）。
const BTN_REMOVE_SELECTED_WIDTH: f32 = 100.0;
/// 「移除全部」按钮宽度（3FUI 实测 100）。
const BTN_REMOVE_ALL_WIDTH: f32 = 100.0;
/// 3FUI 工具条按钮间距（截图实测 10；egui 默认 8）。
const TOOLBAR_GAP: f32 = 10.0;
/// 3FUI 工具条按钮高度（Designer：100×30 / 130×30 / 170×30）。
const TOOLBAR_BUTTON_HEIGHT: f32 = 30.0;
/// 3FUI 工具条（Panel1）高 40：按钮占 30，底部留 10；对应截图按钮 y=63..92、
/// 表格起点 y=103。
const TOOLBAR_HEIGHT: f32 = 40.0;
/// 3FUI 按钮圆角（Designer `BorderRadius = 8`）。
const TOOLBAR_BUTTON_RADIUS: u8 = 8;
/// 3FUI 排序下拉圆角（Designer `BorderRadius = 10`）。
const SORT_COMBO_RADIUS: u8 = 10;
/// 3FUI 表格控件左侧内边距（Designer `Padding.Left = 10`；右侧不再保留额外滚动槽/边距）。
const TABLE_SIDE_PADDING: f32 = 10.0;
/// 3FUI 底部提示区高度（表格下方：10px 间距 + 单行文字 + 页面底部余量）。
const HINT_AREA_HEIGHT: f32 = 30.0;
/// 3FUI 准备页底部提示（Designer `HtmlColorLabel1.Text`，2026-12-14 截图一致）。
const PREPARE_HINT: &str =
    "可以直接把文件拖进编码队列来开始，如果文件很多或者有其他需求再用这个页面";

/// 3FUI 控件表面色：对照 1200×700 的 3FUI 准备页截图实测 RGB(64,64,64)。
/// 工具条按钮、表头与表格底共用同一表面色，比页面底色 RGB(36,36,36) 亮一档；
/// 本页只在 3FUI 对齐需要处使用（主题 token 由 theme.rs 统一管理）。
const SURFACE_3FUI: egui::Color32 = egui::Color32::from_rgb(64, 64, 64);
/// 3FUI 表头分隔线色：同一截图实测 RGB(88,88,88)（2px 线）。
const SEPARATOR_3FUI: egui::Color32 = egui::Color32::from_rgb(88, 88, 88);

/// 3FUI 列分配宽（1200×700 截图实测的可见跨度 → 控件实际列宽）：
/// - 表左到首条分隔线 168px = 控件左内边距 10 + 文件名列 160 − 分隔线占 2；
/// - 路径列吃掉剩余宽度（1200 截图下分隔线间距 574）；
/// - 「大写后缀」可见 99 + 分隔线 2 = 101；「大小」可见 71 + 分隔线 2 = 73；
/// - 「大小」列及其表头右边框直接贴外框右边界，不预留 30px 滚动槽或尾部空白。
///
/// 列宽随 3FUI 源码固定为文本测量结果（文件名下限 160 / 大写后缀 101 / 大小 73）。
const COL_NAME_WIDTH: f32 = 160.0;
/// 「大写后缀」列宽（含 2px 分隔线 = 可见 99）。
const COL_EXT_WIDTH: f32 = 101.0;
/// 「大小」列宽（含 2px 分隔线 = 可见 71）。
const COL_SIZE_WIDTH: f32 = 73.0;
/// 准备文件表格列布局状态在 egui 临时数据中的稳定键。
const PREPARE_COLUMN_LAYOUT_KEY: &str = "ffmpegfreeui-rs-prepare-table-layout";
/// 准备文件表格列宽在 `ui-layout.json` 中的稳定表标识（经 `table_widths_layout_key` 映射为独立键）。
const PREPARE_TABLE_WIDTHS_KEY: &str = "prepare-files";

/// 是否深色主题（3FUI 截图对照口径）。
fn is_dark(theme: &Theme) -> bool {
    theme.table_bg.r() < 128
}

/// 3FUI 深色表面色（有 3FUI 截图可依据）；浅色主题没有可比截图，沿用主题 token。
fn surface(theme: &Theme) -> egui::Color32 {
    if is_dark(theme) {
        SURFACE_3FUI
    } else {
        theme.button_bg
    }
}

/// 准备页工具条按钮悬停表面色（3FUI 深色按 α 叠色约 79；浅色用主题 token）。
#[cfg(test)]
fn surface_hover(theme: &Theme) -> egui::Color32 {
    if is_dark(theme) {
        egui::Color32::from_rgb(79, 79, 79)
    } else {
        theme.button_bg_hover
    }
}

/// 准备页工具条按钮按下表面色（3FUI 深色按 α 叠色约 94；浅色用主题 token）。
#[cfg(test)]
fn surface_pressed(theme: &Theme) -> egui::Color32 {
    if is_dark(theme) {
        egui::Color32::from_rgb(94, 94, 94)
    } else {
        theme.button_bg_pressed
    }
}

/// 3FUI 表头分隔线色（口径同 [`surface`]）。
fn header_separator(theme: &Theme) -> egui::Color32 {
    if is_dark(theme) {
        SEPARATOR_3FUI
    } else {
        theme.table_header_separator
    }
}

/// 3FUI 表头文字色：Designer `HeaderForeColor = Color.DarkGray`（169,169,169）。
fn header_text_color(theme: &Theme) -> egui::Color32 {
    if is_dark(theme) {
        egui::Color32::from_rgb(169, 169, 169)
    } else {
        theme.table_header_text
    }
}

/// 3FUI 底部提示文字色（截图实测 RGB(192,192,192)）。
fn hint_text_color(theme: &Theme) -> egui::Color32 {
    if is_dark(theme) {
        theme.text
    } else {
        theme.text_secondary
    }
}

/// 3FUI 排序下拉占位文字色（WaterTextForeColor α120 白，叠在 RGB(64,64,64) 上 ≈154）。
fn placeholder_text_color(theme: &Theme) -> egui::Color32 {
    if is_dark(theme) {
        egui::Color32::from_rgb(154, 154, 154)
    } else {
        theme.text_secondary
    }
}

/// 3FUI 工具条按钮：30px 高、圆角 8、统一表面色、无描边（Designer BorderSize=0）。
fn sized_button(ui: &mut egui::Ui, text: &str, width: f32) -> egui::Response {
    sized_button_enabled(ui, text, width, true)
}

/// 3FUI 工具条按钮（带启用状态）：pending 期间禁用并给出共享禁用原因 tooltip。
fn sized_button_enabled(
    ui: &mut egui::Ui,
    text: &str,
    width: f32,
    enabled: bool,
) -> egui::Response {
    let theme = crate::theme::current(ui.ctx());
    let radius = egui::CornerRadius::same(TOOLBAR_BUTTON_RADIUS);
    let surface = if is_dark(&theme) {
        widgets::ButtonSurface {
            inactive: SURFACE_3FUI,
            hovered: egui::Color32::from_rgb(79, 79, 79),
            pressed: egui::Color32::from_rgb(94, 94, 94),
        }
    } else {
        widgets::ButtonSurface::themed(&theme)
    };
    let mut style = widgets::ButtonStyle::themed(&theme, theme.font_button, Some(radius));
    style.surface = surface;
    style.state_bg_stroke = Some(egui::Stroke::NONE);
    style.state_radius = Some(radius);
    style.expansion = Some(0.0);
    let response =
        widgets::surface_button_enabled(ui, text, width, TOOLBAR_BUTTON_HEIGHT, style, enabled);
    if enabled {
        response
    } else {
        response.on_disabled_hover_text(BATCH_ADD_PENDING_TIP)
    }
}

/// 3FUI 表格行高：`UltraDetailListView` 无固定行高，按 `文本高度 + ItemPadding.Vertical`
/// 动态计算（ItemPadding 上下各 5，Designer `New Padding(10, 5, 5, 5)`）。
fn prepare_row_height(ui: &egui::Ui, theme: &Theme) -> f32 {
    let line_height = ui
        .painter()
        .layout_no_wrap(
            "Ag".to_owned(),
            egui::FontId::proportional(theme.font_body),
            theme.table_row_text,
        )
        .size()
        .y;
    line_height + theme.table_item_padding * 2.0
}

// ---------------------------------------------------------------------------
// 文件表格（3FUI 外观：表头深色底 + 列分隔线 + 表头/单元格统一内边距）
//
// 说明：通用表格 `widgets::dyn_table` 的表头由 widgets.rs 统一渲染，本页要的 3FUI
// 表头（深色底 + 列分隔线 + 左内边距）无法只从调用侧覆盖；为不改动 widgets.rs
// （与表单间距任务冲突），这里在本页内实现最小表格渲染，交互行为对齐通用表格：
// 单击/双击选行、上下方向键/PageUp/PageDown/Home/End 移动、Enter/Space 主操作、Esc 释放焦点。
// ---------------------------------------------------------------------------

/// 3FUI 表格单元格左内边距（Designer `ItemPadding = New Padding(10, 5, 5, 5)`）。
/// 文件名列表头文字距表格外缘 20px = 控件左内边距 10 + 单元格左内边距 10；
/// 其余三列距本列左缘 10px。
const TABLE_CELL_PADDING_X: i8 = 10;
/// 3FUI 表格单元格右内边距（Designer ItemPadding.Right = 5）。
const TABLE_CELL_PADDING_RIGHT: i8 = 5;

/// 表格列标题（3FUI：文件名 / 路径 / 大写后缀 / 大小）。
const TABLE_TITLES: [&str; 4] = ["文件名", "路径", "大写后缀", "大小"];

/// 单元格内容包装：表头与数据行共用同一内边距，保证左内边距一致。
fn table_cell<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let cell_rect = ui.max_rect();
    let mut content_left = cell_rect.left();
    let inner = egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: TABLE_CELL_PADDING_X,
            right: TABLE_CELL_PADDING_RIGHT,
            top: 0,
            bottom: 0,
        })
        .show(ui, |ui| {
            let out = add_contents(ui);
            content_left = ui.min_rect().left();
            out
        });
    #[cfg(test)]
    cell_padding_probe::record(content_left - cell_rect.left());
    inner.inner
}

/// 测试探针：记录每个单元格内容的实际左内边距（表头与数据行都经过 [`table_cell`]）。
#[cfg(test)]
mod cell_padding_probe {
    use std::cell::RefCell;

    thread_local! {
        static PADDINGS: RefCell<Vec<f32>> = const { RefCell::new(Vec::new()) };
    }

    /// 清空记录。
    pub(super) fn reset() {
        PADDINGS.with(|paddings| paddings.borrow_mut().clear());
    }

    /// 记录一条内边距。
    pub(super) fn record(padding: f32) {
        PADDINGS.with(|paddings| paddings.borrow_mut().push(padding));
    }

    /// 取出全部记录（并清空）。
    pub(super) fn take() -> Vec<f32> {
        PADDINGS.with(|paddings| std::mem::take(&mut *paddings.borrow_mut()))
    }
}

/// 测试探针：记录数据行的实际单元格/标签/行响应矩形与交互结果。
#[cfg(test)]
mod table_interaction_probe {
    use std::cell::RefCell;

    use super::PrepareTableOutcome;

    #[derive(Debug, Clone)]
    pub(super) struct CellProbe {
        pub(super) row: usize,
        pub(super) col: usize,
        pub(super) cell_rect: egui::Rect,
        pub(super) label_rect: egui::Rect,
    }

    #[derive(Debug, Clone)]
    pub(super) struct RowProbe {
        pub(super) row: usize,
        pub(super) response_id: egui::Id,
        pub(super) rect: egui::Rect,
        pub(super) clicked: bool,
        pub(super) double_clicked: bool,
    }

    #[derive(Debug, Default)]
    pub(super) struct Snapshot {
        pub(super) cells: Vec<CellProbe>,
        pub(super) rows: Vec<RowProbe>,
        pub(super) viewport: Option<egui::Rect>,
        pub(super) outcome: PrepareTableOutcome,
    }

    thread_local! {
        static SNAPSHOT: RefCell<Snapshot> = RefCell::new(Snapshot::default());
    }

    pub(super) fn reset() {
        SNAPSHOT.with(|snapshot| *snapshot.borrow_mut() = Snapshot::default());
    }

    pub(super) fn record_cell(
        row: usize,
        col: usize,
        cell_rect: egui::Rect,
        label_rect: egui::Rect,
    ) {
        SNAPSHOT.with(|snapshot| {
            snapshot.borrow_mut().cells.push(CellProbe {
                row,
                col,
                cell_rect,
                label_rect,
            });
        });
    }

    pub(super) fn record_row(row: usize, response: &egui::Response) {
        SNAPSHOT.with(|snapshot| {
            snapshot.borrow_mut().rows.push(RowProbe {
                row,
                response_id: response.id,
                rect: response.rect,
                clicked: response.clicked(),
                double_clicked: response.double_clicked(),
            });
        });
    }

    pub(super) fn record_viewport(rect: egui::Rect) {
        SNAPSHOT.with(|snapshot| snapshot.borrow_mut().viewport = Some(rect));
    }

    pub(super) fn record_outcome(outcome: PrepareTableOutcome) {
        SNAPSHOT.with(|snapshot| snapshot.borrow_mut().outcome = outcome);
    }

    pub(super) fn take() -> Snapshot {
        SNAPSHOT.with(|snapshot| std::mem::take(&mut *snapshot.borrow_mut()))
    }
}

/// 准备文件表格交互结果（选中/双击/键盘导航）。
#[derive(Debug, Clone, Copy, Default)]
struct PrepareTableOutcome {
    /// 被单击的行。
    clicked: Option<usize>,
    /// 被双击的行。
    double_clicked: Option<usize>,
    /// 键盘导航后的新当前行（调用方同步为选中行）。
    keyboard_move: Option<usize>,
    /// 键盘 Enter/Space 主操作（语义与双击相同）。
    activated: Option<usize>,
    /// 表体项目区空白处主键点击（不含表头/滚动槽/行项目/拖动）；用于清空文件选中。
    background_clicked: bool,
}

/// 准备文件表格（本页局部实现；列宽/表头/内边距对齐 3FUI，行为对齐通用表格）。
///
/// 调用方若在表格外另有可见的表壳侧内边距（真实页面为 `TABLE_SIDE_PADDING`），
/// 通过 `outer_side_padding` 传入宽度，使高亮卡与表壳边缘之间的窄条也计入
/// 表体空白清选区；直接调用且无外侧留白时传 `0.0`。
fn prepare_table(
    ui: &mut egui::Ui,
    theme: &Theme,
    files: &[PreparedFile],
    selected: Option<usize>,
    height: f32,
    outer_side_padding: f32,
) -> PrepareTableOutcome {
    let mut outcome = PrepareTableOutcome::default();
    let mut focused_row: Option<usize> = None;
    let mut focused_id: Option<egui::Id> = None;
    let mut visible: Option<(usize, usize)> = None;
    let mut scroll_to_row: Option<usize> = None;
    ui.scope(|ui| {
        // 表格 token：只在本表格作用域内覆盖（与通用表格一致）。
        // 行高亮（选中/悬停）由本页自绘为内缩圆角卡；关闭 egui_extras 逐列铺满的
        // 零圆角悬停/选中底色；选中行文字色取 `selection.stroke.color`（不透明 token）。
        crate::table_layout::TableVisuals {
            row_text: Some(theme.table_row_text),
            hover_weak_bg: Some(theme.list_surface_row_hover),
            hover_bg: Some(egui::Color32::TRANSPARENT),
            row_selected_bg: Some(theme.list_surface_row_selected),
            row_selected_stroke: Some(egui::Stroke::new(1.0, theme.table_row_text)),
            ..Default::default()
        }
        .apply(ui);
        // 3FUI 表头是连续深色带、数据行紧邻：列间/行间都没有间距，
        // 否则 egui 默认 item_spacing.y=6 会把行距从 26 撑到 32。
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.spacing_mut().item_spacing.y = 0.0;

        let ctx = ui.ctx().clone();
        let specs = [
            ColumnSpec {
                preferred: COL_NAME_WIDTH,
                min: 80.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec::growable(120.0, 120.0),
            ColumnSpec {
                preferred: COL_EXT_WIDTH,
                min: 60.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec {
                preferred: COL_SIZE_WIDTH,
                min: 60.0,
                max: f32::INFINITY,
                grow: false,
            },
        ];
        let widths_layout_key =
            crate::table_layout::table_widths_layout_key(PREPARE_TABLE_WIDTHS_KEY);
        let widths_root = crate::table_layout::persisted_table_root(&ctx);
        let preferred_widths = crate::table_layout::load_table_widths(
            &ctx,
            widths_root.as_deref(),
            &widths_layout_key,
            specs.len(),
        )
        .unwrap_or_else(|| vec![COL_NAME_WIDTH, 120.0, COL_EXT_WIDTH, COL_SIZE_WIDTH]);
        // 与 TableBuilder::available_width 同源：vscroll(true) 固定扣除滚动条预留；
        // 求解宽度、表头矩形与拖动手柄都以真实内容右缘为准，不覆盖滚动槽。
        let content_width = crate::table_layout::content_width(
            ui.available_rect_before_wrap().width(),
            ui.spacing().scroll.allocated_width(),
        )
        .max(1.0);
        let spacing_x = ui.spacing().item_spacing.x;
        let header_origin = ui.cursor().min;
        let layout_id = egui::Id::unique(PREPARE_COLUMN_LAYOUT_KEY);
        let mut layout_state: ColumnLayoutState = ctx
            .data(|data| data.get_temp(layout_id))
            .unwrap_or_default();
        let column_widths =
            layout_state.widths_for(&specs, &preferred_widths, content_width, spacing_x);
        let kb_id = egui::Id::unique("ffmpegfreeui-rs-prepare-table-kb");
        let mut kb: widgets::TableKeyboardState = ctx
            .data(|data| data.get_temp::<widgets::TableKeyboardState>(kb_id))
            .unwrap_or_default();
        let row_height = prepare_row_height(ui, theme);
        let page_rows = ((height / (row_height + ui.spacing().item_spacing.y).max(1.0)).floor()
            as usize)
            .max(1);
        // 先按上一帧的焦点行消费按键：必须在创建行之前消费，避免 egui 对焦点行的
        // Space/Enter 假点击（否则会先按单击语义改选择）。
        if let (Some(row), Some(id)) = (kb.focused_row, kb.focused_id)
            && row < files.len()
            && ctx.memory(|memory| memory.has_focus(id))
        {
            let modifiers = ui.input(|input| input.modifiers);
            if !modifiers.any() {
                if let Some(action) =
                    ui.input_mut(|input| widgets::consume_list_nav(input, page_rows))
                {
                    if let Some(target) = widgets::list_nav_target(files.len(), Some(row), action) {
                        outcome.keyboard_move = Some(target);
                        kb.pending_focus = Some(target);
                        let already_visible = kb
                            .visible
                            .is_some_and(|(first, last)| (first..=last).contains(&target));
                        if !already_visible {
                            scroll_to_row = Some(target);
                        }
                    }
                    ctx.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
                }
                let enter = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let space = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Space));
                if enter || space {
                    // 主操作（与双击同义），同时把该行同步为选中行。
                    outcome.activated = Some(row);
                    outcome.keyboard_move = Some(row);
                }
                if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    // Esc 释放表格焦点（不形成键盘陷阱；下一次 Esc 交给页面清空选择）。
                    if let Some(id) = kb.focused_id {
                        ctx.memory_mut(|memory| memory.surrender_focus(id));
                    }
                    kb.focused_row = None;
                    kb.focused_id = None;
                }
            }
        }

        // LakeUI UltraDetailListView 没有交替行属性（无斑马纹），保持纯表面色。
        let table_layer = ui.layer_id();
        let pointer_pos = ctx.input(|input| input.pointer.interact_pos());
        let mut builder = TableBuilder::new(ui)
            .id_salt("prepare-files")
            .sense(egui::Sense::click_and_drag())
            .striped(false)
            .resizable(false)
            .vscroll(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .auto_shrink([false, false]);
        if let Some(row) = scroll_to_row {
            // 键盘导航目标在上一帧可见区之外：先滚到该行，下一帧渲染后再聚焦。
            builder = builder.scroll_to_row(row, None);
        }
        for width in &column_widths {
            builder = builder.column(Column::exact(*width).clip(true));
        }

        let table = builder.header(theme.table_header_height, |mut header| {
            for title in TABLE_TITLES {
                header.col(|ui| {
                    let rect = ui.max_rect();
                    table_cell(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(title)
                                    .size(theme.font_body)
                                    .color(header_text_color(theme)),
                            )
                            .selectable(false),
                        );
                    });
                    // 3FUI：列间分隔线 2px，贴本列右缘（最右列也画右边界）。依据 1200×700 的
                    // 3FUI 截图实测：准备页列分隔线占 x=389–390/963–964、1064–1065/1137–1138。
                    ui.painter().vline(
                        rect.right() - 1.0,
                        rect.y_range(),
                        egui::Stroke::new(2.0, header_separator(theme)),
                    );
                });
            }
        });

        let mut row_item_rects: Vec<egui::Rect> = Vec::with_capacity(files.len().min(256));
        let body_output = table.body(|mut body| {
            let body_viewport = body.max_rect();
            let row_painter = body
                .ui_mut()
                .painter()
                .clone()
                .with_clip_rect(body_viewport);
            body.rows(row_height, files.len(), |mut row| {
                let index = row.index();
                let Some(file) = files.get(index) else {
                    return;
                };
                // 本行高亮占位先入表体绘制层（内容之前），后回填圆角卡：底色在文字之下，
                // 并跨列绘制。边框/列宽/滚动槽仍由既有 TableBuilder 列布局决定。
                let highlight_slot = row_painter.add(egui::Shape::Noop);
                let mut row_rect = egui::Rect::NOTHING;
                let name = file.name.clone();
                let path = file.path_display();
                let ext = file.ext_upper.clone();
                let size = file.size_text();
                row.col(|ui| {
                    let _cell_rect = ui.max_rect();
                    row_rect = row_rect.union(_cell_rect);
                    table_cell(ui, |ui| {
                        let _label_response = ui.add(
                            egui::Label::new(
                                egui::RichText::new(&name)
                                    .size(theme.font_body)
                                    .color(theme.table_row_text),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        #[cfg(test)]
                        table_interaction_probe::record_cell(
                            index,
                            0,
                            _cell_rect,
                            _label_response.rect,
                        );
                    });
                });
                row.col(|ui| {
                    let _cell_rect = ui.max_rect();
                    row_rect = row_rect.union(_cell_rect);
                    table_cell(ui, |ui| {
                        let _label_response = ui.add(
                            egui::Label::new(
                                egui::RichText::new(&path)
                                    .size(theme.font_body)
                                    .color(theme.table_row_text),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        #[cfg(test)]
                        table_interaction_probe::record_cell(
                            index,
                            1,
                            _cell_rect,
                            _label_response.rect,
                        );
                    });
                });
                row.col(|ui| {
                    let _cell_rect = ui.max_rect();
                    row_rect = row_rect.union(_cell_rect);
                    table_cell(ui, |ui| {
                        let _label_response = ui.add(
                            egui::Label::new(
                                egui::RichText::new(&ext)
                                    .size(theme.font_body)
                                    .color(theme.table_row_text),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        #[cfg(test)]
                        table_interaction_probe::record_cell(
                            index,
                            2,
                            _cell_rect,
                            _label_response.rect,
                        );
                    });
                });
                row.col(|ui| {
                    let _cell_rect = ui.max_rect();
                    row_rect = row_rect.union(_cell_rect);
                    table_cell(ui, |ui| {
                        // 大小列固定 71px 可见宽度；本项目的 "700.0 MiB" 格式比 3FUI
                        // 的 "700M" 长，沿用 12px 字号避免数值被截断成省略号。
                        let _label_response = ui.add(
                            egui::Label::new(
                                egui::RichText::new(&size)
                                    .size(theme.font_small)
                                    .color(theme.table_row_text),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        #[cfg(test)]
                        table_interaction_probe::record_cell(
                            index,
                            3,
                            _cell_rect,
                            _label_response.rect,
                        );
                    });
                });
                let response = row.response();
                // 指针在行纵向带内、但不在行项目带（高亮卡）横向范围内时属于表体空白
                // （表壳左侧内边距、表外 halo、右侧滚动槽），不抢行点击/悬停。
                let pointer_on_side_blank = pointer_pos.is_some_and(|pos| {
                    row_rect.is_positive()
                        && row_rect.y_range().contains(pos.y)
                        && !row_rect.contains(pos)
                });
                let row_clicked = response.clicked() && !pointer_on_side_blank;
                let row_double_clicked = response.double_clicked() && !pointer_on_side_blank;
                if row_rect.is_positive() {
                    // 本表高亮卡即整行项目带（无行内侧边 gutter）；表壳左侧内边距
                    // 在 TableBuilder 之外，由下方扩出的表体空白矩形覆盖。
                    row_item_rects.push(row_rect);
                    let is_selected = selected == Some(index);
                    let is_hovered = response.hovered() && !pointer_on_side_blank;
                    if is_selected || is_hovered {
                        let fill = if is_selected {
                            theme.list_surface_row_selected
                        } else {
                            theme.list_surface_row_hover
                        };
                        row_painter.set(
                            highlight_slot,
                            egui::Shape::rect_filled(
                                row_rect,
                                egui::CornerRadius::same(theme.table_row_radius),
                                fill,
                            ),
                        );
                    }
                }
                #[cfg(test)]
                table_interaction_probe::record_row(index, &response);
                // 鼠标点击行 → 焦点落到该行，鼠标/键盘状态一致。
                if row_clicked || row_double_clicked {
                    response.request_focus();
                }
                if kb.pending_focus == Some(index) {
                    response.request_focus();
                    kb.pending_focus = None;
                }
                if response.has_focus() {
                    focused_row = Some(index);
                    focused_id = ctx.memory(|memory| memory.focused());
                }
                visible = Some(match visible {
                    Some((first, last)) => (first.min(index), last.max(index)),
                    None => (index, index),
                });
                if row_double_clicked {
                    outcome.double_clicked = Some(index);
                } else if row_clicked {
                    outcome.clicked = Some(index);
                }
            });
        });
        crate::wheel::record_scroll_target(
            ui,
            &body_output,
            crate::wheel::TargetKind::Rows,
            row_height,
        );
        // 表体空白区：内容右缘止于滚动槽左侧；左侧在无外侧留白时与既有行为一致
        // （交集于表体内），有表壳内边距时把高亮卡与表壳边缘之间的窄条纳入。
        let outer_side_padding = outer_side_padding.max(0.0);
        let blank_left = if outer_side_padding > 0.0 {
            header_origin.x - outer_side_padding
        } else {
            header_origin.x.max(body_output.inner_rect.left())
        };
        let blank_right = (header_origin.x + content_width)
            .min(body_output.inner_rect.right())
            .max(blank_left);
        let body_blank_rect = egui::Rect::from_min_max(
            egui::pos2(blank_left, body_output.inner_rect.top()),
            egui::pos2(blank_right, body_output.inner_rect.bottom()),
        );
        if outcome.clicked.is_none()
            && outcome.double_clicked.is_none()
            && widgets::body_blank_primary_clicked(
                &ctx,
                table_layer,
                body_blank_rect,
                &row_item_rects,
            )
        {
            outcome.background_clicked = true;
        }
        #[cfg(test)]
        table_interaction_probe::record_viewport(body_output.inner_rect);
        let header_rect = egui::Rect::from_min_size(
            header_origin,
            egui::vec2(content_width, theme.table_header_height),
        );
        let resize = crate::table_layout::handle_header_resize(
            ui,
            layout_id,
            &mut layout_state,
            &specs,
            header_rect,
            spacing_x,
        );
        // 只在表头拖动释放提交后落盘；首帧/窗口缩放自适应不写布局。
        if let Some(committed) = resize.committed {
            crate::table_layout::store_table_widths(
                &ctx,
                widths_root.as_deref(),
                &widths_layout_key,
                &committed,
            );
        }
        ctx.data_mut(|data| data.insert_temp(layout_id, layout_state));

        // 3FUI 空列表只保留表头与空白表格体，不画自造的空状态提示。

        // 跨帧保存键盘状态：下一帧据此在创建行之前消费按键。
        kb.focused_row = focused_row;
        kb.focused_id = focused_id;
        if let Some(visible) = visible {
            kb.visible = Some(visible);
        }
        // 目标行既不可见也没有滚动请求时放弃待聚焦行，避免之后误抢焦点。
        if kb.pending_focus.is_some() && scroll_to_row.is_none() {
            kb.pending_focus = None;
        }
        ctx.data_mut(|data| data.insert_temp(kb_id, kb));
    });
    #[cfg(test)]
    table_interaction_probe::record_outcome(outcome);
    outcome
}

pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    // 事件丢失兜底——超时解除 pending，避免按钮永久禁用。
    state.expire_batch_add_pending();
    let theme = state.theme;
    // 本页列宽落盘目录：直接 render（测试/嵌入）时同样能写入 `<数据目录>/ui-layout.json`。
    crate::table_layout::set_persisted_table_root(ui.ctx(), Some(state.data.root.as_path()));
    // 键盘 Delete：删除选中行。
    if state.prepared_selected.is_some() && ui.ctx().input(|i| i.key_pressed(egui::Key::Delete)) {
        remove_selected(state);
    }
    // 截图/自动化钩子：验证「准备文件 → 加入编码队列 → 引擎任务」链路（仅桌面）。
    #[cfg(not(target_arch = "wasm32"))]
    maybe_run_queue_demo(state, ui.ctx());
    // 系统原生文件选择器：后台线程结果轮询（非阻塞；浏览器端恒不可用）。
    #[cfg(not(target_arch = "wasm32"))]
    poll_native_picker(state);
    #[cfg(not(target_arch = "wasm32"))]
    maybe_open_native_picker_demo(state, ui.ctx());

    // 3FUI 准备页没有常驻路径输入框：手动输入路径在系统「添加文件」对话框里完成；
    // 页面结构只有工具条（按钮 + 排序）+ 表格 + 底部一行提示（Designer 控件树）。
    // 不在页面外层套 ScrollArea：页面不滚动，表格内部滚动，外滚动条会挤压宽度、破坏右缘对齐。
    let page_rect = ui.max_rect();
    let toolbar_right = page_rect.right();

    // ---- 工具条（3FUI Panel1 857×40：按钮高 30 + 底部 10；无额外行） ----
    ui.scope(|ui| {
        // 3FUI 工具条按钮间距 10（egui 默认 8）。
        ui.spacing_mut().item_spacing.x = TOOLBAR_GAP;
        ui.horizontal_wrapped(|ui| {
            // 3FUI 截图里 5 个按钮同底色（RGB(64,64,64)），没有强调色主按钮。
            // 异步提交等待结果期间禁用「加入编码队列」（防重入；上游 MB_加入编码队列.Enabled=False）。
            let enqueue = sized_button_enabled(
                ui,
                "加入编码队列",
                BTN_ADD_TO_QUEUE_WIDTH,
                !state.prepare_join_pending(),
            );
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("prepare.enqueue", enqueue.rect);
            if enqueue.clicked() {
                add_to_queue(state);
            }
            let add_files = sized_button(ui, "添加文件", BTN_ADD_FILES_WIDTH);
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("prepare.add_files", add_files.rect);
            if add_files.clicked() {
                open_picker(state, FilePickerMode::OpenFiles);
            }
            let add_folder = sized_button(ui, "添加文件夹及子目录", BTN_ADD_DIR_WIDTH);
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("prepare.add_folder", add_folder.rect);
            if add_folder.clicked() {
                open_picker(state, FilePickerMode::OpenFolder);
            }
            let remove_selected_button = sized_button(ui, "移除选中", BTN_REMOVE_SELECTED_WIDTH);
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("prepare.remove_selected", remove_selected_button.rect);
            if remove_selected_button.clicked() {
                remove_selected(state);
            }
            let remove_all_button = sized_button(ui, "移除全部", BTN_REMOVE_ALL_WIDTH);
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("prepare.remove_all", remove_all_button.rect);
            if remove_all_button.clicked() {
                state.prepared_files.clear();
                state.prepared_selected = None;
                state.info("已清空准备文件列表");
            }
            // 3FUI：排序下拉没有前置标签，Dock=Fill 占满工具条剩余宽度，
            // 右缘与表格外缘对齐（不再无依据地减去外滚动条/额外间距）。
            let cursor_left = ui.cursor().min.x;
            let combo_width = (toolbar_right - cursor_left).max(140.0);
            ui.allocate_ui_with_layout(
                egui::vec2(combo_width, TOOLBAR_BUTTON_HEIGHT),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.scope(|ui| {
                        // ModernComboBox：BorderRadius 10、BorderSize 0、底色与按钮同为
                        // 表面色 RGB(64,64,64)；深色下悬停/按下按 3FUI α 叠色约 79/94。
                        let combo_surface = if is_dark(&theme) {
                            widgets::ButtonSurface {
                                inactive: surface(&theme),
                                hovered: egui::Color32::from_rgb(79, 79, 79),
                                pressed: egui::Color32::from_rgb(94, 94, 94),
                            }
                        } else {
                            widgets::ButtonSurface {
                                inactive: surface(&theme),
                                hovered: theme.control_surface_hover,
                                pressed: theme.control_surface_pressed,
                            }
                        };
                        widgets::apply_combo_surface_visuals(
                            ui,
                            combo_surface,
                            egui::CornerRadius::same(SORT_COMBO_RADIUS),
                        );
                        egui::ComboBox::from_id_salt("prepare-sort")
                            .width(combo_width)
                            // 3FUI 初始 SelectedIndex=-1 / Text=""，WaterText="排序"；
                            // 每次排序后也会重置为空，所以下拉始终显示占位文字。
                            .selected_text(
                                egui::RichText::new("排序").color(placeholder_text_color(&theme)),
                            )
                            .show_ui(ui, |ui| {
                                widgets::apply_popup_item_visuals(
                                    ui,
                                    &crate::theme::current(ui.ctx()),
                                );
                                for sort in PrepareSort::ALL {
                                    if ui.selectable_label(false, sort.title()).clicked() {
                                        state.prepare_sort = *sort;
                                        sort_files(state);
                                        state.prepared_selected = None;
                                    }
                                }
                            });
                    });
                },
            );
        });
    });
    // 3FUI 工具条盒高 40 = 按钮 30 + 底部间距 10；egui 垂直布局会在相邻控件间
    // 自动再加 item_spacing.y（6），这里只补差额，保证按钮下缘到表格正好 10px。
    let toolbar_bottom_gap =
        (TOOLBAR_HEIGHT - TOOLBAR_BUTTON_HEIGHT - ui.spacing().item_spacing.y).max(0.0);
    ui.add_space(toolbar_bottom_gap);

    // ---- 文件表格（3FUI：工具条下方 10px，表格占满到底部提示上方） ----
    let table_height = (ui.available_height() - HINT_AREA_HEIGHT).max(theme.table_row_height * 4.0);
    let table_origin = ui.cursor().min;
    let table_width = ui.available_width();
    let scroll_reserve = ui.spacing().scroll.allocated_width();
    let mut table_outcome = PrepareTableOutcome::default();
    let table_frame = egui::Frame::NONE
        .fill(surface(&theme))
        .corner_radius(egui::CornerRadius::same(theme.radius_lg))
        .show(ui, |ui| {
            // 左侧保留 10px 内边距；右侧不再额外预留 30px，TableBuilder 自身的真实
            // 纵向滚动条预留由列宽求解扣除，「大小」列与表头边框止于实际内容右缘。
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: TABLE_SIDE_PADDING as i8,
                    right: 0,
                    top: 0,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    ui.set_height(table_height);
                    table_outcome = prepare_table(
                        ui,
                        &theme,
                        &state.prepared_files,
                        state.prepared_selected,
                        table_height,
                        TABLE_SIDE_PADDING,
                    );
                });
        });
    // 记录准备列表矩形，供缺失/失败/空列表共享提示锚定（共享通知）。
    state.prepare_list_anchor = Some(table_frame.response.rect);
    // 表头底部 2px 分隔线：从左侧 10px 内边距起，连续铺到真实内容右缘（不含滚动槽）。
    let separator_y = table_origin.y + theme.table_header_height - 1.0;
    let content_right = table_origin.x
        + TABLE_SIDE_PADDING
        + crate::table_layout::content_width(
            (table_width - TABLE_SIDE_PADDING).max(0.0),
            scroll_reserve,
        );
    ui.painter().hline(
        (table_origin.x + TABLE_SIDE_PADDING)
            ..=content_right.max(table_origin.x + TABLE_SIDE_PADDING),
        separator_y,
        egui::Stroke::new(2.0, header_separator(&theme)),
    );

    let mut new_selected = state.prepared_selected;
    if table_outcome.background_clicked {
        new_selected = None;
    }
    if let Some(index) = table_outcome.clicked.or(table_outcome.keyboard_move) {
        new_selected = Some(index);
    }
    // Enter/Space 主操作与双击同义（选中的同时提示当前文件）。
    let mut opened: Option<usize> = None;
    if let Some(index) = table_outcome.double_clicked.or(table_outcome.activated) {
        new_selected = Some(index);
        opened = Some(index);
    }
    state.prepared_selected = new_selected;
    if let Some(index) = opened
        && let Some(file) = state.prepared_files.get(index)
    {
        state.info(format!("已选中：{}", file.path_display()));
    }

    // ---- 底部提示（3FUI Designer HtmlColorLabel1：表格下方一行，文字一致） ----
    // egui 在相邻控件间已有 6px item_spacing，这里补 7px，合成 3FUI 约 13px 的
    // 表格下缘到文字顶部的间距（截图 650→665）。
    ui.add_space(7.0);
    ui.label(
        egui::RichText::new(PREPARE_HINT)
            .size(theme.font_body)
            .color(hint_text_color(&theme)),
    );

    // 内置文件/文件夹选择器（状态保存在 AppState，跨帧保持打开）。
    render_file_picker(state, ui.ctx());
    // 浏览器端文件夹选择后的递归媒体根收集（经 FileSource 异步轮询；原生不编译）。
    #[cfg(target_arch = "wasm32")]
    poll_remote_folder_collect(state, ui.ctx());
}

/// 打开文件/文件夹选择器：默认使用系统原生对话框（KDE Dolphin/GNOME/Windows 资源管理器），
/// 仅在显式设置 `FFMPEGFREEUI_RS_INTERNAL_PICKER=1` 或原生不可用时降级到内置选择器。
fn open_picker(state: &mut AppState, mode: FilePickerMode) {
    #[cfg(target_arch = "wasm32")]
    {
        // 浏览器没有系统文件对话框；由 FilePicker 显示“须经服务端文件 API”的明确错误。
        open_picker_at(state, mode, FilePicker::default_start_dir());
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // 无头/容器/显式内部或系统对话框环境不可用：直接使用自研选择器。
        if !crate::native_picker::system_picker_available() {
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
            Err(error) => {
                // 系统对话框不可用：回退自研选择器（不阻断准备页添加文件/文件夹）。
                state.info(format!("系统文件选择器不可用，已切换到内置选择器：{error}"));
                open_picker_at(state, mode, FilePicker::default_start_dir());
            }
        }
    }
}

/// 轮询系统原生选择器结果（每帧调用，非阻塞）。
#[cfg(not(target_arch = "wasm32"))]
fn poll_native_picker(state: &mut AppState) {
    let Some(picker) = state.native_picker.take() else {
        return;
    };
    match picker.poll() {
        None => state.native_picker = Some(picker),
        Some(NativePickOutcome::Picked(paths)) => apply_native_picked(state, picker.mode(), paths),
        Some(NativePickOutcome::Cancelled) => {}
        Some(NativePickOutcome::Failed(error)) => {
            // 系统对话框不可用/失败：回退自研选择器。
            let fallback_mode = match picker.mode() {
                NativePickMode::Files => FilePickerMode::OpenFiles,
                NativePickMode::Folder => FilePickerMode::OpenFolder,
            };
            state.info(format!("系统文件选择器不可用，已切换到内置选择器：{error}"));
            open_picker_at(state, fallback_mode, FilePicker::default_start_dir());
        }
    }
}

/// 应用系统选择器结果：文件夹递归收集，文件直接追加（去重 + 排序）。
#[cfg(not(target_arch = "wasm32"))]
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
#[cfg(not(target_arch = "wasm32"))]
fn maybe_open_native_picker_demo(state: &mut AppState, ctx: &egui::Context) {
    if !std::env::var("FFMPEGFREEUI_RS_NATIVE_PICKER_DEMO").is_ok_and(|value| value.trim() == "1") {
        return;
    }
    if !crate::native_picker::system_picker_available() {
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
    state.set_file_picker(
        FilePickerOwner::Prepare,
        FilePicker::new(mode, start_dir).with_data_dir(state.data.root.clone()),
    );
}

/// 渲染选择器并消费结果（在 prepare 页 render 末尾调用）。
fn render_file_picker(state: &mut AppState, ctx: &egui::Context) {
    // 只消费准备页自己的请求：流选择器浮窗等跨页组件可能同时登记 FilePicker，
    // 壳跨页渲染时不能把对方的文件结果误加入准备列表。
    if state.file_picker.is_some() && state.file_picker_owner != FilePickerOwner::Prepare {
        return;
    }
    // 截图演示钩子：FFMPEGFREEUI_RS_PICKER_DEMO=1 时自动打开一次文件选择器（仅桌面）。
    #[cfg(not(target_arch = "wasm32"))]
    if state.file_picker.is_none() && picker_demo_active() && !picker_demo_consumed(ctx) {
        mark_picker_demo_consumed(ctx);
        open_picker_at(state, FilePickerMode::OpenFiles, picker_demo_start_dir());
    }

    let Some(mut picker) = state.take_file_picker(FilePickerOwner::Prepare) else {
        return;
    };
    match picker.show(ctx, &state.theme) {
        FilePickerAction::Open => state.set_file_picker(FilePickerOwner::Prepare, picker),
        FilePickerAction::Cancelled => {}
        FilePickerAction::Confirmed(outcome) => {
            // 浏览器端列表条目带真实大小（`/fs/list`）：按选中路径捕获后带入准备列表。
            let sizes: Vec<Option<u64>> = outcome
                .paths
                .iter()
                .map(|path| {
                    picker
                        .entries()
                        .iter()
                        .find(|entry| &entry.path == path)
                        .map(|entry| entry.size_bytes)
                })
                .collect();
            apply_picker_outcome(state, ctx, outcome, &sizes);
        }
    }
}

/// 演示钩子是否开启。
#[cfg(not(target_arch = "wasm32"))]
fn picker_demo_active() -> bool {
    std::env::var("FFMPEGFREEUI_RS_PICKER_DEMO").is_ok_and(|value| value.trim() == "1")
}

/// 演示钩子只自动打开一次（取消后不会每帧重新弹出）。
#[cfg(not(target_arch = "wasm32"))]
fn picker_demo_consumed(ctx: &egui::Context) -> bool {
    ctx.data(|data| {
        data.get_temp::<bool>(egui::Id::unique("ffmpegfreeui-rs-file-picker-demo-opened"))
            .unwrap_or(false)
    })
}

/// 标记演示钩子已打开。
#[cfg(not(target_arch = "wasm32"))]
fn mark_picker_demo_consumed(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.insert_temp(
            egui::Id::unique("ffmpegfreeui-rs-file-picker-demo-opened"),
            true,
        );
    });
}

/// 演示选择器的默认目录：优先截图目录，保证列表里有内容。
#[cfg(not(target_arch = "wasm32"))]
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
#[cfg(not(target_arch = "wasm32"))]
fn merge_prepared_files(state: &mut AppState, files: impl IntoIterator<Item = PathBuf>) -> usize {
    merge_prepared_files_sized(state, files.into_iter().map(|file| (file, None)))
}

/// 合并文件到准备列表；`Some(size)` 用于覆盖浏览器端列表条目的真实大小
/// （桌面 `None` 时仍由 `PreparedFile::from_path` 读取本机元数据）。
fn merge_prepared_files_sized(
    state: &mut AppState,
    files: impl IntoIterator<Item = (PathBuf, Option<u64>)>,
) -> usize {
    let before = state.prepared_files.len();
    for (file, size) in files {
        if !state
            .prepared_files
            .iter()
            .any(|existing| existing.path == file)
        {
            let mut prepared = PreparedFile::from_path(file);
            if let Some(size) = size {
                prepared.size_bytes = size;
            }
            state.prepared_files.push(prepared);
        }
    }
    let added = state.prepared_files.len() - before;
    sort_files(state);
    added
}

/// 应用选择器结果：文件追加文件，文件夹递归收集后追加。
fn apply_picker_outcome(
    state: &mut AppState,
    ctx: &egui::Context,
    outcome: FilePickerOutcome,
    sizes: &[Option<u64>],
) {
    #[cfg(target_arch = "wasm32")]
    {
        // 浏览器端：选择结果来自服务端媒体根（FilePicker + FileSource）。文件直接加入；
        // 文件夹经 `/fs/list` 递归收集（跳过隐藏/系统项，异步轮询见
        // `poll_remote_folder_collect`），不访问本机文件系统。
        match outcome.mode {
            FilePickerMode::OpenFiles => {
                let files: Vec<(PathBuf, Option<u64>)> = outcome
                    .paths
                    .into_iter()
                    .enumerate()
                    .map(|(index, path)| (path, sizes.get(index).copied().flatten()))
                    .collect();
                let added = merge_prepared_files_sized(state, files);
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
                if start_remote_folder_collect(ctx, dir.clone()) {
                    state.info(format!("正在从媒体根文件夹添加文件：{}", dir.display()));
                } else {
                    state.error("文件数据源不可用，无法收集文件夹".to_owned());
                }
            }
        }
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = ctx;
        let _ = sizes;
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
}

/// 浏览器端递归收集状态：队列中的待列目录（含深度）、当前请求号与已收集文件。
#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone, Default)]
struct RemoteFolderCollect {
    queue: Vec<(PathBuf, usize)>,
    pending: Option<(u64, PathBuf, usize)>,
    files: Vec<(PathBuf, u64)>,
}

#[cfg(target_arch = "wasm32")]
fn remote_folder_collect_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-prepare-remote-folder-collect")
}

/// 开始一次远程文件夹递归收集（每个目录经 `FileSource::request_list` 异步列举）。
#[cfg(target_arch = "wasm32")]
fn start_remote_folder_collect(ctx: &egui::Context, dir: PathBuf) -> bool {
    if crate::remote::files::file_source().is_none() {
        return false;
    }
    let job = RemoteFolderCollect {
        queue: vec![(dir, 0)],
        pending: None,
        files: Vec::new(),
    };
    ctx.data_mut(|data| data.insert_temp(remote_folder_collect_id(), job));
    ctx.request_repaint();
    true
}

/// 每帧推进远程文件夹收集：逐目录请求 `/fs/list`，收集非隐藏/非系统文件；完成后
/// 合并到准备列表并提示（与桌面 `collect_files` 的跳过规则一致）。
#[cfg(target_arch = "wasm32")]
fn poll_remote_folder_collect(state: &mut AppState, ctx: &egui::Context) {
    let Some(source) = crate::remote::files::file_source() else {
        return;
    };
    let mut job = ctx
        .data(|data| data.get_temp::<RemoteFolderCollect>(remote_folder_collect_id()))
        .unwrap_or_default();
    if job.queue.is_empty() && job.pending.is_none() {
        return;
    }
    loop {
        if let Some((request_id, dir, depth)) = job.pending.take() {
            let Some(result) = source.poll_list(request_id) else {
                job.pending = Some((request_id, dir, depth));
                break;
            };
            if let Ok(entries) = result {
                for entry in entries {
                    let name = entry.name;
                    if name.starts_with('.') {
                        continue;
                    }
                    if name.eq_ignore_ascii_case("System Volume Information")
                        || name.eq_ignore_ascii_case("$RECYCLE.BIN")
                    {
                        continue;
                    }
                    if entry.is_dir {
                        if depth < 32 {
                            job.queue.push((entry.path, depth + 1));
                        }
                    } else {
                        job.files.push((entry.path, entry.size_bytes.unwrap_or(0)));
                    }
                }
            }
        }
        let Some((next_dir, depth)) = job.queue.pop() else {
            break;
        };
        let request_id = source.request_list(&next_dir);
        job.pending = Some((request_id, next_dir, depth));
    }
    if job.queue.is_empty() && job.pending.is_none() {
        let added = merge_prepared_files_sized(
            state,
            job.files.into_iter().map(|(path, size)| (path, Some(size))),
        );
        state.info(format!("已从文件夹添加 {added} 个文件（跳过隐藏/系统项）"));
        ctx.data_mut(|data| {
            data.remove_temp::<RemoteFolderCollect>(remote_folder_collect_id());
        });
    } else {
        ctx.data_mut(|data| {
            data.insert_temp(remote_folder_collect_id(), job);
        });
        ctx.request_repaint_after(Duration::from_millis(50));
    }
}

/// 递归收集文件（跳过隐藏项与系统目录；深度上限 32 防符号链接环）。
#[cfg(not(target_arch = "wasm32"))]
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
    sort_prepared_files(&mut state.prepared_files, state.prepare_sort);
}

/// 按指定排序方式排序准备文件（纯函数，便于回归测试）。
///
/// 「后缀名」排序大小写不敏感（按 `ext_upper` 逐字符折叠 ASCII 大小写比较），
/// 使用稳定排序：同后缀文件保持列表原有次序（3FUI 列表顺序）。
fn sort_prepared_files(files: &mut [PreparedFile], sort: PrepareSort) {
    match sort {
        PrepareSort::ListAsc => {}
        PrepareSort::ListDesc => files.reverse(),
        PrepareSort::SizeAsc => files.sort_by_key(|file| file.size_bytes),
        PrepareSort::SizeDesc => {
            files.sort_by_key(|file| std::cmp::Reverse(file.size_bytes));
        }
        PrepareSort::ExtAsc => {
            files.sort_by(|a, b| compare_ext_ignore_case(&a.ext_upper, &b.ext_upper))
        }
        PrepareSort::ExtDesc => {
            files.sort_by(|a, b| compare_ext_ignore_case(&b.ext_upper, &a.ext_upper));
        }
    }
}

/// 大小写不敏感的后缀比较（逐字符折叠，避免每次比较分配字符串）。
fn compare_ext_ignore_case(left: &str, right: &str) -> Ordering {
    let mut left = left.chars().flat_map(char::to_lowercase);
    let mut right = right.chars().flat_map(char::to_lowercase);
    loop {
        match (left.next(), right.next()) {
            (Some(a), Some(b)) => match a.cmp(&b) {
                Ordering::Equal => {}
                other => return other,
            },
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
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

// ---------------------------------------------------------------------------
// 准备页入队语义（Web：已保存预设用预设名，未保存/新建用 preset_json；不写预设）
// ---------------------------------------------------------------------------

/// 构建准备页/参数面板「应用到队列」的批量请求。
///
/// - 已保存且无未保存修改（`selected_preset_name` 有值且 `preset_modified = false`）：
///   发送预设名（服务端按内置 → 用户 → 社区解析并只读加载），仍随请求附带当前
///   `preset_json` 作为 UI 契约字段，但适配层只发送 `preset`；
/// - 未保存修改或新建/未命名：只发送当前参数面板的 `preset_json`（仅内存，不写盘）；
/// - 不创建目录/不写预设；准备页无「允许自动开始」控件，批次请求默认 `allow_auto_start: true`，
///   由队列引擎按全局设置 `queue.auto_start` 决定是否自动开始（关闭时不自动开始；与原生桥一致）。
pub fn build_prepare_batch_request(
    state: &AppState,
    paths: Vec<String>,
) -> Result<QueueBatchAddRequest, String> {
    if paths.is_empty() {
        return Err("没有可添加的文件".to_owned());
    }
    let preset_json =
        serde_json::to_string(&state.preset).map_err(crate::state::preset_serialization_error)?;
    let saved_name = if state.preset_modified {
        None
    } else {
        state
            .selected_preset_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    };
    let request = QueueBatchAddRequest::new(paths, preset_json, QueueBatchOrigin::Prepare, true);
    Ok(match saved_name {
        Some(name) => request.with_preset_name(name),
        None => request,
    })
}

/// 当前已安装的远程媒体根（原生/未安装 = `None`，不做本地校验）。
///
/// 队列页 Web 定位/下载（`web_locate_downloads`）复用同一媒体根来源。
pub(crate) fn remote_media_roots() -> Option<Vec<PathBuf>> {
    crate::remote::files::file_source()
        .filter(|source| source.is_remote())
        .map(|source| source.roots())
}

/// 本地媒体根校验：路径必须在已配置媒体根内、绝对、无 `..`/NUL。
///
/// 浏览器端输入只能来自媒体根；服务端仍会做 canonicalize（符号链接逃逸等）
/// 并返回中文错误，这里先拒绝明显越界路径，避免无谓请求。
pub fn validate_prepare_input_paths(
    paths: &[String],
    remote_roots: Option<&[PathBuf]>,
) -> Result<(), String> {
    let Some(roots) = remote_roots else {
        return Ok(());
    };
    if roots.is_empty() {
        return Err(crate::file_picker::REMOTE_NO_ROOTS_ERROR.to_owned());
    }
    for path in paths {
        if path.trim().is_empty() {
            return Err("无效路径：空路径".to_owned());
        }
        let candidate = PathBuf::from(path);
        let invalid = path.contains('\0')
            || candidate
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
            || !candidate.has_root()
            || !crate::file_picker::is_within_media_roots(roots, &candidate);
        if invalid {
            return Err(format!("路径不在允许的媒体根内：{path}"));
        }
    }
    Ok(())
}

/// 校验并提交一次准备页来源的批量入队（已保存预设名或未保存 `preset_json`）。
///
/// 本地校验失败/序列化失败/已有 pending 时返回中文原因且不登记 pending、不发请求。
pub fn enqueue_prepared_paths(
    state: &mut AppState,
    bridge: &dyn QueueBridge,
    paths: Vec<String>,
) -> Result<u64, String> {
    if state.prepare_join_pending() {
        return Err(BATCH_ADD_PENDING_TIP.to_owned());
    }
    if paths.is_empty() {
        return Err("没有可添加的文件".to_owned());
    }
    let roots = remote_media_roots();
    validate_prepare_input_paths(&paths, roots.as_deref())?;
    let request = build_prepare_batch_request(state, paths)?;
    state.start_batch_add_request(bridge, request)
}

/// 参数面板「应用到队列」：用当前参数面板预设把准备页文件加入编码队列。
///
/// 未保存修改/新建预设按 `preset_json` 入队（不写预设）；已保存预设用预设名。
pub fn apply_current_preset_to_queue(
    state: &mut AppState,
    bridge: Option<&dyn QueueBridge>,
) -> Result<u64, String> {
    if state.prepared_files.is_empty() {
        return Err("准备文件列表为空：请先在准备页添加文件".to_owned());
    }
    let Some(bridge) = bridge else {
        return Err(crate::state::BATCH_ADD_ENGINE_UNAVAILABLE_TIP.to_owned());
    };
    let paths: Vec<String> = state
        .prepared_files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    enqueue_prepared_paths(state, bridge, paths)
}

/// 用当前预设把准备文件变成队列任务（异步批量）。
///
/// 正常运行时经 [`QueueBridge::add_preset_files`] 交给 app 侧 FIFO 批量 worker，点击后
/// 立即返回并进入 pending（按钮禁用；结果经 `QueueBatchAddFinished` 异步提示：成功清表
/// 切页、缺失/失败保留列表）；仅在没有安装引擎桥的预览/演示环境才退化为本地占位任务
/// （否则会出现「待处理文件消失但队列没有任务」的用户可见缺陷）。
fn add_to_queue(state: &mut AppState) {
    let bridge = bridge();
    add_to_queue_with(state, bridge.as_deref());
}

/// 可注入桥的异步提交实现（单测用；正式路径取全局桥）。
fn add_to_queue_with(state: &mut AppState, bridge: Option<&dyn QueueBridge>) {
    if state.prepare_join_pending() {
        return;
    }
    if state.prepared_files.is_empty() {
        let anchor = state.prepare_list_anchor;
        state.notify_timed_at(
            NotificationLevel::Info,
            anchor,
            BATCH_ADD_EMPTY_TIP,
            BATCH_ADD_EMPTY_TIP_TTL,
        );
        return;
    }
    let paths: Vec<String> = state
        .prepared_files
        .iter()
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    match bridge {
        Some(bridge) => {
            if let Err(message) = enqueue_prepared_paths(state, bridge, paths) {
                if message == "没有可添加的文件" {
                    let anchor = state.prepare_list_anchor;
                    state.notify_timed_at(
                        NotificationLevel::Info,
                        anchor,
                        BATCH_ADD_EMPTY_TIP,
                        BATCH_ADD_EMPTY_TIP_TTL,
                    );
                } else {
                    let anchor = state.prepare_list_anchor;
                    state.notify_timed_at(
                        NotificationLevel::Error,
                        anchor,
                        batch_add_failure_tip(&message),
                        BATCH_ADD_FAILURE_TIP_TTL,
                    );
                }
            }
        }
        None => {
            let count = state.prepared_files.len();
            add_placeholder_tasks(state);
            state.info(format!(
                "已加入编码队列：{count} 个任务（未连接编码引擎，仅本地预览）"
            ));
            state.prepared_files.clear();
            state.prepared_selected = None;
            state.navigate(Page::Queue);
        }
    }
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
#[cfg(not(target_arch = "wasm32"))]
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
    if state.preset.video_encoder_codec.is_empty()
        && let Some((_, mut preset)) = ffmpegfreeui_rs_core::preset::builtin::builtin_presets()
            .into_iter()
            .find(|(name, _)| name.contains("SVT-AV1"))
    {
        preset.output_container = "mkv".to_owned();
        state.preset = preset;
    }
    sort_files(state);
    add_to_queue(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::queue::{QueueBatchAddRequest, QueueUiCommand};
    use crate::state::PlatformBackend;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use table_interaction_probe::{CellProbe, RowProbe, Snapshot};

    const TEST_FRAME_DT: f64 = 1.0 / 60.0;
    static NEXT_HARNESS_ROOT: AtomicU64 = AtomicU64::new(0);

    fn unique_prepare_test_root() -> PathBuf {
        std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-prepare-interaction-{}-{}",
            std::process::id(),
            NEXT_HARNESS_ROOT.fetch_add(1, AtomicOrdering::Relaxed)
        ))
    }

    fn test_prepared_files(count: usize) -> Vec<PreparedFile> {
        (0..count)
            .map(|index| PreparedFile {
                path: PathBuf::from(format!("/videos/片段 {index:02}.mp4")),
                name: format!("片段 {index:02}.mp4"),
                ext_upper: "MP4".to_owned(),
                size_bytes: 734_003_200 + index as u64,
            })
            .collect()
    }

    fn raw_input_at(time: f64, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1184.0, 720.0),
            )),
            time: Some(time),
            predicted_dt: TEST_FRAME_DT as f32,
            focused: true,
            events,
            ..Default::default()
        }
    }

    fn primary_button_event(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn arrow_down_event() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: Some(egui::Key::ArrowDown),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn wheel_down_event(delta_y: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, delta_y),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        }
    }

    trait PrepareInputHarness {
        fn frame(&mut self, events: Vec<egui::Event>) -> Snapshot;

        fn warm(&mut self, frames: usize) -> Snapshot {
            let mut snapshot = Snapshot::default();
            for _ in 0..frames {
                snapshot = self.frame(Vec::new());
            }
            snapshot
        }

        fn click_at(&mut self, pos: egui::Pos2) -> Snapshot {
            let _ = self.frame(vec![egui::Event::PointerMoved(pos)]);
            let _ = self.frame(vec![primary_button_event(pos, true)]);
            self.frame(vec![primary_button_event(pos, false)])
        }

        fn double_click_at(&mut self, pos: egui::Pos2) -> Snapshot {
            let _ = self.click_at(pos);
            let _ = self.frame(vec![primary_button_event(pos, true)]);
            self.frame(vec![primary_button_event(pos, false)])
        }
    }

    struct TableHarness {
        ctx: egui::Context,
        theme: Theme,
        files: Vec<PreparedFile>,
        height: f32,
        now: f64,
    }

    impl TableHarness {
        fn new(files: Vec<PreparedFile>, height: f32) -> Self {
            let ctx = egui::Context::default();
            let theme = Theme::dark();
            theme.apply(&ctx, 1.0);
            Self {
                ctx,
                theme,
                files,
                height,
                now: 0.0,
            }
        }
    }

    impl PrepareInputHarness for TableHarness {
        fn frame(&mut self, events: Vec<egui::Event>) -> Snapshot {
            let input = raw_input_at(self.now, events);
            self.now += TEST_FRAME_DT;
            table_interaction_probe::reset();
            let ctx = &self.ctx;
            let theme = &self.theme;
            let files = &self.files;
            let height = self.height;
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_max_width(960.0);
                ui.set_max_height(height);
                let _ = prepare_table(ui, theme, files, None, height, 0.0);
            });
            output.textures_delta.clear();
            table_interaction_probe::take()
        }
    }

    struct RenderHarness {
        ctx: egui::Context,
        state: AppState,
        now: f64,
    }

    impl RenderHarness {
        fn new(files: Vec<PreparedFile>) -> Self {
            Self::with_root(files, unique_prepare_test_root())
        }

        fn with_root(files: Vec<PreparedFile>, root: PathBuf) -> Self {
            let ctx = egui::Context::default();
            let mut state = AppState::new(
                ffmpegfreeui_rs_core::settings::DataPaths::from_root(root),
                ffmpegfreeui_rs_core::settings::Settings::default(),
            );
            state.theme.apply(&ctx, 1.0);
            state.prepared_files = files;
            Self {
                ctx,
                state,
                now: 0.0,
            }
        }

        fn geometry(theme: Theme, backend: PlatformBackend) -> Self {
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            let mut state = AppState::new(
                ffmpegfreeui_rs_core::settings::DataPaths::from_root(unique_prepare_test_root()),
                ffmpegfreeui_rs_core::settings::Settings::default(),
            );
            state.theme = theme;
            state.theme.apply(&ctx, 1.0);
            state.platform_backend = backend;
            Self {
                ctx,
                state,
                now: 0.0,
            }
        }

        fn geometry_frame(&mut self, width: f32) -> egui::FullOutput {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 720.0),
                )),
                time: Some(self.now),
                predicted_dt: TEST_FRAME_DT as f32,
                focused: true,
                ..Default::default()
            };
            self.now += TEST_FRAME_DT;
            let ctx = &self.ctx;
            let state = &mut self.state;
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
            let mut output = ctx.run_ui(input, |ui| render(state, ui, &cmd_tx));
            output.textures_delta.clear();
            output
        }
    }

    impl PrepareInputHarness for RenderHarness {
        fn frame(&mut self, events: Vec<egui::Event>) -> Snapshot {
            let input = raw_input_at(self.now, events);
            self.now += TEST_FRAME_DT;
            table_interaction_probe::reset();
            let ctx = &self.ctx;
            let state = &mut self.state;
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
            let mut output = ctx.run_ui(input, |ui| render(state, ui, &cmd_tx));
            output.textures_delta.clear();
            table_interaction_probe::take()
        }
    }

    fn cell_at(snapshot: &Snapshot, row: usize, col: usize) -> CellProbe {
        snapshot
            .cells
            .iter()
            .find(|cell| cell.row == row && cell.col == col)
            .cloned()
            .unwrap_or_else(|| panic!("缺少第 {row} 行第 {col} 列探针：{snapshot:?}"))
    }

    fn row_at(snapshot: &Snapshot, row: usize) -> RowProbe {
        snapshot
            .rows
            .iter()
            .find(|probe| probe.row == row)
            .cloned()
            .unwrap_or_else(|| panic!("缺少第 {row} 行响应探针：{snapshot:?}"))
    }

    fn row_bounds(snapshot: &Snapshot, row: usize) -> egui::Rect {
        let cells: Vec<CellProbe> = snapshot
            .cells
            .iter()
            .filter(|cell| cell.row == row)
            .cloned()
            .collect();
        assert_eq!(cells.len(), 4, "第 {row} 行应有四列：{cells:?}");
        egui::Rect::from_min_max(cells[0].cell_rect.min, cells[3].cell_rect.max)
    }

    /// 收集一帧中所有文本 (`text`, `rect`)（真实 egui 排版结果，不走估算）。
    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let galley = &text.galley;
                    out.push((
                        galley.text().to_owned(),
                        egui::Rect::from_min_size(text.pos, galley.size()),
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
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn has_rect_fill(output: &egui::FullOutput, fill: egui::Color32) -> bool {
        fn walk(shape: &egui::Shape, fill: egui::Color32) -> bool {
            match shape {
                egui::Shape::Rect(rect) => rect.fill == fill,
                egui::Shape::Vec(shapes) => shapes.iter().any(|shape| walk(shape, fill)),
                _ => false,
            }
        }
        output
            .shapes
            .iter()
            .any(|clipped| walk(&clipped.shape, fill))
    }

    /// 回归（用户反馈）：准备页不再显示 Wayland 原生模式徽标/拖放提示；X11 与 Wayland
    /// 后端渲染一致（工具条贴页面顶部且位置相同），删除徽标后不留下占位空白。
    #[test]
    fn prepare_has_no_wayland_badge_and_toolbar_matches_for_x11_and_wayland() {
        for (theme_name, theme) in [("深色", Theme::dark()), ("浅色", Theme::light())] {
            for width in [850.0_f32, 600.0, 480.0] {
                let badge_fill = egui::Color32::from_rgba_unmultiplied(
                    theme.warning.r(),
                    theme.warning.g(),
                    theme.warning.b(),
                    40,
                );
                let mut x11 = RenderHarness::geometry(theme, PlatformBackend::X11);
                let _ = x11.geometry_frame(width);
                let x11_output = x11.geometry_frame(width);
                let x11_texts = collect_text_rects(&x11_output);
                let mut wayland = RenderHarness::geometry(theme, PlatformBackend::Wayland);
                let _ = wayland.geometry_frame(width);
                let wayland_output = wayland.geometry_frame(width);
                let wayland_texts = collect_text_rects(&wayland_output);

                for (backend, texts, output) in [
                    ("X11", &x11_texts, &x11_output),
                    ("Wayland", &wayland_texts, &wayland_output),
                ] {
                    assert!(
                        !has_rect_fill(output, badge_fill),
                        "{theme_name} {width}px {backend} 不应绘制 Wayland 徽标背景"
                    );
                    assert!(
                        texts
                            .iter()
                            .all(|(text, _)| !text.contains("Wayland 原生模式")
                                && !text.contains("系统不支持把文件拖进窗口")
                                && !text.contains("Wayland 后端限制")
                                && !text.contains("允许自动开始")
                                && !text.contains("选择已保存预设")
                                && !text.contains("该来源没有已保存预设")),
                        "{theme_name} {width}px {backend} 不应出现 Wayland 徽标/提示或 Web 专属准备页控件文案：{texts:#?}"
                    );
                }

                let x11_toolbar = x11_texts
                    .iter()
                    .find(|(text, _)| text == "加入编码队列")
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| {
                        panic!("{theme_name} {width}px X11 缺少工具条按钮：{x11_texts:#?}")
                    });
                let wayland_toolbar = wayland_texts
                    .iter()
                    .find(|(text, _)| text == "加入编码队列")
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| {
                        panic!("{theme_name} {width}px Wayland 缺少工具条按钮：{wayland_texts:#?}")
                    });
                assert!(
                    x11_toolbar.top() < 15.0,
                    "{theme_name} {width}px X11 工具条应贴页面顶部（实际 top={:.2}）",
                    x11_toolbar.top()
                );
                assert!(
                    wayland_toolbar.top() < 15.0,
                    "{theme_name} {width}px Wayland 工具条应贴页面顶部（实际 top={:.2}）",
                    wayland_toolbar.top()
                );
                assert!(
                    (x11_toolbar.top() - wayland_toolbar.top()).abs() <= 0.01,
                    "{theme_name} {width}px 工具条位置不得因后端不同：\
                     X11 top={:.2} Wayland top={:.2}",
                    x11_toolbar.top(),
                    wayland_toolbar.top()
                );
            }
        }
    }

    fn layout_signature(snapshot: &Snapshot) -> Vec<(usize, usize, i32, i32)> {
        let mut signature: Vec<_> = snapshot
            .cells
            .iter()
            .map(|cell| {
                (
                    cell.row,
                    cell.col,
                    (cell.cell_rect.top() * 100.0).round() as i32,
                    (cell.cell_rect.left() * 100.0).round() as i32,
                )
            })
            .collect();
        signature.sort_unstable();
        signature
    }

    fn assert_label_center_target(snapshot: &Snapshot, row: usize, col: usize) -> egui::Pos2 {
        let cell = cell_at(snapshot, row, col);
        let pos = cell.label_rect.center();
        assert!(
            cell.label_rect.width() > 1.0 && cell.label_rect.height() > 1.0,
            "第 {col} 列标签应有真实可点击文字区域：{cell:?}"
        );
        assert!(cell.label_rect.contains(pos));
        assert!(cell.cell_rect.contains(pos));
        assert!(
            pos.x > cell.cell_rect.left() + 6.0 && pos.x < cell.cell_rect.right() - 2.0,
            "测试点必须落在文字区而非单元格左右留白：{cell:?}"
        );
        pos
    }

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

    use ffmpegfreeui_rs_core::preset::PresetV6;

    fn prepared(path: &str) -> PreparedFile {
        PreparedFile::from_path(PathBuf::from(path))
    }

    /// 准备页异步批量提交的假桥：只记录请求，不启动 worker/不改全局桥。
    struct BatchTestBridge {
        requests: std::sync::Mutex<Vec<QueueBatchAddRequest>>,
    }

    impl BatchTestBridge {
        fn new() -> Self {
            Self {
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<QueueBatchAddRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl crate::pages::queue::QueueBridge for BatchTestBridge {
        fn snapshot(&self) -> crate::pages::queue::QueueUiSnapshot {
            crate::pages::queue::QueueUiSnapshot::default()
        }

        fn send(&self, _command: QueueUiCommand) {}

        fn add_preset_files(&self, request: QueueBatchAddRequest) {
            self.requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request);
        }
    }

    fn batch_state_with_files(files: Vec<PreparedFile>) -> AppState {
        let mut state = AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(unique_prepare_test_root()),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        );
        state.prepared_files = files;
        state.page = Page::Prepare;
        state
    }

    fn render_sized_button(enabled: bool) -> bool {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 400.0),
            )),
            ..egui::RawInput::default()
        };
        let mut button_enabled = !enabled;
        let mut output = ctx.run_ui(input, |ui| {
            button_enabled = sized_button_enabled(ui, "加入编码队列", 130.0, enabled).enabled();
        });
        output.textures_delta.clear();
        button_enabled
    }

    fn rect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
        fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
            match shape {
                egui::Shape::Rect(rect) => out.push(rect.clone()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut shapes = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut shapes);
        }
        shapes
    }

    /// 准备页「加入编码队列」异步提交后进入 pending（禁用/防重入），
    /// 结果经 `QueueBatchAddFinished` 报告；缺失结果保留列表并展示共享提示。
    #[test]
    fn prepare_add_pending_disables_and_reports_results() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let preset = PresetV6 {
            output_container: "mkv".to_owned(),
            video_encoder_codec: "libsvtav1".to_owned(),
            ..PresetV6::default()
        };
        let mut state = batch_state_with_files(vec![
            prepared("/videos/输入 一.mp4"),
            prepared("/videos/输入 二.mkv"),
        ]);
        state.preset = preset.clone();
        state.prepare_list_anchor = Some(egui::Rect::from_min_size(
            egui::pos2(10.0, 100.0),
            egui::vec2(600.0, 300.0),
        ));
        let bridge = BatchTestBridge::new();

        add_to_queue_with(&mut state, Some(&bridge));

        assert!(state.prepare_join_pending(), "提交后应进入 pending");
        let requests = bridge.requests();
        assert_eq!(requests.len(), 1, "一次点击只提交一个批量请求");
        let request = &requests[0];
        assert_eq!(request.origin, QueueBatchOrigin::Prepare);
        assert!(request.check_missing, "准备来源必须检查缺失文件");
        assert_ne!(request.request_id, 0, "UI 必须提供请求编号用于匹配结果");
        assert_eq!(request.paths.len(), 2);
        assert!(request.paths[0].contains("输入 一.mp4"));
        assert!(request.paths[1].contains("输入 二.mkv"));
        let parsed: PresetV6 =
            serde_json::from_str(&request.preset_json).expect("预设 JSON 可解析");
        assert_eq!(parsed, preset);

        // 结果到达前不得提前清表/切页（旧同步流程会立即清空并切页）。
        assert_eq!(state.prepared_files.len(), 2);
        assert_eq!(state.page, Page::Prepare);
        assert!(state.notifications.is_empty());

        // 防重入：pending 期间再次触发不再发送请求、不清表、不切页。
        add_to_queue_with(&mut state, Some(&bridge));
        assert_eq!(bridge.requests().len(), 1, "pending 期间不得重复提交");
        assert_eq!(state.prepared_files.len(), 2);
        assert_eq!(state.page, Page::Prepare);

        // 异步结果（缺失）经 app 处理：解除 pending、保留列表、共享提示。
        assert!(crate::app::apply_queue_batch_add_finished(
            &mut state,
            request.request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::MissingFile {
                path: "/videos/缺失.mp4".to_owned(),
            },
        ));
        assert!(!state.prepare_join_pending());
        assert_eq!(
            state.prepared_files.len(),
            2,
            "缺失文件结果必须保留准备列表"
        );
        assert_eq!(state.page, Page::Prepare);
        let notice = state.notifications.back().expect("应有缺失提示");
        assert_eq!(notice.level, crate::events::NotificationLevel::Warning);
        assert_eq!(notice.text, "找不到文件：/videos/缺失.mp4");
        assert_eq!(notice.ttl, crate::state::BATCH_ADD_MISSING_TIP_TTL);
        assert_eq!(notice.anchor, state.prepare_list_anchor);

        // 重复结果不得重复提示/改变状态。
        assert!(!crate::app::apply_queue_batch_add_finished(
            &mut state,
            request.request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::MissingFile {
                path: "/videos/缺失.mp4".to_owned(),
            },
        ));
        assert_eq!(state.notifications.len(), 1);

        // 禁用态与启用态的共享按钮响应：pending 时按钮必须为 disabled。
        assert!(!render_sized_button(false), "pending 时按钮应禁用");
        assert!(render_sized_button(true), "空闲时按钮应可点击");
    }

    /// 空准备列表只给共享提示，不进入 pending、不提交、不切页（文案重写但语义一致）。
    #[test]
    fn prepare_empty_list_tips_without_pending() {
        let mut state = batch_state_with_files(Vec::new());
        let anchor = egui::Rect::from_min_size(egui::pos2(10.0, 100.0), egui::vec2(600.0, 300.0));
        state.prepare_list_anchor = Some(anchor);
        let bridge = BatchTestBridge::new();

        add_to_queue_with(&mut state, Some(&bridge));

        assert!(bridge.requests().is_empty());
        assert!(!state.prepare_join_pending());
        assert_eq!(state.page, Page::Prepare);
        let notice = state.notifications.back().expect("应有空列表提示");
        assert_eq!(notice.level, crate::events::NotificationLevel::Info);
        assert_eq!(notice.text, "还没有准备文件，请先添加文件");
        assert_eq!(notice.ttl, crate::state::BATCH_ADD_EMPTY_TIP_TTL);
        assert_eq!(notice.anchor, Some(anchor));
    }

    /// 准备页顶部五个工具条按钮均有 hover（79/主题 hover）/ pressed（94/主题 pressed）
    /// 表面反馈；不再被固定 `.fill(surface)` 覆盖。
    #[test]
    fn toolbar_buttons_have_hover_and_pressed_feedback() {
        let buttons = [
            ("加入编码队列", BTN_ADD_TO_QUEUE_WIDTH),
            ("添加文件", BTN_ADD_FILES_WIDTH),
            ("添加文件夹及子目录", BTN_ADD_DIR_WIDTH),
            ("移除选中", BTN_REMOVE_SELECTED_WIDTH),
            ("移除全部", BTN_REMOVE_ALL_WIDTH),
        ];
        for mut theme in [crate::theme::Theme::dark(), crate::theme::Theme::light()] {
            theme.animations = false;
            for (text, width) in buttons {
                let ctx = egui::Context::default();
                theme.apply(&ctx, 1.0);
                let input = |events| egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 400.0),
                    )),
                    events,
                    ..egui::RawInput::default()
                };
                let mut button_rect = egui::Rect::NOTHING;
                let mut output = ctx.run_ui(input(Vec::new()), |ui| {
                    button_rect = sized_button(ui, text, width).rect;
                });
                output.textures_delta.clear();
                let has_fill = |output: &egui::FullOutput, fill| {
                    rect_shapes(output)
                        .iter()
                        .any(|shape| shape.rect == button_rect && shape.fill == fill)
                };
                assert!(
                    has_fill(&output, surface(&theme)),
                    "「{text}」常态表面应为 {:#?}",
                    surface(&theme)
                );
                let center = button_rect.center();
                let mut output = ctx.run_ui(input(vec![egui::Event::PointerMoved(center)]), |ui| {
                    let _ = sized_button(ui, text, width);
                });
                output.textures_delta.clear();
                assert!(
                    has_fill(&output, surface_hover(&theme)),
                    "「{text}」hover 表面应为 {:#?}",
                    surface_hover(&theme)
                );
                let mut output = ctx.run_ui(
                    input(vec![
                        egui::Event::PointerMoved(center),
                        egui::Event::PointerButton {
                            pos: center,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]),
                    |ui| {
                        let _ = sized_button(ui, text, width);
                    },
                );
                output.textures_delta.clear();
                assert!(
                    has_fill(&output, surface_pressed(&theme)),
                    "「{text}」pressed 表面应为 {:#?}",
                    surface_pressed(&theme)
                );
            }
        }
    }

    /// 复现用户反馈：准备页空列表连续点击「加入编码队列」，通知固定右上角、
    /// 不覆盖标题栏、多条不重叠（忽略列表锚点）。
    #[test]
    fn empty_list_repeated_clicks_stack_top_right_without_titlebar_overlap() {
        let mut state = batch_state_with_files(Vec::new());
        state.prepare_list_anchor = Some(egui::Rect::from_min_size(
            egui::pos2(10.0, 300.0),
            egui::vec2(600.0, 200.0),
        ));
        let bridge = BatchTestBridge::new();
        for _ in 0..3 {
            add_to_queue_with(&mut state, Some(&bridge));
        }
        assert_eq!(state.notifications.len(), 3, "连续点击应产生三条通知");
        let mut notifications = std::mem::take(&mut state.notifications);
        for notice in notifications.iter_mut() {
            notice.created_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
            notice.ttl = std::time::Duration::from_secs(60);
            notice.fade = std::time::Duration::from_millis(400);
        }
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 960.0));
        let mut cards = Vec::new();
        for pass in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = crate::widgets::show_notifications(ui.ctx(), &mut notifications);
            });
            if pass == 2 {
                cards = rect_shapes(&output)
                    .into_iter()
                    .filter(|shape| {
                        shape.blur_width == 0.0
                            && (shape.rect.width() - crate::widgets::NOTIFICATION_MAX_WIDTH).abs()
                                < 0.5
                    })
                    .map(|shape| shape.rect)
                    .collect();
                cards.sort_by(|a, b| a.top().total_cmp(&b.top()));
            }
            output.textures_delta.clear();
        }
        assert_eq!(cards.len(), 3, "三条连续空列表提示应全部绘制：{cards:?}");
        for card in &cards {
            assert!(
                (card.right() - (screen.right() - 16.0)).abs() <= 0.6,
                "通知应固定右上角（右边距 16）：{card:?}"
            );
            assert!(
                card.top() >= 42.0 + 8.0 - 0.5,
                "通知不得覆盖标题栏：{card:?}"
            );
        }
        for pair in cards.windows(2) {
            assert!(!pair[0].intersects(pair[1]), "多条通知不得重叠：{pair:?}");
            assert!(
                pair[1].top() >= pair[0].bottom() + 8.0 - 0.5,
                "通知之间应保留 8px 间距：{pair:?}"
            );
        }
    }

    /// 用户反馈 4：新增「按后缀名」排序——大小写不敏感，同后缀保持原有次序（稳定排序）。
    #[test]
    fn ext_sort_asc_is_case_insensitive_and_stable() {
        let mut files: Vec<PreparedFile> = [
            "/videos/a.MP4",
            "/videos/b.mkv",
            "/videos/c.mp4",
            "/videos/d.Mkv",
            "/videos/no_ext",
        ]
        .iter()
        .map(|path| prepared(path))
        .collect();
        sort_prepared_files(&mut files, PrepareSort::ExtAsc);
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["no_ext", "b.mkv", "d.Mkv", "a.MP4", "c.mp4"],
            "后缀名升序：空后缀最前、大小写不敏感、同后缀保持添加顺序"
        );
    }

    /// 后缀名降序：组间反向，组内仍保持添加顺序（稳定排序，不因反转比较器而打乱同后缀）。
    #[test]
    fn ext_sort_desc_keeps_same_suffix_order() {
        let mut files: Vec<PreparedFile> = [
            "/videos/a.MP4",
            "/videos/b.mkv",
            "/videos/c.mp4",
            "/videos/d.Mkv",
            "/videos/no_ext",
        ]
        .iter()
        .map(|path| prepared(path))
        .collect();
        sort_prepared_files(&mut files, PrepareSort::ExtDesc);
        let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["a.MP4", "c.mp4", "b.mkv", "d.Mkv", "no_ext"],
            "后缀名降序：同后缀组内保持添加顺序"
        );
    }

    /// 后缀名比较是大小写不敏感的（`MP4` 与 `mp4`、`Mkv` 与 `MKV` 同组）。
    #[test]
    fn compare_ext_ignore_case_folds_ascii_case() {
        assert_eq!(compare_ext_ignore_case("MP4", "mp4"), Ordering::Equal);
        assert_eq!(compare_ext_ignore_case("mkv", "Mkv"), Ordering::Equal);
        assert_eq!(compare_ext_ignore_case("", "MKV"), Ordering::Less);
        assert_eq!(compare_ext_ignore_case("MKV", ""), Ordering::Greater);
        assert_eq!(compare_ext_ignore_case("MP4", "MKV"), Ordering::Greater);
    }

    /// 排序下拉：新选项追加在末尾，旧选项顺序与默认值不变（兼容旧行为/旧截图）。
    #[test]
    fn prepare_sort_all_appends_extension_variants() {
        assert_eq!(
            PrepareSort::ALL,
            &[
                PrepareSort::ListAsc,
                PrepareSort::ListDesc,
                PrepareSort::SizeAsc,
                PrepareSort::SizeDesc,
                PrepareSort::ExtAsc,
                PrepareSort::ExtDesc,
            ]
        );
        assert_eq!(PrepareSort::ExtAsc.title(), "后缀名升序");
        assert_eq!(PrepareSort::ExtDesc.title(), "后缀名降序");
        // 排序只是会话内状态（不写 Settings），默认值保持「列表升序」。
        assert_eq!(PrepareSort::default(), PrepareSort::ListAsc);
    }

    /// 3FUI 单元格内边距：表头与数据行都经过 `table_cell`，左内边距统一为 10px（文字不贴边）。
    /// （3FUI `1200×700` 截图实测：路径/大写后缀/大小列表头文字距列左缘 10px；产品对齐不改。）
    #[test]
    fn table_cell_padding_is_uniform_for_header_and_rows() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        let files = vec![
            prepared("/videos/样例 A.mp4"),
            prepared("/videos/样例 B.mkv"),
        ];
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(960.0, 480.0),
            )),
            ..Default::default()
        };
        let mut paddings: Vec<f32> = Vec::new();
        // 前几帧 egui_extras 会做尺寸测量（sizing pass）；取稳定后一帧的结果。
        for _ in 0..3 {
            cell_padding_probe::reset();
            let mut output = ctx.run_ui(input.clone(), |ui| {
                let _ = prepare_table(ui, &theme, &files, None, 240.0, 0.0);
            });
            // 测试不渲染到屏幕：丢弃纹理增量，避免 egui 报「TexturesDelta 未应用」。
            output.textures_delta.clear();
            paddings = cell_padding_probe::take();
        }
        assert_eq!(
            paddings.len(),
            12,
            "应覆盖表头 4 列 + 2 行 × 4 列单元格：{paddings:?}"
        );
        // 期望值必须是字面量：不能引用 `TABLE_CELL_PADDING_X`，否则 token 被改成 0 时断言
        // 仍然成立（自指断言）。保留 ±0.5 容差用于吸收像素取整。
        for padding in &paddings {
            assert!(
                (padding - 10.0).abs() < 0.5,
                "表头与数据行的左内边距应为 10px（±0.5），实际：{paddings:?}"
            );
        }
    }

    /// 表头内拖分隔线：相邻列一增一减、其余列与总宽不变；释放后「大小」列仍贴
    /// TableBuilder 实际内容右缘（外框右缘扣除真实纵向滚动条预留），不覆盖滚动槽。
    #[test]
    fn prepare_header_drag_resizes_columns_and_last_column_ends_at_right_boundary() {
        let mut harness = RenderHarness::new(test_prepared_files(4));
        let reserve = harness
            .ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let content_right = 1184.0 - reserve;
        let base = harness.warm(4);
        let before: Vec<egui::Rect> = (0..4).map(|col| cell_at(&base, 0, col).cell_rect).collect();
        assert!(
            (before[3].right() - content_right).abs() <= 1.0,
            "「大小」列右缘 {:.2} 应贴实际内容右边界 {content_right:.2}（界面右缘 1184 扣滚动条预留 {reserve:.2}），不得覆盖滚动槽（before={before:?}）",
            before[3].right()
        );

        let header_height = harness.state.theme.table_header_height;
        let boundary_x = before[0].right();
        let y = before[0].top() - header_height * 0.5;
        let start = egui::pos2(boundary_x, y);
        let target = egui::pos2(boundary_x + 32.0, y);
        let _ = harness.frame(vec![egui::Event::PointerMoved(start)]);
        let _ = harness.frame(vec![primary_button_event(start, true)]);
        let _ = harness.frame(vec![egui::Event::PointerMoved(target)]);
        let _ = harness.frame(vec![primary_button_event(target, false)]);
        let after = harness.warm(2);
        let widths: Vec<f32> = (0..4)
            .map(|col| cell_at(&after, 0, col).cell_rect.width())
            .collect();
        assert!(
            (widths[0] - (before[0].width() + 32.0)).abs() <= 1.0,
            "表头拖动 32px 后文件名列应 {:.2}，实际 {:.2}（列宽={widths:?}）",
            before[0].width() + 32.0,
            widths[0]
        );
        assert!(
            (widths[1] - (before[1].width() - 32.0)).abs() <= 1.0,
            "相邻路径列应吸收 -32px：期望 {:.2}，实际 {:.2}",
            before[1].width() - 32.0,
            widths[1]
        );
        assert!(
            (widths[2] - before[2].width()).abs() <= 0.5
                && (widths[3] - before[3].width()).abs() <= 0.5,
            "后缀/大小列不参与该边界拖动：{widths:?}"
        );
        let right_after: f32 = (0..4)
            .map(|col| cell_at(&after, 0, col).cell_rect.width())
            .sum();
        let right_after = before[0].left() + right_after;
        assert!(
            (right_after - content_right).abs() <= 1.0,
            "拖动后末列右缘 {right_after:.2} 仍应贴实际内容右边界 {content_right:.2}"
        );
    }

    /// 用户第 1 项：准备页表头拖动仅在释放时落盘到 `ui-layout.json` 独立键；
    /// 新 Context + 新状态（模拟重启）恢复用户拖动列宽，窗口宽度变化不写脏布局。
    #[test]
    fn prepare_header_drag_persists_and_restores_column_widths() {
        let files = test_prepared_files(4);
        let root = unique_prepare_test_root();
        let _ = std::fs::remove_dir_all(&root);
        let widths_key = crate::table_layout::table_widths_layout_key(PREPARE_TABLE_WIDTHS_KEY);
        let mut first = RenderHarness::with_root(files.clone(), root.clone());
        let base = first.warm(4);
        let before: Vec<egui::Rect> = (0..4).map(|col| cell_at(&base, 0, col).cell_rect).collect();
        let header_height = first.state.theme.table_header_height;
        let boundary_x = before[0].right();
        let y = before[0].top() - header_height * 0.5;
        let start = egui::pos2(boundary_x, y);
        let target = egui::pos2(boundary_x + 32.0, y);
        let _ = first.frame(vec![egui::Event::PointerMoved(start)]);
        let _ = first.frame(vec![primary_button_event(start, true)]);
        let _ = first.frame(vec![egui::Event::PointerMoved(target)]);
        // 仍按住指针：拖宽应立即反映到表头，但不得提前写盘。
        let during = first.warm(1);
        let during_width = cell_at(&during, 0, 0).cell_rect.width();
        assert!(
            (during_width - (before[0].width() + 32.0)).abs() <= 1.0,
            "拖动中文件名列应已增宽 32px：{during_width:.2} vs {:.2}",
            before[0].width() + 32.0
        );
        let key_in_file = |root: &Path| {
            crate::ui_layout::load_raw(root).and_then(|map| map.get(&widths_key).cloned())
        };
        assert!(
            key_in_file(&root).is_none(),
            "指针未释放时不得写入准备页列宽键"
        );
        let _ = first.frame(vec![primary_button_event(target, false)]);
        let saved_widths = first.warm(2);
        let saved: Vec<f32> = (0..4)
            .map(|col| cell_at(&saved_widths, 0, col).cell_rect.width())
            .collect();
        let stored = key_in_file(&root).expect("释放后应写入准备页列宽键");
        let array = stored.as_array().expect("列宽应为 JSON 数组");
        let parsed: Vec<f32> = array
            .iter()
            .map(|value| value.as_f64().expect("列宽应为数值") as f32)
            .collect();
        assert_eq!(parsed.len(), 4, "准备页 4 列输入，不得套用队列 8 列约束");
        for (index, (actual, expected)) in parsed.iter().zip(saved.iter()).enumerate() {
            assert!(
                (actual - expected).abs() <= 0.5,
                "落盘第 {index} 列宽 {actual:.2} 应等于提交宽 {expected:.2}"
            );
        }

        // 后续稳定帧（含自适应重排）不得改写已保存列宽。
        let settled = first.warm(2);
        assert_eq!(key_in_file(&root).as_ref(), Some(&stored));
        assert!(settled.cells.len() >= 4);

        // 新 Context / 新页面状态模拟重启：只从布局文件恢复。
        let mut restarted = RenderHarness::with_root(files, root.clone());
        let resumed = restarted.warm(4);
        let restored: Vec<f32> = (0..4)
            .map(|col| cell_at(&resumed, 0, col).cell_rect.width())
            .collect();
        for (index, (actual, expected)) in restored.iter().zip(saved.iter()).enumerate() {
            assert!(
                (actual - expected).abs() <= 1.5,
                "重启后第 {index} 列宽 {actual:.2} 应恢复为已保存 {expected:.2}（restored={restored:?}, saved={saved:?}）"
            );
        }
        let last = cell_at(&resumed, 0, 3).cell_rect;
        assert!((last.right() - cell_at(&saved_widths, 0, 3).cell_rect.right()).abs() <= 1.5);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 长列表真实溢出（出现纵向滚动条）时，末列右缘不得越过表体 inner_rect 进入滚动条
    /// 占位区；点击最后一列右缘仍应选中该行，不被滚动条截击。
    #[test]
    fn prepare_long_list_last_column_does_not_overlap_scrollbar_and_edge_click_selects() {
        let mut harness = RenderHarness::new(test_prepared_files(40));
        // 等纵向滚动条显示动画（show_bars_factor）走到 1，inner_rect 收缩到真实滚动槽宽。
        let base = harness.warm(30);
        let reserve = harness
            .ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let content_right = 1184.0 - reserve;
        let viewport = base.viewport.expect("应记录表体 inner_rect");
        let max_visible_row = base
            .cells
            .iter()
            .map(|cell| cell.row)
            .max()
            .expect("长列表应渲染可见行");
        assert!(
            max_visible_row < 39,
            "40 个文件在 720 高窗口内应真实溢出并显示纵向滚动条（当前最大可见行 {max_visible_row}）"
        );
        assert!(
            (viewport.right() - content_right).abs() <= 1.0,
            "表体 inner_rect 右缘 {:.2} 应等于实际内容右边界 {content_right:.2}（预留 {reserve:.2}）",
            viewport.right()
        );
        let last_cell = cell_at(&base, 1, 3);
        assert!(
            last_cell.cell_rect.right() <= viewport.right() + 0.5,
            "长列表有滚动条时「大小」列右缘 {:.2} 不得越过表体内容右缘 {:.2} 或覆盖滚动条（reserve={reserve:.2}）",
            last_cell.cell_rect.right(),
            viewport.right()
        );
        let pos = egui::pos2(
            last_cell.cell_rect.right() - 2.0,
            last_cell.cell_rect.center().y,
        );
        let release = harness.click_at(pos);
        assert_eq!(
            release.outcome.clicked,
            Some(1),
            "长列表有滚动条时点击最后一列右缘 {pos:?} 应选中第 1 行：{:?}",
            release.outcome
        );
        assert_eq!(harness.state.prepared_selected, Some(1));
        assert!(row_at(&release, 1).clicked);
    }

    /// 3FUI 1200×700 准备页结构：工具条按钮顺序/宽度/间距、表格 10px 左侧内边距、
    /// 列分配基准（160/弹性路径/101/73，末列贴右边界、无 30px 滚动槽预留），底部提示逐字一致。
    /// 页面内不再有任何「粘贴路径 / 手动输入路径 / 按路径添加」属主控件。
    #[test]
    fn prepare_page_matches_3fui_structure_and_copy() {
        assert_eq!(
            [
                BTN_ADD_TO_QUEUE_WIDTH,
                BTN_ADD_FILES_WIDTH,
                BTN_ADD_DIR_WIDTH,
                BTN_REMOVE_SELECTED_WIDTH,
                BTN_REMOVE_ALL_WIDTH,
            ],
            [130.0, 100.0, 170.0, 100.0, 100.0]
        );
        assert_eq!(TOOLBAR_GAP, 10.0);
        assert_eq!(TOOLBAR_BUTTON_HEIGHT, 30.0);
        assert_eq!(TOOLBAR_HEIGHT, 40.0);
        assert_eq!(TABLE_SIDE_PADDING, 10.0);
        assert_eq!(HINT_AREA_HEIGHT, 30.0);
        assert_eq!(TABLE_CELL_PADDING_X, 10);
        assert_eq!(TABLE_CELL_PADDING_RIGHT, 5);
        // 可见跨度：文件名 168（10 侧内边距 + 160 列 − 2 分隔线）、
        // 大写后缀 101−2=99、大小 73−2=71；路径列 remainder。
        assert_eq!(COL_NAME_WIDTH + 10.0 - 2.0, 168.0);
        assert_eq!(COL_EXT_WIDTH - 2.0, 99.0);
        assert_eq!(COL_SIZE_WIDTH - 2.0, 71.0);
        assert_eq!(
            PREPARE_HINT,
            "可以直接把文件拖进编码队列来开始，如果文件很多或者有其他需求再用这个页面"
        );
        assert_eq!(TABLE_TITLES, ["文件名", "路径", "大写后缀", "大小"]);
    }

    #[test]
    fn label_clicks_on_each_column_select_row_and_keep_keyboard_focus() {
        for col in 0..4 {
            let mut harness = RenderHarness::new(test_prepared_files(6));
            let base = harness.warm(4);
            let pos = assert_label_center_target(&base, 1, col);

            let release = harness.click_at(pos);
            assert_eq!(
                release.outcome.clicked,
                Some(1),
                "点击第 {col} 列文字中心应选中第 1 行：{:?}",
                release.outcome
            );
            assert_eq!(release.outcome.double_clicked, None);
            assert_eq!(
                harness.state.prepared_selected,
                Some(1),
                "第 {col} 列文字单击后 prepared_selected 应更新"
            );
            let probe = row_at(&release, 1);
            assert!(probe.clicked, "第 {col} 列文字单击应命中行响应");
            assert!(!probe.double_clicked);
            assert_eq!(
                harness.ctx.memory(|memory| memory.focused()),
                Some(probe.response_id),
                "第 {col} 列文字单击后焦点应落到行响应"
            );

            let moved = harness.frame(vec![arrow_down_event()]);
            assert_eq!(
                moved.outcome.keyboard_move,
                Some(2),
                "第 {col} 列文字单击后 ↓ 应移到下一行"
            );
            assert_eq!(moved.outcome.clicked, None);
            assert_eq!(harness.state.prepared_selected, Some(2));
        }
    }

    #[test]
    fn label_double_clicks_on_each_column_activate_row() {
        for col in 0..4 {
            let mut harness = RenderHarness::new(test_prepared_files(4));
            let base = harness.warm(4);
            let pos = assert_label_center_target(&base, 1, col);

            let release = harness.double_click_at(pos);
            assert_eq!(
                release.outcome.double_clicked,
                Some(1),
                "双击第 {col} 列文字中心应激活第 1 行：{:?}",
                release.outcome
            );
            assert_eq!(
                release.outcome.clicked, None,
                "双击应走 double_clicked 分支"
            );
            assert_eq!(harness.state.prepared_selected, Some(1));
            let probe = row_at(&release, 1);
            assert!(probe.double_clicked);
        }
    }

    #[test]
    fn blank_cell_clicks_on_each_column_and_side_remain_selection_control() {
        for col in 0..4 {
            for (side, on_right) in [("左内边距", false), ("右内边距", true)] {
                let mut harness = RenderHarness::new(test_prepared_files(4));
                let base = harness.warm(4);
                let cell = cell_at(&base, 1, col);
                let x = if on_right {
                    cell.cell_rect.right() - 2.0
                } else {
                    cell.cell_rect.left() + 2.0
                };
                let pos = egui::pos2(x, cell.cell_rect.center().y);
                assert!(
                    !cell.label_rect.contains(pos),
                    "第 {col} 列{side}对照点应落在 Label 外：{cell:?}"
                );

                let release = harness.click_at(pos);
                assert_eq!(
                    release.outcome.clicked,
                    Some(1),
                    "第 {col} 列{side}留白应作为选中对照"
                );
                assert_eq!(release.outcome.double_clicked, None);
                assert_eq!(harness.state.prepared_selected, Some(1));
                assert!(row_at(&release, 1).clicked);
            }
        }
    }

    #[test]
    fn row_boundaries_and_exact_shared_edge_select_expected_row() {
        for (case_name, anchor_row, edge, offset, expected) in [
            ("行 1 上边界内侧", 1usize, 0u8, 0.25f32, 1usize),
            ("行 1 下边界内侧", 1, 1, -0.25, 1),
            ("行 1 下边界外侧 0.25px", 1, 1, 0.25, 2),
            ("行 1/2 精确共享边", 2, 0, 0.0, 2),
        ] {
            let mut harness = TableHarness::new(test_prepared_files(12), 240.0);
            let base = harness.warm(4);
            let union = row_bounds(&base, 1);
            let response = row_at(&base, 1);
            assert!(
                (union.top() - response.rect.top()).abs() < 0.51
                    && (union.bottom() - response.rect.bottom()).abs() < 0.51,
                "行响应纵向范围应与四列一致：union={union:?} response={:?}",
                response.rect
            );

            let bounds = row_bounds(&base, anchor_row);
            let y = if edge == 0 {
                bounds.top() + offset
            } else {
                bounds.bottom() + offset
            };
            let cell = cell_at(&base, 1, 0);
            let pos = egui::pos2(cell.cell_rect.left() + 2.0, y);
            assert!(!cell.label_rect.contains(pos));

            let release = harness.click_at(pos);
            assert_eq!(
                release.outcome.clicked,
                Some(expected),
                "{case_name} 应选中第 {expected} 行：{:?}",
                release.outcome
            );
            assert_eq!(release.outcome.double_clicked, None);
            assert!(row_at(&release, expected).clicked);
        }
    }

    #[test]
    fn label_clicks_select_visible_rows_after_scrolling() {
        let mut harness = TableHarness::new(test_prepared_files(40), 240.0);
        let base = harness.warm(4);
        let viewport = base.viewport.expect("应记录表体视口");
        let first_before = base.cells.iter().map(|cell| cell.row).min().unwrap();
        assert_eq!(first_before, 0);
        let row_height = cell_at(&base, 1, 0).cell_rect.height();
        assert!(row_height > 1.0);

        let _ = harness.frame(vec![
            egui::Event::PointerMoved(viewport.center()),
            wheel_down_event(-row_height * 5.0),
        ]);
        let mut previous = None;
        let mut settled = None;
        for _ in 0..120 {
            let snapshot = harness.frame(vec![egui::Event::PointerMoved(viewport.center())]);
            let signature = layout_signature(&snapshot);
            let first_row = snapshot
                .cells
                .iter()
                .map(|cell| cell.row)
                .min()
                .unwrap_or(usize::MAX);
            if first_row > 0 && previous.as_ref() == Some(&signature) {
                settled = Some(snapshot);
                break;
            }
            previous = Some(signature);
        }
        let settled = settled.expect("滚轮后表体应在新位置稳定");
        let first_after = settled.cells.iter().map(|cell| cell.row).min().unwrap();
        assert!(first_after > 0, "滚轮后首条可见行应下移");
        let viewport = settled.viewport.expect("稳定帧应记录表体视口");
        let mut full_rows: Vec<usize> = settled
            .cells
            .iter()
            .filter(|cell| cell.col == 0)
            .filter_map(|cell| {
                let bounds = row_bounds(&settled, cell.row);
                (bounds.top() >= viewport.top() + 1.0 && bounds.bottom() <= viewport.bottom() - 1.0)
                    .then_some(cell.row)
            })
            .collect();
        full_rows.sort_unstable();
        full_rows.dedup();
        let target = *full_rows
            .get(full_rows.len() / 2)
            .expect("滚动后应有完整可见行");
        assert!(target > first_before);

        for col in 0..4 {
            let pos = assert_label_center_target(&settled, target, col);
            let release = harness.click_at(pos);
            assert_eq!(
                release.outcome.clicked,
                Some(target),
                "滚动后点击第 {col} 列文字中心应选中当前可见第 {target} 行：{:?}",
                release.outcome
            );
            assert_eq!(release.outcome.double_clicked, None);
            assert!(row_at(&release, target).clicked);
            for _ in 0..20 {
                let _ = harness.frame(vec![egui::Event::PointerMoved(pos)]);
            }
        }

        let blank_cell = cell_at(&settled, target, 0);
        let blank = egui::pos2(
            blank_cell.cell_rect.left() + 2.0,
            blank_cell.cell_rect.center().y,
        );
        assert!(!blank_cell.label_rect.contains(blank));
        let release = harness.click_at(blank);
        assert_eq!(release.outcome.clicked, Some(target));
        assert_eq!(release.outcome.double_clicked, None);
    }

    #[test]
    fn prepare_row_highlight_uses_inset_rounded_card_and_first_column_padding_both_themes() {
        fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f64 {
            fn luminance(color: egui::Color32) -> f64 {
                fn channel(value: u8) -> f64 {
                    let value = f64::from(value) / 255.0;
                    if value <= 0.040_45 {
                        value / 12.92
                    } else {
                        ((value + 0.055) / 1.055).powf(2.4)
                    }
                }
                0.2126 * channel(color.r())
                    + 0.7152 * channel(color.g())
                    + 0.0722 * channel(color.b())
            }
            let (lighter, darker) = {
                let (a, b) = (luminance(a), luminance(b));
                if a >= b { (a, b) } else { (b, a) }
            };
            (lighter + 0.05) / (darker + 0.05)
        }

        fn collect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
            fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
                match shape {
                    egui::Shape::Rect(rect) => out.push(rect.clone()),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        }
        fn text_origins(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
                match shape {
                    egui::Shape::Text(text) => {
                        out.push((text.galley.text().to_owned(), text.pos));
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        }

        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let ctx = egui::Context::default();
            let mut applied = theme;
            applied.animations = false;
            applied.apply(&ctx, 1.0);
            let files = test_prepared_files(3);
            let reserve = ctx
                .style_of(if tag == "dark" {
                    egui::Theme::Dark
                } else {
                    egui::Theme::Light
                })
                .spacing
                .scroll
                .allocated_width();
            let frame = |selected: Option<usize>, events: Vec<egui::Event>| {
                let input = raw_input_at(0.0, events);
                table_interaction_probe::reset();
                let mut output = ctx.run_ui(input, |ui| {
                    ui.set_min_width(720.0);
                    ui.set_max_width(720.0);
                    egui::Frame::NONE
                        .fill(theme.list_surface)
                        .corner_radius(theme.corner_lg())
                        .show(ui, |ui| {
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: TABLE_SIDE_PADDING as i8,
                                    right: 0,
                                    top: 0,
                                    bottom: 0,
                                })
                                .show(ui, |ui| {
                                    ui.set_height(250.0);
                                    let _ = prepare_table(
                                        ui,
                                        &theme,
                                        &files,
                                        selected,
                                        250.0,
                                        TABLE_SIDE_PADDING,
                                    );
                                });
                        });
                });
                let shapes = collect_shapes(&output);
                let texts = text_origins(&output);
                output.textures_delta.clear();
                (shapes, texts, table_interaction_probe::take())
            };
            for _ in 0..3 {
                let _ = frame(Some(0), Vec::new());
            }
            let (shapes, texts, snapshot) = frame(Some(0), Vec::new());
            let shell_shape = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.list_surface
                        && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                        && (shape.rect.width() - 720.0).abs() <= 1.5
                        && shape.rect.width() > 100.0
                })
                .expect("应绘制 720 宽圆角列表壳");
            let shell = shell_shape.rect;
            let selected_cards: Vec<_> = shapes
                .iter()
                .filter(|shape| {
                    shape.fill == theme.list_surface_row_selected
                        && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                        && shape.rect.width() > 200.0
                        && shape.rect.height() > 20.0
                })
                .map(|shape| shape.rect)
                .collect();
            assert_eq!(
                selected_cards.len(),
                1,
                "{tag}: 准备页选中行应只有一张圆角高亮卡"
            );
            let card = selected_cards[0];
            let selected_shape = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.list_surface_row_selected
                        && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                        && shape.rect.width() > 200.0
                        && shape.rect.height() > 20.0
                })
                .expect("应找到选中卡 Shape");
            assert_ne!(
                selected_shape.fill, shell_shape.fill,
                "{tag}: 真实选中卡 Shape 不得与表壳同色"
            );
            assert!(
                contrast_ratio(selected_shape.fill, shell_shape.fill) >= 1.44,
                "{tag}: 准备页选中卡与表壳对比不足"
            );
            assert!(
                contrast_ratio(theme.table_row_text, selected_shape.fill) >= 4.5,
                "{tag}: 准备页选中卡正文对比度低于 AA 4.5"
            );
            assert_eq!(
                theme.table_row_radius, 12,
                "{tag}: 高亮圆角应与队列一致为 12"
            );
            assert!(
                card.left() - shell.left() >= 9.0
                    && shell.right() - card.right() >= reserve - 0.75
                    && card.width() < shell.width() - 2.0,
                "{tag}: 高亮卡应相对列表壳左右内缩（左/右 gutter 10）：card={card:?} shell={shell:?} reserve={reserve}"
            );
            let header = texts
                .iter()
                .find(|(text, _)| text == "文件名")
                .map(|(_, pos)| *pos)
                .expect("应绘制文件名表头");
            let first_body = texts
                .iter()
                .find(|(text, _)| text == "片段 00.mp4")
                .map(|(_, pos)| *pos)
                .expect("应绘制首行文件名");
            assert!(
                first_body.x - shell.left() >= 18.0,
                "{tag}: 首列文字相对列表壳至少 18px 左内边距：text={first_body:?} shell={shell:?}"
            );
            assert!(
                first_body.x - card.left() >= 8.0,
                "{tag}: 首列文字必须在高亮卡内保留左内边距：text={first_body:?} card={card:?}"
            );
            assert!(
                (first_body.x - header.x).abs() <= 1.0,
                "{tag}: 表头与首行文字左缘应对齐：header={header:?} body={first_body:?}"
            );
            let row1 = row_bounds(&snapshot, 1);
            let hover_pos = row1.center();
            let _ = frame(Some(0), vec![egui::Event::PointerMoved(hover_pos)]);
            let (shapes, _, _) = frame(Some(0), Vec::new());
            let hover_cards: Vec<_> = shapes
                .iter()
                .filter(|shape| {
                    shape.fill == theme.list_surface_row_hover
                        && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                        && shape.rect.width() > 200.0
                        && shape.rect.height() > 20.0
                })
                .map(|shape| shape.rect)
                .collect();
            assert_eq!(
                hover_cards.len(),
                1,
                "{tag}: 准备页未选中悬停行应有一张圆角高亮卡"
            );
            assert!(
                contrast_ratio(theme.list_surface_row_hover, theme.list_surface) >= 1.13
                    && contrast_ratio(
                        theme.list_surface_row_selected,
                        theme.list_surface_row_hover
                    ) >= 1.19,
                "{tag}: 准备页悬停/选中/表壳对比不足"
            );
            assert!(
                hover_cards[0].left() - shell.left() >= 9.0
                    && shell.right() - hover_cards[0].right() >= reserve - 0.75,
                "{tag}: 悬停卡应与选中卡同样相对列表壳内缩：hover={:?} shell={shell:?} reserve={reserve}",
                hover_cards[0]
            );
        }
    }

    #[test]
    fn prepare_blank_body_click_clears_selection_only_inside_item_area() {
        let mut harness = RenderHarness::new(test_prepared_files(2));
        let base = harness.warm(4);
        let viewport = base.viewport.expect("应记录表体 viewport");
        let last_row = row_bounds(&base, 1);
        let reserve = harness
            .ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        assert!(
            viewport.bottom() > last_row.bottom() + 30.0,
            "表体末行下方应有真实空白区：viewport={viewport:?} last={last_row:?}"
        );
        let blank = egui::pos2(viewport.center().x, last_row.bottom() + 12.0);
        assert!(viewport.contains(blank));

        // 1) 先有选中 → 表体空白左键点击 → 清空。
        harness.state.prepared_selected = Some(0);
        let _ = harness.click_at(blank);
        assert_eq!(
            harness.state.prepared_selected, None,
            "点击准备页表体项目区空白应清除已选文件"
        );

        // 2) 点击表头空白：保留选中。
        harness.state.prepared_selected = Some(0);
        let header = egui::pos2(
            blank.x,
            row_bounds(&base, 0).top() - harness.state.theme.table_header_height * 0.5,
        );
        let _ = harness.click_at(header);
        assert_eq!(
            harness.state.prepared_selected,
            Some(0),
            "点击准备页表头不得清除选中"
        );

        // 3) 点击滚动槽保留区：不清选。
        harness.state.prepared_selected = Some(0);
        let content_right = cell_at(&base, 0, 3).cell_rect.right();
        let scrollbar = egui::pos2(content_right + reserve * 0.5, blank.y);
        let _ = harness.click_at(scrollbar);
        assert_eq!(
            harness.state.prepared_selected,
            Some(0),
            "点击准备页滚动槽不得清除选中"
        );

        // 4) 表外区域（表格下方提示区）不清选。
        harness.state.prepared_selected = Some(0);
        let outside = egui::pos2(blank.x, (viewport.bottom() + 10.0).min(714.0));
        assert!(!viewport.contains(outside));
        let _ = harness.click_at(outside);
        assert_eq!(
            harness.state.prepared_selected,
            Some(0),
            "点击准备页表格之外不得清除选中"
        );

        // 5) 行点击仍然切换选中该行（行点击优先）。
        let target = row_bounds(&base, 1).center();
        let release = harness.click_at(target);
        assert_eq!(
            release.outcome.clicked,
            Some(1),
            "点击准备页第 1 行应仍报告行点击：{:?}",
            release.outcome
        );
        assert!(
            !release.outcome.background_clicked,
            "行点击同帧不得触发背景清选"
        );
        assert_eq!(harness.state.prepared_selected, Some(1));
    }

    #[test]
    fn prepare_side_gutter_between_highlight_card_and_shell_edge_clears_selection() {
        let mut harness = RenderHarness::new(test_prepared_files(2));
        let base = harness.warm(4);
        let first_cell = cell_at(&base, 0, 0);
        let card_left = first_cell.cell_rect.left();
        let shell_left = card_left - TABLE_SIDE_PADDING;
        let side_gutter = egui::pos2(
            shell_left + TABLE_SIDE_PADDING * 0.5,
            first_cell.cell_rect.center().y,
        );
        assert!(
            side_gutter.x > shell_left && side_gutter.x < card_left,
            "对照点应落在列表壳左缘与高亮卡左缘之间：side={side_gutter:?} shell_left={shell_left} card_left={card_left}"
        );
        assert!(
            !first_cell.label_rect.contains(side_gutter),
            "侧边空白对照点不得落在行内 Label 上：label={:?}",
            first_cell.label_rect
        );

        // 1) 高亮卡与列表壳左缘之间的窄侧条：属于表体空白，左键单击清选。
        harness.state.prepared_selected = Some(0);
        let _ = harness.click_at(side_gutter);
        assert_eq!(
            harness.state.prepared_selected, None,
            "点击准备页高亮卡与列表壳左缘之间的侧边空白应清除选中"
        );

        // 2) 同列的表头侧边空白：不清选。
        harness.state.prepared_selected = Some(0);
        let header_side = egui::pos2(
            side_gutter.x,
            row_bounds(&base, 0).top() - harness.state.theme.table_header_height * 0.5,
        );
        let _ = harness.click_at(header_side);
        assert_eq!(
            harness.state.prepared_selected,
            Some(0),
            "点击准备页表头侧边不得清除选中"
        );

        // 3) 侧边空白处拖动不得当作点击清选。
        harness.state.prepared_selected = Some(0);
        let drag_end = side_gutter + egui::vec2(24.0, 0.0);
        let _ = harness.frame(vec![egui::Event::PointerMoved(side_gutter)]);
        let _ = harness.frame(vec![primary_button_event(side_gutter, true)]);
        let _ = harness.frame(vec![egui::Event::PointerMoved(drag_end)]);
        let _ = harness.frame(vec![primary_button_event(drag_end, false)]);
        assert_eq!(
            harness.state.prepared_selected,
            Some(0),
            "在准备页侧边空白拖动不得触发清选"
        );

        // 4) 行内容点击仍报告行点击并优先。
        let release = harness.click_at(row_bounds(&base, 1).center());
        assert_eq!(
            release.outcome.clicked,
            Some(1),
            "行点击必须保留并优先于空白清选：{:?}",
            release.outcome
        );
        assert!(
            !release.outcome.background_clicked,
            "行点击同帧不得触发背景清选"
        );
        assert_eq!(harness.state.prepared_selected, Some(1));
    }

    /// 已保存且无修改的预设用预设名入队；未保存（`preset_modified`）或新建
    /// （无选中名称）用当前面板的 `preset_json` 入队，绝不写预设。
    #[test]
    fn prepare_enqueue_uses_preset_name_or_unsaved_preset_json() {
        use crate::events::{QueueBatchAddOutcome, QueueBatchOrigin};

        let preset = PresetV6 {
            output_container: "mkv".to_owned(),
            video_encoder_codec: "libsvtav1".to_owned(),
            ..PresetV6::default()
        };

        // 1) 已保存预设 + 无修改 → 预设名。
        let bridge = BatchTestBridge::new();
        let mut state = batch_state_with_files(vec![prepared("/videos/输入.mp4")]);
        state.preset = preset.clone();
        state.selected_preset_name = Some("我的预设".to_owned());
        state.preset_modified = false;
        let request_id =
            enqueue_prepared_paths(&mut state, &bridge, vec!["/videos/输入.mp4".to_owned()])
                .expect("已保存预设应可入队");
        assert_ne!(request_id, 0, "UI 必须提供请求编号用于匹配结果");
        let request = bridge.requests().remove(0);
        assert_eq!(request.preset_name.as_deref(), Some("我的预设"));
        assert_eq!(request.origin, QueueBatchOrigin::Prepare);
        assert!(request.check_missing);
        assert!(
            request.allow_auto_start,
            "准备页入队应允许自动开始（由全局 queue.auto_start 开关决定是否真正自动开始）"
        );
        let parsed: PresetV6 =
            serde_json::from_str(&request.preset_json).expect("预设 JSON 可解析");
        assert_eq!(parsed, state.preset);
        let completion = state.complete_batch_add(
            request_id,
            QueueBatchOrigin::Prepare,
            QueueBatchAddOutcome::Added { count: 1 },
        );
        assert!(matches!(
            completion,
            crate::state::BatchAddCompletion::Notice(_)
        ));

        // 2) 有未保存修改 → 只用 preset_json（即使有已保存名称）。
        let bridge = BatchTestBridge::new();
        let mut state = batch_state_with_files(vec![prepared("/videos/输入.mp4")]);
        state.preset = preset.clone();
        state.selected_preset_name = Some("我的预设".to_owned());
        state.preset_modified = true;
        enqueue_prepared_paths(&mut state, &bridge, vec!["/videos/输入.mp4".to_owned()])
            .expect("未保存修改应可入队");
        let request = bridge.requests().remove(0);
        assert_eq!(
            request.preset_name, None,
            "未保存修改不得用旧预设名覆盖当前编辑"
        );
        assert!(request.allow_auto_start);
        let parsed: PresetV6 =
            serde_json::from_str(&request.preset_json).expect("预设 JSON 可解析");
        assert_eq!(parsed, state.preset);
        assert!(state.preset_modified, "入队不得把预设标记为已保存");
        assert_eq!(state.prepared_files.len(), 1, "结果到达前不得清空准备列表");

        // 3) 新建/未命名（无 selected_preset_name、无修改）→ preset_json。
        let bridge = BatchTestBridge::new();
        let mut state = batch_state_with_files(vec![prepared("/videos/输入.mp4")]);
        state.preset = preset;
        state.selected_preset_name = None;
        state.preset_modified = false;
        enqueue_prepared_paths(&mut state, &bridge, vec!["/videos/输入.mp4".to_owned()])
            .expect("新建预设应可入队");
        let request = bridge.requests().remove(0);
        assert_eq!(request.preset_name, None);
        assert!(request.allow_auto_start);
        let parsed: PresetV6 =
            serde_json::from_str(&request.preset_json).expect("预设 JSON 可解析");
        assert_eq!(parsed, state.preset);
    }

    /// 批次失败必须显示每一项失败明细（输入 + 原因），且准备列表保留。
    #[test]
    fn prepare_batch_outcome_shows_failures() {
        use crate::events::{NotificationLevel, QueueBatchAddOutcome, QueueBatchOrigin};

        let outcome = QueueBatchAddOutcome::Failed {
            message:
                "/media/a.mp4：预设无效；/media/b.mp4：路径不在允许的媒体根内：/media/escape.mp4"
                    .to_owned(),
        };
        let bridge = BatchTestBridge::new();
        let mut state = batch_state_with_files(vec![prepared("/media/a.mp4")]);
        let request_id =
            enqueue_prepared_paths(&mut state, &bridge, vec!["/media/a.mp4".to_owned()])
                .expect("入队应进入 pending");
        let completion =
            state.complete_batch_add(request_id, QueueBatchOrigin::Prepare, outcome.clone());
        let tip = match completion {
            crate::state::BatchAddCompletion::Notice(tip) => tip,
            other => panic!("失败批次应产生通知：{other:?}"),
        };
        assert_eq!(tip.level, NotificationLevel::Error);
        assert!(tip.text.contains("/media/a.mp4：预设无效"), "{}", tip.text);
        assert!(
            tip.text
                .contains("/media/b.mp4：路径不在允许的媒体根内：/media/escape.mp4"),
            "{}",
            tip.text
        );
        assert_eq!(state.prepared_files.len(), 1, "失败结果必须保留准备列表");
        assert_eq!(state.page, Page::Prepare);
    }

    /// 流选择器浮窗在准备页之上打开 FilePicker 时，准备页不得抢先
    /// 消费并把文件加入准备列表；准备页自己的请求仍正常显示。
    #[test]
    fn prepare_does_not_consume_stream_selector_file_picker() {
        use crate::state::FilePickerOwner;

        let ctx = egui::Context::default();
        Theme::dark().apply(&ctx, 1.0);
        let mut state = batch_state_with_files(Vec::new());

        state.set_file_picker(
            FilePickerOwner::StreamSelector,
            FilePicker::new(FilePickerMode::OpenFiles, FilePicker::default_start_dir()),
        );
        // 跨页渲染：准备页在本帧先看到共享 file_picker，必须跳过并保留给流选择器。
        render_file_picker(&mut state, &ctx);
        assert!(
            state.has_file_picker(FilePickerOwner::StreamSelector),
            "准备页不得消费流选择器浮窗的 FilePicker"
        );
        assert!(state.file_picker.is_some());
        assert!(
            state.prepared_files.is_empty(),
            "流选择器选择的文件不得进入准备列表"
        );

        // 流选择器消费自己的请求后，准备页自己的选择器仍能登记并显示。
        assert!(
            state
                .take_file_picker(FilePickerOwner::StreamSelector)
                .is_some()
        );
        open_picker_at(
            &mut state,
            FilePickerMode::OpenFiles,
            FilePicker::default_start_dir(),
        );
        assert!(state.has_file_picker(FilePickerOwner::Prepare));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                ..Default::default()
            },
            |ui| render_file_picker(&mut state, ui.ctx()),
        );
        output.textures_delta.clear();
        assert!(
            state.has_file_picker(FilePickerOwner::Prepare),
            "准备页应正常显示自己的 FilePicker"
        );
    }
}
