//! 主题与视觉 token（`` §6、``）。
//!
//! 颜色全部来自两套**显式**调色板 [`DARK`]/[`LIGHT`]（169 项 3FUI/LakeUI token
//! + 9 项修复槽位 `queue_status_*`/`window_border*`/`gauge_track`
//! + 4 项总览语义 token `overview_*`）。
//!
//! 不在运行时把深色“转浅”。[`Theme`] 只持有 `&'static Palette` + 共享几何/字体/动画，
//! 页面与控件按语义槽位取色，不硬编码颜色。
//!
//! 用法：
//! 1. 启动/设置变化时 [`Theme::for_mode_ctx`] → [`Theme::apply`]；
//! 2. 界面代码通过 `state.theme`（[`crate::state::AppState::theme`]）读取 token。

use eframe::egui;

/// 滚动条与滚动内容之间的统一逻辑间距（逻辑点）。
///
/// 唯一来源：由 [`Theme::apply_to_style`] 写入 `spacing.scroll.bar_inner_margin`，
/// 所有 `ScrollArea`/`TableBuilder`/虚拟化滚动区继承同一值；页面不得再覆盖
/// `ScrollStyle` 或额外添加右侧留白来模拟滚动条间距。
pub const SCROLLBAR_CONTENT_MARGIN: f32 = 8.0;

/// 语义调色板：深/浅两套**显式**颜色 token（Palette token 表 169 项
/// + 9 项修复槽位 + 10 项交互叠层 + 4 项总览语义 token `overview_*`）。
///
/// 设计原则：不在运行时把深色“转浅”（3FUI 的 `转换为浅色()` 只用于迁移），
/// 而是两套静态调色板；页面/控件只按语义槽位取色。`ca` 为 unmultiplied 常量构造。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Palette {
    /// `bg`。
    pub bg: egui::Color32,
    /// `bg_nav_primary`。
    pub bg_nav_primary: egui::Color32,
    /// `bg_nav_secondary`。
    pub bg_nav_secondary: egui::Color32,
    /// `panel`。
    pub panel: egui::Color32,
    /// `card`。
    pub card: egui::Color32,
    /// `card_elevated`。
    pub card_elevated: egui::Color32,
    /// `titlebar`。
    pub titlebar: egui::Color32,
    /// `titlebar_inactive`。
    pub titlebar_inactive: egui::Color32,
    /// `border`。
    pub border: egui::Color32,
    /// `border_subtle`。
    pub border_subtle: egui::Color32,
    /// `window_border`：窗口/非交互控件边框（LakeUI `ThisIsYourWindow.BorderColor` 默认
    /// `(60,60,60)`，见 `ThisIsYourWindow.vb:1305`；深 #3C3C3C / 浅按 3FUI 边框规则 #707070）。
    pub window_border: egui::Color32,
    /// `window_border_inactive`：窗口失焦/内边框（LakeUI `BorderInactiveColor` 默认
    /// `(40,40,40)`，见 `ThisIsYourWindow.vb:1323`；深 #282828 / 浅 #707070）。
    pub window_border_inactive: egui::Color32,
    /// `divider`。
    pub divider: egui::Color32,
    /// `text`。
    pub text: egui::Color32,
    /// `text_strong`。
    pub text_strong: egui::Color32,
    /// `text_secondary`。
    pub text_secondary: egui::Color32,
    /// `text_weak`。
    pub text_weak: egui::Color32,
    /// `text_disabled`。
    pub text_disabled: egui::Color32,
    /// `text_inverse`。
    pub text_inverse: egui::Color32,
    /// `link`。
    pub link: egui::Color32,
    /// `line_number`。
    pub line_number: egui::Color32,
    /// `placeholder`。
    pub placeholder: egui::Color32,
    /// `widget_bg`。
    pub widget_bg: egui::Color32,
    /// `widget_bg_hover`。
    pub widget_bg_hover: egui::Color32,
    /// `widget_bg_pressed`。
    pub widget_bg_pressed: egui::Color32,
    /// `widget_border`。
    pub widget_border: egui::Color32,
    /// `disabled_overlay`。
    pub disabled_overlay: egui::Color32,
    /// `button_bg`。
    pub button_bg: egui::Color32,
    /// `button_bg_hover`。
    pub button_bg_hover: egui::Color32,
    /// `button_bg_pressed`。
    pub button_bg_pressed: egui::Color32,
    /// `button_border`。
    pub button_border: egui::Color32,
    /// `button_text`。
    pub button_text: egui::Color32,
    /// `button_primary_bg`。
    pub button_primary_bg: egui::Color32,
    /// `button_primary_hover`。
    pub button_primary_hover: egui::Color32,
    /// `button_primary_pressed`。
    pub button_primary_pressed: egui::Color32,
    /// `button_primary_text`。
    pub button_primary_text: egui::Color32,
    /// `button_danger_text`。
    pub button_danger_text: egui::Color32,
    /// `hover`。
    pub hover: egui::Color32,
    /// `pressed`。
    pub pressed: egui::Color32,
    /// `selected`。
    pub selected: egui::Color32,
    /// `selected_text`。
    pub selected_text: egui::Color32,
    /// `text_selection_bg`。
    pub text_selection_bg: egui::Color32,
    /// `selection_bg`。
    pub selection_bg: egui::Color32,
    /// `checkbox_bg`。
    pub checkbox_bg: egui::Color32,
    /// `checkbox_bg_checked`。
    pub checkbox_bg_checked: egui::Color32,
    /// `checkbox_border`：未选复选框可辨轮廓（深 #A8A8A8 / 浅 #808080），深/浅均满足
    /// 在 #181818 与 #363636 父表面上 ≥3:1 UI 对比。
    pub checkbox_border: egui::Color32,
    /// `checkbox_check`。
    pub checkbox_check: egui::Color32,
    /// `checkbox_hover_bg`。
    pub checkbox_hover_bg: egui::Color32,
    /// `checkbox_pressed_bg`：未选复选框按下表面（深 220 灰 α80 / 浅 #B8C8D7）。
    pub checkbox_pressed_bg: egui::Color32,
    /// `switch_track_on`。
    pub switch_track_on: egui::Color32,
    /// `switch_track_off`。
    pub switch_track_off: egui::Color32,
    /// `switch_thumb`。
    pub switch_thumb: egui::Color32,
    /// `switch_uncertain`。
    pub switch_uncertain: egui::Color32,
    /// `slider_track`。
    pub slider_track: egui::Color32,
    /// `slider_fill`。
    pub slider_fill: egui::Color32,
    /// `slider_thumb`。
    pub slider_thumb: egui::Color32,
    /// `slider_thumb_gamma`。
    pub slider_thumb_gamma: egui::Color32,
    /// `slider_thumb_saturation`。
    pub slider_thumb_saturation: egui::Color32,
    /// `slider_thumb_contrast`。
    pub slider_thumb_contrast: egui::Color32,
    /// `slider_thumb_border`。
    pub slider_thumb_border: egui::Color32,
    /// `slider_label`。
    pub slider_label: egui::Color32,
    /// `progress_track`。
    pub progress_track: egui::Color32,
    /// `gauge_track`：监控环形表盘/内存空闲段轨道（深 #303030 / 浅 #D8E6）。
    ///
    /// 不复用 `progress_track`（浅色 #ECF3FA 在白底上 1.12:1 不可见）
    /// 深色沿用 `chart_grid`，浅色取 3FUI 图表网格同族的加深值 `#D8E6`。
    pub gauge_track: egui::Color32,
    /// `progress_fill`。
    pub progress_fill: egui::Color32,
    /// `progress_fill_alt`。
    pub progress_fill_alt: egui::Color32,
    /// `progress_border`。
    pub progress_border: egui::Color32,
    /// `scrollbar_track`。
    pub scrollbar_track: egui::Color32,
    /// `scrollbar_thumb`。
    pub scrollbar_thumb: egui::Color32,
    /// `scrollbar_thumb_hover`。
    pub scrollbar_thumb_hover: egui::Color32,
    /// `dropdown_bg`。
    pub dropdown_bg: egui::Color32,
    /// `dropdown_border`。
    pub dropdown_border: egui::Color32,
    /// `dropdown_item_hover`。
    pub dropdown_item_hover: egui::Color32,
    /// `dropdown_item_selected`。
    pub dropdown_item_selected: egui::Color32,
    /// `dropdown_item_text`。
    pub dropdown_item_text: egui::Color32,
    /// `dropdown_selected_text`。
    pub dropdown_selected_text: egui::Color32,
    /// `dropdown_shadow`。
    pub dropdown_shadow: egui::Color32,
    /// `tab_strip_bg`。
    pub tab_strip_bg: egui::Color32,
    /// `tab_strip_bg_secondary`。
    pub tab_strip_bg_secondary: egui::Color32,
    /// `tab_content_bg`。
    pub tab_content_bg: egui::Color32,
    /// `tab_item_selected_bg`。
    pub tab_item_selected_bg: egui::Color32,
    /// `tab_item_hover_bg`。
    pub tab_item_hover_bg: egui::Color32,
    /// `tab_text`。
    pub tab_text: egui::Color32,
    /// `tab_text_selected`。
    pub tab_text_selected: egui::Color32,
    /// `tab_indicator`。
    pub tab_indicator: egui::Color32,
    /// `tab_separator`。
    pub tab_separator: egui::Color32,
    /// `tab_description`。
    pub tab_description: egui::Color32,
    /// `table_bg`。
    pub table_bg: egui::Color32,
    /// `table_header_bg`。
    pub table_header_bg: egui::Color32,
    /// `table_header_text`。
    pub table_header_text: egui::Color32,
    /// `table_header_separator`。
    pub table_header_separator: egui::Color32,
    /// `table_row_text`。
    pub table_row_text: egui::Color32,
    /// `table_row_alt_bg`。
    pub table_row_alt_bg: egui::Color32,
    /// `table_row_hover`。
    pub table_row_hover: egui::Color32,
    /// `table_row_selected`。
    pub table_row_selected: egui::Color32,
    /// `list_surface_row_selected`：放在 `list_surface` 灰圆角表壳上的行选中卡片色。
    /// 与队列页底上的 `table_row_selected` 分离，避免深色 `#363636` 与表底同色不可辨。
    pub list_surface_row_selected: egui::Color32,
    /// `list_surface_row_hover`：放在 `list_surface` 灰圆角表壳上的悬停条色。
    pub list_surface_row_hover: egui::Color32,
    /// `table_grid`。
    pub table_grid: egui::Color32,
    /// `table_group_bg`。
    pub table_group_bg: egui::Color32,
    /// `table_group_text`。
    pub table_group_text: egui::Color32,
    /// `table_group_separator`。
    pub table_group_separator: egui::Color32,
    /// `tooltip_bg`。
    pub tooltip_bg: egui::Color32,
    /// `tooltip_border`。
    pub tooltip_border: egui::Color32,
    /// `tooltip_text`。
    pub tooltip_text: egui::Color32,
    /// `floating_tip_bg`。
    pub floating_tip_bg: egui::Color32,
    /// `floating_tip_border`。
    pub floating_tip_border: egui::Color32,
    /// `floating_tip_text`。
    pub floating_tip_text: egui::Color32,
    /// `modal_card`。
    pub modal_card: egui::Color32,
    /// `modal_border`。
    pub modal_border: egui::Color32,
    /// `modal_title`。
    pub modal_title: egui::Color32,
    /// `modal_text`。
    pub modal_text: egui::Color32,
    /// `modal_button_area`。
    pub modal_button_area: egui::Color32,
    /// `modal_button_bg`。
    pub modal_button_bg: egui::Color32,
    /// `modal_button_border`。
    pub modal_button_border: egui::Color32,
    /// `modal_button_text`。
    pub modal_button_text: egui::Color32,
    /// `modal_button_hover`。
    pub modal_button_hover: egui::Color32,
    /// `modal_button_pressed`。
    pub modal_button_pressed: egui::Color32,
    /// `modal_accent_bg`。
    pub modal_accent_bg: egui::Color32,
    /// `modal_accent_hover`。
    pub modal_accent_hover: egui::Color32,
    /// `modal_accent_pressed`。
    pub modal_accent_pressed: egui::Color32,
    /// `modal_accent_text`。
    pub modal_accent_text: egui::Color32,
    /// `modal_backdrop`。
    pub modal_backdrop: egui::Color32,
    /// `notification_bg`。
    pub notification_bg: egui::Color32,
    /// `notification_border`。
    pub notification_border: egui::Color32,
    /// `notification_text`。
    pub notification_text: egui::Color32,
    /// `chart_bg`。
    pub chart_bg: egui::Color32,
    /// `chart_grid`。
    pub chart_grid: egui::Color32,
    /// `chart_axis`。
    pub chart_axis: egui::Color32,
    /// `chart_axis_label`。
    pub chart_axis_label: egui::Color32,
    /// `chart_legend`。
    pub chart_legend: egui::Color32,
    /// `chart_crosshair`。
    pub chart_crosshair: egui::Color32,
    /// `chart_tooltip_bg`。
    pub chart_tooltip_bg: egui::Color32,
    /// `chart_tooltip_border`。
    pub chart_tooltip_border: egui::Color32,
    /// `chart_tooltip_text`。
    pub chart_tooltip_text: egui::Color32,
    /// `chart_series_1`。
    pub chart_series_1: egui::Color32,
    /// `chart_series_2`。
    pub chart_series_2: egui::Color32,
    /// `chart_series_3`。
    pub chart_series_3: egui::Color32,
    /// `chart_series_4`。
    pub chart_series_4: egui::Color32,
    /// `chart_series_5`。
    pub chart_series_5: egui::Color32,
    /// `chart_series_6`。
    pub chart_series_6: egui::Color32,
    /// `chart_series_7`。
    pub chart_series_7: egui::Color32,
    /// `chart_series_8`。
    pub chart_series_8: egui::Color32,
    /// `log_error`。
    pub log_error: egui::Color32,
    /// `log_warning`。
    pub log_warning: egui::Color32,
    /// `log_system`。
    pub log_system: egui::Color32,
    /// `log_input`。
    pub log_input: egui::Color32,
    /// `log_output`。
    pub log_output: egui::Color32,
    /// `log_stream_number`。
    pub log_stream_number: egui::Color32,
    /// `log_stream_type`。
    pub log_stream_type: egui::Color32,
    /// `log_key`。
    pub log_key: egui::Color32,
    /// `log_value`。
    pub log_value: egui::Color32,
    /// `log_format`。
    pub log_format: egui::Color32,
    /// `log_path`。
    pub log_path: egui::Color32,
    /// `log_option`。
    pub log_option: egui::Color32,
    /// `log_progress`。
    pub log_progress: egui::Color32,
    /// `overview_video`：参数总览视频区段名称前缀色（对 `list_surface` ≥ 4.5:1）。
    pub overview_video: egui::Color32,
    /// `overview_audio`：参数总览音频区段名称前缀色（对 `list_surface` ≥ 4.5:1）。
    pub overview_audio: egui::Color32,
    /// `overview_other`：参数总览其它/未设定区段名称前缀色（对 `list_surface` ≥ 4.5:1）。
    pub overview_other: egui::Color32,
    /// `overview_warning`：参数总览警告整行色（独立于 `error`，对 `list_surface` ≥ 4.5:1）。
    pub overview_warning: egui::Color32,
    /// `accent`。
    pub accent: egui::Color32,
    /// `accent_hover`。
    pub accent_hover: egui::Color32,
    /// `accent_pressed`。
    pub accent_pressed: egui::Color32,
    /// `error`。
    pub error: egui::Color32,
    /// `danger`。
    pub danger: egui::Color32,
    /// `warning`。
    pub warning: egui::Color32,
    /// `success`。
    pub success: egui::Color32,
    /// `running`。
    pub running: egui::Color32,
    /// `paused`。
    pub paused: egui::Color32,
    /// `completed`。
    pub completed: egui::Color32,
    /// `queue_status_pending`：队列整行「未处理」色。
    pub queue_status_pending: egui::Color32,
    /// `queue_status_running`：队列整行「正在处理」色。
    pub queue_status_running: egui::Color32,
    /// `queue_status_paused`：队列整行「已暂停」色。
    pub queue_status_paused: egui::Color32,
    /// `queue_status_completed`：队列整行「已完成」色
    /// （深色 3FUI `ARGB(210,132,184,72)`；浅色运行/完成同为 `#007A00`）。
    pub queue_status_completed: egui::Color32,
    /// `queue_status_stopped`：队列整行「已停止」色（浅色 `#BE2028`）。
    pub queue_status_stopped: egui::Color32,
    /// `queue_status_error`：队列整行「错误」色（浅色 `#BE2028`）。
    pub queue_status_error: egui::Color32,
    /// `info`。
    pub info: egui::Color32,
    /// `caption_button_glyph`。
    pub caption_button_glyph: egui::Color32,
    /// `caption_button_hover_bg`。
    pub caption_button_hover_bg: egui::Color32,
    /// `caption_button_pressed_bg`。
    pub caption_button_pressed_bg: egui::Color32,
    /// `close_button_hover_bg`。
    pub close_button_hover_bg: egui::Color32,
    /// `caption_inactive_text`。
    pub caption_inactive_text: egui::Color32,
    /// `nav_separator`。
    pub nav_separator: egui::Color32,
    /// `image_dim`。
    pub image_dim: egui::Color32,
    /// `input_border_focus`。
    pub input_border_focus: egui::Color32,
    /// `input_bg`。
    pub input_bg: egui::Color32,
    /// `input_border`。
    pub input_border: egui::Color32,
    /// `bg_translucent`。
    pub bg_translucent: egui::Color32,
    /// `panel_translucent`。
    pub panel_translucent: egui::Color32,
    /// `panel_sidebar_translucent`。
    pub panel_sidebar_translucent: egui::Color32,
    /// `shadow_card`。
    pub shadow_card: egui::Color32,
    /// `shadow_window`。
    pub shadow_window: egui::Color32,
    /// `shadow_popup`。
    pub shadow_popup: egui::Color32,
    /// `shadow_modal`。
    pub shadow_modal: egui::Color32,
    /// `widget_border_soft`。
    pub widget_border_soft: egui::Color32,
    /// `code_bg`。
    pub code_bg: egui::Color32,
    /// `faint_bg`。
    pub faint_bg: egui::Color32,
    /// `control_surface`：3FUI 控件统一起始表面。深色为 220 灰 α40 覆盖色（叠 #181818 → #363636），
    /// 浅色为显式浅表面（#ECF3FA）。
    pub control_surface: egui::Color32,
    /// `control_surface_hover`：控件悬停表面（深色 220 灰 α60 / 浅色 #DFEDF7）。
    pub control_surface_hover: egui::Color32,
    /// `control_surface_pressed`：控件按下/展开表面（深色 220 灰 α80 / 浅色 #D6DEE6）。
    pub control_surface_pressed: egui::Color32,
    /// `list_surface`：灰圆角列表壳底（深 #363636 / 浅 #ECF3FA）。
    pub list_surface: egui::Color32,
    /// `list_header_separator`：列表表头横/竖分隔线（深 #505050 / 浅 #707070）。
    pub list_header_separator: egui::Color32,
    /// `list_row_selected`：列表选中行覆盖（深 220 灰 α40 / 浅 #D6DEE6）。
    pub list_row_selected: egui::Color32,
    /// `list_row_hover`：列表行悬停覆盖（深 220 灰 α20 / 浅 #DFEDF7）。
    pub list_row_hover: egui::Color32,
    /// `focus_border`：输入焦点描边（深 白 α80 / 浅 #005FB8）。
    pub focus_border: egui::Color32,
    /// `watermark`：输入框水印（深 白 α120 / 浅 #484848）。
    pub watermark: egui::Color32,
    /// `text_description`：标题后的说明文字（深 白 α120 / 浅 #484848）。
    pub text_description: egui::Color32,
    /// `tone_neutral`：中性按钮文字（深 Silver / 浅 #373737）。
    pub tone_neutral: egui::Color32,
    /// `tone_positive`：主操作/添加（深 YellowGreen #9ACD32 / 浅 #006100）。
    pub tone_positive: egui::Color32,
    /// `tone_move`：移动/上移（深 CornflowerBlue #6495ED / 浅 #2E587D，按压表面亦 ≥4.5:1）。
    pub tone_move: egui::Color32,
    /// `tone_danger`：删除/移除（深 IndianRed #CD5C5C / 浅 #9E4040）。
    pub tone_danger: egui::Color32,
    /// `tone_warning`：警告（深 Orange #FFA500 / 浅 #804A00）。
    pub tone_warning: egui::Color32,
    /// `slider_tone_red`：滑块 IndianRed 深色把手（深 #A13F3F / 浅 #A64444，白字 ≥4.5:1）。
    pub slider_tone_red: egui::Color32,
    /// `slider_tone_olive`：滑块 OliveDrab 深色把手（深 #56731D / 浅 #58761E，白字 ≥4.5:1）。
    pub slider_tone_olive: egui::Color32,
    /// `slider_tone_blue`：滑块 CornflowerBlue 深色把手（深 #3A68A8 / 浅 #3E6FB0，白字 ≥4.5:1）。
    pub slider_tone_blue: egui::Color32,
    /// `slider_tone_purple`：滑块 MediumPurple 深色把手（深 #6B43B3 / 浅 #7048B8，白字 ≥4.5:1）。
    pub slider_tone_purple: egui::Color32,
    /// `switch_border`：BooleanSwitch 轨道 2px 边（深 白 α120 / 浅 深灰 α140）。
    pub switch_border: egui::Color32,
}

