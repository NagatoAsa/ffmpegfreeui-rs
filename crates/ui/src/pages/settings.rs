//! 软件设置：二级导航 + 各子页真实控件 + ffmpeg 能力探测状态 + 自定义编码器。
//!
//! 设计要点：
//! - **改动即时生效**：主题模式/缩放/动画/标题栏状态直接写 [`AppState::settings`]，
//!   主题/缩放/动画立即重新应用（System 读取 egui 系统主题信号）；标题栏状态每帧读取设置。
//! - **自动保存与运行时重载**：任一控件变化后 1.2 秒静默期结束自动发送
//!   [`UiCommand::SaveSettings`]（应用层原子写入 Settings.json），页脚也提供「立即保存」；
//!   保存前执行 [`ffmpegfreeui_rs_core::settings::Settings::validate_and_fix`] 归一化并发/
//!   刷新间隔/日志保留档位与版本管理字段；
//!   保存成功后 `ui::app` 调用
//!   [`reload_queue_settings`]，经全局队列桥把设置下发给 `QueueWiring::reload_settings`
//!   （队列引擎/日志无需重启即时生效）。
//! - **ffmpeg 能力**：展示 `AppState` 中由后台线程探测出的 `FfmpegCapabilities`（Primary 结果），
//!   重新探测通过 [`UiCommand::RecheckFfmpeg`] 交给应用层后台执行（不阻塞 UI）；
//!   多版本与按功能分配在「FFmpeg 版本管理」子页设置（v0.11.0 已移除工作目录/手动路径）。
//! - 自定义视频编码器列表编辑（显示名/命令行名/附加参数），写入
//!   `settings.custom_video_encoders`，保存前清理空条目。
//! - **字体**：`全局字体` 修改后立即重新安装字体（[`crate::theme::install_fonts`]，
//!   对齐 3FUI `字体控制.vb`）。
//!
//! 说明：主题模式三档（跟随系统/浅色/深色）。

use crate::time::Duration;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use crate::time::{SystemTime, UNIX_EPOCH};

use eframe::egui;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::settings::CustomVideoEncoder;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::settings::SystemStateWhileRunning;
use ffmpegfreeui_rs_core::settings::{
    FailedOutputDelete, QUEUE_LOG_KEEP_OPTIONS, QUEUE_PROGRESS_LOG_KEEP_OPTIONS,
    QUEUE_REFRESH_INTERVAL_OPTIONS_MS, Settings, TaskNameObfuscation, ThemeMode,
};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::settings::{LinuxBackend, WindowChromeMode};
use ffmpegfreeui_rs_platform::window_env::WindowBackendHost;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::window_env::window_backend_setting_available;

use crate::events::{NotificationLevel, UiCommand};
use crate::pages::queue::QueueBridge;
#[cfg(not(feature = "e2e"))]
use crate::pages::sub_nav;
use crate::pages::sub_nav_panel;
use crate::state::{AppState, SETTINGS_NAV, SettingsPage, with_ffmpeg_permission_hint};
use crate::theme::{Theme, sanitize_scale};
#[cfg(not(target_arch = "wasm32"))]
use crate::widgets::ListAction;
use crate::widgets::{self, RowLabel};

/// 改动后自动保存的静默期（秒）。
const AUTOSAVE_DELAY: f64 = 1.2;
/// 脏标记在 egui 临时数据中的键。
const DIRTY_KEY: &str = "ffmpegfreeui-rs-settings-dirty-since";

pub(crate) use crate::components::settings::{flat_group, setting_note, settings_row};
/// 3FUI 设置下拉宽：`MCB_*` 普遍 200（性能调度/功能设定）。
pub(crate) const SETTINGS_COMBO_WIDTH: f32 = 200.0;
/// 3FUI 界面显示页下拉宽：`MCB_全局字体`/`MCB_界面主题` 300。
const SETTINGS_WIDE_COMBO_WIDTH: f32 = 300.0;
/// 本软件附加下拉宽（窗口边框/后端；3FUI 无对应项）。
const SETTINGS_WINDOW_COMBO_WIDTH: f32 = 340.0;
/// 3FUI `MCB_全局字体` 宽 300（`Form_v6_设置_界面显示.Designer.vb:112`）。
const SETTINGS_FONT_WIDTH: f32 = 300.0;
/// 本软件附加单行文本宽（自定义编码器字段）。
const SETTINGS_TEXT_WIDTH: f32 = 420.0;
/// 高级页自定义编码器列表最大高度（3FUI 无高级页；本实现固定基线，避免随窗口漂移）。
const CUSTOM_ENCODER_LIST_MAX_HEIGHT: f32 = 360.0;
/// 高级页编码器附加参数列表最大高度（自有页基线）。
const CUSTOM_ENCODER_PARAMS_MAX_HEIGHT: f32 = 150.0;
/// 测试探针类型：设置页下拉（`combo_enum_field` 本身不接入 layout_probe）。
#[cfg(test)]
const KIND_SETTINGS_COMBO: &str = "settings_combo";

/// 主题模式三档（无括号说明）。
const THEME_MODE_OPTIONS: [(ThemeMode, &str); 3] = [
    (ThemeMode::System, "跟随系统"),
    (ThemeMode::Light, "浅色模式"),
    (ThemeMode::Dark, "深色模式"),
];

// ---------------------------------------------------------------------------
// 设置候选表
// ---------------------------------------------------------------------------

/// 编码队列刷新速度 5 档，默认索引 2。
const REFRESH_INTERVAL_OPTIONS: [(u64, &str); 5] = [
    (200, "极快速度（200ms）"),
    (500, "较快速度（500ms）"),
    (1000, "默认速度（1s）"),
    (2000, "较慢速度（2s）"),
    (3000, "极慢速度（3s）"),
];

/// 3FUI `编码队列任务日志保留行数` 4 档（`Form_v6_设置_功能设定.Designer.vb:230-233`），
/// 默认索引 1 = 保留 500 行。
const LOG_KEEP_OPTIONS: [(usize, &str); 4] = [
    (100, "保留 100 行"),
    (500, "保留 500 行"),
    (1000, "保留 1000 行"),
    (0, "不限制"),
];

/// 3FUI 6.6.2 `每个编码任务的进度日志保留条数` 4 档（关闭 / 100 / 200 / 300，默认关闭）。
const PROGRESS_LOG_KEEP_OPTIONS: [(usize, &str); 4] = [
    (0, "关闭"),
    (100, "100 条"),
    (200, "200 条"),
    (300, "300 条"),
];

/// 3FUI 二态「显示/隐藏」候选（索引 0 = 显示；最新日志行/任务日志性能计数器共用）。
const SHOW_HIDE_OPTIONS: [(bool, &str); 2] = [(true, "显示"), (false, "隐藏")];

/// 3FUI `是否自动开始任务` 二态（`Form_v6_设置_功能设定.Designer.vb:582-583`），
/// 索引 0 = 自动开始任务（默认）。本软件的设置模型是 `queue.auto_start: bool`。
const AUTO_START_OPTIONS: [(bool, &str); 2] = [(true, "自动开始任务"), (false, "手动开始任务")];

/// 3FUI `任务失败自动删除输出文件` 桌面三态（`Form_v6_设置_功能设定.Designer.vb:175-177`）：
/// 0=删除到回收站（默认）/1=彻底删除/2=什么都不做。
const FAILED_OUTPUT_DELETE_OPTIONS: [(FailedOutputDelete, &str); 3] = [
    (FailedOutputDelete::RecycleBin, "删除到回收站"),
    (FailedOutputDelete::Permanently, "彻底删除"),
    (FailedOutputDelete::DoNothing, "什么都不做"),
];

/// Web 端没有「删除到回收站」：只保留彻底删除/什么都不做，默认彻底删除。
const WEB_FAILED_OUTPUT_DELETE_OPTIONS: [(FailedOutputDelete, &str); 2] = [
    (FailedOutputDelete::Permanently, "彻底删除"),
    (FailedOutputDelete::DoNothing, "什么都不做"),
];

/// 失败输出处理下拉候选：桌面三态，Web 两态（不显示回收站选项）。
fn failed_output_delete_options(web: bool) -> &'static [(FailedOutputDelete, &'static str)] {
    if web {
        &WEB_FAILED_OUTPUT_DELETE_OPTIONS
    } else {
        &FAILED_OUTPUT_DELETE_OPTIONS
    }
}

/// 失败输出处理行说明（3FUI 数值语义；Web 默认彻底删除）。
fn failed_output_delete_hint(web: bool) -> &'static str {
    if web {
        "1=彻底删除（默认）/2=什么都不做；仅处理本任务本次创建的 .mp4 输出"
    } else {
        "0=删除到回收站（默认）/1=彻底删除/2=什么都不做；仅处理本任务本次创建的 .mp4 输出"
    }
}

/// Web 端把旧值 0（回收站）按彻底删除显示/处理；返回是否发生归一。
fn normalize_failed_output_delete_for_web(web: bool, value: &mut FailedOutputDelete) -> bool {
    if !web {
        return false;
    }
    let effective = value.web_effective();
    let changed = effective != *value;
    *value = effective;
    changed
}

/// 3FUI `是否启用提示音` 二态（`Form_v6_设置_功能设定.Designer.vb:611-612`），默认启用。
#[cfg(not(target_arch = "wasm32"))]
const SOUND_OPTIONS: [(bool, &str); 2] = [(true, "启用提示音"), (false, "禁用提示音")];

/// 3FUI `有任务时系统状态` 三态（`Form_v6_设置_功能设定.Designer.vb:665-667`），默认索引 0。
#[cfg(not(target_arch = "wasm32"))]
const SYSTEM_STATE_OPTIONS: [(SystemStateWhileRunning, &str); 3] = [
    (
        SystemStateWhileRunning::PreventSleep,
        "阻止系统休眠（默认）",
    ),
    (
        SystemStateWhileRunning::PreventDisplaySleep,
        "阻止显示器超时关闭",
    ),
    (SystemStateWhileRunning::Default, "默认状态（不推荐）"),
];

/// 3FUI `任务名称混淆` 三态（`Form_v6_设置_功能设定.Designer.vb:448-450`），默认索引 0。
const TASK_NAME_OPTIONS: [(TaskNameObfuscation, &str); 3] = [
    (TaskNameObfuscation::None, "默认"),
    (TaskNameObfuscation::Neko, "我请来了喵喵星神"),
    (TaskNameObfuscation::Huaqiang, "华强买瓜宇宙"),
];

/// 3FUI `自动开始数量` 10 档（`Form_v6_设置_性能调度.Designer.vb:161-170`）：
/// 索引 0..=9 对应「同时进行 1..10 个任务」，默认索引 0。
const AUTO_START_COUNT_OPTIONS: [(u32, &str); 10] = [
    (1, "同时进行 1 个任务"),
    (2, "同时进行 2 个任务"),
    (3, "同时进行 3 个任务"),
    (4, "同时进行 4 个任务"),
    (5, "同时进行 5 个任务"),
    (6, "同时进行 6 个任务"),
    (7, "同时进行 7 个任务"),
    (8, "同时进行 8 个任务"),
    (9, "同时进行 9 个任务"),
    (10, "同时进行 10 个任务"),
];

/// 把旧版设置页允许的任意值归一化到 3FUI 的候选档（避免下拉显示「（未知）」）。
///
/// v0.3.x 的刷新间隔/日志保留是拖动框（任意毫秒/条数），3FUI 只有 5 档/4 档；
/// 显示与保存前统一回退默认档（`Settings::validate_and_fix` 保存时同样修正并给出提示）。
/// 把旧版设置页允许的任意值归一化到 3FUI 的候选档（避免下拉显示「（未知）」）。
///
/// v0.3.x 的刷新间隔/日志保留是拖动框（任意毫秒/条数），3FUI 只有 5 档/4 档；
/// 显示与保存前统一回退默认档（`Settings::validate_and_fix` 保存时同样修正并给出提示）。
/// 返回是否发生归一化（发生即视为设置变更，需走脏标记/自动保存落盘）。
fn normalize_queue_candidates(settings: &mut Settings) -> bool {
    let mut changed = false;
    // 3FUI `自动开始数量` 只有 10 档（索引 0..=9 → 实际并发 1..=10）；旧版拖动值先收敛，
    // 避免下拉显示「（未知）」。
    if !(1..=10).contains(&settings.queue.concurrency) {
        settings.queue.concurrency = settings.queue.concurrency.clamp(1, 10);
        changed = true;
    }
    if !QUEUE_REFRESH_INTERVAL_OPTIONS_MS.contains(&settings.queue.refresh_interval_ms) {
        settings.queue.refresh_interval_ms = QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2];
        changed = true;
    }
    if !QUEUE_LOG_KEEP_OPTIONS.contains(&settings.queue.log_keep) {
        settings.queue.log_keep = QUEUE_LOG_KEEP_OPTIONS[1];
        changed = true;
    }
    if !QUEUE_PROGRESS_LOG_KEEP_OPTIONS.contains(&settings.queue.progress_log_keep) {
        settings.queue.progress_log_keep = QUEUE_PROGRESS_LOG_KEEP_OPTIONS[0];
        changed = true;
    }
    changed
}

/// 设置下拉（固定枚举值）：`combo_enum_field` 不接入 layout_probe，这里补一个测试记录点，
/// 用于断言 3FUI Designer 的 200/300 宽与行序。
pub(crate) fn settings_combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &'static str,
    value: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> bool {
    settings_combo_response(ui, label, value, options, width).0
}

/// 设置下拉本体：返回（是否变化、控件响应），供需要 e2e 锚点/精确矩形的调用方使用。
pub(crate) fn settings_combo_response<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &'static str,
    value: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> (bool, egui::Response) {
    let response =
        widgets::combo_enum_field(ui, ("settings-combo", label), value, options, width, None);
    #[cfg(test)]
    crate::layout_probe::record_response(
        KIND_SETTINGS_COMBO,
        || label.to_owned(),
        &response.response,
        ui,
    );
    (response.changed, response.response)
}

/// 设置下拉（e2e 构建）：与 `widgets::combo_enum_field` 相同视觉，额外记录
/// 每个选项的锚点 `"<anchor>.option.<index>"` 以便浏览器 e2e 选择下拉项。
#[cfg(feature = "e2e")]
fn combo_enum_field_anchored<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    anchor: &str,
    current: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> (bool, egui::Response) {
    let theme = crate::theme::current(ui.ctx());
    let mut changed = false;
    let response = ui
        .push_id(id_salt, |ui| {
            ui.scope(|ui| {
                // 复用共享下拉表面；e2e 构建仅额外记录选项锚点。
                widgets::apply_combo_control_visuals(ui, &theme);
                let selected = options
                    .iter()
                    .find(|(value, _)| value == current)
                    .map(|(_, label)| (*label).to_owned())
                    .unwrap_or_else(|| "（未知）".to_owned());
                let combo = egui::ComboBox::from_id_salt("enum-field")
                    .width(width)
                    .selected_text(
                        egui::RichText::new(selected)
                            .size(theme.font_body)
                            .color(theme.text),
                    )
                    .show_ui(ui, |ui| {
                        ui.set_min_width(width);
                        widgets::apply_popup_item_visuals(ui, &theme);
                        for (index, (value, label)) in options.iter().enumerate() {
                            let response = ui.selectable_value(current, *value, *label);
                            crate::e2e::record_control(
                                &format!("{anchor}.option.{index}"),
                                response.rect,
                            );
                            if response.changed() {
                                changed = true;
                            }
                        }
                    });
                record_anchor(anchor, &combo.response);
                combo.response
            })
            .inner
        })
        .inner;
    (changed, response)
}

