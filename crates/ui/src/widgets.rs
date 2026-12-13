//! 通用表单控件与数据表格封装（`` §8.1/§8.2/§8.4）。
//!
//! 目标：页面代码只组合这里的高层控件，不重复实现"标签 + 参数名 + 提示 + 输入/下拉/开关"
//! 等样板布局；所有颜色/尺寸走 [`crate::theme`]，控件外观在整站保持一致。
//!
//! 主要入口：
//! - 表单行：[`labeled_row`]、[`text_field`]、[`combo_field`]、[`checkbox_field`]、
//!   [`switch_field`]、[`slider_field`]、[`multiline_field`]；
//! - 表格：[`dyn_table`] / [`dyn_table_with_menu`]（基于 `egui_extras::TableBuilder`）；
//! - 列表：[`editable_list`]；
//! - 中文排版：[`ellipsize`]、[`cjk_layout_job`]、[`wrapped_label`]；
//! - 页面容器：[`page_scroll`]、[`card`]、[`section_title`]、[`page_header`]；
//! - 浮层：[`show_notifications`]（浮动通知）、[`show_confirm_modal`]（暗色确认模态）、
//!   [`floating_tip`]；
//! - 二级窗口：[`secondary_window`]（统一 Frame/标题样式 + 淡入/滑入入场）；
//! - 按钮与标记：[`primary_button`]、[`secondary_button`]、[`danger_button`]、
//!   [`toolbar_button`]、[`chip`]。

use std::collections::VecDeque;

use eframe::egui;
use egui_extras::{Column, TableBuilder, TableRow};

use crate::events::{
    ConfirmDialog, ErrorDialog, ErrorGuide, MessageDialog, NoticeSnoozeChoice, Notification,
};
use crate::state::nav_filter_matches;
use crate::theme::{self, Theme};

/// 表单标签列基准宽度（：label 左 200 / 自适应）。
pub const LABEL_WIDTH: f32 = 200.0;

/// 表单「提示文字 ↔ 控件」水平间距 token（8px，深/浅色一致）。
///
/// 用户反馈「复选框/文本框的提示文字有的紧贴左边、有的有间距」的根因是同一层几处
/// 各自覆盖了水平间距：`labeled_row` 直接吃父级 `Style::spacing.item_spacing.x`
/// （页面把它改成 0.0 时标签就贴住控件），音频/字幕/附加内容页的行内标签用
/// `add_space(4.0)` 或 `add_space(6.0)`，而「控件 → 行尾说明」又用 `add_space(10.0)`。
///
/// 统一规则（本 token 是唯一入口）：
/// - 行标签（含 `--param` 注解）→ 控件；
/// - 控件 → 同一行的常驻短标签/行尾说明；
/// - 复选框方框 → 文字；开关文字 → 轨道。
///
/// 取值依据：3FUI Designer 行内 `JustEmptyControl` 与 egui 全局
/// `item_spacing.x = 8`（`Theme::base` 两套调色板共用几何，故浅色/深色同值）。
/// 只影响水平间距，不改变控件宽度、行高与文案。
pub const FORM_LABEL_GAP: f32 = 8.0;

/// 表单输入框内文字（含水印/提示）左内边距 token（8px）。
///
/// 与 [`FORM_LABEL_GAP`] 同值：3FUI `ModernTextBox` 的内边距与行内间隔一致，
/// 保证「框外提示文字」和「框内水印」看起来是同一档距离。
pub const FORM_TEXT_INSET: i8 = 8;

/// 导航/列表搜索框内文字左内边距（10px，3FUI 侧栏搜索框 token）。
///
/// 不属于表单行，单独命名以免和 [`FORM_TEXT_INSET`] 混用。
pub const SEARCH_TEXT_INSET: i8 = 10;

/// 普通输入框默认宽度。
pub const FIELD_WIDTH: f32 = 220.0;
/// 下拉框默认宽度。
pub const COMBO_WIDTH: f32 = 200.0;
/// 多行文本默认高度（行数）。
pub const MULTILINE_ROWS: usize = 4;
/// 空选项显示文本。
pub const EMPTY_LABEL: &str = "（空）";

/// 取当前主题（由 `Theme::apply` 写入 egui Context）。
#[inline]
fn theme(ui: &egui::Ui) -> Theme {
    theme::current(ui.ctx())
}

/// 等待指示器：主动请求 33ms 后重绘，避免 spinner 无条件每帧重绘（不可见时由 egui 停止）。
pub fn spinner(ui: &mut egui::Ui) -> egui::Response {
    let response = ui.add(egui::Spinner::new());
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(33));
    response
}

/// 颜色线性插值（t=0 → from，t=1 → to）。
fn blend_color(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    egui::Color32::from_rgba_unmultiplied(
        mix(from.r(), to.r()),
        mix(from.g(), to.g()),
        mix(from.b(), to.b()),
        mix(from.a(), to.a()),
    )
}

/// 按主题动画开关做布尔补间；关闭动画时瞬时返回目标值。
fn animated_bool(ui: &egui::Ui, id: egui::Id, target: bool, seconds: f32) -> f32 {
    if theme(ui).animations {
        ui.ctx()
            .animate_bool_with_time(id, target, seconds.max(0.001))
    } else if target {
        1.0
    } else {
        0.0
    }
}

/// 浮层/模态入场进度(0..=1)；关闭动画时直接返回 1。
///
/// 用持久化 `start` 时间而非 `animate_bool`：同一 id 的 `animate_bool` 首次调用直接返回
/// 目标值，无法在“关闭后再次打开”时重播入场。
///
/// 注意：**不能**在连续绘制时重置 start（曾用“距 start >0.8s 重置”，导致模态每帧
/// alpha 归零、弹窗持续闪烁）。这里的取舍是：同一文案的浮层只在**首次出现**时淡入，
/// 关闭后再次打开不再重播；不同文案/任务会生成不同 id，仍会重新淡入。这比闪烁安全。
fn overlay_entrance(ctx: &egui::Context, key: &'static str, signature: &str, duration: f32) -> f32 {
    if !theme::current(ctx).animations {
        return 1.0;
    }
    let now = ctx.input(|input| input.time);
    let start_id =
        egui::Id::unique(("ffmpegfreeui-rs-overlay-entrance", key, signature)).with("start");
    let start = ctx.memory_mut(|memory| {
        if let Some(start) = memory.data.get_persisted::<f64>(start_id) {
            start
        } else {
            memory.data.insert_persisted(start_id, now);
            now
        }
    });
    (((now - start) as f32) / duration.max(0.001)).clamp(0.0, 1.0)
}

/// 输入框视觉（token：input bg/border/focus + placeholder）。
fn apply_input_visuals(ui: &mut egui::Ui, theme: &Theme) {
    let visuals = ui.visuals_mut();
    visuals.extreme_bg_color = theme.input_bg;
    visuals.text_edit_bg_color = Some(theme.input_bg);
    visuals.weak_text_color = Some(theme.placeholder);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, theme.input_border);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, theme.input_border);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, theme.input_border_focus);
}

/// 在输入框作用域内应用 token 视觉。
fn input_scope<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let theme = theme(ui);
    ui.scope(|ui| {
        apply_input_visuals(ui, &theme);
        add(ui)
    })
    .inner
}

/// 下拉弹层项视觉（背景/边框由全局 window_fill/window_stroke 提供）。
///
/// `pub(crate)`：所有直接使用 `egui::ComboBox` 的页面/弹窗都应调用，保证选中项文字
/// 使用 `dropdown_selected_text`（深 #FFFFFF / 浅 #373737）。
pub(crate) fn apply_popup_item_visuals(ui: &mut egui::Ui, theme: &Theme) {
    let visuals = ui.visuals_mut();
    visuals.override_text_color = Some(theme.dropdown_item_text);
    visuals.selection.bg_fill = theme.dropdown_item_selected;
    // egui 0.37 `Style::interact_selectable` 用 `selection.stroke` 作为
    // 选中项文字色；此前设为 NONE 导致打开下拉后当前项文字透明。这里必须给不透明文字色。
    visuals.selection.stroke = egui::Stroke::new(1.0, theme.dropdown_selected_text);
    visuals.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
    visuals.widgets.hovered.weak_bg_fill = theme.dropdown_item_hover;
    visuals.widgets.active.weak_bg_fill = theme.dropdown_item_selected;
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, theme.dropdown_selected_text);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, theme.dropdown_selected_text);
    ui.spacing_mut().interact_size.y = theme.dropdown_item_height;
    ui.spacing_mut().button_padding = egui::vec2(theme.dropdown_padding, 4.0);
}

/// 字段操作结果：响应 + 值是否变化。
#[derive(Debug, Clone)]
pub struct FieldResponse {
    /// 控件响应（可继续 `.on_hover_text` 等）。
    pub response: egui::Response,
    /// 值是否发生变化。
    pub changed: bool,
}

impl FieldResponse {
    /// 值是否变化。
    #[must_use]
    pub fn changed(&self) -> bool {
        self.changed
    }
}

impl std::ops::Deref for FieldResponse {
    type Target = egui::Response;

    fn deref(&self) -> &Self::Target {
        &self.response
    }
}

// ---------------------------------------------------------------------------
// 表单行
// ---------------------------------------------------------------------------

/// 表单行标签：主文本 + 可选参数名注解（如 `-c:v`）+ 可选提示。
#[derive(Debug, Clone)]
pub struct RowLabel<'a> {
    /// 主文本。
    pub text: &'a str,
    /// 参数名/命令行标注（弱化小字，显示在主文本右侧）。
    pub param: Option<&'a str>,
    /// 悬停提示。
    pub tooltip: Option<&'a str>,
}

impl<'a> RowLabel<'a> {
    /// 只带主文本的标签。
    #[must_use]
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            param: None,
            tooltip: None,
        }
    }

    /// 增加参数名注解。
    #[must_use]
    pub fn param(mut self, param: &'a str) -> Self {
        self.param = Some(param);
        self
    }

    /// 增加悬停提示。
    #[must_use]
    pub fn tooltip(mut self, tooltip: &'a str) -> Self {
        self.tooltip = Some(tooltip);
        self
    }
}

impl<'a> From<&'a str> for RowLabel<'a> {
    fn from(text: &'a str) -> Self {
        Self::new(text)
    }
}

/// 行内常驻短标签（3FUI `HCL_*`：没有标签列的「标签 + 控件」紧凑行）。
///
/// 音频/字幕/附加内容等页把这些行写成 `item_spacing.x = 0.0` + 显式间距；此前各自的
/// `add_space(4.0/6.0/10.0)` 让同一列里「标签贴着控件」和「拉开 10px」并存。这里把
/// 间距收敛到 [`FORM_LABEL_GAP`]，页面只调用本函数、不再自己写间距。
///
/// 返回标签响应（可继续 `.on_hover_text`）；调用方所在行仍应保持
/// `item_spacing.x = 0.0`，否则间距会与行内默认间距叠加。
/// 行内常驻短标签（可指定字号/文字色；标签后自动留 [`FORM_LABEL_GAP`]）。
///
/// 返回标签响应（可继续 `.on_hover_text`）；调用方所在行仍应保持
/// `item_spacing.x = 0.0`，否则间距会与行内默认间距叠加。
pub fn inline_label_styled(
    ui: &mut egui::Ui,
    text: impl Into<String>,
    font_size: f32,
    color: egui::Color32,
    tooltip: Option<&str>,
) -> egui::Response {
    let text = text.into();
    let mut response = ui.label(
        egui::RichText::new(text.as_str())
            .size(font_size)
            .color(color),
    );
    if let Some(tooltip) = tooltip {
        response = response.on_hover_text(tooltip);
    }
    ui.add_space(FORM_LABEL_GAP);
    #[cfg(test)]
    form_metrics::record_inline_row(|| text, response.rect.right(), ui.cursor().left());
    response
}

/// 行内常驻短标签（正文字号 + 主文字色）。
pub fn inline_label(
    ui: &mut egui::Ui,
    text: impl Into<String>,
    tooltip: Option<&str>,
) -> egui::Response {
    let theme = theme(ui);
    inline_label_styled(ui, text, theme.font_body, theme.text, tooltip)
}

/// 一行表单：左侧标签（宽度上限 [`LABEL_WIDTH`]、含参数名注解 + tooltip）+ 右侧控件，
/// 行高 [`Theme::row_height`]。
///
/// 标签列右边界 → 控件列左边界的水平间距固定为 [`FORM_LABEL_GAP`]：行内先清零
/// `item_spacing.x` 再显式 `add_space`，因此父级把 `item_spacing.x` 改成 0.0/4.0/10.0
/// （设置页 `settings_row`、滤镜弹窗等）都不会再让标签贴住控件或拉开；标签列与控件列
/// 内部仍沿用调用方原有间距，控件之间的相对位置不变。
pub fn labeled_row<'a>(
    ui: &mut egui::Ui,
    label: impl Into<RowLabel<'a>>,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let label = label.into();
    let theme = theme(ui);
    let row_height = theme.row_height;
    // 调用方的控件间距：标签列（标签↔参数名注解）与控件列内部继续沿用。
    let inner_spacing_x = ui.spacing().item_spacing.x;
    let mut columns: Option<(f32, f32)> = None;
    let mut row_response = ui
        .horizontal(|ui| {
            // 列与列之间的间距只由 token 决定（见 FORM_LABEL_GAP 文档）。
            ui.spacing_mut().item_spacing.x = 0.0;
            let available = ui.available_width();
            let label_width = LABEL_WIDTH.min((available - 140.0).max(80.0));
            let label_column = ui.allocate_ui_with_layout(
                egui::vec2(label_width, row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = inner_spacing_x;
                    ui.add(egui::Label::new(label.text).truncate());
                    if let Some(param) = label.param {
                        ui.add_space(4.0);
                        ui.add(egui::Label::new(
                            egui::RichText::new(param)
                                .size((theme.font_small - 1.0).max(10.0))
                                .monospace()
                                .color(theme.text_weak),
                        ));
                    }
                },
            );
            ui.add_space(FORM_LABEL_GAP);
            let content_width = ui.available_width();
            let control_column = ui.allocate_ui_with_layout(
                egui::vec2(content_width, row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = inner_spacing_x;
                    add_contents(ui);
                },
            );
            columns = Some((
                label_column.response.rect.right(),
                control_column.response.rect.left(),
            ));
        })
        .response;
    if let Some(tooltip) = label.tooltip {
        row_response = row_response.on_hover_text(tooltip);
    }
    #[cfg(test)]
    {
        if let Some((label_right, control_left)) = columns {
            form_metrics::record_row(
                || match label.param {
                    Some(param) => format!("{}（{param}）", label.text),
                    None => label.text.to_owned(),
                },
                label_right,
                control_left,
            );
        }
        crate::layout_probe::record_response(
            crate::layout_probe::KIND_LABELED_ROW,
            || match label.param {
                Some(param) => format!("{}（{param}）", label.text),
                None => label.text.to_owned(),
            },
            &row_response,
            ui,
        );
    }
    row_response
}

/// 单行文本输入（高 30、圆角 6、占位水印）。
pub fn text_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    buffer: &mut String,
    placeholder: &str,
    width: f32,
) -> egui::Response {
    let theme = theme(ui);
    let response = ui
        .push_id(&id_salt, |ui| {
            // 小窗口下不让固定宽度把卡片撑出右边界。
            let width = width.min(ui.available_width()).max(48.0);
            input_scope(ui, |ui| {
                ui.add_sized(
                    egui::vec2(width, theme.control_height),
                    egui::TextEdit::singleline(buffer)
                        .hint_text(placeholder)
                        .margin(egui::Margin::symmetric(FORM_TEXT_INSET, 4))
                        .align(egui::Align2::LEFT_CENTER),
                )
            })
        })
        .inner;
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_TEXT_FIELD,
        || format!("id={id_salt:?} 水印={placeholder}"),
        &response,
        ui,
    );
    response
}

/// 路径输入方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathPickMode {
    /// 选择一个已存在的文件。
    File,
    /// 选择一个保存目标文件（允许新文件名）。
    SaveFile,
    /// 选择一个文件夹。
    Folder,
}

/// 带「选择…」按钮的路径输入框（文件/保存文件/文件夹）。
///
/// 用户既可以直接输入路径，也可以点按钮调用系统文件选择器；返回值在文本变化
/// 或选择器写入路径时 `.changed` 为 true。
pub fn path_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut String,
    placeholder: &str,
    width: f32,
    mode: PathPickMode,
    title: &str,
) -> egui::Response {
    let theme = theme(ui);
    ui.push_id(id_salt, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let width = width.min(ui.available_width()).max(130.0);
            let button_width = 66.0;
            let text_width = (width - button_width - 6.0).max(60.0);
            let text_response = input_scope(ui, |ui| {
                ui.add_sized(
                    egui::vec2(text_width, theme.control_height),
                    egui::TextEdit::singleline(value)
                        .hint_text(placeholder)
                        .margin(egui::Margin::symmetric(FORM_TEXT_INSET, 4))
                        .align(egui::Align2::LEFT_CENTER),
                )
            });
            let button_response = ui
                .add_sized(
                    egui::vec2(button_width, theme.control_height),
                    egui::Button::new("选择…"),
                )
                .on_hover_text("使用系统文件选择器（仍可直接输入路径）");
            let mut changed = text_response.changed();
            if button_response.clicked() {
                let dialog = rfd::FileDialog::new().set_title(title);
                let picked = match mode {
                    PathPickMode::File => dialog.pick_file(),
                    PathPickMode::SaveFile => dialog.save_file(),
                    PathPickMode::Folder => dialog.pick_folder(),
                };
                if let Some(path) = picked {
                    *value = path.to_string_lossy().into_owned();
                    changed = true;
                }
            }
            let mut response = text_response.union(button_response);
            if changed {
                response.mark_changed();
            }
            response
        })
        .inner
    })
    .inner
}

/// 搜索框（导航顶部/列表过滤；高 30、圆角 5、水印）。/// 搜索框（导航顶部/列表过滤；高 30、圆角 5、水印）。
pub fn search_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    buffer: &mut String,
    placeholder: &str,
    width: f32,
) -> egui::Response {
    let theme = theme(ui);
    ui.push_id(id_salt, |ui| {
        input_scope(ui, |ui| {
            ui.add_sized(
                egui::vec2(width, theme.control_height),
                egui::TextEdit::singleline(buffer)
                    .hint_text(placeholder)
                    .margin(egui::Margin::symmetric(SEARCH_TEXT_INSET, 4))
                    .align(egui::Align2::LEFT_CENTER),
            )
        })
    })
    .inner
}

/// 下拉框（选项字符串；空字符串显示为「（空）」）。返回是否变化。
pub fn combo_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    selected: &mut String,
    items: &[&str],
    width: f32,
    tooltip: Option<&str>,
) -> FieldResponse {
    let theme = theme(ui);
    let mut changed = false;
    let response = ui
        .push_id(id_salt, |ui| {
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = theme.control_height;
                let width = width.min(ui.available_width()).max(80.0);
                egui::ComboBox::from_id_salt("field")
                    .width(width)
                    .selected_text(combo_display_text(selected))
                    .show_ui(ui, |ui| {
                        ui.set_min_width(width);
                        apply_popup_item_visuals(ui, &theme);
                        for item in items {
                            let display = if item.is_empty() { EMPTY_LABEL } else { *item };
                            if ui
                                .selectable_value(selected, (*item).to_owned(), display)
                                .changed()
                            {
                                changed = true;
                            }
                        }
                    })
                    .response
            })
            .inner
        })
        .inner;
    let response = match tooltip {
        Some(tooltip) => response.on_hover_text(tooltip),
        None => response,
    };
    FieldResponse { response, changed }
}

/// 可编辑下拉框（对齐 3FUI `LakeUI.ModernComboBox`）：
/// - 文本区域始终可以直接输入自定义值；
/// - 右侧箭头打开候选列表（第一项为空，选择后清空，可继续输入自定义值）；
/// - 选中候选项时写入对应文本，也仍可在文本框中修改。
///
/// 用于「质量参数名 / 比特率 / 采样率 / 位深度 / 声道布局」等 3FUI 可编辑下拉框场景。
pub fn editable_combo(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut String,
    options: &[String],
    width: f32,
    water_text: &str,
) -> FieldResponse {
    let theme = theme(ui);
    let popup_id = ui.make_persistent_id(("editable-combo-popup", &id_salt));
    let mut changed = false;
    let width = width.min(ui.available_width()).max(120.0);
    let arrow_width = 26.0;
    let field_width = (width - arrow_width - 2.0).max(60.0);
    // 统一底色 + 圆角：文本与箭头在同一控件框内（3FUI ModernComboBox 外观）。
    let frame = egui::Frame::NONE
        .fill(theme.input_bg)
        .corner_radius(6)
        .stroke(egui::Stroke::new(1.0, theme.border))
        .inner_margin(egui::Margin::symmetric(1, 1))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.horizontal(|ui| {
                apply_input_visuals(ui, &theme);
                let text = ui.add_sized(
                    egui::vec2(field_width, theme.control_height - 2.0),
                    egui::TextEdit::singleline(value)
                        .frame(egui::Frame::NONE)
                        .hint_text(water_text)
                        .margin(egui::Margin::symmetric(FORM_TEXT_INSET, 4))
                        .align(egui::Align2::LEFT_CENTER),
                );
                let (rect, arrow) = ui.allocate_exact_size(
                    egui::vec2(arrow_width, theme.control_height - 2.0),
                    egui::Sense::click(),
                );
                if ui.is_rect_visible(rect) {
                    let visuals = ui.style().interact(&arrow);
                    if arrow.hovered() {
                        ui.painter().rect_filled(rect, 5.0, theme.hover);
                    }
                    let center = rect.center();
                    let size = egui::vec2(9.0, 5.0);
                    let points = vec![
                        egui::pos2(center.x - size.x / 2.0, center.y - size.y / 2.0),
                        egui::pos2(center.x + size.x / 2.0, center.y - size.y / 2.0),
                        egui::pos2(center.x, center.y + size.y / 2.0),
                    ];
                    ui.painter().add(egui::Shape::convex_polygon(
                        points,
                        visuals.fg_stroke.color,
                        egui::Stroke::NONE,
                    ));
                }
                (text, arrow)
            })
            .inner
        });
    let (text_response, arrow_response) = frame.inner;
    let arrow_response = arrow_response
        .on_hover_text("从候选列表选择（第一项为空，可清空后自行输入）；也可直接在左侧输入");
    let mut chosen: Option<String> = None;
    egui::Popup::menu(&arrow_response)
        .id(popup_id)
        .width(width.max(200.0))
        .show(|ui| {
            ui.set_min_width(width.max(200.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            apply_popup_item_visuals(ui, &theme);
            for option in options {
                let label = if option.is_empty() {
                    "（空）".to_owned()
                } else {
                    option.clone()
                };
                if ui
                    .selectable_label(value.as_str() == option.as_str(), label)
                    .clicked()
                {
                    chosen = Some(option.clone());
                    ui.close();
                }
            }
        });
    if let Some(option) = chosen {
        if *value != option {
            *value = option;
            changed = true;
        }
    } else if text_response.changed() {
        changed = true;
    }
    let response = text_response.union(arrow_response);
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_EDITABLE_COMBO,
        || format!("id={id_salt:?} 水印={water_text}"),
        &response.union(frame.response),
        ui,
    );
    FieldResponse { changed, response }
}