/// 不透明颜色常量（静态调色板初始化用）。
const fn c(r: u8, g: u8, b: u8) -> egui::Color32 {
    egui::Color32::from_rgb(r, g, b)
}

/// 非预乘 RGBA 常量（`Color32` 内部按预乘存储）。
const fn ca(r: u8, g: u8, b: u8, a: u8) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied_const(r, g, b, a)
}

/// 深色调色板（深色快照；来源 Palette token 表）。
pub static DARK: Palette = Palette {
    bg: c(24, 24, 24),
    bg_nav_primary: c(48, 48, 48),
    bg_nav_secondary: c(36, 36, 36),
    panel: c(36, 36, 36),
    card: c(44, 44, 44),
    card_elevated: c(44, 44, 44),
    titlebar: c(48, 48, 48),
    titlebar_inactive: c(48, 48, 48),
    border: c(70, 70, 70),
    border_subtle: c(60, 60, 60),
    window_border: c(60, 60, 60),
    window_border_inactive: c(40, 40, 40),
    divider: c(80, 80, 80),
    text: c(192, 192, 192),
    text_strong: c(240, 240, 240),
    text_secondary: ca(255, 255, 255, 120),
    text_weak: c(106, 106, 106),
    text_disabled: c(128, 128, 128),
    text_inverse: c(255, 255, 255),
    link: c(86, 156, 214),
    line_number: c(140, 140, 140),
    placeholder: ca(255, 255, 255, 120),
    widget_bg: ca(255, 255, 255, 40),
    widget_bg_hover: ca(255, 255, 255, 40),
    widget_bg_pressed: ca(255, 255, 255, 60),
    widget_border: ca(255, 255, 255, 30),
    disabled_overlay: ca(0, 0, 0, 120),
    button_bg: c(36, 36, 36),
    button_bg_hover: c(60, 60, 60),
    button_bg_pressed: c(80, 80, 80),
    button_border: c(70, 70, 70),
    button_text: c(192, 192, 192),
    button_primary_bg: c(0, 95, 184),
    button_primary_hover: c(30, 115, 200),
    button_primary_pressed: c(0, 75, 155),
    button_primary_text: c(255, 255, 255),
    button_danger_text: c(205, 92, 92),
    hover: ca(255, 255, 255, 40),
    pressed: ca(255, 255, 255, 60),
    selected: ca(255, 255, 255, 80),
    selected_text: c(255, 255, 255),
    text_selection_bg: ca(220, 220, 220, 40),
    selection_bg: c(86, 86, 86),
    checkbox_bg: ca(220, 220, 220, 40),
    checkbox_bg_checked: c(107, 142, 35),
    checkbox_border: c(168, 168, 168),
    checkbox_check: c(255, 255, 255),
    checkbox_hover_bg: ca(220, 220, 220, 60),
    checkbox_pressed_bg: ca(220, 220, 220, 80),
    switch_track_on: c(123, 104, 238),
    switch_track_off: ca(220, 220, 220, 40),
    switch_thumb: c(220, 220, 220),
    switch_uncertain: c(160, 80, 200),
    slider_track: ca(255, 255, 255, 120),
    slider_fill: egui::Color32::TRANSPARENT,
    slider_thumb: c(100, 180, 255),
    slider_thumb_gamma: c(147, 112, 219),
    slider_thumb_saturation: c(100, 149, 237),
    slider_thumb_contrast: c(107, 142, 35),
    slider_thumb_border: c(128, 128, 128),
    slider_label: c(128, 128, 128),
    progress_track: c(36, 36, 36),
    gauge_track: c(48, 48, 48),
    progress_fill: c(0, 120, 215),
    progress_fill_alt: c(0, 200, 83),
    progress_border: c(128, 128, 128),
    scrollbar_track: c(20, 20, 20),
    scrollbar_thumb: c(80, 80, 80),
    scrollbar_thumb_hover: c(120, 120, 120),
    dropdown_bg: c(36, 36, 36),
    dropdown_border: c(128, 128, 128),
    dropdown_item_hover: c(60, 60, 60),
    dropdown_item_selected: c(80, 80, 80),
    dropdown_item_text: c(192, 192, 192),
    dropdown_selected_text: c(255, 255, 255),
    dropdown_shadow: c(0, 0, 0),
    tab_strip_bg: c(48, 48, 48),
    tab_strip_bg_secondary: c(36, 36, 36),
    tab_content_bg: c(36, 36, 36),
    // 3FUI Designer 覆盖 `TabItemSelectedBackColor = Color.FromArgb(80,200,200,200)`
    // （#50C8C8C8，深浅色主题一致）。
    tab_item_selected_bg: ca(200, 200, 200, 80),
    tab_item_hover_bg: ca(200, 200, 200, 40),
    tab_text: c(192, 192, 192),
    tab_text_selected: c(255, 255, 255),
    tab_indicator: c(30, 144, 255),
    tab_separator: c(80, 80, 80),
    tab_description: c(100, 149, 237),
    table_bg: c(36, 36, 36),
    table_header_bg: c(30, 30, 30),
    table_header_text: c(192, 192, 192),
    table_header_separator: c(60, 60, 60),
    table_row_text: c(192, 192, 192),
    table_row_alt_bg: c(31, 31, 31),
    table_row_hover: c(46, 46, 46),
    table_row_selected: c(54, 54, 54),
    // 表壳 #363636 上：选中 #4E4E4E（≈原灰 α40 合成 #505050，保留正文 AA 4.57:1）、
    // 悬停 #424242；与队列页底 #181818 上的 #363636/#2E2E2E 独立。
    list_surface_row_selected: c(78, 78, 78),
    list_surface_row_hover: c(66, 66, 66),
    table_grid: egui::Color32::TRANSPARENT,
    table_group_bg: c(25, 25, 25),
    table_group_text: c(100, 149, 237),
    table_group_separator: c(80, 80, 80),
    tooltip_bg: c(50, 50, 50),
    tooltip_border: c(128, 128, 128),
    tooltip_text: c(192, 192, 192),
    floating_tip_bg: c(44, 44, 44),
    floating_tip_border: c(70, 70, 70),
    floating_tip_text: c(220, 220, 220),
    modal_card: c(44, 44, 44),
    modal_border: c(70, 70, 70),
    modal_title: c(240, 240, 240),
    modal_text: c(220, 220, 220),
    modal_button_area: c(50, 50, 50),
    modal_button_bg: c(51, 51, 51),
    modal_button_border: c(76, 76, 76),
    modal_button_text: c(220, 220, 220),
    modal_button_hover: c(65, 65, 65),
    modal_button_pressed: c(40, 40, 40),
    modal_accent_bg: c(0, 95, 184),
    modal_accent_hover: c(30, 115, 200),
    modal_accent_pressed: c(0, 75, 155),
    modal_accent_text: c(255, 255, 255),
    modal_backdrop: ca(0, 0, 0, 180),
    notification_bg: ca(44, 44, 44, 250),
    notification_border: c(70, 70, 70),
    notification_text: c(220, 220, 220),
    chart_bg: c(18, 18, 18),
    chart_grid: c(48, 48, 48),
    chart_axis: c(110, 110, 110),
    chart_axis_label: c(192, 192, 192),
    chart_legend: c(192, 192, 192),
    chart_crosshair: ca(220, 220, 220, 150),
    chart_tooltip_bg: ca(24, 24, 24, 230),
    chart_tooltip_border: ca(255, 255, 255, 90),
    chart_tooltip_text: c(255, 255, 255),
    chart_series_1: c(230, 230, 230),
    chart_series_2: c(230, 86, 86),
    chart_series_3: c(232, 144, 63),
    chart_series_4: c(222, 196, 68),
    chart_series_5: c(99, 197, 95),
    chart_series_6: c(70, 202, 196),
    chart_series_7: c(88, 139, 232),
    chart_series_8: c(170, 103, 224),
    log_error: c(224, 112, 112),
    log_warning: c(215, 174, 101),
    log_system: c(132, 170, 232),
    log_input: c(142, 205, 156),
    log_output: c(224, 184, 108),
    log_stream_number: c(196, 159, 220),
    log_stream_type: c(238, 167, 124),
    log_key: c(124, 192, 190),
    log_value: c(140, 201, 236),
    log_format: c(177, 198, 135),
    log_path: c(198, 199, 205),
    log_option: c(176, 158, 225),
    log_progress: c(140, 201, 236),
    overview_video: c(140, 201, 236),
    overview_audio: c(142, 205, 156),
    overview_other: c(196, 159, 220),
    overview_warning: c(236, 128, 128),
    accent: c(30, 144, 255),
    accent_hover: c(30, 115, 200),
    accent_pressed: c(0, 75, 155),
    error: c(224, 112, 112),
    danger: c(205, 92, 92),
    warning: c(224, 186, 96),
    success: c(123, 201, 111),
    running: c(154, 205, 50),
    paused: c(218, 165, 32),
    completed: c(100, 149, 237),
    queue_status_pending: c(192, 192, 192),
    queue_status_running: c(154, 205, 50),
    queue_status_paused: c(218, 165, 32),
    // 3FUI `编码队列展示策略_v6.vb:89`：Color.FromArgb(210, 132, 184, 72)。
    queue_status_completed: ca(132, 184, 72, 210),
    queue_status_stopped: c(224, 112, 112),
    queue_status_error: c(224, 112, 112),
    info: c(86, 156, 214),
    caption_button_glyph: c(200, 200, 200),
    caption_button_hover_bg: ca(220, 220, 220, 60),
    caption_button_pressed_bg: ca(220, 220, 220, 80),
    close_button_hover_bg: c(232, 17, 35),
    caption_inactive_text: c(169, 169, 169),
    nav_separator: ca(200, 200, 200, 80),
    image_dim: ca(0, 0, 0, 110),
    input_border_focus: ca(255, 255, 255, 80),
    input_bg: ca(220, 220, 220, 40),
    input_border: egui::Color32::TRANSPARENT,
    bg_translucent: ca(24, 24, 24, 48),
    panel_translucent: ca(36, 36, 36, 190),
    panel_sidebar_translucent: ca(48, 48, 48, 200),
    shadow_card: ca(0, 0, 0, 90),
    shadow_window: ca(0, 0, 0, 160),
    shadow_popup: ca(0, 0, 0, 140),
    shadow_modal: ca(0, 0, 0, 170),
    widget_border_soft: ca(255, 255, 255, 20),
    code_bg: ca(0, 0, 0, 90),
    faint_bg: ca(255, 255, 255, 6),
    control_surface: ca(220, 220, 220, 40),
    control_surface_hover: ca(220, 220, 220, 60),
    control_surface_pressed: ca(220, 220, 220, 80),
    list_surface: c(54, 54, 54),
    list_header_separator: c(80, 80, 80),
    list_row_selected: ca(220, 220, 220, 40),
    list_row_hover: ca(220, 220, 220, 20),
    focus_border: ca(255, 255, 255, 80),
    watermark: ca(255, 255, 255, 120),
    text_description: ca(255, 255, 255, 120),
    tone_neutral: c(192, 192, 192),
    tone_positive: c(154, 205, 50),
    tone_move: c(100, 149, 237),
    tone_danger: c(205, 92, 92),
    tone_warning: c(255, 165, 0),
    slider_tone_red: c(0xA1, 0x3F, 0x3F),
    slider_tone_olive: c(0x56, 0x73, 0x1D),
    slider_tone_blue: c(0x3A, 0x68, 0xA8),
    slider_tone_purple: c(0x6B, 0x43, 0xB3),
    switch_border: ca(255, 255, 255, 120),
};