/// 带锚点（含选项锚点）的设置下拉；非 e2e 构建退回普通设置下拉。
#[cfg(feature = "e2e")]
pub(crate) fn settings_combo_anchored<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &'static str,
    anchor: &str,
    value: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> bool {
    let (changed, response) =
        combo_enum_field_anchored(ui, ("settings-combo", label), anchor, value, options, width);
    // e2e 锚点分支与共享 `settings_combo_response` 使用同一视觉控件；测试构建下同样
    // 记录布局探针，避免 `--features e2e` 的原生布局测试因缺少记录而失败。
    #[cfg(test)]
    crate::layout_probe::record_response(KIND_SETTINGS_COMBO, || label.to_owned(), &response, ui);
    changed
}

/// 带锚点（含选项锚点）的设置下拉；非 e2e 构建退回普通设置下拉。
#[cfg(not(feature = "e2e"))]
pub(crate) fn settings_combo_anchored<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &'static str,
    _anchor: &str,
    value: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> bool {
    settings_combo_response(ui, label, value, options, width).0
}

/// e2e 锚点记录（仅 `e2e` feature 生效；非 e2e 构建为空操作）。
#[cfg(feature = "e2e")]
pub(crate) fn record_anchor(name: &str, response: &egui::Response) {
    crate::e2e::record_control(name, response.rect);
}

/// e2e 锚点记录（仅 `e2e` feature 生效；非 e2e 构建为空操作）。
#[cfg(not(feature = "e2e"))]
pub(crate) fn record_anchor(_name: &str, _response: &egui::Response) {}

/// 3FUI 设置行：左侧固定宽下拉(Designer x=0)+ 同一行右侧的行说明(`HtmlColorLabel`)。
fn row_combo_inline<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &'static str,
    tooltip: &'static str,
    value: &mut T,
    options: &[(T, &'static str)],
    width: f32,
    anchor: &str,
) -> bool {
    let theme = crate::theme::current(ui.ctx());
    let mut changed = false;
    let response = settings_row(ui, |ui| {
        changed = settings_combo_anchored(ui, label, anchor, value, options, width);
        ui.add_space(widgets::FORM_LABEL_GAP);
        widgets::wrapped_label(ui, label.to_owned(), theme.text, theme.font_body);
    });
    response.on_hover_text(tooltip);
    changed
}

/// 单行文本设置（`width` 按 Designer 固定；标签列沿用 `labeled_row` 的 200）。
fn row_text(
    ui: &mut egui::Ui,
    label: &str,
    param: &str,
    tooltip: &str,
    value: &mut String,
    placeholder: &str,
    width: f32,
) -> bool {
    let mut changed = false;
    widgets::labeled_row(
        ui,
        RowLabel::new(label).param(param).tooltip(tooltip),
        |ui| {
            changed = widgets::text_field(ui, ("settings-text", label), value, placeholder, width)
                .changed();
        },
    );
    changed
}

/// 单行开关设置（本软件附加项）。
#[cfg(not(target_arch = "wasm32"))]
fn row_switch(
    ui: &mut egui::Ui,
    label: &str,
    param: &str,
    tooltip: &str,
    value: &mut bool,
) -> bool {
    row_switch_response(ui, label, param, tooltip, value).0
}

/// 单行开关设置，返回（是否变化、开关控件响应）。
fn row_switch_response(
    ui: &mut egui::Ui,
    label: &str,
    param: &str,
    tooltip: &str,
    value: &mut bool,
) -> (bool, egui::Response) {
    let mut changed = false;
    let mut switch_response = None;
    let row_response = widgets::labeled_row(
        ui,
        RowLabel::new(label).param(param).tooltip(tooltip),
        |ui| {
            let response = widgets::switch_field(ui, ("settings-switch", label), value, "");
            changed = response.changed();
            switch_response = Some(response);
        },
    );
    (changed, switch_response.unwrap_or(row_response))
}

/// UI 缩放滑块提示文案（松开生效语义）。
const UI_SCALE_TOOLTIP: &str = "0.75 ~ 2.0；松开滑块后立即生效并自动保存";

/// 一帧内 UI 缩放滑块的结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ScaleSliderResult {
    /// 设置值发生变化（拖动中也为 true；用于标脏/自动保存）。
    changed: bool,
    /// 应提交 UI 缩放（松开滑块，或键盘/数值编辑等非拖动变更）。
    commit: bool,
}

/// 是否提交 UI 缩放：拖动/按住期间只更新设置值（百分比显示、脏标记/自动保存计时），
/// 不调用 UI 缩放/窗口调整；松开滑块或键盘/数值编辑等非拖动变更才提交。
fn scale_slider_commit(changed: bool, dragging: bool, drag_stopped: bool) -> bool {
    (changed && !dragging) || drag_stopped
}

/// UI 缩放滑块本体（75% ~ 200%）；返回结果与响应（测试据此模拟拖动/松开）。
fn scale_slider_widget(ui: &mut egui::Ui, value: &mut f32) -> (ScaleSliderResult, egui::Response) {
    let mut percent = f64::from(*value) * 100.0;
    let response = widgets::slider_field(ui, "settings-scale", &mut percent, 75.0..=200.0, "%");
    let dragging = response.dragged() || response.is_pointer_button_down_on();
    let result = ScaleSliderResult {
        changed: response.changed(),
        commit: scale_slider_commit(response.changed(), dragging, response.drag_stopped()),
    };
    if result.changed {
        *value = (percent / 100.0) as f32;
    }
    (result, response.response)
}

/// UI 缩放行：标签 + 百分比滑块 + 松开生效提示。
fn row_scale_slider(ui: &mut egui::Ui, value: &mut f32) -> (ScaleSliderResult, egui::Response) {
    let mut result = ScaleSliderResult::default();
    let mut slider_response = None;
    let row_response = widgets::labeled_row(
        ui,
        RowLabel::new("UI 缩放")
            .param("ui.scale")
            .tooltip(UI_SCALE_TOOLTIP),
        |ui| {
            let (outcome, response) = scale_slider_widget(ui, value);
            result = outcome;
            slider_response = Some(response);
        },
    );
    (result, slider_response.unwrap_or(row_response))
}

/// 3FUI 平铺分组：无卡片边框，内容直接铺在 20px 内边距的内容区（42 高行/200 标签列由
/// `widgets::labeled_row` 保证）。分组标题由调用方用 `widgets::section_title` 绘制。
/// 设置页容器：二级导航 + 子页内容（20px 内边距）+ 保存页脚。
pub fn show(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) {
    // 旧版任意值先归一化到候选档；归一化属于设置变更，标脏以便自动保存落盘。
    let mut changed = normalize_queue_candidates(&mut state.settings);
    let theme = state.theme;
    sub_nav_panel("settings-subnav", theme.settings_nav_width, &theme).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let filter = state.nav_filter.clone();
        #[cfg(feature = "e2e")]
        {
            if let Some(page) = settings_sub_nav(ui, state.settings_page, &filter) {
                state.settings_page = page;
            }
        }
        #[cfg(not(feature = "e2e"))]
        {
            if let Some(page) = sub_nav(
                ui,
                "settings-subnav-scroll",
                SETTINGS_NAV,
                state.settings_page,
                &filter,
                SettingsPage::title,
            ) {
                state.settings_page = page;
            }
        }
    });

    let page = state.settings_page;
    let mut saved = false;
    let mut save_now = false;
    egui::Frame::NONE
        .inner_margin(egui::Margin::same(20))
        .show(ui, |ui| {
            widgets::page_scroll(ui, ("settings-content", page), |ui| {
                let page_changed = match page {
                    SettingsPage::FfmpegVersions => {
                        let outcome =
                            crate::pages::settings_ffmpeg_versions::render(state, ui, cmd_tx);
                        changed |= outcome.changed;
                        save_now |= outcome.save_requested;
                        false
                    }
                    SettingsPage::QueueRecovery => {
                        let outcome = crate::pages::settings_queue_recovery::render(state, ui);
                        changed |= outcome.changed;
                        save_now |= outcome.save_requested;
                        false
                    }
                    SettingsPage::Interface => render_interface(state, ui),
                    SettingsPage::Behavior => render_behavior(state, ui, cmd_tx),
                    SettingsPage::Schedule => render_schedule(state, ui),
                    SettingsPage::Advanced => render_advanced(state, ui, cmd_tx),
                };
                changed |= page_changed;
                let outcome = save_footer(state, ui, cmd_tx);
                changed |= outcome.changed;
                saved = outcome.saved;
            });
        });

    // 脏标记与自动保存（在子页借用结束后处理）。
    let ctx = ui.ctx().clone();
    let dirty_id = egui::Id::unique(DIRTY_KEY);
    if save_now && !saved {
        // 版本管理操作（添加/移除/分配/重置/排序）：立即保存设置并下发队列热重载。
        if page == SettingsPage::QueueRecovery {
            // 自恢复开关即时生效：先下发运行时开关（即使随后写 Settings.json 失败，
            // 内存/运行时开关也已生效），再立即保存设置。
            let _ = cmd_tx.send(UiCommand::ApplyQueueSelfRecovery);
        }
        let anchor = state.settings_save_anchor;
        request_save(state, &ctx, cmd_tx, anchor);
        saved = true;
    }
    if saved {
        ctx.data_mut(|data| data.remove_temp::<f64>(dirty_id));
        return;
    }
    if changed {
        let now: f64 = ctx.input(|input| input.time);
        ctx.data_mut(|data| data.insert_temp(dirty_id, now));
    }
    if let Some(since) = ctx.data(|data| data.get_temp::<f64>(dirty_id)) {
        let now: f64 = ctx.input(|input| input.time);
        if now - since >= AUTOSAVE_DELAY {
            let anchor = state.settings_save_anchor;
            request_save(state, &ctx, cmd_tx, anchor);
            ctx.data_mut(|data| data.remove_temp::<f64>(dirty_id));
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

/// e2e 构建的设置二级导航：与 `pages::sub_nav` 渲染一致，并记录
/// `settings.tab.<page-id>` 锚点。
#[cfg(feature = "e2e")]
fn settings_sub_nav(
    ui: &mut egui::Ui,
    current: SettingsPage,
    filter: &str,
) -> Option<SettingsPage> {
    let mut clicked = None;
    let scroll_output = egui::ScrollArea::vertical()
        .id_salt("settings-subnav-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for entry in SETTINGS_NAV {
                match *entry {
                    crate::state::NavEntry::Section(text) => widgets::nav_section(ui, text),
                    crate::state::NavEntry::Separator => widgets::nav_separator(ui),
                    crate::state::NavEntry::Page(page) => {
                        let title = page.title();
                        if super::state_filter_matches(filter, title) {
                            let response = widgets::nav_item(ui, title, page == current);
                            record_anchor(&format!("settings.tab.{}", page.id()), &response);
                            if response.clicked() {
                                clicked = Some(page);
                            }
                        }
                    }
                }
            }
        });
    crate::wheel::record_scroll_target(
        ui,
        &scroll_output,
        crate::wheel::TargetKind::Rows,
        crate::theme::current(ui.ctx()).item_height,
    );
    clicked
}

/// 保存页脚的操作结果。
struct SaveOutcome {
    /// 页脚自身有控件变化（目前恒为 false，保留扩展位）。
    changed: bool,
    /// 点击了「立即保存」。
    saved: bool,
}

fn save_footer(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) -> SaveOutcome {
    #[cfg(not(target_arch = "wasm32"))]
    let theme = state.theme;
    ui.add_space(8.0);
    let mut outcome = SaveOutcome {
        changed: false,
        saved: false,
    };
    flat_group(ui, |ui| {
        ui.horizontal(|ui| {
            let save = widgets::primary_button(ui, "立即保存");
            record_anchor("settings.save", &save);
            // ExFloatingTip：保存结果与「设置提示」都锚定到「立即保存」按钮；自动保存也复用
            // 最近一帧的按钮矩形（设置页每帧渲染页脚，矩形有效）。
            state.settings_save_anchor = Some(save.rect);
            if save.clicked() {
                request_save(state, ui.ctx(), cmd_tx, Some(save.rect));
                outcome.saved = true;
            }
            let reprobe = widgets::secondary_button(ui, "重新探测 ffmpeg");
            record_anchor("settings.reprobe", &reprobe);
            if reprobe.clicked() {
                state.info_at(reprobe.rect, "正在重新探测 ffmpeg 能力…");
                let _ = cmd_tx.send(UiCommand::RecheckFfmpeg);
            }
        });
        ui.add_space(4.0);
        // 原生：显示 Settings.json 路径。Web 不显示本机 Settings.json 路径（无对应信息，静默省略）。
        #[cfg(not(target_arch = "wasm32"))]
        {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "Settings.json：{}",
                        state.data.settings_file.display()
                    ))
                    .size(theme.font_small)
                    .color(theme.text_weak),
                )
                .truncate(),
            );
        }
    });
    outcome
}

/// 清理自定义编码器列表（trim、空条目/空参数剔除、显示名与命令行名互为回退）。
fn sanitize_custom_encoders(state: &mut AppState) {
    state.settings.custom_video_encoders.retain_mut(|encoder| {
        encoder.display_name = encoder.display_name.trim().to_owned();
        encoder.command_name = encoder.command_name.trim().to_owned();
        encoder.params = encoder
            .params
            .iter()
            .map(|param| param.trim().to_owned())
            .filter(|param| !param.is_empty())
            .collect();
        if encoder.display_name.is_empty() && encoder.command_name.is_empty() {
            return false;
        }
        if encoder.display_name.is_empty() {
            encoder.display_name = encoder.command_name.clone();
        }
        if encoder.command_name.is_empty() {
            encoder.command_name = encoder.display_name.clone();
        }
        true
    });
}

/// 校验 + 清理 + 应用主题 + 请求应用层保存。
///
/// `anchor`：校验警告的锚点（「立即保存」按钮矩形；自动保存复用最近一帧矩形）。有锚点时用
/// `notify_at`（ExFloatingTip 锚定触发控件），无锚点（例如页面未渲染页脚）退回无锚点通知。
fn request_save(
    state: &mut AppState,
    ctx: &egui::Context,
    cmd_tx: &Sender<UiCommand>,
    anchor: Option<egui::Rect>,
) {
    sanitize_custom_encoders(state);
    let notes = state.settings.validate_and_fix();
    if !notes.is_empty() {
        // 路径不可用时只提示、不清空，因此这里用中性「设置提示」而非「已自动修正」。
        let text = format!("设置提示：{}", notes.join("；"));
        if let Some(anchor) = anchor {
            state.notify_at(NotificationLevel::Warning, anchor, text);
        } else {
            state.notify(NotificationLevel::Warning, text);
        }
    }
    apply_live_theme(state, ctx);
    let _ = cmd_tx.send(UiCommand::SaveSettings);
}