/// 下拉框显示文本（空值显示占位）。
#[must_use]
pub fn combo_display_text(value: &str) -> String {
    if value.trim().is_empty() {
        EMPTY_LABEL.to_owned()
    } else {
        value.to_owned()
    }
}

/// 复选框（带文本）。
pub fn checkbox_field(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    value: &mut bool,
) -> egui::Response {
    param_checkbox(ui, text, value)
}

/// 3FUI ModernCheckBox（16px 框体 / 32px 控件高）：
/// 参数页/弹窗统一使用；token 依据 `ModernCheckBox.vb:537,548`（框 16、圆角 2）。
///
/// 说明：早期实现的 22px 框体在 3FUI 源码中不存在，
/// 本实现按 token 文档结论统一为 16px；控件整体高度取 32，与原 `294×32` Designer 一致。
pub fn param_checkbox(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    value: &mut bool,
) -> egui::Response {
    let theme = theme(ui);
    let enabled = ui.is_enabled();
    let text = text.into();
    #[cfg(test)]
    let probe_text = text.text().to_owned();
    let galley = text.into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        ui.available_width(),
        egui::TextStyle::Body,
    );
    let size = theme.checkbox_size;
    let height = galley.size().y.max(theme.checkbox_control_height).max(size);
    // 方框 → 文字：与行标签 → 控件同一 token（见 FORM_LABEL_GAP）。
    let width = size + FORM_LABEL_GAP + galley.size().x;
    let (rect, mut response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if enabled && response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.center().y - size * 0.5),
        egui::vec2(size, size),
    );
    let check_t = animated_bool(
        ui,
        response.id.with("check"),
        *value,
        theme.animation_button,
    );
    let hover_t = animated_bool(
        ui,
        response.id.with("hover"),
        enabled && response.hovered(),
        theme.animation_hover,
    );
    let base = blend_color(theme.checkbox_bg, theme.checkbox_hover_bg, hover_t);
    let fill = blend_color(base, theme.checkbox_bg_checked, check_t);
    let radius = egui::CornerRadius::same(theme.checkbox_radius);
    ui.painter().rect_filled(box_rect, radius, fill);
    ui.painter().rect_stroke(
        box_rect,
        radius,
        egui::Stroke::new(1.0, theme.checkbox_border),
        egui::StrokeKind::Inside,
    );
    if check_t > 0.0 {
        let stroke = egui::Stroke::new(2.0, theme.checkbox_check.gamma_multiply(check_t));
        ui.painter().line_segment(
            [
                egui::pos2(box_rect.left() + 3.5, box_rect.center().y),
                egui::pos2(box_rect.center().x - 1.0, box_rect.bottom() - 4.0),
            ],
            stroke,
        );
        ui.painter().line_segment(
            [
                egui::pos2(box_rect.center().x - 1.0, box_rect.bottom() - 4.0),
                egui::pos2(box_rect.right() - 3.5, box_rect.top() + 4.0),
            ],
            stroke,
        );
    }
    let text_left = box_rect.right() + FORM_LABEL_GAP;
    ui.painter().galley(
        egui::pos2(text_left, rect.center().y - galley.size().y * 0.5),
        galley,
        if enabled {
            theme.text
        } else {
            theme.text_disabled
        },
    );
    #[cfg(test)]
    form_metrics::record_checkbox(|| probe_text.clone(), box_rect.right(), text_left);
    response
}

/// 开关（自绘胶囊轨道 + 圆形滑块；控件高 35、轨道 50×26、滑块边距 3）。
///
/// 文字 → 轨道间距与行标签 → 控件同一 token（[`FORM_LABEL_GAP`]）。
pub fn switch_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut bool,
    label: &str,
) -> egui::Response {
    let theme = theme(ui);
    ui.push_id(id_salt, |ui| {
        let font = egui::FontId::proportional(theme.font_body);
        let label_text = if label.is_empty() {
            0.0
        } else {
            ui.painter()
                .layout_no_wrap(label.to_owned(), font, theme.text)
                .size()
                .x
        };
        let label_width = if label.is_empty() {
            0.0
        } else {
            label_text + FORM_LABEL_GAP
        };
        let switch_size = egui::vec2(theme.switch_width, (theme.switch_height - 9.0).max(18.0));
        let total_width = label_width + switch_size.x;
        let (rect, mut response) = ui.allocate_exact_size(
            egui::vec2(total_width, theme.switch_height),
            egui::Sense::click(),
        );
        if response.clicked() {
            *value = !*value;
            response.mark_changed();
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if !label.is_empty() {
            ui.painter().text(
                egui::pos2(rect.left(), rect.center().y),
                egui::Align2::LEFT_CENTER,
                label,
                egui::FontId::proportional(theme.font_body),
                theme.text,
            );
        }
        let track = egui::Rect::from_min_size(
            egui::pos2(
                rect.right() - switch_size.x,
                rect.center().y - switch_size.y * 0.5,
            ),
            switch_size,
        );
        let on_t = animated_bool(ui, response.id.with("on"), *value, theme.animation_button);
        let track_fill = blend_color(theme.switch_track_off, theme.switch_track_on, on_t);
        ui.painter().rect_filled(
            track,
            egui::CornerRadius::same((switch_size.y * 0.5) as u8),
            track_fill,
        );
        let thumb_radius = (switch_size.y - theme.switch_thumb_margin * 2.0) * 0.5;
        let knob_off = track.left() + theme.switch_thumb_margin + thumb_radius;
        let knob_on = track.right() - theme.switch_thumb_margin - thumb_radius;
        let knob_x = knob_off + (knob_on - knob_off) * on_t;
        ui.painter().circle_filled(
            egui::pos2(knob_x, track.center().y),
            thumb_radius,
            theme.switch_thumb,
        );
        // 浅色 OFF 态：近白滑块 + 1px #707070 边框，避免滑块/轨道 (#A9C0D5) 糊在一起。
        ui.painter().circle_stroke(
            egui::pos2(knob_x, track.center().y),
            thumb_radius,
            egui::Stroke::new(1.0, theme.checkbox_border),
        );
        #[cfg(test)]
        if !label.is_empty() {
            form_metrics::record_switch(
                || label.to_owned(),
                rect.left() + label_text,
                track.left(),
            );
        }
        response
    })
    .inner
}

/// 滑条 token 视觉（3FUI ExcellentTrackBar：轨道/滑块/边框；填充全透明）。
///
/// 供 [`slider_field`] 与参数页自绘竖向滑条共用，避免页面再写颜色。
pub fn slider_visuals(ui: &mut egui::Ui, theme: &Theme) {
    ui.spacing_mut().slider_rail_height = theme.slider_rail_height;
    let visuals = ui.visuals_mut();
    visuals.widgets.inactive.bg_fill = theme.slider_track;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, theme.slider_thumb_border);
    visuals.widgets.hovered.bg_fill = theme.slider_thumb;
    visuals.widgets.active.bg_fill = theme.slider_thumb;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, theme.slider_thumb_border);
    visuals.selection.bg_fill = theme.slider_fill;
}

/// 滑块（带数值显示与可选标签）。
pub fn slider_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    label: &str,
) -> FieldResponse {
    let theme = theme(ui);
    ui.push_id(id_salt, |ui| {
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = 200.0;
            slider_visuals(ui, &theme);
            let mut slider = egui::Slider::new(value, range).show_value(true);
            if !label.is_empty() {
                slider = slider.text(label);
            }
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), theme.slider_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| ui.add(slider),
            )
            .inner
        })
        .inner
    })
    .inner
    .into()
}

/// 3FUI `ExcellentTrackBar` 参数规格：范围/默认值/小数位/步长。
///
/// 逐项来自各弹窗代码后置（如 `Form_v6_参数面板_降噪.vb` 的 `配置降噪参数`），
/// 滑块与数值框共用同一规格，保证显示精度和命令行文本一致。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamSliderSpec {
    /// 最小值。
    pub min: f64,
    /// 最大值。
    pub max: f64,
    /// 默认值（字段为空或越界时的回退显示）。
    pub default: f64,
    /// 显示小数位(`ThumbTextDecimalPlaces`)。
    pub decimals: usize,
    /// 步长(`SmallChange`/`LargeChange`)。
    pub step: f64,
}

impl ParamSliderSpec {
    /// 构造参数规格。
    #[must_use]
    pub const fn new(min: f64, max: f64, default: f64, decimals: usize, step: f64) -> Self {
        Self {
            min,
            max,
            default,
            decimals,
            step,
        }
    }

    /// 3FUI `参数滑块.Enabled = 最大值 <> 最小值`。
    #[must_use]
    pub fn is_adjustable(self) -> bool {
        self.max > self.min
    }

    /// 按小数位四舍五入（与 3FUI `ThumbTextDecimalPlaces` 显示一致）。
    #[must_use]
    pub fn round(self, value: f64) -> f64 {
        let factor = 10_f64.powi(self.decimals as i32);
        (value * factor).round() / factor
    }

    /// 解析预设字段文本：空值/非法回退默认值；越界值夹到范围（不是回退默认值）。
    ///
    /// 解析结果保留文本原始精度，不按 UI 小数位取整；小数位只影响滑块旁数值框的显示。
    #[must_use]
    pub fn parse_or_default(self, text: &str) -> f64 {
        let Some(value) = text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
        else {
            return self.default;
        };
        value.clamp(self.min, self.max)
    }

    /// 写回预设字段文本：夹到范围并保留可分辨精度，小数位只用于补齐显示位数。
    ///
    /// 与 [`Self::round`] 不同，这里不会把 `0.00003`（小数位 3）写成 `0.000`
    /// 导致下一次解析越界；例如平滑断层最小阈值会写回 `0.00003`。
    #[must_use]
    pub fn format(self, value: f64) -> String {
        let value = if value.is_finite() {
            value.clamp(self.min, self.max)
        } else {
            self.default
        };
        let rounded = round_to_decimals(value, self.store_precision());
        let mut text = format!("{rounded}");
        // 与 3FUI 滑块一样补齐到配置的小数位（只补零，不截断有效数字）。
        if self.decimals > 0 {
            match text.split_once('.') {
                Some((_, fraction)) if fraction.len() >= self.decimals => {}
                Some((integer, fraction)) => {
                    text = format!(
                        "{integer}.{fraction}{}",
                        "0".repeat(self.decimals - fraction.len())
                    );
                }
                None => {
                    text.push('.');
                    text.push_str(&"0".repeat(self.decimals));
                }
            }
        }
        text
    }

    /// 默认值的预设文本（切换方式时写入新方式默认值）。
    #[must_use]
    pub fn default_text(self) -> String {
        self.format(self.default)
    }

    /// 写回文本需要保留的小数位：配置小数位 + 范围/步长/默认值本身的有效精度 + 浮点余量。
    fn store_precision(self) -> usize {
        [self.min, self.max, self.default, self.step]
            .into_iter()
            .map(decimal_places)
            .max()
            .unwrap_or(0)
            .max(self.decimals)
            .saturating_add(6)
            .min(12)
    }
}

/// `f64` 最短十进制表示的小数位数（用于推导写回精度）。
fn decimal_places(value: f64) -> usize {
    format!("{value}")
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len())
}

/// 按小数位四舍五入（仅用于写回时清除浮点噪声，不做 UI 位数截断）。
fn round_to_decimals(value: f64, decimals: usize) -> f64 {
    if decimals == 0 {
        return value.round();
    }
    let factor = 10_f64.powi(decimals as i32);
    (value * factor).round() / factor
}

/// 参数滑块行：3FUI 标签原文（自动换行）+ `ExcellentTrackBar` 风格滑块 + 可编辑数值框。
///
/// - 直接读写预设的 `String` 字段：字段为空时显示 3FUI 默认值，用户拖动/输入后写回；
/// - 空/非法文本显示默认值，越界文本按范围夹取（不静默回退默认值）；
/// - 写回保留范围端点精度（如 `0.00003`），小数位只影响数值框显示；
/// - 固定值参数（min == max，如 libplacebo 片源颗粒元数据）按 3FUI 禁用滑块；
/// - 颜色/尺寸全部走 [`Theme`] token([`slider_visuals`])。
pub fn param_slider_row(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut String,
    spec: ParamSliderSpec,
    label: &str,
) -> FieldResponse {
    let theme = theme(ui);
    let mut displayed = spec.parse_or_default(value);
    let mut changed = false;
    let response = ui
        .push_id(id_salt, |ui| {
            ui.vertical(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(label)
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                    )
                    .wrap(),
                );
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let drag_width = 84.0;
                    let slider_width = (ui.available_width() - drag_width - 8.0).max(120.0);
                    ui.add_enabled_ui(spec.is_adjustable(), |ui| {
                        ui.scope(|ui| {
                            ui.spacing_mut().slider_width = slider_width;
                            slider_visuals(ui, &theme);
                            // 不能给 Slider 设 fixed_decimals：egui 会按显示位数把
                            // 存储值也四舍五入，最小端点 0.00003 会被写回成 0.000。
                            // 小数位仅交给右侧 DragValue 做显示格式化。
                            let slider = egui::Slider::new(&mut displayed, spec.min..=spec.max)
                                .show_value(false)
                                .step_by(spec.step);
                            changed |= ui.add(slider).changed();
                        });
                        let drag = egui::DragValue::new(&mut displayed)
                            .range(spec.min..=spec.max)
                            .speed(spec.step)
                            .fixed_decimals(spec.decimals)
                            .update_while_editing(false);
                        changed |= ui
                            .add_sized(egui::vec2(drag_width, theme.control_height), drag)
                            .changed();
                    });
                });
            })
        })
        .inner
        .response;
    if changed {
        *value = spec.format(displayed);
    }
    FieldResponse { response, changed }
}

/// 多行文本输入（等宽字体 + 中文换行）。
pub fn multiline_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    buffer: &mut String,
    rows: usize,
    width: f32,
    placeholder: &str,
) -> egui::Response {
    let theme = theme(ui);
    ui.push_id(id_salt, |ui| {
        input_scope(ui, |ui| {
            ui.add_sized(
                egui::vec2(width, theme.control_height * rows as f32),
                egui::TextEdit::multiline(buffer)
                    .hint_text(placeholder)
                    .desired_rows(rows)
                    .desired_width(width)
                    .font(egui::TextStyle::Monospace)
                    .margin(egui::Margin::symmetric(FORM_TEXT_INSET, 6)),
            )
        })
    })
    .inner
}

impl From<egui::Response> for FieldResponse {
    fn from(response: egui::Response) -> Self {
        let changed = response.changed();
        Self { response, changed }
    }
}

// ---------------------------------------------------------------------------
// 排序/可编辑列表
// ---------------------------------------------------------------------------

/// 可编辑列表的一次操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListAction {
    /// 选中某行。
    Select(usize),
    /// 删除某行。
    Remove(usize),
    /// 上移某行。
    MoveUp(usize),
    /// 下移某行。
    MoveDown(usize),
}

/// 可编辑列表的操作结果。
#[derive(Debug, Clone, Default)]
pub struct ListOutcome {
    /// 本轮发生的操作。
    pub action: Option<ListAction>,
    /// 列表内容是否变化。
    pub changed: bool,
}

/// 可编辑字符串列表（筛选排序页/自定义参数页使用）。
///
/// 每行：内联文本框 + 上移/下移/删除按钮；`selected` 高亮当前行。
pub fn editable_list(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    items: &mut [String],
    selected: &mut Option<usize>,
    max_height: f32,
) -> ListOutcome {
    let theme = theme(ui);
    let mut outcome = ListOutcome::default();
    egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let item_count = items.len();
            for (index, item) in items.iter_mut().enumerate() {
                let is_selected = *selected == Some(index);
                let fill = if is_selected {
                    theme.selected
                } else {
                    egui::Color32::TRANSPARENT
                };
                let frame = egui::Frame::NONE
                    .fill(fill)
                    .corner_radius(theme.corner_md())
                    .inner_margin(egui::Margin::symmetric(6, 3));
                frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let edit_width = (ui.available_width() - 96.0).max(80.0);
                        let response = ui.add_sized(
                            egui::vec2(edit_width, 26.0),
                            egui::TextEdit::singleline(item).margin(egui::Margin::symmetric(6, 2)),
                        );
                        if response.gained_focus() || response.clicked() {
                            outcome.action = Some(ListAction::Select(index));
                        }
                        if response.changed() {
                            outcome.changed = true;
                        }
                        if ui.small_button("↑").on_hover_text("上移").clicked() && index > 0 {
                            outcome.action = Some(ListAction::MoveUp(index));
                        }
                        if ui.small_button("↓").on_hover_text("下移").clicked()
                            && index + 1 < item_count
                        {
                            outcome.action = Some(ListAction::MoveDown(index));
                        }
                        if ui.small_button("×").on_hover_text("删除这一项").clicked() {
                            outcome.action = Some(ListAction::Remove(index));
                        }
                    });
                });
            }
        });
    if let Some(ListAction::Select(index)) = outcome.action {
        *selected = Some(index);
    }
    outcome
}

// ---------------------------------------------------------------------------
// 键盘列表导航（表格与页面列表共用；纯函数便于单测）
// ---------------------------------------------------------------------------

/// 列表/表格键盘导航动作（↑/↓/PageUp/PageDown/Home/End）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListNavAction {
    /// ↑：上一行；首行保持不动；无当前行时取首行。
    Up,
    /// ↓：下一行；末行保持不动；无当前行时取首行。
    Down,
    /// PageUp：向上移动一屏（`page` 行，至少按 1 处理）。
    PageUp {
        /// 一屏行数。
        page: usize,
    },
    /// PageDown：向下移动一屏（`page` 行，至少按 1 处理）。
    PageDown {
        /// 一屏行数。
        page: usize,
    },
    /// Home：列表首行。
    Home,
    /// End：列表末行。
    End,
}

/// 导航目标行；空列表返回 `None`。首尾不环绕，与 WinForms ListView 一致。
#[must_use]
pub fn list_nav_target(
    row_count: usize,
    current: Option<usize>,
    action: ListNavAction,
) -> Option<usize> {
    if row_count == 0 {
        return None;
    }
    let last = row_count - 1;
    let position = current.filter(|index| *index <= last);
    Some(match action {
        ListNavAction::Up => position.map_or(0, |index| index.saturating_sub(1)),
        ListNavAction::Down => position.map_or(0, |index| (index + 1).min(last)),
        ListNavAction::PageUp { page } => {
            position.map_or(0, |index| index.saturating_sub(page.max(1)))
        }
        ListNavAction::PageDown { page } => {
            position.map_or(0, |index| (index + page.max(1)).min(last))
        }
        ListNavAction::Home => 0,
        ListNavAction::End => last,
    })
}

/// 消费无修饰导航键（↑/↓/PageUp/PageDown/Home/End），返回对应动作。
///
/// 调用方应先确认当前没有 Ctrl/Shift/Alt 修饰键：`consume_key` 会忽略额外的 Shift/Alt，
/// 带修饰的组合键（如 Alt+↑ 调整顺序）必须在本函数之前单独消费。
pub fn consume_list_nav(input: &mut egui::InputState, page: usize) -> Option<ListNavAction> {
    let none = egui::Modifiers::NONE;
    if input.consume_key(none, egui::Key::ArrowUp) {
        Some(ListNavAction::Up)
    } else if input.consume_key(none, egui::Key::ArrowDown) {
        Some(ListNavAction::Down)
    } else if input.consume_key(none, egui::Key::PageUp) {
        Some(ListNavAction::PageUp { page })
    } else if input.consume_key(none, egui::Key::PageDown) {
        Some(ListNavAction::PageDown { page })
    } else if input.consume_key(none, egui::Key::Home) {
        Some(ListNavAction::Home)
    } else if input.consume_key(none, egui::Key::End) {
        Some(ListNavAction::End)
    } else {
        None
    }
}

/// 表格键盘状态：焦点行、焦点控件 id、待聚焦行、上一帧可见行范围（存放在 egui 临时数据，跨帧）。
#[derive(Debug, Clone, Copy, Default)]
pub struct TableKeyboardState {
    /// 上一帧持有键盘焦点的行号。
    pub focused_row: Option<usize>,
    /// 上一帧实际持有焦点的控件 id（可能是行内任一单元格），用于判断焦点是否仍在表格内。
    pub focused_id: Option<egui::Id>,
    /// 键盘导航后等待聚焦的行号（目标行滚入可见区后聚焦）。
    pub pending_focus: Option<usize>,
    /// 上一帧渲染出的可见行范围（闭区间）。
    pub visible: Option<(usize, usize)>,
}

