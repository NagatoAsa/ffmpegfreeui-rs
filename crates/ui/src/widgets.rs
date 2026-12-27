//! 通用表单控件与数据表格封装。
//!
//! 目标：页面代码只组合这里的高层控件，不重复实现"标签 + 参数名 + 提示 + 输入/下拉/开关"
//! 等样板布局；所有颜色/尺寸走 [`crate::theme`]，控件外观在整站保持一致。
//!
//! 主要入口：
//! - 表单行：[`labeled_row`]、[`text_field`]、[`combo_field`]、[`checkbox_field`]、
//!   [`switch_field`]、[`slider_field`]、[`multiline_field`]；
//! - 3FUI 公共原语：[`param_slider`]（参数滑块）、[`page_tab_bar`]（页内 Tab 条）、
//!   [`inline_title_description`]（13pt 标题 + 10pt 说明）、[`list_shell_frame`] /
//!   [`ListTableStyle`]、[`semantic_button`] / [`ButtonTone`]、[`list_checkbox`]；
//! - 表格：[`dyn_table`] / [`dyn_table_with_menu`] / [`dyn_table_with_style`]
//!   （基于 `egui_extras::TableBuilder`，3FUI 灰圆角壳）；
//! - 列表：[`editable_list`]；
//! - 中文排版：[`ellipsize`]、[`cjk_layout_job`]、[`wrapped_label`]；
//! - 页面容器：[`page_scroll`]、[`card`]、[`section_title`]、[`page_header`]；
//! - 浮层：[`show_notifications`]（浮动通知）、[`show_confirm_modal`]（暗色确认模态）、
//!   [`floating_tip`]；
//! - 二级窗口：[`secondary_window`]（统一 Frame/标题样式 + 淡入/滑入入场）；
//! - 按钮与标记：[`primary_button`]、[`secondary_button`]、[`danger_button`]、
//!   [`toolbar_button`]、[`semantic_button`]、[`chip`]。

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

/// 3FUI `ModernCheckBox.ItemSpacing`：复选框方框 → 文字间距 10px（深/浅一致）。
///
/// 与行标签间距 [`FORM_LABEL_GAP`] 分开：复选框按参考 Designer 保留 10px，
/// 普通表单行标签仍沿用 8px，避免改变既有页面列宽。
pub const CHECKBOX_TEXT_GAP: f32 = 10.0;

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
        .request_repaint_after(crate::time::Duration::from_millis(33));
    response
}

/// 颜色线性插值（t=0 → from，t=1 → to）。
///
/// `Color32` 内部按预乘通道存储；直接在预乘空间插值，避免把预乘通道当作
/// unmultiplied 值再次预乘（会把半透明灰压暗、使导航选中色失去 3FUI 的 #606060/#585858）。
fn blend_color(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    egui::Color32::from_rgba_premultiplied(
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

/// 3FUI 控件统一圆角 10（参数/工具下拉、输入、中性按钮）。
fn control_radius(theme: &Theme) -> egui::CornerRadius {
    egui::CornerRadius::same(theme.radius_lg)
}

/// 220 灰 α40/60/80 控件表面填充（深色为覆盖色，浅色为显式浅表面）。
fn control_surface_color(theme: &Theme, hovered: bool, pressed: bool) -> egui::Color32 {
    if pressed {
        theme.control_surface_pressed
    } else if hovered {
        theme.control_surface_hover
    } else {
        theme.control_surface
    }
}

/// 在当前 egui 作用域应用 3FUI 控件视觉（供原生 Button/ComboBox 与自定义控件共用）。
fn apply_control_visuals(ui: &mut egui::Ui, theme: &Theme) {
    let radius = control_radius(theme);
    let visuals = ui.visuals_mut();
    let fg = egui::Stroke::new(1.0, theme.button_text);
    let widgets = &mut visuals.widgets;
    widgets.inactive.weak_bg_fill = theme.control_surface;
    widgets.hovered.weak_bg_fill = theme.control_surface_hover;
    widgets.active.weak_bg_fill = theme.control_surface_pressed;
    for widget in [
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        widget.bg_stroke = egui::Stroke::NONE;
        widget.corner_radius = radius;
        widget.fg_stroke = fg;
        widget.expansion = 0.0;
    }
    widgets.open.weak_bg_fill = theme.control_surface_pressed;
}

/// 共享下拉/复合控件表面：控件表面 token（灰 α40/60/80）+ 控件高与内边距。
///
/// 原生/Web/e2e 的自定义下拉（含 e2e 选项锚点变体、前缀控件）统一调用本函数，
/// 不再在页面内复制 `visuals_mut().widgets` 赋值。
pub(crate) fn apply_combo_control_visuals(ui: &mut egui::Ui, theme: &Theme) {
    apply_control_visuals(ui, theme);
    ui.spacing_mut().interact_size.y = theme.control_height_md;
    ui.spacing_mut().button_padding = egui::vec2(10.0, 0.0);
}

/// 自定义下拉表面（如准备页排序框的 3FUI 64/79/94 表面）：四态填充 + 无描边 + 圆角。
pub(crate) fn apply_combo_surface_visuals(
    ui: &mut egui::Ui,
    surface: ButtonSurface,
    radius: egui::CornerRadius,
) {
    let widgets = &mut ui.visuals_mut().widgets;
    widgets.inactive.weak_bg_fill = surface.inactive;
    widgets.hovered.weak_bg_fill = surface.hovered;
    widgets.active.weak_bg_fill = surface.pressed;
    widgets.open.weak_bg_fill = surface.pressed;
    for widget in [
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        widget.bg_stroke = egui::Stroke::NONE;
        widget.corner_radius = radius;
    }
}

/// 文本输入控件（前缀输入框）共享视觉：水印色 + 清除全局 text override。
pub(crate) fn apply_text_edit_visuals(ui: &mut egui::Ui, theme: &Theme) {
    let visuals = ui.visuals_mut();
    visuals.weak_text_color = Some(theme.watermark);
    visuals.override_text_color = None;
}

/// 默认 `TextEdit` 的普通外观替代 frame：主题输入底色 + 圆角 + 调用方内边距，
/// 不带 egui 聚焦时使用的 `selection.stroke` 焦点描边（用户要求聚焦不出现额外焦点框）。
///
/// 未自定义 frame 的裸 `TextEdit` 在聚焦时会被 egui 以 `selection.stroke`（主题 accent 蓝）
/// 描边；本项目统一改用本 helper，保持常态外观与内边距不变、仅移除聚焦描边。
pub(crate) fn plain_text_edit_frame(theme: &Theme, margin: egui::Margin) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme.input_bg)
        .corner_radius(theme.corner_lg())
        .inner_margin(margin)
}

/// 在闭包内抑制 egui 默认 `TextEdit` 聚焦描边（供 `DragValue`/`Slider` 内部
/// 无法传入自定义 frame 的文本编辑使用）：把 `selection.stroke` 宽度置 0，颜色保留正文色
/// 以维持文本选区文字可见；不改变控件外观/交互，仅移除聚焦时的 1px 描边。
pub(crate) fn with_no_text_edit_focus_stroke<R>(
    ui: &mut egui::Ui,
    theme: &Theme,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    ui.scope(|ui| {
        ui.visuals_mut().selection.stroke = egui::Stroke::new(0.0, theme.text);
        add(ui)
    })
    .inner
}

/// 绘制 3FUI 控件表面：灰 α40（hover α60 / pressed α80）；不绘制焦点描边/焦点环。
fn paint_control_surface(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: egui::CornerRadius,
    theme: &Theme,
    hovered: bool,
    pressed: bool,
) {
    painter.rect_filled(rect, radius, control_surface_color(theme, hovered, pressed));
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
    labeled_row_with_label_color(ui, label, None, add_contents)
}

/// 与 [`labeled_row`] 相同的列宽/行高/FORM_LABEL_GAP 布局，可指定标签文字颜色。
///
/// 用于 3FUI `ModernComboBox.PrefixForeColor`（如输出目录 Orange、子文件夹起始点
/// CornflowerBlue）这类语义色前缀；`label_color = None` 时与 `labeled_row` 完全一致。
pub fn labeled_row_with_label_color<'a>(
    ui: &mut egui::Ui,
    label: impl Into<RowLabel<'a>>,
    label_color: Option<egui::Color32>,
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
                    let label_text = match label_color {
                        Some(color) => egui::RichText::new(label.text).color(color).into(),
                        None => egui::WidgetText::from(label.text),
                    };
                    ui.add(egui::Label::new(label_text).truncate());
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

/// 单行 3FUI 表面输入框：自绘灰 α40 底板 + 无框 `TextEdit` 文本层。
///
/// - 常态 220 灰 α40、hover α60、按下 α80、无常态描边；
/// - 聚焦时不绘制焦点环/焦点描边（保留输入光标与文本选区；用户要求聚焦不出现额外框）；
/// - 文本左内边距 `inset`，水印 `watermark`，正文 Silver/主题正文色。
#[allow(clippy::too_many_arguments)]
fn single_line_surface_input(
    ui: &mut egui::Ui,
    id: egui::Id,
    buffer: &mut String,
    placeholder: &str,
    width: f32,
    height: f32,
    radius: egui::CornerRadius,
    inset: i8,
) -> egui::Response {
    let theme = theme(ui);
    let enabled = ui.is_enabled();
    let planned = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
    let hovered = enabled && ui.rect_contains_pointer(planned);
    let pressed = enabled
        && ui.input(|input| {
            input.pointer.primary_down()
                && input
                    .pointer
                    .hover_pos()
                    .is_some_and(|pos| planned.contains(pos))
        });
    let (rect, outer_response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter().clone();
    paint_control_surface(&painter, rect, radius, &theme, hovered, pressed);
    let text_color = if enabled {
        theme.text
    } else {
        theme.text_disabled
    };
    let inner = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().interact_size.y = height;
                let visuals = ui.visuals_mut();
                visuals.weak_text_color = Some(theme.watermark);
                // 交由 TextEdit::text_color 控制正文、weak_text_color 控制水印；
                // 全局 override_text_color 会把水印也压成正文 Silver。
                visuals.override_text_color = None;
                visuals.widgets.inactive.corner_radius = radius;
                visuals.widgets.hovered.corner_radius = radius;
                visuals.widgets.active.corner_radius = radius;
                visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
                visuals.widgets.hovered.bg_stroke = egui::Stroke::NONE;
                visuals.widgets.active.bg_stroke = egui::Stroke::NONE;
                ui.add_sized(
                    egui::vec2(width, height),
                    egui::TextEdit::singleline(buffer)
                        .id(id)
                        .hint_text(placeholder)
                        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(inset, 0)))
                        .text_color(text_color)
                        .align(egui::Align2::LEFT_CENTER),
                )
            },
        )
        .inner;
    inner.union(outer_response)
}

/// 单行文本输入（3FUI：高 32、圆角 10、灰 α40 表面、无常态/焦点边框）。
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
            single_line_surface_input(
                ui,
                ui.make_persistent_id("text-edit"),
                buffer,
                placeholder,
                width,
                theme.control_height_md,
                control_radius(&theme),
                FORM_TEXT_INSET,
            )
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
/// Web：`path_field` 的跨帧远端文件/目录选择器（按控件 id 保存于 egui 临时数据）。
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Default)]
struct RemotePathPicker(Option<crate::file_picker::FilePicker>);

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
    #[cfg(feature = "e2e")]
    let browse_anchor = format!("path_field.{id_salt:?}.browse");
    ui.push_id(id_salt, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let width = width.min(ui.available_width()).max(130.0);
            let button_width = 66.0;
            let text_width = (width - button_width - 6.0).max(60.0);
            let text_response = single_line_surface_input(
                ui,
                ui.make_persistent_id("path-edit"),
                value,
                placeholder,
                text_width,
                theme.control_height_md,
                control_radius(&theme),
                FORM_TEXT_INSET,
            );
            let button_response = semantic_button(ui, "选择…", ButtonTone::Neutral, button_width)
                .on_hover_text("使用系统文件选择器（仍可直接输入路径）");
            #[cfg(feature = "e2e")]
            crate::e2e::record_control(&browse_anchor, button_response.rect);
            let mut changed = text_response.changed();
            // 统一选择器入口：桌面默认系统对话框；无头/容器或系统对话框不可用时回退内置 picker。
            let pick_kind = match mode {
                PathPickMode::File => crate::native_picker::FallbackPickKind::File,
                PathPickMode::SaveFile => crate::native_picker::FallbackPickKind::Save,
                PathPickMode::Folder => crate::native_picker::FallbackPickKind::Folder,
            };
            let clicked = button_response.clicked();
            // Web：浏览器没有系统文件对话框，经共享 FilePicker 浏览服务端媒体根内
            // 文件/目录（保存到本机不可用；仍可直接输入路径）。原生走系统对话框不变。
            #[cfg(target_arch = "wasm32")]
            let mut remote_path: Option<String> = None;
            #[cfg(target_arch = "wasm32")]
            {
                use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
                let picker_id = ui.make_persistent_id("remote-path-picker");
                let pending = ui
                    .ctx()
                    .data_mut(|data| data.remove_temp::<RemotePathPicker>(picker_id))
                    .and_then(|mut wrapper| wrapper.0.take());
                if let Some(mut pending) = pending {
                    let active_theme = crate::theme::current(ui.ctx());
                    match pending.show(ui.ctx(), &active_theme) {
                        FilePickerAction::Open => {
                            ui.ctx().data_mut(|data| {
                                data.insert_temp(picker_id, RemotePathPicker(Some(pending)));
                            });
                        }
                        FilePickerAction::Cancelled => {}
                        FilePickerAction::Confirmed(outcome) => {
                            if let Some(path) = outcome.paths.into_iter().next() {
                                remote_path = Some(path.to_string_lossy().into_owned());
                            }
                        }
                    }
                }
                if clicked {
                    let picker_mode = match mode {
                        PathPickMode::Folder => FilePickerMode::OpenFolder,
                        PathPickMode::File | PathPickMode::SaveFile => FilePickerMode::OpenFiles,
                    };
                    let picker = FilePicker::new(picker_mode, FilePicker::default_start_dir());
                    ui.ctx().data_mut(|data| {
                        data.insert_temp(picker_id, RemotePathPicker(Some(picker)));
                    });
                    ui.ctx().request_repaint();
                }
            }
            let picked = crate::native_picker::pick_paths(
                ui.ctx(),
                ui.scope_id(),
                pick_kind,
                title,
                &[],
                None,
                None,
                clicked,
            );
            if let Some(path) = picked.and_then(|paths| paths.into_iter().next()) {
                *value = path.to_string_lossy().into_owned();
                changed = true;
            }
            #[cfg(target_arch = "wasm32")]
            if let Some(path) = remote_path {
                *value = path;
                changed = true;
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

/// 搜索框（导航顶部/列表过滤；3FUI：高 30、圆角 5、灰 α40 表面、左内边距 10、无常态边框）。
pub fn search_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    buffer: &mut String,
    placeholder: &str,
    width: f32,
) -> egui::Response {
    let theme = theme(ui);
    ui.push_id(id_salt, |ui| {
        let width = width.min(ui.available_width()).max(48.0);
        single_line_surface_input(
            ui,
            ui.make_persistent_id("search-edit"),
            buffer,
            placeholder,
            width,
            theme.control_height,
            egui::CornerRadius::same(theme.radius_search),
            SEARCH_TEXT_INSET,
        )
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
                apply_combo_control_visuals(ui, &theme);
                let width = width.min(ui.available_width()).max(80.0);
                egui::ComboBox::from_id_salt("field")
                    .width(width)
                    .selected_text(
                        egui::RichText::new(combo_display_text(selected))
                            .size(theme.font_body)
                            .color(theme.text),
                    )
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
    let text_id = ui.make_persistent_id(("editable-combo-text", &id_salt));
    let mut changed = false;
    let width = width.min(ui.available_width()).max(120.0);
    let height = theme.control_height_md;
    let arrow_width = 28.0;
    let field_width = (width - arrow_width).max(60.0);
    let radius = control_radius(&theme);
    let enabled = ui.is_enabled();
    let planned = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
    let hovered = enabled && ui.rect_contains_pointer(planned);
    let pressed = enabled
        && ui.input(|input| {
            input.pointer.primary_down()
                && input
                    .pointer
                    .hover_pos()
                    .is_some_and(|pos| planned.contains(pos))
        });
    let (outer_rect, outer_response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter().clone();
    paint_control_surface(&painter, outer_rect, radius, &theme, hovered, pressed);
    let text_color = if enabled {
        theme.text
    } else {
        theme.text_disabled
    };
    let (text_response, arrow_response) = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(outer_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.spacing_mut().interact_size.y = height;
                let visuals = ui.visuals_mut();
                visuals.weak_text_color = Some(theme.watermark);
                visuals.override_text_color = None;
                let text = ui.add_sized(
                    egui::vec2(field_width, height),
                    egui::TextEdit::singleline(value)
                        .id(text_id)
                        .frame(
                            egui::Frame::NONE
                                .inner_margin(egui::Margin::symmetric(FORM_TEXT_INSET, 0)),
                        )
                        .hint_text(water_text)
                        .text_color(text_color)
                        .align(egui::Align2::LEFT_CENTER),
                );
                let (rect, arrow) = ui.allocate_exact_size(
                    egui::vec2((width - field_width).max(1.0), height),
                    egui::Sense::click(),
                );
                if ui.is_rect_visible(rect) {
                    let center = rect.center();
                    let size = egui::vec2(9.0, 5.0);
                    let points = vec![
                        egui::pos2(center.x - size.x / 2.0, center.y - size.y / 2.0),
                        egui::pos2(center.x + size.x / 2.0, center.y - size.y / 2.0),
                        egui::pos2(center.x, center.y + size.y / 2.0),
                    ];
                    ui.painter().add(egui::Shape::convex_polygon(
                        points,
                        if enabled {
                            theme.text
                        } else {
                            theme.text_disabled
                        },
                        egui::Stroke::NONE,
                    ));
                }
                (text, arrow)
            },
        )
        .inner;
    let arrow_response =
        arrow_response.on_hover_text(crate::components::notice::CANDIDATE_LIST_HOVER_HINT);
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
    let response = text_response.union(arrow_response).union(outer_response);
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_EDITABLE_COMBO,
        || format!("id={id_salt:?} 水印={water_text}"),
        &response,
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

/// 3FUI ModernCheckBox：22px 框体 / 圆角 5 / 32px 控件高 / 文字间距 10px。
///
/// 未选为 220 灰 α40（hover α60 / pressed α80）+ 1px `checkbox_border` 可辨轮廓
/// （深 #A8A8A8 / 浅 #808080，叠 #181818/#363636 均 ≥3:1）；选中为 OliveDrab #6B8E23
/// + 白色勾号（不再叠加轮廓）。禁用时框体、轮廓与勾号统一压暗。
pub fn param_checkbox(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    value: &mut bool,
) -> egui::Response {
    let theme = theme(ui);
    checkbox_with_metrics(
        ui,
        text,
        value,
        theme.checkbox_size,
        theme.checkbox_radius,
        CHECKBOX_TEXT_GAP,
    )
}

/// 列表专用复选框：20px 框体 / 圆角 3 / 文字间距 10px（3FUI `抽流` 列表规格）。
///
/// 颜色与 [`param_checkbox`] 相同（灰 α40 未选 + 可辨轮廓 / OliveDrab 选中 + 白勾）。
pub fn list_checkbox(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    value: &mut bool,
) -> egui::Response {
    checkbox_with_metrics(ui, text, value, 20.0, 3, CHECKBOX_TEXT_GAP)
}

fn checkbox_with_metrics(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    value: &mut bool,
    size: f32,
    radius: u8,
    text_gap: f32,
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
    let height = galley.size().y.max(theme.checkbox_control_height).max(size);
    let gap = if galley.size().x > 0.0 { text_gap } else { 0.0 };
    let width = size + gap + galley.size().x;
    let (rect, mut response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let mut toggled = enabled && response.clicked();
    if enabled
        && response.has_focus()
        && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Space))
    {
        toggled = true;
    }
    if toggled {
        if response.clicked() {
            response.request_focus();
        }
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
    let pressed = enabled && response.is_pointer_button_down_on();
    let base = if pressed {
        theme.checkbox_pressed_bg
    } else {
        blend_color(theme.checkbox_bg, theme.checkbox_hover_bg, hover_t)
    };
    let disabled_dim = if enabled { 1.0 } else { 0.55 };
    let fill = blend_color(base, theme.checkbox_bg_checked, check_t).gamma_multiply(disabled_dim);
    let radius = egui::CornerRadius::same(radius);
    ui.painter().rect_filled(box_rect, radius, fill);
    let outline_progress = (1.0 - check_t).clamp(0.0, 1.0);
    if outline_progress > 0.01 {
        let outline = if enabled {
            theme.checkbox_border
        } else {
            theme.checkbox_border.gamma_multiply(disabled_dim)
        };
        ui.painter().rect_stroke(
            box_rect,
            radius,
            egui::Stroke::new(1.0, outline.gamma_multiply(outline_progress)),
            egui::StrokeKind::Inside,
        );
    }
    if check_t > 0.0 {
        let stroke = egui::Stroke::new(
            2.2,
            theme.checkbox_check.gamma_multiply(check_t * disabled_dim),
        );
        let check_left = box_rect.left() + size * 0.20;
        let check_mid = box_rect.left() + size * 0.43;
        let check_right = box_rect.right() - size * 0.20;
        let check_mid_y = box_rect.center().y + size * 0.02;
        let check_top_y = box_rect.top() + size * 0.24;
        let check_bottom_y = box_rect.bottom() - size * 0.22;
        ui.painter().line_segment(
            [
                egui::pos2(check_left, check_mid_y),
                egui::pos2(check_mid, check_bottom_y),
            ],
            stroke,
        );
        ui.painter().line_segment(
            [
                egui::pos2(check_mid, check_bottom_y),
                egui::pos2(check_right, check_top_y),
            ],
            stroke,
        );
    }
    let text_left = box_rect.right() + gap;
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

/// BooleanSwitch（3FUI：55×32 胶囊轨道 + 24px 圆形滑块；关灰 α40、开 MediumSlateBlue、
/// 轨道 2px `switch_border` 描边、knob #DCDCDC 且 padding 4 / 无旋钮描边）。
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
        let switch_size = egui::vec2(theme.switch_width, theme.switch_height);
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
        let track_radius = egui::CornerRadius::same((switch_size.y * 0.5) as u8);
        ui.painter().rect_filled(track, track_radius, track_fill);
        ui.painter().rect_stroke(
            track,
            track_radius,
            egui::Stroke::new(2.0, theme.switch_border),
            egui::StrokeKind::Inside,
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
                |ui| with_no_text_edit_focus_stroke(ui, &theme, |ui| ui.add(slider)),
            )
            .inner
        })
        .inner
    })
    .inner
    .into()
}

/// 参数滑块语义色（3FUI `ExcellentTrackBar` 覆写）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliderTone {
    /// IndianRed：VAD 阈值等危险/高阈值参数。
    IndianRed,
    /// OliveDrab：最短语音、最短静音、质量评测相关参数。
    OliveDrab,
    /// CornflowerBlue：一般阈值/默认音频调整参数。
    CornflowerBlue,
    /// MediumPurple：色彩管理相关参数。
    MediumPurple,
}

impl SliderTone {
    /// 全部语义色（演示/测试遍历用）。
    pub const ALL: [Self; 4] = [
        Self::IndianRed,
        Self::OliveDrab,
        Self::CornflowerBlue,
        Self::MediumPurple,
    ];

    /// 当前主题下的滑块常态把手填充色（深/浅色均保证白字对比 ≥4.5:1）。
    #[must_use]
    pub fn color(self, theme: &Theme) -> egui::Color32 {
        self.color_for_state(theme, SliderVisualState::Inactive)
    }

    /// 当前主题 + 交互状态下的把手填充色。
    ///
    /// 状态色从主题常态 token 派生：hover 混入 5% 白，pressed 混入 10% 黑；
    /// 深/浅两套基础 token 均留出余量，使三种状态上白字都保持 ≥4.5:1。
    #[must_use]
    pub fn color_for_state(self, theme: &Theme, state: SliderVisualState) -> egui::Color32 {
        let base = match self {
            Self::IndianRed => theme.slider_tone_red,
            Self::OliveDrab => theme.slider_tone_olive,
            Self::CornflowerBlue => theme.slider_tone_blue,
            Self::MediumPurple => theme.slider_tone_purple,
        };
        match state {
            SliderVisualState::Inactive => base,
            SliderVisualState::Hovered => blend_color(base, egui::Color32::WHITE, 0.05),
            SliderVisualState::Pressed => blend_color(base, egui::Color32::BLACK, 0.10),
        }
    }
}

/// 彩色参数滑块的交互状态（用于语义把手填充色的对比度约束）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliderVisualState {
    /// 常态。
    Inactive,
    /// 指针悬停（基础色混 5% 白）。
    Hovered,
    /// 按下/拖动（基础色混 10% 黑）。
    Pressed,
}

/// 参数滑块朝向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliderOrientation {
    /// 水平：min 在左、max 在右。
    Horizontal,
    /// 竖直（响度/色彩列）：max 在上、min 在下（3FUI ExcellentTrackBar 竖排）。
    Vertical,
}

/// [`param_slider`] 的外观与几何选项。
///
/// 默认横向把手 38×28、圆角 4、显示 1 位小数；音频响度用
/// [`Self::audio_loudness`]（竖排 42×30 把手、整数显示）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamSliderOptions {
    /// 朝向。
    pub orientation: SliderOrientation,
    /// 语义色。
    pub tone: SliderTone,
    /// 控件期望宽度（横向为总宽；竖排为列宽，至少等于把手宽）。
    pub width: f32,
    /// 控件期望高度（竖排为总高；横向至少等于把手高）。
    pub height: f32,
    /// 把手宽。
    pub thumb_width: f32,
    /// 把手高。
    pub thumb_height: f32,
    /// 把手圆角。
    pub thumb_radius: u8,
    /// 把手值文本小数位。
    pub decimals: usize,
    /// 拖动/键盘步长。
    pub step: f64,
}

impl ParamSliderOptions {
    /// 水平参数滑块：默认把手 38×28、圆角 4、1 位小数、step 0.1、控件高 28。
    #[must_use]
    pub const fn horizontal(tone: SliderTone, width: f32) -> Self {
        Self {
            orientation: SliderOrientation::Horizontal,
            tone,
            width,
            height: 28.0,
            thumb_width: 38.0,
            thumb_height: 28.0,
            thumb_radius: 4,
            decimals: 1,
            step: 0.1,
        }
    }

    /// 竖直参数滑块：默认把手 38×28、圆角 4、1 位小数、step 0.1。
    #[must_use]
    pub const fn vertical(tone: SliderTone, width: f32, height: f32) -> Self {
        Self {
            orientation: SliderOrientation::Vertical,
            tone,
            width,
            height,
            thumb_width: 38.0,
            thumb_height: 28.0,
            thumb_radius: 4,
            decimals: 1,
            step: 0.1,
        }
    }

    /// 音频响度竖排滑块：42×30 把手、列宽 42、整数显示、step 1。
    #[must_use]
    pub const fn audio_loudness(tone: SliderTone, height: f32) -> Self {
        Self {
            orientation: SliderOrientation::Vertical,
            tone,
            width: 42.0,
            height,
            thumb_width: 42.0,
            thumb_height: 30.0,
            thumb_radius: 4,
            decimals: 0,
            step: 1.0,
        }
    }

    /// 设置把手尺寸。
    #[must_use]
    pub const fn with_thumb_size(mut self, width: f32, height: f32) -> Self {
        self.thumb_width = width;
        self.thumb_height = height;
        self
    }

    /// 设置显示小数位。
    #[must_use]
    pub const fn with_decimals(mut self, decimals: usize) -> Self {
        self.decimals = decimals;
        self
    }

    /// 设置键盘/拖动步长。
    #[must_use]
    pub const fn with_step(mut self, step: f64) -> Self {
        self.step = step;
        self
    }
}

/// 格式化参数滑块把手内的值文本。
fn format_param_slider_value(value: f64, decimals: usize) -> String {
    if !value.is_finite() {
        return "--".to_owned();
    }
    let decimals = decimals.min(6);
    let rounded = round_to_decimals(value, decimals);
    let rounded = if rounded == 0.0 { 0.0 } else { rounded };
    format!("{rounded:.decimals$}")
}

fn slider_step(options: &ParamSliderOptions, lo: f64, hi: f64) -> f64 {
    if options.step.is_finite() && options.step > 0.0 {
        options.step
    } else if hi > lo {
        ((hi - lo) / 100.0).max(f64::EPSILON)
    } else {
        1.0
    }
}