/// 立即应用主题/缩放/动画（System 读 egui 系统主题信号）。
fn apply_live_theme(state: &mut AppState, ctx: &egui::Context) {
    state.scale = sanitize_scale(state.settings.ui.scale);
    let mut theme = Theme::for_mode_ctx(ctx, state.settings.ui.theme);
    theme.animations = state.settings.ui.animations;
    state.theme = theme;
    theme.apply(ctx, state.scale);
    ctx.request_repaint();
}

/// 保存设置后重载队列运行时设置（3FUI「改动立即生效」）。
///
/// UI crate 不直接依赖 app 的 `QueueWiring`：通过启动时安装的全局队列桥转发
/// （[`QueueBridge::reload_settings`] 默认空实现，测试/截图等未接线环境安全降级）。
/// `ui::app` 的保存流程在 Settings.json 写入成功后调用本函数（可注入桥以便测试）。
pub(crate) fn reload_queue_settings(
    queue_bridge: Option<Arc<dyn QueueBridge>>,
    settings: &Settings,
) {
    if let Some(queue_bridge) = queue_bridge {
        queue_bridge.reload_settings(settings);
    }
}

// ---------------------------------------------------------------------------
// 界面显示
// ---------------------------------------------------------------------------

fn render_interface(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    render_interface_for_host(state, ui, WindowBackendHost::current())
}

/// 界面显示页（按注入宿主决定 Linux 专属“窗口后端”设置是否显示；测试可模拟 Windows）。
fn render_interface_for_host(
    state: &mut AppState,
    ui: &mut egui::Ui,
    host: WindowBackendHost,
) -> bool {
    let mut changed = false;
    let mut live_changed = false;
    // Web/WASM：无原生窗口边框/后端；宿主固定为 Other，下面的桌面窗口设置整块 cfg 掉。
    #[cfg(target_arch = "wasm32")]
    let _ = host;

    // 3FUI `Form_v6_设置_界面显示`（Designer y 序）：
    // 全局字体（y20 标题 + Panel2 combo 300）→ 界面主题(y85 + Panel3 combo 300)
    // → 窗口圆角（y170 + Panel4 combo 200；本软件设置模型无该字段，按设计留空）。
    flat_group(ui, |ui| {
        widgets::section_title(ui, "全局字体");
        setting_note(
            ui,
            "在 150% 以及更低 DPI 下使用可以尝试 LakeUI 视觉中的矢量几何绘制",
        );
        let font_changed = {
            let mut changed_row = false;
            let response = settings_row(ui, |ui| {
                let field_response = widgets::text_field(
                    ui,
                    ("settings-text", "全局字体"),
                    &mut state.settings.ui.font,
                    "留空 = 捆绑字体",
                    SETTINGS_FONT_WIDTH,
                );
                changed_row = field_response.changed();
                record_anchor("settings.ui.font", &field_response);
            });
            response.on_hover_text(
                "留空使用捆绑的 HarmonyOS Sans SC；输入系统已安装的字体族名（fontconfig，如 Noto Sans CJK SC）后立即应用，找不到时回退捆绑字体",
            );
            changed_row
        };
        changed |= font_changed;
        if font_changed {
            crate::theme::install_fonts(ui.ctx(), &state.settings.ui.font);
        }
        // 界面语言：本软件固定 zh-CN（3FUI 界面语言由安装包决定，无该设置项）。
        widgets::labeled_row(
            ui,
            RowLabel::new("界面语言")
                .param("ui.language")
                .tooltip("v1 固定简体中文"),
            |ui| {
                widgets::chip(ui, "zh-CN（v1 固定）", state.theme.accent);
            },
        );
    });

    flat_group(ui, |ui| {
        // 3FUI `HCL_界面主题` y85：标题 + 说明；Panel3 y128：300 宽下拉在行首。
        // 行尾补一个「主题模式」短标签（本软件的字段名，保持设置页字段可读）。
        widgets::section_title(ui, "界面主题");
        setting_note(ui, "选择应用使用的浅色模式或深色模式配色，也可跟随系统设置");
        let mut mode = state.settings.ui.theme;
        let mut mode_changed = false;
        settings_row(ui, |ui| {
            mode_changed = settings_combo_anchored(
                ui,
                "界面主题",
                "settings.ui.theme",
                &mut mode,
                &THEME_MODE_OPTIONS,
                SETTINGS_WIDE_COMBO_WIDTH,
            );
            ui.add_space(widgets::FORM_LABEL_GAP);
            widgets::wrapped_label(
                ui,
                "主题模式".to_owned(),
                state.theme.text,
                state.theme.font_body,
            );
        });
        if mode_changed {
            state.settings.ui.theme = mode;
            changed = true;
            live_changed = true;
        }
    });

    // 本软件附加：缩放 / 动画 / 标题栏 / 窗口边框与后端（3FUI 界面显示页没有这些项；
    // 其中「窗口圆角」因核心设置模型没有字段而无法在本任务实现，按设计留空。
    flat_group(ui, |ui| {
        widgets::section_title(
            ui,
            if cfg!(target_arch = "wasm32") {
                "缩放与动画"
            } else {
                "窗口与缩放"
            },
        );
        let (scale_result, scale_response) = row_scale_slider(ui, &mut state.settings.ui.scale);
        record_anchor("settings.ui.scale", &scale_response);
        // 拖动中只标脏（自动保存计时），不触发即时缩放/窗口调整；松开或非拖动变更才提交。
        changed |= scale_result.changed;
        live_changed |= scale_result.commit;

        let (animations, animations_response) = row_switch_response(
            ui,
            "界面动画",
            "ui.animations",
            "关闭后控件状态切换无过渡动画",
            &mut state.settings.ui.animations,
        );
        record_anchor("settings.ui.animations", &animations_response);
        changed |= animations;
        live_changed |= animations;

        // 原生桌面标题栏/窗口边框/窗口后端设置：Web 端没有等价物（Web 顶栏由 web 壳提供，
        // 服务启停归容器管理器），整块不编译、不显示，避免出现“窗口边框/系统标题栏”等误导项。
        #[cfg(not(target_arch = "wasm32"))]
        {
            changed |= row_switch(
                ui,
                "标题栏状态",
                "ui.titlebar_status",
                "标题栏中央显示 CPU / 内存 / GPU 状态",
                &mut state.settings.ui.titlebar_status,
            );

            // 窗口边框：Auto/Custom 都使用自绘标题栏（v0.4.x 起默认自绘）；System 用桌面环境装饰。
            // 启动时读取，运行中不切换，所以这里只保存设置并提示重启。
            let mut window_chrome = state.settings.ui.window_chrome;
            let mut window_chrome_changed = false;
            widgets::labeled_row(
                ui,
                RowLabel::new("窗口边框").param("ui.window_chrome").tooltip(
                    "自动（推荐）：统一使用自绘标题栏；系统标题栏为可选，修改需重启后生效",
                ),
                |ui| {
                    window_chrome_changed = settings_combo(
                        ui,
                        "窗口边框",
                        &mut window_chrome,
                        &[
                            (WindowChromeMode::Auto, "自动（推荐：统一自绘标题栏）"),
                            (WindowChromeMode::Custom, "自绘标题栏"),
                            (WindowChromeMode::System, "系统标题栏"),
                        ],
                        SETTINGS_WINDOW_COMBO_WIDTH,
                    );
                },
            );
            if window_chrome_changed {
                state.settings.ui.window_chrome = window_chrome;
                changed = true;
            }
            widgets::wrapped_label(
                ui,
                "自动（推荐）：统一使用自绘标题栏，与软件深色视觉风格一致。\
             选择「系统标题栏」时由桌面环境绘制标题栏。\
             也可用环境变量 FFMPEGFREEUI_RS_WINDOW_CHROME=system|custom|auto 覆盖。\
             窗口边框修改需重启后生效。",
                state.theme.text_weak,
                state.theme.font_small,
            );
            ui.add_space(10.0);
            // 窗口后端（仅 Linux 有效）：Wayland 原生的 winit 0.30 不支持文件拖放；X11/XWayland 支持。
            // Windows/macOS 的窗口由系统管理，此设置无作用：隐藏整行与说明（不显示无效选项）。
            if window_backend_setting_available(host) {
                let mut linux_backend = state.settings.ui.linux_backend;
                let mut backend_changed = false;
                widgets::labeled_row(
                ui,
                RowLabel::new("窗口后端").param("ui.linux_backend").tooltip(
                    "自动：有 Wayland 用原生；X11（XWayland）支持从文件管理器拖拽文件；修改需重启生效",
                ),
                |ui| {
                    backend_changed = settings_combo(
                        ui,
                        "窗口后端",
                        &mut linux_backend,
                        &[
                            (LinuxBackend::Auto, "自动（推荐：Wayland 原生 / 否则 X11）"),
                            (LinuxBackend::X11, "X11 / XWayland（支持拖拽文件）"),
                            (LinuxBackend::Wayland, "Wayland 原生"),
                        ],
                        SETTINGS_WINDOW_COMBO_WIDTH,
                    );
                },
            );
                if backend_changed {
                    state.settings.ui.linux_backend = linux_backend;
                    changed = true;
                }
                widgets::wrapped_label(
                    ui,
                    "Wayland 原生模式不支持「从文件管理器拖拽文件到窗口」（winit 0.30 的后端限制），\
                 可用准备文件页的「浏览文件…/浏览文件夹…」，或选择 X11 后端后重启以启用拖拽。\
                 也可用环境变量 FFMPEGFREEUI_RS_BACKEND=x11|wayland|auto 覆盖；后端修改需重启后生效。",
                    state.theme.text_weak,
                    state.theme.font_small,
                );
            }
        }
    });

    if live_changed {
        apply_live_theme(state, ui.ctx());
    }
    changed
}

// ---------------------------------------------------------------------------
// 功能设定（行为选项 + Primary 能力探测状态）
// ---------------------------------------------------------------------------

fn render_behavior(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) -> bool {
    let mut changed = false;

    // 3FUI `Form_v6_设置_功能设定` 上→下（Designer y 序）：行为下拉
    // （combo x=0 + HCL 说明 x=200）。v0.11.2 移除两个死设置（参数面板重置/独立参数面板
    // 自动切预设管理）后不再显示这两行。
    // v0.11.0 已移除“设置工作目录”（子进程继承应用当前目录）与旧手动路径设置；
    // 本软件的 ffmpeg 能力探测/关闭行为为附加分组，放在 3FUI 行之后。
    flat_group(ui, |ui| {
        // 3FUI 的行为行是相邻的 42 高 ModernPanel（y 间隔 42），不额外留行间距。
        ui.spacing_mut().item_spacing.y = 0.0;
        // 桌面专属行为项：原生可编辑；Web 端静默隐藏（不提交 PATCH，见 ui-web core::settings）。
        #[cfg(not(target_arch = "wasm32"))]
        {
            changed |= row_combo_inline(
                ui,
                "有任务时系统要保持什么状态",
                "有任务时系统保持状态：阻止系统休眠（默认）/ 阻止显示器超时关闭 / 默认状态（不推荐）",
                &mut state.settings.behavior.system_state_while_running,
                &SYSTEM_STATE_OPTIONS,
                SETTINGS_COMBO_WIDTH,
                "behavior.system_state_while_running",
            );
            changed |= row_combo_inline(
                ui,
                "是否启用提示音",
                "全部任务完成后播放提示音：有任务出错时播放错误音，否则播放完成音（默认启用）",
                &mut state.settings.behavior.play_finished_sound,
                &SOUND_OPTIONS,
                SETTINGS_COMBO_WIDTH,
                "behavior.play_finished_sound",
            );
        }
        let mut auto_start = state.settings.queue.auto_start;
        if row_combo_inline(
            ui,
            "是否自动开始任务",
            "队列中有任务时自动开始处理（受自动开始数量约束）",
            &mut auto_start,
            &AUTO_START_OPTIONS,
            SETTINGS_COMBO_WIDTH,
            "behavior.auto_start",
        ) {
            state.settings.queue.auto_start = auto_start;
            changed = true;
        }
        changed |= row_combo_inline(
            ui,
            "你这任务正经吗？",
            "任务名称混淆方式：默认 / 我请来了喵喵星神（整名替换为「喵」）/ 华强买瓜宇宙（随机台词）；入队时套用",
            &mut state.settings.behavior.task_name_obfuscation,
            &TASK_NAME_OPTIONS,
            SETTINGS_COMBO_WIDTH,
            "behavior.task_name_obfuscation",
        );
        // Web 端没有「删除到回收站」：两态、默认彻底删除；旧值 0 按彻底删除显示/处理。
        let web = cfg!(target_arch = "wasm32");
        changed |= normalize_failed_output_delete_for_web(
            web,
            &mut state.settings.behavior.failed_output_delete,
        );
        changed |= row_combo_inline(
            ui,
            "任务失败或手动停止时是否删除报废 MP4",
            failed_output_delete_hint(web),
            &mut state.settings.behavior.failed_output_delete,
            failed_output_delete_options(web),
            SETTINGS_COMBO_WIDTH,
            "behavior.failed_output_delete",
        );
        changed |= row_combo_inline(
            ui,
            "编码队列项底部显示最新日志",
            "队列页任务名称下方显示最新一行原始日志（默认「显示」）",
            &mut state.settings.queue.show_latest_log,
            &SHOW_HIDE_OPTIONS,
            SETTINGS_COMBO_WIDTH,
            "behavior.show_latest_log",
        );
        changed |= row_combo_inline(
            ui,
            "编码队列任务日志保留行数",
            "任务日志窗口保留的总行数软上限（默认「保留 500 行」）；超限时只裁进度行，非进度日志永不裁剪",
            &mut state.settings.queue.log_keep,
            &LOG_KEEP_OPTIONS,
            SETTINGS_COMBO_WIDTH,
            "behavior.log_keep",
        );
        // 3FUI 6.6.2 追加项：每个任务的进度日志保留条数（默认关闭）。
        changed |= row_combo_inline(
            ui,
            "每个编码任务的进度日志保留条数",
            "每个任务单独保留的进度日志条数（默认「关闭」）；非进度日志永不裁剪",
            &mut state.settings.queue.progress_log_keep,
            &PROGRESS_LOG_KEEP_OPTIONS,
            SETTINGS_COMBO_WIDTH,
            "behavior.progress_log_keep",
        );
        changed |= row_combo_inline(
            ui,
            "编码队列任务日志窗口底部显示当前任务性能计数器",
            "任务日志窗口底部显示当前任务性能计数器（默认「显示」）",
            &mut state.settings.queue.log_performance,
            &SHOW_HIDE_OPTIONS,
            SETTINGS_COMBO_WIDTH,
            "behavior.log_performance",
        );
        setting_note(
            ui,
            "任务名称混淆在任务加入队列时套用；处理器核心在「性能调度」页设置。",
        );
    });

    // 诊断信息放最后（本软件附加；3FUI 功能设定页没有能力探测区）。
    flat_group(ui, |ui| {
        widgets::section_title(ui, "ffmpeg 能力探测");
        setting_note(
            ui,
            "当前使用「主要编码任务」功能解析的 FFmpeg；路径与多版本分配请在「FFmpeg 版本管理」中设置。",
        );
        render_capabilities(state, ui);
    });

    // 本软件附加：关闭行为说明（3FUI 关闭流程在 FormMain 中，设置页没有该项）。
    // Web 端由容器管理器启停服务、浏览器管理标签页，不存在“关闭窗口即退出”的桌面流程。
    #[cfg(not(target_arch = "wasm32"))]
    flat_group(ui, |ui| {
        widgets::labeled_row(
            ui,
            RowLabel::new("关闭行为").param("（v1 固定）"),
            |ui| {
                widgets::wrapped_label(
                    ui,
                    "关闭窗口即退出；有运行中/暂停任务时会先确认，退出后任务不会被终止，\
                     重启后队列自动恢复并显示为断开。",
                    state.theme.text_secondary,
                    state.theme.font_small,
                );
            },
        );
    });
    changed
}