/// 应用帧末尾给当前键盘焦点控件描边（egui 默认不绘制焦点框；本项目自绘 2px 强调色焦点环）。
///
/// 只对“本帧实际渲染”的焦点控件生效（`read_response` 找不到时跳过），因此滚动后不可见的
/// 控件不会在错误位置留下焦点框。焦点环画在 Foreground 层，不参与交互、不抢焦点。
pub fn paint_keyboard_focus_ring(ctx: &egui::Context, theme: &Theme) {
    let Some(id) = ctx.memory(|memory| memory.focused()) else {
        return;
    };
    let Some(response) = ctx.read_response(id) else {
        return;
    };
    let rect = response.rect;
    if !rect.is_positive() || !rect.is_finite() {
        return;
    }
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("ffmpegfreeui-rs-keyboard-focus-ring"),
    ));
    painter.rect_stroke(
        rect.expand(2.0),
        egui::CornerRadius::same(theme.radius_sm),
        egui::Stroke::new(2.0, theme.accent),
        egui::StrokeKind::Inside,
    );
}

// ---------------------------------------------------------------------------
// 数据表格(egui_extras::TableBuilder)
// ---------------------------------------------------------------------------

/// 表格列宽定义。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ColumnWidth {
    /// 固定宽度。
    Fixed(f32),
    /// 初始宽度（内容可撑开）。
    Initial(f32),
    /// 占满剩余空间。
    Remainder,
}

/// 表格列定义。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableColumn {
    /// 表头文字。
    pub title: &'static str,
    /// 列宽。
    pub width: ColumnWidth,
    /// 表头悬停提示。
    pub tooltip: Option<&'static str>,
}

impl TableColumn {
    /// 固定宽度列。
    #[must_use]
    pub fn fixed(title: &'static str, width: f32) -> Self {
        Self {
            title,
            width: ColumnWidth::Fixed(width),
            tooltip: None,
        }
    }

    /// 初始宽度列。
    #[must_use]
    pub fn initial(title: &'static str, width: f32) -> Self {
        Self {
            title,
            width: ColumnWidth::Initial(width),
            tooltip: None,
        }
    }

    /// 占满剩余空间的列。
    #[must_use]
    pub fn remainder(title: &'static str) -> Self {
        Self {
            title,
            width: ColumnWidth::Remainder,
            tooltip: None,
        }
    }

    /// 增加表头提示。
    #[must_use]
    pub fn tooltip(mut self, tooltip: &'static str) -> Self {
        self.tooltip = Some(tooltip);
        self
    }
}

/// 数据表格的交互结果。
#[derive(Debug, Clone, Default)]
pub struct TableOutcome {
    /// 被单击的行号。
    pub clicked: Option<usize>,
    /// 被双击的行号。
    pub double_clicked: Option<usize>,
    /// 触发右键菜单的行号。
    pub context_menu: Option<usize>,
    /// 键盘导航后的新当前行（调用方应同步为选中行）。
    pub keyboard_move: Option<usize>,
    /// 键盘 Enter/Space 在焦点行上的主操作（语义与双击相同；调用方应执行主操作）。
    pub activated: Option<usize>,
    /// Shift+F10 / 菜单键请求在焦点行打开上下文菜单（仅 `dyn_table_with_menu` 内部处理）。
    pub menu_requested: Option<usize>,
}

impl TableOutcome {
    /// 是否发生了点击（单击或双击）。
    #[must_use]
    pub fn any_click(&self) -> bool {
        self.clicked.is_some() || self.double_clicked.is_some()
    }
}

/// 动态数据表格（固定行高）。
///
/// - 列宽由 [`TableColumn`] 指定；表头高 40、透明底、2px 底部分隔线；
/// - 支持选中行高亮(`selected`)、单击/双击行回调；
/// - 行内容由 `add_row(row_index, &mut table_row)` 用 `row.col(|ui| ...)` 填充。
pub fn dyn_table<F>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    columns: &[TableColumn],
    row_count: usize,
    row_height: f32,
    selected: Option<usize>,
    add_row: F,
) -> TableOutcome
where
    F: FnMut(usize, &mut TableRow<'_, '_>),
{
    let selected = selected.into_iter().collect();
    dyn_table_multi(
        ui, id_salt, columns, row_count, row_height, &selected, add_row,
    )
}

/// 动态数据表格（多选高亮）：`selected` 中任意行会被标记为选中。
pub fn dyn_table_multi<F>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    columns: &[TableColumn],
    row_count: usize,
    row_height: f32,
    selected: &std::collections::BTreeSet<usize>,
    mut add_row: F,
) -> TableOutcome
where
    F: FnMut(usize, &mut TableRow<'_, '_>),
{
    dyn_table_impl(
        ui,
        id_salt,
        columns,
        row_count,
        row_height,
        selected,
        &mut add_row,
        None::<&mut dyn FnMut(&mut egui::Ui, usize)>,
    )
}

/// 带右键菜单的动态数据表格（其余行为同 [`dyn_table`]）。
#[allow(clippy::too_many_arguments)]
pub fn dyn_table_with_menu<F, M>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    columns: &[TableColumn],
    row_count: usize,
    row_height: f32,
    selected: Option<usize>,
    add_row: F,
    on_context_menu: M,
) -> TableOutcome
where
    F: FnMut(usize, &mut TableRow<'_, '_>),
    M: FnMut(&mut egui::Ui, usize),
{
    let selected = selected.into_iter().collect();
    let mut add_row = add_row;
    let mut on_context_menu = on_context_menu;
    dyn_table_impl(
        ui,
        id_salt,
        columns,
        row_count,
        row_height,
        &selected,
        &mut add_row,
        Some(&mut on_context_menu),
    )
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn dyn_table_impl(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    columns: &[TableColumn],
    row_count: usize,
    row_height: f32,
    selected: &std::collections::BTreeSet<usize>,
    add_row: &mut dyn FnMut(usize, &mut TableRow<'_, '_>),
    on_context_menu: Option<&mut dyn FnMut(&mut egui::Ui, usize)>,
) -> TableOutcome {
    let theme = theme(ui);
    ui.scope(|ui| {
        // 表格 token：文字/斑马底/选中/表头。选中色只在该表格作用域内覆盖，
        // 不污染全局文本选中色(text_selection_bg)。
        let visuals = ui.visuals_mut();
        visuals.override_text_color = Some(theme.table_row_text);
        visuals.faint_bg_color = theme.table_row_alt_bg;
        visuals.widgets.hovered.weak_bg_fill = theme.table_row_hover;
        visuals.selection.bg_fill = theme.table_row_selected;
        // egui_extras 表格选中行用 `selection.stroke.color` 覆盖整行文字色；不能用 NONE。
        visuals.selection.stroke = egui::Stroke::new(1.0, theme.table_row_text);
        visuals.widgets.noninteractive.bg_fill = theme.table_header_bg;
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, theme.table_header_text);

        let mut outcome = TableOutcome::default();
        // ---- 键盘（行内单元格可获得 Tab 焦点；箭头键在行间移动，不改变单元格焦点顺序） ----
        let kb_id = egui::Id::unique(("ffmpegfreeui-rs-dyn-table-kb", &id_salt));
        let mut kb: TableKeyboardState = ui
            .ctx()
            .data(|data| data.get_temp::<TableKeyboardState>(kb_id))
            .unwrap_or_default();
        let mut focused_row: Option<usize> = None;
        let mut focused_id: Option<egui::Id> = None;
        let mut visible: Option<(usize, usize)> = None;
        let mut scroll_to_row: Option<usize> = None;
        let ctx = ui.ctx().clone();
        let page_rows = ((ui.available_height()
            / (row_height + ui.spacing().item_spacing.y).max(1.0))
        .floor() as usize)
            .max(1);
        // 先按上一帧的焦点行消费按键：必须在创建行之前消费，避免 egui 对焦点行的
        // Space/Enter 假点击（否则会先按单击语义改选择）。
        if let (Some(row), Some(id)) = (kb.focused_row, kb.focused_id) {
            if row < row_count && ctx.memory(|memory| memory.has_focus(id)) {
                let modifiers = ui.input(|input| input.modifiers);
                if !modifiers.any() {
                    if let Some(action) = ui.input_mut(|input| consume_list_nav(input, page_rows)) {
                        if let Some(target) = list_nav_target(row_count, Some(row), action) {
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
                    let enter = ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    });
                    let space = ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Space)
                    });
                    if enter || space {
                        // 主操作（与双击同义），同时把该行同步为选中行。
                        outcome.activated = Some(row);
                        outcome.keyboard_move = Some(row);
                    }
                    let menu = ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Menu)
                    });
                    if menu {
                        outcome.menu_requested = Some(row);
                    }
                } else if modifiers.shift
                    && ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)
                    })
                {
                    // WinForms 标准：Shift+F10 打开上下文菜单。
                    outcome.menu_requested = Some(row);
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
        let mut builder = TableBuilder::new(ui)
            .id_salt(id_salt)
            // egui_extras 默认只 hover：不开启点击感应时 row.response.clicked 永远为 false，
            // 所有使用 dyn_table 的页面（准备文件、预设管理等）都无法选中行。
            .sense(egui::Sense::click_and_drag())
            .striped(true)
            .resizable(false)
            .vscroll(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .auto_shrink([false, false]);
        if let Some(row) = scroll_to_row {
            // 键盘导航目标在上一帧可见区之外：先滚到该行，下一帧渲染后再聚焦。
            builder = builder.scroll_to_row(row, None);
        }
        for column in columns {
            builder = match column.width {
                ColumnWidth::Fixed(width) => builder.column(Column::exact(width)),
                ColumnWidth::Initial(width) => builder.column(Column::initial(width)),
                ColumnWidth::Remainder => builder.column(Column::remainder()),
            };
        }

        let mut on_context_menu = on_context_menu;
        let table = builder.header(theme.table_header_height, |mut header| {
            for column in columns {
                header.col(|ui| {
                    let rect = ui.max_rect();
                    ui.painter()
                        .rect_filled(rect, egui::CornerRadius::ZERO, theme.table_header_bg);
                    ui.add_space(2.0);
                    let label = ui.add(egui::Label::new(
                        egui::RichText::new(column.title)
                            .size(theme.font_small)
                            .color(theme.table_header_text),
                    ));
                    if let Some(tooltip) = column.tooltip {
                        label.on_hover_text(tooltip);
                    }
                    ui.painter().hline(
                        rect.x_range(),
                        rect.bottom() - 1.0,
                        egui::Stroke::new(2.0, theme.table_header_separator),
                    );
                });
            }
        });

        let _ = table.body(|body| {
            body.rows(row_height, row_count, |mut row| {
                let index = row.index();
                row.set_selected(selected.contains(&index));
                // 表格行内控件不进入布局探针（表格可能横向滚动/裁剪，记录会误报）。
                #[cfg(test)]
                crate::layout_probe::pause_recording(|| add_row(index, &mut row));
                #[cfg(not(test))]
                add_row(index, &mut row);
                if columns.is_empty() {
                    return;
                }
                let response = row.response();
                // 鼠标点击行 → 焦点落到该行，鼠标/键盘状态一致。
                if response.clicked() || response.double_clicked() {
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
                if response.double_clicked() {
                    outcome.double_clicked = Some(index);
                } else if response.clicked() {
                    outcome.clicked = Some(index);
                }
                if let Some(menu) = on_context_menu.as_mut() {
                    // Shift+F10 / 菜单键：在焦点行上打开同一份上下文菜单。
                    if outcome.menu_requested == Some(index) {
                        egui::Popup::context_menu(&response)
                            .open(true)
                            .show(|ui| menu(ui, index));
                        outcome.context_menu = Some(index);
                    }
                    if response.context_menu(|ui| menu(ui, index)).is_some() {
                        outcome.context_menu = Some(index);
                    }
                }
            });
        });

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

        outcome
    })
    .inner
}

// ---------------------------------------------------------------------------
// 中文文本：截断 / CJK 换行
// ---------------------------------------------------------------------------

/// 按可用宽度截断文本，超出部分用 `…` 替换（中文按字符宽度实测）。
///
/// `font` 省略时使用主题正文字号。
#[must_use]
pub fn ellipsize(ui: &egui::Ui, text: &str, max_width: f32, font: Option<egui::FontId>) -> String {
    let theme = theme(ui);
    let font = font.unwrap_or(egui::FontId::proportional(theme.font_body));
    let color = theme.text;
    if max_width <= 0.0 || text.is_empty() {
        return String::new();
    }
    let full_width = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), color)
        .size()
        .x;
    if full_width <= max_width {
        return text.to_owned();
    }
    let ellipsis = "…";
    let ellipsis_width = ui
        .painter()
        .layout_no_wrap(ellipsis.to_owned(), font.clone(), color)
        .size()
        .x;
    let mut low = 0usize;
    let mut high = text.chars().count();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let candidate: String = text.chars().take(mid).collect();
        let width = ui
            .painter()
            .layout_no_wrap(candidate, font.clone(), color)
            .size()
            .x;
        if width + ellipsis_width <= max_width {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let mut result: String = text.chars().take(low).collect();
    result.push_str(ellipsis);
    result
}

/// 构造支持 CJK 任意断行的 [`egui::text::LayoutJob`]。
#[must_use]
pub fn cjk_layout_job(
    text: impl Into<String>,
    font_id: egui::FontId,
    color: egui::Color32,
    wrap_width: f32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font_id, color);
    job.wrap.max_width = wrap_width.max(1.0);
    // 优先在空格/中文边界换行，避免把 `fps`、`V0 NEG` 等拉丁 token
    // 从中间拆开；极端超长无空格路径仍由 epaint 的兜底断点处理。
    job.wrap.break_anywhere = false;
    job.wrap.max_rows = usize::MAX;
    job
}

/// 自动中文换行的标签（用 `LayoutJob` + `break_anywhere`，避免长中文串溢出）。
pub fn wrapped_label(
    ui: &mut egui::Ui,
    text: impl Into<String>,
    color: egui::Color32,
    size: f32,
) -> egui::Response {
    let width = ui.available_width().max(1.0);
    let job = cjk_layout_job(text, egui::FontId::proportional(size), color, width);
    // egui `Label` 默认按 `ui.wrap_mode`（常为 Extend）重写 `job.wrap.max_width`，
    // 会让窄窗中文溢出/不换行；显式 `.wrap` 保证按可用宽度自动换行。
    ui.add(egui::Label::new(job).wrap())
}

/// 信息图标直径（逻辑像素）。
pub const INFO_ICON_SIZE: f32 = 14.0;

/// 信息图标（ⓘ）：painter 绘制圆环 + ASCII `i`，悬停显示说明文本。
///
/// 不能依赖 U+24D8（`ⓘ`）字形：HarmonyOS/Ubuntu/NotoEmoji 等字体都没有该码位，
/// epaint 回退为空白 `.notdef`，图标会不可见。这里用图元绘制圆环，再用
/// 一定存在的 ASCII `i` 作为中心字符，保证任意字体环境下都可辨认。
pub fn info_icon(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    let theme = theme(ui);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(INFO_ICON_SIZE, INFO_ICON_SIZE),
        egui::Sense::hover(),
    );
    if ui.is_rect_visible(rect) {
        let color = theme.text_secondary;
        ui.painter().circle_stroke(
            rect.center(),
            INFO_ICON_SIZE * 0.5 - 1.0,
            egui::Stroke::new(1.2, color),
        );
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "i",
            egui::FontId::proportional(9.0),
            color,
        );
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Help);
    }
    response.on_hover_text(tooltip)
}

// ---------------------------------------------------------------------------
// 3FUI 参数面板布局原语：ModernPanel1.Padding=20 平铺 + HtmlColorLabel 分组标题
// + 固定 42 高行；无卡片、无自造页头。依据：
// - 3FUI `Form_v6_参数面板_*.Designer.vb` 子 Form `ModernPanel1.Padding = 20`；
// - 分组标题 `HtmlColorLabel` Font 13pt（≈17.3px）、Silver #
// - 行高 42（theme.row_height，3FUI ModernPanel 行）。
// ---------------------------------------------------------------------------

/// 参数子页内容内边距（3FUI 子 Form `ModernPanel1.Padding=20`）。
pub const PARAM_CONTENT_PADDING: i8 = 20;
/// 分组标题字号：Designer `HtmlColorLabel.Font = 13F` → 13pt ≈ 17.3px。
pub const PARAM_GROUP_TITLE_SIZE: f32 = 17.3;

/// 参数子页滚动容器（无卡片；内容由调用方按 20 padding 的父容器渲染）。
pub fn param_page_scroll<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink([false, false])
        .show(ui, add_contents)
        .inner
}

/// 3FUI 平铺分组标题（HtmlColorLabel；无卡片/页头）。
pub fn param_group_title(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let theme = theme(ui);
    ui.add_space(6.0);
    let response = ui.label(
        egui::RichText::new(text.into())
            .size(theme.font_section.max(PARAM_GROUP_TITLE_SIZE))
            .color(theme.text),
    );
    ui.add_space(4.0);
    response
}

/// 3FUI 参数子页平铺分组容器（无卡片底色/边框/16px 内边距；仅满宽垂直布局）。
///
/// 用于批量迁移：保留页面原有分组结构，但视觉上回到 3FUI `ModernPanel1.Padding=20`
/// 的平铺样式（逐行 42px 网格细化属后续完善）。
pub fn param_flat_card<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    ui.vertical(|ui| {
        ui.set_width(ui.available_width());
        add_contents(ui)
    })
}

/// 3FUI 参数子页标题：Designer 子页没有自造 20px 页头，只有 `HtmlColorLabel` 分组标题；
/// 这里把 `page_header` 收敛为 13pt Silver 分组标题 + 可选说明（0 卡片/0 大标题）。
pub fn param_page_title(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    param_group_title(ui, title);
    if !subtitle.is_empty() {
        wrapped_label(ui, subtitle, theme(ui).text_secondary, theme(ui).font_small);
        ui.add_space(2.0);
    }
}

/// 3FUI 平铺参数行：固定 42 高、标签列 + 控件区（复用 [`labeled_row`] 的列宽规则）。
pub fn param_row<'a>(
    ui: &mut egui::Ui,
    label: impl Into<RowLabel<'a>>,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    labeled_row(ui, label, add_contents)
}

// ---------------------------------------------------------------------------
// 页面容器 / 卡片 / 标题
// ---------------------------------------------------------------------------

/// 页面滚动区域（自动占满内容区，隐藏横向滚动）。
pub fn page_scroll<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink([false, false])
        .show(ui, add_contents)
        .inner
}

/// 半透明卡片 Frame（背景图可透出）。
pub fn card_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme.translucent_card())
        .stroke(egui::Stroke::new(1.0, theme.widget_border_soft))
        .corner_radius(theme.corner_lg())
        .inner_margin(egui::Margin::same(theme.card_padding as i8))
        .shadow(egui::epaint::Shadow {
            offset: [0, 4],
            blur: 14,
            spread: 0,
            color: theme.shadow_card,
        })
}

/// 卡片容器。
pub fn card<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let theme = theme(ui);
    // 卡片占满父容器宽度：内容宽度 = 父可用宽度 -（左右内边距 16*2 + 边框 2）。
    let outer_width = ui.available_width();
    let content_width = (outer_width - 34.0).max(60.0);
    card_frame(&theme).show(ui, |ui| {
        ui.set_width(content_width);
        ui.set_max_width(content_width);
        // 卡片内部统一用普通 top-down 布局：避免父级 justified 布局把按钮/标签拉伸到整行。
        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.set_max_width(content_width);
            add_contents(ui)
        })
        .inner
    })
}

/// 页面标题 + 说明（占位页/正式页共用）。
pub fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    let theme = theme(ui);
    ui.label(
        egui::RichText::new(title)
            .size(theme.font_hero)
            .strong()
            .color(theme.text_strong),
    );
    if !subtitle.is_empty() {
        ui.add_space(2.0);
        wrapped_label(ui, subtitle, theme.text_secondary, theme.font_small);
    }
    ui.add_space(10.0);
}

/// 段落标题（参数面板各页的小节标题）。
pub fn section_title(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let theme = theme(ui);
    ui.add_space(4.0);
    let label = ui.add(egui::Label::new(
        egui::RichText::new(text)
            .size(theme.font_title)
            .color(theme.text_strong),
    ));
    ui.add_space(2.0);
    label
}

/// 一行工具栏按钮（固定宽度，高 32）。
pub fn toolbar_button(ui: &mut egui::Ui, text: &str, min_width: f32) -> egui::Response {
    let theme = theme(ui);
    ui.add(
        egui::Button::new(egui::RichText::new(text).size(theme.font_button))
            .min_size(egui::vec2(min_width, theme.button_height))
            .fill(theme.button_bg)
            .corner_radius(theme.corner_sm()),
    )
}

/// 主按钮（强调色填充）。
pub fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let theme = theme(ui);
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .size(theme.font_button)
                .color(theme.button_primary_text),
        )
        .min_size(egui::vec2(0.0, theme.button_height))
        .fill(theme.button_primary_bg)
        .corner_radius(theme.corner_sm()),
    )
}

/// 次按钮（白色低 alpha 填充）。
pub fn secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let theme = theme(ui);
    let response = ui.add(
        egui::Button::new(egui::RichText::new(text).size(theme.font_button))
            .min_size(egui::vec2(0.0, theme.button_height))
            .fill(theme.button_bg)
            .corner_radius(theme.corner_sm()),
    );
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_SECONDARY_BUTTON,
        || text.to_owned(),
        &response,
        ui,
    );
    response
}

/// 危险按钮（红色调，用于删除/重置/退出）。
pub fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let theme = theme(ui);
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .size(theme.font_button)
                .color(theme.button_danger_text),
        )
        .min_size(egui::vec2(0.0, theme.button_height))
        .fill(egui::Color32::from_rgba_unmultiplied(
            theme.danger.r(),
            theme.danger.g(),
            theme.danger.b(),
            36,
        ))
        .corner_radius(theme.corner_sm()),
    )
}

/// 圆角小标记（状态/占位页标签）。
pub fn chip(ui: &mut egui::Ui, text: &str, color: egui::Color32) -> egui::Response {
    let font = egui::FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let size = egui::vec2(galley.size().x + 16.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(
        rect,
        egui::CornerRadius::same(10),
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40),
    );
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, color);
    response
}