/// 3FUI 参数滑块公共原语（`ExcellentTrackBar` 等效外观 + 键盘/拖动交互）。
///
/// - 细轨高 `theme.slider_rail_height`（6px）、白 α120（浅色黑 α120）、无 trailing fill；
/// - 把手为 `thumb_width × thumb_height`（默认 38×28，音频响度 42×30）圆角 4 的语义色块，
///   居中白字显示格式化值（默认 1 位小数，可配置）；常态/悬停/按下使用
///   [`SliderTone::color_for_state`] 的加深填充，深/浅主题白字均 ≥4.5:1；
/// - 横向 min 在左 / max 在右；竖向 max 在上 / min 在下；点击轨道、按住拖动均更新数值；
/// - 聚焦后 `←/↓` 减一步、`→/↑` 加一步、`PageUp/PageDown` ±10 步、`Home/End` 到端点；
/// - 禁用态（父级 `ui.add_enabled_ui(false, ..)`）不响应且把手压暗；深浅主题均走显式 token。
///
/// 页面典型用法：
/// - Whisper / 音量：`ParamSliderOptions::horizontal(SliderTone::CornflowerBlue, 150.0)`
///   `.with_step(0.1).with_decimals(1)`；
/// - 音频响度列：`ParamSliderOptions::audio_loudness(SliderTone::IndianRed, 140.0)`；
/// - 色彩列：`ParamSliderOptions::vertical(SliderTone::MediumPurple, 42.0, 120.0)`。
pub fn param_slider(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    options: ParamSliderOptions,
) -> egui::Response {
    let theme = theme(ui);
    let enabled = ui.is_enabled();
    let width = options.width.max(options.thumb_width).max(1.0);
    let height = options.height.max(options.thumb_height).max(1.0);
    let id = ui.make_persistent_id(("param-slider", &id_salt));
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let mut response = ui.interact(rect, id, egui::Sense::click_and_drag());
    let (start, end) = (*range.start(), *range.end());
    let (lo, hi) = if start.is_finite() && end.is_finite() {
        (start.min(end), start.max(end))
    } else {
        (0.0, 1.0)
    };
    let old_value = *value;
    let step = slider_step(&options, lo, hi);
    let precision = options.decimals.saturating_add(6).min(12);

    let geometry = |value: f64| -> (egui::Rect, egui::Rect) {
        let rail = theme.slider_rail_height.max(1.0);
        let fraction = if hi > lo {
            if value.is_finite() {
                ((value.clamp(lo, hi) - lo) / (hi - lo)) as f32
            } else {
                0.0
            }
        } else {
            0.5
        };
        match options.orientation {
            SliderOrientation::Horizontal => {
                let track_left = rect.left() + options.thumb_width * 0.5;
                let track_right = rect.right() - options.thumb_width * 0.5;
                let track_width = (track_right - track_left).max(1.0);
                let track_rect = egui::Rect::from_center_size(
                    egui::pos2(rect.center().x, rect.center().y),
                    egui::vec2(track_width, rail),
                );
                let center_x = track_left + fraction * track_width;
                let thumb_rect = egui::Rect::from_center_size(
                    egui::pos2(center_x, rect.center().y),
                    egui::vec2(options.thumb_width, options.thumb_height),
                );
                (track_rect, thumb_rect)
            }
            SliderOrientation::Vertical => {
                let track_top = rect.top() + options.thumb_height * 0.5;
                let track_bottom = rect.bottom() - options.thumb_height * 0.5;
                let track_height = (track_bottom - track_top).max(1.0);
                let track_rect = egui::Rect::from_center_size(
                    egui::pos2(rect.center().x, rect.center().y),
                    egui::vec2(rail, track_height),
                );
                // 竖向：高值在上（max 在上、min 在下）。
                let center_y = track_bottom - fraction * track_height;
                let thumb_rect = egui::Rect::from_center_size(
                    egui::pos2(rect.center().x, center_y),
                    egui::vec2(options.thumb_width, options.thumb_height),
                );
                (track_rect, thumb_rect)
            }
        }
    };

    if enabled && hi > lo {
        let (_, pointer_track) = geometry(*value);
        let pointer_track = match options.orientation {
            SliderOrientation::Horizontal => {
                let left = rect.left() + options.thumb_width * 0.5;
                let right = rect.right() - options.thumb_width * 0.5;
                egui::Rect::from_min_max(
                    egui::pos2(left, pointer_track.center().y),
                    egui::pos2(right, pointer_track.center().y),
                )
            }
            SliderOrientation::Vertical => {
                let top = rect.top() + options.thumb_height * 0.5;
                let bottom = rect.bottom() - options.thumb_height * 0.5;
                egui::Rect::from_min_max(
                    egui::pos2(pointer_track.center().x, top),
                    egui::pos2(pointer_track.center().x, bottom),
                )
            }
        };
        if let Some(pointer) = response.interact_pointer_pos() {
            let fraction = match options.orientation {
                SliderOrientation::Horizontal => ((pointer.x - pointer_track.left())
                    / pointer_track.width().max(1.0))
                .clamp(0.0, 1.0),
                SliderOrientation::Vertical => (1.0
                    - (pointer.y - pointer_track.top()) / pointer_track.height().max(1.0))
                .clamp(0.0, 1.0),
            };
            let raw = lo + f64::from(fraction) * (hi - lo);
            let snapped = lo + ((raw - lo) / step).round() * step;
            let next = round_to_decimals(snapped, precision).clamp(lo, hi);
            *value = next;
        }
        if response.clicked() || response.drag_started() || response.is_pointer_button_down_on() {
            response.request_focus();
        }
        if response.has_focus() {
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
            let mut steps = 0_i32;
            let mut absolute: Option<f64> = None;
            ui.input_mut(|input| {
                if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
                    || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
                {
                    steps -= 1;
                }
                if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
                    || input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)
                {
                    steps += 1;
                }
                if input.consume_key(egui::Modifiers::NONE, egui::Key::PageDown) {
                    steps -= 10;
                }
                if input.consume_key(egui::Modifiers::NONE, egui::Key::PageUp) {
                    steps += 10;
                }
                if input.consume_key(egui::Modifiers::NONE, egui::Key::Home) {
                    absolute = Some(lo);
                }
                if input.consume_key(egui::Modifiers::NONE, egui::Key::End) {
                    absolute = Some(hi);
                }
            });
            if let Some(target) = absolute {
                *value = target;
            } else if steps != 0 {
                let base = if value.is_finite() { *value } else { lo };
                *value = round_to_decimals(base + f64::from(steps) * step, precision).clamp(lo, hi);
            }
        }
    }

    let (track_rect, thumb_rect) = geometry(*value);
    let rail = theme.slider_rail_height.max(1.0);
    let painter = ui.painter();
    if ui.is_rect_visible(rect) {
        let track_color = if enabled {
            theme.slider_track
        } else {
            theme.slider_track.gamma_multiply(0.6)
        };
        painter.rect_filled(
            track_rect,
            egui::CornerRadius::same((rail * 0.5).round() as u8),
            track_color,
        );
        let state = if !enabled {
            SliderVisualState::Inactive
        } else if response.is_pointer_button_down_on() || response.dragged() {
            SliderVisualState::Pressed
        } else if response.hovered() {
            SliderVisualState::Hovered
        } else {
            SliderVisualState::Inactive
        };
        let tone = options.tone.color_for_state(&theme, state);
        let thumb_fill = if enabled {
            tone
        } else {
            tone.gamma_multiply(0.45)
        };
        painter.rect_filled(
            thumb_rect,
            egui::CornerRadius::same(options.thumb_radius),
            thumb_fill,
        );
        let value_text = format_param_slider_value(*value, options.decimals);
        painter.text(
            thumb_rect.center(),
            egui::Align2::CENTER_CENTER,
            value_text.as_str(),
            egui::FontId::proportional(theme.font_small),
            if enabled {
                egui::Color32::WHITE
            } else {
                egui::Color32::from_white_alpha(150)
            },
        );
    }
    if (*value - old_value).abs() > f64::EPSILON {
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::slider(
            enabled,
            *value,
            format_param_slider_value(*value, options.decimals),
        )
    });
    response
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
                        changed |= with_no_text_edit_focus_stroke(ui, &theme, |ui| {
                            ui.add_sized(egui::vec2(drag_width, theme.control_height), drag)
                                .changed()
                        });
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

/// 3FUI 多行编辑器：灰 α40 表面、圆角 10、无边框、四边内边距 10、等宽字体 + 中文换行。
///
/// 行号槽暂由页面需要时在外部组合（本原语保持文本缓冲/焦点行为与旧接口一致）。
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
        let enabled = ui.is_enabled();
        let id = ui.make_persistent_id("multiline-edit");
        let height = theme.control_height_md * rows.max(1) as f32;
        let width = width.min(ui.available_width()).max(48.0);
        let radius = control_radius(&theme);
        let planned = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, height));
        let hovered = enabled && ui.rect_contains_pointer(planned);
        let pressed = enabled
            && ui.input(|input| {
                input.pointer.primary_down()
                    && input
                        .pointer
                        .hover_pos()
                        .is_some_and(|pos| planned.contains(pos))
            });
        let (rect, outer_response) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        let painter = ui.painter().clone();
        paint_control_surface(&painter, rect, radius, &theme, hovered, pressed);
        let text_color = if enabled {
            theme.text
        } else {
            theme.text_disabled
        };
        let inner = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    ui.spacing_mut().interact_size.y = theme.control_height_md;
                    let visuals = ui.visuals_mut();
                    visuals.weak_text_color = Some(theme.watermark);
                    visuals.override_text_color = None;
                    ui.add_sized(
                        egui::vec2(width, height),
                        egui::TextEdit::multiline(buffer)
                            .id(id)
                            .hint_text(placeholder)
                            .desired_rows(rows)
                            .desired_width(width)
                            .font(egui::TextStyle::Monospace)
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(10)))
                            .text_color(text_color),
                    )
                },
            )
            .inner;
        inner.union(outer_response)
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
    let list_row_height = 26.0 + 6.0 + ui.spacing().item_spacing.y;
    let scroll_output = egui::ScrollArea::vertical()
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
                            egui::TextEdit::singleline(item).frame(plain_text_edit_frame(
                                &theme,
                                egui::Margin::symmetric(6, 2),
                            )),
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
    crate::wheel::record_scroll_target(
        ui,
        &scroll_output,
        crate::wheel::TargetKind::Rows,
        list_row_height,
    );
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
    /// 本帧主键点击落在表格主体可见内容区的空白处（表头之下、滚动槽之外、非任何行项目带/
    /// 行内交互控件/弹出层，且不是拖动）。调用方据此清除自己的单选/多选状态；
    /// 行被点击（`clicked` / `double_clicked`）时恒为 false，行点击优先。
    pub background_clicked: bool,
}

impl TableOutcome {
    /// 是否发生了点击（单击或双击）。
    #[must_use]
    pub fn any_click(&self) -> bool {
        self.clicked.is_some() || self.double_clicked.is_some()
    }
}

/// 通用灰圆角列表壳的 Frame：底 `list_surface`、圆角 10、无边框/外留白。
///
/// 页面自定义列表（例如不是 `TableBuilder` 的工具列表）可直接
/// `list_shell_frame(&theme).show(ui, |ui| ...)` 复用这层表面。
pub fn list_shell_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme.list_surface)
        .corner_radius(theme.corner_lg())
        .stroke(egui::Stroke::NONE)
        .inner_margin(egui::Margin::ZERO)
}

/// 灰圆角列表表格样式：默认表头高 40（[`LIST_HEADER_HEIGHT`]），
/// 比特率可视化等紧凑列表可用 [`ListTableStyle::compact`]（高 36）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListTableStyle {
    /// 表头高度（非法/非正值回退 40）。
    pub header_height: f32,
}

/// 标准列表表头高度 40。
pub const LIST_HEADER_HEIGHT: f32 = 40.0;
/// 紧凑列表表头高度 36（3FUI 比特率可视化）。
pub const LIST_HEADER_HEIGHT_COMPACT: f32 = 36.0;

impl Default for ListTableStyle {
    fn default() -> Self {
        Self::new()
    }
}

impl ListTableStyle {
    /// 标准 40px 表头。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            header_height: LIST_HEADER_HEIGHT,
        }
    }

    /// 紧凑 36px 表头。
    #[must_use]
    pub const fn compact() -> Self {
        Self {
            header_height: LIST_HEADER_HEIGHT_COMPACT,
        }
    }

    /// 自定义表头高度（非有限/非正值保持原值）。
    #[must_use]
    pub fn with_header_height(mut self, height: f32) -> Self {
        if height.is_finite() && height > 0.0 {
            self.header_height = height;
        }
        self
    }
}

/// 动态数据表格（固定行高，3FUI 灰圆角列表壳，表头高 40）。
///
/// - 列宽由 [`TableColumn`] 指定；整表底 #363636、圆角 10、无边框/外留白；
/// - 表头透明同底、Silver 正常字重、高 40、横/列 2px #505050 分隔线；
/// - 选中/悬停行使用同一内缩圆角卡（`list_surface_row_selected` / `list_surface_row_hover`，圆角 12），
///   不逐列铺零圆角整行，无斑马纹；空态保留完整圆角壳；
/// - 单元格提供与队列表格一致的左内边距（基础 8px；首列再加滚动槽 gutter，表头同缩进）；
/// - 支持选中行高亮(`selected`)、单击/双击/键盘、表头列宽拖动、末列贴右；
/// - 行内容由 `add_row(row_index, &mut table_row)` 用 `row.col(|ui| ...)` 填充；
///   行类型为 [`DynTableRow`]，其 `col/response/index/col_index` 与 egui_extras 行一致。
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
    F: FnMut(usize, &mut DynTableRow<'_, '_>),
{
    dyn_table_with_style(
        ui,
        id_salt,
        columns,
        row_count,
        row_height,
        selected,
        ListTableStyle::default(),
        add_row,
    )
}

/// 可指定表头高度（[`ListTableStyle`]，如 36px 紧凑列表）的动态数据表格。
/// 其余几何/交互与 [`dyn_table`] 相同。
#[allow(clippy::too_many_arguments)]
pub fn dyn_table_with_style<F>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    columns: &[TableColumn],
    row_count: usize,
    row_height: f32,
    selected: Option<usize>,
    style: ListTableStyle,
    mut add_row: F,
) -> TableOutcome
where
    F: FnMut(usize, &mut DynTableRow<'_, '_>),
{
    let selected = selected.into_iter().collect();
    dyn_table_impl(
        ui,
        id_salt,
        columns,
        row_count,
        row_height,
        &selected,
        style,
        &mut add_row,
        None::<&mut dyn FnMut(&mut egui::Ui, usize)>,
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
    F: FnMut(usize, &mut DynTableRow<'_, '_>),
{
    dyn_table_impl(
        ui,
        id_salt,
        columns,
        row_count,
        row_height,
        selected,
        ListTableStyle::default(),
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
    F: FnMut(usize, &mut DynTableRow<'_, '_>),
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
        ListTableStyle::default(),
        &mut add_row,
        Some(&mut on_context_menu),
    )
}

/// 行项目带（高亮卡）矩形：相对整行左右内缩 `row_side_inset`，右缘以
/// `table_area_right` 为界。高亮卡绘制、行点击命中判断与表体空白清选共用这一
/// 矩形，确保“高亮卡之外的行侧边空白”与“行项目带（含列间隙与行内控件）”
/// 的边界保持一致。
pub(crate) fn row_item_rect(
    row_rect: egui::Rect,
    row_side_inset: f32,
    table_area_right: f32,
) -> egui::Rect {
    if !row_rect.is_positive() {
        return row_rect;
    }
    let inset = row_side_inset.max(0.0);
    let card_left = row_rect.left() + inset;
    let card_right = (table_area_right - inset).max(card_left);
    egui::Rect::from_min_max(
        egui::pos2(card_left, row_rect.top()),
        egui::pos2(card_right, row_rect.bottom()),
    )
}

/// 判断本帧是否在 `body_rect` 内、行项目带之外发生一次主键左键点击。
///
/// 仅用于表体可见内容矩形（已排除表头与滚动槽）；`button_clicked` 不含拖动，
/// 再排除落入 `row_item_rects`（高亮卡范围，含行内控件与列间隙）、以及被其它
/// 浮层覆盖的位置。行矩形中高亮卡之外的侧边空白不列入 `row_item_rects`，因此
/// 按表体空白处理。
pub(crate) fn body_blank_primary_clicked(
    ctx: &egui::Context,
    table_layer: egui::LayerId,
    body_rect: egui::Rect,
    row_item_rects: &[egui::Rect],
) -> bool {
    if !body_rect.is_positive() {
        return false;
    }
    let Some(pos) = ctx.input(|input| {
        if input.pointer.button_clicked(egui::PointerButton::Primary) {
            input.pointer.interact_pos()
        } else {
            None
        }
    }) else {
        return false;
    };
    body_rect.contains(pos)
        && !row_item_rects.iter().any(|rect| rect.contains(pos))
        && ctx.layer_id_at(pos) == Some(table_layer)
}

/// 通用表格单元格基础左内边距（px）；与队列表格 `QUEUE_CELL_PADDING_LEFT = 8` 一致。
///
/// 首列还会叠加右侧滚动槽预留（即高亮卡左侧 gutter），使首列文字落在高亮卡内
/// `8px` 处；其余列从本列左缘内缩 8px。表头与正文共用同一规则。
pub const DYN_TABLE_CELL_PADDING_LEFT: f32 = 8.0;

/// 通用表格/文件选择器单元格基础右内边距（px）；与
/// [`DYN_TABLE_CELL_PADDING_LEFT`] 对称。
///
/// 行高亮卡右缘（`row_item_rect`）与单元格内容右缘重合，因此右对齐的表头/数据
/// 必须在内容侧自行退让本内边距，避免文字贴住高亮圆角卡右缘。表头与数据行共用
/// 同一规则；左对齐单元格不受影响。
pub const DYN_TABLE_CELL_PADDING_RIGHT: f32 = 8.0;

/// 在右对齐单元格内预留共享右内边距。
///
/// 在 `Layout::right_to_left` 作用域内、添加文字/控件之前调用：`add_space` 将
/// 右对齐光标向左推进 [`DYN_TABLE_CELL_PADDING_RIGHT`]，使后续内容右缘距单元格
/// 右缘（即高亮卡右缘）保留该内边距。表头与数据行共用，保证右缘对齐一致。
pub fn right_aligned_cell_padding(ui: &mut egui::Ui) {
    ui.add_space(DYN_TABLE_CELL_PADDING_RIGHT);
}

/// 共享表格行包装器：与 `egui_extras::TableRow` 接口对齐，并在 `col` 内统一施加
/// 单元格左内边距与圆角高亮所需的视觉规则。调用方照常调用 `row.col(|ui| ...)`。
pub struct DynTableRow<'a, 'b> {
    inner: TableRow<'a, 'b>,
    row_side_inset: f32,
    row_rect: Option<egui::Rect>,
}

impl<'a, 'b> DynTableRow<'a, 'b> {
    fn new(inner: TableRow<'a, 'b>, row_side_inset: f32) -> Self {
        Self {
            inner,
            row_side_inset,
            row_rect: None,
        }
    }

    fn into_inner(self) -> TableRow<'a, 'b> {
        self.inner
    }

    /// 在单元格内添加内容；首列左缩进 `滚动槽 gutter + 8px`，其余列左缩进 `8px`。
    pub fn col<R>(
        &mut self,
        add_cell_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> (egui::Rect, egui::Response) {
        let col_index = self.inner.col_index();
        let left_padding = if col_index == 0 {
            self.row_side_inset.max(0.0) + DYN_TABLE_CELL_PADDING_LEFT
        } else {
            DYN_TABLE_CELL_PADDING_LEFT
        };
        let mut cell_rect = egui::Rect::NOTHING;
        let result = self.inner.col(|ui| {
            // 用 add_space 而非 scope_builder 缩窄 max_rect：既将真实文字/控件右移，
            // 又保持单元格 max_rect 为完整列矩形，列宽求解、末列贴右、滚动槽和现有
            // 列宽几何探针都不受影响。
            cell_rect = ui.max_rect();
            ui.add_space(left_padding);
            add_cell_contents(ui);
        });
        if cell_rect.is_positive() {
            self.row_rect = Some(match self.row_rect {
                Some(existing) => existing.union(cell_rect),
                None => cell_rect,
            });
        }
        result
    }

    /// 本帧已添加单元格的完整列矩形并集（不受 `Response` 首帧/上一帧缓存影响）。
    #[must_use]
    pub fn rect(&self) -> egui::Rect {
        self.row_rect.unwrap_or_else(|| self.inner.response().rect)
    }

    /// 整行所有已添加单元格的联合响应。
    pub fn response(&self) -> egui::Response {
        self.inner.response()
    }

    /// 当前行号。
    pub fn index(&self) -> usize {
        self.inner.index()
    }

    /// 下一列索引。
    pub fn col_index(&self) -> usize {
        self.inner.col_index()
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn dyn_table_impl(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    columns: &[TableColumn],
    row_count: usize,
    row_height: f32,
    selected: &std::collections::BTreeSet<usize>,
    style: ListTableStyle,
    add_row: &mut dyn FnMut(usize, &mut DynTableRow<'_, '_>),
    on_context_menu: Option<&mut dyn FnMut(&mut egui::Ui, usize)>,
) -> TableOutcome {
    let theme = theme(ui);
    #[cfg(test)]
    dyn_table_probe::reset();
    let header_height = if style.header_height.is_finite() && style.header_height > 0.0 {
        style.header_height
    } else {
        theme.table_header_height
    };
    let ctx = ui.ctx().clone();
    let layout_id = ui
        .scope_id()
        .with(("ffmpegfreeui-rs-dyn-table-layout", &id_salt));
    let mut specs: Vec<crate::table_layout::ColumnSpec> = columns
        .iter()
        .map(|column| match column.width {
            ColumnWidth::Fixed(width) => crate::table_layout::ColumnSpec::fixed(width),
            ColumnWidth::Initial(width) => crate::table_layout::ColumnSpec::initial(width),
            ColumnWidth::Remainder => crate::table_layout::ColumnSpec::remainder(),
        })
        .collect();
    // 全部列都是固定宽时（如质量评测：文件 + 4 个指标），把余量交给首列文件，
    // 指标列保持固定宽；其余表格由 Remainder 列吃余量。
    if !specs.is_empty() && !specs.iter().any(|spec| spec.grow) {
        specs[0].grow = true;
    }
    // 每个通用表格按稳定的 `id_salt` 文本拥有独立持久化键（不同表不串值）；
    // 数据目录根由 app / 页面下发，未下发时只做会话内保存。
    let widths_layout_key = crate::table_layout::table_widths_layout_key(&format!("{id_salt:?}"));
    let widths_root = crate::table_layout::persisted_table_root(&ctx);
    let default_preferred_widths: Vec<f32> = specs.iter().map(|spec| spec.preferred).collect();
    let preferred_widths = crate::table_layout::load_table_widths(
        &ctx,
        widths_root.as_deref(),
        &widths_layout_key,
        specs.len(),
    )
    .unwrap_or(default_preferred_widths);
    let mut layout_state: crate::table_layout::ColumnLayoutState = ctx
        .data(|data| data.get_temp(layout_id))
        .unwrap_or_default();
    ui.scope(|ui| {
        // 表格单元内的 Label 默认 inert：默认 selectable 会截走整行点击/拖动。
        // TextEdit / ComboBox 等可编辑控件不受该开关影响。
        ui.style_mut().interaction.selectable_labels = false;
        // 3FUI 列表行/表头之间无额外垂直间隔；避免表头与表体之间多出全局 6px。
        ui.spacing_mut().item_spacing.y = 0.0;
        // 3FUI 灰圆角列表壳 token：底 #363636、表头透明同底、选中覆盖灰 α40、
        // 横/列分隔线 #505050。只在该表格作用域内覆盖，不污染全局文本选中色。
        let visuals = ui.visuals_mut();
        visuals.override_text_color = Some(theme.table_row_text);
        visuals.faint_bg_color = egui::Color32::TRANSPARENT;
        visuals.widgets.hovered.weak_bg_fill = theme.list_surface_row_hover;
        visuals.selection.bg_fill = theme.list_row_selected;
        // egui_extras 的行悬停底色取 `widgets.hovered.bg_fill`（会逐列铺零圆角整行）；
        // 置透明后由本函数在内容下方自绘内缩圆角卡，悬停/选中同一规则。
        visuals.widgets.hovered.bg_fill = egui::Color32::TRANSPARENT;
        // egui_extras 表格选中行用 `selection.stroke.color` 覆盖整行文字色；不能用 NONE。
        visuals.selection.stroke = egui::Stroke::new(1.0, theme.table_row_text);
        visuals.widgets.noninteractive.bg_fill = egui::Color32::TRANSPARENT;
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, theme.text);

        let outer_width = ui.available_rect_before_wrap().width().max(1.0);
        // 与 TableBuilder::available_width 同源：vscroll(true) 固定扣除滚动条预留。
        // 列宽、表头带、列竖线与拖动手柄只铺到真实内容右缘，不越过滚动条槽；
        // 外层圆角灰壳仍铺满 outer_width，滚动条位于右侧占位槽内。
        let content_width =
            crate::table_layout::content_width(outer_width, ui.spacing().scroll.allocated_width())
                .max(1.0);
        let row_side_inset = ui.spacing().scroll.allocated_width().max(0.0);
        let table_area_right = ui.cursor().min.x + outer_width;
        let table_layer = ui.layer_id();
        let spacing_x = ui.spacing().item_spacing.x;
        let header_origin = ui.cursor().min;
        let shell_header_rect =
            egui::Rect::from_min_size(header_origin, egui::vec2(outer_width, header_height));
        let header_rect =
            egui::Rect::from_min_size(header_origin, egui::vec2(content_width, header_height));
        let column_widths =
            layout_state.widths_for(&specs, &preferred_widths, content_width, spacing_x);
        // 先占一个背景 Shape 槽位，待 TableBuilder 返回真实高度后再回填圆角灰壳，
        // 这样背景必然在表格内容之下，同时空态也能覆盖完整区域。
        let painter = ui.painter().clone();
        let shell_background = painter.add(egui::Shape::Noop);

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
        let page_rows = ((ui.available_height()
            / (row_height + ui.spacing().item_spacing.y).max(1.0))
        .floor() as usize)
            .max(1);
        // 先按上一帧的焦点行消费按键：必须在创建行之前消费，避免 egui 对焦点行的
        // Space/Enter 假点击（否则会先按单击语义改选择）。
        if let (Some(row), Some(id)) = (kb.focused_row, kb.focused_id)
            && row < row_count
            && ctx.memory(|memory| memory.has_focus(id))
        {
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
                let enter = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
                let space = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Space));
                if enter || space {
                    // 主操作（与双击同义），同时把该行同步为选中行。
                    outcome.activated = Some(row);
                    outcome.keyboard_move = Some(row);
                }
                let menu =
                    ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Menu));
                if menu {
                    outcome.menu_requested = Some(row);
                }
            } else if modifiers.shift
                && ui.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10))
            {
                // WinForms 标准：Shift+F10 打开上下文菜单。
                outcome.menu_requested = Some(row);
            }
            if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                // Esc 释放表格焦点（不形成键盘陷阱；下一次 Esc 交给页面清空选择）。
                if let Some(id) = kb.focused_id {
                    ctx.memory_mut(|memory| memory.surrender_focus(id));
                }
                kb.focused_row = None;
                kb.focused_id = None;
            }
        }
        let mut builder = TableBuilder::new(ui)
            .id_salt(id_salt)
            // egui_extras 默认只 hover：不开启点击感应时 row.response.clicked 永远为 false，
            // 所有使用 dyn_table 的页面（准备文件、预设管理等）都无法选中行。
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

        let mut on_context_menu = on_context_menu;
        let mut header_cells: Vec<egui::Rect> = Vec::with_capacity(columns.len());
        let pointer_pos = ctx.input(|input| input.pointer.interact_pos());
        let mut row_item_rects: Vec<egui::Rect> = Vec::with_capacity(row_count.min(256));
        let table = builder.header(header_height, |mut header| {
            for (column_index, column) in columns.iter().enumerate() {
                header.col(|ui| {
                    let rect = ui.max_rect();
                    header_cells.push(rect);
                    // 表头透明（灰壳在同一背景上透出）；仅文字 + 列竖线 + 底横线。
                    // 表头与正文共用左内边距规则：首列叠加 gutter，其余列 8px。
                    let header_padding = if column_index == 0 {
                        row_side_inset + DYN_TABLE_CELL_PADDING_LEFT
                    } else {
                        DYN_TABLE_CELL_PADDING_LEFT
                    };
                    ui.add_space(header_padding);
                    let label = ui.add(
                        egui::Label::new(
                            egui::RichText::new(column.title)
                                .size(theme.font_body)
                                .color(theme.text),
                        )
                        .selectable(false),
                    );
                    if let Some(tooltip) = column.tooltip {
                        label.on_hover_text(tooltip);
                    }
                });
            }
        });

        let body_output = table.body(|mut body| {
            let body_viewport = body.max_rect();
            let row_painter = body
                .ui_mut()
                .painter()
                .clone()
                .with_clip_rect(body_viewport);
            body.rows(row_height, row_count, |row| {
                let index = row.index();
                // 占位槽位在本行单元格内容之前加入同一绘制层，后回填为行高亮卡，
                // 因而底色位于文字/控件之下，并可跨列与列间隙绘制。
                let highlight_slot = row_painter.add(egui::Shape::Noop);
                let mut wrapped_row = DynTableRow::new(row, row_side_inset);
                // 表格行内控件不进入布局探针（表格可能横向滚动/裁剪，记录会误报）。
                #[cfg(test)]
                crate::layout_probe::pause_recording(|| add_row(index, &mut wrapped_row));
                #[cfg(not(test))]
                add_row(index, &mut wrapped_row);
                let row_bounds = wrapped_row.rect();
                let row = wrapped_row.into_inner();
                if columns.is_empty() {
                    return;
                }
                let response = row.response();
                let row_rect = if row_bounds.is_positive() {
                    row_bounds
                } else {
                    response.rect
                };
                // 高亮卡即行项目带：行矩形中高亮卡之外的侧边 gutter 属于表体空白，
                // 不是行内容。绘制、点击命中与空白清选共用同一矩形。
                let card_rect = row_item_rect(row_rect, row_side_inset, table_area_right);
                if card_rect.is_positive() {
                    row_item_rects.push(card_rect);
                }
                // 指针位于本行纵向带内但不在高亮卡横向范围内（左侧 gutter、右侧滚动槽
                // 或表外 halo）时，按表体空白/滚动槽处理，不抢行点击或行悬停。
                let pointer_on_side_blank = pointer_pos.is_some_and(|pos| {
                    row_rect.y_range().contains(pos.y) && !card_rect.contains(pos)
                });
                let is_selected = selected.contains(&index);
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
                            card_rect,
                            egui::CornerRadius::same(theme.table_row_radius),
                            fill,
                        ),
                    );
                }
                let row_clicked = response.clicked() && !pointer_on_side_blank;
                let row_double_clicked = response.double_clicked() && !pointer_on_side_blank;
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
        crate::wheel::record_scroll_target(
            ui,
            &body_output,
            crate::wheel::TargetKind::Rows,
            row_height,
        );
        #[cfg(test)]
        dyn_table_probe::record(body_output.inner_rect, body_output.content_size);
        if outcome.clicked.is_none()
            && outcome.double_clicked.is_none()
            && body_blank_primary_clicked(
                &ctx,
                table_layer,
                body_output.inner_rect.intersect(egui::Rect::from_min_max(
                    egui::pos2(header_origin.x, body_output.inner_rect.top()),
                    egui::pos2(
                        (table_area_right - row_side_inset).max(header_origin.x),
                        body_output.inner_rect.bottom(),
                    ),
                )),
                &row_item_rects,
            )
        {
            outcome.background_clicked = true;
        }
        let shell_rect = shell_header_rect.union(body_output.inner_rect);
        painter.set(
            shell_background,
            egui::Shape::rect_filled(shell_rect, theme.corner_lg(), theme.list_surface),
        );
        // 横/列分隔线按 3FUI 观测像素绘制为 2px #505050；竖线不伸到圆角区域，
        // 底部横线左右各缩 10px，和 Designer 中列表的 HeaderBorder/Padding 对应。
        let separator = theme.list_header_separator;
        for (index, cell) in header_cells.iter().enumerate() {
            let line_rect = if index + 1 == header_cells.len() {
                egui::Rect::from_min_max(
                    egui::pos2(cell.right() - 2.0, cell.top() + 4.0),
                    egui::pos2(cell.right(), cell.bottom() - 4.0),
                )
            } else {
                let x = cell.right() + spacing_x * 0.5;
                egui::Rect::from_min_max(
                    egui::pos2(x - 1.0, cell.top() + 4.0),
                    egui::pos2(x + 1.0, cell.bottom() - 4.0),
                )
            };
            painter.rect_filled(line_rect, egui::CornerRadius::ZERO, separator);
        }
        if !header_cells.is_empty() {
            let bottom_line = egui::Rect::from_min_max(
                egui::pos2(shell_rect.left() + 10.0, header_rect.bottom() - 2.0),
                egui::pos2(shell_rect.right() - 10.0, header_rect.bottom()),
            );
            painter.rect_filled(bottom_line, egui::CornerRadius::ZERO, separator);
        }
        let resize = crate::table_layout::handle_header_resize(
            ui,
            layout_id,
            &mut layout_state,
            &specs,
            header_rect,
            spacing_x,
        );
        // 只在表头拖动释放提交后落盘；窗口缩放/首帧自适应只重排，不写布局。
        if let Some(committed) = resize.committed {
            crate::table_layout::store_table_widths(
                &ctx,
                widths_root.as_deref(),
                &widths_layout_key,
                &committed,
            );
        }
        ctx.data_mut(|data| data.insert_temp(layout_id, layout_state.clone()));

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

/// 页内 Tab 条高度（3FUI `ModernTabControl.TabStripHeight=55`）。
pub const PAGE_TAB_STRIP_HEIGHT: f32 = 55.0;
/// 页内 Tab 项高（与导航项一致 32）。
pub const PAGE_TAB_ITEM_HEIGHT: f32 = 32.0;
/// 页内 Tab 文本左右 padding（3FUI Designer=20）。
pub const PAGE_TAB_PADDING: f32 = 20.0;
/// 页内 Tab 指示条高度（3FUI `IndicatorHeight=2`）。
pub const PAGE_TAB_INDICATOR_HEIGHT: f32 = 2.0;
/// 页内 Tab 指示条左右缩进（3FUI `IndicatorPadding=10`）。
pub const PAGE_TAB_INDICATOR_INSET: f32 = 10.0;

/// 固定页内 Tab 条（3FUI `ModernTabControl` 参数页内层签）：
/// 条高 55、底 `#242424`（浅色显式浅底）、Tab 居中且文本左右 padding 20、高 32、圆角 6；
/// 选中灰 α80 + 白字（浅色主题为深字）、hover 灰 α40；底部 2px `#1E90FF` 指示条左右缩 10。
///
/// `selected` 指向当前页；点击（或聚焦后 Enter/Space）切换并返回整条响应，切换时 `.changed()`。
pub fn page_tab_bar(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    labels: &[&str],
    selected: &mut usize,
) -> egui::Response {
    let theme = theme(ui);
    let width = ui.available_width().max(1.0);
    let (strip_rect, mut overall) = ui.allocate_exact_size(
        egui::vec2(width, PAGE_TAB_STRIP_HEIGHT),
        egui::Sense::hover(),
    );
    let painter = ui.painter().clone();
    painter.rect_filled(
        strip_rect,
        egui::CornerRadius::ZERO,
        theme.tab_strip_bg_secondary,
    );
    if labels.is_empty() {
        return overall;
    }
    if *selected >= labels.len() {
        *selected = labels.len() - 1;
    }
    let font = egui::FontId::proportional(theme.font_body);
    let galleys: Vec<_> = labels
        .iter()
        .map(|label| painter.layout_no_wrap((*label).to_owned(), font.clone(), theme.tab_text))
        .collect();
    let total_width: f32 = galleys
        .iter()
        .map(|galley| galley.size().x + PAGE_TAB_PADDING * 2.0)
        .sum();
    let mut x = if total_width <= strip_rect.width() {
        strip_rect.center().x - total_width * 0.5
    } else {
        strip_rect.left()
    };
    let enabled = ui.is_enabled();
    let mut changed = false;
    for (index, galley) in galleys.iter().enumerate() {
        let tab_width = galley.size().x + PAGE_TAB_PADDING * 2.0;
        let tab_rect = egui::Rect::from_min_size(
            egui::pos2(x, strip_rect.center().y - PAGE_TAB_ITEM_HEIGHT * 0.5),
            egui::vec2(tab_width, PAGE_TAB_ITEM_HEIGHT),
        );
        x += tab_width;
        let response = ui.interact(
            tab_rect,
            ui.make_persistent_id(("ffmpegfreeui-rs-page-tab", &id_salt, index)),
            egui::Sense::click(),
        );
        let active = index == *selected;
        let hovered = enabled && response.hovered() && !active;
        let fill = if active {
            theme.tab_item_selected_bg
        } else if hovered {
            theme.tab_item_hover_bg
        } else {
            egui::Color32::TRANSPARENT
        };
        if fill.a() > 0 {
            painter.rect_filled(
                tab_rect,
                egui::CornerRadius::same(theme.tab_item_radius),
                fill,
            );
        }
        painter.galley(
            egui::pos2(
                tab_rect.center().x - galley.size().x * 0.5,
                tab_rect.center().y - galley.size().y * 0.5,
            ),
            galley.clone(),
            if active {
                theme.tab_text_selected
            } else {
                theme.tab_text
            },
        );
        if active {
            let inset = PAGE_TAB_INDICATOR_INSET.min((tab_rect.width() * 0.5 - 1.0).max(0.0));
            let indicator = egui::Rect::from_min_max(
                egui::pos2(
                    tab_rect.left() + inset,
                    tab_rect.bottom() - PAGE_TAB_INDICATOR_HEIGHT,
                ),
                egui::pos2(tab_rect.right() - inset, tab_rect.bottom()),
            );
            painter.rect_filled(indicator, egui::CornerRadius::same(1), theme.tab_indicator);
        }
        let keyboard_activate = enabled
            && response.has_focus()
            && ui.input_mut(|input| {
                input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                    || input.consume_key(egui::Modifiers::NONE, egui::Key::Space)
            });
        if enabled && (response.clicked() || keyboard_activate) && !active {
            *selected = index;
            changed = true;
        }
        overall = overall.union(response);
    }
    if changed {
        overall.mark_changed();
    }
    overall
}

/// 内联标题 + 说明（3FUI `HtmlColorLabel` 标题写法）：13pt Silver 标题后接 10pt 说明
/// （深色白 α120 / 浅色显式深灰）；宽窗同一行、说明紧跟标题，窄窗才把说明换到下一行并自动折行。
///
/// 返回整行响应；占用当前可用宽度，适合作为参数/工具分组的首行。
pub fn inline_title_description(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
) -> egui::Response {
    let theme = theme(ui);
    let title_font = egui::FontId::proportional(theme.font_section);
    let description_font = egui::FontId::proportional(theme.font_body);
    let available = ui.available_width().max(1.0);
    let title_galley = ui
        .painter()
        .layout_no_wrap(title.to_owned(), title_font, theme.text);
    if description.is_empty() {
        let height = title_galley.size().y;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(available, height), egui::Sense::hover());
        ui.painter().galley(
            egui::pos2(rect.left(), rect.center().y - title_galley.size().y * 0.5),
            title_galley,
            theme.text,
        );
        return response;
    }
    let inline_gap = 10.0;
    let one_line_description = ui.painter().layout_no_wrap(
        description.to_owned(),
        description_font.clone(),
        theme.text_description,
    );
    let title_width = title_galley.size().x;
    let fits_inline = title_width + inline_gap + one_line_description.size().x <= available + 0.01;
    if fits_inline {
        let height = title_galley.size().y.max(one_line_description.size().y);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(available, height), egui::Sense::hover());
        let painter = ui.painter();
        painter.galley(
            egui::pos2(rect.left(), rect.center().y - title_galley.size().y * 0.5),
            title_galley,
            theme.text,
        );
        painter.galley(
            egui::pos2(
                rect.left() + title_width + inline_gap,
                rect.center().y - one_line_description.size().y * 0.5,
            ),
            one_line_description,
            theme.text_description,
        );
        response
    } else {
        let wrapped_job = cjk_layout_job(
            description.to_owned(),
            description_font,
            theme.text_description,
            available,
        );
        let wrapped_description = ui.painter().layout_job(wrapped_job);
        let line_gap = 2.0;
        let height = title_galley.size().y + line_gap + wrapped_description.size().y;
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(available, height), egui::Sense::hover());
        let painter = ui.painter();
        painter.galley(
            egui::pos2(rect.left(), rect.top()),
            title_galley,
            theme.text,
        );
        painter.galley(
            egui::pos2(
                rect.left(),
                rect.top() + height - wrapped_description.size().y,
            ),
            wrapped_description,
            theme.text_description,
        );
        response
    }
}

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
    let output = egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink([false, false])
        .show(ui, add_contents);
    crate::wheel::record_scroll_target(ui, &output, crate::wheel::TargetKind::Page, 0.0);
    output.inner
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
    let output = egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink([false, false])
        .show(ui, add_contents);
    crate::wheel::record_scroll_target(ui, &output, crate::wheel::TargetKind::Page, 0.0);
    output.inner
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