/// 能力探测状态卡片内容。
fn render_capabilities(state: &AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    if state.capabilities_probing {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(16.0));
            ui.label(
                egui::RichText::new("正在探测 ffmpeg 版本/编码器/滤镜/硬件加速…")
                    .color(theme.text_secondary),
            );
        });
        return;
    }
    if let Some(error) = &state.capabilities_error {
        let error = with_ffmpeg_permission_hint(error.clone());
        ui.horizontal(|ui| {
            widgets::chip(ui, "探测失败", theme.error);
            widgets::wrapped_label(ui, error, theme.error, theme.font_small);
        });
        return;
    }
    let Some(capabilities) = &state.capabilities else {
        ui.horizontal(|ui| {
            widgets::chip(ui, "尚未探测", theme.warning);
            widgets::wrapped_label(
                ui,
                "启动时会自动探测；也可点上方「重新探测 ffmpeg」。",
                theme.text_secondary,
                theme.font_small,
            );
        });
        return;
    };

    if let Some(paths) = &state.ffmpeg_paths {
        capability_row(ui, "ffmpeg", &paths.ffmpeg.to_string_lossy());
        capability_row(ui, "ffprobe", &paths.ffprobe.to_string_lossy());
        if let Some(ffplay) = &paths.ffplay {
            capability_row(ui, "ffplay", &ffplay.to_string_lossy());
        }
    }
    capability_row(ui, "版本", &capabilities.version.to_string());
    let raw_first_line = capabilities
        .raw_version
        .lines()
        .next()
        .unwrap_or("")
        .to_owned();
    if !raw_first_line.is_empty() {
        widgets::labeled_row(ui, RowLabel::new("版本原始行"), |ui| {
            widgets::wrapped_label(ui, raw_first_line, theme.text_secondary, theme.font_small);
        });
    }
    if let Some(notice) = capabilities.legacy_notice() {
        widgets::wrapped_label(ui, notice, theme.warning, theme.font_small);
    }
    ui.horizontal(|ui| {
        widgets::chip(
            ui,
            &format!("编码器 {}", capabilities.encoders.len()),
            theme.accent,
        );
        widgets::chip(
            ui,
            &format!("滤镜 {}", capabilities.filters.len()),
            theme.accent,
        );
        widgets::chip(
            ui,
            &format!("硬件加速 {}", capabilities.hwaccels.len()),
            theme.accent,
        );
        widgets::chip(
            ui,
            &format!("容器格式 {}", capabilities.formats.len()),
            theme.accent,
        );
    });
    capability_row(ui, "探测时间", &relative_time(capabilities.probed_at));
    if capabilities.encoders.is_empty() && capabilities.filters.is_empty() {
        widgets::wrapped_label(
            ui,
            "探测结果为空：请确认 ffmpeg 可正常执行（在终端运行 `ffmpeg -encoders` 验证）。",
            theme.error,
            theme.font_small,
        );
    }
}

/// 一行「名称：值 + 复制」。
fn capability_row(ui: &mut egui::Ui, label: &str, value: &str) {
    let font_size = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .map(|font| font.size)
        .unwrap_or(13.0);
    widgets::labeled_row(ui, RowLabel::new(label), |ui| {
        widgets::wrapped_label(ui, value.to_owned(), ui.visuals().text_color(), font_size);
        let _ = widgets::copy_button(ui, value);
    });
}

/// Unix 秒 → 相对时间（探测时间展示用）。
fn relative_time(unix_seconds: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    if unix_seconds == 0 || unix_seconds > now {
        return "未知".to_owned();
    }
    let diff = now - unix_seconds;
    match diff {
        0..=5 => "刚刚".to_owned(),
        6..=59 => format!("{diff} 秒前"),
        60..=3599 => format!("{} 分钟前", diff / 60),
        3600..=86399 => format!("{} 小时前", diff / 3600),
        _ => format!("{} 天前", diff / 86400),
    }
}

// ---------------------------------------------------------------------------
// 性能调度
// ---------------------------------------------------------------------------

fn render_schedule(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let mut changed = false;

    // 3FUI `Form_v6_设置_性能调度`（Designer y 序）：
    // 处理器核心（HCL y20 + Panel2 y45：MTB 200；v0.11.2 移除未接线的快速填写占位）
    // → 自动开始数量(HCL y87 + Panel1 y132 combo 200)
    // → 编码队列刷新速度(HCL y174 + Panel3 y219 combo 200)。
    flat_group(ui, |ui| {
        widgets::section_title(ui, "处理器核心");
        setting_note(ui, "任务处理器里的处理器相关性，仅对新任务生效");
        settings_row(ui, |ui| {
            let affinity_response = widgets::text_field(
                ui,
                ("settings-text-short", "处理器核心"),
                &mut state.settings.queue.processor_affinity,
                "",
                SETTINGS_COMBO_WIDTH,
            );
            changed = affinity_response.changed();
            record_anchor("schedule.processor_affinity", &affinity_response);
        });
    });

    flat_group(ui, |ui| {
        widgets::section_title(ui, "自动开始数量");
        setting_note(ui, "视频建议 1，音频或图片可以尝试按照 CPU 核心数量");
        let mut concurrency = state.settings.queue.concurrency;
        let mut row_changed = false;
        settings_row(ui, |ui| {
            row_changed = settings_combo_anchored(
                ui,
                "自动开始数量",
                "schedule.concurrency",
                &mut concurrency,
                &AUTO_START_COUNT_OPTIONS,
                SETTINGS_COMBO_WIDTH,
            );
        });
        if row_changed {
            state.settings.queue.concurrency = concurrency;
            changed = true;
        }
    });

    flat_group(ui, |ui| {
        widgets::section_title(ui, "编码队列刷新速度");
        setting_note(ui, "低性能设备可以降低来节约不必要的开支");
        let mut refresh = state.settings.queue.refresh_interval_ms;
        let mut row_changed = false;
        settings_row(ui, |ui| {
            row_changed = settings_combo_anchored(
                ui,
                "编码队列刷新速度",
                "schedule.refresh_interval",
                &mut refresh,
                &REFRESH_INTERVAL_OPTIONS,
                SETTINGS_COMBO_WIDTH,
            );
        });
        if row_changed {
            state.settings.queue.refresh_interval_ms = refresh;
            changed = true;
        }
    });
    changed
}

// ---------------------------------------------------------------------------
// 高级（自定义编码器 / 数据目录 / 缓存）
// ---------------------------------------------------------------------------

/// 高级页（Web 分支）：自定义视频编码器只读展示（原生标签/说明，无额外 Web 文案）；
/// 本机数据目录与能力缓存清理在 Web 无对应物，静默隐藏。
#[cfg(target_arch = "wasm32")]
fn render_advanced(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) -> bool {
    render_advanced_web(state, ui);
    false
}

#[cfg(target_arch = "wasm32")]
fn render_advanced_web(state: &AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    flat_group(ui, |ui| {
        widgets::section_title(ui, "自定义视频编码器");
        if state.settings.custom_video_encoders.is_empty() {
            widgets::chip(ui, "（无自定义编码器）", theme.text_weak);
        } else {
            for (index, encoder) in state.settings.custom_video_encoders.iter().enumerate() {
                widgets::section_title(ui, format!("编码器 #{}", index + 1));
                widgets::wrapped_label(
                    ui,
                    format!("显示名称：{}", encoder.display_name),
                    theme.text,
                    theme.font_body,
                );
                widgets::wrapped_label(
                    ui,
                    format!("命令行名：{}", encoder.command_name),
                    theme.text_secondary,
                    theme.font_small,
                );
                if !encoder.params.is_empty() {
                    widgets::wrapped_label(
                        ui,
                        format!("附加参数：{}", encoder.params.join(" ")),
                        theme.text_secondary,
                        theme.font_small,
                    );
                }
                ui.add_space(4.0);
            }
        }
    });
}

/// 高级页（原生）：自定义编码器编辑 + 本机数据目录 + 能力探测缓存清理。
#[cfg(not(target_arch = "wasm32"))]
fn render_advanced(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) -> bool {
    let changed = render_custom_encoders(state, ui);

    flat_group(ui, |ui| {
        widgets::section_title(ui, "数据目录（便携模式）");
        let root = state.data.root.to_string_lossy().into_owned();
        let settings_file = state.data.settings_file.to_string_lossy().into_owned();
        let preset_dir = state.data.preset_dir.to_string_lossy().into_owned();
        let cache_dir = state.data.cache_dir.to_string_lossy().into_owned();
        let log_dir = state.data.log_dir.to_string_lossy().into_owned();
        for (label, text) in [
            ("数据根目录", root),
            ("设置文件", settings_file),
            ("预设目录", preset_dir),
            ("缓存目录", cache_dir),
            ("日志目录", log_dir),
        ] {
            widgets::labeled_row(ui, RowLabel::new(label), |ui| {
                widgets::wrapped_label(
                    ui,
                    text.clone(),
                    state.theme.text_secondary,
                    state.theme.font_small,
                );
                let _ = widgets::copy_button(ui, &text);
            });
        }
        widgets::wrapped_label(
            ui,
            "数据目录由 --data-dir 或 FFMPEGFREEUI_RS_DATA_DIR 决定（默认：可执行文件目录/data）；\
             更换目录需重启应用。",
            state.theme.text_weak,
            state.theme.font_small,
        );
    });

    flat_group(ui, |ui| {
        widgets::section_title(ui, "能力探测缓存");
        let cache_path = state.data.cache_dir.join("ffmpeg-capabilities.json");
        let exists = cache_path.is_file();
        let cache_text = cache_path.to_string_lossy().into_owned();
        widgets::wrapped_label(
            ui,
            format!("缓存文件（Cache/ffmpeg-capabilities.json）：{cache_text}"),
            state.theme.text_secondary,
            state.theme.font_small,
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if exists {
                widgets::chip(ui, "缓存存在（平台层可选启用）", state.theme.success);
            } else {
                widgets::chip(ui, "暂无缓存文件", state.theme.text_weak);
            }
            if exists {
                let clear = widgets::danger_button(ui, "清除缓存文件");
                if clear.clicked() {
                    // ExFloatingTip：清除结果锚定触发按钮（UiCommand 携带按钮矩形）。
                    clear_capability_cache(&cache_path, cmd_tx, clear.rect);
                }
            }
        });
    });
    changed
}

/// 删除 ffmpeg 能力探测缓存文件，并把结果通知锚定到触发按钮。
#[cfg(not(target_arch = "wasm32"))]
fn clear_capability_cache(
    cache_path: &std::path::Path,
    cmd_tx: &Sender<UiCommand>,
    anchor: egui::Rect,
) {
    match std::fs::remove_file(cache_path) {
        Ok(()) => {
            let _ = cmd_tx.send(UiCommand::notify_with_anchor(
                NotificationLevel::Success,
                anchor,
                "已清除 ffmpeg 能力探测缓存",
            ));
        }
        Err(error) => {
            let _ = cmd_tx.send(UiCommand::notify_with_anchor(
                NotificationLevel::Error,
                anchor,
                format!("清除缓存失败：{error}"),
            ));
        }
    }
}