// ---------------------------------------------------------------------------
// 枚举下拉 / 应用图标 / 复制按钮
// ---------------------------------------------------------------------------

/// 枚举下拉框：`options` 为（值, 显示文本）列表，返回是否变化。
pub fn combo_enum_field<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    current: &mut T,
    options: &[(T, &'static str)],
    width: f32,
    tooltip: Option<&str>,
) -> FieldResponse {
    let theme = theme(ui);
    let mut changed = false;
    let response = ui
        .push_id(id_salt, |ui| {
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = theme.control_height;
                let selected = options
                    .iter()
                    .find(|(value, _)| value == current)
                    .map(|(_, label)| (*label).to_owned())
                    .unwrap_or_else(|| "（未知）".to_owned());
                egui::ComboBox::from_id_salt("enum-field")
                    .width(width)
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        ui.set_min_width(width);
                        apply_popup_item_visuals(ui, &theme);
                        for (value, label) in options {
                            if ui.selectable_value(current, *value, *label).changed() {
                                changed = true;
                            }
                        }
                    })
                    .response
            })
            .inner
        })
        .inner;
    let response = match tooltip {
        Some(tooltip) => response.on_hover_text(tooltip),
        None => response,
    };
    FieldResponse { response, changed }
}

/// 绘制 ffmpegfreeui-rs 应用图标（程序化占位：蓝色圆角方块 + 白色 F + 播放三角）。
pub fn paint_app_icon(painter: &egui::Painter, rect: egui::Rect) {
    let radius = egui::CornerRadius::same(6);
    painter.rect_filled(rect, radius, egui::Color32::from_rgb(0x14, 0x2A, 0x4A));
    let top = egui::Rect::from_min_max(
        rect.min,
        egui::pos2(rect.max.x, rect.min.y + rect.height() * 0.62),
    );
    painter.rect_filled(
        top,
        egui::CornerRadius::same(6),
        egui::Color32::from_rgb(0x1E, 0x90, 0xFF),
    );
    painter.text(
        egui::pos2(rect.center().x - 1.0, rect.center().y - 1.5),
        egui::Align2::CENTER_CENTER,
        "F",
        egui::FontId::proportional(rect.height() * 0.66),
        egui::Color32::WHITE,
    );
    let base_y = rect.max.y - 5.0;
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(rect.min.x + 5.0, base_y),
            egui::pos2(rect.min.x + 5.0, base_y - 6.0),
            egui::pos2(rect.min.x + 11.0, base_y - 3.0),
        ],
        egui::Color32::from_rgb(0x9A, 0xCD, 0x32),
        egui::Stroke::NONE,
    ));
}

/// 复制按钮（点击把文本写入系统剪贴板并返回响应；状态提示由调用方处理）。
pub fn copy_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let response = secondary_button(ui, "复制");
    if response.clicked() {
        ui.ctx().copy_text(text.to_owned());
    }
    response
}

// ---------------------------------------------------------------------------
// 导航项（一级侧栏 / 参数面板二级导航共用）
// ---------------------------------------------------------------------------

/// 导航项：高 32、圆角 6、文本左距 12、选中 3px 指示条（token：tab_*）。
pub fn nav_item(ui: &mut egui::Ui, text: &str, selected: bool) -> egui::Response {
    let theme = theme(ui);
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, theme.tab_item_height),
        egui::Sense::click(),
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hover_t = animated_bool(
        ui,
        response.id.with("hover"),
        response.hovered(),
        theme.animation_hover,
    );
    let selected_t = animated_bool(
        ui,
        response.id.with("selected"),
        selected,
        theme.animation_open,
    );
    let hover_fill = blend_color(egui::Color32::TRANSPARENT, theme.tab_item_hover_bg, hover_t);
    let fill = blend_color(hover_fill, theme.tab_item_selected_bg, selected_t);
    if fill != egui::Color32::TRANSPARENT {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(theme.tab_item_radius), fill);
    }
    if selected_t > 0.0 {
        let indicator = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 1.0, rect.top() + theme.tab_indicator_padding),
            egui::pos2(
                rect.left() + 1.0 + theme.tab_indicator_width,
                rect.bottom() - theme.tab_indicator_padding,
            ),
        );
        ui.painter().rect_filled(
            indicator,
            egui::CornerRadius::same(theme.tab_indicator_radius),
            theme.tab_indicator.gamma_multiply(selected_t),
        );
    }
    ui.painter().text(
        egui::pos2(rect.left() + theme.tab_item_text_left, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(theme.font_body),
        blend_color(theme.tab_text, theme.tab_text_selected, selected_t),
    );
    response
}

/// 导航分组说明（始终显示、不响应搜索过滤）。
pub fn nav_section(ui: &mut egui::Ui, text: &str) {
    let theme = theme(ui);
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 26.0), egui::Sense::hover());
    ui.painter().text(
        egui::pos2(rect.left() + 12.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(theme.font_small),
        theme.text_secondary,
    );
}

/// 导航分隔线（20px 高、1px 白 80/255）。
pub fn nav_separator(ui: &mut egui::Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 20.0), egui::Sense::hover());
    ui.painter().hline(
        egui::Rangef::new(rect.left() + 4.0, rect.right() - 4.0),
        rect.center().y,
        egui::Stroke::new(1.0, theme::current(ui.ctx()).nav_separator),
    );
}

// ---------------------------------------------------------------------------
// 浮动通知 / 确认模态 / 浮动提示
// ---------------------------------------------------------------------------

/// 通知卡片默认最大宽(ExFloatingTip `:50`)。
pub const NOTIFICATION_MAX_WIDTH: f32 = 300.0;
/// 通知卡片内边距(ExFloatingTip `:48`)。
const NOTIFICATION_PADDING: f32 = 10.0;
/// 文案图标固定列宽：不同等级的图标字形宽度不同，固定列保证正文左边界不漂移。
const NOTIFICATION_ICON_COLUMN: f32 = 16.0;
/// 图标列与正文列间距。
const NOTIFICATION_ICON_GAP: f32 = 8.0;
/// 通知正文字号。
const NOTIFICATION_TEXT_SIZE: f32 = 12.7;
/// 通知正文列宽（卡片宽 − 左右内边距 − 图标列 − 间距，左右留白对称）。
const NOTIFICATION_BODY_WIDTH: f32 = NOTIFICATION_MAX_WIDTH
    - NOTIFICATION_PADDING * 2.0
    - NOTIFICATION_ICON_COLUMN
    - NOTIFICATION_ICON_GAP;
/// 锚点与卡片间距(ExFloatingTip `:52`)。
const NOTIFICATION_ANCHOR_GAP: f32 = 8.0;
/// 默认（无锚点）定位的顶部留白：3FUI 自绘标题栏 42 + 间距。
const NOTIFICATION_DEFAULT_TOP: f32 = 42.0;
/// 「不再提示」按钮宽度。
const NOTIFICATION_SUPPRESS_BUTTON_WIDTH: f32 = 64.0;
/// 「不再提示」按钮高度。
const NOTIFICATION_SUPPRESS_BUTTON_HEIGHT: f32 = 20.0;
/// 「不再提示」按钮与正文区/卡片边缘的间距。
const NOTIFICATION_SUPPRESS_GAP: f32 = 6.0;

/// 通知卡片排版：先按字体度量算出精确尺寸与两列位置，再用于定位与绘制。
///
/// 旧实现用 `ui.horizontal` + 估算高度：`horizontal` 会按 `interact_size.y`(30)
/// 预分配行高，导致图标/正文在卡片内上下错位、估算高度与实际高度不一致
/// （叠放间距漂移）。这里统一用字体实际 galley 度量，图标列固定、图标与正文首行基线对齐。
struct NotificationLayout {
    /// 图标 galley（颜色在绘制时用 override 覆盖，保证布局不随淡出透明度变化）。
    icon: std::sync::Arc<egui::Galley>,
    /// 正文 galley（最多 4 行，超出省略）。
    body: std::sync::Arc<egui::Galley>,
    /// 卡片实际尺寸。
    size: egui::Vec2,
    /// 图标左上角相对卡片左上角的偏移。
    icon_offset: egui::Vec2,
    /// 正文左上角相对卡片左上角的偏移。
    body_offset: egui::Vec2,
    /// 「不再提示」按钮尺寸（仅可抑制通知为 `Some`）。
    suppress_button_size: Option<egui::Vec2>,
}

/// 「不再提示」按钮在卡片内的矩形（右下角、内边距内）；无按钮时返回 `None`。
fn suppress_button_rect(card: egui::Rect, button_size: Option<egui::Vec2>) -> Option<egui::Rect> {
    let size = button_size?;
    Some(egui::Rect::from_min_size(
        egui::pos2(
            card.max.x - NOTIFICATION_PADDING - size.x,
            card.max.y - NOTIFICATION_PADDING - size.y,
        ),
        size,
    ))
}

/// galley 首行基线（相对 galley 顶部）；无字形时回退 0。
fn galley_baseline(galley: &egui::Galley) -> f32 {
    galley
        .rows
        .first()
        .and_then(|row| row.row.glyphs.first())
        .map_or(0.0, |glyph| glyph.font_ascent)
}

/// 计算一条通知的卡片排版。
fn notification_layout(
    ctx: &egui::Context,
    theme: &Theme,
    notification: &Notification,
) -> NotificationLayout {
    let icon_job = egui::text::LayoutJob::simple_singleline(
        notification.level.icon().to_owned(),
        egui::FontId::proportional(NOTIFICATION_TEXT_SIZE),
        notification.level.color(theme),
    );
    let mut body_job = cjk_layout_job(
        notification.text.clone(),
        egui::FontId::proportional(NOTIFICATION_TEXT_SIZE),
        theme.notification_text,
        NOTIFICATION_BODY_WIDTH,
    );
    body_job.wrap.max_rows = 4;
    body_job.wrap.overflow_character = Some('…');
    let (icon, body) =
        ctx.fonts_mut(|fonts| (fonts.layout_job(icon_job), fonts.layout_job(body_job)));

    let content_height = icon.size().y.max(body.size().y);
    let suppress_button_size = notification.suppress_key.is_some().then_some(egui::vec2(
        NOTIFICATION_SUPPRESS_BUTTON_WIDTH,
        NOTIFICATION_SUPPRESS_BUTTON_HEIGHT,
    ));
    let footer_height = suppress_button_size.map_or(0.0, |size| size.y + NOTIFICATION_SUPPRESS_GAP);
    let size = egui::vec2(
        NOTIFICATION_MAX_WIDTH,
        NOTIFICATION_PADDING * 2.0 + content_height + footer_height,
    );
    // 图标在固定列内水平居中；与正文首行按基线对齐（字体/回退字形 ascent 不同也不会错位）。
    let icon_offset = egui::vec2(
        NOTIFICATION_PADDING + ((NOTIFICATION_ICON_COLUMN - icon.size().x) * 0.5).max(0.0),
        NOTIFICATION_PADDING + (galley_baseline(&body) - galley_baseline(&icon)),
    );
    let body_offset = egui::vec2(
        NOTIFICATION_PADDING + NOTIFICATION_ICON_COLUMN + NOTIFICATION_ICON_GAP,
        NOTIFICATION_PADDING,
    );
    NotificationLayout {
        icon,
        body,
        size,
        icon_offset,
        body_offset,
        suppress_button_size,
    }
}

/// ExFloatingTip 定位：有锚点时优先贴控件上方，空间不足翻到下方；水平居中并 clamp 到窗口。
///
/// 无锚点（app 级事件，如 ffmpeg 探测完成）默认右上角、标题栏下方（白名单：3FUI 均锚定控件）。
#[must_use]
pub fn notification_position(
    anchor: Option<egui::Rect>,
    size: egui::Vec2,
    screen: egui::Rect,
) -> egui::Pos2 {
    let margin = 8.0;
    let size = egui::vec2(
        size.x.min(screen.width() - margin * 2.0).max(1.0),
        size.y.min(screen.height() - margin * 2.0).max(1.0),
    );
    if let Some(anchor) = anchor {
        let mut y = anchor.top() - NOTIFICATION_ANCHOR_GAP - size.y;
        if y < screen.top() + margin {
            y = anchor.bottom() + NOTIFICATION_ANCHOR_GAP;
        }
        let max_y = (screen.bottom() - size.y - margin).max(screen.top() + margin);
        let y = y.clamp(screen.top() + margin, max_y);
        let max_x = (screen.right() - size.x - margin).max(screen.left() + margin);
        let x = (anchor.center().x - size.x * 0.5).clamp(screen.left() + margin, max_x);
        return egui::pos2(x, y);
    }
    egui::pos2(
        (screen.right() - size.x - 16.0).max(screen.left() + margin),
        screen.top() + NOTIFICATION_DEFAULT_TOP,
    )
}

/// 同锚点多条通知叠放：从基准位置（控件上方）逐条向上错开，最多 32 次迭代，
/// 超出窗口顶部时一次 clamp 到 `screen.top+8`（防止 while 死循环）。
#[must_use]
pub fn stack_anchored_notification(
    mut position: egui::Pos2,
    size: egui::Vec2,
    placed: &[egui::Rect],
    screen: egui::Rect,
) -> egui::Pos2 {
    const MAX_ITERATIONS: usize = 32;
    let top_limit = screen.top() + 8.0;
    for _ in 0..MAX_ITERATIONS {
        let candidate = egui::Rect::from_min_size(position, size);
        let overlaps = placed.iter().any(|existing| existing.intersects(candidate));
        if !overlaps {
            return position;
        }
        position.y -= size.y + NOTIFICATION_ANCHOR_GAP;
        if position.y <= top_limit {
            return egui::pos2(position.x, top_limit);
        }
    }
    egui::pos2(position.x, position.y.max(top_limit))
}

/// 绘制通知浮层（ExFloatingTip：锚定触发控件；无锚点默认右上角标题栏下方）。
pub fn show_notifications(
    ctx: &egui::Context,
    notifications: &mut VecDeque<Notification>,
) -> Vec<String> {
    notifications.retain(|notification| !notification.expired());
    if notifications.is_empty() {
        return Vec::new();
    }
    // 3FUI ExFloatingTip：ESC 关闭(`:174-186`)。
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        notifications.clear();
        return Vec::new();
    }

    let theme = theme::current(ctx);
    let screen = ctx.input(|input| input.viewport_rect());
    let mut dismissed: Option<usize> = None;
    // 用户点「不再提示」的 key；点击后关闭该通知并交回调用方持久化。
    let mut suppressed_key: Option<String> = None;
    let mut default_y = screen.top() + NOTIFICATION_DEFAULT_TOP;
    let mut anchors_stack: Vec<egui::Rect> = Vec::new();

    for (index, notification) in notifications.iter().enumerate() {
        let opacity = notification.opacity();
        if opacity <= 0.001 {
            continue;
        }
        let appear = (notification.created_at.elapsed().as_secs_f32() / 0.18).clamp(0.0, 1.0);
        let slide = 12.0 * (1.0 - appear);
        let layout = notification_layout(ctx, &theme, notification);
        let mut position = notification_position(notification.anchor, layout.size, screen);
        if notification.anchor.is_none() {
            // 无锚点通知在右上角向下堆叠，避免互相遮挡。
            position.y = default_y;
            default_y += layout.size.y + NOTIFICATION_ANCHOR_GAP;
        } else {
            // 同一锚点的多条通知向上错开（有界迭代，窗口顶部一次 clamp）。
            position = stack_anchored_notification(position, layout.size, &anchors_stack, screen);
            anchors_stack.push(egui::Rect::from_min_size(position, layout.size));
        }
        position.y += slide;
        let accent = notification.level.color(&theme);
        let icon_color = egui::Color32::from_rgba_unmultiplied(
            accent.r(),
            accent.g(),
            accent.b(),
            (255.0 * opacity).round() as u8,
        );
        let body_color = theme.notification_text.gamma_multiply(opacity);
        let mut clicked = false;
        egui::Area::new(egui::Id::unique(("ffmpegfreeui-rs-notification", index)))
            .fixed_pos(position)
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(layout.size, egui::Sense::click());
                if ui.is_rect_visible(rect) {
                    let corner_radius = egui::CornerRadius::same(theme.radius_dialog);
                    let painter = ui.painter();
                    let shadow = egui::epaint::Shadow {
                        offset: [0, 4],
                        blur: 14,
                        spread: 0,
                        color: theme.shadow_popup.gamma_multiply(opacity),
                    };
                    painter.add(shadow.as_shape(rect, corner_radius));
                    painter.rect(
                        rect,
                        corner_radius,
                        theme.notification_bg.gamma_multiply(opacity),
                        egui::Stroke::new(
                            theme.tooltip_border_width,
                            theme.notification_border.gamma_multiply(opacity),
                        ),
                        egui::StrokeKind::Inside,
                    );
                    painter.galley_with_override_text_color(
                        rect.min + layout.icon_offset,
                        layout.icon.clone(),
                        icon_color,
                    );
                    painter.galley_with_override_text_color(
                        rect.min + layout.body_offset,
                        layout.body.clone(),
                        body_color,
                    );
                }
                // 「不再提示」按钮：点击后关闭通知并把 key 交回调用方持久化。
                if let (Some(button_rect), Some(_key)) = (
                    suppress_button_rect(rect, layout.suppress_button_size),
                    notification.suppress_key(),
                ) {
                    let button = ui.put(
                        button_rect,
                        egui::Button::new(
                            egui::RichText::new("不再提示")
                                .size(theme.font_small)
                                .color(theme.notification_text),
                        )
                        .frame(false)
                        .min_size(button_rect.size()),
                    );
                    if button.clicked() {
                        suppressed_key = notification.suppress_key().map(str::to_owned);
                        clicked = true;
                    }
                }
                if response.clicked() {
                    clicked = true;
                }
            });
        if clicked {
            dismissed = Some(index);
            break;
        }
    }

    if let Some(index) = dismissed {
        notifications.remove(index);
    }
    // 淡出/展开期间持续重绘。
    if notifications.iter().any(|notification| {
        notification.fading() || notification.created_at.elapsed().as_millis() < 200
    }) {
        ctx.request_repaint_after(std::time::Duration::from_millis(50));
    }
    suppressed_key.into_iter().collect()
}

/// ExOverlayMsgBox 按钮：100×32、圆角 4、普通/强调按钮 token。
///
/// 使用真正的 `egui::Button`（可获得 Tab 焦点、Enter/Space 激活），仅覆盖视觉常量。
fn modal_button(ui: &mut egui::Ui, theme: &Theme, label: &str, accent: bool) -> egui::Response {
    let (fill, hover, active, text_color, border) = if accent {
        (
            theme.modal_accent_bg,
            theme.modal_accent_hover,
            theme.modal_accent_pressed,
            theme.modal_accent_text,
            None,
        )
    } else {
        (
            theme.modal_button_bg,
            theme.modal_button_hover,
            theme.modal_button_pressed,
            theme.modal_button_text,
            Some(theme.modal_button_border),
        )
    };
    ui.scope(|ui| {
        let widgets = &mut ui.style_mut().visuals.widgets;
        for visuals in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
        ] {
            visuals.corner_radius = egui::CornerRadius::same(theme.radius_sm);
            visuals.fg_stroke = egui::Stroke::new(1.0, text_color);
        }
        widgets.inactive.bg_fill = fill;
        widgets.hovered.bg_fill = hover;
        widgets.active.bg_fill = active;
        if let Some(border) = border {
            widgets.inactive.bg_stroke = egui::Stroke::new(1.0, border);
            widgets.hovered.bg_stroke = egui::Stroke::new(1.0, border);
            widgets.active.bg_stroke = egui::Stroke::new(1.0, border);
        } else {
            widgets.inactive.bg_stroke = egui::Stroke::NONE;
            widgets.hovered.bg_stroke = egui::Stroke::NONE;
            widgets.active.bg_stroke = egui::Stroke::NONE;
        }
        let response = ui.add(
            egui::Button::new(
                egui::RichText::new(label)
                    .size(theme.font_small)
                    .color(text_color),
            )
            .min_size(egui::vec2(100.0, theme.control_height_md)),
        );
        if response.clicked() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        response
    })
    .inner
}

/// ExOverlayMsgBox 卡片（token：modal_card/border/shadow）。
fn modal_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme.modal_card)
        .stroke(egui::Stroke::new(1.0, theme.modal_border))
        .corner_radius(egui::CornerRadius::same(theme.radius_dialog))
        .inner_margin(egui::Margin::ZERO)
        .shadow(egui::epaint::Shadow {
            offset: [0, 10],
            blur: 26,
            spread: 0,
            color: theme.shadow_modal,
        })
}

/// 卡片内容（padding 28；标题 13pt Bold、正文 10pt、token 颜色）。
fn modal_content(
    ui: &mut egui::Ui,
    theme: &Theme,
    title: &str,
    title_color: egui::Color32,
    message: &str,
) {
    ui.add_space(28.0);
    ui.horizontal(|ui| {
        ui.add_space(28.0);
        ui.vertical(|ui| {
            ui.set_max_width(404.0);
            ui.label(
                egui::RichText::new(title)
                    .size(theme.font_section)
                    .strong()
                    .color(title_color),
            );
            ui.add_space(8.0);
            wrapped_label(ui, message, theme.modal_text, theme.font_body);
        });
    });
    ui.add_space(28.0);
}

/// 按钮区（token：modal_button_area、高 64 = 16+32+16；按钮 100×32、间距 8）。
fn modal_button_area(ui: &mut egui::Ui, theme: &Theme, add_buttons: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::NONE
        .fill(theme.modal_button_area)
        .inner_margin(egui::Margin::symmetric(16, 16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                add_buttons(ui);
            });
        });
}