/// 浅色调色板（浅色显式覆盖/推导值；来源 Palette token 表）。
pub static LIGHT: Palette = Palette {
    bg: c(255, 255, 255),
    bg_nav_primary: c(220, 234, 247),
    bg_nav_secondary: c(236, 243, 250),
    panel: c(236, 243, 250),
    card: c(220, 234, 247),
    card_elevated: c(249, 249, 249),
    titlebar: c(220, 234, 247),
    titlebar_inactive: c(220, 234, 247),
    border: c(112, 112, 112),
    border_subtle: c(112, 112, 112),
    window_border: c(112, 112, 112),
    window_border_inactive: c(112, 112, 112),
    divider: c(112, 112, 112),
    text: c(55, 55, 55),
    text_strong: c(55, 55, 55),
    text_secondary: c(72, 72, 72),
    text_weak: c(72, 72, 72),
    text_disabled: c(154, 154, 154),
    text_inverse: c(255, 255, 255),
    link: c(58, 108, 150),
    line_number: c(72, 72, 72),
    placeholder: c(72, 72, 72),
    widget_bg: c(241, 247, 252),
    widget_bg_hover: c(223, 237, 247),
    widget_bg_pressed: c(214, 222, 230),
    widget_border: ca(48, 48, 48, 96),
    disabled_overlay: ca(255, 255, 255, 120),
    button_bg: c(236, 243, 250),
    button_bg_hover: c(223, 237, 247),
    button_bg_pressed: c(214, 222, 230),
    button_border: c(112, 112, 112),
    button_text: c(55, 55, 55),
    button_primary_bg: c(0, 95, 184),
    button_primary_hover: c(30, 115, 200),
    button_primary_pressed: c(0, 75, 155),
    button_primary_text: c(255, 255, 255),
    button_danger_text: c(180, 80, 80),
    hover: c(223, 237, 247),
    pressed: c(214, 222, 230),
    selected: c(214, 222, 230),
    selected_text: c(30, 30, 30),
    text_selection_bg: ca(70, 150, 220, 100),
    selection_bg: c(214, 222, 230),
    checkbox_bg: c(214, 222, 230),
    checkbox_bg_checked: c(107, 142, 35),
    checkbox_border: c(128, 128, 128),
    checkbox_check: c(255, 255, 255),
    checkbox_hover_bg: c(196, 209, 222),
    checkbox_pressed_bg: c(184, 200, 215),
    switch_track_on: c(123, 104, 238),
    switch_track_off: c(94, 113, 132),
    switch_thumb: c(220, 220, 220),
    switch_uncertain: c(160, 80, 200),
    slider_track: ca(0, 0, 0, 120),
    slider_fill: egui::Color32::TRANSPARENT,
    slider_thumb: c(100, 180, 255),
    slider_thumb_gamma: c(147, 112, 219),
    slider_thumb_saturation: c(100, 149, 237),
    slider_thumb_contrast: c(107, 142, 35),
    slider_thumb_border: c(112, 112, 112),
    slider_label: c(72, 72, 72),
    progress_track: c(236, 243, 250),
    gauge_track: c(200, 216, 230),
    progress_fill: c(0, 120, 215),
    progress_fill_alt: c(0, 200, 83),
    progress_border: c(112, 112, 112),
    scrollbar_track: c(255, 255, 255),
    scrollbar_thumb: c(175, 175, 175),
    scrollbar_thumb_hover: c(120, 120, 120),
    dropdown_bg: c(236, 243, 250),
    dropdown_border: c(112, 112, 112),
    dropdown_item_hover: c(223, 237, 247),
    dropdown_item_selected: c(214, 222, 230),
    dropdown_item_text: c(55, 55, 55),
    dropdown_selected_text: c(55, 55, 55),
    dropdown_shadow: ca(0, 0, 0, 60),
    tab_strip_bg: c(220, 234, 247),
    tab_strip_bg_secondary: c(236, 243, 250),
    tab_content_bg: c(255, 255, 255),
    // 3FUI Designer 覆盖 `TabItemSelectedBackColor = Color.FromArgb(80,200,200,200)`
    // （#50C8C8C8，深浅色主题一致）。
    tab_item_selected_bg: ca(200, 200, 200, 80),
    tab_item_hover_bg: c(223, 237, 247),
    tab_text: c(55, 55, 55),
    tab_text_selected: c(55, 55, 55),
    tab_indicator: c(15, 124, 140),
    tab_separator: c(112, 112, 112),
    tab_description: c(77, 115, 183),
    table_bg: c(236, 243, 250),
    table_header_bg: c(241, 247, 252),
    table_header_text: c(55, 55, 55),
    table_header_separator: c(112, 112, 112),
    table_row_text: c(55, 55, 55),
    table_row_alt_bg: c(247, 250, 253),
    table_row_hover: c(223, 237, 247),
    table_row_selected: c(214, 222, 230),
    // 浅色表壳 #ECF3FA 上加深选中/悬停，避免旧 #DFEDF7 悬停几乎与表底融合。
    list_surface_row_selected: c(184, 206, 226),
    list_surface_row_hover: c(214, 230, 242),
    table_grid: egui::Color32::TRANSPARENT,
    table_group_bg: c(255, 255, 255),
    table_group_text: c(77, 115, 183),
    table_group_separator: c(112, 112, 112),
    tooltip_bg: ca(255, 255, 255, 220),
    tooltip_border: c(112, 112, 112),
    tooltip_text: c(55, 55, 55),
    floating_tip_bg: c(249, 249, 249),
    floating_tip_border: c(200, 200, 200),
    floating_tip_text: c(30, 30, 30),
    modal_card: c(243, 243, 243),
    modal_border: c(200, 200, 200),
    modal_title: c(30, 30, 30),
    modal_text: c(30, 30, 30),
    modal_button_area: c(230, 230, 230),
    modal_button_bg: c(253, 253, 253),
    modal_button_border: c(200, 200, 200),
    modal_button_text: c(30, 30, 30),
    modal_button_hover: c(240, 240, 240),
    modal_button_pressed: c(218, 218, 218),
    modal_accent_bg: c(0, 95, 184),
    modal_accent_hover: c(30, 115, 200),
    modal_accent_pressed: c(0, 75, 155),
    modal_accent_text: c(255, 255, 255),
    modal_backdrop: ca(0, 0, 0, 48),
    notification_bg: c(249, 249, 249),
    notification_border: c(200, 200, 200),
    notification_text: c(55, 55, 55),
    chart_bg: c(255, 255, 255),
    chart_grid: c(210, 224, 236),
    chart_axis: c(104, 128, 150),
    chart_axis_label: c(0, 0, 0),
    chart_legend: c(55, 55, 55),
    chart_crosshair: ca(104, 128, 150, 140),
    chart_tooltip_bg: ca(255, 255, 255, 220),
    chart_tooltip_border: c(200, 200, 200),
    chart_tooltip_text: c(30, 30, 30),
    chart_series_1: c(0, 94, 184),
    chart_series_2: c(194, 32, 48),
    chart_series_3: c(176, 80, 0),
    chart_series_4: c(132, 102, 0),
    chart_series_5: c(0, 122, 0),
    chart_series_6: c(0, 118, 130),
    chart_series_7: c(63, 77, 199),
    chart_series_8: c(137, 42, 176),
    log_error: c(163, 38, 30),
    log_warning: c(130, 80, 0),
    log_system: c(0, 85, 164),
    log_input: c(0, 97, 55),
    log_output: c(152, 69, 0),
    log_stream_number: c(113, 54, 143),
    log_stream_type: c(156, 60, 0),
    log_key: c(0, 96, 104),
    log_value: c(0, 90, 168),
    log_format: c(74, 97, 0),
    log_path: c(75, 85, 93),
    log_option: c(96, 64, 153),
    log_progress: c(0, 90, 168),
    overview_video: c(0, 90, 168),
    overview_audio: c(0, 97, 55),
    overview_other: c(113, 54, 143),
    overview_warning: c(158, 64, 64),
    accent: c(0, 95, 184),
    accent_hover: c(30, 115, 200),
    accent_pressed: c(0, 75, 155),
    error: c(158, 64, 64),
    danger: c(180, 80, 80),
    warning: c(110, 86, 45),
    success: c(0, 97, 0),
    running: c(0, 122, 0),
    paused: c(155, 96, 0),
    completed: c(0, 122, 0),
    queue_status_pending: c(0, 0, 0),
    queue_status_running: c(0, 122, 0),
    queue_status_paused: c(155, 96, 0),
    queue_status_completed: c(0, 122, 0),
    // 3FUI `编码队列展示策略_v6.vb:84`：已停止/错误浅色 Color.FromArgb(190, 32, 40)。
    queue_status_stopped: c(190, 32, 40),
    queue_status_error: c(190, 32, 40),
    info: c(0, 85, 164),
    caption_button_glyph: c(55, 55, 55),
    caption_button_hover_bg: c(195, 213, 230),
    caption_button_pressed_bg: c(180, 201, 222),
    close_button_hover_bg: c(196, 43, 28),
    caption_inactive_text: c(55, 55, 55),
    nav_separator: ca(72, 72, 72, 96),
    image_dim: ca(0, 0, 0, 40),
    input_border_focus: c(0, 95, 184),
    input_bg: c(236, 243, 250),
    input_border: egui::Color32::TRANSPARENT,
    bg_translucent: ca(255, 255, 255, 242),
    panel_translucent: ca(236, 243, 250, 240),
    panel_sidebar_translucent: ca(220, 234, 247, 240),
    shadow_card: ca(0, 0, 0, 30),
    shadow_window: ca(0, 0, 0, 40),
    shadow_popup: ca(0, 0, 0, 40),
    shadow_modal: ca(0, 0, 0, 48),
    widget_border_soft: ca(48, 48, 48, 30),
    code_bg: c(244, 246, 248),
    faint_bg: ca(0, 0, 0, 15),
    control_surface: c(236, 243, 250),
    control_surface_hover: c(223, 237, 247),
    control_surface_pressed: c(214, 222, 230),
    list_surface: c(236, 243, 250),
    list_header_separator: c(112, 112, 112),
    list_row_selected: c(214, 222, 230),
    list_row_hover: c(223, 237, 247),
    focus_border: c(0, 95, 184),
    watermark: c(72, 72, 72),
    text_description: c(72, 72, 72),
    tone_neutral: c(55, 55, 55),
    tone_positive: c(0, 97, 0),
    tone_move: c(0x2E, 0x58, 0x7D),
    tone_danger: c(158, 64, 64),
    tone_warning: c(128, 74, 0),
    slider_tone_red: c(166, 68, 68),
    slider_tone_olive: c(88, 118, 30),
    slider_tone_blue: c(62, 111, 176),
    slider_tone_purple: c(112, 72, 184),
    switch_border: ca(55, 55, 55, 140),
};

/// ffmpegfreeui-rs 视觉主题：静态调色板 + 共享几何/字体/动画（全部 `Copy`）。
///
/// 颜色字段通过 [`std::ops::Deref`] 从 [`Palette`] 读取（`theme.bg` 等原有写法不变）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    /// 当前调色板（`&DARK` / `&LIGHT`）。
    pub palette: &'static Palette,

    // ---- 几何（78 项 shared token 的子集）----
    /// 标题栏高度 42。
    pub titlebar_height: f32,
    /// 一级侧栏宽度 200。
    pub sidebar_width: f32,
    /// 参数面板/工具二级导航宽度 210。
    pub subnav_width: f32,
    /// 设置二级导航宽度 200。
    pub settings_nav_width: f32,
    /// 页面内容 padding 20。
    pub page_padding: f32,
    /// 面板内边距 10。
    pub panel_padding: f32,
    /// 卡片内边距 16（token 标注未确认，沿用建议值）。
    pub card_padding: f32,
    /// 普通表单行高 42。
    pub row_height: f32,
    /// 输入框高度 30。
    pub control_height: f32,
    /// 3FUI ComboBox/TextBox 常用高度 32。
    pub control_height_md: f32,
    /// 按钮高度 32。
    pub button_height: f32,
    /// 大按钮高度 35。
    pub button_height_lg: f32,
    /// 导航项高度 32。
    pub item_height: f32,
    /// 表格表头高度 40。
    pub table_header_height: f32,
    /// 表格行高 40。
    pub table_row_height: f32,
    /// 表格分组行高 40。
    pub table_group_height: f32,
    /// `table_row_radius`：队列行高亮圆角（选中/悬停卡片）。
    /// 3FUI 官方截图（1200×700，深色）第一行选中高亮实测：填充 `#363636`，行高 46px，
    /// 圆角半径按像素覆盖率拟合 ≈ 12px；浅色主题沿用同一几何。
    pub table_row_radius: u8,
    /// 表格单元格 padding 5。
    pub table_item_padding: f32,
    /// 表格项圆角 10。
    pub table_item_radius: f32,
    /// 复选框框体 16（3FUI ModernCheckBox 实测值，非 22）。
    pub checkbox_size: f32,
    /// 复选框控件整体高度 32。
    pub checkbox_control_height: f32,
    /// 复选框圆角 2。
    pub checkbox_radius: u8,
    /// 开关控件高度 35。
    pub switch_height: f32,
    /// 开关轨道宽 50。
    pub switch_width: f32,
    /// 开关滑块边距 3。
    pub switch_thumb_margin: f32,
    /// 进度条高度 25。
    pub progress_height: f32,
    /// 滑条控件高度 50。
    pub slider_height: f32,
    /// 滑条轨道高度 6。
    pub slider_rail_height: f32,
    /// 滑条滑块宽 38。
    pub slider_thumb_width: f32,
    /// 滑条滑块高 28。
    pub slider_thumb_height: f32,
    /// 滑条滑块圆角 4。
    pub slider_thumb_radius: u8,
    /// 滚动条宽度 8。
    pub scrollbar_width: f32,
    /// 滚动条最小滑块长度 20。
    pub scrollbar_min_thumb: f32,
    /// 下拉项高度 30。
    pub dropdown_item_height: f32,
    /// 下拉内边距 10。
    pub dropdown_padding: f32,
    /// Tab 项高度 32。
    pub tab_item_height: f32,
    /// Tab 项圆角 6。
    pub tab_item_radius: u8,
    /// Tab 条内边距 10。
    pub tab_strip_padding: f32,
    /// Tab 文本左边距 12。
    pub tab_item_text_left: f32,
    /// Tab 指示条宽度 3。
    pub tab_indicator_width: f32,
    /// Tab 指示条上下留白 6。
    pub tab_indicator_padding: f32,
    /// Tab 指示条圆角 2。
    pub tab_indicator_radius: u8,
    /// Tooltip 内边距 10。
    pub tooltip_padding: f32,
    /// Tooltip 标准最大宽 300。
    pub tooltip_max_width: f32,
    /// Tooltip 长文本最大宽 350。
    pub tooltip_wide_max_width: f32,
    /// Tooltip 锚点间距 8。
    pub tooltip_anchor_gap: f32,
    /// Tooltip 边框宽 1。
    pub tooltip_border_width: f32,
    /// Tooltip 延迟 0.25s。
    pub tooltip_delay: f32,
    /// 标题栏按钮宽 35。
    pub caption_button_width: f32,
    /// 标题栏按钮圆角 5。
    pub caption_button_radius: u8,
    /// 标题栏图标 24。
    pub caption_icon_size: f32,
    /// 标题栏左右内边距 5。
    pub caption_padding: f32,
    /// 大圆角 10（卡片/行）。
    pub radius_lg: u8,
    /// 中圆角 6（导航项/按钮）。
    pub radius_md: u8,
    /// 对话框圆角 8。
    pub radius_dialog: u8,
    /// 小圆角 4（小按钮）。
    pub radius_sm: u8,
    /// 搜索框圆角 5。
    pub radius_search: u8,

    // ---- 字体（逻辑点；基准 10pt ≈ 13.3px）----
    /// 正文字号。
    pub font_body: f32,
    /// 说明字号。
    pub font_small: f32,
    /// 按钮字号。
    pub font_button: f32,
    /// 大按钮字号 11pt。
    pub font_button_lg: f32,
    /// 页面标题字号。
    pub font_title: f32,
    /// 分组标题字号 13pt。
    pub font_section: f32,
    /// 数字/日志等宽字号。
    pub font_mono: f32,
    /// 起始页大标题。
    pub font_heading: f32,
    /// 起始页顶栏字号 15pt。
    pub font_hero: f32,
    /// 粗体字重 token（仅供文档/绘制参考）。
    pub font_weight_bold: u16,

    // ---- 动画（秒 使用 open/close 区分）----
    /// 浮层打开动画 180ms。
    pub animation_open: f32,
    /// 浮层关闭动画 120ms。
    pub animation_close: f32,
    /// 悬停动画 200ms。
    pub animation_hover: f32,
    /// 按钮动画 300ms。
    pub animation_button: f32,
    /// 下拉动画 300ms。
    pub animation_combo: f32,
    /// 浮层滑入距离 12px。
    pub animation_popup_slide: f32,
    /// 图表折线宽（深 1.0 / 浅 2.0）。
    pub chart_line_width: f32,

    /// 是否启用界面动画（设置「界面显示 → 动画」）。
    pub animations: bool,
}