/// 自定义视频编码器列表编辑。
#[cfg(not(target_arch = "wasm32"))]
fn render_custom_encoders(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let mut changed = false;
    flat_group(ui, |ui| {
        widgets::section_title(ui, "自定义视频编码器");
        widgets::wrapped_label(
            ui,
            "显示名用于预设与界面；命令行名传给 ffmpeg `-c:v`；附加参数每行一个参数片段，\
             按原样追加（v1 按纯文本保存）。空条目在保存时自动清理。",
            state.theme.text_secondary,
            state.theme.font_small,
        );
        ui.add_space(4.0);
        let mut remove_index: Option<usize> = None;
        let count = state.settings.custom_video_encoders.len();
        let list_row_height = state.theme.row_height;
        let encoder_scroll = egui::ScrollArea::vertical()
            .id_salt("custom-encoders-scroll")
            .max_height(CUSTOM_ENCODER_LIST_MAX_HEIGHT)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for index in 0..count {
                    let theme = state.theme;
                    let encoder = &mut state.settings.custom_video_encoders[index];
                    egui::Frame::NONE
                        .fill(theme.translucent_panel())
                        .corner_radius(theme.corner_md())
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                widgets::section_title(ui, format!("编码器 #{}", index + 1));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if widgets::danger_button(ui, "删除").clicked() {
                                            remove_index = Some(index);
                                        }
                                    },
                                );
                            });
                            changed |= row_text(
                                ui,
                                "显示名称",
                                "display_name",
                                "预设中保存的名称（如 libx264（自定义））",
                                &mut encoder.display_name,
                                "例如 libx264（自定义）",
                                SETTINGS_TEXT_WIDTH,
                            );
                            changed |= row_text(
                                ui,
                                "命令行名",
                                "command_name",
                                "传给 ffmpeg -c:v 的名称（如 libx264、h264_vaapi）",
                                &mut encoder.command_name,
                                "例如 h264_vaapi",
                                SETTINGS_TEXT_WIDTH,
                            );
                            widgets::labeled_row(
                                ui,
                                RowLabel::new("附加参数")
                                    .param("params")
                                    .tooltip("每行一个参数片段，例如 -preset medium"),
                                |ui| {
                                    let selection_id =
                                        egui::Id::unique(("encoder-param-selected", index));
                                    let mut selected = ui.ctx().data(|data| {
                                        data.get_temp::<Option<usize>>(selection_id)
                                            .unwrap_or_default()
                                    });
                                    let outcome = widgets::editable_list(
                                        ui,
                                        ("encoder-params", index),
                                        &mut encoder.params,
                                        &mut selected,
                                        CUSTOM_ENCODER_PARAMS_MAX_HEIGHT,
                                    );
                                    ui.ctx().data_mut(|data| {
                                        data.insert_temp(selection_id, selected);
                                    });
                                    match outcome.action {
                                        Some(ListAction::Remove(i)) if i < encoder.params.len() => {
                                            encoder.params.remove(i);
                                            changed = true;
                                        }
                                        Some(ListAction::MoveUp(i)) if i > 0 => {
                                            encoder.params.swap(i - 1, i);
                                            changed = true;
                                        }
                                        Some(ListAction::MoveDown(i))
                                            if i + 1 < encoder.params.len() =>
                                        {
                                            encoder.params.swap(i, i + 1);
                                            changed = true;
                                        }
                                        _ => {}
                                    }
                                    changed |= outcome.changed;
                                    if widgets::secondary_button(ui, "添加参数").clicked() {
                                        encoder.params.push(String::new());
                                        changed = true;
                                    }
                                },
                            );
                        });
                    ui.add_space(6.0);
                }
            });
        crate::wheel::record_scroll_target(
            ui,
            &encoder_scroll,
            crate::wheel::TargetKind::Rows,
            list_row_height,
        );
        if let Some(index) = remove_index {
            state.settings.custom_video_encoders.remove(index);
            changed = true;
        }
        ui.horizontal(|ui| {
            if widgets::secondary_button(ui, "添加自定义编码器").clicked() {
                state
                    .settings
                    .custom_video_encoders
                    .push(CustomVideoEncoder::new("", ""));
                changed = true;
            }
            widgets::chip(
                ui,
                &format!(
                    "共 {} 个自定义编码器",
                    state.settings.custom_video_encoders.len()
                ),
                state.theme.accent,
            );
        });
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::settings::SETTINGS_ROW_HEIGHT;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
    use std::path::PathBuf;

    fn test_state(tag: &str) -> AppState {
        let root: PathBuf = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-settings-ui-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        AppState::new(DataPaths::from_root(root), Settings::default())
    }

    /// 递归收集本帧绘制的全部文本（egui 无公开 DOM，渲染测试用它断言「文案存在」）。
    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
        collect_text_positions(output)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    /// 递归收集本帧绘制的全部文本及其左上角 y 坐标（断言 3FUI Designer y 序）。
    fn collect_text_positions(output: &egui::FullOutput) -> Vec<(String, f32)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, f32)>) {
            match shape {
                egui::Shape::Text(text) => out.push((text.galley.text().to_owned(), text.pos.y)),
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

    /// 无头渲染设置页指定子页两帧，返回第二帧绘制出的全部文本。
    fn render_settings_texts(
        page: SettingsPage,
        mutate: impl FnOnce(&mut AppState),
    ) -> (AppState, Vec<String>) {
        let mut state = test_state(&format!("render-{}", page.id()));
        state.settings_page = page;
        mutate(&mut state);
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 2400.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                show(&mut state, ui, &cmd_tx);
            });
            texts = collect_texts(&output);
            // 测试里没有真实后端消费纹理增量；显式清理，避免 epaint 的 drop 断言。
            output.textures_delta.clear();
        }
        (state, texts)
    }

    /// 无头渲染设置页指定子页两帧，返回第二帧绘制出的全部文本及 y 坐标。
    fn render_settings_positions(
        page: SettingsPage,
        mutate: impl FnOnce(&mut AppState),
    ) -> Vec<(String, f32)> {
        let mut state = test_state(&format!("render-pos-{}", page.id()));
        state.settings_page = page;
        mutate(&mut state);
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut positions = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 2400.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                show(&mut state, ui, &cmd_tx);
            });
            positions = collect_text_positions(&output);
            output.textures_delta.clear();
        }
        positions
    }

    fn assert_has_text(texts: &[String], needle: &str) {
        assert!(
            texts.iter().any(|text| text.contains(needle)),
            "设置页应渲染文案「{needle}」，实际文本：{texts:#?}"
        );
    }

    #[test]
    fn theme_mode_labels_are_plain_three_options() {
        let labels: Vec<&str> = THEME_MODE_OPTIONS.iter().map(|(_, label)| *label).collect();
        assert_eq!(labels, ["跟随系统", "浅色模式", "深色模式"]);
        let (state, texts) = render_settings_texts(SettingsPage::Interface, |_| {});
        assert_eq!(
            state.settings.ui.theme,
            ffmpegfreeui_rs_core::settings::ThemeMode::Dark,
            "默认主题仍为深色"
        );
        assert_has_text(&texts, "深色模式");
        for unwanted in [
            "Windows",
            "社区",
            "3FUI",
            "（由社区维护）",
            "（3FUI 原生设计）",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(unwanted)),
                "主题下拉不应再出现「{unwanted}」：{texts:#?}"
            );
        }
    }

    #[test]
    fn settings_page_queue_recovery_id_and_warning() {
        // 页面 id/标题/导航顺序与页面内容（标题/说明/下拉两项/SSD 代价/恢复限制/强警示）。
        assert_eq!(SettingsPage::QueueRecovery.id(), "queue-recovery");
        assert_eq!(SettingsPage::QueueRecovery.title(), "编码队列自恢复");
        let nav_pages: Vec<SettingsPage> = crate::state::SETTINGS_NAV
            .iter()
            .filter_map(|entry| match entry {
                crate::state::NavEntry::Page(page) => Some(*page),
                _ => None,
            })
            .collect();
        assert_eq!(
            nav_pages,
            vec![
                SettingsPage::FfmpegVersions,
                SettingsPage::QueueRecovery,
                SettingsPage::Interface,
                SettingsPage::Schedule,
                SettingsPage::Behavior,
                SettingsPage::Advanced,
            ],
            "导航位于 FFmpeg 版本管理之后、界面显示之前"
        );

        let (state, texts) = render_settings_texts(SettingsPage::QueueRecovery, |_| {});
        assert!(state.settings.queue.self_recovery_enabled, "默认选中启用");
        for needle in [
            "编码队列自恢复机制",
            "启用（强烈推荐）",
            "固态硬盘",
            "每秒写入量",
            "旧任务",
            "已停止",
            "任务日志",
            "断点续跑",
            "强烈不推荐关闭",
            "删除已有的队列恢复缓存",
            "当前内存队列仍会保留",
            "重新开启时会从当前内存队列重建缓存",
        ] {
            assert_has_text(&texts, needle);
        }

        // 下拉两项文本与顺序（直接检查页面选项常量，避免弹出层依赖）。
        let labels: Vec<&str> = crate::pages::settings_queue_recovery::QUEUE_RECOVERY_OPTIONS
            .iter()
            .map(|(_, label)| *label)
            .collect();
        assert_eq!(labels, ["启用（强烈推荐）", "禁用（强烈警告）"]);

        // 关闭状态选中项为“禁用（强烈警告）”。
        let (_, disabled_texts) = render_settings_texts(SettingsPage::QueueRecovery, |state| {
            state.settings.queue.self_recovery_enabled = false;
        });
        assert_has_text(&disabled_texts, "禁用（强烈警告）");
        assert!(
            !disabled_texts.iter().any(|text| text == "启用（强烈推荐）"),
            "关闭状态不应显示启用选项：{disabled_texts:#?}"
        );

        // 版式顺序：标题 → 下拉 → 代价说明 → 恢复限制 → 强警示。
        let positions = render_settings_positions(SettingsPage::QueueRecovery, |_| {});
        let y = |needle: &str| {
            positions
                .iter()
                .find(|(text, _)| text.contains(needle))
                .map(|(_, y)| *y)
                .unwrap_or_else(|| panic!("设置页缺少文案「{needle}」：{positions:#?}"))
        };
        let heading = y("编码队列自恢复机制");
        let combo = y("启用（强烈推荐）");
        let cost = y("固态硬盘");
        let limits = y("旧任务");
        let warning = y("强烈不推荐关闭");
        assert!(
            heading < combo && combo < cost && cost < limits && limits < warning,
            "编码队列自恢复页顺序应为 标题→下拉→代价→限制→强警示：\
             heading={heading} combo={combo} cost={cost} limits={limits} warning={warning}"
        );
    }

    #[test]
    fn settings_queue_recovery_change_requests_immediate_save() {
        use crate::state::Page;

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
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        }

        let mut state = test_state("queue-recovery-save");
        state.page = Page::Settings;
        state.settings_page = SettingsPage::QueueRecovery;
        let ctx = egui::Context::default();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 1000.0));
        let run = |events: Vec<egui::Event>, state: &mut AppState| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                show(state, ui, &cmd_tx);
            });
            let rects = collect_text_rects(&output);
            output.textures_delta.clear();
            rects
        };
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };

        let rects = run(Vec::new(), &mut state);
        let combo = rects
            .iter()
            .find(|(text, _)| text == "启用（强烈推荐）")
            .map(|(_, rect)| *rect)
            .expect("应渲染当前选中项「启用（强烈推荐）」");
        let point = combo.center();
        let _ = run(
            vec![
                egui::Event::PointerMoved(point),
                press(point, true),
                press(point, false),
            ],
            &mut state,
        );
        let rects = run(Vec::new(), &mut state);
        let disabled = rects
            .iter()
            .find(|(text, _)| text == "禁用（强烈警告）")
            .map(|(_, rect)| *rect)
            .expect("打开下拉应显示「禁用（强烈警告）」选项");
        let item_point = disabled.center();
        let _ = run(
            vec![
                egui::Event::PointerMoved(item_point),
                press(item_point, true),
            ],
            &mut state,
        );
        let _ = run(
            vec![
                egui::Event::PointerMoved(item_point),
                press(item_point, false),
            ],
            &mut state,
        );

        assert!(
            !state.settings.queue.self_recovery_enabled,
            "选择“禁用（强烈警告）”后应立即写入内存设置"
        );
        let mut saw_save = false;
        let mut saw_apply = false;
        while let Ok(command) = cmd_rx.try_recv() {
            if matches!(command, UiCommand::SaveSettings) {
                saw_save = true;
            }
            if matches!(command, UiCommand::ApplyQueueSelfRecovery) {
                saw_apply = true;
            }
        }
        assert!(
            saw_save,
            "自恢复选项改变必须立即请求保存设置（不等待 1.2s 静默期）"
        );
        assert!(
            saw_apply,
            "自恢复选项改变必须先下发运行时开关（写盘失败时运行时开关也已生效）"
        );
    }

    #[test]
    fn settings_subnav_is_flush_left_and_content_keeps_20px_gap() {
        fn text_x(output: &egui::FullOutput, label: &str) -> Option<f32> {
            fn walk(shape: &egui::Shape, label: &str, out: &mut Option<f32>) {
                match shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        *out = Some(text.pos.x);
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, label, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut found = None;
            for shape in &output.shapes {
                walk(&shape.shape, label, &mut found);
            }
            found
        }

        let mut state = test_state("layout");
        state.settings_page = SettingsPage::Interface;
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut positions = (0.0, 0.0);
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1184.0, 661.0),
                )),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                // 模拟主窗口一级导航 200px：二级导航应紧贴其后，内容再留 20px。
                egui::Panel::left("settings-layout-test-sidebar")
                    .exact_size(200.0)
                    .show(ui, |_ui| {});
                show(&mut state, ui, &cmd_tx);
            });
            let nav = text_x(&output, "界面显示").expect("设置二级导航应有「界面显示」");
            let content = text_x(&output, "界面主题").expect("界面显示页应有「界面主题」");
            positions = (nav, content);
            output.drop_without_applying_deltas();
        }
        let (nav, content) = positions;
        assert!(
            (nav - 220.0).abs() < 2.0,
            "二级导航应贴窗口左缘（仅自身面板内边距），实际 x={nav}"
        );
        assert!(
            (content - 420.0).abs() < 2.0,
            "内容应距二级导航 20px（200 侧栏 + 200 导航 + 20），实际 x={content}"
        );
    }

    #[test]
    fn behavior_page_renders_3fui_u4_behavior_settings() {
        // 3FUI `Form_v6_设置_功能设定.Designer.vb:376,430,647`（HtmlColorLabel 文案逐字）
        // 与 Items(:448-450,665-667)；默认均索引 0。
        let (state, texts) = render_settings_texts(SettingsPage::Behavior, |_| {});
        assert_has_text(&texts, "有任务时系统要保持什么状态");
        assert_has_text(&texts, "阻止系统休眠（默认）");
        assert_has_text(&texts, "你这任务正经吗？");
        assert_has_text(&texts, "默认");
        assert_eq!(
            state.settings.behavior.system_state_while_running,
            ffmpegfreeui_rs_core::settings::SystemStateWhileRunning::PreventSleep
        );
        assert_eq!(
            state.settings.behavior.task_name_obfuscation,
            ffmpegfreeui_rs_core::settings::TaskNameObfuscation::None
        );
        // v0.11.2 移除两个死设置：不再渲染其行标签与候选。
        for removed in [
            "从主选项卡切回参数面板是否需要重置到第一个页面",
            "不要自动重置页面",
            "自动切到参数总览",
            "打开独立参数面板时要自动切到预设管理吗？",
            "默认第一个页面",
            "自动切到预设管理",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(removed)),
                "死设置文案「{removed}」不应再出现：{texts:#?}"
            );
        }

        // 非默认值应显示 3FUI 候选文案（顺序：默认 → 非默认）。
        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |state| {
            state.settings.behavior.system_state_while_running =
                ffmpegfreeui_rs_core::settings::SystemStateWhileRunning::PreventDisplaySleep;
            state.settings.behavior.task_name_obfuscation =
                ffmpegfreeui_rs_core::settings::TaskNameObfuscation::Huaqiang;
        });
        assert_has_text(&texts, "阻止显示器超时关闭");
        assert_has_text(&texts, "华强买瓜宇宙");
    }

    #[test]
    fn failed_output_delete_options_follow_platform_and_web_never_shows_recycle_bin() {
        // Web：只显示彻底删除/什么都不做，默认彻底删除，不显示回收站选项。
        let web = failed_output_delete_options(true);
        assert_eq!(
            web,
            [
                (FailedOutputDelete::Permanently, "彻底删除"),
                (FailedOutputDelete::DoNothing, "什么都不做"),
            ]
        );
        assert!(
            !web.iter()
                .any(|(value, label)| *value == FailedOutputDelete::RecycleBin
                    || label.contains("回收站")),
            "Web 候选不得包含回收站：{web:?}"
        );
        assert_eq!(
            failed_output_delete_hint(true),
            "1=彻底删除（默认）/2=什么都不做；仅处理本任务本次创建的 .mp4 输出"
        );

        // 桌面：三态保留，默认回收站。
        let desktop = failed_output_delete_options(false);
        assert_eq!(
            desktop,
            [
                (FailedOutputDelete::RecycleBin, "删除到回收站"),
                (FailedOutputDelete::Permanently, "彻底删除"),
                (FailedOutputDelete::DoNothing, "什么都不做"),
            ]
        );
        assert!(failed_output_delete_hint(false).contains("0=删除到回收站（默认）"));

        // 旧值 0 在 Web 按彻底删除显示/处理；桌面保持不变。
        let mut value = FailedOutputDelete::RecycleBin;
        assert!(normalize_failed_output_delete_for_web(true, &mut value));
        assert_eq!(value, FailedOutputDelete::Permanently);
        assert!(!normalize_failed_output_delete_for_web(true, &mut value));
        let mut do_nothing = FailedOutputDelete::DoNothing;
        assert!(!normalize_failed_output_delete_for_web(
            true,
            &mut do_nothing
        ));
        assert_eq!(do_nothing, FailedOutputDelete::DoNothing);
        let mut desktop_value = FailedOutputDelete::RecycleBin;
        assert!(!normalize_failed_output_delete_for_web(
            false,
            &mut desktop_value
        ));
        assert_eq!(desktop_value, FailedOutputDelete::RecycleBin);
    }

    #[test]
    fn settings_behavior_layout_matches_new_row_order() {
        // v0.11.0 移除“设置工作目录”行、v0.11.2 移除两个死设置行后，3FUI 行为区从
        // 「有任务时系统要保持什么状态」开始：
        // 系统状态 → 提示音 → 自动开始 → 名称混淆 → 失败删除
        // → 最新日志 → 日志保留 → 进度日志（6.6.2 追加）→ 性能计数器 → 能力探测 → 关闭行为。
        let positions = render_settings_positions(SettingsPage::Behavior, |_| {});
        let y = |needle: &str| {
            positions
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, y)| *y)
                .unwrap_or_else(|| panic!("设置页缺少文案「{needle}」：{positions:#?}"))
        };
        let system_state = y("有任务时系统要保持什么状态");
        let sound = y("是否启用提示音");
        let auto_start = y("是否自动开始任务");
        let task_name = y("你这任务正经吗？");
        let failed_delete = y("任务失败或手动停止时是否删除报废 MP4");
        let latest_log = y("编码队列项底部显示最新日志");
        let log_keep = y("编码队列任务日志保留行数");
        let progress_keep = y("每个编码任务的进度日志保留条数");
        let log_perf = y("编码队列任务日志窗口底部显示当前任务性能计数器");
        let capabilities = y("ffmpeg 能力探测");
        let close_note = y("关闭行为");
        assert!(
            system_state < sound
                && sound < auto_start
                && auto_start < task_name
                && task_name < failed_delete
                && failed_delete < latest_log
                && latest_log < log_keep
                && log_keep < progress_keep
                && progress_keep < log_perf
                && log_perf < capabilities
                && capabilities < close_note,
            "行为设置行序应为 系统状态→提示音→自动开始→名称→失败删除→\
             日志→进度日志→性能计数器→能力探测→关闭说明：system={system_state}, \
             sound={sound}, auto={auto_start}, name={task_name}, \
             failed={failed_delete}, latest={latest_log}, \
             keep={log_keep}, progress={progress_keep}, perf={log_perf}, \
             capabilities={capabilities}, close={close_note}"
        );

        // 3FUI 只有 Yes/No 确认退出（`功能/其他初始化.vb:166-179`），
        // 没有「等待/停止/取消」三选一，也没有面向用户的「退出时清除所有任务」设置。
        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |_| {});
        assert_has_text(
            &texts,
            "关闭窗口即退出；有运行中/暂停任务时会先确认，退出后任务不会被终止，\
             重启后队列自动恢复并显示为断开。",
        );
        for fabricated in ["等待/停止/取消", "先提示选择", "退出时清除所有任务"]
        {
            assert!(
                !texts.iter().any(|text| text.contains(fabricated)),
                "不得出现 3FUI 没有的行为文案「{fabricated}」：{texts:#?}"
            );
        }
    }

    #[test]
    fn schedule_page_renders_3fui_processor_affinity_and_auto_start_count() {
        // 3FUI `Form_v6_设置_性能调度.Designer.vb:131,161-170,189,243,324`（文案逐字）。
        let (state, texts) = render_settings_texts(SettingsPage::Schedule, |_| {});
        assert_has_text(&texts, "处理器核心");
        assert_has_text(&texts, "任务处理器里的处理器相关性，仅对新任务生效");
        // v0.11.2 移除未接线的快速填写占位：不再出现短文本框与提示。
        for removed in ["短文本框", "快速填写", "?~?"] {
            assert!(
                !texts.iter().any(|text| text.contains(removed)),
                "性能调度页不应再出现占位文案「{removed}」：{texts:#?}"
            );
        }
        assert_has_text(&texts, "自动开始数量");
        assert_has_text(&texts, "同时进行 1 个任务");
        assert_has_text(&texts, "视频建议 1，音频或图片可以尝试按照 CPU 核心数量");
        assert!(
            !texts.iter().any(|text| text.contains("并发任务数")),
            "3FUI 没有「并发任务数」控件，应改名为「自动开始数量」：{texts:#?}"
        );
        assert_eq!(state.settings.queue.concurrency, 1);
        assert!(state.settings.queue.processor_affinity.is_empty());

        // 已保存的设置回显：3 →「同时进行 3 个任务」；处理器核心文本可见。
        let (_, texts) = render_settings_texts(SettingsPage::Schedule, |state| {
            state.settings.queue.concurrency = 3;
            state.settings.queue.processor_affinity = "0,2,4".to_owned();
        });
        assert_has_text(&texts, "同时进行 3 个任务");
        assert_has_text(&texts, "0,2,4");

        // 旧版越界值(0/11)归一化到 1/10，避免下拉「（未知）」并触发自动保存。
        let (_, texts) = render_settings_texts(SettingsPage::Schedule, |state| {
            state.settings.queue.concurrency = 11;
        });
        assert_has_text(&texts, "同时进行 10 个任务");
        assert!(!texts.iter().any(|text| text.contains("（未知）")));
    }

    #[test]
    fn behavior_page_renders_3fui_queue_log_controls() {
        // 3FUI `界面 v6 设置/Form_v6_设置_功能设定.Designer.vb:212,230-233,268,286-287,322,340-341`。
        let (state, texts) = render_settings_texts(SettingsPage::Behavior, |_| {});
        assert_has_text(&texts, "编码队列项底部显示最新日志");
        assert_has_text(&texts, "编码队列任务日志保留行数");
        assert_has_text(&texts, "每个编码任务的进度日志保留条数");
        // 行标签必须逐字用 3FUI Designer 原文，不得自造缩写。
        assert_has_text(&texts, "编码队列任务日志窗口底部显示当前任务性能计数器");
        assert!(
            !texts
                .iter()
                .any(|text| text.as_str() == "任务日志性能计数器"),
            "不应使用自造缩写行标签「任务日志性能计数器」：{texts:#?}"
        );
        // 默认值：显示最新日志行（索引 0=显示）、保留 500 行、显示性能计数器、进度日志关闭。
        assert!(
            texts.iter().filter(|text| text.as_str() == "显示").count() >= 2,
            "两个「显示/隐藏」下拉应显示默认「显示」：{texts:#?}"
        );
        assert_has_text(&texts, "保留 500 行");
        assert_has_text(&texts, "关闭");
        assert!(state.settings.queue.show_latest_log);
        assert_eq!(state.settings.queue.log_keep, 500);
        assert_eq!(state.settings.queue.progress_log_keep, 0);
        assert!(state.settings.queue.log_performance);
        // 3FUI 无「日志写入文件」，该行必须删除。
        assert!(
            !texts.iter().any(|text| text.contains("日志写入文件")),
            "死设置「日志写入文件」不应再出现：{texts:#?}"
        );
    }

    #[test]
    fn schedule_page_renders_refresh_speed_and_behavior_page_renders_sound_and_failed_delete() {
        // 3FUI `Form_v6_设置_性能调度.Designer.vb:97-101,127`：性能调度只保留
        // 处理器核心/自动开始数量/刷新速度三项。
        let (state, texts) = render_settings_texts(SettingsPage::Schedule, |_| {});
        assert_has_text(&texts, "编码队列刷新速度");
        assert_has_text(&texts, "默认速度（1s）");
        assert_has_text(&texts, "低性能设备可以降低来节约不必要的开支");
        assert_eq!(state.settings.queue.refresh_interval_ms, 1000);
        // 提示音/失败删除按 3FUI 属于「功能设定」页，不得留在性能调度页。
        for moved in ["是否启用提示音", "任务失败或手动停止时是否删除报废 MP4"]
        {
            assert!(
                !texts.iter().any(|text| text.contains(moved)),
                "「{moved}」按 3FUI 应在功能设定页，不应出现在性能调度页：{texts:#?}"
            );
        }

        // `Form_v6_设置_功能设定.Designer.vb:157,175-177,593,611-612`（文案逐字）。
        let (state, texts) = render_settings_texts(SettingsPage::Behavior, |_| {});
        assert_has_text(&texts, "是否启用提示音");
        assert_has_text(&texts, "启用提示音");
        // 失败输出删除行标签逐字用 3FUI Designer 原文，不缩写。
        assert_has_text(&texts, "任务失败或手动停止时是否删除报废 MP4");
        assert!(
            !texts.iter().any(|text| text.as_str() == "失败输出删除"),
            "不应使用自造缩写行标签「失败输出删除」：{texts:#?}"
        );
        assert_has_text(&texts, "删除到回收站");
        assert!(state.settings.behavior.play_finished_sound);
        assert_eq!(
            state.settings.behavior.failed_output_delete,
            ffmpegfreeui_rs_core::settings::FailedOutputDelete::RecycleBin
        );
        // 旧 bool 开关的 UI 与「日志保留条数拖动」不应再出现；新进度日志下拉可以包含该词。
        assert!(!texts.iter().any(|text| text.contains("失败时删除输出")));
        assert!(!texts.iter().any(|text| text.as_str() == "日志保留条数"));

        // 旧版任意值（v0.3.x 拖动）在显示前归一化到 3FUI 候选档，下拉不显示「（未知）」。
        let (_, texts) = render_settings_texts(SettingsPage::Schedule, |state| {
            state.settings.queue.refresh_interval_ms = 250;
        });
        assert!(!texts.iter().any(|text| text.contains("（未知）")));
        assert_has_text(&texts, "默认速度（1s）");
    }

    #[test]
    fn opening_settings_normalizes_legacy_values_and_marks_dirty_for_autosave() {
        // 打开设置页时的旧值归一化必须标脏，由自动保存落盘。
        let mut state = test_state("normalize-dirty");
        state.settings_page = SettingsPage::Schedule;
        state.settings.queue.refresh_interval_ms = 250;
        state.settings.queue.log_keep = 300;
        state.settings.queue.progress_log_keep = 150;
        let ctx = egui::Context::default();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        // 第一帧：归一化并打脏标记（时间 0）。
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            time: Some(0.0),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            show(&mut state, ui, &cmd_tx);
        });
        output.textures_delta.clear();
        assert_eq!(state.settings.queue.refresh_interval_ms, 1000);
        assert_eq!(state.settings.queue.log_keep, 500);
        assert_eq!(state.settings.queue.progress_log_keep, 0);
        // 第二帧：静默期(1.2s)已过 → 自动保存一次。
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            time: Some(2.0),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            show(&mut state, ui, &cmd_tx);
        });
        output.textures_delta.clear();
        assert_eq!(
            cmd_rx.try_recv(),
            Ok(UiCommand::SaveSettings),
            "归一化后的设置必须在静默期后触发自动保存（落盘）"
        );
    }

    #[test]
    fn interface_page_renders_global_font_row() {
        // 3FUI「全局字体」即时应用（`Form_v6_设置_界面显示.vb:29-31`）。
        let (_, texts) = render_settings_texts(SettingsPage::Interface, |_| {});
        assert_has_text(&texts, "全局字体");
    }

    #[test]
    fn queue_page_reads_show_latest_log_switch() {
        // 设置页「编码队列项底部显示最新日志」→ 队列页名称下最新原始日志行的显隐
        // （3FUI `编码队列展示策略_v6.vb:152-156`；消费点在 `crates/ui/src/pages/queue.rs`）。
        fn render_queue_texts(show_latest_log: bool) -> Vec<String> {
            let mut state = test_state("queue-latest-log");
            state.settings.queue.show_latest_log = show_latest_log;
            state.queue = vec![crate::state::TaskSummary {
                name: "任务 A".to_owned(),
                state: crate::state::TaskSummaryState::Running,
                progress: 0.4,
                speed: "1.0x".to_owned(),
                output_size: "10 MB".to_owned(),
                estimated_size: "30 MB".to_owned(),
                quality: String::new(),
                bitrate: String::new(),
                remaining: "00:01:30".to_owned(),
                latest_log: Some("SYSTEM_LATEST_LOG_LINE".to_owned()),
            }];
            let ctx = egui::Context::default();
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
            let mut texts = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1400.0, 1000.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    crate::pages::queue::render(&mut state, ui, &cmd_tx);
                });
                texts = collect_texts(&output);
                output.textures_delta.clear();
            }
            texts
        }

        // 3FUI 默认 0 = 显示：最新原始日志行出现在任务名称下方。
        let shown = render_queue_texts(true);
        assert!(
            shown
                .iter()
                .any(|text| text.contains("SYSTEM_LATEST_LOG_LINE")),
            "show_latest_log=true 时队列页应显示最新日志行：{shown:#?}"
        );
        let hidden = render_queue_texts(false);
        assert!(
            !hidden
                .iter()
                .any(|text| text.contains("SYSTEM_LATEST_LOG_LINE")),
            "show_latest_log=false 时队列页不应显示最新日志行：{hidden:#?}"
        );
    }

    #[test]
    fn reload_queue_settings_forwards_saved_settings_to_bridge() {
        use std::sync::Mutex;

        struct RecordingBridge {
            reloads: Mutex<Vec<Settings>>,
        }
        impl QueueBridge for RecordingBridge {
            fn snapshot(&self) -> crate::pages::queue::QueueUiSnapshot {
                crate::pages::queue::QueueUiSnapshot::default()
            }
            fn send(&self, _command: crate::pages::queue::QueueUiCommand) {}
            fn reload_settings(&self, settings: &Settings) {
                self.reloads.lock().expect("锁可用").push(settings.clone());
            }
        }

        let recording = Arc::new(RecordingBridge {
            reloads: Mutex::new(Vec::new()),
        });
        let mut settings = Settings::default();
        settings.queue.show_latest_log = false;
        settings.queue.log_keep = 1000;
        settings.queue.log_performance = false;
        settings.queue.refresh_interval_ms = 3000;
        settings.behavior.failed_output_delete =
            ffmpegfreeui_rs_core::settings::FailedOutputDelete::DoNothing;
        settings.behavior.play_finished_sound = false;

        let bridge: Arc<dyn QueueBridge> = recording.clone();
        reload_queue_settings(Some(bridge), &settings);
        let reloads = recording.reloads.lock().expect("锁可用");
        assert_eq!(
            reloads.len(),
            1,
            "设置保存成功后应把设置下发给队列桥（QueueWiring::reload_settings）"
        );
        assert_eq!(reloads[0], settings);

        // 未安装桥（测试/截图/引擎未启动）时安全降级为空操作。
        reload_queue_settings(None, &settings);
    }

    #[test]
    fn sanitize_custom_encoders_trims_and_drops_empty() {
        let mut state = test_state("encoders");
        state.settings.custom_video_encoders = vec![
            CustomVideoEncoder {
                display_name: " h264_vaapi ".to_owned(),
                command_name: " h264_vaapi ".to_owned(),
                params: vec![" -preset medium ".to_owned(), "  ".to_owned()],
            },
            CustomVideoEncoder::new("", ""),
            CustomVideoEncoder::new("", "libx264"),
        ];
        sanitize_custom_encoders(&mut state);
        let encoders = &state.settings.custom_video_encoders;
        assert_eq!(encoders.len(), 2, "空条目应被清理");
        assert_eq!(encoders[0].display_name, "h264_vaapi");
        assert_eq!(encoders[0].command_name, "h264_vaapi");
        assert_eq!(encoders[0].params, vec!["-preset medium"]);
        // 显示名与命令行名互为回退。
        assert_eq!(encoders[1].display_name, "libx264");
        assert_eq!(encoders[1].command_name, "libx264");
    }

    #[test]
    fn apply_live_theme_sanitizes_scale_and_updates_animations() {
        let mut state = test_state("theme");
        state.settings.ui.scale = 9.0;
        state.settings.ui.animations = false;
        let ctx = egui::Context::default();
        apply_live_theme(&mut state, &ctx);
        assert!(
            (state.scale - 2.0).abs() < f32::EPSILON,
            "缩放应 clamp 到 2.0"
        );
        assert!(!state.theme.animations);
    }

    #[test]
    fn relative_time_buckets() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于纪元")
            .as_secs();
        assert_eq!(relative_time(0), "未知");
        assert!(relative_time(now) == "刚刚");
        assert!(relative_time(now - 120).contains("分钟前"));
        assert!(relative_time(now - 7200).contains("小时前"));
    }

    #[test]
    fn settings_footer_has_no_selfmade_autosave_status_chip() {
        // 自动保存保留，但不再显示自造的“有未保存改动/已保存”状态 chip。
        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |_| {});
        for unwanted in ["有未保存改动", "1.2 秒后自动保存"] {
            assert!(
                !texts.iter().any(|text| text.contains(unwanted)),
                "设置页不应出现自造自动保存状态「{unwanted}」：{texts:#?}"
            );
        }
        assert!(
            !texts.iter().any(|text| text == "已保存"),
            "设置页不应出现自造「已保存」chip：{texts:#?}"
        );
        assert_has_text(&texts, "立即保存");
    }

    #[test]
    fn window_chrome_auto_label_matches_custom_titlebar_implementation() {
        // Auto 实现恒为自绘标题栏，选项文案不应再写“Wayland 系统 / X11 自绘”。
        let (_, texts) = render_settings_texts(SettingsPage::Interface, |_| {});
        assert_has_text(&texts, "自动（推荐：统一自绘标题栏）");
        let wrong = "Wayland 系统 / X11 自绘";
        assert!(
            !texts.iter().any(|text| text.contains(wrong)),
            "窗口边框选项不应再写「{wrong}」：{texts:#?}"
        );
        assert_has_text(&texts, "统一使用自绘标题栏");
    }

    #[test]
    fn settings_changes_roundtrip_through_data_paths() {
        let mut state = test_state("persist");
        state.settings.queue.concurrency = 4;
        state
            .settings
            .custom_video_encoders
            .push(CustomVideoEncoder::new("mine", "libx264custom"));
        sanitize_custom_encoders(&mut state);
        let fixes = state.settings.validate_and_fix();
        assert!(fixes.is_empty(), "合法设置不应被修正：{fixes:?}");
        state.data.ensure_dirs().expect("创建数据目录");
        state.data.save_atomic(&state.settings).expect("保存设置");
        let loaded = state.data.load_or_default();
        assert_eq!(loaded.queue.concurrency, 4);
        assert_eq!(loaded.custom_video_encoders.len(), 1);
        assert_eq!(
            loaded.custom_video_encoders[0].command_name,
            "libx264custom"
        );
        let _ = std::fs::remove_dir_all(&state.data.root);
    }

    /// 4 页关键控件宽度/行序(3FUI Designer)：
    /// 全局字体 300、界面主题 300、性能调度文本 200、功能设定下拉 200、42 高行距。
    #[test]
    fn settings_control_widths_and_row_pitch_match_3fui_designer() {
        use crate::layout_probe::{KIND_LABELED_ROW, KIND_TEXT_FIELD, ProbeSession};
        use crate::state::Page;

        let session = ProbeSession::new(1.0);
        let mut state = test_state("probe-geometry");
        state.page = Page::Settings;

        // ---- 界面显示：全局字体 300 → 界面主题 300 → 本软件附加行 ----
        state.settings_page = SettingsPage::Interface;
        let records = session.render(&mut state, 1184.0, 661.0);
        let find = |kind: &str, needle: &str| -> &crate::layout_probe::ControlRecord {
            records
                .iter()
                .find(|record| record.kind == kind && record.label.contains(needle))
                .unwrap_or_else(|| panic!("缺少控件 {kind}/{needle}：{records:#?}"))
        };
        let font = find(KIND_TEXT_FIELD, "全局字体").rect;
        let theme = find(KIND_SETTINGS_COMBO, "界面主题").rect;
        assert!(
            (font.width() - SETTINGS_FONT_WIDTH).abs() <= 1.5,
            "全局字体输入框宽应为 300，实际 {}",
            font.width()
        );
        assert!(
            (theme.width() - SETTINGS_WIDE_COMBO_WIDTH).abs() <= 12.0,
            "界面主题下拉宽应接近 300，实际 {}",
            theme.width()
        );
        assert!(font.top() < theme.top(), "全局字体应在界面主题之前");
        let scaling = find(KIND_LABELED_ROW, "UI 缩放").rect;
        assert!(
            theme.top() < scaling.top(),
            "3FUI 的全局字体/界面主题行应位于本软件附加缩放行之前"
        );

        // ---- 性能调度：处理器核心 200（快速填写占位已移除），两个下拉 200 ----
        state.settings_page = SettingsPage::Schedule;
        let records = session.render(&mut state, 1184.0, 661.0);
        let find = |kind: &str, needle: &str| -> &crate::layout_probe::ControlRecord {
            records
                .iter()
                .find(|record| record.kind == kind && record.label.contains(needle))
                .unwrap_or_else(|| panic!("缺少控件 {kind}/{needle}：{records:#?}"))
        };
        let affinity = find(KIND_TEXT_FIELD, "处理器核心").rect;
        assert!(
            (affinity.width() - SETTINGS_COMBO_WIDTH).abs() <= 1.5,
            "处理器核心输入框应为 200：{affinity:?}"
        );
        assert!(
            records
                .iter()
                .all(|record| !record.label.contains("processor-quick-fill")
                    && !record.label.contains("快速填写")),
            "性能调度页不应再记录快速填写占位控件：{records:#?}"
        );
        let auto_count = find(KIND_SETTINGS_COMBO, "自动开始数量").rect;
        let refresh = find(KIND_SETTINGS_COMBO, "编码队列刷新速度").rect;
        for (label, rect) in [("自动开始数量", auto_count), ("编码队列刷新速度", refresh)]
        {
            assert!(
                (rect.width() - SETTINGS_COMBO_WIDTH).abs() <= 12.0,
                "{label} 下拉宽应接近 200，实际 {}",
                rect.width()
            );
        }
        assert!(
            affinity.top() < auto_count.top() && auto_count.top() < refresh.top(),
            "性能调度行序应为 处理器核心 → 自动开始数量 → 刷新速度"
        );

        // ---- 功能设定：9 个下拉 200 宽、行距 42（3FUI y 间隔 42；v0.11.2 移除 2 个死设置）----
        state.settings_page = SettingsPage::Behavior;
        let records = session.render(&mut state, 1184.0, 661.0);
        let combos: Vec<&crate::layout_probe::ControlRecord> = records
            .iter()
            .filter(|record| record.kind == KIND_SETTINGS_COMBO)
            .collect();
        assert!(
            combos.len() >= 9,
            "功能设定应有 9 个 3FUI 行为下拉（含自动开始任务），实际 {}",
            combos.len()
        );
        for dead in [
            "从主选项卡切回参数面板是否需要重置到第一个页面",
            "打开独立参数面板时要自动切到预设管理吗？",
        ] {
            assert!(
                combos.iter().all(|combo| !combo.label.contains(dead)),
                "已移除的死设置下拉「{dead}」不应再出现：{combos:#?}"
            );
        }
        for combo in &combos {
            assert!(
                (combo.rect.width() - SETTINGS_COMBO_WIDTH).abs() <= 12.0,
                "功能设定下拉「{}」宽应接近 200，实际 {}",
                combo.label,
                combo.rect.width()
            );
        }
        // 前 9 个下拉属于 3FUI 行为区，相邻行距应为 42。
        for pair in combos[..9].windows(2) {
            let pitch = pair[1].rect.top() - pair[0].rect.top();
            assert!(
                (pitch - SETTINGS_ROW_HEIGHT).abs() <= 1.5,
                "功能设定 3FUI 行为行距应为 42，实际 {pitch}（{pair:?}）"
            );
        }

        // ---- 高级：自有页文本宽 420、列表高度常量有基线 ----
        state.settings_page = SettingsPage::Advanced;
        let records = session.render(&mut state, 1184.0, 661.0);
        let display = records
            .iter()
            .find(|record| record.kind == KIND_TEXT_FIELD && record.label.contains("显示名称"))
            .map(|record| record.rect);
        if let Some(rect) = display {
            assert!(
                (rect.width() - SETTINGS_TEXT_WIDTH).abs() <= 1.5,
                "高级页自定义编码器字段宽应为 420：{rect:?}"
            );
        }
        assert_eq!(CUSTOM_ENCODER_LIST_MAX_HEIGHT, 360.0);
        assert_eq!(CUSTOM_ENCODER_PARAMS_MAX_HEIGHT, 150.0);
        assert_eq!(SETTINGS_ROW_HEIGHT, 42.0);
    }

    /// 3FUI 功能设定/性能调度的说明行：下拉在左（x≈0）、行说明在同一 42 行右侧。
    #[test]
    fn settings_combo_rows_put_label_to_the_right_like_designer() {
        use crate::state::Page;

        fn render_rects(page: SettingsPage) -> Vec<(String, egui::Rect)> {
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
            let mut state = test_state(&format!("inline-{}", page.id()));
            state.page = Page::Settings;
            state.settings_page = page;
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            crate::theme::Theme::dark().apply(&ctx, 1.0);
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
            let mut rects = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1184.0, 1200.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    show(&mut state, ui, &cmd_tx);
                });
                rects = {
                    let mut out = Vec::new();
                    for shape in &output.shapes {
                        walk(&shape.shape, &mut out);
                    }
                    out
                };
                output.textures_delta.clear();
            }
            rects
        }

        let find = |rects: &[(String, egui::Rect)], needle: &str| -> egui::Rect {
            rects
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{rects:#?}"))
        };

        let rects = render_rects(SettingsPage::Behavior);
        for (combo_text, label) in [
            ("阻止系统休眠（默认）", "有任务时系统要保持什么状态"),
            ("自动开始任务", "是否自动开始任务"),
            ("删除到回收站", "任务失败或手动停止时是否删除报废 MP4"),
        ] {
            let selected = find(&rects, combo_text);
            let label = find(&rects, label);
            assert!(
                (label.center().y - selected.center().y).abs() <= 6.0,
                "「{label:?}」应与下拉「{combo_text}」同一 42 行"
            );
            assert!(
                label.left() > selected.left() + 150.0,
                "行说明应在 200 宽下拉右侧（label={label:?} combo={selected:?}）"
            );
        }
        for dead in [
            "从主选项卡切回参数面板是否需要重置到第一个页面",
            "不要自动重置页面",
            "打开独立参数面板时要自动切到预设管理吗？",
            "默认第一个页面",
        ] {
            assert!(
                rects.iter().all(|(text, _)| !text.contains(dead)),
                "已移除的死设置文案「{dead}」不应再渲染：{rects:#?}"
            );
        }

        // 性能调度：处理器核心标题→说明→行；自动开始数量下拉在左，说明在右。
        let rects = render_rects(SettingsPage::Schedule);
        let title = find(&rects, "处理器核心");
        let note = find(&rects, "任务处理器里的处理器相关性，仅对新任务生效");
        let next_title = find(&rects, "自动开始数量");
        assert!(
            title.bottom() <= note.top() + 1.0 && note.bottom() < next_title.top(),
            "3FUI 性能调度：标题/说明在控件行上方（title={title:?} note={note:?}）"
        );
        for removed in ["短文本框", "快速填写", "?~?"] {
            assert!(
                rects.iter().all(|(text, _)| !text.contains(removed)),
                "性能调度页不应再渲染快速填写占位「{removed}」：{rects:#?}"
            );
        }
    }

    /// 键盘无障碍：设置 4 页控件可通过 Tab 获得焦点，Esc 不破坏焦点态。
    #[test]
    fn settings_pages_are_keyboard_focusable() {
        use crate::state::Page;
        use std::collections::HashSet;

        for page in [
            SettingsPage::FfmpegVersions,
            SettingsPage::QueueRecovery,
            SettingsPage::Interface,
            SettingsPage::Schedule,
            SettingsPage::Behavior,
            SettingsPage::Advanced,
        ] {
            let mut state = test_state(&format!("keyboard-{}", page.id()));
            state.page = Page::Settings;
            state.settings_page = page;
            let ctx = egui::Context::default();
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
            let mut focused = HashSet::new();
            for frame in 0..24 {
                let mut events = Vec::new();
                for (key, pressed) in [(egui::Key::Tab, true), (egui::Key::Tab, false)] {
                    events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::default(),
                    });
                }
                if frame == 20 {
                    events.push(egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::default(),
                    });
                }
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1184.0, 900.0),
                    )),
                    events,
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    show(&mut state, ui, &cmd_tx);
                });
                output.textures_delta.clear();
                if frame > 0
                    && let Some(id) = ctx.memory(|memory| memory.focused())
                {
                    focused.insert(id);
                }
            }
            assert!(
                focused.len() >= 5,
                "设置页「{}」Tab 焦点应遍历至少 5 个控件，实际 {}（{focused:?}）",
                page.title(),
                focused.len()
            );
            // Esc 只关闭 egui 弹层/释放焦点，不产生自定义模态；之后按 Tab 必须能重新进入焦点链。
            assert!(
                ctx.memory(|memory| memory.focused()).is_some(),
                "设置页「{}」Esc 后按 Tab 应能重新获得焦点（无焦点陷阱/自定义模态）",
                page.title()
            );
        }
    }

    /// 保存校验警告锚定到「立即保存」按钮矩形；无锚点时退回普通通知。
    #[test]
    fn request_save_warning_is_anchored_to_save_button() {
        let mut state = test_state("save-anchor");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<crate::events::UiCommand>();
        let ctx = egui::Context::default();
        let anchor = egui::Rect::from_min_size(egui::pos2(12.0, 34.0), egui::vec2(100.0, 32.0));
        // 触发 validate_and_fix 的警告（并发数越界）。
        state.settings.queue.concurrency = 0;
        request_save(&mut state, &ctx, &cmd_tx, Some(anchor));
        let warning = state.notifications.back().expect("应产生设置提示通知");
        assert_eq!(warning.level, NotificationLevel::Warning);
        assert_eq!(
            warning.anchor,
            Some(anchor),
            "UI 触发的保存校验警告应锚定到「立即保存」按钮"
        );
        assert!(warning.text.contains("设置提示"));
        // 无锚点（页脚未渲染）时退回普通通知，不丢提示。
        state.settings.queue.concurrency = 0;
        request_save(&mut state, &ctx, &cmd_tx, None);
        let warning = state.notifications.back().expect("应产生设置提示通知");
        assert_eq!(warning.anchor, None);
    }

    /// 清除缓存文件的结果通知锚定触发按钮（成功/失败都带锚点）。
    #[test]
    fn clear_cache_notice_is_anchored_to_trigger_button() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-settings-cache-{}-anchor",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时目录");
        let cache = root.join("ffmpeg-capabilities.json");
        std::fs::write(&cache, b"{}").expect("写缓存文件");
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<crate::events::UiCommand>();
        let anchor = egui::Rect::from_min_size(egui::pos2(11.0, 12.0), egui::vec2(100.0, 32.0));
        // 成功：带锚点 + Success。
        clear_capability_cache(&cache, &cmd_tx, anchor);
        match cmd_rx.try_recv() {
            Ok(crate::events::UiCommand::Notify {
                level, anchor: got, ..
            }) => {
                assert_eq!(level, NotificationLevel::Success);
                assert_eq!(got, Some(anchor));
            }
            other => panic!("意外命令：{other:?}"),
        }
        // 失败（文件已不存在）：仍带锚点 + Error。
        clear_capability_cache(&cache, &cmd_tx, anchor);
        match cmd_rx.try_recv() {
            Ok(crate::events::UiCommand::Notify {
                level, anchor: got, ..
            }) => {
                assert_eq!(level, NotificationLevel::Error);
                assert_eq!(got, Some(anchor));
            }
            other => panic!("意外命令：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 无头运行一帧 UI 缩放滑块，返回本帧结果与控件矩形。
    fn run_scale_slider(
        ctx: &egui::Context,
        value: &mut f32,
        events: Vec<egui::Event>,
    ) -> (ScaleSliderResult, egui::Rect) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 200.0),
            )),
            events,
            ..egui::RawInput::default()
        };
        let mut result = ScaleSliderResult::default();
        let mut rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (outcome, response) = scale_slider_widget(ui, value);
                result = outcome;
                rect = response.rect;
            });
        });
        output.textures_delta.clear();
        (result, rect)
    }

    #[test]
    fn slider_commits_on_release_not_drag() {
        let ctx = egui::Context::default();
        let mut value = 1.0_f32;
        // 首帧确定滑块矩形。
        let (idle, rect) = run_scale_slider(&ctx, &mut value, Vec::new());
        assert!(!idle.changed && !idle.commit);
        assert!(rect.width() > 0.0 && rect.height() > 0.0);
        let y = rect.center().y;
        // 轨道在响应矩形左部（slider_width=200），取 60/160 两点。
        let start = egui::pos2(rect.left() + 60.0, y);
        let end = egui::pos2(rect.left() + 160.0, y);
        let button = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };

        // 按下并开始拖动：只更新设置值（changed），不得提交缩放（commit=false）。
        let (press, _) = run_scale_slider(
            &ctx,
            &mut value,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        assert!(
            press.changed,
            "按下/拖动应更新设置值（百分比显示/自动保存）"
        );
        assert!(!press.commit, "按住/拖动期间不得提交 UI 缩放");
        let after_press = value;
        assert!(
            after_press > 1.0,
            "在滑块中部偏右按下应增大设置值，实际 {after_press}"
        );

        // 继续拖动：仍只更新设置值，不提交缩放。
        let (drag, _) = run_scale_slider(&ctx, &mut value, vec![egui::Event::PointerMoved(end)]);
        assert!(drag.changed, "继续拖动应更新设置值");
        assert!(!drag.commit, "拖动期间不得提交 UI 缩放");
        let after_drag = value;
        assert!(
            after_drag > after_press,
            "向右拖动应继续增大设置值：{after_press} -> {after_drag}"
        );

        // 松开：提交缩放（commit=true），值保持；此后 state.scale 才更新并由 app 协调窗口。
        let (release, _) = run_scale_slider(&ctx, &mut value, vec![button(end, false)]);
        assert!(release.commit, "松开滑块应提交 UI 缩放");
        assert!(
            (value - after_drag).abs() < f32::EPSILON,
            "松开后设置值应保持"
        );

        // 非拖动变更（键盘/数值编辑）直接提交；拖动/按住期间即使值变化也不提交。
        assert!(scale_slider_commit(true, false, false));
        assert!(scale_slider_commit(false, false, true));
        assert!(!scale_slider_commit(true, true, false));
        assert!(!scale_slider_commit(false, true, false));
        assert!(!scale_slider_commit(false, false, false));
    }

    #[test]
    fn scale_slider_tooltip_states_release_to_apply() {
        assert_eq!(UI_SCALE_TOOLTIP, "0.75 ~ 2.0；松开滑块后立即生效并自动保存");
    }

    #[test]
    fn ffmpeg_versions_page_groups_columns_and_menu() {
        use ffmpegfreeui_rs_core::ffmpeg::{FfmpegComponent, FfmpegFeature};
        use ffmpegfreeui_rs_platform::ffmpeg_versions::{FfmpegVersionEntry, VersionGroup};

        let entries = vec![
            FfmpegVersionEntry {
                folder: "/opt/current/ffmpeg".to_owned(),
                group: VersionGroup::CurrentDir,
                version: Some("9.0.0".to_owned()),
                components: vec![
                    FfmpegComponent::Ffmpeg,
                    FfmpegComponent::Ffprobe,
                    FfmpegComponent::Ffplay,
                ],
                shared: false,
                available: true,
            },
            FfmpegVersionEntry {
                folder: "/opt/custom/ffmpeg".to_owned(),
                group: VersionGroup::Custom,
                version: None,
                components: vec![FfmpegComponent::Ffmpeg],
                shared: true,
                available: false,
            },
        ];
        let (state, texts) = render_settings_texts(SettingsPage::FfmpegVersions, |state| {
            state
                .settings
                .ffmpeg_versions
                .add_custom_dir("/opt/custom/ffmpeg");
            state
                .settings
                .ffmpeg_versions
                .set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/current/ffmpeg"));
            state
                .settings
                .ffmpeg_versions
                .set_feature_dir(FfmpegFeature::Mux, Some("/opt/current/ffmpeg"));
            state.ffmpeg_versions.entries = entries;
        });
        for expected in [
            "FFmpeg 版本管理",
            "可对不同的功能使用不同的 FFmpeg。选中一行后在右键菜单中选择功能。",
            "添加新 FFmpeg",
            "移除",
            "重置功能",
            "版本来源",
            "包含组件",
            "形式",
            "所用功能",
            "当前目录",
            "自定义",
            "9.0.0",
            "/opt/current/ffmpeg",
            "/opt/custom/ffmpeg",
            "ffmpeg、ffprobe、ffplay",
            "独立",
            "共享 (Shared)",
            "主要编码任务、混流",
            "无法读取版本",
        ] {
            assert_has_text(&texts, expected);
        }
        // 环境变量组为空时不显示组标题；「未分配」是弱化占位而非回退功能。
        assert!(!texts.iter().any(|text| text == "环境变量"));
        assert!(texts.iter().any(|text| text == "未分配"));
        // 右键菜单模型：8 个功能固定顺序；不可用条目禁用并带原因；已勾选但不可用仍可取消。
        let invalid = state
            .ffmpeg_versions
            .entries
            .iter()
            .find(|entry| entry.folder == "/opt/custom/ffmpeg")
            .expect("自定义条目");
        let items = crate::pages::settings_ffmpeg_versions::feature_menu_items(
            &state.settings.ffmpeg_versions,
            invalid,
        );
        assert_eq!(items.len(), 8);
        let titles: Vec<FfmpegFeature> = items.iter().map(|item| item.feature).collect();
        assert_eq!(
            titles,
            vec![
                FfmpegFeature::PrimaryEncode,
                FfmpegFeature::MediaInfo,
                FfmpegFeature::DebugPlayer,
                FfmpegFeature::Concat,
                FfmpegFeature::Mux,
                FfmpegFeature::Extract,
                FfmpegFeature::Quality,
                FfmpegFeature::Bitrate,
            ]
        );
        // 该目录只有 ffmpeg 且读不到版本：所有功能均未勾选且不可用 → 禁用并带原因。
        for item in &items {
            assert!(!item.enabled, "未勾选且不可用应禁用：{item:?}");
            assert!(!item.checked);
            let reason = item.disabled_reason.as_deref().unwrap_or("");
            assert!(
                reason.contains("不可用") || reason.contains("缺少"),
                "不可用菜单项应带原因：{item:?}"
            );
            assert!(item.label.contains(reason), "标签应追加原因：{item:?}");
        }
        // 已勾选但不可用仍可取消：临时把 Primary 绑到该不可用目录。
        let mut settings = state.settings.ffmpeg_versions.clone();
        settings.set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/custom/ffmpeg"));
        let checked =
            crate::pages::settings_ffmpeg_versions::feature_menu_items(&settings, invalid);
        let primary = checked
            .iter()
            .find(|item| item.feature == FfmpegFeature::PrimaryEncode)
            .expect("主要编码任务项");
        assert!(
            primary.checked && primary.enabled,
            "已勾选不可用条目仍应允许取消分配"
        );
        assert!(primary.disabled_reason.is_none(), "已勾选项不追加原因");
        assert!(
            crate::pages::settings_ffmpeg_versions::toggle_feature_assignment(
                &mut settings,
                invalid,
                FfmpegFeature::PrimaryEncode
            )
        );
        assert!(
            settings
                .assigned_dir(FfmpegFeature::PrimaryEncode)
                .is_none()
        );
    }

    #[test]
    fn windows_hides_inactive_window_backend_setting() {
        use ffmpegfreeui_rs_platform::window_env::window_backend_setting_available;

        assert!(window_backend_setting_available(WindowBackendHost::Linux));
        assert!(!window_backend_setting_available(
            WindowBackendHost::Windows
        ));
        assert!(!window_backend_setting_available(WindowBackendHost::MacOs));

        fn render_for(host: WindowBackendHost) -> (AppState, Vec<String>) {
            let mut state = test_state(&format!("backend-host-{}", host as u8));
            let ctx = egui::Context::default();
            let mut texts = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1400.0, 2000.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    render_interface_for_host(&mut state, ui, host);
                });
                texts = collect_texts(&output);
                output.textures_delta.clear();
            }
            (state, texts)
        }

        let (_, linux) = render_for(WindowBackendHost::Linux);
        assert_has_text(&linux, "窗口后端");
        assert_has_text(&linux, "Wayland 原生");

        let (state, windows) = render_for(WindowBackendHost::Windows);
        for hidden in ["窗口后端", "Wayland 原生", "FFMPEGFREEUI_RS_BACKEND", "X11"] {
            assert!(
                !windows.iter().any(|text| text.contains(hidden)),
                "Windows 必须隐藏无效的窗口后端设置「{hidden}」：{windows:#?}"
            );
        }
        assert_eq!(
            state.settings.ui.linux_backend,
            LinuxBackend::Auto,
            "隐藏该行不得改写设置值"
        );
        // 其它界面显示项仍正常显示。
        assert_has_text(&windows, "界面主题");
        assert_has_text(&windows, "窗口边框");
    }

    #[test]
    fn legacy_work_dir_and_manual_path_ui_removed() {
        // v0.11.0：工作目录与旧手动 ffmpeg/ffprobe/ffplay 路径设置必须从设置页移除，
        // 改由「FFmpeg 版本管理」页按功能分配。
        for page in [
            SettingsPage::Interface,
            SettingsPage::Schedule,
            SettingsPage::Behavior,
            SettingsPage::Advanced,
        ] {
            let (_, texts) = render_settings_texts(page, |_| {});
            for removed in [
                "设置工作目录",
                "工作目录",
                "ffmpeg 可执行文件",
                "ffmpeg 路径",
                "ffprobe 路径",
                "ffplay 路径",
                "恢复自动探测",
                "留空 = 不指定工作目录",
                "paths.ffmpeg",
                "paths.ffprobe",
                "paths.ffplay",
                concat!("paths.", "work_dir"),
            ] {
                assert!(
                    !texts.iter().any(|text| text.contains(removed)),
                    "设置页「{}」不应再出现旧工作目录/手动路径 UI「{removed}」：{texts:#?}",
                    page.title()
                );
            }
        }
    }

    #[test]
    fn settings_capability_card_points_to_version_manager() {
        use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths, FfmpegVersion};

        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |state| {
            state.capabilities_probing = false;
            state.ffmpeg_paths = Some(FfmpegPaths {
                ffmpeg: PathBuf::from("/opt/primary/ffmpeg"),
                ffprobe: PathBuf::from("/opt/primary/ffprobe"),
                ffplay: Some(PathBuf::from("/opt/primary/ffplay")),
            });
            state.capabilities = Some(FfmpegCapabilities {
                version: FfmpegVersion::new(9, 0, 0),
                raw_version: "ffmpeg version 9.0.0".to_owned(),
                encoders: Default::default(),
                filters: Default::default(),
                hwaccels: Default::default(),
                formats: Default::default(),
                probed_at: 1,
                executable: PathBuf::from("/opt/primary/ffmpeg"),
            });
        });
        assert_has_text(&texts, "/opt/primary/ffmpeg");
        assert_has_text(&texts, "/opt/primary/ffprobe");
        assert_has_text(&texts, "当前使用「主要编码任务」功能解析的 FFmpeg");
        assert_has_text(&texts, "FFmpeg 版本管理");
    }

    #[test]
    fn capability_card_shows_chmod_hint_and_keeps_original_permission_error() {
        let original = "探测 FFmpeg 能力失败（/opt/ffmpeg）：无法启动 ffmpeg（/opt/ffmpeg）：\
                        Permission denied (os error 13)";
        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |state| {
            state.capabilities_probing = false;
            state.capabilities_error = Some(original.to_owned());
        });
        assert!(
            texts.iter().any(|text| text.contains(original)
                && text.contains("chmod +x")
                && text.contains("ffmpeg")
                && text.contains("ffprobe")
                && text.contains("ffplay")),
            "能力卡片应保留原错误并给出 chmod +x 提示：{texts:#?}"
        );

        // 非权限/不可执行类探测错误不追加 chmod 提示。
        let missing = "探测 FFmpeg 能力失败（/opt/ffmpeg）：No such file or directory (os error 2)";
        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |state| {
            state.capabilities_probing = false;
            state.capabilities_error = Some(missing.to_owned());
        });
        assert!(texts.iter().any(|text| text == missing));
        assert!(!texts.iter().any(|text| text.contains("chmod +x")));
    }
}