/// 3FUI 语义按钮文字色（按钮底色统一为灰 α40 表面，语义仅改变文字色）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonTone {
    /// 默认中性：Silver（浅色深灰）。
    Neutral,
    /// 主操作/添加：YellowGreen（浅色深绿）。
    Positive,
    /// 移动/上移/下移：CornflowerBlue（浅色深蓝）。
    Move,
    /// 删除/移除：IndianRed（浅色深红）。
    Danger,
    /// 警告/需注意：Orange（浅色深橙）。
    Warning,
}

impl ButtonTone {
    /// 全部语义档位（演示/测试遍历用）。
    pub const ALL: [Self; 5] = [
        Self::Neutral,
        Self::Positive,
        Self::Move,
        Self::Danger,
        Self::Warning,
    ];

    /// 当前主题下的语义文字色。
    #[must_use]
    pub fn color(self, theme: &Theme) -> egui::Color32 {
        match self {
            Self::Neutral => theme.tone_neutral,
            Self::Positive => theme.tone_positive,
            Self::Move => theme.tone_move,
            Self::Danger => theme.tone_danger,
            Self::Warning => theme.tone_warning,
        }
    }
}

/// 按钮表面三态 token（inactive / hovered / pressed）。
///
/// 默认取主题 `button_bg` / `button_bg_hover` / `button_bg_pressed`；页面需要
/// 特例表面（如准备页 3FUI 64/79/94、单层面板复制按钮）时显式构造，不再各自
/// 改写 `ui.visuals_mut().widgets`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ButtonSurface {
    /// 常态表面。
    pub inactive: egui::Color32,
    /// 悬停表面。
    pub hovered: egui::Color32,
    /// 按下表面。
    pub pressed: egui::Color32,
}

impl ButtonSurface {
    /// 主题按钮表面（`button_bg*`）。
    #[must_use]
    pub fn themed(theme: &Theme) -> Self {
        Self {
            inactive: theme.button_bg,
            hovered: theme.button_bg_hover,
            pressed: theme.button_bg_pressed,
        }
    }
}

/// 共享尺寸按钮样式：表面三态 + 圆角/字号/文字色/描边 + 可选 widget 状态覆盖。
#[derive(Debug, Clone, Copy)]
pub struct ButtonStyle {
    /// 常态/悬停/按下表面。
    pub surface: ButtonSurface,
    /// 按钮圆角（`None` = 沿用主题默认圆角）。
    pub radius: Option<egui::CornerRadius>,
    /// 字号。
    pub font_size: f32,
    /// 文字色（`None` = 沿用主题按钮文字色）。
    pub text_color: Option<egui::Color32>,
    /// 按钮描边（`None` = 无描边）。
    pub stroke: Option<egui::Stroke>,
    /// 四态前景色覆盖（`None` = 沿用主题）。
    pub state_fg: Option<egui::Color32>,
    /// 四态背景描边覆盖（`None` = 沿用主题）。
    pub state_bg_stroke: Option<egui::Stroke>,
    /// 四态圆角覆盖（`None` = 沿用主题）。
    pub state_radius: Option<egui::CornerRadius>,
    /// 四态 expansion 覆盖（`None` = 沿用主题）。
    pub expansion: Option<f32>,
}

impl ButtonStyle {
    /// 主题按钮样式（`button_bg*`）。
    #[must_use]
    pub fn themed(theme: &Theme, font_size: f32, radius: Option<egui::CornerRadius>) -> Self {
        Self {
            surface: ButtonSurface::themed(theme),
            radius,
            font_size,
            text_color: None,
            stroke: None,
            state_fg: None,
            state_bg_stroke: None,
            state_radius: None,
            expansion: None,
        }
    }
}

/// 把共享按钮样式写入当前作用域的 widget visuals。
///
/// 供 [`surface_button`] / [`surface_menu_button`] 与需要原生 `MenuButton` 同款
/// 表面的作用域复用；页面不再直接操作 `visuals_mut().widgets`。
pub fn apply_button_style(ui: &mut egui::Ui, style: &ButtonStyle) {
    let widgets = &mut ui.visuals_mut().widgets;
    widgets.inactive.weak_bg_fill = style.surface.inactive;
    widgets.hovered.weak_bg_fill = style.surface.hovered;
    widgets.active.weak_bg_fill = style.surface.pressed;
    widgets.open.weak_bg_fill = style.surface.pressed;
    if style.state_fg.is_none()
        && style.state_bg_stroke.is_none()
        && style.state_radius.is_none()
        && style.expansion.is_none()
    {
        return;
    }
    let fg = style.state_fg.map(|color| egui::Stroke::new(1.0, color));
    for widget in [
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        if let Some(fg) = fg {
            widget.fg_stroke = fg;
        }
        if let Some(stroke) = style.state_bg_stroke {
            widget.bg_stroke = stroke;
        }
        if let Some(radius) = style.state_radius {
            widget.corner_radius = radius;
        }
        if let Some(expansion) = style.expansion {
            widget.expansion = expansion;
        }
    }
}

fn styled_button_widget(
    text: &str,
    width: f32,
    height: f32,
    style: &ButtonStyle,
) -> egui::Button<'static> {
    let mut rich = egui::RichText::new(text.to_owned()).size(style.font_size);
    if let Some(color) = style.text_color {
        rich = rich.color(color);
    }
    let mut button = egui::Button::new(rich)
        .min_size(egui::vec2(width, height))
        .stroke(style.stroke.unwrap_or(egui::Stroke::NONE));
    if let Some(radius) = style.radius {
        button = button.corner_radius(radius);
    }
    button
}

/// 统一尺寸表面按钮（启用/禁用）；启用状态与 hover/pressed 由共享样式驱动。
pub fn surface_button_enabled(
    ui: &mut egui::Ui,
    text: &str,
    width: f32,
    height: f32,
    style: ButtonStyle,
    enabled: bool,
) -> egui::Response {
    ui.scope(|ui| {
        apply_button_style(ui, &style);
        ui.add_enabled(enabled, styled_button_widget(text, width, height, &style))
    })
    .inner
}

/// 统一尺寸表面按钮（启用）。
pub fn surface_button(
    ui: &mut egui::Ui,
    text: &str,
    width: f32,
    height: f32,
    style: ButtonStyle,
) -> egui::Response {
    surface_button_enabled(ui, text, width, height, style, true)
}

/// 居中标签的共享表面按钮（整行/固定宽复制按钮）。
///
/// 与旧页面 `ui.add_sized(vec2(width, height), Button)` 的布局等价：标签在按钮内
/// 水平居中。`surface_button` 直接 `add_enabled(Button::min_size)` 时会继承父级
/// 布局的文本对齐方式，整行按钮在纵向布局下会变成左对齐；需要与 v0.11.0 原生
/// 视觉一致的整行/固定宽按钮使用本函数。
pub fn surface_button_centered(
    ui: &mut egui::Ui,
    text: &str,
    width: f32,
    height: f32,
    style: ButtonStyle,
) -> egui::Response {
    ui.scope(|ui| {
        apply_button_style(ui, &style);
        ui.add_sized(
            egui::vec2(width, height),
            styled_button_widget(text, width, height, &style),
        )
    })
    .inner
}

/// 带共享按钮表面的原生菜单按钮（队列工具条等）；`add_contents` 为菜单内容。
pub fn surface_menu_button(
    ui: &mut egui::Ui,
    text: &str,
    style: ButtonStyle,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    ui.scope(|ui| {
        apply_button_style(ui, &style);
        ui.menu_button(text, add_contents).response
    })
    .inner
}

/// 继承全局主题样式的普通按钮（等价 `ui.add(egui::Button::new(text))`）。
pub fn plain_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(text))
}

/// 继承全局主题样式的普通按钮（带启用状态）。
pub fn plain_button_enabled(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(text))
}

/// 继承全局主题样式的普通按钮（固定尺寸；等价 `ui.add_sized(size, Button::new(text))`）。
pub fn plain_button_sized(ui: &mut egui::Ui, text: &str, size: egui::Vec2) -> egui::Response {
    ui.add_sized(size, egui::Button::new(text))
}

/// 3FUI 语义按钮：统一灰 α40/hover α60/pressed α80 表面、圆角 10、高 32、无边框，
/// 仅文字色随 [`ButtonTone`] 变化。`min_width` 为最小宽度（0 表示按内容自适应）。
pub fn semantic_button(
    ui: &mut egui::Ui,
    text: &str,
    tone: ButtonTone,
    min_width: f32,
) -> egui::Response {
    let theme = theme(ui);
    let enabled = ui.is_enabled();
    let text_color = if enabled {
        tone.color(&theme)
    } else {
        theme.text_disabled
    };
    let radius = control_radius(&theme);
    ui.scope(|ui| {
        apply_control_visuals(ui, &theme);
        // egui 0.37 的 Button 文本色取当前状态 WidgetVisuals.fg_stroke（不是 RichText.color），
        // 语义色必须写入四个状态的 fg_stroke；全局 override_text_color 也需在本作用域放开。
        ui.visuals_mut().override_text_color = None;
        let text_stroke = egui::Stroke::new(1.0, text_color);
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.fg_stroke = text_stroke;
        widgets.hovered.fg_stroke = text_stroke;
        widgets.active.fg_stroke = text_stroke;
        widgets.open.fg_stroke = text_stroke;
        ui.add(
            egui::Button::new(
                egui::RichText::new(text)
                    .size(theme.font_button)
                    .color(text_color),
            )
            .min_size(egui::vec2(min_width, theme.button_height))
            .corner_radius(radius)
            .stroke(egui::Stroke::NONE),
        )
    })
    .inner
}

/// 一行工具栏按钮（中性灰底、固定最小宽度、高 32、圆角 10）。
pub fn toolbar_button(ui: &mut egui::Ui, text: &str, min_width: f32) -> egui::Response {
    semantic_button(ui, text, ButtonTone::Neutral, min_width)
}

/// 主按钮（强调色填充）。
pub fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let theme = theme(ui);
    ui.scope(|ui| {
        apply_control_visuals(ui, &theme);
        ui.visuals_mut().override_text_color = None;
        // 主按钮沿用主题 primary 三态 token；不能用 `.fill(固定色)` 覆盖 hover/pressed。
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.inactive.weak_bg_fill = theme.button_primary_bg;
        widgets.hovered.weak_bg_fill = theme.button_primary_hover;
        widgets.active.weak_bg_fill = theme.button_primary_pressed;
        widgets.open.weak_bg_fill = theme.button_primary_pressed;
        let text_stroke = egui::Stroke::new(1.0, theme.button_primary_text);
        widgets.inactive.fg_stroke = text_stroke;
        widgets.hovered.fg_stroke = text_stroke;
        widgets.active.fg_stroke = text_stroke;
        widgets.open.fg_stroke = text_stroke;
        ui.add(
            egui::Button::new(
                egui::RichText::new(text)
                    .size(theme.font_button)
                    .color(theme.button_primary_text),
            )
            .min_size(egui::vec2(0.0, theme.button_height))
            .corner_radius(control_radius(&theme)),
        )
    })
    .inner
}

/// 次按钮（3FUI 中性灰底、Silver 文字、圆角 10、无边框）。
pub fn secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let response = semantic_button(ui, text, ButtonTone::Neutral, 0.0);
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_SECONDARY_BUTTON,
        || text.to_owned(),
        &response,
        ui,
    );
    response
}