impl std::ops::Deref for Theme {
    type Target = Palette;

    fn deref(&self) -> &Self::Target {
        self.palette
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::dark()
    }
}

impl Theme {
    /// 共享几何/字体/动画 + 指定调色板。
    const fn base(palette: &'static Palette, chart_line_width: f32) -> Self {
        Self {
            palette,
            titlebar_height: 42.0,
            sidebar_width: 200.0,
            subnav_width: 210.0,
            settings_nav_width: 200.0,
            page_padding: 20.0,
            panel_padding: 10.0,
            card_padding: 16.0,
            row_height: 42.0,
            control_height: 30.0,
            control_height_md: 32.0,
            button_height: 32.0,
            button_height_lg: 35.0,
            item_height: 32.0,
            table_header_height: 40.0,
            table_row_height: 40.0,
            table_group_height: 40.0,
            table_item_padding: 5.0,
            table_row_radius: 12,
            table_item_radius: 10.0,
            checkbox_size: 22.0,
            checkbox_control_height: 32.0,
            checkbox_radius: 5,
            switch_height: 32.0,
            switch_width: 55.0,
            switch_thumb_margin: 4.0,
            progress_height: 25.0,
            slider_height: 50.0,
            slider_rail_height: 6.0,
            slider_thumb_width: 38.0,
            slider_thumb_height: 28.0,
            slider_thumb_radius: 4,
            scrollbar_width: 8.0,
            scrollbar_min_thumb: 20.0,
            dropdown_item_height: 30.0,
            dropdown_padding: 10.0,
            tab_item_height: 32.0,
            tab_item_radius: 6,
            tab_strip_padding: 10.0,
            tab_item_text_left: 12.0,
            tab_indicator_width: 3.0,
            tab_indicator_padding: 6.0,
            tab_indicator_radius: 2,
            tooltip_padding: 10.0,
            tooltip_max_width: 300.0,
            tooltip_wide_max_width: 350.0,
            tooltip_anchor_gap: 8.0,
            tooltip_border_width: 1.0,
            tooltip_delay: 0.25,
            caption_button_width: 35.0,
            caption_button_radius: 5,
            caption_icon_size: 24.0,
            caption_padding: 5.0,
            radius_lg: 10,
            radius_md: 6,
            radius_dialog: 8,
            radius_sm: 4,
            radius_search: 5,
            font_body: 13.3,
            font_small: 12.0,
            font_button: 13.3,
            font_button_lg: 14.67,
            font_title: 15.0,
            font_section: 17.33,
            font_mono: 12.5,
            font_heading: 18.7,
            font_hero: 20.0,
            font_weight_bold: 700,
            animation_open: 0.18,
            animation_close: 0.12,
            animation_hover: 0.20,
            animation_button: 0.30,
            animation_combo: 0.30,
            animation_popup_slide: 12.0,
            chart_line_width,
            animations: true,
        }
    }

    /// 3FUI 原生深色调色板。
    #[must_use]
    pub const fn dark() -> Self {
        Self::base(&DARK, 1.0)
    }

    /// 3FUI 社区维护浅色调色板（按 token 表显式取色，非运行时转浅）。
    #[must_use]
    pub const fn light() -> Self {
        Self::base(&LIGHT, 2.0)
    }

    /// 按设置主题模式取调色板；`System` 无系统信号时回退深色。
    #[must_use]
    pub fn for_mode(mode: ffmpegfreeui_rs_core::settings::ThemeMode) -> Self {
        Self::for_mode_with(mode, None)
    }

    /// 按主题模式 + egui 系统主题信号取调色板。
    ///
    /// - `Dark`/`Light` 直接选择显式调色板；
    /// - `System` 使用 `ctx.input(|i| i.raw.system_theme)`（egui-winit 填充）；
    ///   无信号（测试/平台不支持）时回退 `Dark`（与 v0.4.2 默认一致，报告已记录）。
    #[must_use]
    pub fn for_mode_with(
        mode: ffmpegfreeui_rs_core::settings::ThemeMode,
        system_theme: Option<egui::Theme>,
    ) -> Self {
        use ffmpegfreeui_rs_core::settings::ThemeMode;
        match mode {
            ThemeMode::Dark => Self::dark(),
            ThemeMode::Light => Self::light(),
            ThemeMode::System => match system_theme {
                Some(egui::Theme::Light) => Self::light(),
                Some(egui::Theme::Dark) | None => Self::dark(),
            },
        }
    }

    /// 按主题模式读取当前 egui 系统主题信号并取调色板。
    #[must_use]
    pub fn for_mode_ctx(
        ctx: &egui::Context,
        mode: ffmpegfreeui_rs_core::settings::ThemeMode,
    ) -> Self {
        Self::for_mode_with(mode, ctx.input(|input| input.raw.system_theme))
    }

    /// 当前是否为浅色调色板。
    #[must_use]
    pub fn is_light(&self) -> bool {
        std::ptr::eq(self.palette, &LIGHT)
    }

    /// 图表 8 色序列。
    #[must_use]
    pub fn chart_series(&self) -> [egui::Color32; 8] {
        [
            self.palette.chart_series_1,
            self.palette.chart_series_2,
            self.palette.chart_series_3,
            self.palette.chart_series_4,
            self.palette.chart_series_5,
            self.palette.chart_series_6,
            self.palette.chart_series_7,
            self.palette.chart_series_8,
        ]
    }

    /// 日志语法高亮 13 色（错误/警告/系统/输入/输出/流号/流类型/键/值/格式/路径/选项/进度）。
    #[must_use]
    pub fn log_colors(&self) -> [egui::Color32; 13] {
        [
            self.palette.log_error,
            self.palette.log_warning,
            self.palette.log_system,
            self.palette.log_input,
            self.palette.log_output,
            self.palette.log_stream_number,
            self.palette.log_stream_type,
            self.palette.log_key,
            self.palette.log_value,
            self.palette.log_format,
            self.palette.log_path,
            self.palette.log_option,
            self.palette.log_progress,
        ]
    }

    /// 卡片/行圆角。
    #[must_use]
    pub fn corner_lg(&self) -> egui::CornerRadius {
        egui::CornerRadius::same(self.radius_lg)
    }

    /// 导航项/普通按钮圆角。
    #[must_use]
    pub fn corner_md(&self) -> egui::CornerRadius {
        egui::CornerRadius::same(self.radius_md)
    }

    /// 小按钮圆角。
    #[must_use]
    pub fn corner_sm(&self) -> egui::CornerRadius {
        egui::CornerRadius::same(self.radius_sm)
    }

    /// 半透明卡片底色（背景图透出；深/浅显式 token）。
    #[must_use]
    pub fn translucent_card(&self) -> egui::Color32 {
        self.palette.panel_translucent
    }

    /// 半透明侧栏底色（背景图透出）。
    #[must_use]
    pub fn translucent_panel(&self) -> egui::Color32 {
        self.palette.panel_sidebar_translucent
    }

    /// 标题栏底色（3FUI 不透明；inactive 由页面按窗口焦点选择 `titlebar_inactive`）。
    #[must_use]
    pub fn translucent_titlebar(&self) -> egui::Color32 {
        self.palette.titlebar
    }

    /// 应用全局 egui 样式与 UI 缩放。
    ///
    /// - `scale`：全局缩放（设置「界面显示 → UI 缩放」，1.0 = 100%），
    ///   通过 egui 的 zoom factor 实现（不手工乘每个字号，DPI 交给 egui）；
    /// - 字体族由 [`install_fonts`] 安装（捆绑 HarmonyOS Sans SC，可叠加设置「全局字体」）；
    /// - 同时把主题写入 egui Context 的临时数据，页面/控件可用 [`current`] 读取。
    pub fn apply(&self, ctx: &egui::Context, scale: f32) {
        let scale = sanitize_scale(scale);
        // 缩放不变量：关闭 egui 自带的 Cmd/Ctrl + ±/0 键盘缩放，避免绕过设置与窗口缩放
        // 协调器（缩放只经设置滑块提交 → state.scale → Theme::apply）。每次应用主题都恢复
        // 该不变量，防止运行时被其它代码重新打开。
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        if (ctx.zoom_factor() - scale).abs() > f32::EPSILON {
            ctx.set_zoom_factor(scale);
        }

        set_current(ctx, *self);
        // 让 `ctx.theme()` 与调色板一致（System 的解析已在 for_mode_* 完成）。
        ctx.set_theme(if self.is_light() {
            egui::ThemePreference::Light
        } else {
            egui::ThemePreference::Dark
        });
        let theme = *self;
        ctx.all_styles_mut(move |style| {
            theme.apply_to_style(style);
        });
    }

    /// 把主题写进单个 [`egui::Style`]（供 [`Theme::apply`] 与测试使用）。
    pub fn apply_to_style(&self, style: &mut egui::Style) {
        style.override_font_id = None;
        style.override_text_style = None;

        style.text_styles = [
            (
                egui::TextStyle::Heading,
                egui::FontId::proportional(self.font_heading),
            ),
            (
                egui::TextStyle::Body,
                egui::FontId::proportional(self.font_body),
            ),
            (
                egui::TextStyle::Button,
                egui::FontId::proportional(self.font_button),
            ),
            (
                egui::TextStyle::Small,
                egui::FontId::proportional(self.font_small),
            ),
            (
                egui::TextStyle::Monospace,
                egui::FontId::monospace(self.font_mono),
            ),
        ]
        .into();

        // ---- 间距与控件尺寸 ----
        let spacing = &mut style.spacing;
        spacing.item_spacing = egui::vec2(8.0, 6.0);
        spacing.window_margin = egui::Margin::same(10);
        // Tooltip padding 10；egui 弹层统一使用 menu_margin（下拉同 token 10）。
        spacing.menu_margin = egui::Margin::same(self.tooltip_padding as i8);
        spacing.button_padding = egui::vec2(10.0, 5.0);
        spacing.interact_size = egui::vec2(64.0, self.control_height);
        spacing.slider_width = 140.0;
        spacing.slider_rail_height = self.slider_rail_height;
        spacing.combo_width = 160.0;
        spacing.text_edit_width = 220.0;
        spacing.indent = 16.0;
        spacing.extra_text_line_spacing = 2.0;
        spacing.tooltip_width = self.tooltip_max_width;
        spacing.icon_width = self.checkbox_size;
        spacing.icon_width_inner = (self.checkbox_size - 4.0).max(8.0);
        spacing.icon_spacing = 8.0;
        spacing.scroll = egui::style::ScrollStyle::solid();
        spacing.scroll.bar_width = self.scrollbar_width;
        spacing.scroll.handle_min_length = self.scrollbar_min_thumb;
        spacing.scroll.bar_inner_margin = SCROLLBAR_CONTENT_MARGIN;
        spacing.scroll.bar_outer_margin = 0.0;

        style.interaction.tooltip_delay = self.tooltip_delay;
        style.interaction.show_tooltips_only_when_still = true;
        style.animation_time = if self.animations {
            // egui 的控件动画时基取 hover token（3FUI `ModernComboBox.vb:1093` = 200ms）；
            // 浮层出入场另有 animation_open(180ms)/close(120ms)，见 。
            self.animation_hover
        } else {
            0.0
        };

        // ---- 颜色 ----
        let visuals = &mut style.visuals;
        visuals.dark_mode = !self.is_light();
        visuals.override_text_color = Some(self.text);
        visuals.panel_fill = self.bg;
        visuals.window_fill = self.dropdown_bg;
        // 窗口/弹层边框 token（LakeUI 默认 BorderColor #3C；浅色按边框规则 #707070）。
        visuals.window_stroke = egui::Stroke::new(self.tooltip_border_width, self.window_border);
        visuals.window_corner_radius = egui::CornerRadius::same(self.radius_dialog);
        // Tooltip radius 0；egui 弹层共用 menu_corner_radius（下拉也使用 0）。
        visuals.menu_corner_radius = egui::CornerRadius::ZERO;
        visuals.extreme_bg_color = self.control_surface;
        visuals.text_edit_bg_color = Some(self.input_bg);
        visuals.faint_bg_color = self.faint_bg;
        visuals.code_bg_color = self.code_bg;
        visuals.hyperlink_color = self.link;
        visuals.warn_fg_color = self.warning;
        visuals.error_fg_color = self.error;
        visuals.weak_text_color = Some(self.watermark);
        visuals.selection.bg_fill = self.text_selection_bg;
        visuals.selection.stroke = egui::Stroke::new(1.0, self.accent);
        visuals.window_highlight_topmost = false;
        // 3FUI 滑条填充为全透明（slider_fill=#00FFFFFF），不画 trailing fill。
        visuals.slider_trailing_fill = false;
        visuals.handle_shape = egui::style::HandleShape::Circle;
        visuals.window_shadow = epaint_shadow([0, 6], 18, 0, self.shadow_window);
        visuals.popup_shadow = epaint_shadow([0, 4], 14, 0, self.shadow_popup);

        let radius = self.corner_lg();
        let widgets = &mut visuals.widgets;
        widgets.noninteractive = egui::style::WidgetVisuals {
            bg_fill: self.panel,
            weak_bg_fill: egui::Color32::TRANSPARENT,
            bg_stroke: egui::Stroke::new(1.0, self.window_border),
            corner_radius: radius,
            fg_stroke: egui::Stroke::new(1.0, self.text_secondary),
            expansion: 0.0,
        };
        widgets.inactive = egui::style::WidgetVisuals {
            // 滚动条滑块 / 滑条轨道 / 默认复选框底（自绘控件另取 token）。
            bg_fill: self.scrollbar_thumb,
            weak_bg_fill: self.control_surface,
            bg_stroke: egui::Stroke::NONE,
            corner_radius: radius,
            fg_stroke: egui::Stroke::new(1.0, self.button_text),
            expansion: 0.0,
        };
        widgets.hovered = egui::style::WidgetVisuals {
            bg_fill: self.scrollbar_thumb_hover,
            weak_bg_fill: self.control_surface_hover,
            bg_stroke: egui::Stroke::NONE,
            corner_radius: radius,
            fg_stroke: egui::Stroke::new(1.0, self.button_text),
            expansion: 0.0,
        };
        widgets.active = egui::style::WidgetVisuals {
            bg_fill: self.slider_thumb,
            weak_bg_fill: self.control_surface_pressed,
            bg_stroke: egui::Stroke::NONE,
            corner_radius: radius,
            fg_stroke: egui::Stroke::new(1.0, self.button_text),
            expansion: 0.0,
        };
        widgets.open = widgets.active;
    }
}