/// 绘制确认模态（ExOverlayMsgBox 对齐：遮罩 token α180/α48、padding 28、按钮区 token）。
pub fn show_confirm_modal(ctx: &egui::Context, dialog: &ConfirmDialog) -> Option<bool> {
    let theme = theme::current(ctx);
    let entrance = overlay_entrance(
        ctx,
        "confirm",
        &format!("{}|{}", dialog.title, dialog.message),
        theme.animation_open,
    );
    let mut outcome: Option<bool> = None;
    let modal = egui::Modal::new(egui::Id::unique("ffmpegfreeui-rs-confirm"))
        .frame(modal_frame(&theme))
        .backdrop_color(theme.modal_backdrop.gamma_multiply(entrance))
        .show(ctx, |ui| {
            ui.set_opacity(entrance);
            ui.set_width(460.0);
            modal_content(
                ui,
                &theme,
                &dialog.title,
                theme.modal_title,
                &dialog.message,
            );
            modal_button_area(ui, &theme, |ui| {
                if modal_button(ui, &theme, &dialog.confirm_text, true).clicked() {
                    outcome = Some(true);
                }
                ui.add_space(8.0);
                if modal_button(ui, &theme, &dialog.cancel_text, false).clicked() {
                    outcome = Some(false);
                }
            });
        });
    if modal.backdrop_response.clicked() {
        outcome = Some(false);
    }
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        outcome = Some(false);
    }
    outcome
}

/// Critical 错误模态：阻塞式遮罩 + 标题/正文 + 单个「确定」按钮。
///
/// 返回 `Some(true)`（点击确定）/`Some(false)`（Esc/点击遮罩）/`None`（未关闭）。
/// 文案全部来自调用方([`ErrorDialog`])，UI 不硬编码错误内容。
#[must_use]
pub fn show_error_modal(ctx: &egui::Context, dialog: &ErrorDialog) -> Option<bool> {
    let theme = theme::current(ctx);
    let entrance = overlay_entrance(
        ctx,
        "error",
        &format!("{}|{}", dialog.title, dialog.message),
        theme.animation_open,
    );
    let mut outcome: Option<bool> = None;
    let modal = egui::Modal::new(egui::Id::unique("ffmpegfreeui-rs-error-modal"))
        .frame(modal_frame(&theme))
        .backdrop_color(theme.modal_backdrop.gamma_multiply(entrance))
        .show(ctx, |ui| {
            ui.set_opacity(entrance);
            ui.set_width(460.0);
            modal_content(ui, &theme, &dialog.title, theme.error, &dialog.message);
            modal_button_area(ui, &theme, |ui| {
                if modal_button(ui, &theme, &dialog.confirm_text, true).clicked() {
                    outcome = Some(true);
                }
            });
        });
    if modal.backdrop_response.clicked() {
        outcome = Some(false);
    }
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        outcome = Some(false);
    }
    outcome
}

/// 绘制信息模态（`-test` 的「哔哔」；单「确定」，标题用强调色与 Critical 错误区分）。
///
/// 3FUI `功能/启动参数响应_v6.vb:43-44` 用 `MsgBox（"哔哔", MsgBoxStyle.Information）`：
/// 阻塞式信息框，因此这里用模态而不是浮动通知。
pub fn show_message_modal(ctx: &egui::Context, dialog: &MessageDialog) -> Option<bool> {
    let theme = theme::current(ctx);
    let entrance = overlay_entrance(
        ctx,
        "message",
        &format!("{}|{}", dialog.title, dialog.message),
        theme.animation_open,
    );
    let mut outcome: Option<bool> = None;
    let modal = egui::Modal::new(egui::Id::unique("ffmpegfreeui-rs-message-modal"))
        .frame(modal_frame(&theme))
        .backdrop_color(theme.modal_backdrop.gamma_multiply(entrance))
        .show(ctx, |ui| {
            ui.set_opacity(entrance);
            ui.set_width(460.0);
            modal_content(ui, &theme, &dialog.title, theme.accent, &dialog.message);
            modal_button_area(ui, &theme, |ui| {
                if modal_button(ui, &theme, &dialog.confirm_text, true).clicked() {
                    outcome = Some(true);
                }
            });
        });
    if modal.backdrop_response.clicked() {
        outcome = Some(false);
    }
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        outcome = Some(false);
    }
    outcome
}

/// 报错新手引导模态：标题/正文 + 3 个免打扰档 + 关闭（3FUI `编码队列新手提示_v6`）。
///
/// 返回 `Some(choice)`（用户选择）或 `None`（本帧未关闭）；Esc/点击遮罩按「关闭」处理。
/// 模态只阻塞 UI 交互，不阻塞队列；免打扰持久化由调用方负责。
#[must_use]
pub fn show_error_guide_modal(
    ctx: &egui::Context,
    guide: &ErrorGuide,
) -> Option<NoticeSnoozeChoice> {
    let theme = theme::current(ctx);
    let entrance = overlay_entrance(
        ctx,
        "error-guide",
        &format!("{}|{}", guide.title, guide.message),
        theme.animation_open,
    );
    let mut outcome: Option<NoticeSnoozeChoice> = None;
    let modal = egui::Modal::new(egui::Id::unique("ffmpegfreeui-rs-error-guide-modal"))
        .frame(modal_frame(&theme))
        .backdrop_color(theme.modal_backdrop.gamma_multiply(entrance))
        .show(ctx, |ui| {
            ui.set_opacity(entrance);
            ui.set_width(460.0);
            modal_content(ui, &theme, &guide.title, theme.error, &guide.message);
            modal_button_area(ui, &theme, |ui| {
                // 右到左布局：先加「关闭」→ 显示在最右；依次向左为今日/本月/永久。
                // 4×100 按钮 + 自动项间距在 460 卡片（内容 428）内刚好放得下，不再额外 add_space。
                if modal_button(ui, &theme, NoticeSnoozeChoice::Close.label(), true).clicked() {
                    outcome = Some(NoticeSnoozeChoice::Close);
                }
                if modal_button(ui, &theme, NoticeSnoozeChoice::Today.label(), false).clicked() {
                    outcome = Some(NoticeSnoozeChoice::Today);
                }
                if modal_button(ui, &theme, NoticeSnoozeChoice::ThisMonth.label(), false).clicked()
                {
                    outcome = Some(NoticeSnoozeChoice::ThisMonth);
                }
                if modal_button(ui, &theme, NoticeSnoozeChoice::Forever.label(), false).clicked() {
                    outcome = Some(NoticeSnoozeChoice::Forever);
                }
            });
        });
    if modal.backdrop_response.clicked() {
        outcome = Some(NoticeSnoozeChoice::Close);
    }
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        outcome = Some(NoticeSnoozeChoice::Close);
    }
    outcome
}

/// 浮动提示（跟随指定锚点的小卡片：最大宽 300/350、padding 10、radius 0）。
pub fn floating_tip(ctx: &egui::Context, anchor: egui::Align2, offset: egui::Vec2, text: &str) {
    let theme = theme::current(ctx);
    let entrance = overlay_entrance(ctx, "floating-tip", text, theme.animation_open);
    let max_width = if text.chars().count() > 24 {
        theme.tooltip_wide_max_width
    } else {
        theme.tooltip_max_width
    };
    egui::Area::new(egui::Id::unique(("ffmpegfreeui-rs-floating-tip", text)))
        .anchor(anchor, offset)
        .order(egui::Order::Tooltip)
        .interactable(false)
        .show(ctx, |ui| {
            ui.set_opacity(entrance);
            let frame = egui::Frame::NONE
                .fill(theme.floating_tip_bg)
                .stroke(egui::Stroke::new(
                    theme.tooltip_border_width,
                    theme.floating_tip_border,
                ))
                .corner_radius(egui::CornerRadius::ZERO)
                .inner_margin(egui::Margin::same(theme.tooltip_padding as i8));
            frame.show(ui, |ui| {
                ui.set_max_width(max_width);
                let job = cjk_layout_job(
                    text.to_owned(),
                    egui::FontId::proportional(theme.font_small + 0.7),
                    theme.floating_tip_text,
                    max_width - theme.tooltip_padding * 2.0,
                );
                ui.add(egui::Label::new(job));
            });
        });
}

// ---------------------------------------------------------------------------
// 二级窗口：统一样式与入场动效
// ---------------------------------------------------------------------------

/// 二级窗口统一内边距（逻辑点）。
const SECONDARY_WINDOW_MARGIN: i8 = 12;
/// 二级窗口标题栏上下内边距（逻辑点）。
const SECONDARY_WINDOW_TITLE_MARGIN_Y: i8 = 6;
/// 二级窗口入场时长（秒）：淡入 + 纵向滑入。
const SECONDARY_WINDOW_ENTRANCE_SECONDS: f32 = 0.15;
/// 二级窗口入场纵向位移（逻辑点）。
const SECONDARY_WINDOW_SLIDE: f32 = 8.0;

/// 二级窗口入场进度（纯函数；ease-out cubic，返回 0..=1）。
///
/// - `elapsed`：窗口可见后的秒数（非有限值按 0 处理）；
/// - `duration`：入场时长；非有限值或 ≤0 视为“无动画”，直接返回 1
///   （`theme.animations=false` 时按 0 时长调用，即立即完成）。
#[must_use]
pub fn secondary_window_progress(elapsed: f32, duration: f32) -> f32 {
    if !duration.is_finite() || duration <= 0.0 {
        return 1.0;
    }
    let elapsed = if elapsed.is_finite() { elapsed } else { 0.0 };
    let t = (elapsed / duration).clamp(0.0, 1.0);
    let remaining = 1.0 - t;
    1.0 - remaining * remaining * remaining
}

/// 二级窗口入场状态（已入场时长 + 滑入偏移）。
#[derive(Debug, Clone, Copy)]
struct SecondaryWindowEntrance {
    /// 窗口可见后的秒数。
    elapsed: f32,
    /// 纵向滑入偏移（逻辑点；完成时为 0）。
    offset_y: f32,
}

/// 计算二级窗口入场状态。
///
/// 淡入由 egui `Area` 自带（同一套“上一帧该层是否可见”的判定），这里负责纵向滑入与
/// “是否仍在入场”（用于把 `Area` 淡入时长对齐到 0.15s）。`ctx.data` 以窗口 id 记录
/// 首次可见时间：窗口关闭后 `visible_last_frame` 变 false，再次打开会重新播放入场；
/// eframe 静止时长时间无帧不会误判为重开。
fn secondary_window_entrance(ctx: &egui::Context, id: egui::Id) -> SecondaryWindowEntrance {
    let theme = theme::current(ctx);
    if !theme.animations {
        return SecondaryWindowEntrance {
            elapsed: f32::INFINITY,
            offset_y: 0.0,
        };
    }
    let layer_id = egui::LayerId::new(egui::Order::Middle, id);
    let visible_last_frame = ctx.memory(|memory| memory.areas().visible_last_frame(&layer_id));
    let now = ctx.input(|input| input.time);
    let start_id = id.with("ffmpegfreeui-rs-secondary-window-entrance");
    let started_at = ctx.data_mut(|data| match data.get_temp::<f64>(start_id) {
        Some(started_at) if visible_last_frame => started_at,
        _ => {
            data.insert_temp(start_id, now);
            now
        }
    });
    let elapsed = (now - started_at) as f32;
    let progress = secondary_window_progress(elapsed, SECONDARY_WINDOW_ENTRANCE_SECONDS);
    if progress < 1.0 {
        // 入场期间主动请求续帧：主界面静止时 eframe/egui 默认不重绘。
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
    SecondaryWindowEntrance {
        elapsed,
        offset_y: (1.0 - progress) * SECONDARY_WINDOW_SLIDE,
    }
}

/// 二级窗口统一 Frame：主题 window fill/边框/圆角/阴影 + 统一内边距。
///
/// 取色与 egui 全局窗口保持一致（`Theme::apply` 写入的
/// `window_fill`/`window_stroke`/`window_corner_radius`/`window_shadow` 同源 token），
/// 让任务日志/查看参数/滤镜弹窗/教程/质量评测图表等二级窗口外观统一。
fn secondary_window_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme.dropdown_bg)
        .stroke(egui::Stroke::new(1.0, theme.window_border))
        .corner_radius(egui::CornerRadius::same(theme.radius_dialog))
        .inner_margin(egui::Margin::same(SECONDARY_WINDOW_MARGIN))
        .shadow(egui::epaint::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: theme.shadow_window,
        })
}

/// 二级窗口标题栏 Frame：与窗口同底色，统一标题内边距（字号/颜色在
/// [`SecondaryWindow::show`] 中按 `font_heading`/`text` 统一）。
fn secondary_window_title_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme.dropdown_bg)
        .inner_margin(egui::Margin::symmetric(
            SECONDARY_WINDOW_MARGIN,
            SECONDARY_WINDOW_TITLE_MARGIN_Y,
        ))
}

/// 二级窗口构建器：统一 Frame / 尺寸 / 折叠策略 + 入场动效。
///
/// 用 egui 原生 `Window` 实现（不复制 LakeUI）：
/// - Frame：主题 window fill/边框/圆角/阴影 + 统一内边距；标题字号/颜色统一；
/// - 尺寸：固定尺寸或默认/最小尺寸；默认可缩放（按窗口需要关闭）；
/// - 折叠：统一禁用（二级窗口没有折叠语义，标题栏不出现折叠三角）；
/// - 入场：首次可见时淡入(egui `Area`)+ 0.15s 纵向滑入 8px；`theme.animations=false`
///   时立即完成；滑入只平移绘制/命中坐标，不改变布局矩形，结束后布局稳定。
pub struct SecondaryWindow<'a> {
    title: String,
    id: egui::Id,
    open: Option<&'a mut bool>,
    fixed_size: Option<egui::Vec2>,
    default_size: Option<egui::Vec2>,
    min_size: Option<egui::Vec2>,
    resizable: bool,
    anchor: Option<(egui::Align2, egui::Vec2)>,
}

/// 创建二级窗口构建器；`id` 必须全局唯一且稳定（用作窗口 id 与入场动画 id）。
#[must_use]
pub fn secondary_window(id: egui::Id, title: impl Into<String>) -> SecondaryWindow<'static> {
    SecondaryWindow {
        title: title.into(),
        id,
        open: None,
        fixed_size: None,
        default_size: None,
        min_size: None,
        resizable: true,
        anchor: None,
    }
}

impl<'a> SecondaryWindow<'a> {
    /// 标题栏关闭按钮(`Window::open`)；`*open == false` 时不显示窗口。
    #[must_use]
    pub fn open(mut self, open: &'a mut bool) -> Self {
        self.open = Some(open);
        self
    }

    /// 固定外框尺寸（含内边距/标题栏；不可缩放窗口用）。
    #[must_use]
    pub fn fixed_size(mut self, size: impl Into<egui::Vec2>) -> Self {
        self.fixed_size = Some(size.into());
        self
    }

    /// 默认外框尺寸（可缩放窗口用）。
    #[must_use]
    pub fn default_size(mut self, size: impl Into<egui::Vec2>) -> Self {
        self.default_size = Some(size.into());
        self
    }

    /// 最小外框尺寸（可缩放窗口用）。
    #[must_use]
    pub fn min_size(mut self, size: impl Into<egui::Vec2>) -> Self {
        self.min_size = Some(size.into());
        self
    }

    /// 是否允许拖拽缩放（默认 `true`）。
    #[must_use]
    pub fn resizable(mut self, resizable: bool) -> Self {
        self.resizable = resizable;
        self
    }

    /// 锚定到窗口内某点（居中类确认/弹窗用）。
    #[must_use]
    pub fn anchor(mut self, align: egui::Align2, offset: impl Into<egui::Vec2>) -> Self {
        self.anchor = Some((align, offset.into()));
        self
    }

    /// 渲染窗口；返回 `None` 表示窗口处于关闭状态（或正在淡出结束）。
    pub fn show<R>(
        self,
        ctx: &egui::Context,
        add_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> Option<egui::InnerResponse<Option<R>>> {
        let theme = theme::current(ctx);
        let entrance = secondary_window_entrance(ctx, self.id);
        // egui `Area` 的淡入时长固定取全局 `animation_time`（主题为 0.2s）。入场期间临时
        // 对齐到二级窗口入场时长，使淡入与滑入同时完成；show 后立即恢复，不影响同帧后续
        // 控件。动画关闭时 `animation_time == 0`，不进入该分支（`Area` 淡入瞬时完成）。
        let animation_time = ctx.global_style().animation_time;
        let restore_animation_time = if entrance.elapsed < animation_time {
            ctx.global_style_mut(|style| style.animation_time = SECONDARY_WINDOW_ENTRANCE_SECONDS);
            Some(animation_time)
        } else {
            None
        };

        let title = egui::RichText::new(self.title)
            .size(theme.font_heading)
            .color(theme.text);
        let mut window = egui::Window::new(title)
            .id(self.id)
            .collapsible(false)
            .resizable(self.resizable)
            .frame(secondary_window_frame(&theme))
            .title_frame(secondary_window_title_frame(&theme));
        if let Some(open) = self.open {
            window = window.open(open);
        }
        match self.fixed_size {
            Some(size) => window = window.fixed_size(size),
            None => {
                if let Some(size) = self.default_size {
                    window = window.default_size(size);
                }
                if let Some(size) = self.min_size {
                    window = window.min_size(size);
                }
            }
        }
        if let Some((align, offset)) = self.anchor {
            window = window.anchor(align, offset);
        }

        // 滑入只平移该层的绘制/命中坐标（层变换），不改变窗口布局矩形：动画结束后稳定。
        let layer_id = egui::LayerId::new(egui::Order::Middle, self.id);
        ctx.set_transform_layer(
            layer_id,
            egui::emath::TSTransform::from_translation(egui::vec2(0.0, entrance.offset_y)),
        );
        let response = window.show(ctx, add_contents);
        if entrance.offset_y <= f32::EPSILON || response.is_none() {
            ctx.set_transform_layer(layer_id, egui::emath::TSTransform::IDENTITY);
        }
        if let Some(previous) = restore_animation_time {
            ctx.global_style_mut(|style| style.animation_time = previous);
        }
        response
    }
}

/// 快捷过滤辅助：返回常量 `true`（占位，保持 API 稳定给页面用）。
#[must_use]
pub fn matches_filter(filter: &str, title: &str) -> bool {
    nav_filter_matches(filter, title)
}

/// 表单「文字 ↔ 控件」水平间距记录器（**仅测试路径**）。
///
/// 目的：把「提示文字与框的间距」从人眼审查截图变成 headless 断言。控件在渲染时把
/// 「左侧文字右边界」和「右侧控件左边界」记进线程局部槽位，测试即可断言
/// `control_left - text_right == FORM_LABEL_GAP ± 0.5`（[`super::FORM_LABEL_GAP`]）。
///
/// 未启用时所有钩子只做一次布尔检查，不影响正常渲染；`enable` 返回的守卫在 `Drop`
/// 时关闭记录（测试 panic 也不会把记录器泄漏给后续用例）。
#[cfg(test)]
pub(crate) mod form_metrics {
    use std::cell::{Cell, RefCell};

    /// 一次记录到的水平间距（逻辑点）。
    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct GapRecord {
        /// 记录种类：`labeled_row` / `checkbox` / `switch`。
        pub(crate) kind: &'static str,
        /// 文字标识（行标签 / 复选框文案 / 开关文案）。
        pub(crate) label: String,
        /// 左侧文字右边界。
        pub(crate) text_right: f32,
        /// 右侧控件左边界。
        pub(crate) control_left: f32,
    }

    impl GapRecord {
        /// 实测间距（控件左边界 − 文字右边界）。
        pub(crate) fn gap(&self) -> f32 {
            self.control_left - self.text_right
        }
    }

    thread_local! {
        static ENABLED: Cell<bool> = const { Cell::new(false) };
        static RECORDS: RefCell<Vec<GapRecord>> = const { RefCell::new(Vec::new()) };
    }