/// 危险按钮（灰底 + IndianRed 文字，用于删除/重置/退出）。
pub fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    semantic_button(ui, text, ButtonTone::Danger, 0.0)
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
                apply_control_visuals(ui, &theme);
                ui.spacing_mut().interact_size.y = theme.control_height_md;
                ui.spacing_mut().button_padding = egui::vec2(10.0, 0.0);
                let selected = options
                    .iter()
                    .find(|(value, _)| value == current)
                    .map(|(_, label)| (*label).to_owned())
                    .unwrap_or_else(|| "（未知）".to_owned());
                egui::ComboBox::from_id_salt("enum-field")
                    .width(width)
                    .selected_text(
                        egui::RichText::new(selected)
                            .size(theme.font_body)
                            .color(theme.text),
                    )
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
            egui::pos2(rect.left(), rect.top() + theme.tab_indicator_padding),
            egui::pos2(
                rect.left() + theme.tab_indicator_width,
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
/// 自绘标题栏高度（逻辑像素）；无锚点通知从标题栏下边缘再留出清晰间距。
const NOTIFICATION_TITLEBAR_HEIGHT: f32 = 42.0;
/// 无锚点通知顶部与标题栏下边缘之间的间距（与锚定通知的控件间距同值）。
const NOTIFICATION_TOP_GAP: f32 = NOTIFICATION_ANCHOR_GAP;
/// 默认（无锚点）定位的顶部位置：标题栏 42 + 8px 间距 = 50。
const NOTIFICATION_DEFAULT_TOP: f32 = NOTIFICATION_TITLEBAR_HEIGHT + NOTIFICATION_TOP_GAP;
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
/// 无锚点（app 级事件，如 ffmpeg 探测完成）默认右上角、标题栏下方再留 8px 间距。
/// 有锚点通知仍贴控件上方（空间不足翻转下方），不受无锚点顶部间距影响。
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
    let min_y = screen.top() + margin;
    let max_y = (screen.bottom() - size.y - margin).max(min_y);
    let y = (screen.top() + NOTIFICATION_DEFAULT_TOP).clamp(min_y, max_y);
    egui::pos2(
        (screen.right() - size.x - 16.0).max(screen.left() + margin),
        y,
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

/// 无锚点通知从右上角向下堆叠：默认起点为标题栏下边缘 + 8px，卡片间留 8px；
/// 有界迭代；若剩余高度放不下当前卡片（会越底缘或与已放卡片重叠）返回 `None`，
/// 调用方据此隐藏放不下的后续通知，而不是把它们叠在同一底部位置。
#[must_use]
pub fn stack_default_notification(
    base: egui::Pos2,
    size: egui::Vec2,
    placed: &[egui::Rect],
    screen: egui::Rect,
) -> Option<egui::Pos2> {
    const MAX_ITERATIONS: usize = 32;
    let margin = 8.0;
    let min_y = screen.top() + margin;
    if size.y > (screen.height() - margin * 2.0).max(0.0) {
        return None;
    }
    let max_y = (screen.bottom() - size.y - margin).max(min_y);
    let mut position = egui::pos2(base.x, base.y.clamp(min_y, max_y));
    for _ in 0..MAX_ITERATIONS {
        let candidate = egui::Rect::from_min_size(position, size);
        if !placed.iter().any(|existing| existing.intersects(candidate)) {
            return Some(position);
        }
        let next_y = position.y + size.y + NOTIFICATION_ANCHOR_GAP;
        if next_y > max_y + 0.01 {
            return None;
        }
        position.y = next_y;
    }
    None
}

/// 将通知 y 夹在窗口上下各 8px 安全边距内（入场 slide 之后也必须调用）。
fn clamp_notification_y(y: f32, size: egui::Vec2, screen: egui::Rect) -> f32 {
    let margin = 8.0;
    let min_y = screen.top() + margin;
    let max_y = (screen.bottom() - size.y - margin).max(min_y);
    y.clamp(min_y, max_y)
}

/// 绘制通知浮层：固定右上角、标题栏下方 8px 起向下堆叠，多条不重叠。
///
/// 忽略触发控件锚点：保证通知不随页面/列表位置漂移、不覆盖标题栏，且连续触发时
/// 按卡片尺寸与 8px 间距向下堆叠；放不下的后续通知隐藏（不叠在同一位置）。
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
    let mut default_stack: Vec<egui::Rect> = Vec::new();

    for (index, notification) in notifications.iter().enumerate() {
        let opacity = notification.opacity();
        if opacity <= 0.001 {
            continue;
        }
        let layout = notification_layout(ctx, &theme, notification);
        // 固定右上角（忽略锚点）：从标题栏下方 8px 起向下堆叠，入场帧也不越界/不重叠。
        let base = notification_position(None, layout.size, screen);
        let Some(mut position) = stack_default_notification(
            egui::pos2(base.x, default_y),
            layout.size,
            &default_stack,
            screen,
        ) else {
            continue;
        };
        // 极矮窗口里 stack 会把卡片夹到标题栏区域；宁可隐藏也不覆盖标题栏。
        if position.y < screen.top() + NOTIFICATION_DEFAULT_TOP - 0.01 {
            continue;
        }
        default_stack.push(egui::Rect::from_min_size(position, layout.size));
        default_y = position.y + layout.size.y + NOTIFICATION_ANCHOR_GAP;
        position.y = clamp_notification_y(position.y, layout.size, screen);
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
        ctx.request_repaint_after(crate::time::Duration::from_millis(50));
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

/// 错误模态动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorModalAction {
    /// 点击「确定」或按 Esc/点击遮罩关闭。
    Dismiss,
    /// 点击「查看日志」：由调用方关闭模态并打开关联任务日志。
    ViewLog,
}

/// 「查看日志」动作按钮文字（仅 [`ErrorDialog::task_id`] 为 `Some` 时显示）。
pub const ERROR_VIEW_LOG_TEXT: &str = "查看日志";

/// Critical 错误模态：阻塞式遮罩 + 标题/正文 + 「确定」（任务失败弹窗额外提供
/// 「查看日志」）。
///
/// 返回 `Some(Dismiss)`（确定/Esc/遮罩）或 `Some(ViewLog)`（查看日志）/`None`（未关闭）。
/// 文案全部来自调用方([`ErrorDialog`])，UI 不硬编码错误内容。
#[must_use]
pub fn show_error_modal_action(
    ctx: &egui::Context,
    dialog: &ErrorDialog,
) -> Option<ErrorModalAction> {
    let theme = theme::current(ctx);
    let entrance = overlay_entrance(
        ctx,
        "error",
        &format!("{}|{}", dialog.title, dialog.message),
        theme.animation_open,
    );
    let mut outcome: Option<ErrorModalAction> = None;
    let has_view_log = dialog.task_id.is_some();
    let modal = egui::Modal::new(egui::Id::unique("ffmpegfreeui-rs-error-modal"))
        .frame(modal_frame(&theme))
        .backdrop_color(theme.modal_backdrop.gamma_multiply(entrance))
        .show(ctx, |ui| {
            ui.set_opacity(entrance);
            ui.set_width(460.0);
            modal_content(ui, &theme, &dialog.title, theme.error, &dialog.message);
            modal_button_area(ui, &theme, |ui| {
                let confirm = modal_button(ui, &theme, &dialog.confirm_text, true);
                #[cfg(feature = "e2e")]
                crate::e2e::record_control("error.confirm", confirm.rect);
                if confirm.clicked() {
                    outcome = Some(ErrorModalAction::Dismiss);
                }
                if has_view_log {
                    let view_log = modal_button(ui, &theme, ERROR_VIEW_LOG_TEXT, false);
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("error.view_log", view_log.rect);
                    if view_log.clicked() {
                        outcome = Some(ErrorModalAction::ViewLog);
                    }
                }
            });
        });
    if modal.backdrop_response.clicked() {
        outcome = Some(ErrorModalAction::Dismiss);
    }
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        outcome = Some(ErrorModalAction::Dismiss);
    }
    outcome
}

/// Critical 错误模态（兼容入口）：`Some(true)`（确定/关闭）/`Some(false)`（Esc/遮罩）/
/// `None`（未关闭）；「查看日志」动作请使用 [`show_error_modal_action`]。
#[must_use]
pub fn show_error_modal(ctx: &egui::Context, dialog: &ErrorDialog) -> Option<bool> {
    show_error_modal_action(ctx, dialog).map(|action| matches!(action, ErrorModalAction::Dismiss))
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
        ctx.request_repaint_after(crate::time::Duration::from_millis(16));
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
        let response = window.show(ctx, |ui| {
            let inner = add_contents(ui);
            // 弹窗/窗口内容区按 Page 目标登记（严格原版：固定 40 设备像素/格，
            // 不读系统行数；图表等窗口内滚轮消费者跟随所在 Page）。内部 Text/Rows/Page
            // 滚动区按严格包含关系优先于该外层目标。
            let content_rect = ui.min_rect();
            if content_rect.is_positive() {
                crate::wheel::record_scroll_target_rect(
                    ui,
                    content_rect,
                    crate::wheel::TargetKind::Page,
                    0.0,
                    content_rect.height(),
                );
            }
            inner
        });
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
mod dyn_table_probe {
    use std::cell::RefCell;

    use eframe::egui;

    #[derive(Debug, Clone, Copy, Default)]
    pub(crate) struct Geometry {
        pub(crate) body_inner_rect: Option<egui::Rect>,
        pub(crate) content_size: Option<egui::Vec2>,
    }

    thread_local! {
        static GEOMETRY: RefCell<Geometry> = const {
            RefCell::new(Geometry {
                body_inner_rect: None,
                content_size: None,
            })
        };
    }

    pub(crate) fn reset() {
        GEOMETRY.with(|slot| *slot.borrow_mut() = Geometry::default());
    }

    pub(crate) fn record(inner_rect: egui::Rect, content_size: egui::Vec2) {
        GEOMETRY.with(|slot| {
            *slot.borrow_mut() = Geometry {
                body_inner_rect: Some(inner_rect),
                content_size: Some(content_size),
            };
        });
    }

    pub(crate) fn take() -> Geometry {
        GEOMETRY.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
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

    /// 源色的预乘通道必须是目标通道自身，不能被 unmultiplied 重建时再次预乘。
    /// 同时锁定导航选中覆盖在 #303030/#242424 上的 3FUI 屏幕色（#606060/#585858）。
    #[test]
    fn blend_color_keeps_translucent_visual_color_through_alpha_fade() {
        let target = egui::Color32::from_rgba_unmultiplied(200, 200, 200, 80);
        let mid = blend_color(egui::Color32::TRANSPARENT, target, 0.5);
        let [r, g, b, a] = mid.to_srgba_unmultiplied();
        assert_eq!(a, 40, "半程 alpha 应为 40，实际 {a}");
        for (channel, value) in [("r", r), ("g", g), ("b", b)] {
            // 预乘通道取整后反算会有约 ±4 的量化误差，但不应跌到旧实现的 ~32。
            assert!(
                (196..=204).contains(&value),
                "淡入半程 {channel} 应保持约 200（不能被二次预乘压暗），实际 {value}；mid={mid:?}"
            );
        }

        let composite = |src: egui::Color32, dst: egui::Color32| -> u8 {
            let keep = 1.0 - f32::from(src.a()) / 255.0;
            (f32::from(src.r()) + f32::from(dst.r()) * keep).round() as u8
        };
        assert_eq!(
            composite(target, egui::Color32::from_rgb(0x30, 0x30, 0x30)),
            0x60
        );
        assert_eq!(
            composite(target, egui::Color32::from_rgb(0x24, 0x24, 0x24)),
            0x58
        );
        let selected = blend_color(egui::Color32::TRANSPARENT, target, 1.0);
        assert_eq!(selected, target);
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

    /// 收集本帧所有圆角矩形图元（顺序与绘制顺序一致）。
    fn collect_rect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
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
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut rects);
        }
        rects
    }

    fn visit_shapes(output: &egui::FullOutput, visit: &mut impl FnMut(&egui::Shape)) {
        fn walk(shape: &egui::Shape, visit: &mut impl FnMut(&egui::Shape)) {
            visit(shape);
            if let egui::Shape::Vec(shapes) = shape {
                for shape in shapes {
                    walk(shape, visit);
                }
            }
        }
        for clipped in &output.shapes {
            walk(&clipped.shape, visit);
        }
    }

    fn test_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..egui::RawInput::default()
        }
    }

    fn test_contrast_ratio(a: egui::Color32, b: egui::Color32) -> f64 {
        fn luminance(color: egui::Color32) -> f64 {
            fn channel(value: u8) -> f64 {
                let value = f64::from(value) / 255.0;
                if value <= 0.040_45 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            }
            0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
        }
        let (lighter, darker) = {
            let (a, b) = (luminance(a), luminance(b));
            if a >= b { (a, b) } else { (b, a) }
        };
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn neutral_buttons_use_3fui_grey_surface_radius_and_height() {
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        let mut style_theme = theme;
        style_theme.animations = false;
        style_theme.apply(&ctx, 1.0);
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            let first = secondary_button(ui, "普通按钮");
            let second = toolbar_button(ui, "工具栏", 100.0);
            assert!((first.rect.height() - 32.0).abs() < 0.5);
            assert!((second.rect.height() - 32.0).abs() < 0.5);
        });
        let rects = collect_rect_shapes(&output);
        let radius = egui::CornerRadius::same(theme.radius_lg);
        let matched = rects
            .iter()
            .filter(|shape| {
                shape.fill == theme.control_surface
                    && shape.corner_radius == radius
                    && shape.stroke == egui::Stroke::NONE
                    && (shape.rect.height() - 32.0).abs() < 0.5
            })
            .count();
        assert!(
            matched >= 2,
            "普通/工具栏按钮应使用 220 灰 α40 表面、圆角 10、无边框、高 32：{rects:?}"
        );
        let texts = collect_text_colors(&output);
        for label in ["普通按钮", "工具栏"] {
            assert!(
                texts
                    .iter()
                    .any(|(text, color)| text == label && *color == theme.tone_neutral),
                "中性按钮文字应为 Silver：{label} / {texts:?}"
            );
        }
        output.textures_delta.clear();
    }

    #[test]
    fn text_and_search_fields_use_3fui_surface_geometry_without_focus_ring() {
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut buffer = String::from("value");
            let mut search = String::new();
            let mut field_rect = egui::Rect::NOTHING;
            let mut search_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                field_rect = text_field(ui, "surface-text", &mut buffer, "水印", 220.0).rect;
                search_rect = search_field(ui, "surface-search", &mut search, "搜索", 180.0).rect;
            });
            let rects = collect_rect_shapes(&output);
            let radius_lg = egui::CornerRadius::same(theme.radius_lg);
            let radius_search = egui::CornerRadius::same(theme.radius_search);
            assert!((field_rect.width() - 220.0).abs() <= 0.5);
            assert!(
                (field_rect.height() - 32.0).abs() <= 0.5,
                "TextField 高应为 32：{field_rect:?}"
            );
            assert!(
                (search_rect.height() - 30.0).abs() <= 0.5,
                "搜索框高应为 30：{search_rect:?}"
            );
            assert!(
                rects.iter().any(|shape| {
                    (shape.rect.width() - 220.0).abs() <= 0.5
                        && (shape.rect.height() - 32.0).abs() <= 0.5
                        && shape.fill == theme.control_surface
                        && shape.corner_radius == radius_lg
                        && shape.stroke == egui::Stroke::NONE
                }),
                "表单 TextField 应为灰 α40 表面、圆角 10、无常态边框：{rects:?}"
            );
            assert!(
                rects.iter().any(|shape| {
                    (shape.rect.width() - 180.0).abs() <= 0.5
                        && (shape.rect.height() - 30.0).abs() <= 0.5
                        && shape.fill == theme.control_surface
                        && shape.corner_radius == radius_search
                        && shape.stroke == egui::Stroke::NONE
                }),
                "搜索框应为灰 α40 表面、圆角 5、高 30、无常态边框：{rects:?}"
            );

            // 点击聚焦后仍保持表面/圆角，不绘制焦点描边/焦点环；输入焦点语义保留。
            let pos = field_rect.center();
            output.textures_delta.clear();
            let mut focused_edit = false;
            let _ = ctx.run_ui(
                test_input(vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]),
                |ui| {
                    let _ = text_field(ui, "surface-text", &mut buffer, "水印", 220.0);
                    let _ = search_field(ui, "surface-search", &mut search, "搜索", 180.0);
                },
            );
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                focused_edit = ui.ctx().text_edit_focused();
                let _ = text_field(ui, "surface-text", &mut buffer, "水印", 220.0);
                let _ = search_field(ui, "surface-search", &mut search, "搜索", 180.0);
            });
            assert!(focused_edit, "点击后文本输入框仍应持有编辑焦点");
            let focused_shapes = collect_rect_shapes(&output);
            assert!(
                !focused_shapes.iter().any(|shape| {
                    (shape.rect.width() - 220.0).abs() <= 0.5
                        && (shape.rect.height() - 32.0).abs() <= 0.5
                        && shape.stroke != egui::Stroke::NONE
                }),
                "聚焦 TextField 不得绘制焦点描边/焦点环：{focused_shapes:?}"
            );
            assert!(
                focused_shapes.iter().any(|shape| {
                    (shape.rect.width() - 220.0).abs() <= 0.5
                        && (shape.rect.height() - 32.0).abs() <= 0.5
                        && shape.corner_radius == radius_lg
                        && shape.stroke == egui::Stroke::NONE
                }),
                "聚焦后 TextField 仍保持表面/圆角：{focused_shapes:?}"
            );
            output.textures_delta.clear();
        }
    }

    #[test]
    fn nav_item_selected_tint_and_indicator_match_3fui_geometry() {
        for (base, expected, label) in [
            (
                egui::Color32::from_rgb(0x30, 0x30, 0x30),
                0x60_u8,
                "一级 #303030",
            ),
            (
                egui::Color32::from_rgb(0x24, 0x24, 0x24),
                0x58_u8,
                "二级 #242424",
            ),
        ] {
            let ctx = egui::Context::default();
            let mut theme = Theme::dark();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let mut item_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                egui::Frame::NONE
                    .fill(base)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(180.0);
                        let response = nav_item(ui, "参数面板", true);
                        item_rect = response.rect;
                    });
            });
            output.textures_delta.clear();
            let shapes = collect_rect_shapes(&output);
            let selected = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.tab_item_selected_bg
                        && shape.corner_radius == egui::CornerRadius::same(theme.tab_item_radius)
                        && (shape.rect.width() - 180.0).abs() <= 0.5
                })
                .unwrap_or_else(|| panic!("{label} 未绘制导航选中底：{shapes:?}"));
            let keep = 1.0 - f32::from(selected.fill.a()) / 255.0;
            let composited =
                (f32::from(selected.fill.r()) + f32::from(base.r()) * keep).round() as u8;
            assert_eq!(
                composited, expected,
                "{label} 上 200 灰 α80 选中底应合成为 #{expected:02X}{expected:02X}{expected:02X}，实际 {composited:#04X}"
            );
            let indicator = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.tab_indicator && (shape.rect.width() - 3.0).abs() <= 0.25
                })
                .unwrap_or_else(|| panic!("{label} 未绘制 3px 指示条：{shapes:?}"));
            assert!(
                (indicator.rect.left() - item_rect.left()).abs() <= 0.25,
                "{label} 指示条应贴导航项左缘：indicator={:?} item={item_rect:?}",
                indicator.rect
            );
            assert!(
                (indicator.rect.top() - (item_rect.top() + 6.0)).abs() <= 0.25
                    && (indicator.rect.bottom() - (item_rect.bottom() - 6.0)).abs() <= 0.25,
                "{label} 指示条上下应缩 6px：indicator={:?} item={item_rect:?}",
                indicator.rect
            );
        }
    }

    #[test]
    fn param_checkbox_uses_22px_radius5_box_with_unchecked_outline_and_white_check() {
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            for (checked, expected_fill) in [
                (false, theme.checkbox_bg),
                (true, theme.checkbox_bg_checked),
            ] {
                let mut value = checked;
                let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                    let response = param_checkbox(ui, "启用", &mut value);
                    assert!((response.rect.height() - 32.0).abs() <= 0.5);
                });
                let rects = collect_rect_shapes(&output);
                let box_shape = rects
                    .iter()
                    .find(|shape| {
                        (shape.rect.width() - 22.0).abs() <= 0.25
                            && (shape.rect.height() - 22.0).abs() <= 0.25
                            && shape.fill == expected_fill
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "checkbox 应绘制 22×22 的 {} 填充：{rects:?}",
                            if checked {
                                "OliveDrab 选中"
                            } else {
                                "灰 α40 未选"
                            }
                        )
                    });
                assert_eq!(
                    box_shape.corner_radius,
                    egui::CornerRadius::same(5),
                    "checkbox 圆角应为 5"
                );
                assert_eq!(
                    box_shape.stroke,
                    egui::Stroke::NONE,
                    "checkbox 的填充图元自身不带描边"
                );
                let outline = rects
                    .iter()
                    .find(|shape| shape.rect == box_shape.rect && shape.stroke.width > 0.0);
                if checked {
                    assert!(
                        outline.is_none(),
                        "选中态使用 OliveDrab 填充 + 白勾，不再叠加未选轮廓：{outline:?}"
                    );
                } else {
                    let outline = outline.unwrap_or_else(|| {
                        panic!("未选 checkbox 应叠加可辨轮廓以保证对比：{rects:?}")
                    });
                    assert_eq!(
                        outline.corner_radius,
                        egui::CornerRadius::same(5),
                        "未选轮廓应沿用方框圆角 5"
                    );
                    assert_eq!(outline.stroke.color, theme.checkbox_border);
                    assert!((outline.stroke.width - 1.0).abs() <= 0.01);
                }
                if checked {
                    let mut check_lines = 0usize;
                    visit_shapes(&output, &mut |shape| {
                        if let egui::Shape::LineSegment { points, stroke } = shape
                            && stroke.color == theme.checkbox_check
                            && stroke.width >= 2.0
                            && points.iter().all(|point| box_shape.rect.contains(*point))
                        {
                            check_lines += 1;
                        }
                    });
                    assert_eq!(check_lines, 2, "选中 checkbox 应绘制白色两段勾号");
                }
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn param_checkbox_unchecked_outline_hover_pressed_and_disabled_dimming() {
        for theme in [Theme::dark(), Theme::light()] {
            let theme_name = if theme.is_light() { "light" } else { "dark" };
            for (state, expected_fill) in [
                ("inactive", theme.checkbox_bg),
                ("hover", theme.checkbox_hover_bg),
                ("pressed", theme.checkbox_pressed_bg),
            ] {
                let ctx = egui::Context::default();
                let mut style_theme = theme;
                style_theme.animations = false;
                style_theme.apply(&ctx, 1.0);
                let mut value = false;
                let mut checkbox_rect = egui::Rect::NOTHING;
                let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                    checkbox_rect = param_checkbox(ui, "启用", &mut value).rect;
                });
                output.textures_delta.clear();
                if state != "inactive" {
                    let center = checkbox_rect.center();
                    let mut events = vec![egui::Event::PointerMoved(center)];
                    if state == "pressed" {
                        events.push(egui::Event::PointerButton {
                            pos: center,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                    output = ctx.run_ui(test_input(events), |ui| {
                        let _ = param_checkbox(ui, "启用", &mut value);
                    });
                    output.textures_delta.clear();
                }
                let rects = collect_rect_shapes(&output);
                let box_shape = rects
                    .iter()
                    .find(|shape| {
                        (shape.rect.width() - 22.0).abs() <= 0.25
                            && (shape.rect.height() - 22.0).abs() <= 0.25
                            && shape.fill == expected_fill
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "{theme_name}/{state} 未选 checkbox 应使用期望表面 {expected_fill:?}：{rects:?}"
                        )
                    });
                let outline = rects
                    .iter()
                    .find(|shape| shape.rect == box_shape.rect && shape.stroke.width > 0.0)
                    .unwrap_or_else(|| {
                        panic!("{theme_name}/{state} 未选 checkbox 必须绘制可辨轮廓：{rects:?}")
                    });
                assert_eq!(outline.stroke.color, theme.checkbox_border);
                assert!((outline.stroke.width - 1.0).abs() <= 0.01);
            }

            for checked in [false, true] {
                let render = |enabled_ui: bool| {
                    let ctx = egui::Context::default();
                    let mut style_theme = theme;
                    style_theme.animations = false;
                    style_theme.apply(&ctx, 1.0);
                    let mut value = checked;
                    let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                        if enabled_ui {
                            let response = param_checkbox(ui, "", &mut value);
                            assert!(
                                (response.rect.width() - 22.0).abs() <= 0.25,
                                "无文字 checkbox 宽应只是 22px 方框：{:?}",
                                response.rect
                            );
                        } else {
                            ui.add_enabled_ui(false, |ui| {
                                let response = param_checkbox(ui, "", &mut value);
                                assert!(
                                    (response.rect.width() - 22.0).abs() <= 0.25,
                                    "禁用的无文字 checkbox 仍为 22px 方框：{:?}",
                                    response.rect
                                );
                            });
                        }
                    });
                    let shapes = collect_rect_shapes(&output);
                    let mut line_colors = Vec::new();
                    visit_shapes(&output, &mut |shape| {
                        if let egui::Shape::LineSegment { stroke, .. } = shape {
                            line_colors.push(stroke.color);
                        }
                    });
                    output.textures_delta.clear();
                    let box_shape = shapes
                        .into_iter()
                        .find(|shape| {
                            (shape.rect.width() - 22.0).abs() <= 0.25
                                && (shape.rect.height() - 22.0).abs() <= 0.25
                                && shape.fill.a() > 0
                        })
                        .expect("checkbox 应绘制 22×22 方框");
                    (box_shape.fill, line_colors)
                };
                let (enabled_fill, enabled_lines) = render(true);
                let (disabled_fill, disabled_lines) = render(false);
                assert!(
                    disabled_fill != enabled_fill,
                    "{theme_name}/checked={checked} 禁用框填充应压暗（enabled={enabled_fill:?} disabled={disabled_fill:?}）"
                );
                assert!(
                    disabled_fill.a() < enabled_fill.a()
                        || disabled_fill.r() < enabled_fill.r()
                        || disabled_fill.g() < enabled_fill.g(),
                    "{theme_name}/checked={checked} 禁用框颜色/alpha 应更暗"
                );
                if checked {
                    let enabled_check = enabled_lines.first().copied().expect("启用选中应绘制白勾");
                    assert!(
                        !disabled_lines.is_empty(),
                        "{theme_name} 禁用选中仍应保留可见的压暗勾号"
                    );
                    assert!(
                        disabled_lines.iter().all(|color| {
                            color.a() < enabled_check.a()
                                && color.r() <= enabled_check.r()
                                && color.g() <= enabled_check.g()
                        }),
                        "{theme_name} 禁用白勾应压暗（enabled={enabled_lines:?} disabled={disabled_lines:?}）"
                    );
                }
            }
        }
    }

    #[test]
    fn param_checkbox_empty_label_keeps_tab_focus_and_space_toggle() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let mut value = false;
        let mut checkbox_id = None;
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            let response = param_checkbox(ui, "", &mut value);
            checkbox_id = Some(response.id);
            assert!((response.rect.width() - 22.0).abs() <= 0.25);
        });
        output.textures_delta.clear();
        let checkbox_id = checkbox_id.expect("checkbox 应有稳定 id");
        let mut output = ctx.run_ui(
            test_input(vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)]),
            |ui| {
                let _ = param_checkbox(ui, "", &mut value);
            },
        );
        output.textures_delta.clear();
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            let response = param_checkbox(ui, "", &mut value);
            assert!(
                response.has_focus() || ctx.memory(|memory| memory.focused() == Some(checkbox_id)),
                "Tab 应把焦点移到无文字 checkbox，focused={:?}",
                ctx.memory(|memory| memory.focused())
            );
        });
        output.textures_delta.clear();
        let mut changed = false;
        let mut response_after_space = None;
        let mut output = ctx.run_ui(
            test_input(vec![key_event(egui::Key::Space, egui::Modifiers::NONE)]),
            |ui| {
                let response = param_checkbox(ui, "", &mut value);
                changed = response.changed();
                response_after_space = Some(response);
            },
        );
        output.textures_delta.clear();
        assert!(value, "聚焦 checkbox 后 Space 应勾选");
        assert!(changed, "Space 切换应标记 changed");
        assert!(
            response_after_space.is_some_and(|response| {
                response.has_focus() || ctx.memory(|memory| memory.focused() == Some(checkbox_id))
            }),
            "Space 切换后焦点应保持在 checkbox 上"
        );
    }

    #[test]
    fn switch_field_matches_3fui_55x32_pill_knob_and_on_off_colors() {
        for theme in [Theme::dark(), Theme::light()] {
            for (on, expected_fill, expected_knob_x_side) in [
                (false, theme.switch_track_off, "left"),
                (true, theme.switch_track_on, "right"),
            ] {
                let ctx = egui::Context::default();
                let mut style_theme = theme;
                style_theme.animations = false;
                style_theme.apply(&ctx, 1.0);
                let mut value = on;
                let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                    let response = switch_field(ui, "bool-switch", &mut value, "启用");
                    assert!((response.rect.height() - 32.0).abs() <= 0.5);
                });
                output.textures_delta.clear();
                let rects = collect_rect_shapes(&output);
                let track = rects
                    .iter()
                    .find(|shape| {
                        (shape.rect.width() - 55.0).abs() <= 0.25
                            && (shape.rect.height() - 32.0).abs() <= 0.25
                            && shape.fill == expected_fill
                    })
                    .unwrap_or_else(|| panic!("switch 轨道应为 55×32 且填充期望色：{rects:?}"));
                assert_eq!(
                    track.corner_radius,
                    egui::CornerRadius::same(16),
                    "55×32 胶囊轨道应全圆角 16"
                );
                let stroked_track = rects.iter().find(|shape| {
                    shape.rect == track.rect
                        && (shape.stroke.width - 2.0).abs() <= 0.01
                        && shape.stroke.color == theme.switch_border
                });
                assert!(
                    stroked_track.is_some(),
                    "switch 轨道应绘制 2px switch_border 描边：{rects:?}"
                );
                let mut knob = None;
                visit_shapes(&output, &mut |shape| {
                    if let egui::Shape::Circle(circle) = shape
                        && (circle.radius - 12.0).abs() <= 0.25
                        && circle.fill == theme.switch_thumb
                    {
                        knob = Some(*circle);
                    }
                });
                let knob = knob.unwrap_or_else(|| panic!("switch 应绘制半径 12 的 #DCDCDC 滑块"));
                assert_eq!(knob.stroke, egui::Stroke::NONE, "滑块不应有描边");
                let expected_x = if expected_knob_x_side == "left" {
                    track.rect.left() + 4.0 + 12.0
                } else {
                    track.rect.right() - 4.0 - 12.0
                };
                assert!(
                    (knob.center.x - expected_x).abs() <= 0.5,
                    "knob 应按 padding 4 靠{}：center={} expected={expected_x}",
                    expected_knob_x_side,
                    knob.center.x
                );
                assert!((knob.center.y - track.rect.center().y).abs() <= 0.5);
            }
        }
    }

    fn render_param_slider_frame(
        ctx: &egui::Context,
        value: &mut f64,
        range: std::ops::RangeInclusive<f64>,
        options: ParamSliderOptions,
        events: Vec<egui::Event>,
        request_focus: bool,
    ) -> (
        egui::Response,
        Vec<egui::epaint::RectShape>,
        Vec<(String, egui::Color32)>,
    ) {
        let mut response = None;
        let mut output = ctx.run_ui(test_input(events), |ui| {
            let r = param_slider(ui, "param-slider-test", value, range.clone(), options);
            if request_focus {
                r.request_focus();
            }
            response = Some(r);
        });
        let rects = collect_rect_shapes(&output);
        let texts = collect_text_colors(&output);
        output.textures_delta.clear();
        (response.expect("param_slider 应返回响应"), rects, texts)
    }

    #[test]
    fn param_slider_paints_thin_track_and_colored_38x28_thumb_with_value_text() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let mut value = 5.0;
        let options = ParamSliderOptions::horizontal(SliderTone::OliveDrab, 160.0);
        let (response, rects, texts) =
            render_param_slider_frame(&ctx, &mut value, 0.0..=10.0, options, Vec::new(), false);
        let rect = response.rect;
        assert!((rect.width() - 160.0).abs() <= 0.5);
        assert!((rect.height() - 28.0).abs() <= 0.5);

        let track = rects
            .iter()
            .find(|shape| {
                (shape.rect.height() - 6.0).abs() <= 0.25 && shape.fill == theme.slider_track
            })
            .unwrap_or_else(|| panic!("应绘制 6px slider_track 细轨：{rects:?}"));
        assert_eq!(track.corner_radius, egui::CornerRadius::same(3));
        assert!(
            (track.rect.width() - (rect.width() - 38.0)).abs() <= 0.5,
            "轨道长度应为把手中心行程 122px：track={:?} widget={rect:?}",
            track.rect
        );
        assert!((track.rect.center().y - rect.center().y).abs() <= 0.5);
        assert!(
            !rects.iter().any(|shape| {
                shape.rect != track.rect
                    && shape.rect != rect
                    && shape.rect.height() <= 6.5
                    && shape.fill == theme.slider_fill
            }),
            "不应绘制 trailing fill（slider_fill 透明）"
        );

        let thumb = rects
            .iter()
            .find(|shape| {
                (shape.rect.width() - 38.0).abs() <= 0.25
                    && (shape.rect.height() - 28.0).abs() <= 0.25
                    && shape.fill == theme.slider_tone_olive
            })
            .unwrap_or_else(|| panic!("应绘制 38×28 OliveDrab 把手：{rects:?}"));
        assert_eq!(thumb.corner_radius, egui::CornerRadius::same(4));
        assert_eq!(thumb.stroke, egui::Stroke::NONE);
        assert!(
            (thumb.rect.center().x - rect.center().x).abs() <= 0.5,
            "中点值 5.0 的把手应在轨道中心：thumb={:?} widget={rect:?}",
            thumb.rect
        );
        assert_eq!(
            theme.slider_tone_olive,
            egui::Color32::from_rgb(0x56, 0x73, 0x1D)
        );
        assert!(
            texts
                .iter()
                .any(|(text, color)| text == "5.0" && *color == egui::Color32::WHITE),
            "把手内应显示 1 位小数白色值文本 5.0：{texts:?}"
        );
    }

    #[test]
    fn param_slider_click_drag_and_keyboard_update_value_with_bounds() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let mut value = 5.0;
        let options = ParamSliderOptions::horizontal(SliderTone::CornflowerBlue, 160.0);
        let (response, _, _) =
            render_param_slider_frame(&ctx, &mut value, 0.0..=10.0, options, Vec::new(), false);
        let rect = response.rect;
        let y = rect.center().y;
        let left = egui::pos2(rect.left(), y);
        let right = egui::pos2(rect.right(), y);
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };

        // 点击最左端 → 最小值。
        let (response, _, _) = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![
                egui::Event::PointerMoved(left),
                press(left, true),
                press(left, false),
            ],
            false,
        );
        assert!(response.changed());
        assert!(
            (value - 0.0).abs() <= 1e-9,
            "click 左端应到 min，实际 {value}"
        );

        // 按住并拖到最右端 → 最大值；释放后保持。
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![egui::Event::PointerMoved(left), press(left, true)],
            false,
        );
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![egui::Event::PointerMoved(right)],
            false,
        );
        assert!(
            (value - 10.0).abs() <= 1e-9,
            "拖到右端应到 max，实际 {value}"
        );
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![press(right, false)],
            false,
        );
        assert!(
            (value - 10.0).abs() <= 1e-9,
            "释放后值应保持 max，实际 {value}"
        );

        // 键盘：聚焦后 ←/→ 按 step=0.1 增减，Home/End 到端点，PageUp/PageDown 大步进 10 step。
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![key_event(egui::Key::ArrowLeft, egui::Modifiers::NONE)],
            true,
        );
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![key_event(egui::Key::Home, egui::Modifiers::NONE)],
            false,
        );
        assert!((value - 0.0).abs() <= 1e-9, "Home 应到 min，实际 {value}");
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![key_event(egui::Key::ArrowRight, egui::Modifiers::NONE)],
            false,
        );
        assert!(
            (value - 0.1).abs() <= 1e-6,
            "→ 应增加 step 0.1，实际 {value}"
        );
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![key_event(egui::Key::PageUp, egui::Modifiers::NONE)],
            false,
        );
        assert!(
            (value - 1.1).abs() <= 1e-6,
            "PageUp 应增加 10 step，实际 {value}"
        );
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![key_event(egui::Key::End, egui::Modifiers::NONE)],
            false,
        );
        assert!((value - 10.0).abs() <= 1e-9, "End 应到 max，实际 {value}");
    }

    #[test]
    fn param_slider_vertical_audio_loudness_uses_42x30_thumb_and_inverted_value_axis() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let mut value = -24.0;
        let options = ParamSliderOptions::audio_loudness(SliderTone::IndianRed, 140.0);
        let (response, rects, texts) =
            render_param_slider_frame(&ctx, &mut value, -36.0..=-8.0, options, Vec::new(), false);
        let rect = response.rect;
        assert!(
            (rect.width() - 42.0).abs() <= 0.5,
            "音频响度把手宽 42：{rect:?}"
        );
        assert!((rect.height() - 140.0).abs() <= 0.5);
        let track = rects
            .iter()
            .find(|shape| {
                (shape.rect.width() - 6.0).abs() <= 0.25 && shape.fill == theme.slider_track
            })
            .unwrap_or_else(|| panic!("竖排应绘制 6px 细轨：{rects:?}"));
        assert!((track.rect.height() - (140.0 - 30.0)).abs() <= 0.5);
        assert_eq!(track.corner_radius, egui::CornerRadius::same(3));
        assert!((track.rect.center().x - rect.center().x).abs() <= 0.5);
        let thumb = rects
            .iter()
            .find(|shape| {
                (shape.rect.width() - 42.0).abs() <= 0.25
                    && (shape.rect.height() - 30.0).abs() <= 0.25
                    && shape.fill == theme.slider_tone_red
            })
            .unwrap_or_else(|| panic!("应绘制 42×30 IndianRed 把手：{rects:?}"));
        assert_eq!(
            theme.slider_tone_red,
            egui::Color32::from_rgb(0xA1, 0x3F, 0x3F)
        );
        assert_eq!(thumb.corner_radius, egui::CornerRadius::same(4));
        assert!((thumb.rect.center().x - rect.center().x).abs() <= 0.5);
        let fraction = (-24.0 - -36.0) / (-8.0 - -36.0);
        let expected_y = rect.top() + 15.0 + (1.0 - fraction as f32) * 110.0;
        assert!(
            (thumb.rect.center().y - expected_y).abs() <= 0.5,
            "竖排高值在上：thumb y={} expected={expected_y}",
            thumb.rect.center().y
        );
        assert!(
            texts
                .iter()
                .any(|(text, color)| text == "-24" && *color == egui::Color32::WHITE),
            "音频响度把手显示整数 -24 白字：{texts:?}"
        );

        // 点击轨道顶端应到最大值（视觉上方），底端到最小值。
        let top = egui::pos2(rect.center().x, rect.top());
        let bottom = egui::pos2(rect.center().x, rect.bottom());
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            -36.0..=-8.0,
            options,
            vec![
                egui::Event::PointerMoved(top),
                press(top, true),
                press(top, false),
            ],
            false,
        );
        assert!(
            (value - -8.0).abs() <= 1e-9,
            "竖排点击顶端应到 max -8，实际 {value}"
        );
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            -36.0..=-8.0,
            options,
            vec![
                egui::Event::PointerMoved(bottom),
                press(bottom, true),
                press(bottom, false),
            ],
            false,
        );
        assert!(
            (value - -36.0).abs() <= 1e-9,
            "竖排点击底端应到 min -36，实际 {value}"
        );
    }

    #[test]
    fn param_slider_focus_ring_disabled_state_and_light_tones() {
        for theme in [Theme::dark(), Theme::light()] {
            for (tone, token) in [
                (SliderTone::IndianRed, theme.slider_tone_red),
                (SliderTone::OliveDrab, theme.slider_tone_olive),
                (SliderTone::CornflowerBlue, theme.slider_tone_blue),
                (SliderTone::MediumPurple, theme.slider_tone_purple),
            ] {
                assert_eq!(tone.color(&theme), token);
            }

            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut value = 2.0;
            let options = ParamSliderOptions::horizontal(SliderTone::MediumPurple, 130.0);
            let _ = render_param_slider_frame(
                &ctx,
                &mut value,
                0.0..=10.0,
                options,
                vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
                false,
            );
            let (response, rects, _) =
                render_param_slider_frame(&ctx, &mut value, 0.0..=10.0, options, Vec::new(), false);
            assert!(response.has_focus(), "param_slider 应可获得键盘焦点");
            assert!(
                !rects.iter().any(|shape| shape.stroke.width >= 1.5),
                "聚焦滑块不得绘制 2px 焦点环：{rects:?}"
            );

            // 禁用：点击/键盘都不能改值，且把手与轨道被压暗。
            let ctx = egui::Context::default();
            style_theme.apply(&ctx, 1.0);
            let mut value = 2.0;
            let mut disabled_rects = Vec::new();
            let mut disabled_response: Option<egui::Response> = None;
            for frame in 0..3 {
                let events = if frame == 1 {
                    let rect = disabled_response.as_ref().expect("首帧应返回响应").rect;
                    let pos = egui::pos2(rect.right(), rect.center().y);
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::NONE,
                        },
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]
                } else if frame == 2 {
                    vec![key_event(egui::Key::End, egui::Modifiers::NONE)]
                } else {
                    Vec::new()
                };
                let mut output = ctx.run_ui(test_input(events), |ui| {
                    ui.add_enabled_ui(false, |ui| {
                        let r =
                            param_slider(ui, "disabled-slider", &mut value, 0.0..=10.0, options);
                        if frame >= 1 {
                            r.request_focus();
                        }
                        disabled_response = Some(r);
                    });
                });
                disabled_rects = collect_rect_shapes(&output);
                output.textures_delta.clear();
            }
            assert!(
                (value - 2.0).abs() <= 1e-9,
                "禁用滑块点击/键盘不应改值，实际 {value}"
            );
            let enabled_thumb = tone_or(theme, SliderTone::MediumPurple);
            let thumb = disabled_rects
                .iter()
                .find(|shape| (shape.rect.width() - 38.0).abs() <= 0.25)
                .unwrap_or_else(|| panic!("禁用滑块仍应绘制 38×28 把手：{disabled_rects:?}"));
            assert!(
                thumb.fill != enabled_thumb && thumb.fill.r() < enabled_thumb.r(),
                "禁用把手应被压暗（启用色 {enabled_thumb:?}，实际 {:?}）",
                thumb.fill
            );
        }
    }

    #[test]
    fn param_slider_is_reachable_with_tab_focus() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let mut value = 5.0;
        let options = ParamSliderOptions::horizontal(SliderTone::CornflowerBlue, 160.0);
        let (response, _, _) =
            render_param_slider_frame(&ctx, &mut value, 0.0..=10.0, options, Vec::new(), false);
        let slider_id = response.id;
        let _ = render_param_slider_frame(
            &ctx,
            &mut value,
            0.0..=10.0,
            options,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        let (response, _, _) =
            render_param_slider_frame(&ctx, &mut value, 0.0..=10.0, options, Vec::new(), false);
        assert!(
            response.has_focus() || ctx.memory(|memory| memory.focused() == Some(slider_id)),
            "Tab 应能把焦点移到 param_slider（focused={:?}）",
            ctx.memory(|memory| memory.focused())
        );
    }

    /// `DragValue` 聚焦进入文本编辑时，不得出现 egui 默认 `TextEdit` 的聚焦描边
    /// （蓝色 accent 描边）；通过 `with_no_text_edit_focus_stroke` 抑制。
    #[test]
    fn drag_value_focus_edit_has_no_focus_outline() {
        for theme in [Theme::dark(), Theme::light()] {
            // 测试前提：未抑制时，裸 DragValue 聚焦编辑会被 egui 默认 TextEdit 描上
            // accent 焦点描边（证明本用例确实覆盖到聚焦编辑帧）。
            let raw_ctx = egui::Context::default();
            let mut raw_style = theme;
            raw_style.animations = false;
            raw_style.apply(&raw_ctx, 1.0);
            let mut raw_value = 5.0_f64;
            let raw_id = std::cell::Cell::new(None);
            let mut raw_output = raw_ctx.run_ui(test_input(Vec::new()), |ui| {
                let response = ui.add(egui::DragValue::new(&mut raw_value));
                raw_id.set(Some(response.id));
                response.request_focus();
            });
            raw_output.textures_delta.clear();
            let mut raw_output = raw_ctx.run_ui(test_input(Vec::new()), |ui| {
                let _ = ui.add(egui::DragValue::new(&mut raw_value));
            });
            assert!(
                raw_ctx.memory(|memory| {
                    memory.has_focus(raw_id.get().expect("裸 DragValue 应有稳定 id"))
                }),
                "裸 DragValue 应进入聚焦编辑帧"
            );
            let mut raw_focus_strokes = 0;
            visit_shapes(&raw_output, &mut |shape| {
                if let egui::Shape::Rect(rect) = shape
                    && rect.stroke.width > 0.0
                    && rect.stroke.color == theme.accent
                {
                    raw_focus_strokes += 1;
                }
            });
            assert!(
                raw_focus_strokes >= 1,
                "测试前提失败：裸 DragValue 聚焦编辑应出现 egui 默认 accent 描边"
            );
            raw_output.textures_delta.clear();

            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut value = 5.0_f64;
            let focus_id = std::cell::Cell::new(None);
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                let response = super::with_no_text_edit_focus_stroke(ui, &theme, |ui| {
                    ui.add(egui::DragValue::new(&mut value))
                });
                focus_id.set(Some(response.id));
                response.request_focus();
            });
            output.textures_delta.clear();
            // 第二帧：DragValue 持有焦点时进入文本编辑模式（内部 TextEdit）。
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                let _ = super::with_no_text_edit_focus_stroke(ui, &theme, |ui| {
                    ui.add(egui::DragValue::new(&mut value))
                });
            });
            let id = focus_id.get().expect("DragValue 应有稳定 id");
            assert!(
                ctx.memory(|memory| memory.has_focus(id)),
                "DragValue 应保持焦点以继续文本编辑"
            );
            let mut focus_strokes = 0;
            visit_shapes(&output, &mut |shape| {
                if let egui::Shape::Rect(rect) = shape
                    && rect.stroke.width > 0.0
                    && rect.stroke.color == theme.accent
                {
                    focus_strokes += 1;
                }
            });
            assert_eq!(
                focus_strokes,
                0,
                "DragValue 聚焦编辑不得绘制 accent 焦点描边（主题 {}）",
                if theme.is_light() { "light" } else { "dark" }
            );
            output.textures_delta.clear();
        }
    }

    #[test]
    fn param_slider_semantic_fills_keep_white_text_contrast_across_themes_and_states() {
        for theme in [Theme::dark(), Theme::light()] {
            let theme_name = if theme.is_light() { "light" } else { "dark" };
            for tone in SliderTone::ALL {
                let inactive = tone.color_for_state(&theme, SliderVisualState::Inactive);
                let hovered = tone.color_for_state(&theme, SliderVisualState::Hovered);
                let pressed = tone.color_for_state(&theme, SliderVisualState::Pressed);
                assert_ne!(
                    inactive, hovered,
                    "{theme_name}/{tone:?} hover 色应与常态不同"
                );
                assert_ne!(
                    hovered, pressed,
                    "{theme_name}/{tone:?} pressed 色应与 hover 不同"
                );
                for (state, expected_fill, ptr_events) in [
                    (SliderVisualState::Inactive, inactive, Vec::new()),
                    (SliderVisualState::Hovered, hovered, Vec::new()),
                    (SliderVisualState::Pressed, pressed, Vec::new()),
                ] {
                    let ctx = egui::Context::default();
                    let mut style_theme = theme;
                    style_theme.animations = false;
                    style_theme.apply(&ctx, 1.0);
                    let mut value = 5.0;
                    let options = ParamSliderOptions::horizontal(tone, 160.0);
                    let (response, first_rects, first_texts) = render_param_slider_frame(
                        &ctx,
                        &mut value,
                        0.0..=10.0,
                        options,
                        Vec::new(),
                        false,
                    );
                    let center = response.rect.center();
                    let (rects, texts) = match state {
                        SliderVisualState::Inactive => (first_rects, first_texts),
                        SliderVisualState::Hovered => {
                            let mut events = ptr_events;
                            events.push(egui::Event::PointerMoved(center));
                            let (_, rects, texts) = render_param_slider_frame(
                                &ctx,
                                &mut value,
                                0.0..=10.0,
                                options,
                                events,
                                false,
                            );
                            (rects, texts)
                        }
                        SliderVisualState::Pressed => {
                            let mut events = ptr_events;
                            events.push(egui::Event::PointerMoved(center));
                            events.push(egui::Event::PointerButton {
                                pos: center,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                modifiers: egui::Modifiers::NONE,
                            });
                            let (_, rects, texts) = render_param_slider_frame(
                                &ctx,
                                &mut value,
                                0.0..=10.0,
                                options,
                                events,
                                false,
                            );
                            (rects, texts)
                        }
                    };
                    let thumb = rects
                        .iter()
                        .find(|shape| {
                            (shape.rect.width() - 38.0).abs() <= 0.25
                                && (shape.rect.height() - 28.0).abs() <= 0.25
                        })
                        .unwrap_or_else(|| {
                            panic!("{theme_name}/{tone:?}/{state:?} 应绘制 38×28 把手：{rects:?}")
                        });
                    assert_eq!(
                        thumb.fill, expected_fill,
                        "{theme_name}/{tone:?}/{state:?} 把手填充应使用状态色"
                    );
                    assert!(
                        texts
                            .iter()
                            .any(|(text, color)| text == "5.0" && *color == egui::Color32::WHITE),
                        "{theme_name}/{tone:?}/{state:?} 把手内应为白色值文本：{texts:?}"
                    );
                    let ratio = test_contrast_ratio(thumb.fill, egui::Color32::WHITE);
                    assert!(
                        ratio >= 4.5,
                        "{theme_name}/{tone:?}/{state:?} 把手 {:?} 上白字对比度 {ratio:.2}:1 低于 4.5:1",
                        thumb.fill
                    );
                }
            }
        }
    }

    fn tone_or(theme: Theme, tone: SliderTone) -> egui::Color32 {
        tone.color(&theme)
    }

    #[test]
    fn page_tab_bar_centers_55px_strip_with_selected_pill_and_bottom_indicator() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let labels = ["说明", "流参数", "位置插入", "完全自己写"];
        let mut selected = 0usize;
        let mut bar = None;
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            ui.set_max_width(600.0);
            bar = Some(page_tab_bar(ui, "page-tabs-test", &labels, &mut selected));
        });
        let bar = bar.expect("page_tab_bar 应返回响应");
        assert!(
            (bar.rect.height() - 55.0).abs() <= 0.5,
            "Tab 条高 55：{:?}",
            bar.rect
        );
        let rects = collect_rect_shapes(&output);
        let strip = rects
            .iter()
            .find(|shape| {
                shape.fill == theme.tab_strip_bg_secondary
                    && (shape.rect.height() - 55.0).abs() <= 0.5
            })
            .unwrap_or_else(|| panic!("应绘制 #242424 的 55px Tab 条：{rects:?}"));
        let pill = rects
            .iter()
            .find(|shape| {
                shape.fill == theme.tab_item_selected_bg
                    && (shape.rect.height() - 32.0).abs() <= 0.5
                    && shape.corner_radius == egui::CornerRadius::same(theme.tab_item_radius)
            })
            .unwrap_or_else(|| panic!("选中 tab 应为灰 α80、圆角 6、高 32：{rects:?}"));
        assert!(
            (pill.rect.center().y - strip.rect.center().y).abs() <= 0.5,
            "Tab 应在 55px 条内垂直居中：pill={:?} strip={:?}",
            pill.rect,
            strip.rect
        );
        let text_rects = collect_text_rects(&output);
        let first = text_rects
            .iter()
            .find(|(text, _)| text == labels[0])
            .map(|(_, rect)| *rect)
            .expect("应绘制第一个 Tab 文本");
        assert!(
            (first.left() - (pill.rect.left() + 20.0)).abs() <= 0.75
                && (pill.rect.right() - (first.right() + 20.0)).abs() <= 0.75,
            "tab 左右 padding 应为 20px：text={first:?} pill={:?}",
            pill.rect
        );
        let last = text_rects
            .iter()
            .find(|(text, _)| text == labels[3])
            .map(|(_, rect)| *rect)
            .expect("应绘制最后一个 Tab 文本");
        let group_left = first.left() - 20.0;
        let group_right = last.right() + 20.0;
        assert!(
            ((group_left + group_right) * 0.5 - strip.rect.center().x).abs() <= 0.75,
            "Tab 组应水平居中：left={group_left} right={group_right} strip={:?}",
            strip.rect
        );
        let indicator = rects
            .iter()
            .find(|shape| {
                shape.fill == theme.tab_indicator && (shape.rect.height() - 2.0).abs() <= 0.25
            })
            .unwrap_or_else(|| panic!("选中 tab 底部应有 2px #1E90FF 指示条：{rects:?}"));
        assert!(
            (indicator.rect.left() - (pill.rect.left() + 10.0)).abs() <= 0.5
                && (indicator.rect.right() - (pill.rect.right() - 10.0)).abs() <= 0.5,
            "指示条左右应缩 10px：indicator={:?} pill={:?}",
            indicator.rect,
            pill.rect
        );
        assert!(
            (indicator.rect.bottom() - pill.rect.bottom()).abs() <= 0.5,
            "指示条应贴 tab 底缘：indicator={:?} pill={:?}",
            indicator.rect,
            pill.rect
        );
        let colors = collect_text_colors(&output);
        assert!(
            colors
                .iter()
                .any(|(text, color)| text == labels[0] && *color == theme.tab_text_selected),
            "选中 tab 文字应为白色：{colors:?}"
        );
        assert!(
            colors
                .iter()
                .any(|(text, color)| text == labels[1] && *color == theme.tab_text),
            "未选 tab 文字应为 Silver：{colors:?}"
        );
        output.textures_delta.clear();

        // 点击第二个 tab：选中态切换、返回响应标记 changed。
        let second = text_rects
            .iter()
            .find(|(text, _)| text == labels[1])
            .map(|(_, rect)| rect.center())
            .expect("第二个 Tab 文本中心");
        let mut output = ctx.run_ui(test_input(vec![egui::Event::PointerMoved(second)]), |ui| {
            ui.set_max_width(600.0);
            let _ = page_tab_bar(ui, "page-tabs-test", &labels, &mut selected);
        });
        let hover_shapes = collect_rect_shapes(&output);
        output.textures_delta.clear();
        assert!(
            hover_shapes.iter().any(|shape| {
                shape.fill == theme.tab_item_hover_bg
                    && (shape.rect.height() - 32.0).abs() <= 0.5
                    && shape.corner_radius == egui::CornerRadius::same(theme.tab_item_radius)
            }),
            "hover 未选 tab 应为 200 灰 α40 圆角 6：{hover_shapes:?}"
        );
        let mut changed_response = None;
        let mut output = ctx.run_ui(
            test_input(vec![
                egui::Event::PointerMoved(second),
                egui::Event::PointerButton {
                    pos: second,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: second,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]),
            |ui| {
                ui.set_max_width(600.0);
                changed_response = Some(page_tab_bar(ui, "page-tabs-test", &labels, &mut selected));
            },
        );
        output.textures_delta.clear();
        assert_eq!(selected, 1, "点击第二个 Tab 应切换选中项");
        assert!(
            changed_response.is_some_and(|r| r.changed()),
            "切换选中项时响应应标记 changed"
        );
    }

    #[test]
    fn inline_title_description_uses_13pt_silver_title_and_10pt_description_same_row_until_narrow()
    {
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let title = "通用设置";
            let description =
                "CRF 直接写比特率，VBR 通过对应参数名和值来实现，填写一侧会清空另一侧";
            let mut wide_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                ui.set_max_width(760.0);
                wide_rect = inline_title_description(ui, title, description).rect;
            });
            let rects = collect_text_rects(&output);
            let colors = collect_text_colors(&output);
            let title_rect = rects
                .iter()
                .find(|(text, _)| text == title)
                .map(|(_, rect)| *rect)
                .expect("应绘制标题");
            let desc_rect = rects
                .iter()
                .find(|(text, _)| text.contains("CRF 直接写比特率"))
                .map(|(_, rect)| *rect)
                .expect("应绘制说明");
            assert!(
                (title_rect.center().y - desc_rect.center().y).abs() <= 2.0,
                "宽窗标题与说明应尽量同一行：title={title_rect:?} desc={desc_rect:?}"
            );
            assert!(desc_rect.left() > title_rect.right(), "说明应紧接标题右侧");
            assert!(
                colors
                    .iter()
                    .any(|(text, color)| text == title && *color == theme.text),
                "标题应为 Silver/正文色：{colors:?}"
            );
            assert!(
                colors
                    .iter()
                    .any(|(text, color)| text.contains("CRF 直接写比特率")
                        && *color == theme.text_description),
                "说明应为白 α120/主题说明色：{colors:?}"
            );
            let mut title_size = None;
            let mut desc_size = None;
            visit_shapes(&output, &mut |shape| {
                if let egui::Shape::Text(text) = shape {
                    let size = text
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|s| s.format.font_id.size);
                    if text.galley.text() == title {
                        title_size = size;
                    } else if text.galley.text().contains("CRF 直接写比特率") {
                        desc_size = size;
                    }
                }
            });
            assert_eq!(
                title_size,
                Some(theme.font_section),
                "标题为 13pt（17.33px）"
            );
            assert_eq!(desc_size, Some(theme.font_body), "说明为 10pt（13.3px）");
            output.textures_delta.clear();

            let mut narrow_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                ui.set_max_width(150.0);
                narrow_rect = inline_title_description(ui, title, description).rect;
            });
            let rects = collect_text_rects(&output);
            let title_rect = rects
                .iter()
                .find(|(text, _)| text == title)
                .map(|(_, rect)| *rect)
                .expect("窄窗应绘制标题");
            let desc_rect = rects
                .iter()
                .find(|(text, _)| text.starts_with("CRF"))
                .map(|(_, rect)| *rect)
                .expect("窄窗应绘制折行说明");
            assert!(
                narrow_rect.height() > wide_rect.height() + 10.0,
                "窄窗才换行：wide={wide_rect:?} narrow={narrow_rect:?}"
            );
            assert!(
                desc_rect.top() + 0.5 >= title_rect.bottom(),
                "窄窗说明应换到标题下方：title={title_rect:?} desc={desc_rect:?}"
            );
            output.textures_delta.clear();
        }
    }

    #[test]
    fn list_shell_frame_and_header_style_expose_3fui_tokens() {
        for theme in [Theme::dark(), Theme::light()] {
            let frame = list_shell_frame(&theme);
            assert_eq!(frame.fill, theme.list_surface);
            assert_eq!(
                frame.corner_radius,
                egui::CornerRadius::same(theme.radius_lg)
            );
            assert_eq!(frame.stroke, egui::Stroke::NONE);
            assert_eq!(frame.inner_margin, egui::Margin::ZERO);
        }
        assert_eq!(ListTableStyle::default().header_height, 40.0);
        assert_eq!(ListTableStyle::compact().header_height, 36.0);
    }

    #[test]
    fn dyn_table_paints_rounded_grey_shell_header_separators_selected_overlay_and_empty_state() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let columns = [
            TableColumn::fixed("名称", 160.0),
            TableColumn::fixed("状态", 120.0),
            TableColumn::remainder("备注"),
        ];
        let render = |rows: usize, selected: Option<usize>, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(test_input(events), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(500.0, 260.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(500.0);
                        ui.set_min_height(260.0);
                        let outcome = dyn_table(
                            ui,
                            "list-shell-test",
                            &columns,
                            rows,
                            40.0,
                            selected,
                            |index, row| {
                                row.col(|ui| {
                                    ui.label(format!("行{index}"));
                                });
                                row.col(|ui| {
                                    ui.label("完成");
                                });
                                row.col(|ui| {
                                    ui.label("备注");
                                });
                            },
                        );
                        assert!(outcome.keyboard_move.is_none());
                    },
                );
            });
            let shapes = collect_rect_shapes(&output);
            let rects = collect_text_rects(&output);
            let colors = collect_text_colors(&output);
            output.textures_delta.clear();
            (shapes, rects, colors)
        };

        // 空态：完整灰圆角壳（半径 10，底 #363636），表头透明同底、无旧 #1E1E1E 块。
        let (shapes, _, _) = render(0, None, Vec::new());
        let shell = shapes
            .iter()
            .find(|shape| {
                shape.fill == theme.list_surface
                    && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                    && (shape.rect.width() - 500.0).abs() <= 1.5
            })
            .unwrap_or_else(|| {
                panic!("dyn_table 应绘制 500 宽的 #363636 圆角 10 列表壳：{shapes:?}")
            });
        assert_eq!(
            theme.list_surface,
            egui::Color32::from_rgb(0x36, 0x36, 0x36)
        );
        assert!(
            (shell.rect.height() - 260.0).abs() <= 2.5,
            "空态列表壳应完整覆盖 500×260 区域（表头 + 空表体）：{:?}",
            shell.rect
        );
        assert_eq!(shell.stroke, egui::Stroke::NONE, "列表壳无边框");
        assert!(
            !shapes.iter().any(|shape| {
                shape.fill == theme.table_header_bg
                    && shape.rect.width() > 10.0
                    && shape.rect.bottom() <= shell.rect.top() + 46.0
            }),
            "表头不应再铺旧 #1E1E1E 不透明底：{shapes:?}"
        );
        let separators: Vec<_> = shapes
            .iter()
            .filter(|shape| shape.fill == theme.list_header_separator)
            .collect();
        assert_eq!(
            theme.list_header_separator,
            egui::Color32::from_rgb(0x50, 0x50, 0x50)
        );
        let vertical: Vec<_> = separators
            .iter()
            .filter(|shape| shape.rect.height() > shape.rect.width() && shape.rect.width() <= 2.5)
            .collect();
        let horizontal: Vec<_> = separators
            .iter()
            .filter(|shape| shape.rect.width() > shape.rect.height() && shape.rect.height() <= 2.5)
            .collect();
        assert_eq!(
            vertical.len(),
            3,
            "3 列应有 3 条列竖线（含末列右线）：{separators:?}"
        );
        assert_eq!(horizontal.len(), 1, "表头底部应有 1 条横线：{separators:?}");
        let header_line = horizontal[0];
        assert!(
            (header_line.rect.width() - (shell.rect.width() - 20.0)).abs() <= 1.5,
            "底部横线左右缩 10px：line={:?} shell={:?}",
            header_line.rect,
            shell.rect
        );
        assert!(
            (header_line.rect.bottom() - (shell.rect.top() + 40.0)).abs() <= 0.75,
            "40px 表头底线应贴表头下缘：line={:?} shell={:?}",
            header_line.rect,
            shell.rect
        );
        for line in &vertical {
            assert!(
                (line.rect.top() - (shell.rect.top() + 4.0)).abs() <= 0.75
                    && (line.rect.bottom() - (shell.rect.top() + 36.0)).abs() <= 0.75,
                "列竖线在表头上下各缩 4px：line={:?} shell={:?}",
                line.rect,
                shell.rect
            );
        }

        // 数据/选中态：选中行是一张内缩的圆角高亮卡（与准备/队列同一视觉语言），
        // 不再由 egui_extras 逐列铺满零圆角整行；文字与表头同一左内边距。
        let (shapes, rects, colors) = render(2, Some(0), Vec::new());
        let header_text = rects
            .iter()
            .find(|(text, _)| text == "名称")
            .map(|(_, rect)| *rect)
            .expect("应绘制表头文字");
        assert!(
            colors
                .iter()
                .any(|(text, color)| text == "名称" && *color == theme.text),
            "表头文字应为 Silver 正常字重：{colors:?}"
        );
        assert!(
            (header_text.center().y - (shell.rect.top() + 20.0)).abs() <= 1.5,
            "40px 表头文字应垂直居中：text={header_text:?}"
        );
        let body_text = rects
            .iter()
            .find(|(text, _)| text == "行0")
            .map(|(_, rect)| *rect)
            .expect("应绘制首行文字");
        assert!(
            body_text.left() - shell.rect.left() >= 10.0,
            "首列文字应与表格左缘留出至少 10px 内边距：text={body_text:?} shell={shell:?}"
        );
        assert!(
            (body_text.left() - header_text.left()).abs() <= 1.0,
            "首列表头与正文左缘应对齐：header={header_text:?} body={body_text:?}"
        );
        let second_header = rects
            .iter()
            .find(|(text, _)| text == "状态")
            .map(|(_, rect)| *rect)
            .expect("应绘制第二列表头");
        let second_body = rects
            .iter()
            .find(|(text, _)| text == "完成")
            .map(|(_, rect)| *rect)
            .expect("应绘制第二列正文");
        assert!(
            (second_body.left() - second_header.left()).abs() <= 1.0,
            "其余列表头与正文也应共用同一左内边距：header={second_header:?} body={second_body:?}"
        );
        let selected_cards: Vec<_> = shapes
            .iter()
            .filter(|shape| {
                shape.fill == theme.list_surface_row_selected
                    && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                    && (shape.rect.height() - 40.0).abs() <= 1.0
            })
            .collect();
        assert_eq!(
            selected_cards.len(),
            1,
            "选中行应是一张整条圆角高亮卡，不是逐列/整行零圆角矩形：{shapes:?}"
        );
        let card = selected_cards[0];
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        assert!(
            (card.rect.left() - (shell.rect.left() + reserve)).abs() <= 0.75
                && (card.rect.right() - (shell.rect.right() - reserve)).abs() <= 0.75,
            "高亮卡左右应按滚动槽 gutter 内缩（reserve={reserve}）：card={:?} shell={:?}",
            card.rect,
            shell.rect
        );
        assert!(
            card.rect.width() < shell.rect.width() - 2.0 * reserve + 1.0
                && card.rect.left() > shell.rect.left()
                && card.rect.right() < shell.rect.right(),
            "高亮卡不得铺满整行宽：card={:?} shell={:?}",
            card.rect,
            shell.rect
        );
        assert!(
            card.rect.top() >= shell.rect.top() + 39.0,
            "高亮卡应位于表头下方：card={:?} shell={:?}",
            card.rect,
            shell.rect
        );
        assert_eq!(card.stroke, egui::Stroke::NONE, "高亮卡无边框/内框");
        assert_eq!(theme.table_row_radius, 12, "圆角与队列高亮卡一致");
        assert!(
            !shapes
                .iter()
                .any(|shape| shape.fill == theme.list_row_selected
                    && (shape.rect.height() - 40.0).abs() <= 1.0),
            "不应再出现 egui_extras 逐列铺出的零圆角旧选中底色：{shapes:?}"
        );
        assert!(
            !shapes
                .iter()
                .any(|shape| shape.fill == theme.table_row_alt_bg),
            "新灰列表不应保留旧斑马纹底色"
        );

        // 可参数表头高 36（比特率可视化）：表头底线与文字中心随之下移/上移。
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(500.0, 220.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(500.0);
                    ui.set_min_height(220.0);
                    let _ = dyn_table_with_style(
                        ui,
                        "list-shell-compact",
                        &columns,
                        0,
                        40.0,
                        None,
                        ListTableStyle::compact(),
                        |_, _| {},
                    );
                },
            );
        });
        let shapes = collect_rect_shapes(&output);
        let rects = collect_text_rects(&output);
        output.textures_delta.clear();
        let compact_shell = shapes
            .iter()
            .find(|shape| {
                shape.fill == theme.list_surface && (shape.rect.width() - 500.0).abs() <= 1.5
            })
            .map(|shape| shape.rect)
            .expect("compact 表也应绘制列表壳");
        let compact_header_text = rects
            .iter()
            .find(|(text, _)| text == "名称")
            .map(|(_, rect)| *rect)
            .expect("compact 表应绘制表头文字");
        assert!(
            (compact_header_text.center().y - (compact_shell.top() + 18.0)).abs() <= 1.5,
            "36px 表头文字应垂直居中在 top+18：text={compact_header_text:?} shell={compact_shell:?}"
        );
        let compact_line = shapes
            .iter()
            .find(|shape| shape.fill == theme.list_header_separator && shape.rect.width() > 100.0)
            .expect("compact 表应有表头底线");
        assert!(
            (compact_line.rect.bottom() - (compact_shell.top() + 36.0)).abs() <= 0.75,
            "36px 表头底线应在 top+36：line={:?}",
            compact_line.rect
        );
    }

    #[test]
    fn dyn_table_and_multi_hover_selection_paint_same_inset_rounded_cards_in_both_themes() {
        use std::cell::RefCell;
        use std::rc::Rc;

        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let ctx = egui::Context::default();
            let mut applied = theme;
            applied.animations = false;
            applied.apply(&ctx, 1.0);
            let columns = [
                TableColumn::fixed("名称", 180.0),
                TableColumn::remainder("说明"),
            ];
            let rows: Rc<RefCell<Vec<egui::Rect>>> = Rc::new(RefCell::new(Vec::new()));
            let selected = std::collections::BTreeSet::from([1usize, 2usize]);
            let render = |events: Vec<egui::Event>, multi: bool| {
                let rows = Rc::clone(&rows);
                let mut output = ctx.run_ui(test_input(events), |ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(480.0, 220.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(480.0);
                            ui.set_min_height(220.0);
                            if multi {
                                let rows = Rc::clone(&rows);
                                let _ = dyn_table_multi(
                                    ui,
                                    "card-multi-theme-test",
                                    &columns,
                                    3,
                                    40.0,
                                    &selected,
                                    |index, row| {
                                        row.col(|ui| {
                                            ui.add(
                                                egui::Label::new(egui::RichText::new(format!(
                                                    "行{index}"
                                                )))
                                                .truncate(),
                                            );
                                        });
                                        row.col(|ui| {
                                            ui.add(
                                                egui::Label::new(egui::RichText::new("说明"))
                                                    .truncate(),
                                            );
                                        });
                                        rows.borrow_mut().push(row.rect());
                                    },
                                );
                            } else {
                                let rows = Rc::clone(&rows);
                                let _ = dyn_table(
                                    ui,
                                    "card-single-theme-test",
                                    &columns,
                                    3,
                                    40.0,
                                    Some(1),
                                    |index, row| {
                                        row.col(|ui| {
                                            ui.add(
                                                egui::Label::new(egui::RichText::new(format!(
                                                    "行{index}"
                                                )))
                                                .truncate(),
                                            );
                                        });
                                        row.col(|ui| {
                                            ui.add(
                                                egui::Label::new(egui::RichText::new("说明"))
                                                    .truncate(),
                                            );
                                        });
                                        rows.borrow_mut().push(row.rect());
                                    },
                                );
                            }
                        },
                    );
                });
                let shapes = collect_rect_shapes(&output);
                output.textures_delta.clear();
                let row_rects = rows.borrow().clone();
                rows.borrow_mut().clear();
                (shapes, row_rects)
            };
            // 期望色写主题 token 的 3FUI 字面值，token 漂移时测试必须失败。
            let (selected_rgb, hover_rgb) = if tag == "dark" {
                ([0x4Eu8, 0x4E, 0x4E], [0x42u8, 0x42, 0x42])
            } else {
                ([0xB8u8, 0xCE, 0xE2], [0xD6u8, 0xE6, 0xF2])
            };
            assert_eq!(
                [
                    theme.list_surface_row_selected.r(),
                    theme.list_surface_row_selected.g(),
                    theme.list_surface_row_selected.b()
                ],
                selected_rgb,
                "{tag}: 选中卡底色"
            );
            assert_eq!(
                [
                    theme.list_surface_row_hover.r(),
                    theme.list_surface_row_hover.g(),
                    theme.list_surface_row_hover.b()
                ],
                hover_rgb,
                "{tag}: 悬停卡底色"
            );
            assert_eq!(theme.table_row_radius, 12, "{tag}: 高亮圆角 12px");
            let reserve = ctx
                .style_of(if tag == "dark" {
                    egui::Theme::Dark
                } else {
                    egui::Theme::Light
                })
                .spacing
                .scroll
                .allocated_width();

            for _ in 0..3 {
                let _ = render(
                    vec![egui::Event::PointerMoved(egui::pos2(790.0, 590.0))],
                    false,
                );
            }
            let (_, warm_rows) = render(Vec::new(), false);
            let hover_pos = warm_rows[0].center();
            let _ = render(vec![egui::Event::PointerMoved(hover_pos)], false);
            let (shapes, row_rects) = render(Vec::new(), false);
            let cards_for = |shapes: &[egui::epaint::RectShape], fill: egui::Color32| {
                shapes
                    .iter()
                    .filter(|shape| {
                        shape.fill == fill
                            && shape.corner_radius
                                == egui::CornerRadius::same(theme.table_row_radius)
                            && (shape.rect.height() - 40.0).abs() <= 1.0
                    })
                    .map(|shape| shape.rect)
                    .collect::<Vec<_>>()
            };
            let selected_cards = cards_for(&shapes, theme.list_surface_row_selected);
            let hover_cards = cards_for(&shapes, theme.list_surface_row_hover);
            assert_eq!(
                selected_cards.len(),
                1,
                "{tag}: dyn_table 选中行应有 1 张卡"
            );
            assert_eq!(hover_cards.len(), 1, "{tag}: dyn_table 悬停行应有 1 张卡");
            let bg_shape = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.list_surface
                        && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                        && shape.rect.width() > 400.0
                })
                .unwrap_or_else(|| panic!("{tag}: 应绘制真实表壳 Shape"));
            assert_ne!(
                selected_rgb,
                [bg_shape.fill.r(), bg_shape.fill.g(), bg_shape.fill.b()],
                "{tag}: 真实选中卡 Shape 填充不得与真实表壳背景同色"
            );
            assert_ne!(
                hover_rgb,
                [bg_shape.fill.r(), bg_shape.fill.g(), bg_shape.fill.b()],
                "{tag}: 悬停卡填充不得与真实表壳背景同色"
            );
            assert_ne!(
                selected_rgb, hover_rgb,
                "{tag}: 选中与悬停 Shape 色彩必须不同"
            );
            let selected_shape = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.list_surface_row_selected
                        && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                        && shape.rect.width() > 200.0
                })
                .expect("应找到真实选中卡 Shape");
            let hover_shape = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.list_surface_row_hover
                        && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                        && shape.rect.width() > 200.0
                })
                .expect("应找到真实悬停卡 Shape");
            let selected_vs_bg = test_contrast_ratio(selected_shape.fill, bg_shape.fill);
            let hover_vs_bg = test_contrast_ratio(hover_shape.fill, bg_shape.fill);
            let selected_vs_hover = test_contrast_ratio(selected_shape.fill, hover_shape.fill);
            assert!(
                selected_vs_bg >= 1.44 && hover_vs_bg >= 1.13 && selected_vs_hover >= 1.19,
                "{tag}: 表壳/选中/悬停亮度对比不足：sel/bg={selected_vs_bg:.3} hover/bg={hover_vs_bg:.3} sel/hover={selected_vs_hover:.3}"
            );
            assert!(
                test_contrast_ratio(theme.table_row_text, theme.list_surface_row_selected) >= 4.5,
                "{tag}: 选中卡正文对比度低于 AA 4.5"
            );
            let full_row = row_rects[0];
            let table_shell_left = full_row.left();
            let table_shell_right = full_row.left() + 480.0;
            for (kind, card) in [("选中", selected_cards[0]), ("悬停", hover_cards[0])] {
                assert!(
                    card.left() > table_shell_left + 0.5
                        && card.right() <= table_shell_right - reserve + 0.75
                        && card.width() < full_row.width() - 2.0,
                    "{tag}: {kind}卡必须左右内缩且比整行窄：card={card:?} row={full_row:?}"
                );
                assert!(
                    (card.left() - (full_row.left() + reserve)).abs() <= 0.75
                        && (card.right() - (full_row.right())).abs() <= 0.75,
                    "{tag}: {kind}卡左 gutter={reserve}px，右缘对齐内容右界：card={card:?} row={full_row:?}"
                );
            }

            for _ in 0..3 {
                let _ = render(
                    vec![egui::Event::PointerMoved(egui::pos2(790.0, 590.0))],
                    true,
                );
            }
            let (_, multi_rows) = render(Vec::new(), true);
            let _ = render(
                vec![egui::Event::PointerMoved(multi_rows[0].center())],
                true,
            );
            let (shapes, multi_rows) = render(Vec::new(), true);
            let selected_cards = cards_for(&shapes, theme.list_surface_row_selected);
            let hover_cards = cards_for(&shapes, theme.list_surface_row_hover);
            assert_eq!(
                selected_cards.len(),
                2,
                "{tag}: dyn_table_multi 两个选中行应各有一张圆角卡"
            );
            assert_eq!(
                hover_cards.len(),
                1,
                "{tag}: dyn_table_multi 未选中悬停行一张卡"
            );
            assert!(selected_cards.iter().all(|card| {
                card.left() > multi_rows[0].left() + 0.5
                    && card.right() <= multi_rows[0].left() + 480.0 - reserve + 0.75
                    && card.width() < multi_rows[0].width() - 2.0
            }));
        }
    }

    #[test]
    fn dyn_table_multi_quality_columns_keep_width_and_scroll_reserve_with_cell_padding() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let columns = [
            TableColumn::fixed("文件", 350.0),
            TableColumn::fixed("PSNR", 80.0),
            TableColumn::fixed("SSIM", 80.0),
            TableColumn::fixed("VMAF", 80.0),
            TableColumn::fixed("XPSNR", 80.0),
        ];
        let selected = std::collections::BTreeSet::from([0usize]);
        let cells: Rc<RefCell<Vec<egui::Rect>>> = Rc::new(RefCell::new(Vec::new()));
        let file_label: Rc<RefCell<Option<egui::Rect>>> = Rc::new(RefCell::new(None));
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(500.0, 220.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(500.0);
                    ui.set_min_height(220.0);
                    let cells = Rc::clone(&cells);
                    let file_label = Rc::clone(&file_label);
                    let _ = dyn_table_multi(
                        ui,
                        "quality-table",
                        &columns,
                        2,
                        theme.table_row_height,
                        &selected,
                        move |index, row| {
                            row.col(|ui| {
                                let response = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(format!(
                                            "对比文件_{index}_very_long_name.mp4"
                                        ))
                                        .size(theme.font_small),
                                    )
                                    .truncate(),
                                );
                                if index == 0 {
                                    *file_label.borrow_mut() = Some(response.rect);
                                }
                            });
                            for value in ["92.1", "0.981", "97.5", "45.2"] {
                                row.col(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(value).size(theme.font_small),
                                        )
                                        .truncate(),
                                    );
                                });
                            }
                            cells.borrow_mut().push(row.rect());
                        },
                    );
                },
            );
        });
        let shapes = collect_rect_shapes(&output);
        let rects = collect_text_rects(&output);
        output.textures_delta.clear();
        let shell = shapes
            .iter()
            .find(|shape| {
                shape.fill == theme.list_surface && (shape.rect.width() - 500.0).abs() <= 1.5
            })
            .map(|shape| shape.rect)
            .expect("质量表应绘制 500 宽列表壳");
        let header_file = rects
            .iter()
            .find(|(text, _)| text == "文件")
            .map(|(_, rect)| *rect)
            .expect("应绘制文件表头");
        let body_file = file_label.borrow().expect("应绘制文件列标签");
        assert!(
            body_file.left() - shell.left() >= 10.0,
            "质量评测/对比文件列表首列文字必须离开表左缘（≥10px）：label={body_file:?} shell={shell:?}"
        );
        assert!(
            (body_file.left() - header_file.left()).abs() <= 1.0,
            "质量表文件列正文与表头左缘对齐：header={header_file:?} body={body_file:?}"
        );
        let full_rows = cells.borrow().clone();
        assert!(full_rows.len() >= 2);
        let row_rect = full_rows[0];
        assert!(
            (row_rect.right() - (shell.right() - reserve)).abs() <= 0.5,
            "共享单元格内边距不得改动列宽求解/末列贴右/滚动条预留：row={row_rect:?} shell={shell:?} reserve={reserve}"
        );
        assert!(
            row_rect.right() < shell.right() - reserve + 0.5,
            "末列内容右缘不得侵占滚动条槽：row={row_rect:?} shell={shell:?}"
        );
        assert!(
            !shapes.iter().any(|shape| {
                shape.fill == theme.list_row_selected
                    && (shape.rect.height() - theme.table_row_height).abs() <= 1.0
            }),
            "质量表不得回退为 egui_extras 逐列旧选中底色"
        );
    }

    #[test]
    fn dyn_table_and_multi_report_blank_body_click_only_inside_body_and_row_wins() {
        use std::cell::RefCell;
        use std::rc::Rc;

        for multi in [false, true] {
            let ctx = egui::Context::default();
            let mut theme = Theme::dark();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let columns = [
                TableColumn::fixed("名称", 160.0),
                TableColumn::fixed("状态", 120.0),
                TableColumn::remainder("备注"),
            ];
            let multi_selected = std::collections::BTreeSet::from([0usize, 1usize]);
            let rows: Rc<RefCell<Vec<egui::Rect>>> = Rc::new(RefCell::new(Vec::new()));
            let render = |events: Vec<egui::Event>| -> (TableOutcome, dyn_table_probe::Geometry) {
                rows.borrow_mut().clear();
                let mut outcome = TableOutcome::default();
                let rows_for_table = Rc::clone(&rows);
                let mut output = ctx.run_ui(test_input(events), |ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(500.0, 260.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(500.0);
                            ui.set_min_height(260.0);
                            if multi {
                                outcome = dyn_table_multi(
                                    ui,
                                    "bg-click-multi",
                                    &columns,
                                    2,
                                    40.0,
                                    &multi_selected,
                                    |index, row| {
                                        row.col(|ui| {
                                            ui.label(format!("行{index}"));
                                        });
                                        row.col(|ui| {
                                            ui.label("完成");
                                        });
                                        row.col(|ui| {
                                            ui.label("备注");
                                        });
                                        rows_for_table.borrow_mut().push(row.rect());
                                    },
                                );
                            } else {
                                outcome = dyn_table(
                                    ui,
                                    "bg-click-single",
                                    &columns,
                                    2,
                                    40.0,
                                    Some(0),
                                    |index, row| {
                                        row.col(|ui| {
                                            ui.label(format!("行{index}"));
                                        });
                                        row.col(|ui| {
                                            ui.label("完成");
                                        });
                                        row.col(|ui| {
                                            ui.label("备注");
                                        });
                                        rows_for_table.borrow_mut().push(row.rect());
                                    },
                                );
                            }
                        },
                    );
                });
                let geometry = dyn_table_probe::take();
                output.textures_delta.clear();
                (outcome, geometry)
            };
            let pointer_event = |pos: egui::Pos2, button: egui::PointerButton, pressed: bool| {
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }
            };
            let click = |pos: egui::Pos2, button: egui::PointerButton| -> TableOutcome {
                let _ = render(vec![egui::Event::PointerMoved(pos)]);
                let _ = render(vec![pointer_event(pos, button, true)]);
                render(vec![pointer_event(pos, button, false)]).0
            };
            for _ in 0..3 {
                let _ = render(Vec::new());
            }
            let (_, geometry) = render(Vec::new());
            let inner = geometry.body_inner_rect.expect("应记录表体 inner_rect");
            let row_rects = rows.borrow().clone();
            assert_eq!(row_rects.len(), 2);
            assert!(
                inner.bottom() > row_rects[1].bottom() + 20.0,
                "需要真实行下方空白区：inner={inner:?} rows={row_rects:?}"
            );
            let blank = egui::pos2(inner.center().x, inner.bottom() - 10.0);
            assert!(inner.contains(blank));
            assert!(!row_rects.iter().any(|rect| rect.contains(blank)));

            let clicked_blank = click(blank, egui::PointerButton::Primary);
            assert!(
                clicked_blank.background_clicked,
                "multi={multi}: 左键点击表体项目区空白应报告 background_clicked"
            );
            assert_eq!(clicked_blank.clicked, None);
            assert_eq!(clicked_blank.double_clicked, None);

            let clicked_row = click(row_rects[0].center(), egui::PointerButton::Primary);
            assert_eq!(
                clicked_row.clicked,
                Some(0),
                "multi={multi}: 行点击必须保留并优先于空白清选"
            );
            assert!(
                !clicked_row.background_clicked,
                "multi={multi}: 同一帧行点击优先，background_clicked 必须为 false"
            );

            let header = egui::pos2(blank.x, row_rects[0].top() - 20.0);
            let clicked_header = click(header, egui::PointerButton::Primary);
            assert!(
                !clicked_header.background_clicked,
                "multi={multi}: 点击表头不得清选"
            );

            let scrollbar = egui::pos2(row_rects[0].left() + 500.0 - 5.0, blank.y);
            let clicked_scrollbar = click(scrollbar, egui::PointerButton::Primary);
            assert!(
                !clicked_scrollbar.background_clicked,
                "multi={multi}: 点击滚动槽不得清选"
            );

            let outside = egui::pos2(blank.x, inner.bottom() + 20.0);
            let clicked_outside = click(outside, egui::PointerButton::Primary);
            assert!(
                !clicked_outside.background_clicked,
                "multi={multi}: 点击表格外区域不得清选"
            );

            let row_gap = egui::pos2(row_rects[0].left() + 164.0, row_rects[0].center().y);
            let clicked_gap = click(row_gap, egui::PointerButton::Primary);
            assert!(
                !clicked_gap.background_clicked,
                "multi={multi}: 列间隙位于行项目带内，不应视作空白清选"
            );

            let clicked_right = click(blank, egui::PointerButton::Secondary);
            assert!(
                !clicked_right.background_clicked,
                "multi={multi}: 右键点击空白不得清选"
            );

            // 空白处拖动（例如文本选择/滚动）不算纯点击。
            let drag_end = blank + egui::vec2(36.0, 0.0);
            let _ = render(vec![egui::Event::PointerMoved(blank)]);
            let _ = render(vec![pointer_event(
                blank,
                egui::PointerButton::Primary,
                true,
            )]);
            let _ = render(vec![egui::Event::PointerMoved(drag_end)]);
            let dragged = render(vec![pointer_event(
                drag_end,
                egui::PointerButton::Primary,
                false,
            )])
            .0;
            assert!(
                !dragged.background_clicked,
                "multi={multi}: 拖动释放不得触发背景清选"
            );
        }
    }

    #[test]
    fn dyn_table_and_multi_side_gutter_between_row_edge_and_highlight_card_clears_selection() {
        use std::cell::RefCell;
        use std::rc::Rc;

        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            for multi in [false, true] {
                let ctx = egui::Context::default();
                let mut applied = theme;
                applied.animations = false;
                applied.apply(&ctx, 1.0);
                let reserve = ctx
                    .style_of(if tag == "dark" {
                        egui::Theme::Dark
                    } else {
                        egui::Theme::Light
                    })
                    .spacing
                    .scroll
                    .allocated_width();
                assert!(reserve > 1.0, "{tag}: 需要正的滚动槽预留作为左侧 gutter");
                let columns = [
                    TableColumn::fixed("名称", 160.0),
                    TableColumn::fixed("状态", 120.0),
                    TableColumn::remainder("备注"),
                ];
                let multi_selected = std::collections::BTreeSet::from([0usize]);
                let rows: Rc<RefCell<Vec<egui::Rect>>> = Rc::new(RefCell::new(Vec::new()));
                let render = |events: Vec<egui::Event>| {
                    rows.borrow_mut().clear();
                    let mut outcome = TableOutcome::default();
                    let rows_for_table = Rc::clone(&rows);
                    let mut output = ctx.run_ui(test_input(events), |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(500.0, 260.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(500.0);
                                ui.set_min_height(260.0);
                                if multi {
                                    outcome = dyn_table_multi(
                                        ui,
                                        "side-gutter-multi",
                                        &columns,
                                        2,
                                        40.0,
                                        &multi_selected,
                                        |index, row| {
                                            row.col(|ui| {
                                                ui.label(format!("行{index}"));
                                            });
                                            row.col(|ui| {
                                                ui.label("完成");
                                            });
                                            row.col(|ui| {
                                                ui.label("备注");
                                            });
                                            rows_for_table.borrow_mut().push(row.rect());
                                        },
                                    );
                                } else {
                                    outcome = dyn_table(
                                        ui,
                                        "side-gutter-single",
                                        &columns,
                                        2,
                                        40.0,
                                        Some(0),
                                        |index, row| {
                                            row.col(|ui| {
                                                ui.label(format!("行{index}"));
                                            });
                                            row.col(|ui| {
                                                ui.label("完成");
                                            });
                                            row.col(|ui| {
                                                ui.label("备注");
                                            });
                                            rows_for_table.borrow_mut().push(row.rect());
                                        },
                                    );
                                }
                            },
                        );
                    });
                    let shapes = collect_rect_shapes(&output);
                    output.textures_delta.clear();
                    (outcome, rows.borrow().clone(), shapes)
                };
                let pointer_event = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                let click = |pos: egui::Pos2| {
                    let _ = render(vec![egui::Event::PointerMoved(pos)]);
                    let _ = render(vec![pointer_event(pos, true)]);
                    render(vec![pointer_event(pos, false)]).0
                };
                let right_click = |pos: egui::Pos2| {
                    let _ = render(vec![egui::Event::PointerMoved(pos)]);
                    let secondary = |pressed| egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    };
                    let _ = render(vec![secondary(true)]);
                    render(vec![secondary(false)]).0
                };
                for _ in 0..3 {
                    let _ = render(Vec::new());
                }
                let (_, row_rects, shapes) = render(Vec::new());
                assert_eq!(row_rects.len(), 2, "{tag}/multi={multi}: 应渲染两行");
                let row = row_rects[0];
                let card = shapes
                    .iter()
                    .filter(|shape| {
                        shape.fill == theme.list_surface_row_selected
                            && shape.corner_radius
                                == egui::CornerRadius::same(theme.table_row_radius)
                            && (shape.rect.height() - 40.0).abs() <= 1.0
                    })
                    .map(|shape| shape.rect)
                    .next()
                    .expect("应绘制真实的选中行高亮卡");
                assert!(
                    card.left() - row.left() >= reserve - 0.75
                        && card.left() - row.left() <= reserve + 0.75,
                    "{tag}/multi={multi}: 高亮卡左侧应内缩滚动槽 gutter：card={card:?} row={row:?} reserve={reserve}"
                );
                let side_gutter = egui::pos2((row.left() + card.left()) * 0.5, card.center().y);
                assert!(
                    !card.contains(side_gutter) && row.contains(side_gutter),
                    "{tag}/multi={multi}: 对照点必须落在高亮卡之外、行矩形之内的左侧窄条：side={side_gutter:?} card={card:?} row={row:?}"
                );

                let clicked_side = click(side_gutter);
                assert!(
                    clicked_side.background_clicked,
                    "{tag}/multi={multi}: 点击高亮卡与表格左缘之间的侧边空白应报告 background_clicked（实际：{clicked_side:?}）"
                );
                assert_eq!(
                    clicked_side.clicked, None,
                    "{tag}/multi={multi}: 侧边空白不得被当成行点击"
                );
                assert_eq!(
                    clicked_side.double_clicked, None,
                    "{tag}/multi={multi}: 侧边空白不得被当成行双击"
                );

                let right_clicked_side = right_click(side_gutter);
                assert!(
                    !right_clicked_side.background_clicked,
                    "{tag}/multi={multi}: 右键点击侧边空白不得清选"
                );
                assert_eq!(
                    right_clicked_side.clicked, None,
                    "{tag}/multi={multi}: 右键点击侧边空白不得选中行"
                );

                // 侧边空白处拖动释放不算纯点击（不触发清选）。
                let drag_end = side_gutter + egui::vec2(36.0, 0.0);
                let _ = render(vec![egui::Event::PointerMoved(side_gutter)]);
                let _ = render(vec![pointer_event(side_gutter, true)]);
                let _ = render(vec![egui::Event::PointerMoved(drag_end)]);
                let dragged_side = render(vec![pointer_event(drag_end, false)]).0;
                assert!(
                    !dragged_side.background_clicked,
                    "{tag}/multi={multi}: 侧边空白拖动释放不得触发背景清选"
                );

                let clicked_card = click(card.center());
                assert_eq!(
                    clicked_card.clicked,
                    Some(0),
                    "{tag}/multi={multi}: 高亮卡内的行内容点击仍应选中该行并优先于空白清选"
                );
                assert!(
                    !clicked_card.background_clicked,
                    "{tag}/multi={multi}: 行点击同帧不得触发背景清选"
                );

                let right_scroll_slot =
                    egui::pos2(row.left() + 500.0 - reserve * 0.5, card.center().y);
                let clicked_scroll_slot = click(right_scroll_slot);
                assert!(
                    !clicked_scroll_slot.background_clicked,
                    "{tag}/multi={multi}: 右侧真实滚动槽保留区点击不得清选"
                );
            }
        }
    }

    #[test]
    fn combo_fields_share_3fui_surface_height_radius_and_borderless_style() {
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut selected = "Alpha".to_owned();
            let mut enum_value = 1u8;
            let mut string_rect = egui::Rect::NOTHING;
            let mut enum_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                let a = combo_field(
                    ui,
                    "combo-style",
                    &mut selected,
                    &["Alpha", "Beta"],
                    200.0,
                    None,
                );
                string_rect = a.response.rect;
                let b = combo_enum_field(
                    ui,
                    "combo-enum-style",
                    &mut enum_value,
                    &[(0, "零"), (1, "一")],
                    180.0,
                    None,
                );
                enum_rect = b.response.rect;
            });
            output.textures_delta.clear();
            assert!(
                (string_rect.height() - 32.0).abs() <= 0.5,
                "普通下拉高 32：{string_rect:?}"
            );
            assert!(
                (enum_rect.height() - 32.0).abs() <= 0.5,
                "枚举下拉高 32：{enum_rect:?}"
            );
            let shapes = collect_rect_shapes(&output);
            for (width, label) in [(200.0, "combo_field"), (180.0, "combo_enum_field")] {
                assert!(
                    shapes.iter().any(|shape| {
                        (shape.rect.width() - width).abs() <= 1.0
                            && (shape.rect.height() - 32.0).abs() <= 0.5
                            && shape.fill == theme.control_surface
                            && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                            && shape.stroke == egui::Stroke::NONE
                    }),
                    "{label} 应为灰 α40 表面、高 32、圆角 10、无边框：{shapes:?}"
                );
            }
        }
    }

    #[test]
    fn semantic_buttons_keep_grey_surface_and_switch_tone_text_and_surface_states() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        for tone in ButtonTone::ALL {
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                let response = semantic_button(ui, "操作", tone, 100.0);
                assert!((response.rect.width() - 100.0).abs() <= 1.0);
                assert!((response.rect.height() - 32.0).abs() <= 0.5);
            });
            output.textures_delta.clear();
            let shapes = collect_rect_shapes(&output);
            assert!(
                shapes.iter().any(|shape| {
                    (shape.rect.width() - 100.0).abs() <= 1.0
                        && (shape.rect.height() - 32.0).abs() <= 0.5
                        && shape.fill == theme.control_surface
                        && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                        && shape.stroke == egui::Stroke::NONE
                }),
                "语义 {tone:?} 仍应使用中性灰底、圆角 10、无边框：{shapes:?}"
            );
            let colors = collect_text_colors(&output);
            assert!(
                colors
                    .iter()
                    .any(|(text, color)| text == "操作" && *color == tone.color(&theme)),
                "语义 {tone:?} 文字色应为 {:?}：{colors:?}",
                tone.color(&theme)
            );
        }
        // hover α60 / pressed α80 实际由控件状态选择。
        let mut button_rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            button_rect = semantic_button(ui, "状态按钮", ButtonTone::Positive, 120.0).rect;
        });
        output.textures_delta.clear();
        let center = button_rect.center();
        let mut output = ctx.run_ui(test_input(vec![egui::Event::PointerMoved(center)]), |ui| {
            let _ = semantic_button(ui, "状态按钮", ButtonTone::Positive, 120.0);
        });
        output.textures_delta.clear();
        assert!(
            collect_rect_shapes(&output).iter().any(|shape| {
                shape.rect == button_rect && shape.fill == theme.control_surface_hover
            }),
            "按钮 hover 表面应为 220 灰 α60：{:?}",
            collect_rect_shapes(&output)
        );
        let mut output = ctx.run_ui(
            test_input(vec![egui::Event::PointerButton {
                pos: center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }]),
            |ui| {
                let _ = semantic_button(ui, "状态按钮", ButtonTone::Positive, 120.0);
            },
        );
        output.textures_delta.clear();
        assert!(
            collect_rect_shapes(&output).iter().any(|shape| {
                shape.rect == button_rect && shape.fill == theme.control_surface_pressed
            }),
            "按钮 pressed 表面应为 220 灰 α80：{:?}",
            collect_rect_shapes(&output)
        );
    }

    /// 共享主按钮（版本管理「添加新 FFmpeg」/「立即保存」等）必须按主题 primary
    /// 三态 token 切换背景（不能固定蓝色覆盖 hover/pressed）。
    #[test]
    fn primary_button_uses_primary_hover_and_pressed_tokens() {
        for mut theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let mut button_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
                button_rect = primary_button(ui, "添加新 FFmpeg").rect;
            });
            output.textures_delta.clear();
            let has_fill = |output: &egui::FullOutput, fill| {
                collect_rect_shapes(output)
                    .iter()
                    .any(|shape| shape.rect == button_rect && shape.fill == fill)
            };
            assert!(
                has_fill(&output, theme.button_primary_bg),
                "主按钮常态应为 primary_bg"
            );
            let center = button_rect.center();
            let mut output =
                ctx.run_ui(test_input(vec![egui::Event::PointerMoved(center)]), |ui| {
                    let _ = primary_button(ui, "添加新 FFmpeg");
                });
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_primary_hover),
                "主按钮 hover 应为 primary_hover"
            );
            let mut output = ctx.run_ui(
                test_input(vec![
                    egui::Event::PointerMoved(center),
                    egui::Event::PointerButton {
                        pos: center,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]),
                |ui| {
                    let _ = primary_button(ui, "添加新 FFmpeg");
                },
            );
            output.textures_delta.clear();
            assert!(
                has_fill(&output, theme.button_primary_pressed),
                "主按钮 pressed 应为 primary_pressed"
            );
        }
    }

    #[test]
    fn path_field_and_multiline_editor_use_3fui_surface_geometry_padding_and_watermark() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let mut path = String::new();
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            let response = path_field(
                ui,
                "path-style",
                &mut path,
                "选择文件路径",
                260.0,
                PathPickMode::File,
                "测试",
            );
            assert!((response.rect.height() - 32.0).abs() <= 0.5);
        });
        let shapes = collect_rect_shapes(&output);
        let texts = collect_text_colors(&output);
        assert!(
            shapes
                .iter()
                .filter(|shape| {
                    (shape.rect.height() - 32.0).abs() <= 0.5
                        && shape.fill == theme.control_surface
                        && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                        && shape.stroke == egui::Stroke::NONE
                })
                .count()
                >= 2,
            "路径输入框与「选择…」按钮都应为灰 α40 / 圆角 10 / 高 32：{shapes:?}"
        );
        assert!(
            texts
                .iter()
                .any(|(text, color)| text == "选择…" && *color == theme.tone_neutral),
            "路径选择按钮应为中性 Silver 文字：{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|(text, color)| text == "选择文件路径" && *color == theme.watermark),
            "路径输入水印应为白 α120：{texts:?}"
        );
        output.textures_delta.clear();

        let mut multi = String::from("第一行\n第二行");
        let mut multi_rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            multi_rect = multiline_field(ui, "multi-style", &mut multi, 3, 360.0, "输入参数").rect;
        });
        let shapes = collect_rect_shapes(&output);
        let rects = collect_text_rects(&output);
        let colors = collect_text_colors(&output);
        output.textures_delta.clear();
        assert!((multi_rect.width() - 360.0).abs() <= 0.5);
        assert!(
            (multi_rect.height() - 96.0).abs() <= 0.5,
            "3 行多行编辑高 32×3=96：{multi_rect:?}"
        );
        assert!(
            shapes.iter().any(|shape| {
                shape.rect == multi_rect
                    && shape.fill == theme.control_surface
                    && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                    && shape.stroke == egui::Stroke::NONE
            }),
            "多行编辑应为灰 α40 底、圆角 10、无边框：{shapes:?}"
        );
        let body = rects
            .iter()
            .find(|(text, _)| text.contains("第一行"))
            .map(|(_, rect)| *rect)
            .expect("多行编辑应绘制正文");
        assert!(
            body.left() - multi_rect.left() >= 9.5 && body.top() - multi_rect.top() >= 9.5,
            "多行编辑四边 padding 应约 10px：text={body:?} rect={multi_rect:?}"
        );
        assert!(
            colors
                .iter()
                .any(|(text, color)| text.contains("第一行") && *color == theme.text),
            "多行正文应为 Silver/主题正文色：{colors:?}"
        );

        let mut empty = String::new();
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            let _ = multiline_field(ui, "multi-hint", &mut empty, 2, 240.0, "输入参数水印");
        });
        let colors = collect_text_colors(&output);
        output.textures_delta.clear();
        assert!(
            colors
                .iter()
                .any(|(text, color)| text == "输入参数水印" && *color == theme.watermark),
            "多行编辑水印应为白 α120：{colors:?}"
        );
    }

    #[test]
    fn list_checkbox_uses_20px_radius3_box_and_checked_olive_with_white_check() {
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let mut checked = true;
        let mut output = ctx.run_ui(test_input(Vec::new()), |ui| {
            let response = list_checkbox(ui, "列表项", &mut checked);
            assert!((response.rect.height() - 32.0).abs() <= 0.5);
        });
        let rects = collect_rect_shapes(&output);
        let box_shape = rects
            .iter()
            .find(|shape| {
                (shape.rect.width() - 20.0).abs() <= 0.25
                    && (shape.rect.height() - 20.0).abs() <= 0.25
                    && shape.fill == theme.checkbox_bg_checked
            })
            .unwrap_or_else(|| panic!("列表复选框应为 20×20 OliveDrab：{rects:?}"));
        assert_eq!(box_shape.corner_radius, egui::CornerRadius::same(3));
        assert_eq!(box_shape.stroke, egui::Stroke::NONE);
        let mut check_lines = 0;
        visit_shapes(&output, &mut |shape| {
            if let egui::Shape::LineSegment { stroke, .. } = shape
                && stroke.color == theme.checkbox_check
            {
                check_lines += 1;
            }
        });
        assert_eq!(check_lines, 2, "列表复选框也应有白色勾号");
        output.textures_delta.clear();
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
        // 无锚点：默认右上角，标题栏下边缘再留 8px 间距（不再紧贴标题栏）。
        let pos = notification_position(None, size, screen);
        assert_eq!(pos.y, 42.0 + 8.0);
        assert!(
            (pos.y - 42.0).abs() >= 8.0 - 0.01,
            "应在标题栏下留出清晰间距"
        );
        assert!((pos.x - (1000.0 - 300.0 - 16.0)).abs() < 0.5);
    }

    /// 用户第 3 项：无锚点通知的顶部相对标题栏下边缘留出 8px；锚定通知几何不变；
    /// 多条向下堆叠保持 8px 间距并在短窗口底部 clamp，不越界。
    #[test]
    fn notification_default_top_gap_and_downward_stack_stay_on_screen() {
        assert_eq!(NOTIFICATION_TITLEBAR_HEIGHT, 42.0);
        assert_eq!(NOTIFICATION_TOP_GAP, 8.0);
        assert_eq!(NOTIFICATION_DEFAULT_TOP, 50.0);
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 100.0), egui::vec2(1000.0, 700.0));
        let size = egui::vec2(300.0, 64.0);
        let top = notification_position(None, size, screen);
        assert!(
            (top.y - (screen.top() + NOTIFICATION_TITLEBAR_HEIGHT + NOTIFICATION_TOP_GAP)).abs()
                < 0.01,
            "无锚点通知应在标题栏(42)下方再留 8px：{top:?}"
        );
        assert!(
            top.y - (screen.top() + NOTIFICATION_TITLEBAR_HEIGHT) >= 8.0 - 0.01,
            "首条通知不得紧贴标题栏下边缘"
        );
        // 有锚点通知仍贴锚点上方 8px，不受默认顶部间距影响。
        let anchor = egui::Rect::from_min_size(egui::pos2(400.0, 360.0), egui::vec2(120.0, 32.0));
        let anchored = notification_position(Some(anchor), size, screen);
        assert!((anchored.y - (anchor.top() - 8.0 - size.y)).abs() < 0.01);

        // 多条无锚点通知在正常窗口内：首条 top=150（含 screen.top=100），卡片间恰好 8px。
        let mut placed = Vec::new();
        let mut y = top.y;
        for index in 0..2 {
            let pos = stack_default_notification(egui::pos2(top.x, y), size, &placed, screen)
                .expect("正常窗口应能放下前两条通知");
            assert!((pos.y - (top.y + index as f32 * (size.y + 8.0))).abs() < 0.01);
            placed.push(egui::Rect::from_min_size(pos, size));
            y = pos.y + size.y + 8.0;
        }
        assert_eq!(placed[1].top() - placed[0].bottom(), 8.0);

        // 短窗口堆叠很多条：放得下的卡片保持在窗口上下 8px 边距内且互不重叠；
        // 放不下的后续卡片返回 None（隐藏），不再叠在同一 max_y 上。
        let short = egui::Rect::from_min_size(egui::pos2(0.0, 40.0), egui::vec2(480.0, 230.0));
        let short_top = notification_position(None, size, short);
        assert!(short_top.y + size.y <= short.bottom() - 8.0 + 0.01);
        let mut placed = Vec::new();
        let mut y = short_top.y;
        let mut visible = 0usize;
        for _ in 0..8 {
            let Some(pos) =
                stack_default_notification(egui::pos2(short_top.x, y), size, &placed, short)
            else {
                break;
            };
            assert!(
                pos.y >= short.top() + 8.0 - 0.01,
                "不得越出窗口顶部：{pos:?}"
            );
            assert!(
                pos.y + size.y <= short.bottom() - 8.0 + 0.01,
                "堆叠不得越出窗口底部：{pos:?}"
            );
            assert!(pos.x >= short.left() + 8.0 && pos.x + size.x <= short.right() - 8.0 + 0.01);
            let rect = egui::Rect::from_min_size(pos, size);
            assert!(
                placed.iter().all(|existing| !existing.intersects(rect)),
                "堆叠卡片不得重叠：{placed:?} + {rect:?}"
            );
            placed.push(rect);
            y = pos.y + size.y + 8.0;
            visible += 1;
        }
        assert!(
            (1..8).contains(&visible),
            "短窗口只应显示能放下的前几张：{visible}"
        );
        assert!(
            stack_default_notification(egui::pos2(short_top.x, y), size, &placed, short).is_none(),
            "无剩余容量时后续通知必须返回 None"
        );
        // 极矮窗口：position 仍夹在可见区（y 不低于顶部 margin，不出现负坐标/越界）。
        let tiny = egui::Rect::from_min_size(egui::pos2(0.0, 30.0), egui::vec2(320.0, 100.0));
        let tiny_size = egui::vec2(300.0, 54.0);
        let tiny_pos = notification_position(None, tiny_size, tiny);
        assert!(tiny_pos.y >= tiny.top() + 8.0 - 0.01);
        assert!(tiny_pos.y + tiny_size.y <= tiny.bottom() - 8.0 + 0.01);
    }

    /// 低容量窗口：只绘制放得下的通知，后续卡片不重叠在同一底位；入场帧同样
    /// 保持 8px 间隔、首卡 50 位置与底部 8px 安全边距。
    #[test]
    fn notification_low_height_stack_hides_overflow_and_keeps_entry_spacing() {
        fn collect_cards(output: &egui::FullOutput) -> Vec<egui::Rect> {
            fn walk(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
                match shape {
                    egui::Shape::Rect(rect)
                        if rect.blur_width == 0.0
                            && (rect.rect.width() - NOTIFICATION_MAX_WIDTH).abs() < 0.5 =>
                    {
                        out.push(rect.rect);
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut cards = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut cards);
            }
            cards
        }

        let (ctx, theme) = notification_test_ctx();
        let sample =
            crate::events::Notification::new(crate::events::NotificationLevel::Info, "低高度通知");
        let card_height = notification_layout(&ctx, &theme, &sample).size.y;
        let screen = egui::Rect::from_min_size(
            egui::pos2(10.0, 20.0),
            egui::vec2(640.0, 50.0 + 2.0 * card_height + 8.0 + 8.0),
        );
        let make_notification = |settled: bool| {
            let mut notification = crate::events::Notification::new(
                crate::events::NotificationLevel::Info,
                "低高度窗口中的通知卡片",
            );
            if settled {
                notification.created_at =
                    std::time::Instant::now() - std::time::Duration::from_secs(1);
            }
            notification.ttl = std::time::Duration::from_secs(60);
            notification.fade = std::time::Duration::from_millis(400);
            notification
        };
        let run = |notifications: &mut VecDeque<crate::events::Notification>| -> Vec<egui::Rect> {
            let mut cards = Vec::new();
            for _ in 0..3 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..egui::RawInput::default()
                    },
                    |ui| {
                        let _ = show_notifications(ui.ctx(), notifications);
                    },
                );
                cards = collect_cards(&output);
                output.textures_delta.clear();
            }
            cards
        };

        // 该高度恰好容纳两张卡片；第 3/4 张必须隐藏而不是叠在同一 max_y。
        let mut notifications: VecDeque<_> = (0..4).map(|_| make_notification(true)).collect();
        let cards = run(&mut notifications);
        assert_eq!(cards.len(), 2, "低容量窗口只应可见 2 张通知：{cards:?}");
        assert!(
            (cards[0].top() - (screen.top() + 50.0)).abs() < 0.5,
            "首卡仍应在标题栏下 50：{cards:?}"
        );
        for pair in cards.windows(2) {
            let gap = pair[1].top() - pair[0].bottom();
            assert!(
                (gap - 8.0).abs() < 0.5,
                "通知卡片间应保持 8px 间距，实际 {gap:.2}：{cards:?}"
            );
            assert!(!pair[0].intersects(pair[1]));
        }
        for card in &cards {
            assert!(card.top() >= screen.top() + NOTIFICATION_TITLEBAR_HEIGHT + 8.0 - 0.5);
            assert!(
                card.bottom() <= screen.bottom() - 8.0 + 0.5,
                "卡片不得越过底部 8px 安全区：{card:?} / {screen:?}"
            );
        }

        // 入场帧（刚创建、slide 值最大）也满足相同边界与 8px 间隔（不会因动画越界/互相盖住）。
        let mut fresh: VecDeque<_> = (0..4).map(|_| make_notification(false)).collect();
        let entry_cards = run(&mut fresh);
        assert_eq!(entry_cards.len(), 2, "入场帧可见卡数同样受容量限制");
        for pair in entry_cards.windows(2) {
            let gap = pair[1].top() - pair[0].bottom();
            assert!(
                gap >= 8.0 - 0.5,
                "入场帧卡片也不得重叠/少于 8px 间隔：{entry_cards:?}"
            );
        }
        for card in &entry_cards {
            assert!(
                card.top() >= screen.top() + NOTIFICATION_TITLEBAR_HEIGHT + 8.0 - 0.5,
                "入场帧不得进入标题栏+8 间距以内：{card:?}"
            );
            assert!(
                card.bottom() <= screen.bottom() - 8.0 + 0.5,
                "入场帧不得超底缘安全区：{card:?} / {screen:?}"
            );
        }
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
        let guide = crate::events::ErrorGuide::queue_task_failed(Some("1"), "示例处理建议");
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
        assert!(texts.iter().any(|text| text == "编码失败（退出码 1）"));
        assert!(
            texts.iter().any(|text| text.contains("示例处理建议")),
            "失败弹窗应展示处理建议：{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("双击队列中失败的任务，或右键打开任务日志")),
            "失败弹窗应说明去哪看完整日志：{texts:?}"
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

    /// 通用 dyn_table：点击每一列 Label 的真实文字中心必须选中行（Label inert，不截击）；
    /// 最后有效列右缘贴可用内容右边界，无额外空白尾部。
    #[test]
    fn dyn_table_label_centers_select_rows_and_last_column_fills_width() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let columns = [
            TableColumn::fixed("名称", 180.0),
            TableColumn::fixed("状态", 120.0),
            TableColumn::fixed("进度", 100.0),
        ];
        type LabelProbe = (usize, usize, egui::Rect, egui::Rect);
        let labels: Rc<RefCell<Vec<LabelProbe>>> = Rc::new(RefCell::new(Vec::new()));
        let table_top = Rc::new(Cell::new(0.0_f32));
        let render = |events: Vec<egui::Event>| -> TableOutcome {
            let mut outcome = TableOutcome::default();
            let labels = Rc::clone(&labels);
            let table_top_ref = Rc::clone(&table_top);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_max_width(500.0);
                table_top_ref.set(ui.cursor().min.y);
                labels.borrow_mut().clear();
                let labels_ref = Rc::clone(&labels);
                outcome = dyn_table(
                    ui,
                    "dyn-table-label-and-fill-test",
                    &columns,
                    2,
                    30.0,
                    None,
                    move |index, row| {
                        for col in 0..3 {
                            row.col(|ui| {
                                let cell_rect = ui.max_rect();
                                let response =
                                    ui.add(egui::Label::new(format!("行{index}列{col}")));
                                labels_ref.borrow_mut().push((
                                    index,
                                    col,
                                    cell_rect,
                                    response.rect,
                                ));
                            });
                        }
                    },
                );
            });
            output.textures_delta.clear();
            outcome
        };
        for _ in 0..3 {
            let _ = render(Vec::new());
        }
        let label_snapshot = labels.borrow().clone();
        assert_eq!(label_snapshot.len(), 6);
        let mut current_cells: Vec<egui::Rect> = label_snapshot
            .iter()
            .filter(|(row, _, _, _)| *row == 0)
            .map(|(_, _, cell_rect, _)| *cell_rect)
            .collect();
        current_cells.sort_by(|a, b| a.left().total_cmp(&b.left()));
        let content_right = 500.0 - reserve;
        assert!(
            (current_cells[2].right() - content_right).abs() <= 0.5,
            "最后有效列右缘 {:.2} 应贴实际内容右边界 {content_right:.2}（ui 宽 500 扣滚动条预留 {reserve:.2}，cells={current_cells:?}）",
            current_cells[2].right()
        );
        for col in 0..3 {
            let (_, _, _, rect) = label_snapshot
                .iter()
                .find(|(row, column, _, _)| *row == 1 && *column == col)
                .copied()
                .unwrap_or_else(|| panic!("缺少第 1 行第 {col} 列 Label 探针"));
            let pos = rect.center();
            let _ = render(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            let outcome = render(vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            assert_eq!(
                outcome.clicked,
                Some(1),
                "点击第 {col} 列 Label 文字中心 {pos:?} 应选中第 1 行"
            );
            let _ = render(vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))]);
        }
    }

    /// 通用 dyn_table：只有表头分隔线（内部 N-1 条）可拖，起拖后离开表头仍按总位移生效；
    /// 表体拖动不改变列宽；相邻列一增一减、总宽恒等于内容宽。
    #[test]
    fn dyn_table_header_drag_resizes_only_from_header_and_keeps_total_width() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let content_width = 500.0 - reserve;
        let columns = [
            TableColumn::fixed("名称", 180.0),
            TableColumn::fixed("状态", 120.0),
            TableColumn::fixed("进度", 100.0),
        ];
        let cells: Rc<RefCell<Vec<egui::Rect>>> = Rc::new(RefCell::new(Vec::new()));
        let table_top = Rc::new(Cell::new(0.0_f32));
        let render = |events: Vec<egui::Event>| -> TableOutcome {
            let mut outcome = TableOutcome::default();
            let cells = Rc::clone(&cells);
            let table_top_ref = Rc::clone(&table_top);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_max_width(500.0);
                table_top_ref.set(ui.cursor().min.y);
                cells.borrow_mut().clear();
                let cells_ref = Rc::clone(&cells);
                outcome = dyn_table(
                    ui,
                    "dyn-table-header-drag-test",
                    &columns,
                    2,
                    30.0,
                    None,
                    move |index, row| {
                        for col in 0..3 {
                            row.col(|ui| {
                                cells_ref.borrow_mut().push(ui.max_rect());
                                ui.add(
                                    egui::Label::new(format!("行{index}列{col}")).selectable(false),
                                );
                            });
                        }
                    },
                );
            });
            output.textures_delta.clear();
            outcome
        };
        let press = |pos: egui::Pos2| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        let release = |pos: egui::Pos2| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        for _ in 0..3 {
            let _ = render(Vec::new());
        }
        let baseline: Vec<f32> = cells.borrow().iter().take(3).map(|r| r.width()).collect();
        let boundary_x = cells.borrow()[0].right() + 4.0;
        let top = table_top.get();
        let header_y = top + theme.table_header_height * 0.5;
        let body_y = cells.borrow()[0].center().y;
        let total_before: f32 = baseline.iter().sum::<f32>() + 2.0 * 8.0;
        assert!(
            (total_before - content_width).abs() <= 0.5,
            "初始总宽应=实际内容宽 {content_width:.2}（扣滚动条预留 {reserve:.2}）：{baseline:?}"
        );

        // 1) 表体同一 x：横向拖动 40px，不改变任何列宽。
        let body_start = egui::pos2(boundary_x, body_y);
        let body_end = egui::pos2(boundary_x + 40.0, body_y);
        let _ = render(vec![
            egui::Event::PointerMoved(body_start),
            press(body_start),
        ]);
        let _ = render(vec![egui::Event::PointerMoved(body_end)]);
        let _ = render(Vec::new());
        let after_body: Vec<f32> = cells.borrow().iter().take(3).map(|r| r.width()).collect();
        for (index, (before, after)) in baseline.iter().zip(after_body.iter()).enumerate() {
            assert!(
                (before - after).abs() <= 0.5,
                "表体拖动不得改变第 {index} 列宽：{baseline:?} -> {after_body:?}"
            );
        }
        let _ = render(vec![release(body_end)]);
        let _ = render(Vec::new());

        // 2) 表头起拖，随后移到表体高度并继续 +40px：仍生效，只调整相邻两列。
        let header_start = egui::pos2(boundary_x, header_y);
        let target = egui::pos2(boundary_x + 40.0, body_y + 10.0);
        let _ = render(vec![
            egui::Event::PointerMoved(header_start),
            press(header_start),
        ]);
        let _ = render(vec![egui::Event::PointerMoved(target)]);
        let _ = render(Vec::new());
        let during: Vec<f32> = cells.borrow().iter().take(3).map(|r| r.width()).collect();
        assert!(
            (during[0] - (baseline[0] + 40.0)).abs() <= 1.0,
            "表头拖动 40px 后首列应 {:.2}，实际 {:.2}",
            baseline[0] + 40.0,
            during[0]
        );
        assert!(
            (during[1] - (baseline[1] - 40.0)).abs() <= 1.0,
            "相邻第二列应吸收 -40px：期望 {:.2}，实际 {:.2}",
            baseline[1] - 40.0,
            during[1]
        );
        assert!(
            (during[2] - baseline[2]).abs() <= 0.5,
            "第三列不应变化：{during:?}"
        );
        let total_during: f32 = during.iter().sum::<f32>() + 2.0 * 8.0;
        assert!(
            (total_during - content_width).abs() <= 0.5,
            "拖动中总宽必须恒等于实际内容宽 {content_width:.2}，实际 {total_during:.2}"
        );
        assert!(
            (cells.borrow()[2].right() - content_width).abs() <= 0.5,
            "拖动中最后有效列仍应贴实际内容右边界 {content_width:.2}：cells={:?}",
            *cells.borrow()
        );
        let _ = render(vec![release(target)]);
        let _ = render(Vec::new());
        let final_widths: Vec<f32> = cells.borrow().iter().take(3).map(|r| r.width()).collect();
        for (index, (during, final_width)) in during.iter().zip(final_widths.iter()).enumerate() {
            assert!(
                (during - final_width).abs() <= 0.5,
                "释放后第 {index} 列宽应保持拖动结果：{during:?} -> {final_widths:?}"
            );
        }
    }

    /// 用户第 1 项：通用 `dyn_table` 表头拖动仅在释放时落盘；重启（新 Context）恢复；
    /// 不同 `id_salt` 的表键隔离不串值，写入不覆盖窗口/队列/已有布局键；列数随各表定义。
    #[test]
    fn dyn_table_header_drag_persists_widths_per_table_and_restores_on_restart() {
        use std::cell::RefCell;
        use std::rc::Rc;

        fn render_table_cells(
            ctx: &egui::Context,
            salt: &'static str,
            columns: &[TableColumn],
            events: Vec<egui::Event>,
        ) -> Vec<egui::Rect> {
            let cells: Rc<RefCell<Vec<egui::Rect>>> = Rc::new(RefCell::new(Vec::new()));
            let cells_ref = Rc::clone(&cells);
            let column_count = columns.len();
            let mut output = ctx.run_ui(test_input(events), |ui| {
                ui.set_max_width(520.0);
                cells.borrow_mut().clear();
                let cells_for_table = Rc::clone(&cells_ref);
                let _ = dyn_table(ui, salt, columns, 1, 30.0, None, move |_, row| {
                    for _ in 0..column_count {
                        row.col(|ui| {
                            cells_for_table.borrow_mut().push(ui.max_rect());
                            ui.add(egui::Label::new("单元格").selectable(false));
                        });
                    }
                });
            });
            output.textures_delta.clear();
            cells.borrow().clone()
        }
        let widths =
            |cells: &[egui::Rect]| -> Vec<f32> { cells.iter().map(egui::Rect::width).collect() };
        let parse_widths = |value: &serde_json::Value| -> Vec<f32> {
            value
                .as_array()
                .expect("列宽应为 JSON 数组")
                .iter()
                .map(|value| value.as_f64().expect("列宽应为数值") as f32)
                .collect()
        };

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-dyn-table-widths-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        crate::ui_layout::save_window(&root, (1200.0, 700.0), Some((20.0, 30.0)))
            .expect("写窗口几何");
        let queue = serde_json::json!([80.0, 90.0, 100.0, 110.0, 120.0, 130.0, 140.0, 150.0]);
        crate::ui_layout::save_raw(&root, "queue_column_widths", queue.clone()).expect("写队列键");
        crate::ui_layout::save_raw(
            &root,
            "table_column_widths:existing",
            serde_json::json!({"keep": true}),
        )
        .expect("写已有布局键");

        let theme = Theme::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        crate::table_layout::set_persisted_table_root(&ctx, Some(&root));
        let spacing_x = ctx.style_of(egui::Theme::Dark).spacing.item_spacing.x;
        let header_height = theme.table_header_height;
        let columns = [
            TableColumn::fixed("名称", 180.0),
            TableColumn::fixed("状态", 120.0),
            TableColumn::remainder("进度"),
        ];
        let salt_a = "dyn-persist-table-a";
        let salt_b = "dyn-persist-table-b";
        let key_a = crate::table_layout::table_widths_layout_key(&format!("{salt_a:?}"));
        let key_b = crate::table_layout::table_widths_layout_key(&format!("{salt_b:?}"));
        let press = |pos: egui::Pos2| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        let release = |pos: egui::Pos2| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };

        let mut cells_a = Vec::new();
        for _ in 0..3 {
            cells_a = render_table_cells(&ctx, salt_a, &columns, Vec::new());
        }
        let baseline_a = widths(&cells_a);
        assert_eq!(baseline_a.len(), 3, "通用表列数由调用方定义，不是 8 列定长");
        let boundary_a = cells_a[0].right() + spacing_x * 0.5;
        let header_y = cells_a[0].top() - header_height * 0.5;
        let start = egui::pos2(boundary_a, header_y);
        let target = egui::pos2(boundary_a + 48.0, header_y);
        let _ = render_table_cells(
            &ctx,
            salt_a,
            &columns,
            vec![egui::Event::PointerMoved(start), press(start)],
        );
        let _ = render_table_cells(
            &ctx,
            salt_a,
            &columns,
            vec![egui::Event::PointerMoved(target)],
        );
        let during_cells = render_table_cells(&ctx, salt_a, &columns, Vec::new());
        let during = widths(&during_cells);
        assert!(
            (during[0] - (baseline_a[0] + 48.0)).abs() <= 1.0
                && (during[1] - (baseline_a[1] - 48.0)).abs() <= 1.0
                && (during[2] - baseline_a[2]).abs() <= 0.5,
            "拖动中应只调整相邻两列：before={baseline_a:?} during={during:?}"
        );
        assert!(
            crate::ui_layout::load_raw(&root)
                .is_some_and(|map| !map.contains_key(&key_a) && !map.contains_key(&key_b)),
            "指针未释放时不得写入任何表列宽键"
        );
        let _ = render_table_cells(&ctx, salt_a, &columns, vec![release(target)]);
        let after_cells = render_table_cells(&ctx, salt_a, &columns, Vec::new());
        let saved_a = widths(&after_cells);
        let map_after_a = crate::ui_layout::load_raw(&root).expect("布局文件应可读");
        assert!(map_after_a.contains_key("window_w"), "窗口几何须保留");
        assert_eq!(map_after_a.get("queue_column_widths"), Some(&queue));
        assert_eq!(
            map_after_a.get("table_column_widths:existing"),
            Some(&serde_json::json!({"keep": true}))
        );
        let stored_a = map_after_a
            .get(&key_a)
            .map(parse_widths)
            .expect("释放后应写入表 A 的独立键");
        assert_eq!(stored_a.len(), 3);
        for (index, (stored, actual)) in stored_a.iter().zip(saved_a.iter()).enumerate() {
            assert!(
                (stored - actual).abs() <= 0.5,
                "表 A 第 {index} 列落盘宽 {stored:.2} 应等于拖动后实际宽 {actual:.2}"
            );
        }
        assert!(
            !map_after_a.contains_key(&key_b),
            "拖表 A 不应创建/污染表 B 的键"
        );

        // 同一 Context 中渲染表 B：默认布局不受表 A 保存值影响。
        let mut cells_b = Vec::new();
        for _ in 0..3 {
            cells_b = render_table_cells(&ctx, salt_b, &columns, Vec::new());
        }
        let baseline_b = widths(&cells_b);
        for (index, (a, b)) in baseline_a.iter().zip(baseline_b.iter()).enumerate() {
            assert!(
                (a - b).abs() <= 1.0,
                "表 B 第 {index} 列不应套用表 A 的拖动宽：A={baseline_a:?} B={baseline_b:?}"
            );
        }
        // 拖表 B 的第二条内部分隔线（第 2/3 列），验证两表各自键独立更新。
        let boundary_b = cells_b[1].right() + spacing_x * 0.5;
        let start_b = egui::pos2(boundary_b, header_y);
        let target_b = egui::pos2(boundary_b - 30.0, header_y);
        let _ = render_table_cells(
            &ctx,
            salt_b,
            &columns,
            vec![egui::Event::PointerMoved(start_b), press(start_b)],
        );
        let _ = render_table_cells(
            &ctx,
            salt_b,
            &columns,
            vec![egui::Event::PointerMoved(target_b)],
        );
        let _ = render_table_cells(&ctx, salt_b, &columns, vec![release(target_b)]);
        let final_b_cells = render_table_cells(&ctx, salt_b, &columns, Vec::new());
        let saved_b = widths(&final_b_cells);
        let map_after_b = crate::ui_layout::load_raw(&root).expect("布局文件应可读");
        let stored_a_after_b = map_after_b
            .get(&key_a)
            .map(parse_widths)
            .expect("表 A 键应保留");
        assert_eq!(stored_a_after_b, stored_a, "拖表 B 不得改写表 A 的列宽");
        let stored_b = map_after_b
            .get(&key_b)
            .map(parse_widths)
            .expect("表 B 应写入自己的键");
        assert_eq!(stored_b.len(), 3);
        for (index, (stored, actual)) in stored_b.iter().zip(saved_b.iter()).enumerate() {
            assert!(
                (stored - actual).abs() <= 0.5,
                "表 B 第 {index} 列落盘宽 {stored:.2} 应等于实际宽 {actual:.2}"
            );
        }

        // 「重启」：全新 Context（内存态全空）+ 同一数据目录 → 各表从各自键恢复。
        let restarted = egui::Context::default();
        theme.apply(&restarted, 1.0);
        crate::table_layout::set_persisted_table_root(&restarted, Some(&root));
        let mut restored_a_cells = Vec::new();
        let mut restored_b_cells = Vec::new();
        for _ in 0..3 {
            restored_a_cells = render_table_cells(&restarted, salt_a, &columns, Vec::new());
            restored_b_cells = render_table_cells(&restarted, salt_b, &columns, Vec::new());
        }
        let restored_a = widths(&restored_a_cells);
        let restored_b = widths(&restored_b_cells);
        for (index, (restored, expected)) in restored_a.iter().zip(saved_a.iter()).enumerate() {
            assert!(
                (restored - expected).abs() <= 1.5,
                "重启后表 A 第 {index} 列 {restored:.2} 应恢复为 {expected:.2}（restored={restored_a:?}）"
            );
        }
        for (index, (restored, expected)) in restored_b.iter().zip(saved_b.iter()).enumerate() {
            assert!(
                (restored - expected).abs() <= 1.5,
                "重启后表 B 第 {index} 列 {restored:.2} 应恢复为 {expected:.2}（restored={restored_b:?}）"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 长列表真实溢出（出现纵向滚动条）时，通用 dyn_table 的最后有效列右缘
    /// 必须止于 ScrollArea 的 inner_rect（滚动条槽起点），点击最后一列右缘仍选中该行。
    #[test]
    fn dyn_table_long_list_scrollbar_does_not_overlap_last_column_and_click_works() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let content_right = 500.0 - reserve;
        let columns = [
            TableColumn::fixed("名称", 180.0),
            TableColumn::fixed("状态", 120.0),
            TableColumn::fixed("进度", 100.0),
        ];
        type CellProbe = (usize, usize, egui::Rect);
        let cells: Rc<RefCell<Vec<CellProbe>>> = Rc::new(RefCell::new(Vec::new()));
        let render = |events: Vec<egui::Event>| -> (TableOutcome, dyn_table_probe::Geometry) {
            let mut outcome = TableOutcome::default();
            let cells = Rc::clone(&cells);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 360.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_max_width(500.0);
                cells.borrow_mut().clear();
                let cells_ref = Rc::clone(&cells);
                outcome = dyn_table(
                    ui,
                    "dyn-table-long-list-scrollbar-test",
                    &columns,
                    40,
                    30.0,
                    None,
                    move |index, row| {
                        for col in 0..3 {
                            row.col(|ui| {
                                cells_ref.borrow_mut().push((index, col, ui.max_rect()));
                                ui.add(
                                    egui::Label::new(format!("长行{index}列{col}"))
                                        .selectable(false),
                                );
                            });
                        }
                    },
                );
            });
            let geometry = dyn_table_probe::take();
            output.textures_delta.clear();
            (outcome, geometry)
        };
        for _ in 0..30 {
            let _ = render(Vec::new());
        }
        let (_, geometry) = render(Vec::new());
        let inner = geometry
            .body_inner_rect
            .expect("应记录表体 ScrollAreaOutput.inner_rect");
        let content_size = geometry.content_size.expect("应记录表体 content_size");
        assert!(
            content_size.y > inner.height() + 1.0,
            "40 行长列表应真实纵向溢出（content_size={content_size:?}, inner={inner:?}）"
        );
        assert!(
            inner.right() <= content_right + 0.5,
            "表体内容右缘 {:.2} 不得超过扣除滚动条预留后的内容右边界 {content_right:.2}（reserve={reserve:.2}）",
            inner.right()
        );
        let snapshot = cells.borrow().clone();
        let last_cell = snapshot
            .iter()
            .find(|(row, col, _)| *row == 1 && *col == 2)
            .map(|(_, _, rect)| *rect)
            .expect("长列表首屏应包含第 1 行最后一列");
        assert!(
            last_cell.right() <= inner.right() + 0.5,
            "长列表有滚动条时最后一列右缘 {:.2} 不得越过表体 inner_rect 右缘 {:.2} 覆盖滚动条（reserve={reserve:.2}）",
            last_cell.right(),
            inner.right()
        );
        assert!(
            last_cell.right() <= content_right + 0.5,
            "最后一列右缘 {:.2} 应止于实际内容右边界 {content_right:.2}",
            last_cell.right()
        );
        let pos = egui::pos2(last_cell.right() - 2.0, last_cell.center().y);
        let _ = render(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        let (outcome, _) = render(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(
            outcome.clicked,
            Some(1),
            "长列表出现滚动条时点击最后一列右缘 {pos:?} 应仍选中第 1 行"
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
        assert!(
            first_open
                .last()
                .is_some_and(|opacity| (*opacity - 1.0).abs() < 1e-4)
        );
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
        use super::{ListNavAction, list_nav_target};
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

    /// 统计一帧中的焦点环类矩形：2px+ 描边（全局/滑块/自定义焦点环）。
    fn count_focus_outline_shapes(output: &egui::FullOutput) -> usize {
        let mut count = 0;
        visit_shapes(output, &mut |shape| {
            if let egui::Shape::Rect(rect) = shape
                && rect.stroke.width >= 1.5
            {
                count += 1;
            }
        });
        count
    }

    /// 用户要求：不再绘制任何焦点环/焦点描边；鼠标点击与键盘导航的表情高亮不受影响，
    /// 键盘 Tab/方向键/Space 等焦点语义仍保留（深/浅主题）。
    #[test]
    fn focus_never_paints_rings_but_keeps_keyboard_focus_semantics() {
        let click_events = |pos: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        for theme in [Theme::dark(), Theme::light()] {
            use std::cell::RefCell;
            use std::rc::Rc;

            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut checked = false;
            let mut value = 2.0_f64;
            let rects = Rc::new(RefCell::new((
                egui::Rect::NOTHING,
                egui::Rect::NOTHING,
                egui::Rect::NOTHING,
            )));
            let mut outline_counts = Vec::new();
            let mut focused_flags = Vec::new();
            let run = |events: Vec<egui::Event>,
                       checked: &mut bool,
                       value: &mut f64,
                       outline_counts: &mut Vec<usize>,
                       focused_flags: &mut Vec<bool>| {
                let mut output = ctx.run_ui(test_input(events), |ui| {
                    let button = secondary_button(ui, "鼠标按钮");
                    let checkbox = param_checkbox(ui, "鼠标复选框", checked);
                    let slider = param_slider(
                        ui,
                        "mouse-focus-slider",
                        value,
                        0.0..=10.0,
                        ParamSliderOptions::horizontal(SliderTone::MediumPurple, 140.0),
                    );
                    *rects.borrow_mut() = (button.rect, checkbox.rect, slider.rect);
                    focused_flags.push(checkbox.has_focus());
                    focused_flags.push(slider.has_focus());
                });
                outline_counts.push(count_focus_outline_shapes(&output));
                output.textures_delta.clear();
            };
            run(
                Vec::new(),
                &mut checked,
                &mut value,
                &mut outline_counts,
                &mut focused_flags,
            );

            // 1) 点击复选框：切换值并持有焦点，不出现任何焦点轮廓。
            let (_, checkbox_rect, _) = *rects.borrow();
            focused_flags.clear();
            outline_counts.clear();
            run(
                click_events(checkbox_rect.center()),
                &mut checked,
                &mut value,
                &mut outline_counts,
                &mut focused_flags,
            );
            assert!(checked, "点击复选框应切换值");
            assert!(
                focused_flags.first().copied().unwrap_or(false),
                "点击后复选框仍持有焦点（方向键/Space 可继续操作）"
            );
            assert_eq!(outline_counts[0], 0, "点击复选框不得绘制焦点环/描边");

            // 2) 点击滑块：request_focus 仍发生，数值更新且无焦点环。
            let (_, _, slider_rect) = *rects.borrow();
            focused_flags.clear();
            outline_counts.clear();
            let slider_press = egui::pos2(
                slider_rect.left() + slider_rect.width() * 0.7,
                slider_rect.center().y,
            );
            run(
                click_events(slider_press),
                &mut checked,
                &mut value,
                &mut outline_counts,
                &mut focused_flags,
            );
            assert!(value > 2.0, "点击滑块应更新数值，实际 {value}");
            assert!(
                focused_flags.get(1).copied().unwrap_or(false),
                "点击滑块仍应持有焦点以支持方向键"
            );
            assert_eq!(outline_counts[0], 0, "点击滑块不得绘制焦点环/描边");

            // 3) 方向键仍能调整滑块；键盘模态下同样不画焦点环。
            let before_key = value;
            outline_counts.clear();
            run(
                vec![key_event(egui::Key::ArrowLeft, egui::Modifiers::NONE)],
                &mut checked,
                &mut value,
                &mut outline_counts,
                &mut focused_flags,
            );
            run(
                Vec::new(),
                &mut checked,
                &mut value,
                &mut outline_counts,
                &mut focused_flags,
            );
            assert!(value < before_key, "方向键应仍能调整滑块数值");
            assert!(
                outline_counts.iter().all(|&count| count == 0),
                "键盘方向键操作不得绘制焦点环/描边，计数={outline_counts:?}"
            );

            // 4) Tab 焦点导航仍移动键盘焦点；任何控件都不出现焦点环。
            run(
                vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
                &mut checked,
                &mut value,
                &mut outline_counts,
                &mut focused_flags,
            );
            run(
                Vec::new(),
                &mut checked,
                &mut value,
                &mut outline_counts,
                &mut focused_flags,
            );
            assert!(
                ctx.memory(|memory| memory.focused().is_some()),
                "Tab 仍应移动键盘焦点"
            );
            assert!(
                outline_counts.iter().all(|&count| count == 0),
                "Tab 焦点导航不得绘制焦点环/描边，计数={outline_counts:?}"
            );
        }
    }

    /// 文本输入框：点击/输入/方向键/Tab/Shift+Tab 均不得绘制焦点环或 `focus_border` 描边；
    /// 输入光标、文本编辑与焦点语义保留（深/浅主题）。
    #[test]
    fn text_editing_and_tab_focus_keep_semantics_without_focus_ring() {
        let click_events = |pos: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut buffer = String::new();
            let field_rect = std::cell::Cell::new(egui::Rect::NOTHING);
            let run = |events: Vec<egui::Event>, buffer: &mut String| -> (usize, bool, bool) {
                let mut text_edit_focused = false;
                let mut output = ctx.run_ui(test_input(events), |ui| {
                    let field = text_field(ui, "focus-text-edit", buffer, "水印", 220.0);
                    field_rect.set(field.rect);
                    let _ = secondary_button(ui, "下一个");
                    text_edit_focused = ui.ctx().text_edit_focused();
                });
                let outlines = count_focus_outline_shapes(&output);
                let field_has_stroke = collect_rect_shapes(&output).iter().any(|shape| {
                    (shape.rect.width() - 220.0).abs() <= 0.5
                        && (shape.rect.height() - 32.0).abs() <= 0.5
                        && shape.stroke != egui::Stroke::NONE
                });
                output.textures_delta.clear();
                (outlines, text_edit_focused, field_has_stroke)
            };

            // 布局稳定。
            let _ = run(Vec::new(), &mut buffer);
            let field_center = field_rect.get().center();

            // 1) 点击输入框：聚焦但无焦点描边/环。
            let _ = run(click_events(field_center), &mut buffer);
            let (outlines, editing, field_stroke) = run(Vec::new(), &mut buffer);
            assert!(editing, "点击后应聚焦文本输入框");
            assert_eq!(outlines, 0, "点击输入框不得绘制焦点环/描边");
            assert!(!field_stroke, "点击输入框不得绘制 1px focus_border 描边");

            // 2) 输入空格 + 文本（如 “E2E Local Font”）：仍可编辑，无焦点环/描边。
            let _ = run(
                vec![
                    key_event(egui::Key::Space, egui::Modifiers::NONE),
                    egui::Event::Text(" ".to_owned()),
                ],
                &mut buffer,
            );
            let (outlines, editing, field_stroke) = run(Vec::new(), &mut buffer);
            assert_eq!(buffer, " ", "空格应写入输入框");
            assert!(editing, "输入空格后输入框仍应持有焦点");
            assert_eq!(outlines, 0, "输入空格后不得绘制焦点环/描边");
            assert!(!field_stroke, "输入空格后不得绘制 focus_border 描边");

            // 3) 方向键、普通字符、Ctrl+A：编辑输入不绘制焦点环/描边。
            for events in [
                vec![key_event(egui::Key::ArrowLeft, egui::Modifiers::NONE)],
                vec![
                    key_event(egui::Key::A, egui::Modifiers::NONE),
                    egui::Event::Text("a".to_owned()),
                ],
                vec![key_event(egui::Key::A, egui::Modifiers::CTRL)],
            ] {
                let _ = run(events, &mut buffer);
                let (outlines, editing, field_stroke) = run(Vec::new(), &mut buffer);
                assert!(editing, "编辑键后输入框仍应持有焦点");
                assert_eq!(outlines, 0, "文本编辑按键不得绘制焦点环/描边");
                assert!(!field_stroke, "编辑键不得绘制 focus_border 描边");
            }
            assert!(buffer.contains('a'), "普通字符应写入输入框: {buffer:?}");

            // 4) Tab 离开输入框：仍移动焦点，但不绘制焦点环/描边。
            let _ = run(
                vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
                &mut buffer,
            );
            let (outlines, editing, field_stroke) = run(Vec::new(), &mut buffer);
            assert!(!editing, "Tab 后焦点应离开文本输入框");
            assert!(
                ctx.memory(|memory| memory.focused().is_some()),
                "Tab 仍应把焦点移到下一控件"
            );
            assert_eq!(outlines, 0, "Tab 离开输入框不得绘制焦点环/描边");
            assert!(!field_stroke, "Tab 离开输入框后仍无 focus_border 描边");

            // 5) Shift+Tab 回到输入框：焦点语义保留，仍无焦点环/描边。
            let _ = run(
                vec![key_event(egui::Key::Tab, egui::Modifiers::SHIFT)],
                &mut buffer,
            );
            let (outlines, editing, field_stroke) = run(Vec::new(), &mut buffer);
            assert!(editing, "Shift+Tab 应重新聚焦文本输入框");
            assert_eq!(outlines, 0, "键盘聚焦输入框不得绘制焦点环/描边");
            assert!(!field_stroke, "键盘聚焦输入框不得绘制 focus_border 描边");
        }
    }

    /// 通用表格行：鼠标点击与键盘方向键导航均不绘制焦点环，但行焦点/移动语义保留。
    #[test]
    fn dyn_table_click_and_keyboard_navigation_keep_semantics_without_focus_ring() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let columns = [
            TableColumn::fixed("列一", 160.0),
            TableColumn::remainder("列二"),
        ];
        let rows: Rc<RefCell<Vec<egui::Rect>>> = Rc::new(RefCell::new(Vec::new()));
        let run = |events: Vec<egui::Event>| -> (usize, Option<usize>, Option<usize>) {
            let mut outcome = TableOutcome::default();
            let rows_ref = Rc::clone(&rows);
            rows.borrow_mut().clear();
            let mut output = ctx.run_ui(test_input(events), |ui| {
                ui.set_max_width(480.0);
                let rows_for_table = Rc::clone(&rows_ref);
                outcome = dyn_table(
                    ui,
                    "dyn-focus-ring-table",
                    &columns,
                    4,
                    30.0,
                    Some(1),
                    move |index, row| {
                        for col in 0..2 {
                            row.col(|ui| {
                                ui.add(
                                    egui::Label::new(format!("行{index}列{col}")).selectable(false),
                                );
                            });
                        }
                        rows_for_table.borrow_mut().push(row.response().rect);
                    },
                );
            });
            let outlines = count_focus_outline_shapes(&output);
            output.textures_delta.clear();
            (outlines, outcome.clicked, outcome.keyboard_move)
        };
        // 布局稳定（首帧 sizing pass）。
        let _ = run(Vec::new());
        let _ = run(Vec::new());
        let row_rect = rows.borrow()[1];
        let pos = row_rect.center();
        let (outlines, clicked, _) = run(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        assert_eq!(outlines, 0, "点击表格行不得绘制焦点环/描边");
        assert_eq!(clicked, Some(1));
        assert!(
            ctx.memory(|memory| memory.focused().is_some()),
            "点击后行仍持有焦点（方向键可继续导航）"
        );
        let (outlines, _, moved) =
            run(vec![key_event(egui::Key::ArrowDown, egui::Modifiers::NONE)]);
        assert_eq!(outlines, 0, "键盘导航不得绘制焦点环/描边");
        assert_eq!(moved, Some(2), "方向键应继续在行间移动");
        let _ = run(Vec::new());
        let (outlines, _, _) = run(Vec::new());
        assert_eq!(outlines, 0, "键盘导航稳定帧不得绘制焦点环/描边");
    }

    /// 帧末不再为聚焦控件绘制任何焦点环/焦点描边；请求焦点的控件仍持有焦点。
    #[test]
    fn focused_widget_has_no_focus_ring_shapes() {
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            let mut style_theme = theme;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut button_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(
                keyboard_test_input(vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)]),
                |ui| {
                    let response = super::secondary_button(ui, "焦点按钮");
                    response.request_focus();
                    button_rect = response.rect;
                    assert!(response.has_focus());
                },
            );
            assert_eq!(
                count_focus_outline_shapes(&output),
                0,
                "聚焦控件不得绘制任何焦点环/焦点描边（主题 {}，控件 {button_rect:?}）",
                if theme.is_light() { "light" } else { "dark" }
            );
            output.textures_delta.clear();
        }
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

    /// 收集一帧中所有文本形状的文本 + 实际矩形（输入框内边距断言用）。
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
        let mut rects = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut rects);
        }
        rects
    }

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

    /// 复选框「方框 → 文字」按 3FUI 为 10px；开关「文字 → 轨道」沿用表单间距 token 8px。
    #[test]
    fn checkbox_and_switch_text_gaps_match_3fui_tokens() {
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
            let expected_gap = if kind == "checkbox" {
                CHECKBOX_TEXT_GAP
            } else {
                FORM_LABEL_GAP
            };
            assert!(
                (record.gap() - expected_gap).abs() <= GAP_TOLERANCE,
                "{kind}「{}」文字与控件间距应为 {}，实测 {}",
                record.label,
                expected_gap,
                record.gap()
            );
        }
        assert_eq!(CHECKBOX_TEXT_GAP, 10.0);
    }

    /// 可编辑下拉框的空值水印与非空输入文字，距文本框外边界都至少 FORM_TEXT_INSET；
    /// 深/浅主题使用同一几何。
    #[test]
    fn editable_combo_hint_and_value_keep_form_text_inset_in_both_themes() {
        for theme in [Theme::dark(), Theme::light()] {
            let theme_name = if theme.is_light() { "light" } else { "dark" };
            for (case, initial, expected) in [
                ("hint", String::new(), "输入提示"),
                ("value", "preset-value".to_owned(), "preset-value"),
            ] {
                let ctx = egui::Context::default();
                theme.apply(&ctx, 1.0);
                let mut buffer = initial;
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 240.0),
                    )),
                    ..egui::RawInput::default()
                };
                let _probe = crate::layout_probe::enable();
                let mut output = ctx.run_ui(input, |ui| {
                    let _ = editable_combo(
                        ui,
                        ("inset-probe", case),
                        &mut buffer,
                        &[],
                        220.0,
                        "输入提示",
                    );
                });
                output.textures_delta.clear();
                let records = crate::layout_probe::take();
                let control = records
                    .iter()
                    .find(|record| record.kind == crate::layout_probe::KIND_EDITABLE_COMBO)
                    .unwrap_or_else(|| {
                        panic!("未记录到 {theme_name}/{case} 的 editable_combo：{records:?}")
                    });
                let painted = collect_text_rects(&output)
                    .into_iter()
                    .find(|(text, _)| text == expected)
                    .unwrap_or_else(|| panic!("{theme_name}/{case} 未找到绘制文字「{expected}」"));
                let inset = painted.1.left() - control.rect.left();
                assert!(
                    inset >= f32::from(FORM_TEXT_INSET) - GAP_TOLERANCE,
                    "{theme_name}/{case} 的输入文字距外框左边仅 {inset}px，应至少 {}px（文字矩形 {:?}，控件矩形 {:?}）",
                    FORM_TEXT_INSET,
                    painted.1,
                    control.rect
                );
            }
        }
    }

    /// 可编辑下拉框的水印/输入文字必须与普通 `text_field` 从各自最外框左缘起精确同距；
    /// 同时锁定外框总宽与内部交互区（含箭头）位置，防止靠改外框布局凑数。
    #[test]
    fn editable_combo_text_origin_matches_text_field_and_preserves_chrome_geometry() {
        for theme in [Theme::dark(), Theme::light()] {
            let theme_name = if theme.is_light() { "light" } else { "dark" };
            for (case, initial, expected) in [
                ("hint", String::new(), "输入提示"),
                ("value", "preset-value".to_owned(), "preset-value"),
            ] {
                let ctx = egui::Context::default();
                theme.apply(&ctx, 1.0);
                let mut text_buffer = initial.clone();
                let mut combo_buffer = initial;
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 240.0),
                    )),
                    ..egui::RawInput::default()
                };
                let _probe = crate::layout_probe::enable();
                let mut combo_inner_rect = egui::Rect::NOTHING;
                let mut output = ctx.run_ui(input, |ui| {
                    let _ = text_field(
                        ui,
                        ("parity-text", case),
                        &mut text_buffer,
                        "输入提示",
                        220.0,
                    );
                    let combo = editable_combo(
                        ui,
                        ("parity-combo", case),
                        &mut combo_buffer,
                        &[],
                        220.0,
                        "输入提示",
                    );
                    combo_inner_rect = combo.response.rect;
                });
                output.textures_delta.clear();
                let records = crate::layout_probe::take();
                let text_control = records
                    .iter()
                    .find(|record| record.kind == crate::layout_probe::KIND_TEXT_FIELD)
                    .unwrap_or_else(|| panic!("未记录到 {theme_name}/{case} 的 text_field"));
                let combo_control = records
                    .iter()
                    .find(|record| record.kind == crate::layout_probe::KIND_EDITABLE_COMBO)
                    .unwrap_or_else(|| panic!("未记录到 {theme_name}/{case} 的 editable_combo"));
                let painted = collect_text_rects(&output);
                let painted_in = |control: &crate::layout_probe::ControlRecord| {
                    painted
                        .iter()
                        .find(|(text, rect)| {
                            text == expected && control.rect.contains(rect.center())
                        })
                        .map(|(_, rect)| *rect)
                        .unwrap_or_else(|| {
                            panic!(
                                "{theme_name}/{case} 在控件 {:?} 内未找到文字「{expected}」",
                                control.rect
                            )
                        })
                };
                let text_offset = painted_in(text_control).left() - text_control.rect.left();
                let combo_offset = painted_in(combo_control).left() - combo_control.rect.left();
                assert!(
                    (text_offset - 8.0).abs() <= GAP_TOLERANCE,
                    "{theme_name}/{case} 普通 text_field 左偏移应约 8px，实测 {text_offset}px"
                );
                assert!(
                    (combo_offset - text_offset).abs() <= GAP_TOLERANCE,
                    "{theme_name}/{case} editable_combo 左偏移 {combo_offset}px 应与 text_field 的 {text_offset}px 精确一致（容差 0.5px）"
                );
                assert!(
                    (combo_control.rect.width() - 220.0).abs() <= GAP_TOLERANCE
                        && (combo_control.rect.height() - 32.0).abs() <= GAP_TOLERANCE,
                    "{theme_name}/{case} editable_combo 应为请求宽 220、高 32，实测 {:?}",
                    combo_control.rect.width()
                );
                assert!(
                    (combo_inner_rect.left() - combo_control.rect.left()).abs() <= GAP_TOLERANCE
                        && (combo_inner_rect.right() - combo_control.rect.right()).abs()
                            <= GAP_TOLERANCE
                        && (combo_inner_rect.top() - combo_control.rect.top()).abs()
                            <= GAP_TOLERANCE
                        && (combo_inner_rect.bottom() - combo_control.rect.bottom()).abs()
                            <= GAP_TOLERANCE,
                    "{theme_name}/{case} 交互区应与 3FUI 灰底外框同矩形：外框 {:?}，交互区 {:?}",
                    combo_control.rect,
                    combo_inner_rect
                );
                let shapes = collect_rect_shapes(&output);
                assert!(
                    shapes.iter().any(|shape| {
                        shape.rect == combo_control.rect
                            && shape.fill == theme.control_surface
                            && shape.corner_radius == egui::CornerRadius::same(theme.radius_lg)
                            && shape.stroke == egui::Stroke::NONE
                    }),
                    "{theme_name}/{case} editable_combo 应与普通输入/下拉同为灰 α40 表面、圆角 10、无常态边框：{shapes:?}"
                );
            }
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
        let expected_gap = |kind: &str| {
            if kind == "checkbox" {
                CHECKBOX_TEXT_GAP
            } else {
                FORM_LABEL_GAP
            }
        };
        let bad: Vec<&form_metrics::GapRecord> = records
            .iter()
            .filter(|record| (record.gap() - expected_gap(record.kind)).abs() > GAP_TOLERANCE)
            .collect();
        assert!(
            bad.is_empty(),
            "页面「{page}」有 {} 处间距不符合 token（行标签/开关 8px、复选框 10px）：{:?}",
            bad.len(),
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
            // labeled_row 行（如输出页「开头文本」）仍必须被记录；质量页与输出目录改用控件内
            // 彩色 Prefix 后不再产生 labeled_row，改由质量页自身单测覆盖前缀样式。
            // 音频页必须继续出现常驻短标签行（`inline_label`）。
            assert!(
                seen.iter().any(|label| label.contains("开头文本")),
                "参数面板应记录到「开头文本」labeled_row 行：{seen:?}"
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

    /// 回归：共享居中表面按钮的标签必须在按钮内水平居中。
    ///
    /// 旧调用点使用 `ui.add_sized(..., Button)`；若改回 `surface_button` 的父级布局
    /// 对齐，纵向布局下整行/固定宽按钮标签会贴左。本测试锁定居中 helper 的几何。
    #[test]
    fn surface_button_centered_centers_label_in_vertical_layout() {
        for theme in [Theme::dark(), Theme::light()] {
            let ctx = egui::Context::default();
            theme.apply(&ctx, 1.0);
            let style = ButtonStyle::themed(&theme, theme.font_button, None);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(700.0, 200.0),
                )),
                ..Default::default()
            };
            let mut button_rect = egui::Rect::NOTHING;
            let mut output = ctx.run_ui(input, |ui| {
                button_rect = surface_button_centered(ui, "复制参数总览", 420.0, 35.0, style).rect;
            });
            output.textures_delta.clear();
            let label = collect_text_rects(&output)
                .into_iter()
                .find(|(text, _)| text == "复制参数总览")
                .map(|(_, rect)| rect)
                .expect("居中按钮应绘制标签");
            assert!(
                (label.center().x - button_rect.center().x).abs() <= 1.5,
                "居中按钮标签应与按钮中心对齐：label={label:?} button={button_rect:?}"
            );
        }
    }
}