/// epaint 阴影常量。
fn epaint_shadow(
    offset: [i8; 2],
    blur: u8,
    spread: u8,
    color: egui::Color32,
) -> egui::epaint::Shadow {
    egui::epaint::Shadow {
        offset,
        blur,
        spread,
        color,
    }
}

/// 主题在 egui Context 临时数据中的键。
fn context_theme_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-theme")
}

/// 把主题写入 egui Context（页面/控件通过 [`current`] 读取）。
pub fn set_current(ctx: &egui::Context, theme: Theme) {
    ctx.data_mut(|data| data.insert_temp(context_theme_id(), theme));
}

/// 读取当前主题；尚未通过 [`set_current`]/[`Theme::apply`] 设置时返回默认暗色主题。
#[must_use]
pub fn current(ctx: &egui::Context) -> Theme {
    ctx.data(|data| data.get_temp::<Theme>(context_theme_id()))
        .unwrap_or_else(Theme::dark)
}

/// 校验 UI 缩放（非法值回退 1.0，合理范围 0.75..=2.0）。
#[must_use]
pub fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.75, 2.0)
    } else {
        1.0
    }
}

/// 捆绑中文字体在 egui 字体表中的名字（HarmonyOS Sans SC Regular）。
pub const BUNDLED_FONT_NAME: &str = "harmonyos-sans-sc";

/// 设置中自定义字体族在 egui 字体表中的名字。
pub const SETTINGS_FONT_NAME: &str = "ffmpegfreeui-rs-settings-font";

/// 捆绑中文字体文件（与 `app` 启动时安装的是同一份）。
const BUNDLED_FONT_BYTES: &[u8] =
    include_bytes!("../../../assets/fonts/HarmonyOS_Sans_SC_Regular.ttf");

/// 系统字体加载结果（字体文件内容 + 选中的字体面索引）。
#[derive(Debug)]
struct SystemFont {
    /// 字体文件字节（TTF/OTF/TTC）。
    bytes: Vec<u8>,
    /// epaint `FontData::index`：TTC/OTC 的字体面索引，普通字体为 0。
    face_index: u32,
}

/// `fc-match` 的匹配结果（解析自 `-f "%{family}\t%{file}\t%{index}\t%{fontformat}"`）。
///
/// 仅 Linux 的 fontconfig 路径使用：非 Linux 不加载系统字体（保留捆绑字体），
/// 这些辅助函数在该平台没有调用点，按平台门控而不是 `allow(dead_code)` 掩盖。
#[cfg(target_os = "linux")]
#[derive(Debug, Default, PartialEq, Eq)]
struct FcMatch {
    /// 逗号分隔的字体族名列表。
    families: String,
    /// 字体文件路径。
    file: String,
    /// fontconfig 索引编码（字体面索引在**高 16 位**，例如 262146 = 0x0004_0002 → 面 4）。
    index: u32,
    /// 字体格式（如 `TrueType` / `CFF` / `Windows FNT`）。
    font_format: String,
}

/// fontconfig 索引 → epaint `FontData::index`。
///
/// fontconfig 把 TTC/OTC 的字体面索引编码在高 16 位（真实样本：Noto Sans CJK SC
/// `index=262146=0x0004_0002` → 面 4）；非集合字体（<= 0xFFFF）一律使用面 0。
#[cfg(target_os = "linux")]
fn decode_ttc_index(fontconfig_index: u32) -> u32 {
    if fontconfig_index > 0xFFFF {
        fontconfig_index >> 16
    } else {
        0
    }
}

/// fontconfig `%{fontformat}` 是否为 epaint 可解析的 sfnt 格式。
///
/// `fc-match` 可能把民族名匹配到 `.fon`（`Windows FNT`）等非 sfnt 字体
/// 直接交给 epaint 会在 `Family::new` 里 `panic!("Error parsing ... TTF/OTF font file")`。
#[cfg(target_os = "linux")]
fn font_format_supported(font_format: &str) -> bool {
    let format = font_format.to_ascii_lowercase();
    ["truetype", "cff", "opentype"]
        .iter()
        .any(|kind| format.contains(kind))
}

/// 字体文件 magic 是否为 sfnt 家族（TTF/OTF/TTC）。
#[cfg(target_os = "linux")]
fn font_magic_supported(bytes: &[u8]) -> bool {
    let Some(magic) = bytes.get(..4) else {
        return false;
    };
    magic == b"\x00\x01\x00\x00".as_slice()
        || magic == b"OTTO".as_slice()
        || magic == b"true".as_slice()
        || magic == b"ttcf".as_slice()
}

/// 字体格式与文件 magic 是否都受支持（两者都满足才允许交给 epaint）。
#[cfg(target_os = "linux")]
fn font_is_supported(bytes: &[u8], font_format: &str) -> bool {
    font_format_supported(font_format) && font_magic_supported(bytes)
}

/// 从 `fc-match` 输出解析匹配结果；字段缺失/异常时返回 `None`。
#[cfg(target_os = "linux")]
fn parse_fc_match(output: &str) -> Option<FcMatch> {
    let line = output.lines().find(|line| !line.trim().is_empty())?;
    let mut fields = line.split('\t');
    let families = fields.next()?.trim().to_owned();
    let file = fields.next()?.trim().to_owned();
    let index = fields
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let font_format = fields.next().map(str::trim).unwrap_or("").to_owned();
    if families.is_empty() || file.is_empty() {
        return None;
    }
    Some(FcMatch {
        families,
        file,
        index,
        font_format,
    })
}

/// 匹配结果的字体族列表是否确实包含用户请求的族名（忽略大小写）。
///
/// `fc-match` 即使族名不存在也会返回「最接近」的字体，必须核对，避免静默替换成别的字体。
#[cfg(target_os = "linux")]
fn family_matches(matched_families: &str, requested: &str) -> bool {
    let requested = requested.trim().to_lowercase();
    matched_families
        .split(',')
        .any(|name| name.trim().to_lowercase() == requested)
}

/// 读取大端 `u32`（越界返回 `None`）。
#[cfg(target_os = "linux")]
fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let chunk = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
}

/// 校验单个 sfnt 字体面（TTF/OTF 表目录）是否落在文件内。
#[cfg(target_os = "linux")]
fn validate_sfnt_face(bytes: &[u8], face_offset: usize) -> bool {
    let Some(header) = bytes.get(face_offset..face_offset.saturating_add(12)) else {
        return false;
    };
    let version = &header[..4];
    let sfnt_ok = version == b"\x00\x01\x00\x00".as_slice()
        || version == b"OTTO".as_slice()
        || version == b"true".as_slice();
    if !sfnt_ok {
        return false;
    }
    let num_tables = u16::from_be_bytes([header[4], header[5]]) as usize;
    if num_tables == 0 || num_tables > 4096 {
        return false;
    }
    face_offset
        .checked_add(12)
        .and_then(|base| base.checked_add(num_tables.checked_mul(16)?))
        .is_some_and(|end| end <= bytes.len())
}

/// 校验字体文件并返回 epaint `FontData::index`（TTC 集合的字体面索引）。
///
/// TTC/OTC 会校验面索引是否越界、面偏移是否落在文件内；校验失败返回 `None`，
/// 由调用方回退捆绑字体（绝不把不可解析的字体交给 epaint）。
#[cfg(target_os = "linux")]
fn font_face_index(bytes: &[u8], fontconfig_index: u32) -> Option<u32> {
    let face = decode_ttc_index(fontconfig_index);
    if bytes.get(..4) == Some(b"ttcf".as_slice()) {
        let num_fonts = read_be_u32(bytes, 4)?;
        if face >= num_fonts {
            return None;
        }
        let offset_pos = 12usize.checked_add((face as usize).checked_mul(4)?)?;
        let face_offset = read_be_u32(bytes, offset_pos)? as usize;
        validate_sfnt_face(bytes, face_offset).then_some(face)
    } else {
        if face != 0 {
            return None;
        }
        validate_sfnt_face(bytes, 0).then_some(0)
    }
}

/// 读取并校验一个字体文件；无效/不支持的字体会返回 `None`。
#[cfg(target_os = "linux")]
fn load_font_file(
    path: &std::path::Path,
    font_format: &str,
    fontconfig_index: u32,
) -> Option<SystemFont> {
    if !path.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok().filter(|bytes| !bytes.is_empty())?;
    if !font_is_supported(&bytes, font_format) {
        return None;
    }
    let face_index = font_face_index(&bytes, fontconfig_index)?;
    Some(SystemFont { bytes, face_index })
}

/// 安装界面字体：捆绑 HarmonyOS Sans SC + 可选的系统字体族（设置「全局字体」）。
///
/// 对齐 3FUI `功能/字体控制.vb:3-8` 的「即时应用全部控件字体」：用户修改字体后
/// 重新调用本函数即可让整个界面立即换字体（3FUI `Form_v6_设置_界面显示.vb:29-31`）。
///
/// - `family` 为空 → 仅使用捆绑字体（原版无微软雅黑时的回退行为）；
/// - `family` 非空 → 通过 fontconfig 解析该字体族并放在首选，捆绑字体作为中文回退；
///   字体格式/文件 magic/TTC 面索引任一不合法时静默回退捆绑字体（不 panic、不写坏设置）。
pub fn install_fonts(ctx: &egui::Context, family: &str) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        BUNDLED_FONT_NAME.to_owned(),
        std::sync::Arc::new(egui::FontData::from_static(BUNDLED_FONT_BYTES)),
    );

    let mut proportional = Vec::new();
    let mut extra_fallbacks = Vec::new();
    if let Some(system_font) = load_system_font(family) {
        let mut data = egui::FontData::from_owned(system_font.bytes);
        data.index = system_font.face_index;
        fonts
            .font_data
            .insert(SETTINGS_FONT_NAME.to_owned(), std::sync::Arc::new(data));
        proportional.push(SETTINGS_FONT_NAME.to_owned());
        extra_fallbacks.push(SETTINGS_FONT_NAME.to_owned());
    }
    proportional.push(BUNDLED_FONT_NAME.to_owned());
    extra_fallbacks.push(BUNDLED_FONT_NAME.to_owned());

    let families = &mut fonts.families;
    let proportional_family = families.entry(egui::FontFamily::Proportional).or_default();
    // 倒序 insert(0)，得到 [用户字体?, 捆绑字体, egui 默认字体...] 的优先级。
    for name in proportional.into_iter().rev() {
        proportional_family.insert(0, name);
    }
    // 等宽族把中文字体放末尾，避免覆盖拉丁等宽字形。
    families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .extend(extra_fallbacks);
    ctx.set_fonts(fonts);
}

/// 按字体族名从系统字体（fontconfig）解析字体文件。
///
/// - Linux：`fc-match` 同时取族名/文件/索引/格式，只有族名确实匹配、格式为
///   TrueType/CFF/OpenType 且文件 magic/TTC 面索引校验通过时才使用；
/// - 其他平台：暂不支持系统字体加载（回退捆绑字体；平台差异记录见报告）。
#[cfg(target_os = "linux")]
fn load_system_font(family: &str) -> Option<SystemFont> {
    let family = family.trim();
    if family.is_empty() {
        return None;
    }
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{family}\t%{file}\t%{index}\t%{fontformat}\n"])
        .arg(family)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let matched = parse_fc_match(&text)?;
    if !family_matches(&matched.families, family) {
        return None;
    }
    load_font_file(
        std::path::Path::new(&matched.file),
        &matched.font_format,
        matched.index,
    )
}

/// 非 Linux 平台的系统字体加载占位（回退捆绑字体）。
#[cfg(not(target_os = "linux"))]
fn load_system_font(_family: &str) -> Option<SystemFont> {
    None
}