    /// 记录启用守卫：`Drop` 时关闭记录器。
    pub(crate) struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            ENABLED.with(|enabled| enabled.set(false));
        }
    }

    /// 启用本线程的记录器并清空旧记录。
    pub(crate) fn enable() -> Guard {
        RECORDS.with(|records| records.borrow_mut().clear());
        ENABLED.with(|enabled| enabled.set(true));
        Guard
    }

    /// 当前线程是否正在记录。
    #[inline]
    fn is_enabled() -> bool {
        ENABLED.with(Cell::get)
    }

    /// 取走本次记录（取出后清空）。
    pub(crate) fn take() -> Vec<GapRecord> {
        RECORDS.with(|records| std::mem::take(&mut *records.borrow_mut()))
    }

    fn push(kind: &'static str, label: String, text_right: f32, control_left: f32) {
        // NaN/inf：控件没渲染出内容时 `min_rect` 可能是空矩形，跳过避免误判。
        if !text_right.is_finite() || !control_left.is_finite() {
            return;
        }
        RECORDS.with(|records| {
            records.borrow_mut().push(GapRecord {
                kind,
                label,
                text_right,
                control_left,
            });
        });
    }

    /// 记录一行 [`super::labeled_row`] 的「标签右边界 → 控件左边界」。
    pub(crate) fn record_row(label: impl FnOnce() -> String, text_right: f32, control_left: f32) {
        if is_enabled() {
            push("labeled_row", label(), text_right, control_left);
        }
    }

    /// 记录一行 [`super::inline_label`] 的「常驻短标签右边界 → 控件左边界」。
    pub(crate) fn record_inline_row(
        label: impl FnOnce() -> String,
        text_right: f32,
        control_left: f32,
    ) {
        if is_enabled() {
            push("inline_label", label(), text_right, control_left);
        }
    }

    /// 记录复选框的「方框右边界 → 文字左边界」。
    pub(crate) fn record_checkbox(label: impl FnOnce() -> String, box_right: f32, text_left: f32) {
        if is_enabled() {
            push("checkbox", label(), box_right, text_left);
        }
    }

    /// 记录开关的「文字右边界 → 轨道左边界」。
    pub(crate) fn record_switch(label: impl FnOnce() -> String, text_right: f32, track_left: f32) {
        if is_enabled() {
            push("switch", label(), text_right, track_left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_color_interpolates_endpoints_and_midpoint() {
        let from = egui::Color32::from_rgba_unmultiplied(0, 10, 20, 255);
        let to = egui::Color32::from_rgba_unmultiplied(100, 110, 120, 255);
        assert_eq!(blend_color(from, to, 0.0), from);
        assert_eq!(blend_color(from, to, 1.0), to);
        assert_eq!(
            blend_color(from, to, 0.5),
            egui::Color32::from_rgba_unmultiplied(50, 60, 70, 255)
        );
        // 越界 t 被夹取，不会产生异常颜色。
        assert_eq!(blend_color(from, to, -1.0), from);
        assert_eq!(blend_color(from, to, 2.0), to);
    }

    #[test]
    fn overlay_entrance_stays_visible_while_called_every_frame() {
        // 回归：旧实现“距 start >0.8s 就重置”会在模态持续显示时每帧把 alpha 拉回 0，
        // 导致错误弹窗一直闪烁。连续调用时 alpha 必须单调到 1 并保持。
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut values = Vec::new();
        for time in [0.0, 0.05, 0.15, 0.30, 0.60, 0.90, 1.50, 2.50] {
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                values.push(overlay_entrance(
                    ui.ctx(),
                    "test-modal",
                    "same-signature",
                    0.18,
                ));
            });
            output.textures_delta.clear();
        }
        assert!(
            values.windows(2).all(|pair| pair[1] + 1e-4 >= pair[0]),
            "入场进度不应回退：{values:?}"
        );
        assert!(
            *values.last().expect("至少一帧") > 0.999,
            "持续显示的模态最终应完全可见：{values:?}"
        );
    }

    #[test]
    fn spinner_helper_runs_and_requests_repaint_after() {
        let ctx = egui::Context::default();
        let mut called = false;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let response = spinner(ui);
            called = response.rect.is_positive();
        });
        output.textures_delta.clear();
        assert!(called, "spinner helper 应返回有效布局响应");
    }

    #[test]
    fn param_slider_spec_parses_clamps_and_formats_like_3fui() {
        // 3FUI 平滑断层阈值：0.00003~0.5、默认 0.02、小数位 3、步长 0.001。
        let spec = ParamSliderSpec::new(0.00003, 0.5, 0.02, 3, 0.001);
        assert_eq!(spec.parse_or_default(""), 0.02);
        assert_eq!(spec.parse_or_default("0.035"), 0.035);
        // 越界按范围夹取（旧实现回退默认值，用户输入 16 会变回 0.02）。
        assert_eq!(spec.parse_or_default("16"), 0.5);
        assert_eq!(spec.parse_or_default("0.56"), 0.5);
        assert_eq!(spec.parse_or_default("-1"), 0.00003);
        assert_eq!(spec.parse_or_default("垃圾"), 0.02);
        assert_eq!(spec.format(0.02), "0.020");
        // 写回保留原始精度：0.00003 不能先写成 0.000 再被判越界。
        assert_eq!(spec.format(0.00003), "0.00003");
        assert_eq!(spec.format(0.0), "0.00003");
        assert_eq!(spec.format(0.56), "0.500");
        assert_eq!(spec.parse_or_default(&spec.format(0.00003)), 0.00003);
        assert_eq!(spec.parse_or_default(&spec.format(0.0354)), 0.0354);
        assert_eq!(spec.default_text(), "0.020");
        assert!(spec.is_adjustable());

        // 3FUI 降噪色度时间强度：0~12、默认 4.5、小数位 1、步长 0.1。
        let decimal = ParamSliderSpec::new(0.0, 12.0, 4.5, 1, 0.1);
        assert_eq!(decimal.parse_or_default("6"), 6.0);
        assert_eq!(decimal.parse_or_default("16"), 12.0);
        assert_eq!(decimal.format(4.5), "4.5");
        assert_eq!(decimal.format(-2.0), "0.0");
        // 浮点步进噪声不应写回成 4.500000000000001。
        assert_eq!(decimal.format(4.500000000000001), "4.5");

        // 3FUI 胶片颗粒种子：-1~2147483647、整数、固定默认 -1。
        let integer = ParamSliderSpec::new(-1.0, 2_147_483_647.0, -1.0, 0, 1.0);
        assert_eq!(integer.parse_or_default(""), -1.0);
        assert_eq!(integer.format(2147483647.0), "2147483647");
        assert_eq!(integer.format(-1.0), "-1");
        assert_eq!(integer.default_text(), "-1");

        // 3FUI `最大值 = 最小值` 时滑块禁用（libplacebo 固定 true）。
        let fixed = ParamSliderSpec::new(1.0, 1.0, 1.0, 0, 1.0);
        assert!(!fixed.is_adjustable());
        assert_eq!(fixed.format(1.0), "1");
    }

    #[test]
    fn param_slider_spec_round_trips_boundary_values() {
        // 拖动到最小端后 UI 显示（3 位）、预设文本（完整精度）、命令值一致。
        let spec = ParamSliderSpec::new(0.00003, 0.5, 0.02, 3, 0.001);
        let stored = spec.format(spec.min);
        assert_eq!(stored, "0.00003");
        assert_eq!(spec.parse_or_default(&stored), spec.min);
        assert_eq!(spec.round(spec.min), 0.0); // UI 显示按小数位
                                               // 范围边界格式化后仍可逆。
        for value in [spec.min, 0.02, 0.5] {
            let text = spec.format(value);
            let parsed = spec.parse_or_default(&text);
            assert!(
                (parsed - value).abs() < 1e-12,
                "值 {value} 经 {text} 往返后变为 {parsed}"
            );
        }
    }

    /// 渲染一帧参数滑块行并返回（行矩形, 文本）。
    fn run_param_slider_row(
        ctx: &egui::Context,
        value: &mut String,
        spec: ParamSliderSpec,
        events: Vec<egui::Event>,
    ) -> (egui::Rect, Vec<(String, egui::Color32)>) {
        let mut rect = egui::Rect::NOTHING;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(720.0, 300.0),
            )),
            events,
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let response = param_slider_row(ui, "param-row-interaction", value, spec, "测试参数");
            rect = response.response.rect;
        });
        let texts = collect_text_colors(&output);
        output.textures_delta.clear();
        (rect, texts)
    }

    #[test]
    fn param_slider_row_drag_to_min_keeps_full_precision() {
        let ctx = egui::Context::default();
        let spec = ParamSliderSpec::new(0.00003, 0.5, 0.02, 3, 0.001);
        let mut value = "0.02".to_owned();
        let (rect, _) = run_param_slider_row(&ctx, &mut value, spec, Vec::new());
        assert!(rect.width() > 100.0, "参数行应有布局矩形：{rect:?}");

        // 第一帧按下滑块最左端（拖动到最小端）。
        let pos = egui::pos2(rect.left() + 2.0, rect.max.y - 8.0);
        let (_, _) = run_param_slider_row(
            &ctx,
            &mut value,
            spec,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        assert_eq!(value, "0.00003", "拖动到最小端应写回完整精度");
        // 释放后重新渲染：预设保持 0.00003，界面按 3 位显示 0.000。
        let (_, texts) = run_param_slider_row(
            &ctx,
            &mut value,
            spec,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert_eq!(value, "0.00003");
        assert!(
            texts.iter().any(|(text, _)| text == "0.000"),
            "最小端应按小数位显示 0.000，实际文本：{texts:?}"
        );
    }

    #[test]
    fn param_slider_row_input_commits_full_precision_text() {
        let ctx = egui::Context::default();
        let spec = ParamSliderSpec::new(0.00003, 0.5, 0.02, 3, 0.001);
        let mut value = "0.02".to_owned();
        let (rect, _) = run_param_slider_row(&ctx, &mut value, spec, Vec::new());

        // 点击右侧数值框进入编辑（点击后全选旧文本）。
        let pos = egui::pos2(rect.right() - 40.0, rect.max.y - 8.0);
        let (_, _) = run_param_slider_row(
            &ctx,
            &mut value,
            spec,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        // 等一帧让 DragValue 进入文本编辑模式。
        let (_, _) = run_param_slider_row(&ctx, &mut value, spec, Vec::new());
        // 输入最小端点后回车提交。
        let (_, _) = run_param_slider_row(
            &ctx,
            &mut value,
            spec,
            vec![egui::Event::Text("0.00003".to_owned())],
        );
        let (_, _) = run_param_slider_row(
            &ctx,
            &mut value,
            spec,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        assert_eq!(value, "0.00003", "输入提交应保留原始精度");
        // 提交后下一帧退出编辑态，数值框按 3 位显示（预设仍保留完整精度）。
        let (_, texts) = run_param_slider_row(&ctx, &mut value, spec, Vec::new());
        assert!(
            texts.iter().any(|(text, _)| text == "0.000"),
            "数值框应按 3 位显示 0.000，实际文本：{texts:?}"
        );
    }

    #[test]
    fn combo_display_text_handles_empty() {
        assert_eq!(combo_display_text(""), EMPTY_LABEL);
        assert_eq!(combo_display_text("  "), EMPTY_LABEL);
        assert_eq!(combo_display_text("libsvtav1"), "libsvtav1");
    }

    #[test]
    fn popup_selected_item_text_uses_opaque_dropdown_token() {
        // egui 0.37 用 `selection.stroke` 作为选中项文字色；NONE 会置透明。
        for theme in [Theme::dark(), Theme::light()] {
            let mut observed = None;
            let ctx = egui::Context::default();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.scope(|ui| {
                    apply_popup_item_visuals(ui, &theme);
                    let response = ui.selectable_label(true, "Alpha");
                    let visuals = ui.style().interact_selectable(&response, true);
                    observed = Some((visuals.fg_stroke.color, visuals.weak_bg_fill));
                });
            });
            output.textures_delta.clear();
            let (text_color, bg) = observed.expect("应记录选中项视觉");
            assert_eq!(text_color, theme.dropdown_selected_text);
            assert!(text_color.a() > 0, "下拉选中项文字不能透明");
            assert_eq!(bg, theme.dropdown_item_selected);
        }
    }

    #[test]
    fn cjk_layout_prefers_word_boundaries_for_latin_tokens() {
        // break_anywhere=true 会把 `fps` / `V0 NEG` 等拉丁 token 从中间拆开。
        // 这里用默认拉丁字体验证：多种窄宽下换行只发生在词边界，不产生半个单词。
        let ctx = egui::Context::default();
        let text = "alpha beta fps gamma delta epsilon";
        let tokens: Vec<&str> = text.split_whitespace().collect();
        for width in [40.0_f32, 50.0, 60.0, 80.0, 100.0] {
            let mut rows: Vec<String> = Vec::new();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let job = cjk_layout_job(
                    text,
                    egui::FontId::proportional(12.0),
                    egui::Color32::WHITE,
                    width,
                );
                assert!(!job.wrap.break_anywhere, "CJK layout 不应启用任意字符换行");
                let galley = ui.painter().layout_job(job);
                rows = galley
                    .rows
                    .iter()
                    .map(|row| row.glyphs.iter().map(|glyph| glyph.chr).collect())
                    .collect();
            });
            output.textures_delta.clear();
            for row in &rows {
                for word in row.split_whitespace() {
                    assert!(
                        tokens.contains(&word),
                        "宽度 {width} 下词被拆开：{row:?}（完整行 {rows:?}）"
                    );
                }
            }
        }
    }

    #[test]
    fn opened_combo_selected_item_text_is_visible_headless() {
        let theme = Theme::light();
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let mut selected = "Beta".to_owned();
        let items = ["Alpha", "Beta", "Gamma"];
        let mut combo_rect = None;
        let mut texts: Vec<(String, egui::Color32)> = Vec::new();
        for frame in 0..4 {
            let events = if frame == 2 {
                let pos = combo_rect.expect("第一帧应拿到下拉框矩形");
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::default(),
                    },
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::default(),
                    },
                ]
            } else {
                Vec::new()
            };
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640.0, 480.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let response =
                    combo_field(ui, "popup-visibility", &mut selected, &items, 200.0, None);
                combo_rect = Some(response.response.rect.center());
            });
            texts = collect_text_colors(&output);
            output.textures_delta.clear();
        }
        let beta: Vec<_> = texts.iter().filter(|(text, _)| text == "Beta").collect();
        assert!(
            beta.len() >= 2,
            "打开下拉后应同时出现框内选中值与弹层选中项，实际文本：{texts:?}"
        );
        for (text, color) in &beta {
            assert!(
                color.a() > 0,
                "打开下拉后选中项「{text}」文字透明（selection.stroke=NONE 回归）：{texts:?}"
            );
        }
    }

    #[test]
    fn columns_constructors() {
        let fixed = TableColumn::fixed("状态", 80.0);
        assert_eq!(fixed.width, ColumnWidth::Fixed(80.0));
        let initial = TableColumn::initial("任务名称", 200.0);
        assert_eq!(initial.width, ColumnWidth::Initial(200.0));
        let remainder = TableColumn::remainder("备注").tooltip("说明");
        assert_eq!(remainder.width, ColumnWidth::Remainder);
        assert_eq!(remainder.tooltip, Some("说明"));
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
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// 收集本帧文本及其实际颜色(fallback/override)。
    fn collect_text_colors(output: &egui::FullOutput) -> Vec<(String, egui::Color32)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Color32)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let color = text.override_text_color.unwrap_or(text.fallback_color);
                    out.push((text.galley.text().to_owned(), color));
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
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn anchored_stack_is_bounded_and_stays_on_screen() {
        // 同一锚点 40 条高卡片(60px)在 300px 高窗口：旧 while 会死循环，新实现有界且不出屏。
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 320.0));
        let anchor = egui::Rect::from_min_size(egui::pos2(400.0, 20.0), egui::vec2(200.0, 30.0));
        let size = egui::vec2(300.0, 60.0);
        let mut placed: Vec<egui::Rect> = Vec::new();
        for _ in 0..40 {
            let base = notification_position(Some(anchor), size, screen);
            let pos = stack_anchored_notification(base, size, &placed, screen);
            assert!(pos.y >= screen.top() + 8.0, "通知越出窗口顶部：{pos:?}");
            assert!(
                pos.y + size.y <= screen.bottom() + 0.5,
                "通知越出窗口底部：{pos:?}"
            );
            placed.push(egui::Rect::from_min_size(pos, size));
        }
    }

    #[test]
    fn notification_position_anchors_above_control_and_clamps() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
        let anchor = egui::Rect::from_min_size(egui::pos2(400.0, 300.0), egui::vec2(200.0, 32.0));
        let size = egui::vec2(300.0, 60.0);
        let pos = notification_position(Some(anchor), size, screen);
        assert!(
            (pos.y - (300.0 - 8.0 - 60.0)).abs() < 0.5,
            "应贴控件上方：{pos:?}"
        );
        assert!((pos.x - (500.0 - 150.0)).abs() < 0.5, "应水平居中：{pos:?}");
        // 上方空间不足 → 翻转到控件下方。
        let top_anchor =
            egui::Rect::from_min_size(egui::pos2(400.0, 10.0), egui::vec2(200.0, 32.0));
        let pos = notification_position(Some(top_anchor), size, screen);
        assert_eq!(pos.y, 10.0 + 32.0 + 8.0, "应翻转到下方：{pos:?}");
        // 右边缘 clamp 到窗口内。
        let right_anchor =
            egui::Rect::from_min_size(egui::pos2(950.0, 300.0), egui::vec2(40.0, 32.0));
        let pos = notification_position(Some(right_anchor), size, screen);
        assert!(
            pos.x + size.x <= screen.right() - 8.0 + 0.5,
            "应 clamp 到窗口内：{pos:?}"
        );
        // 无锚点：默认右上角标题栏下方。
        let pos = notification_position(None, size, screen);
        assert_eq!(pos.y, 42.0);
        assert!((pos.x - (1000.0 - 300.0 - 16.0)).abs() < 0.5);
    }

    #[test]
    fn notification_escape_closes_all() {
        let ctx = egui::Context::default();
        let mut notifications = std::collections::VecDeque::new();
        notifications.push_back(crate::events::Notification::new(
            crate::events::NotificationLevel::Info,
            "已复制命令行",
        ));
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..egui::RawInput::default()
        };
        let output = ctx.run_ui(input, |ui| {
            let _ = show_notifications(ui.ctx(), &mut notifications);
        });
        output.drop_without_applying_deltas();
        assert!(notifications.is_empty(), "ESC 应关闭全部通知");
    }

    /// 渲染可抑制通知（跳过出现动画/淡出），返回若干帧后的绘制文本与点击结果。
    fn render_and_click_notification(
        notification: crate::events::Notification,
        pos: egui::Pos2,
        screen: egui::Rect,
    ) -> (
        Vec<String>,
        Vec<String>,
        std::collections::VecDeque<crate::events::Notification>,
    ) {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("字体预热");
        });
        warmup.textures_delta.clear();
        let mut notifications = std::collections::VecDeque::new();
        notifications.push_back(notification);
        let mut texts = Vec::new();
        let mut suppressed: Vec<String> = Vec::new();
        // 前 3 帧仅渲染（egui Area 首帧布局，第 2/3 帧才产出绘制形状），第 4 帧移动指针、
        // 第 5 帧按下、第 6 帧抬起完成一次点击（与真实交互帧序一致）。
        for frame in 0..6 {
            let events = match frame {
                0 | 1 => Vec::new(),
                2 => Vec::new(),
                3 => vec![egui::Event::PointerMoved(pos)],
                4 => vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                }],
                _ => vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                }],
            };
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                suppressed = show_notifications(ui.ctx(), &mut notifications);
            });
            if frame == 2 {
                texts = collect_texts(&output);
            }
            output.textures_delta.clear();
        }
        (texts, suppressed, notifications)
    }

    /// 可「不再提示」通知显示按钮；点击按钮关闭通知并把 key 返回调用方。
    #[test]
    fn notification_suppress_button_returns_key_and_closes() {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("字体预热");
        });
        warmup.textures_delta.clear();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
        let mut notification = crate::events::Notification::new(
            crate::events::NotificationLevel::Info,
            "提示：可直接把文件拖进窗口加入准备文件列表。",
        )
        .with_suppress_key("notice.prepare.drag_hint");
        notification.created_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
        notification.ttl = std::time::Duration::from_secs(60);
        notification.fade = std::time::Duration::from_millis(400);
        let layout = notification_layout(&ctx, &theme, &notification);
        let card = egui::Rect::from_min_size(
            notification_position(None, layout.size, screen),
            layout.size,
        );
        let button_rect =
            suppress_button_rect(card, layout.suppress_button_size).expect("应有「不再提示」按钮");
        let button_center = button_rect.center();

        let (texts, suppressed, notifications) =
            render_and_click_notification(notification, button_center, screen);
        assert!(
            texts.iter().any(|text| text == "不再提示"),
            "可抑制通知应渲染「不再提示」按钮：{texts:#?}"
        );
        assert_eq!(suppressed, vec!["notice.prepare.drag_hint".to_owned()]);
        assert!(notifications.is_empty(), "点击「不再提示」后应关闭该通知");
    }

    /// 普通通知无「不再提示」按钮；点击卡片关闭行为保持不变（回归）。
    #[test]
    fn plain_notification_click_closes_without_suppress_key() {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("字体预热");
        });
        warmup.textures_delta.clear();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
        let mut notification = crate::events::Notification::new(
            crate::events::NotificationLevel::Info,
            "已复制命令行",
        );
        notification.created_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
        notification.ttl = std::time::Duration::from_secs(60);
        notification.fade = std::time::Duration::from_millis(400);
        let layout = notification_layout(&ctx, &theme, &notification);
        assert!(
            layout.suppress_button_size.is_none(),
            "普通通知不应预留「不再提示」按钮"
        );
        let card = egui::Rect::from_min_size(
            notification_position(None, layout.size, screen),
            layout.size,
        );
        let (texts, suppressed, notifications) =
            render_and_click_notification(notification, card.center(), screen);
        assert!(
            !texts.iter().any(|text| text == "不再提示"),
            "普通通知不应出现「不再提示」：{texts:#?}"
        );
        assert!(suppressed.is_empty(), "普通通知点击不应返回抑制 key");
        assert!(notifications.is_empty(), "点击卡片仍应关闭普通通知");
    }

    #[test]
    fn error_modal_renders_title_message_and_single_confirm_button() {
        let ctx = egui::Context::default();
        let dialog = crate::events::ErrorDialog::new(
            "恢复失败",
            "恢复编码队列失败：队列持久化文件格式或版本不受支持",
        );
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                let _ = show_error_modal(ui.ctx(), &dialog);
            });
            texts = collect_texts(&output);
            output.drop_without_applying_deltas();
        }
        assert!(
            texts.iter().any(|text| text == "恢复失败"),
            "实际：{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text == "恢复编码队列失败：队列持久化文件格式或版本不受支持"),
            "实际：{texts:?}"
        );
        assert!(texts.iter().any(|text| text == "确定"));
    }

    #[test]
    fn error_guide_modal_renders_guidance_and_four_choices() {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let guide = crate::events::ErrorGuide::queue_task_failed("示例任务");
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                let _ = show_error_guide_modal(ui.ctx(), &guide);
            });
            texts = collect_texts(&output);
            output.drop_without_applying_deltas();
        }
        assert!(texts.iter().any(|text| text == "编码任务出错"));
        assert!(
            texts.iter().any(|text| text.contains("查看完整日志")),
            "引导应说明去哪看完整日志：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("功能设定")),
            "引导应说明去哪设置 ffmpeg 路径：{texts:?}"
        );
        for choice in [
            NoticeSnoozeChoice::Close,
            NoticeSnoozeChoice::Today,
            NoticeSnoozeChoice::ThisMonth,
            NoticeSnoozeChoice::Forever,
        ] {
            assert!(
                texts.iter().any(|text| text == choice.label()),
                "缺少按钮「{}」：{texts:?}",
                choice.label()
            );
        }
    }

    #[test]
    fn error_modal_confirm_button_closes_modal() {
        let ctx = egui::Context::default();
        let dialog = crate::events::ErrorDialog::new("恢复失败", "恢复编码队列失败：坏 JSON");
        let mut confirmed = false;
        // 先渲染两帧确定布局与模态位置。
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                let _ = show_error_modal(ui.ctx(), &dialog);
            });
            output.drop_without_applying_deltas();
        }
        'scan: for y in (120..=640).step_by(16) {
            for x in (80..=860).step_by(16) {
                let pos = egui::pos2(x as f32, y as f32);
                let screen_rect =
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
                // 移动 + 按下。
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen_rect),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                modifiers: egui::Modifiers::default(),
                            },
                        ],
                        ..egui::RawInput::default()
                    },
                    |ui| {
                        let _ = show_error_modal(ui.ctx(), &dialog);
                    },
                );
                output.drop_without_applying_deltas();
                // 松开 → 若命中「确定」，本帧返回 Some(true)。
                let mut outcome = None;
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen_rect),
                        events: vec![egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            modifiers: egui::Modifiers::default(),
                        }],
                        ..egui::RawInput::default()
                    },
                    |ui| {
                        outcome = show_error_modal(ui.ctx(), &dialog);
                    },
                );
                output.drop_without_applying_deltas();
                if outcome.is_some() {
                    confirmed = true;
                    break 'scan;
                }
            }
        }
        assert!(confirmed, "点击「确定」应关闭错误模态（返回 Some）");
    }

    #[test]
    fn table_outcome_any_click() {
        let mut outcome = TableOutcome::default();
        assert!(!outcome.any_click());
        outcome.clicked = Some(1);
        assert!(outcome.any_click());
    }

    #[test]
    fn filter_matches_wraps_state_helper() {
        assert!(matches_filter("媒体", "ffprobe 媒体信息"));
        assert!(!matches_filter("媒体 设置", "ffprobe 媒体信息"));
    }

    #[test]
    fn card_fits_parent_width() {
        let ctx = egui::Context::default();
        let mut width = 0.0;
        let mut child_button_width = 0.0;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_max_width(300.0);
            let response = card(ui, |ui| {
                let button = secondary_button(ui, "按钮");
                child_button_width = button.rect.width();
            });
            width = response.response.rect.width();
        });
        output.drop_without_applying_deltas();
        assert!(width <= 301.0, "卡片宽度 {width} 超过父容器 300");
        assert!(
            child_button_width < 120.0,
            "按钮被拉伸：{child_button_width}"
        );
    }

    #[test]
    fn card_inside_columns_fits_column_width() {
        let ctx = egui::Context::default();
        let mut widths = Vec::new();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_max_width(1050.0);
            ui.columns(3, |columns| {
                for column in columns.iter_mut() {
                    let response = card(column, |ui| {
                        ui.label("短内容");
                    });
                    widths.push(response.response.rect.width());
                }
            });
        });
        output.drop_without_applying_deltas();
        assert_eq!(widths.len(), 3);
        for width in &widths {
            assert!(*width <= 350.0, "卡片宽度 {width} 超过列宽 344: {widths:?}");
        }
    }

    #[test]
    fn card_in_columns_with_long_children_stays_within_column() {
        let ctx = egui::Context::default();
        let mut widths = Vec::new();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_max_width(1050.0);
            ui.columns(3, |columns| {
                for column in columns.iter_mut() {
                    let response = card(column, |ui| {
                        // 长文本必须用 vertical 布局 + 自动换行/截断，否则会撑宽卡片。
                        let long =
                            ellipsize(ui, "数据目录：/srv/data/ffmpegfreeui-rs", 280.0, None);
                        ui.label(long);
                        wrapped_label(
                            ui,
                            "这是一段会自自动换行的中文说明文字，用于验证卡片宽度不会被撑开。",
                            egui::Color32::WHITE,
                            13.0,
                        );
                        let _ = secondary_button(ui, "重新探测能力");
                    });
                    widths.push(response.response.rect.width());
                }
            });
        });
        output.drop_without_applying_deltas();
        for width in &widths {
            assert!(*width <= 350.0, "卡片宽度 {width} 超过列宽: {widths:?}");
        }
    }

    #[test]
    fn row_label_builder() {
        let label = RowLabel::new("输出容器")
            .param("-f")
            .tooltip("选择容器格式");
        assert_eq!(label.text, "输出容器");
        assert_eq!(label.param, Some("-f"));
        assert_eq!(label.tooltip, Some("选择容器格式"));
        let from_str: RowLabel = "简单".into();
        assert_eq!(from_str.text, "简单");
    }

    /// 回归：ⓘ 图标必须由图元绘制（不依赖 U+24D8 字形），且 hover 热区有效。
    #[test]
    fn info_icon_draws_ring_and_ascii_letter_and_is_hoverable() {
        fn collect<'a>(shape: &'a egui::Shape, out: &mut Vec<&'a egui::Shape>) {
            match shape {
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, out);
                    }
                }
                other => out.push(other),
            }
        }
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(240.0, 120.0));
        let make_input = |events: Vec<egui::Event>, time: f64| egui::RawInput {
            screen_rect: Some(screen),
            time: Some(time),
            events,
            ..egui::RawInput::default()
        };

        let mut icon_rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(make_input(Vec::new(), 0.0), |ui| {
            ui.add_space(20.0);
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                icon_rect = info_icon(ui, "图标说明").rect;
            });
        });
        let mut shapes = Vec::new();
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut shapes);
        }
        let circle = shapes
            .iter()
            .find_map(|shape| match shape {
                egui::Shape::Circle(circle) => Some(*circle),
                _ => None,
            })
            .expect("信息图标应绘制圆环图元");
        assert!(circle.radius >= 4.0, "圆环半径过小：{}", circle.radius);
        assert!(circle.radius <= INFO_ICON_SIZE * 0.5);
        assert!(
            (circle.center - icon_rect.center()).length() <= 1.0,
            "圆环应位于图标热区中心"
        );
        assert!(icon_rect.width() >= 12.0 && icon_rect.height() >= 12.0);
        assert!(
            shapes.iter().any(|shape| matches!(
                shape,
                egui::Shape::Text(text) if text.galley.text() == "i"
            )),
            "信息图标应包含 ASCII i 字符（不依赖 ⓘ 字形）"
        );
        assert!(
            !shapes.iter().any(|shape| matches!(
                shape,
                egui::Shape::Text(text) if text.galley.text().contains('ⓘ')
            )),
            "信息图标不应再依赖 U+24D8 字形"
        );
        output.textures_delta.clear();

        // hover：第二帧把指针移到图标中心，热区应命中。
        let mut hovered = false;
        let mut output = ctx.run_ui(
            make_input(vec![egui::Event::PointerMoved(icon_rect.center())], 0.2),
            |ui| {
                ui.add_space(20.0);
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    hovered = info_icon(ui, "图标说明").hovered();
                });
            },
        );
        output.textures_delta.clear();
        assert!(hovered, "鼠标位于图标中心时应命中 hover 热区");
    }
    /// 回归（用户反馈：准备文件表格无法选中）：通用 `dyn_table` 的行必须可点击。
    /// 与队列表格同样的 egui_extras `Sense::hover` 默认值问题。
    #[test]
    fn dyn_table_rows_are_clickable() {
        let ctx = egui::Context::default();
        let columns = [TableColumn::remainder("文件名")];
        let mut clicked: Option<usize> = None;

        fn frame(
            ctx: &egui::Context,
            columns: &[TableColumn],
            clicked: &mut Option<usize>,
            events: Vec<egui::Event>,
        ) {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                ui.set_max_width(500.0);
                let outcome = dyn_table(
                    ui,
                    "dyn-table-click-test",
                    columns,
                    2,
                    30.0,
                    None,
                    |index, row| {
                        row.col(|ui| {
                            ui.label(format!("第 {index} 行"));
                        });
                    },
                );
                if outcome.clicked.is_some() {
                    *clicked = outcome.clicked;
                }
            });
            output.drop_without_applying_deltas();
        }

        for _ in 0..3 {
            frame(&ctx, &columns, &mut clicked, Vec::new());
        }
        'scan: for y in (0..320).step_by(6) {
            let pos = egui::pos2(60.0, y as f32);
            frame(
                &ctx,
                &columns,
                &mut clicked,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
            );
            frame(
                &ctx,
                &columns,
                &mut clicked,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                }],
            );
            if clicked.is_some() {
                break 'scan;
            }
            frame(
                &ctx,
                &columns,
                &mut clicked,
                vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))],
            );
        }
        assert!(
            clicked.is_some(),
            "通用表格 dyn_table 的行应可点击（准备文件无法选中）"
        );
    }

    #[test]
    fn selected_table_row_text_is_not_transparent() {
        // egui_extras 选中行用 `selection.stroke.color` 覆盖文字色；NONE 会让选中行文字消失。
        let theme = Theme::light();
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let columns = [TableColumn::fixed("文本", 200.0)];
        let mut texts: Vec<(String, egui::Color32)> = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(640.0, 480.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_max_width(400.0);
                let _ = dyn_table(
                    ui,
                    "selected-row-text",
                    &columns,
                    2,
                    30.0,
                    Some(0),
                    |index, row| {
                        row.col(|ui| {
                            ui.label(format!("第 {index} 行"));
                        });
                    },
                );
            });
            texts = collect_text_colors(&output);
            output.textures_delta.clear();
        }
        let selected: Vec<_> = texts.iter().filter(|(text, _)| text == "第 0 行").collect();
        assert!(!selected.is_empty(), "选中行应渲染文本：{texts:?}");
        for (text, color) in selected {
            assert!(
                color.a() > 0,
                "选中行文字「{text}」透明（selection.stroke=NONE 回归）：{texts:?}"
            );
        }
    }

    /// 测试用上下文：安装捆绑字体 + 应用主题，并跑一帧让字体可用。
    fn notification_test_ctx() -> (egui::Context, crate::theme::Theme) {
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut warmup = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("字体预热");
        });
        warmup.textures_delta.clear();
        (ctx, theme)
    }

    /// 通知图标必须是捆绑字体里真实存在的字形（`✓`/`✕` 等缺字形 → uv 尺寸 0，整列不可）。
    #[test]
    fn notification_level_icons_are_visible_in_bundled_font() {
        let (ctx, _theme) = notification_test_ctx();
        for level in [
            crate::events::NotificationLevel::Info,
            crate::events::NotificationLevel::Success,
            crate::events::NotificationLevel::Warning,
            crate::events::NotificationLevel::Error,
        ] {
            let job = egui::text::LayoutJob::simple_singleline(
                level.icon().to_owned(),
                egui::FontId::proportional(NOTIFICATION_TEXT_SIZE),
                egui::Color32::WHITE,
            );
            let galley = ctx.fonts_mut(|fonts| fonts.layout_job(job));
            let visible = galley
                .rows
                .iter()
                .flat_map(|row| row.row.glyphs.iter())
                .any(|glyph| glyph.uv_rect.size.x > 0.0 && glyph.uv_rect.size.y > 0.0);
            assert!(
                visible,
                "通知等级 {level:?} 的图标 {:?} 在捆绑字体中不可见（缺字形）",
                level.icon()
            );
        }
    }

    /// 通知卡片排版：正文列固定、图标与正文首行基线对齐、单行正文垂直居中、高度=内边距+内容。
    #[test]
    fn notification_layout_aligns_icon_and_body_columns() {
        let (ctx, theme) = notification_test_ctx();
        let single = crate::events::Notification::new(
            crate::events::NotificationLevel::Success,
            "任务已完成：输出文件已写入目标目录。",
        );
        let multi = crate::events::Notification::new(
            crate::events::NotificationLevel::Info,
            "这是一条浮动通知：右上角标题栏下方叠放显示，2 秒后自动淡出，点击可立即关闭。",
        );
        let single_layout = notification_layout(&ctx, &theme, &single);
        let multi_layout = notification_layout(&ctx, &theme, &multi);
        let expected_body_x =
            NOTIFICATION_PADDING + NOTIFICATION_ICON_COLUMN + NOTIFICATION_ICON_GAP;
        for layout in [&single_layout, &multi_layout] {
            assert_eq!(layout.size.x, NOTIFICATION_MAX_WIDTH);
            assert!(
                (layout.body_offset.x - expected_body_x).abs() < 0.01,
                "正文列左边界应固定：{:?}",
                layout.body_offset
            );
            let icon_baseline = layout.icon_offset.y + galley_baseline(&layout.icon);
            let body_baseline = layout.body_offset.y + galley_baseline(&layout.body);
            assert!(
                (icon_baseline - body_baseline).abs() < 0.01,
                "图标应与正文首行基线对齐：icon={icon_baseline} body={body_baseline}"
            );
            let content_height = layout.icon.size().y.max(layout.body.size().y);
            assert!(
                (layout.size.y - (NOTIFICATION_PADDING * 2.0 + content_height)).abs() < 0.01,
                "卡片高度应等于上下内边距 + 内容高度：{:?}",
                layout.size
            );
            assert!(
                layout.body.size().x <= NOTIFICATION_BODY_WIDTH + 0.01,
                "正文宽度不应超过正文列宽：{:?}",
                layout.body.size()
            );
            assert!(
                !layout.body.rows.is_empty() && layout.body.rows.len() <= 4,
                "正文应为 1..=4 行：{}",
                layout.body.rows.len()
            );
        }
        // 单行正文：上下留白对称（视觉垂直居中）。
        assert_eq!(single_layout.body.rows.len(), 1);
        let top = single_layout.body_offset.y;
        let bottom =
            single_layout.size.y - (single_layout.body_offset.y + single_layout.body.size().y);
        assert!(
            (top - bottom).abs() < 0.01,
            "单行正文应垂直居中：top={top} bottom={bottom}"
        );
        // 多行正文：高度由正文行数决定，正文从固定顶部内边距开始。
        assert!(multi_layout.body.rows.len() > 1);
        assert!((multi_layout.body_offset.y - NOTIFICATION_PADDING).abs() < 0.01);
        assert!(multi_layout.size.y > single_layout.size.y);
    }

    /// 渲染后的卡片矩形等于排版尺寸，无锚点叠放起点/间距(8)与右上角边距(16)精确。
    #[test]
    fn notification_cards_render_with_exact_layout_size() {
        let (ctx, theme) = notification_test_ctx();
        let mut notifications = VecDeque::new();
        for (level, text) in [
            (
                crate::events::NotificationLevel::Success,
                "任务已完成：输出文件已写入目标目录。",
            ),
            (
                crate::events::NotificationLevel::Info,
                "这是一条浮动通知：右上角标题栏下方叠放显示，2 秒后自动淡出，点击可立即关闭。",
            ),
        ] {
            let mut notification = crate::events::Notification::new(level, text);
            // 跳过 0.18s 出现动画并保持完全不透明。
            notification.created_at = std::time::Instant::now() - std::time::Duration::from_secs(1);
            notification.ttl = std::time::Duration::from_secs(60);
            notification.fade = std::time::Duration::from_millis(400);
            notifications.push_back(notification);
        }
        let expected: Vec<egui::Vec2> = notifications
            .iter()
            .map(|notification| notification_layout(&ctx, &theme, notification).size)
            .collect();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 960.0));
        let mut cards: Vec<egui::Rect> = Vec::new();
        for pass in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = show_notifications(ui.ctx(), &mut notifications);
            });
            if pass == 2 {
                fn collect(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
                    match shape {
                        // 卡片底色 RectShape（shadow 的 rect 带 blur_width，排除）。
                        egui::Shape::Rect(rect)
                            if rect.blur_width == 0.0
                                && (rect.rect.width() - NOTIFICATION_MAX_WIDTH).abs() < 0.5 =>
                        {
                            out.push(rect.rect);
                        }
                        egui::Shape::Vec(shapes) => {
                            for shape in shapes {
                                collect(shape, out);
                            }
                        }
                        _ => {}
                    }
                }
                for shape in &output.shapes {
                    collect(&shape.shape, &mut cards);
                }
            }
            output.textures_delta.clear();
        }
        assert_eq!(cards.len(), expected.len(), "应渲染两张通知卡片：{cards:?}");
        let mut y = screen.top() + NOTIFICATION_DEFAULT_TOP;
        for (card, size) in cards.iter().zip(&expected) {
            assert!(
                (card.width() - size.x).abs() < 0.5 && (card.height() - size.y).abs() < 0.5,
                "卡片尺寸应精确等于排版尺寸：{card:?} vs {size:?}"
            );
            assert!(
                (card.left() - (screen.right() - size.x - 16.0)).abs() < 0.5,
                "无锚点通知应靠右上角（右边距 16）：{card:?}"
            );
            assert!(
                (card.top() - y).abs() < 0.5,
                "叠放起点/间距不正确：{card:?} 期望 top={y}"
            );
            y += size.y + NOTIFICATION_ANCHOR_GAP;
        }
    }

    /// 1024×768 测试视口输入。
    fn secondary_window_test_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            ..egui::RawInput::default()
        }
    }

    #[test]
    fn secondary_window_progress_covers_boundaries_and_disabled_animation() {
        let duration = SECONDARY_WINDOW_ENTRANCE_SECONDS;
        assert_eq!(secondary_window_progress(0.0, duration), 0.0);
        // ease-out cubic：半程已完成 87.5%。
        let mid = secondary_window_progress(duration / 2.0, duration);
        assert!((mid - 0.875).abs() < 1e-5, "半程进度应为 0.875：{mid}");
        assert_eq!(secondary_window_progress(duration, duration), 1.0);
        assert_eq!(secondary_window_progress(10.0, duration), 1.0, "越界夹到 1");
        assert_eq!(
            secondary_window_progress(-1.0, duration),
            0.0,
            "负时间夹到 0"
        );
        assert_eq!(secondary_window_progress(f32::NAN, duration), 0.0);
        // theme.animations=false → 时长为 0 → 立即完成。
        assert_eq!(secondary_window_progress(0.0, 0.0), 1.0);
        assert_eq!(secondary_window_progress(0.0, -1.0), 1.0);
        assert_eq!(secondary_window_progress(f32::NAN, f32::NAN), 1.0);
        // 单调不回退。
        let mut previous = 0.0;
        for step in 0..=20 {
            let value = secondary_window_progress(step as f32 * 0.01, duration);
            assert!(
                value + 1e-6 >= previous,
                "进度不应回退：{value} < {previous}"
            );
            previous = value;
        }
    }

    #[test]
    fn secondary_window_frame_uses_theme_tokens() {
        let theme = Theme::dark();
        let frame = secondary_window_frame(&theme);
        assert_eq!(frame.fill, theme.dropdown_bg);
        assert_eq!(frame.stroke.color, theme.window_border);
        assert_eq!(frame.stroke.width, 1.0);
        assert_eq!(
            frame.corner_radius,
            egui::CornerRadius::same(theme.radius_dialog)
        );
        assert_eq!(
            frame.inner_margin,
            egui::Margin::same(SECONDARY_WINDOW_MARGIN)
        );
        assert_eq!(frame.shadow.color, theme.shadow_window);
        assert_eq!(frame.shadow.offset, [0, 6]);
        assert_eq!(frame.shadow.blur, 18);
        let title = secondary_window_title_frame(&theme);
        assert_eq!(title.fill, theme.dropdown_bg);
        assert_eq!(
            title.inner_margin,
            egui::Margin::symmetric(SECONDARY_WINDOW_MARGIN, SECONDARY_WINDOW_TITLE_MARGIN_Y)
        );
    }

    #[test]
    fn secondary_window_fades_in_and_slides_then_settles() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = true;
        theme.apply(&ctx, 1.0);
        let id = egui::Id::unique("ffmpegfreeui-rs-secondary-window-motion-test");
        let layer = egui::LayerId::new(egui::Order::Middle, id);
        let mut opacities = Vec::new();
        let mut offsets = Vec::new();
        let mut rects = Vec::new();
        for _ in 0..14 {
            let mut sizing_pass = false;
            let mut output = ctx.run_ui(secondary_window_test_input(), |_ui| {
                let response = secondary_window(id, "测试二级窗口")
                    .default_size(egui::vec2(360.0, 240.0))
                    .show(&ctx, |ui| {
                        // 窗口首帧是一次“不可见 sizing pass”，此时 disabled 透明度会干扰断言；
                        // 只记录真正绘制帧。
                        sizing_pass = ui.is_sizing_pass();
                        if !sizing_pass {
                            opacities.push(ui.opacity());
                        }
                        ui.label("内容");
                    })
                    .expect("窗口打开时应返回响应");
                if !sizing_pass {
                    rects.push(response.response.rect);
                }
            });
            output.textures_delta.clear();
            offsets.push(
                ctx.layer_transform_to_global(layer)
                    .map_or(0.0, |transform| transform.translation.y),
            );
        }
        assert!(
            opacities.first().is_some_and(|opacity| *opacity < 1.0),
            "首个绘制帧应处于淡入中（opacity<1）：{opacities:?}"
        );
        assert!(
            opacities.windows(2).all(|pair| pair[1] + 1e-4 >= pair[0]),
            "淡入进度不应回退：{opacities:?}"
        );
        assert!(
            opacities
                .last()
                .is_some_and(|opacity| (*opacity - 1.0).abs() < 1e-4),
            "稳定后 opacity 应为 1：{opacities:?}"
        );
        assert!(
            offsets.first().is_some_and(|offset| *offset > 1.0),
            "首帧应有纵向滑入偏移：{offsets:?}"
        );
        assert!(
            offsets.windows(2).all(|pair| pair[1] <= pair[0] + 1e-4),
            "滑入偏移应单调收敛：{offsets:?}"
        );
        assert_eq!(
            offsets.last().copied(),
            Some(0.0),
            "动画结束后层变换应复位：{offsets:?}"
        );
        let stable = rects.last().copied().expect("至少一帧");
        for rect in &rects[rects.len() - 3..] {
            assert_eq!(*rect, stable, "动画结束后布局矩形应稳定：{rects:?}");
        }
        assert_eq!(
            rects.first().map(|rect| rect.size()),
            Some(stable.size()),
            "滑入不应改变窗口尺寸"
        );
    }

    #[test]
    fn secondary_window_replays_entrance_after_reopen() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = true;
        theme.apply(&ctx, 1.0);
        let id = egui::Id::unique("ffmpegfreeui-rs-secondary-window-reopen-test");
        let layer = egui::LayerId::new(egui::Order::Middle, id);
        let show_frame = |ctx: &egui::Context, opacities: &mut Vec<f32>| {
            let mut output = ctx.run_ui(secondary_window_test_input(), |_ui| {
                let _ = secondary_window(id, "重开测试窗口")
                    .fixed_size(egui::vec2(320.0, 200.0))
                    .show(ctx, |ui| opacities.push(ui.opacity()));
            });
            output.textures_delta.clear();
        };
        // 首次打开：入场完成。
        let mut first_open = Vec::new();
        for _ in 0..14 {
            show_frame(&ctx, &mut first_open);
        }
        assert!(first_open
            .last()
            .is_some_and(|opacity| (*opacity - 1.0).abs() < 1e-4));
        // 关闭两帧（不渲染窗口），再打开：应重新播放入场。
        for _ in 0..2 {
            let mut output = ctx.run_ui(secondary_window_test_input(), |_ui| {});
            output.textures_delta.clear();
        }
        let mut second_open = Vec::new();
        show_frame(&ctx, &mut second_open);
        assert!(
            second_open.first().is_some_and(|opacity| *opacity < 1.0),
            "关闭后重开应重新淡入：{second_open:?}"
        );
        assert!(
            ctx.layer_transform_to_global(layer)
                .is_some_and(|transform| transform.translation.y > 1.0),
            "关闭后重开应重新滑入"
        );
    }

    #[test]
    fn secondary_window_respects_animations_off() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let id = egui::Id::unique("ffmpegfreeui-rs-secondary-window-no-animation-test");
        let layer = egui::LayerId::new(egui::Order::Middle, id);
        let mut painted_opacity = None;
        for _ in 0..4 {
            let mut output = ctx.run_ui(secondary_window_test_input(), |_ui| {
                let response = secondary_window(id, "无动画窗口")
                    .default_size(egui::vec2(300.0, 180.0))
                    .show(&ctx, |ui| {
                        if !ui.is_sizing_pass() && painted_opacity.is_none() {
                            painted_opacity = Some(ui.opacity());
                        }
                        ui.label("内容");
                    });
                assert!(response.is_some());
            });
            output.textures_delta.clear();
        }
        assert_eq!(painted_opacity, Some(1.0), "关闭动画时首个绘制帧应完全可见");
        assert_eq!(
            ctx.layer_transform_to_global(layer),
            None,
            "关闭动画时不应有滑入层变换"
        );
    }

    // -----------------------------------------------------------------------
    // 键盘无障碍：列表导航纯函数 / 表格键盘 / 焦点环
    // -----------------------------------------------------------------------

    #[test]
    fn list_nav_target_moves_without_wrapping() {
        use super::{list_nav_target, ListNavAction};
        assert_eq!(list_nav_target(0, None, ListNavAction::Down), None);
        assert_eq!(list_nav_target(0, Some(3), ListNavAction::Home), None);
        // 无当前行：首行/末行语义。
        assert_eq!(list_nav_target(5, None, ListNavAction::Up), Some(0));
        assert_eq!(list_nav_target(5, None, ListNavAction::Down), Some(0));
        assert_eq!(list_nav_target(5, None, ListNavAction::End), Some(4));
        assert_eq!(list_nav_target(5, None, ListNavAction::Home), Some(0));
        // 首尾不环绕。
        assert_eq!(list_nav_target(5, Some(0), ListNavAction::Up), Some(0));
        assert_eq!(list_nav_target(5, Some(4), ListNavAction::Down), Some(4));
        assert_eq!(list_nav_target(5, Some(3), ListNavAction::Down), Some(4));
        assert_eq!(list_nav_target(5, Some(0), ListNavAction::End), Some(4));
        // PageUp/PageDown 按一屏步长并夹紧；page=0 按 1 行处理。
        assert_eq!(
            list_nav_target(10, Some(6), ListNavAction::PageUp { page: 3 }),
            Some(3)
        );
        assert_eq!(
            list_nav_target(10, Some(6), ListNavAction::PageDown { page: 3 }),
            Some(9)
        );
        assert_eq!(
            list_nav_target(10, Some(5), ListNavAction::PageUp { page: 0 }),
            Some(4)
        );
        assert_eq!(
            list_nav_target(10, Some(5), ListNavAction::PageDown { page: 99 }),
            Some(9)
        );
        // 越界当前行按“无当前行”处理。
        assert_eq!(list_nav_target(3, Some(9), ListNavAction::Down), Some(0));
    }

    fn keyboard_test_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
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

    /// 渲染一帧小表格（键盘测试共用）：返回本帧 outcome 并把行矩形写入 `rows`。
    fn render_keyboard_table(
        ctx: &egui::Context,
        table_id: &str,
        row_count: usize,
        events: Vec<egui::Event>,
        rows: &mut Vec<egui::Rect>,
    ) -> super::TableOutcome {
        let columns = [super::TableColumn::remainder("列")];
        let collected = std::cell::RefCell::new(Vec::new());
        let mut outcome = super::TableOutcome::default();
        let mut output = ctx.run_ui(keyboard_test_input(events), |ui| {
            outcome = super::dyn_table(
                ui,
                table_id,
                &columns,
                row_count,
                30.0,
                Some(1),
                |index, row| {
                    row.col(|ui| {
                        ui.label(format!("行{index}"));
                    });
                    collected.borrow_mut().push(row.response().rect);
                },
            );
        });
        output.textures_delta.clear();
        *rows = collected.into_inner();
        outcome
    }

    /// 表格键盘：单击行 → 焦点落行；↑/↓、Home/End 移动并回传 `keyboard_move`；Enter 回传 `activated`
    /// 且不触发 egui 假点击（`clicked` 保持空）。
    #[test]
    fn dyn_table_keyboard_moves_and_activates_rows() {
        let ctx = egui::Context::default();
        let mut rects = Vec::new();
        // 帧 1：布局。
        let _ = render_keyboard_table(&ctx, "kb-table", 5, Vec::new(), &mut rects);
        // 表格首帧是 sizing pass（不产生有效行矩形），第二帧再取真实布局。
        let _ = render_keyboard_table(&ctx, "kb-table", 5, Vec::new(), &mut rects);
        // 帧 2：单击第 0 行 → 选择并请求键盘焦点。
        let click = rects
            .first()
            .map(|rect| rect.center())
            .expect("应渲染 5 行");
        let outcome = render_keyboard_table(
            &ctx,
            "kb-table",
            5,
            vec![
                egui::Event::PointerMoved(click),
                egui::Event::PointerButton {
                    pos: click,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: click,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut rects,
        );

        assert_eq!(outcome.clicked, Some(0));
        // 帧 3：↓ → 移动到第 1 行（不产生鼠标点击）。
        let outcome = render_keyboard_table(
            &ctx,
            "kb-table",
            5,
            vec![key_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
            &mut rects,
        );
        assert_eq!(outcome.keyboard_move, Some(1), "↓ 应移动到下一行");
        assert_eq!(outcome.clicked, None, "导航键不应产生鼠标点击");
        // 帧 4：End → 末行；Home → 首行。
        let outcome = render_keyboard_table(
            &ctx,
            "kb-table",
            5,
            vec![key_event(egui::Key::End, egui::Modifiers::NONE)],
            &mut rects,
        );
        assert_eq!(outcome.keyboard_move, Some(4));
        let outcome = render_keyboard_table(
            &ctx,
            "kb-table",
            5,
            vec![key_event(egui::Key::Home, egui::Modifiers::NONE)],
            &mut rects,
        );
        assert_eq!(outcome.keyboard_move, Some(0));
        // 帧 5：Enter → 激活当前行；不得触发 egui 焦点控件假点击。
        let outcome = render_keyboard_table(
            &ctx,
            "kb-table",
            5,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut rects,
        );
        assert_eq!(outcome.activated, Some(0), "Enter 应回传主操作行");
        assert_eq!(outcome.clicked, None, "Enter 不应再触发假点击");
        // 帧 6：Shift+F10 → 上下文菜单请求。
        let outcome = render_keyboard_table(
            &ctx,
            "kb-table",
            5,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
                key_event(egui::Key::F10, egui::Modifiers::SHIFT),
            ],
            &mut rects,
        );
        assert_eq!(outcome.menu_requested, Some(0));
        assert_eq!(outcome.keyboard_move, None);
    }

    /// 全局焦点环：焦点控件外 2px 强调色描边（只绘制、不抢焦点）。
    #[test]
    fn keyboard_focus_ring_is_painted_around_focused_widget() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut button_rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(keyboard_test_input(Vec::new()), |ui| {
            let response = super::secondary_button(ui, "焦点按钮");
            response.request_focus();
            button_rect = response.rect;
            assert!(response.has_focus());
            super::paint_keyboard_focus_ring(ui.ctx(), &theme);
        });
        output.textures_delta.clear();
        let ring_rect = button_rect.expand(2.0);
        let mut found = false;
        for clipped in &output.shapes {
            fn visit(shape: &egui::Shape, target: egui::Rect, theme: &Theme, found: &mut bool) {
                match shape {
                    egui::Shape::Rect(rect) => {
                        if rect.rect == target
                            && rect.stroke.color == theme.accent
                            && rect.stroke.width >= 1.5
                        {
                            *found = true;
                        }
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            visit(shape, target, theme, found);
                        }
                    }
                    _ => {}
                }
            }
            visit(&clipped.shape, ring_rect, &theme, &mut found);
        }
        assert!(found, "焦点环应绘制为 {ring_rect:?} 的强调色描边");
    }

    /// Esc 释放表格焦点（不形成键盘陷阱），且不改变选择（选择由页面处理）。
    #[test]
    fn dyn_table_escape_releases_row_focus() {
        let ctx = egui::Context::default();
        let mut rects = Vec::new();
        let _ = render_keyboard_table(&ctx, "kb-esc-table", 3, Vec::new(), &mut rects);
        // 表格首帧是 sizing pass（不产生有效行矩形），第二帧再取真实布局。
        let _ = render_keyboard_table(&ctx, "kb-esc-table", 3, Vec::new(), &mut rects);
        let click = rects[0].center();
        let _ = render_keyboard_table(
            &ctx,
            "kb-esc-table",
            3,
            vec![
                egui::Event::PointerMoved(click),
                egui::Event::PointerButton {
                    pos: click,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: click,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut rects,
        );
        assert!(
            ctx.memory(|memory| memory.focused().is_some()),
            "单击行后应有键盘焦点"
        );
        let _ = render_keyboard_table(
            &ctx,
            "kb-esc-table",
            3,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
            &mut rects,
        );
        assert_eq!(
            ctx.memory(|memory| memory.focused()),
            None,
            "Esc 应释放表格焦点（不形成键盘陷阱）"
        );
    }

    /// 通知浮层显示不抢焦点；Esc 关闭全部通知（egui 默认 Esc 会清除焦点，这里只验证
    /// “通知层本身不取得焦点”与“Esc 全部关闭”）。
    #[test]
    fn notification_overlay_keeps_focus_and_escape_closes_all() {
        let ctx = egui::Context::default();
        Theme::dark().apply(&ctx, 1.0);
        let mut notifications: std::collections::VecDeque<crate::events::Notification> =
            std::collections::VecDeque::new();
        notifications.push_back(crate::events::Notification::new(
            crate::events::NotificationLevel::Info,
            "提示",
        ));
        let mut focused_id = None;
        let mut output = ctx.run_ui(keyboard_test_input(Vec::new()), |ui| {
            let response = super::secondary_button(ui, "焦点按钮");
            response.request_focus();
            focused_id = Some(response.id);
        });
        output.textures_delta.clear();
        assert!(ctx.memory(|memory| memory.focused()).is_some());
        // 显示通知：焦点保持在原控件（通知浮层不抢焦点）。
        let mut output = ctx.run_ui(keyboard_test_input(Vec::new()), |ui| {
            let _ = super::secondary_button(ui, "焦点按钮");
            let dismissed = super::show_notifications(ui.ctx(), &mut notifications);
            assert!(dismissed.is_empty());
            assert_eq!(notifications.len(), 1, "无输入时通知应保持显示");
        });
        output.textures_delta.clear();
        assert_eq!(ctx.memory(|memory| memory.focused()), focused_id);
        // Esc：通知全部关闭。
        let mut output = ctx.run_ui(
            keyboard_test_input(vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: Some(egui::Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]),
            |ui| {
                let _ = super::secondary_button(ui, "焦点按钮");
                let dismissed = super::show_notifications(ui.ctx(), &mut notifications);
                assert!(dismissed.is_empty());
                assert!(notifications.is_empty(), "Esc 应关闭全部通知");
            },
        );
        output.textures_delta.clear();
    }

    // -----------------------------------------------------------------------
    // 表单「提示文字 ↔ 控件」间距（token = FORM_LABEL_GAP）
    // -----------------------------------------------------------------------

    /// 间距断言容差（egui 布局取整为像素）。
    const GAP_TOLERANCE: f32 = 0.5;

    /// token 本身与主题默认 `item_spacing.x` 同值（浅色/深色一致）。
    #[test]
    fn form_spacing_tokens_follow_theme_spacing() {
        assert!(
            (FORM_LABEL_GAP - 8.0).abs() < f32::EPSILON,
            "表单间距 token 应为 8px，实际 {FORM_LABEL_GAP}"
        );
        assert_eq!(
            f32::from(FORM_TEXT_INSET),
            FORM_LABEL_GAP,
            "输入框内文字内边距应与标签间距同值"
        );
        // 深/浅两套调色板共用 Theme::base 的几何：`item_spacing.x` 都是 8。
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            theme.apply(&ctx, 1.0);
            let spacing = ctx.global_style().spacing.item_spacing.x;
            assert!(
                (spacing - FORM_LABEL_GAP).abs() < f32::EPSILON,
                "主题 {} 的 item_spacing.x={spacing} 应等于表单间距 token",
                if theme.is_light() { "light" } else { "dark" }
            );
        }
    }

    /// 合成用例：父级把 `item_spacing.x` 改成 0.0（设置页 `settings_row`、滤镜弹窗的写法）
    /// 时，`labeled_row` 的标签列 → 控件列间距必须仍然是 token，而不是 0。
    #[test]
    fn labeled_row_keeps_token_gap_when_parent_zeroes_spacing() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut buffer = String::new();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 240.0),
            )),
            ..egui::RawInput::default()
        };
        let _guard = form_metrics::enable();
        let mut output = ctx.run_ui(input, |ui| {
            // 模拟页面把行内间距清零。
            ui.spacing_mut().item_spacing.x = 0.0;
            labeled_row(ui, "标签", |ui| {
                text_field(ui, "gap-probe", &mut buffer, "提示", 200.0);
            });
        });
        output.textures_delta.clear();
        let records = form_metrics::take();
        let row = records
            .iter()
            .find(|record| record.kind == "labeled_row" && record.label == "标签")
            .unwrap_or_else(|| panic!("未记录到 labeled_row「标签」：{records:?}"));
        assert!(
            (row.gap() - FORM_LABEL_GAP).abs() <= GAP_TOLERANCE,
            "父级 item_spacing.x=0 时标签→控件间距应仍为 {}，实测 {}（label_right={}, control_left={}）",
            FORM_LABEL_GAP,
            row.gap(),
            row.text_right,
            row.control_left
        );
    }

    /// 复选框「方框 → 文字」与开关「文字 → 轨道」用同一 token。
    #[test]
    fn checkbox_and_switch_text_gaps_match_token() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut checked = true;
        let mut switched = false;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 240.0),
            )),
            ..egui::RawInput::default()
        };
        let _guard = form_metrics::enable();
        let mut output = ctx.run_ui(input, |ui| {
            param_checkbox(ui, "启用快速预设", &mut checked);
            switch_field(ui, "gap-switch", &mut switched, "保留元数据");
        });
        output.textures_delta.clear();
        let records = form_metrics::take();
        for kind in ["checkbox", "switch"] {
            let record = records
                .iter()
                .find(|record| record.kind == kind)
                .unwrap_or_else(|| panic!("未记录到 {kind}：{records:?}"));
            assert!(
                (record.gap() - FORM_LABEL_GAP).abs() <= GAP_TOLERANCE,
                "{kind}「{}」文字与控件间距应为 {}，实测 {}",
                record.label,
                FORM_LABEL_GAP,
                record.gap()
            );
        }
    }

    /// 渲染一页（真实 app 外壳几何：标题栏 + 左侧导航 + 内容区），返回本帧记录的间距。
    ///
    /// `theme` 决定深/浅色（页面与控件都从 Context 取主题）；`state` 由调用方给出页面。
    fn render_page_gaps(
        theme: Theme,
        state: &mut crate::state::AppState,
        width: f32,
        height: f32,
    ) -> Vec<form_metrics::GapRecord> {
        // 页面测试共用全局锁（页面私有静态槽位）；探针记录器是线程局部的，可独立开关。
        let _lock = crate::layout_probe::lock_page_tests();
        let ctx = egui::Context::default();
        // 与真实启动一致：安装捆绑中文字体，否则标签宽度与发布版不一致。
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        state.theme = theme;
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let mut records = Vec::new();
        for _ in 0..2 {
            let _guard = form_metrics::enable();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::Panel::top("form-gap-titlebar")
                    .exact_size(theme.titlebar_height)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::Panel::left("form-gap-sidebar")
                    .exact_size(theme.sidebar_width)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::ZERO))
                    .show(ui, |ui| {
                        crate::pages::render_page(state.page, state, ui, &cmd_tx);
                    });
            });
            output.textures_delta.clear();
            records = form_metrics::take();
        }
        records
    }

    /// 临时数据目录 + 默认状态（不读写用户数据目录）。
    fn gap_test_state(tag: &str) -> crate::state::AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-form-gap-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        crate::state::AppState::new(
            ffmpegfreeui_rs_core::settings::DataPaths::from_root(root),
            ffmpegfreeui_rs_core::settings::Settings::default(),
        )
    }

    /// 断言记录到的每个间距都等于 token，并证明确实记录到了足够多的行（防空断言）。
    fn assert_gaps_match_token(page: &str, records: &[form_metrics::GapRecord], at_least: usize) {
        assert!(
            records.len() >= at_least,
            "页面「{page}」只记录到 {} 个表单间距（期望 ≥ {at_least}），探针接线可能失效：{records:?}",
            records.len()
        );
        let bad: Vec<&form_metrics::GapRecord> = records
            .iter()
            .filter(|record| (record.gap() - FORM_LABEL_GAP).abs() > GAP_TOLERANCE)
            .collect();
        assert!(
            bad.is_empty(),
            "页面「{page}」有 {} 处间距 ≠ {}px：{:?}",
            bad.len(),
            FORM_LABEL_GAP,
            bad
        );
    }

    /// 设置页（4 个子页 × 深/浅色）：所有表单行「标签 → 控件」间距 = token。
    #[test]
    fn settings_page_form_gaps_match_token_in_both_themes() {
        use crate::state::{Page, SettingsPage};
        for theme in [Theme::dark(), Theme::light()] {
            let mut seen: Vec<String> = Vec::new();
            for page in [
                SettingsPage::Interface,
                SettingsPage::Schedule,
                SettingsPage::Behavior,
                SettingsPage::Advanced,
            ] {
                let tag = format!(
                    "settings-{}-{}",
                    page.id(),
                    if theme.is_light() { "light" } else { "dark" }
                );
                let mut state = gap_test_state(&tag);
                state.page = Page::Settings;
                state.settings_page = page;
                for (width, height) in [(1280.0, 960.0), (1184.0, 661.0)] {
                    let records = render_page_gaps(theme, &mut state, width, height);
                    // 逐页只校验间距（子页行数不同，条数由下面的整体统计兜底）。
                    assert_gaps_match_token(
                        &format!("设置/{} @{width}×{height}", page.id()),
                        &records,
                        0,
                    );
                    seen.extend(records.into_iter().map(|record| record.label));
                }
            }
            // 界面显示页必须包含带参数名注解的行（证明记录的是真实表单行而非空断言）。
            assert!(
                seen.iter().any(|label| label.contains("ui.language")),
                "设置页应记录到「界面语言（ui.language）」行：{seen:?}"
            );
            assert!(
                seen.len() >= 6,
                "设置页整体只记录到 {} 个表单间距，探针接线可能失效：{seen:?}",
                seen.len()
            );
        }
    }

    /// 参数面板（质量/输出/音频/帧/色彩/编码器 × 深/浅色）：表单行间距 = token。
    ///
    /// 覆盖 `labeled_row` 行（参数名 → 控件）与 `inline_label` 行（音频比特率/质量参数
    /// 等常驻短标签行，修复前是 4px）。
    #[test]
    fn param_panel_form_gaps_match_token_in_both_themes() {
        use crate::state::ParamPage;
        for theme in [Theme::dark(), Theme::light()] {
            let mut seen: Vec<String> = Vec::new();
            let mut inline_rows = 0;
            for page in [
                ParamPage::Quality,
                ParamPage::Output,
                ParamPage::Audio,
                ParamPage::VideoEncoder,
                ParamPage::Color,
                ParamPage::Frame,
            ] {
                let tag = format!(
                    "param-{}-{}",
                    page.id(),
                    if theme.is_light() { "light" } else { "dark" }
                );
                let mut state = gap_test_state(&tag);
                state.page = crate::state::Page::ParameterPanel;
                state.param_page = page;
                let records = render_page_gaps(theme, &mut state, 1280.0, 960.0);
                assert_gaps_match_token(&format!("参数面板/{}", page.id()), &records, 0);
                inline_rows += records
                    .iter()
                    .filter(|record| record.kind == "inline_label")
                    .count();
                seen.extend(records.into_iter().map(|record| record.label));
            }
            // 质量页必须出现带参数名注解的行；音频页必须出现常驻短标签行
            // （`inline_label`，修复前 4px 就是这一批）。
            assert!(
                seen.iter().any(|label| label.contains("质量控制方式")),
                "参数面板应记录到「质量控制方式」行：{seen:?}"
            );
            assert!(
                inline_rows > 0,
                "参数面板应记录到常驻短标签行（音频比特率/质量参数名）：{seen:?}"
            );
            assert!(
                seen.len() >= 8,
                "参数面板整体只记录到 {} 个表单间距，探针接线可能失效：{seen:?}",
                seen.len()
            );
        }
    }
}