/// 应用默认暗色主题，`scale` 为全局 UI 缩放。
pub fn apply(ctx: &egui::Context, scale: f32) {
    Theme::dark().apply(ctx, scale);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 安装字体后跑一帧，读取 egui 实际使用的字体定义。
    fn font_definitions_after_install(family: &str) -> egui::FontDefinitions {
        let ctx = egui::Context::default();
        install_fonts(&ctx, family);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("字体测试");
        });
        // 测试里没有真实后端消费纹理增量；显式清理，避免 epaint 的 drop 断言。
        output.textures_delta.clear();
        ctx.fonts(|fonts| fonts.definitions().clone())
    }

    #[test]
    fn install_fonts_puts_bundled_chinese_font_first() {
        // 空字体设置 = 使用捆绑的 HarmonyOS Sans SC（3FUI 无微软雅黑时回退默认字体）。
        let definitions = font_definitions_after_install("");
        let proportional = definitions
            .families
            .get(&egui::FontFamily::Proportional)
            .expect("Proportional 字体族");
        assert_eq!(
            proportional.first().map(String::as_str),
            Some(BUNDLED_FONT_NAME),
            "捆绑中文字体应为主字体"
        );
        assert!(definitions.font_data.contains_key(BUNDLED_FONT_NAME));
    }

    #[test]
    fn install_fonts_falls_back_to_bundled_for_unknown_family() {
        // 找不到系统字体族时不 panic，回退捆绑字体（字体设置不能只保存不生效）。
        let definitions = font_definitions_after_install("__ffmpegfreeui_rs_no_such_font_family__");
        let proportional = definitions
            .families
            .get(&egui::FontFamily::Proportional)
            .expect("Proportional 字体族");
        assert_eq!(
            proportional.first().map(String::as_str),
            Some(BUNDLED_FONT_NAME)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn load_system_font_ignores_empty_and_unknown_family() {
        assert!(load_system_font("").is_none());
        assert!(load_system_font("   ").is_none());
        assert!(load_system_font("__ffmpegfreeui_rs_no_such_font_family__").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn decode_ttc_index_uses_high_word() {
        // fontconfig 索引编码 = 字体面索引 << 16（真实样本 262146 = 面 4）。
        assert_eq!(decode_ttc_index(0), 0);
        assert_eq!(decode_ttc_index(1), 0);
        assert_eq!(decode_ttc_index(0xFFFF), 0);
        assert_eq!(decode_ttc_index(262146), 4);
        assert_eq!(decode_ttc_index(0x0001_0000), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn font_is_supported_requires_sfnt_format_and_magic() {
        let ttf = b"\x00\x01\x00\x00....".as_slice();
        let otf = b"OTTO....".as_slice();
        assert!(font_is_supported(ttf, "TrueType"));
        assert!(font_is_supported(otf, "CFF"));
        assert!(font_is_supported(otf, "OpenType"));
        // Windows FNT/Type1 等非 sfnt 格式必须拒绝，否则 epaint 解析 panic。
        assert!(!font_is_supported(ttf, "Windows FNT"));
        assert!(!font_is_supported(ttf, "Type 1"));
        assert!(!font_is_supported(b"MZ\x90\x00....".as_slice(), "TrueType"));
        assert!(!font_is_supported(b"", "TrueType"));
        assert!(!font_is_supported(ttf, ""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn font_face_index_validates_ttc_bounds() {
        // 最小 TTC：2 个字体面，面 0 @20、面 1 @48（每面 = 12 字节 sfnt 头 + 1 张表 16 字节）。
        let mut bytes = vec![0u8; 76];
        bytes[..4].copy_from_slice(b"ttcf");
        bytes[4..8].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&2u32.to_be_bytes());
        bytes[12..16].copy_from_slice(&20u32.to_be_bytes());
        bytes[16..20].copy_from_slice(&48u32.to_be_bytes());
        for offset in [20usize, 48usize] {
            bytes[offset..offset + 4].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
            bytes[offset + 4..offset + 6].copy_from_slice(&1u16.to_be_bytes());
        }
        assert_eq!(font_face_index(&bytes, 0), Some(0));
        assert_eq!(font_face_index(&bytes, 0x0001_0000), Some(1));
        // 面索引越界 → None（回退捆绑字体）。
        assert_eq!(font_face_index(&bytes, 0x0002_0000), None);
        // 面偏移越界 → None。
        bytes[16..20].copy_from_slice(&1000u32.to_be_bytes());
        assert_eq!(font_face_index(&bytes, 0x0001_0000), None);
        // 非 TTC 字体只接受面 0，带面索引直接拒绝。
        let mut ttf = vec![0u8; 28];
        ttf[..4].copy_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        ttf[4..6].copy_from_slice(&1u16.to_be_bytes());
        assert_eq!(font_face_index(&ttf, 0), Some(0));
        assert_eq!(font_face_index(&ttf, 0x0001_0000), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn invalid_font_file_falls_back_without_panic() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-font-load-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("创建字体测试目录");
        let bogus = dir.join("bogus.ttf");
        std::fs::write(&bogus, b"not a font").expect("写无效字体");
        assert!(load_font_file(&bogus, "TrueType", 0).is_none());
        assert!(load_font_file(&dir.join("missing.ttf"), "TrueType", 0).is_none());
        // 声明为 Windows FNT 的 .fon（头部 MZ）必须在读入/交给 epaint 前拒绝。
        let fnt = dir.join("bogus.fon");
        std::fs::write(&fnt, b"MZ\x90\x00\x03\x00").expect("写无效 FNT");
        assert!(load_font_file(&fnt, "Windows FNT", 3).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 真实 Noto Sans CJK TTC（本机路径；测试环境无该文件则跳过）。
    #[cfg(target_os = "linux")]
    const REAL_CJK_TTC: &str = "/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJK-VF.ttc";
    /// 真实 Windows FNT 字体（本机 'Terminal' 族匹配到的 .fon；无该文件则跳过）。
    #[cfg(target_os = "linux")]
    const REAL_FNT_FONT: &str = "/usr/local/share/fonts/windows/app775.fon";

    #[cfg(target_os = "linux")]
    #[test]
    fn real_ttc_cjk_font_loads_with_face_index_without_panic() {
        let path = std::path::Path::new(REAL_CJK_TTC);
        if !path.is_file() {
            eprintln!("跳过：本机无 {REAL_CJK_TTC}");
            return;
        }
        // 真实 fontconfig 编码：Noto Sans CJK SC = 262146 = 0x0004_0002 → 面 4。
        let loaded = load_font_file(path, "CFF", 262146).expect("真实 Noto Sans CJK TTC 应可加载");
        assert_eq!(loaded.face_index, 4);
        // 安装后渲染一帧中文：该字体面必须能被 epaint 解析（不 panic）。
        let ctx = egui::Context::default();
        install_fonts(&ctx, "Noto Sans CJK SC");
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.label("中文正常");
        });
        output.textures_delta.clear();
        if let Some(system) = load_system_font("Noto Sans CJK SC") {
            assert_eq!(system.face_index, 4);
            // 系统字体应真正被安装为首选（而不是静默回退），证明 TTC 面索引路径可用。
            let definitions = ctx.fonts(|fonts| fonts.definitions().clone());
            let proportional = definitions
                .families
                .get(&egui::FontFamily::Proportional)
                .expect("Proportional 字体族");
            assert_eq!(
                proportional.first().map(String::as_str),
                Some(SETTINGS_FONT_NAME),
                "Noto Sans CJK SC 的 TTC 面应作为首选字体安装"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_windows_fnt_font_is_rejected_and_falls_back() {
        let path = std::path::Path::new(REAL_FNT_FONT);
        if !path.is_file() {
            eprintln!("跳过：本机无 {REAL_FNT_FONT}");
            return;
        }
        // 回归：'Terminal' 会被 fc-match 匹配到 .fon（Windows FNT）
        // 必须识别格式/魔法后回退捆绑字体，不得把 FNT 交给 epaint 导致 panic。
        let definitions = font_definitions_after_install("Terminal");
        let proportional = definitions
            .families
            .get(&egui::FontFamily::Proportional)
            .expect("Proportional 字体族");
        assert_eq!(
            proportional.first().map(String::as_str),
            Some(BUNDLED_FONT_NAME),
            "非 sfnt 字体（Windows FNT）必须回退捆绑字体"
        );
        let bytes = std::fs::read(path).expect("读取真实 .fon");
        assert!(!font_is_supported(&bytes, "Windows FNT"));
        assert!(load_font_file(path, "Windows FNT", 3).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_fc_match_reads_family_file_index_and_format() {
        let parsed = parse_fc_match("Noto Sans CJK SC\t/usr/share/fonts/x.ttc\t262146\tCFF\n")
            .expect("解析 fc-match 输出");
        assert_eq!(parsed.families, "Noto Sans CJK SC");
        assert_eq!(parsed.file, "/usr/share/fonts/x.ttc");
        assert_eq!(parsed.index, 262146);
        assert_eq!(parsed.font_format, "CFF");
        assert!(family_matches(&parsed.families, "noto sans cjk sc"));
        assert!(!family_matches(&parsed.families, "DejaVu Sans"));
        // 缺字段/空输出 → None。
        assert!(parse_fc_match("").is_none());
        assert!(parse_fc_match("\t\t\n").is_none());
        // 缺 index/fontformat 时 index 默认 0、格式为空。
        let minimal = parse_fc_match("Sans\t/sans.ttf\n").expect("解析两字段输出");
        assert_eq!(minimal.index, 0);
        assert!(minimal.font_format.is_empty());
    }

    #[test]
    fn dark_theme_has_3fui_tokens() {
        let theme = Theme::dark();
        assert_eq!(theme.bg, egui::Color32::from_rgb(0x18, 0x18, 0x18));
        assert_eq!(theme.panel, egui::Color32::from_rgb(0x24, 0x24, 0x24));
        assert_eq!(theme.titlebar_height, 42.0);
        assert_eq!(theme.sidebar_width, 200.0);
        assert_eq!(theme.page_padding, 20.0);
        assert_eq!(theme.row_height, 42.0);
        assert_eq!(theme.control_height, 30.0);
        assert_eq!(theme.button_height, 32.0);
        assert_eq!(theme.radius_lg, 10);
        assert_eq!(theme.radius_md, 6);
        assert_eq!(theme.error, egui::Color32::from_rgb(0xE0, 0x70, 0x70));
        assert_eq!(theme.accent, egui::Color32::from_rgb(0x1E, 0x90, 0xFF));
    }

    #[test]
    fn dark_control_tokens_match_3fui_reference_spec() {
        let theme = Theme::dark();
        // 壳体：一级 #303030、二级 #242424、画布 #181818 均为不透明实色。
        assert_eq!(
            theme.bg_nav_primary,
            egui::Color32::from_rgb(0x30, 0x30, 0x30)
        );
        assert_eq!(
            theme.bg_nav_secondary,
            egui::Color32::from_rgb(0x24, 0x24, 0x24)
        );
        assert_eq!(theme.bg, egui::Color32::from_rgb(0x18, 0x18, 0x18));
        assert_eq!(theme.bg_nav_primary.a(), 255);
        assert_eq!(theme.bg_nav_secondary.a(), 255);
        assert_eq!(theme.bg.a(), 255);

        // 灰表面：220 灰 α40/60/80（overlay token），普通输入无常态边框、focus 白 α80。
        assert_eq!(
            theme.input_bg,
            egui::Color32::from_rgba_unmultiplied(220, 220, 220, 40)
        );
        assert_eq!(theme.input_border, egui::Color32::TRANSPARENT);
        assert_eq!(
            theme.input_border_focus,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 80)
        );
        assert_eq!(
            theme.placeholder,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 120)
        );

        // 导航 hover/selected：200 灰 α40/80，叠底后为 #606060 / #585858。
        assert_eq!(
            theme.tab_item_hover_bg,
            egui::Color32::from_rgba_unmultiplied(200, 200, 200, 40)
        );
        assert_eq!(
            theme.tab_item_selected_bg,
            egui::Color32::from_rgba_unmultiplied(200, 200, 200, 80)
        );
        assert_eq!(
            theme.tab_indicator,
            egui::Color32::from_rgb(0x1E, 0x90, 0xFF)
        );
        assert_eq!(theme.tab_indicator_width, 3.0);
        assert_eq!(theme.tab_indicator_padding, 6.0);

        // Checkbox：22、圆角 5、未选灰 α40 + 可辨轮廓、hover α60、pressed α80、
        // 选中 OliveDrab、白勾。
        assert_eq!(theme.checkbox_size, 22.0);
        assert_eq!(theme.checkbox_radius, 5);
        assert_eq!(
            theme.checkbox_bg,
            egui::Color32::from_rgba_unmultiplied(220, 220, 220, 40)
        );
        assert_eq!(
            theme.checkbox_bg_checked,
            egui::Color32::from_rgb(0x6B, 0x8E, 0x23)
        );
        assert_eq!(theme.checkbox_check, egui::Color32::WHITE);
        assert_eq!(
            theme.checkbox_border,
            egui::Color32::from_rgb(0xA8, 0xA8, 0xA8)
        );
        assert_eq!(
            theme.checkbox_pressed_bg,
            egui::Color32::from_rgba_unmultiplied(220, 220, 220, 80)
        );

        // BooleanSwitch：55×32、关灰 α40、开 MediumSlateBlue、knob #DCDCDC、padding 4。
        assert_eq!((theme.switch_width, theme.switch_height), (55.0, 32.0));
        assert_eq!(theme.switch_thumb_margin, 4.0);
        assert_eq!(
            theme.switch_track_off,
            egui::Color32::from_rgba_unmultiplied(220, 220, 220, 40)
        );
        assert_eq!(
            theme.switch_track_on,
            egui::Color32::from_rgb(0x7B, 0x68, 0xEE)
        );
        assert_eq!(
            theme.switch_thumb,
            egui::Color32::from_rgb(0xDC, 0xDC, 0xDC)
        );

        // 滑块默认把手 38×28 圆角 4；轨道 6px 白 α120，无 trailing fill。
        assert_eq!(
            (theme.slider_thumb_width, theme.slider_thumb_height),
            (38.0, 28.0)
        );
        assert_eq!(theme.slider_thumb_radius, 4);
        assert_eq!(theme.slider_rail_height, 6.0);
        assert_eq!(
            theme.slider_track,
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 120)
        );
        assert_eq!(theme.slider_fill, egui::Color32::TRANSPARENT);
        assert_eq!(
            theme.slider_thumb_gamma,
            egui::Color32::from_rgb(0x93, 0x70, 0xDB)
        );
        assert_eq!(
            theme.slider_thumb_saturation,
            egui::Color32::from_rgb(0x64, 0x95, 0xED)
        );
        assert_eq!(
            theme.slider_thumb_contrast,
            egui::Color32::from_rgb(0x6B, 0x8E, 0x23)
        );
        // 深色滑块把手改用白字 ≥4.5:1 的深色填充（悬停 +5% 白、按下 -10% 黑）。
        assert_eq!(
            theme.slider_tone_red,
            egui::Color32::from_rgb(0xA1, 0x3F, 0x3F)
        );
        assert_eq!(
            theme.slider_tone_olive,
            egui::Color32::from_rgb(0x56, 0x73, 0x1D)
        );
        assert_eq!(
            theme.slider_tone_blue,
            egui::Color32::from_rgb(0x3A, 0x68, 0xA8)
        );
        assert_eq!(
            theme.slider_tone_purple,
            egui::Color32::from_rgb(0x6B, 0x43, 0xB3)
        );
    }

    #[test]
    fn dark_palette_key_tokens_match_3fui_snapshot() {
        let theme = Theme::dark();
        assert_eq!(theme.bg, egui::Color32::from_rgb(0x18, 0x18, 0x18));
        assert_eq!(theme.panel, egui::Color32::from_rgb(0x24, 0x24, 0x24));
        assert_eq!(theme.titlebar, egui::Color32::from_rgb(0x30, 0x30, 0x30));
        assert_eq!(theme.card, egui::Color32::from_rgb(0x2C, 0x2C, 0x2C));
        assert_eq!(theme.border, egui::Color32::from_rgb(0x46, 0x46, 0x46));
        assert_eq!(theme.text, egui::Color32::from_rgb(0xC0, 0xC0, 0xC0));
        assert_eq!(theme.accent, egui::Color32::from_rgb(0x1E, 0x90, 0xFF));
        assert_eq!(
            theme.input_bg,
            egui::Color32::from_rgba_unmultiplied(220, 220, 220, 40)
        );
        assert_eq!(theme.input_border, egui::Color32::TRANSPARENT);
        assert_eq!(theme.tooltip_bg, egui::Color32::from_rgb(0x32, 0x32, 0x32));
        assert_eq!(
            theme.modal_backdrop,
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 180)
        );
        assert_eq!(theme.danger, egui::Color32::from_rgb(0xCD, 0x5C, 0x5C));
        assert_eq!(theme.log_error, egui::Color32::from_rgb(0xE0, 0x70, 0x70));
        assert_eq!(
            theme.text_selection_bg,
            egui::Color32::from_rgba_unmultiplied(0xDC, 0xDC, 0xDC, 40)
        );
        assert_eq!(theme.image_dim.a(), 110);
        assert_eq!(
            theme.chart_series()[0],
            egui::Color32::from_rgb(0xE6, 0xE6, 0xE6)
        );
        assert_eq!(theme.chart_line_width, 1.0);
        assert!(!theme.is_light());
    }

    #[test]
    fn light_palette_key_tokens_match_lakeui_table() {
        let theme = Theme::light();
        assert!(theme.is_light());
        assert_eq!(theme.bg, egui::Color32::from_rgb(0xFF, 0xFF, 0xFF));
        assert_eq!(
            theme.bg_nav_primary,
            egui::Color32::from_rgb(0xDC, 0xEA, 0xF7)
        );
        assert_eq!(theme.panel, egui::Color32::from_rgb(0xEC, 0xF3, 0xFA));
        assert_eq!(theme.card, egui::Color32::from_rgb(0xDC, 0xEA, 0xF7));
        assert_eq!(theme.titlebar, egui::Color32::from_rgb(0xDC, 0xEA, 0xF7));
        assert_eq!(theme.border, egui::Color32::from_rgb(0x70, 0x70, 0x70));
        assert_eq!(theme.text, egui::Color32::from_rgb(0x37, 0x37, 0x37));
        assert_eq!(theme.widget_bg, egui::Color32::from_rgb(0xF1, 0xF7, 0xFC));
        assert_eq!(theme.accent, egui::Color32::from_rgb(0x00, 0x5F, 0xB8));
        assert_eq!(
            theme.tab_indicator,
            egui::Color32::from_rgb(0x0F, 0x7C, 0x8C)
        );
        assert_eq!(theme.danger, egui::Color32::from_rgb(0xB4, 0x50, 0x50));
        assert_eq!(
            theme.text_selection_bg,
            egui::Color32::from_rgba_unmultiplied(70, 150, 220, 100)
        );
        assert_eq!(
            theme.modal_backdrop,
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 48)
        );
        assert_eq!(theme.image_dim.a(), 40);
        assert_eq!(theme.tooltip_bg, egui::Color32::from_white_alpha(220));
        assert_eq!(
            theme.chart_series()[0],
            egui::Color32::from_rgb(0x00, 0x5E, 0xB8)
        );
        assert_eq!(theme.log_error, egui::Color32::from_rgb(0xA3, 0x26, 0x1E));
        assert_eq!(theme.chart_line_width, 2.0);
    }

    #[test]
    fn nav_selected_fill_matches_3fui_tab_item_selected_back_color() {
        // 3FUI FormMain/参数面板/设置/集成工具 Designer 均覆盖
        // `TabItemSelectedBackColor = Color.FromArgb(80,200,200,200)`（#50C8C8C8，非 LakeUI 默认
        // #FF505050），深浅色主题一致；导航项选中填充使用该 token。
        let expected = egui::Color32::from_rgba_unmultiplied(200, 200, 200, 80);
        assert_eq!(DARK.tab_item_selected_bg, expected);
        assert_eq!(LIGHT.tab_item_selected_bg, expected);
        assert_eq!(Theme::dark().tab_item_selected_bg, expected);
        assert_eq!(Theme::light().tab_item_selected_bg, expected);
        assert_eq!(DARK.tab_item_selected_bg.a(), 80, "alpha 80（#50C8C8C8）");
    }

    #[test]
    fn theme_mode_maps_three_3fui_values_and_system_signal() {
        use ffmpegfreeui_rs_core::settings::ThemeMode;
        assert!(!Theme::for_mode(ThemeMode::Dark).is_light());
        assert!(Theme::for_mode(ThemeMode::Light).is_light());
        // System 无信号回退深色（任务书约定；3FUI 0=跟随 Windows 的缺省在报告记录）。
        assert!(!Theme::for_mode(ThemeMode::System).is_light());
        assert!(Theme::for_mode_with(ThemeMode::System, Some(egui::Theme::Light)).is_light());
        assert!(!Theme::for_mode_with(ThemeMode::System, Some(egui::Theme::Dark)).is_light());
        assert!(
            Theme::for_mode_with(ThemeMode::Light, Some(egui::Theme::Dark)).is_light(),
            "显式 Light 不应被系统深色覆盖"
        );
        assert!(!Theme::for_mode_with(ThemeMode::Dark, Some(egui::Theme::Light)).is_light());
    }

    #[test]
    fn light_style_uses_c6_tooltip_and_light_visuals() {
        let theme = Theme::light();
        let mut style = egui::Style::default();
        theme.apply_to_style(&mut style);
        assert!(!style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, theme.bg);
        assert_eq!(style.visuals.selection.bg_fill, theme.text_selection_bg);
        assert_eq!(style.spacing.tooltip_width, 300.0);
        assert_eq!(style.spacing.menu_margin, egui::Margin::same(10));
        assert_eq!(style.visuals.menu_corner_radius, egui::CornerRadius::ZERO);
        assert!((style.interaction.tooltip_delay - 0.25).abs() < f32::EPSILON);
        assert_eq!(style.spacing.scroll.bar_width, 8.0);
        assert_eq!(
            style.spacing.scroll.bar_inner_margin,
            SCROLLBAR_CONTENT_MARGIN
        );
        assert_eq!(style.spacing.icon_width, 22.0);
        assert_eq!(style.visuals.panel_fill, egui::Color32::WHITE);
        assert_eq!(style.visuals.window_fill, theme.dropdown_bg);
    }

    #[test]
    fn scroll_bars_inherit_the_shared_content_margin_in_both_themes() {
        for theme in [Theme::dark(), Theme::light()] {
            let mut style = egui::Style::default();
            theme.apply_to_style(&mut style);
            assert_eq!(
                style.spacing.scroll.bar_inner_margin, SCROLLBAR_CONTENT_MARGIN,
                "主题必须写入全局滚动条内容间距"
            );
            assert_eq!(style.spacing.scroll.bar_outer_margin, 0.0);
            assert_eq!(style.spacing.scroll.bar_width, theme.scrollbar_width);
            assert!(
                (style.spacing.scroll.allocated_width()
                    - (theme.scrollbar_width + SCROLLBAR_CONTENT_MARGIN))
                    .abs()
                    < f32::EPSILON,
                "滚动条总占宽应为 bar_width + 统一内容间距"
            );
        }

        // 上下文应用（深/浅两套 Style）也必须继承同一间距，不能有任何回落默认值。
        let ctx = egui::Context::default();
        Theme::dark().apply(&ctx, 1.0);
        for preference in [egui::Theme::Dark, egui::Theme::Light] {
            let style = ctx.style_of(preference);
            assert_eq!(
                style.spacing.scroll.bar_inner_margin, SCROLLBAR_CONTENT_MARGIN,
                "{preference:?} 样式未继承全局滚动条内容间距"
            );
            assert_eq!(style.spacing.scroll.bar_outer_margin, 0.0);
        }
    }

    #[test]
    fn chart_and_log_palettes_differ_between_dark_and_light() {
        let dark = Theme::dark();
        let light = Theme::light();
        assert_ne!(dark.chart_series(), light.chart_series());
        assert_ne!(dark.log_colors(), light.log_colors());
        assert_eq!(dark.log_colors().len(), 13);
        assert_eq!(dark.chart_series().len(), 8);
        assert_eq!(light.log_colors()[2], light.log_system);
        assert_eq!(light.chart_series()[7], light.chart_series_8);
    }

    #[test]
    fn apply_to_style_sets_text_styles_and_panel_fill() {
        let theme = Theme::dark();
        let mut style = egui::Style::default();
        theme.apply_to_style(&mut style);
        assert_eq!(style.visuals.panel_fill, theme.bg);
        assert!(style.visuals.dark_mode);
        let body = style
            .text_styles
            .get(&egui::TextStyle::Body)
            .expect("Body style");
        assert!((body.size - theme.font_body).abs() < f32::EPSILON);
        assert!(style.animation_time > 0.0);
    }

    #[test]
    fn animations_off_sets_zero_animation_time() {
        let mut theme = Theme::dark();
        theme.animations = false;
        let mut style = egui::Style::default();
        theme.apply_to_style(&mut style);
        assert_eq!(style.animation_time, 0.0);
    }

    #[test]
    fn invalid_scale_is_sanitized() {
        assert_eq!(sanitize_scale(f32::NAN), 1.0);
        assert_eq!(sanitize_scale(0.0), 1.0);
        assert_eq!(sanitize_scale(0.5), 0.75);
        assert_eq!(sanitize_scale(3.0), 2.0);
        assert_eq!(sanitize_scale(1.25), 1.25);
    }

    #[test]
    fn keyboard_zoom_disabled() {
        let ctx = egui::Context::default();
        assert!(
            ctx.options(|options| options.zoom_with_keyboard),
            "egui 默认开启键盘缩放（前置条件）"
        );
        Theme::dark().apply(&ctx, 1.25);
        assert!(
            !ctx.options(|options| options.zoom_with_keyboard),
            "Theme::apply 必须关闭 zoom_with_keyboard 不变量"
        );
        // 模拟 Cmd/Ctrl + =（浏览器式放大）：zoom 不得被 egui 自带处理器改写。
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Equals,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.label("键盘缩放不变量");
        });
        output.textures_delta.clear();
        assert!(
            (ctx.zoom_factor() - 1.25).abs() < f32::EPSILON,
            "Ctrl/Cmd + = 不得改变 zoom：{}",
            ctx.zoom_factor()
        );
        // Ctrl/Cmd + - 与 Ctrl/Cmd + 0 同理。
        for key in [egui::Key::Minus, egui::Key::Num0] {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.label("键盘缩放不变量");
            });
            output.textures_delta.clear();
            assert!(
                (ctx.zoom_factor() - 1.25).abs() < f32::EPSILON,
                "{key:?} 不得改变 zoom：{}",
                ctx.zoom_factor()
            );
        }
        // 其他人重新打开选项后，再次应用主题会恢复关闭状态（不变量持续保持）。
        ctx.options_mut(|options| options.zoom_with_keyboard = true);
        Theme::dark().apply(&ctx, 1.25);
        assert!(!ctx.options(|options| options.zoom_with_keyboard));
    }

    /// sRGB 相对亮度（WCAG 2.x）。
    fn relative_luminance(color: egui::Color32) -> f64 {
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

    fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f64 {
        let (lighter, darker) = {
            let (a, b) = (relative_luminance(a), relative_luminance(b));
            if a >= b { (a, b) } else { (b, a) }
        };
        (lighter + 0.05) / (darker + 0.05)
    }

    /// 按 egui 的预乘 sRGBA 覆盖规则把 `src` 叠到不透明 `dst` 上。
    fn composite_over(src: egui::Color32, dst: egui::Color32) -> egui::Color32 {
        let keep = 1.0 - f32::from(src.a()) / 255.0;
        let mix = |s: u8, d: u8| {
            (f32::from(s) + f32::from(d) * keep)
                .clamp(0.0, 255.0)
                .round() as u8
        };
        egui::Color32::from_rgb(
            mix(src.r(), dst.r()),
            mix(src.g(), dst.g()),
            mix(src.b(), dst.b()),
        )
    }

    #[test]
    fn light_link_chip_and_selected_row_meet_wcag_aa_text_contrast() {
        let theme = Theme::light();
        // 修复 C：link #3A6C96、chip 成功 #006100 / 警告 #6E562D / 错误 #9E4040。
        assert_eq!(theme.link, egui::Color32::from_rgb(0x3A, 0x6C, 0x96));
        assert_eq!(theme.success, egui::Color32::from_rgb(0x00, 0x61, 0x00));
        assert_eq!(theme.warning, egui::Color32::from_rgb(0x6E, 0x56, 0x2D));
        assert_eq!(theme.error, egui::Color32::from_rgb(0x9E, 0x40, 0x40));
        for (foreground, background, label) in [
            (theme.link, theme.card, "link/card"),
            (theme.link, theme.bg, "link/bg"),
            (theme.success, theme.card, "chip success/card"),
            (theme.warning, theme.card, "chip warning/card"),
            (theme.error, theme.panel, "chip error/panel"),
            (theme.text, theme.table_row_selected, "selected row text/bg"),
        ] {
            let ratio = contrast_ratio(foreground, background);
            assert!(
                ratio >= 4.5,
                "{label} 对比度 {ratio:.2}:1 低于 WCAG AA 4.5:1"
            );
        }
        // 选中行保留 3FUI 显式 #D6DEE6：正文 #373737 达 8.76:1；
        // #EEF4FA 会把选中底对比降到 1.13:1（与白底几乎同色），故不采用。
        assert_eq!(
            theme.table_row_selected,
            egui::Color32::from_rgb(0xD6, 0xDE, 0xE6)
        );
    }

    #[test]
    fn theme_overview_tokens_contrast_light_and_dark() {
        let dark = Theme::dark();
        let light = Theme::light();
        // 深/浅总览四 token 数值（项目自选，不照抄上游 RGB）。
        assert_eq!(dark.overview_video, egui::Color32::from_rgb(140, 201, 236));
        assert_eq!(dark.overview_audio, egui::Color32::from_rgb(142, 205, 156));
        assert_eq!(dark.overview_other, egui::Color32::from_rgb(196, 159, 220));
        assert_eq!(
            dark.overview_warning,
            egui::Color32::from_rgb(236, 128, 128)
        );
        assert_eq!(light.overview_video, egui::Color32::from_rgb(0, 90, 168));
        assert_eq!(light.overview_audio, egui::Color32::from_rgb(0, 97, 55));
        assert_eq!(light.overview_other, egui::Color32::from_rgb(113, 54, 143));
        assert_eq!(light.overview_warning, egui::Color32::from_rgb(158, 64, 64));
        assert_eq!(dark.list_surface, egui::Color32::from_rgb(54, 54, 54));
        assert_eq!(light.list_surface, egui::Color32::from_rgb(236, 243, 250));
        for (name, theme) in [("dark", dark), ("light", light)] {
            for (token, label) in [
                (theme.overview_video, "overview_video"),
                (theme.overview_audio, "overview_audio"),
                (theme.overview_other, "overview_other"),
                (theme.overview_warning, "overview_warning"),
            ] {
                let ratio = contrast_ratio(token, theme.list_surface);
                assert!(
                    ratio >= 4.5,
                    "{name} {label} 对 list_surface 对比度 {ratio:.2}:1 低于 WCAG AA 4.5:1"
                );
            }
        }
        // 总览警告不复用主题 error（深色 error 对 list_surface 仅约 3.87:1）。
        assert_ne!(dark.overview_warning, dark.error);
        // log_colors() 13 色顺序/值保持不变。
        assert_eq!(dark.log_colors().len(), 13);
        assert_eq!(dark.log_colors()[0], egui::Color32::from_rgb(224, 112, 112));
        assert_eq!(dark.log_colors()[1], egui::Color32::from_rgb(215, 174, 101));
        assert_eq!(dark.log_colors()[7], egui::Color32::from_rgb(124, 192, 190));
        assert_eq!(
            dark.log_colors()[11],
            egui::Color32::from_rgb(176, 158, 225)
        );
    }

    #[test]
    fn list_surface_row_cards_are_distinct_from_table_shell_and_queue_stays_unchanged() {
        let dark = Theme::dark();
        let light = Theme::light();
        // 队列仍用页底 #181818 上的原卡片色，不能被表壳卡片调色影响。
        assert_eq!(
            dark.table_row_selected,
            egui::Color32::from_rgb(0x36, 0x36, 0x36)
        );
        assert_eq!(
            dark.table_row_hover,
            egui::Color32::from_rgb(0x2E, 0x2E, 0x2E)
        );
        // 表壳上卡片新 token：深色贴近原 220 灰 α40 叠 #363636 的 #505050，
        // 取 #4E4E4E 保正文 #C0C0C0 达 AA；悬停 #424242。浅色加深防与表底融合。
        assert_eq!(
            dark.list_surface_row_selected,
            egui::Color32::from_rgb(0x4E, 0x4E, 0x4E)
        );
        assert_eq!(
            dark.list_surface_row_hover,
            egui::Color32::from_rgb(0x42, 0x42, 0x42)
        );
        assert_eq!(
            light.list_surface_row_selected,
            egui::Color32::from_rgb(0xB8, 0xCE, 0xE2)
        );
        assert_eq!(
            light.list_surface_row_hover,
            egui::Color32::from_rgb(0xD6, 0xE6, 0xF2)
        );
        for (name, theme, text) in [
            ("dark", dark, dark.table_row_text),
            ("light", light, light.table_row_text),
        ] {
            let selected = theme.list_surface_row_selected;
            let hover = theme.list_surface_row_hover;
            let bg = theme.list_surface;
            assert_ne!(selected, bg, "{name}: 选中卡不得与表底同色");
            assert_ne!(hover, bg, "{name}: 悬停卡不得与表底同色");
            assert_ne!(selected, hover, "{name}: 选中与悬停必须可区分");
            let selected_vs_bg = contrast_ratio(selected, bg);
            let hover_vs_bg = contrast_ratio(hover, bg);
            let selected_vs_hover = contrast_ratio(selected, hover);
            let text_vs_selected = contrast_ratio(text, selected);
            assert!(
                selected_vs_bg >= 1.44,
                "{name}: 选中/表底对比 {selected_vs_bg:.3}:1 应明显（≥1.44）"
            );
            assert!(
                hover_vs_bg >= 1.13,
                "{name}: 悬停/表底对比 {hover_vs_bg:.3}:1 应明显（≥1.13）"
            );
            assert!(
                selected_vs_hover >= 1.19,
                "{name}: 选中/悬停对比 {selected_vs_hover:.3}:1 应可区分（≥1.19）"
            );
            assert!(
                text_vs_selected >= 4.5,
                "{name}: 选中卡正文对比 {text_vs_selected:.3}:1 低于 AA 4.5:1"
            );
        }
    }

    #[test]
    fn light_switch_and_gauge_tracks_are_visible_on_white() {
        let theme = Theme::light();
        // BooleanSwitch：深色轨道 + #DCDCDC 圆形滑块；轨道 2px 边改由 switch_border 提供；
        // checkbox 未选轮廓使用可辨中灰 #808080。
        assert_eq!(
            theme.switch_track_off,
            egui::Color32::from_rgb(0x5E, 0x71, 0x84)
        );
        assert_eq!(
            theme.switch_track_on,
            egui::Color32::from_rgb(0x7B, 0x68, 0xEE)
        );
        assert_eq!(
            theme.switch_thumb,
            egui::Color32::from_rgb(0xDC, 0xDC, 0xDC)
        );
        assert_eq!(
            theme.checkbox_border,
            egui::Color32::from_rgb(0x80, 0x80, 0x80)
        );
        assert!(
            contrast_ratio(theme.switch_track_off, egui::Color32::WHITE) >= 3.0,
            "浅色 OFF 轨道在白底上应达到 3:1 UI 对比"
        );
        assert!(
            contrast_ratio(theme.switch_track_on, egui::Color32::WHITE) >= 3.0,
            "浅色 ON 轨道在白底上应达到 3:1 UI 对比"
        );
        assert!(
            contrast_ratio(theme.switch_thumb, theme.switch_track_off) >= 3.0,
            "浅色 OFF 滑块与轨道应可辨"
        );
        assert!(
            contrast_ratio(theme.switch_thumb, theme.switch_track_on) >= 3.0,
            "浅色 ON 滑块与轨道应可辨"
        );
        // 监控 gauge/内存空闲段专用轨道：不能复用 progress_track（浅色 #ECF3FA ≈ 1.12:1）。
        assert_ne!(theme.gauge_track, theme.progress_track);
        assert_eq!(theme.gauge_track, egui::Color32::from_rgb(0xC8, 0xD8, 0xE6));
        assert!(
            contrast_ratio(theme.gauge_track, egui::Color32::WHITE) > 1.4,
            "浅色 gauge 轨道在白底上不可辨"
        );
    }

    #[test]
    fn queue_status_colors_follow_3fui_and_stay_independent() {
        let dark = Theme::dark();
        assert_eq!(
            dark.queue_status_pending,
            egui::Color32::from_rgb(0xC0, 0xC0, 0xC0)
        );
        assert_eq!(
            dark.queue_status_running,
            egui::Color32::from_rgb(0x9A, 0xCD, 0x32)
        );
        assert_eq!(
            dark.queue_status_paused,
            egui::Color32::from_rgb(0xDA, 0xA5, 0x20)
        );
        // 3FUI `编码队列展示策略_v6.vb:89`: ARGB(210, 132, 184, 72)。
        assert_eq!(
            dark.queue_status_completed,
            egui::Color32::from_rgba_unmultiplied(132, 184, 72, 210)
        );
        assert_ne!(dark.queue_status_completed, dark.completed);
        assert_eq!(
            dark.queue_status_error,
            egui::Color32::from_rgb(224, 112, 112)
        );

        let light = Theme::light();
        assert_eq!(light.queue_status_pending, egui::Color32::BLACK);
        assert_eq!(
            light.queue_status_running,
            egui::Color32::from_rgb(0, 122, 0)
        );
        assert_eq!(
            light.queue_status_paused,
            egui::Color32::from_rgb(155, 96, 0)
        );
        assert_eq!(
            light.queue_status_completed,
            egui::Color32::from_rgb(0, 122, 0)
        );
        // 3FUI `编码队列展示策略_v6.vb:84`: Color.FromArgb(190, 32, 40)。
        assert_eq!(
            light.queue_status_stopped,
            egui::Color32::from_rgb(0xBE, 0x20, 0x28)
        );
        assert_eq!(
            light.queue_status_error,
            egui::Color32::from_rgb(0xBE, 0x20, 0x28)
        );
        assert_ne!(light.queue_status_stopped, light.error);
    }

    #[test]
    fn window_borders_use_lakeui_active_and_inactive_defaults() {
        let dark = Theme::dark();
        assert_eq!(
            dark.window_border,
            egui::Color32::from_rgb(0x3C, 0x3C, 0x3C)
        );
        assert_eq!(
            dark.window_border_inactive,
            egui::Color32::from_rgb(0x28, 0x28, 0x28)
        );
        let light = Theme::light();
        assert_eq!(
            light.window_border,
            egui::Color32::from_rgb(0x70, 0x70, 0x70)
        );
        assert_eq!(
            light.window_border_inactive,
            egui::Color32::from_rgb(0x70, 0x70, 0x70)
        );
        let mut style = egui::Style::default();
        dark.apply_to_style(&mut style);
        // egui 的窗口边框与非交互控件边框统一取 window_border token。
        assert_eq!(style.visuals.window_stroke.color, dark.window_border);
        assert_eq!(
            style.visuals.widgets.noninteractive.bg_stroke.color,
            dark.window_border
        );
    }

    #[test]
    fn c6_tooltip_constants_and_animation_match_token_table() {
        let theme = Theme::dark();
        assert_eq!(theme.tooltip_padding, 10.0);
        assert_eq!(theme.tooltip_max_width, 300.0);
        assert_eq!(theme.tooltip_wide_max_width, 350.0);
        assert_eq!(theme.tooltip_border_width, 1.0);
        assert_eq!(theme.tooltip_anchor_gap, 8.0);
        assert_eq!(theme.animation_open, 0.18);
        assert_eq!(theme.animation_close, 0.12);
        assert_eq!(theme.animation_hover, 0.20);
        let mut style = egui::Style::default();
        theme.apply_to_style(&mut style);
        assert!((style.animation_time - 0.20).abs() < f32::EPSILON);
        assert_eq!(style.spacing.tooltip_width, 300.0);
        assert_eq!(style.spacing.menu_margin, egui::Margin::same(10));
        assert_eq!(style.visuals.menu_corner_radius, egui::CornerRadius::ZERO);
    }

    #[test]
    fn control_surfaces_and_button_tones_are_explicit_in_both_themes() {
        for theme in [Theme::dark(), Theme::light()] {
            let name = if theme.is_light() { "light" } else { "dark" };
            let mut style = egui::Style::default();
            theme.apply_to_style(&mut style);
            let widgets = &style.visuals.widgets;
            let radius = egui::CornerRadius::same(theme.radius_lg);
            assert_eq!(
                widgets.inactive.weak_bg_fill, theme.control_surface,
                "{name}"
            );
            assert_eq!(
                widgets.hovered.weak_bg_fill, theme.control_surface_hover,
                "{name}"
            );
            assert_eq!(
                widgets.active.weak_bg_fill, theme.control_surface_pressed,
                "{name}"
            );
            assert_eq!(
                widgets.open.weak_bg_fill, theme.control_surface_pressed,
                "{name}"
            );
            assert_eq!(widgets.inactive.corner_radius, radius, "{name}");
            assert_eq!(widgets.hovered.corner_radius, radius, "{name}");
            assert_eq!(widgets.active.corner_radius, radius, "{name}");
            assert_eq!(widgets.inactive.bg_stroke, egui::Stroke::NONE, "{name}");
            assert_eq!(widgets.hovered.bg_stroke, egui::Stroke::NONE, "{name}");
            assert_eq!(widgets.active.bg_stroke, egui::Stroke::NONE, "{name}");
            assert_eq!(
                style.visuals.weak_text_color,
                Some(theme.watermark),
                "{name}"
            );
            assert_eq!(
                style.visuals.text_edit_bg_color,
                Some(theme.input_bg),
                "{name}"
            );
        }

        let dark = Theme::dark();
        for (actual, expected, label) in [
            (dark.tone_neutral, 0xC0C0C0, "neutral"),
            (dark.tone_positive, 0x9ACD32, "positive"),
            (dark.tone_move, 0x6495ED, "move"),
            (dark.tone_danger, 0xCD5C5C, "danger"),
            (dark.tone_warning, 0xFFA500, "warning"),
        ] {
            assert_eq!(
                actual,
                egui::Color32::from_rgb(
                    (expected >> 16) as u8,
                    ((expected >> 8) & 0xFF) as u8,
                    (expected & 0xFF) as u8,
                ),
                "{label}"
            );
        }
        let keep = 1.0 - f32::from(dark.control_surface.a()) / 255.0;
        for channel in [
            dark.control_surface.r(),
            dark.control_surface.g(),
            dark.control_surface.b(),
        ] {
            let composited = (f32::from(channel) + f32::from(dark.bg.r()) * keep).round() as u8;
            // 220 灰 α40 叠 #181818 的理论值 54.75；预乘取整在 54/55 之间，对应 #363636/#373737。
            assert!(
                (0x36..=0x37).contains(&composited),
                "深色控件表面叠画布应约 #363636，实际 {composited:#04X}"
            );
        }
    }

    #[test]
    fn light_controls_and_slider_tones_keep_text_readable() {
        use crate::widgets::{SliderTone, SliderVisualState};

        let light = Theme::light();
        assert_ne!(light.control_surface, light.bg);
        for (theme, theme_name) in [(Theme::dark(), "dark"), (Theme::light(), "light")] {
            for tone in SliderTone::ALL {
                for state in [
                    SliderVisualState::Inactive,
                    SliderVisualState::Hovered,
                    SliderVisualState::Pressed,
                ] {
                    let fill = tone.color_for_state(&theme, state);
                    let ratio = contrast_ratio(fill, egui::Color32::WHITE);
                    assert!(
                        ratio >= 4.5,
                        "{theme_name}/{tone:?}/{state:?} 把手 {fill:?} 上白字对比度 {ratio:.2}:1 低于 4.5:1"
                    );
                }
            }
        }
        assert_eq!(
            light.tone_move,
            egui::Color32::from_rgb(0x2E, 0x58, 0x7D),
            "浅色 Move 文字须足够深以通过 pressed 对比"
        );
        for (tone, label) in [
            (light.tone_neutral, "neutral"),
            (light.tone_positive, "positive"),
            (light.tone_move, "move"),
            (light.tone_danger, "danger"),
            (light.tone_warning, "warning"),
        ] {
            for (background, state) in [
                (light.control_surface, "inactive"),
                (light.control_surface_hover, "hover"),
                (light.control_surface_pressed, "pressed"),
            ] {
                let ratio = contrast_ratio(tone, background);
                assert!(
                    ratio >= 4.5,
                    "浅色按钮 {label}/{state} 文字对比度 {ratio:.2}:1 低于 4.5:1"
                );
            }
        }
        let desc_ratio = contrast_ratio(light.text_description, light.bg);
        assert!(
            desc_ratio >= 4.5,
            "浅色说明文字对比度 {desc_ratio:.2}:1 低于 4.5:1"
        );
        for (background, label) in [
            (light.list_surface, "列表壳"),
            (light.list_row_selected, "列表选中行"),
            (light.control_surface, "控件表面"),
        ] {
            let ratio = contrast_ratio(light.text, background);
            assert!(
                ratio >= 4.5,
                "浅色正文在{label}上的对比度 {ratio:.2}:1 低于 4.5:1"
            );
        }
        let dark = Theme::dark();
        let keep = 1.0 - f32::from(dark.list_row_selected.a()) / 255.0;
        let composited = (f32::from(dark.list_row_selected.r())
            + f32::from(dark.list_surface.r()) * keep)
            .round() as u8;
        assert!(
            (0x50..=0x51).contains(&composited),
            "深色列表选中行 220 灰 α40 叠 #363636 应约 #505050，实际 {composited:#04X}"
        );
    }

    #[test]
    fn checkbox_unchecked_outline_and_checked_fill_are_distinguishable_on_both_surfaces() {
        let parent_surfaces = [
            (egui::Color32::from_rgb(0x18, 0x18, 0x18), "#181818"),
            (egui::Color32::from_rgb(0x36, 0x36, 0x36), "#363636"),
        ];
        for (theme, theme_name) in [(Theme::dark(), "dark"), (Theme::light(), "light")] {
            // 父表面 #181818/#363636 上，未选轮廓与选中填充均须达到 UI 组件 3:1 可辨对比。
            for (parent, parent_name) in parent_surfaces {
                let outline_ratio = contrast_ratio(theme.checkbox_border, parent);
                assert!(
                    outline_ratio >= 3.0,
                    "{theme_name} 未选复选框轮廓 {:?} 在 {parent_name} 上对比 {outline_ratio:.2}:1 低于 3:1",
                    theme.checkbox_border
                );
                let checked_ratio = contrast_ratio(theme.checkbox_bg_checked, parent);
                assert!(
                    checked_ratio >= 3.0,
                    "{theme_name} 选中复选框 {:?} 在 {parent_name} 上对比 {checked_ratio:.2}:1 低于 3:1",
                    theme.checkbox_bg_checked
                );
            }
            // 主题自身画布/面板上同样可辨。
            for (parent, parent_name) in [(theme.bg, "theme.bg"), (theme.panel, "theme.panel")] {
                let outline_ratio = contrast_ratio(theme.checkbox_border, parent);
                assert!(
                    outline_ratio >= 3.0,
                    "{theme_name} 未选轮廓在 {parent_name} 上对比 {outline_ratio:.2}:1 低于 3:1"
                );
            }
            // 选中状态白勾与 OliveDrab 填充达到非文本 UI 3:1 对比。
            let check_ratio = contrast_ratio(theme.checkbox_check, theme.checkbox_bg_checked);
            assert!(
                check_ratio >= 3.0,
                "{theme_name} 白勾与选中填充对比 {check_ratio:.2}:1 低于 3:1"
            );
            // 三种未选表面状态必须互不相同（按实际叠加结果比较）。
            let parent = egui::Color32::from_rgb(0x36, 0x36, 0x36);
            let rest = composite_over(theme.checkbox_bg, parent);
            let hover = composite_over(theme.checkbox_hover_bg, parent);
            let pressed = composite_over(theme.checkbox_pressed_bg, parent);
            assert_ne!(rest, hover, "{theme_name} 未选/悬停表面应可区分");
            assert_ne!(hover, pressed, "{theme_name} 悬停/按下表面应可区分");
            assert_ne!(rest, pressed, "{theme_name} 未选/按下表面应可区分");
        }
    }
}
