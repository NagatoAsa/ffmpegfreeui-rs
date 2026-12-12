//! 软件设置（Task 33b）：二级导航 + 各子页真实控件 + ffmpeg 能力探测状态 + 自定义编码器。
//!
//! 设计要点：
//! - **改动即时生效**：主题模式/缩放/动画/标题栏状态直接写 [`AppState::settings`]，
//!   主题/缩放/动画立即重新应用（System 读取 egui 系统主题信号）；标题栏状态每帧读取设置。
//! - **自动保存与运行时重载**：任一控件变化后 1.2 秒静默期结束自动发送
//!   [`UiCommand::SaveSettings`]（应用层原子写入 Settings.json），页脚也提供「立即保存」；
//!   保存前执行 [`ffmpegfreeui_rs_core::settings::Settings::validate_and_fix`] 归一化并发/
//!   刷新间隔/日志保留档位，并对当前不可用的 ffmpeg 路径给出提示（**不静默清空**，审计 D-19）；
//!   保存成功后 `ui::app` 调用
//!   [`reload_queue_settings`]，经全局队列桥把设置下发给 `QueueWiring::reload_settings`
//!   （队列引擎/日志无需重启即时生效，审计 D-16）。
//! - **ffmpeg 能力**：展示 `AppState` 中由后台线程探测出的 `FfmpegCapabilities`，
//!   重新探测通过 [`UiCommand::RecheckFfmpeg`] 交给应用层后台执行（不阻塞 UI）。
//! - 自定义视频编码器列表编辑（显示名/命令行名/附加参数），写入
//!   `settings.custom_video_encoders`，保存前清理空条目。
//! - **字体**：`全局字体` 修改后立即重新安装字体（[`crate::theme::install_fonts`]，
//!   对齐 3FUI `字体控制.vb`；审计 D-04）。
//!
//! 说明：主题模式三档（跟随系统/浅色/深色）。

use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui;
use ffmpegfreeui_rs_core::settings::{
    CustomVideoEncoder, FailedOutputDelete, LinuxBackend, PanelResetOnReturn, Settings,
    SystemStateWhileRunning, TaskNameObfuscation, ThemeMode, WindowChromeMode,
    QUEUE_LOG_KEEP_OPTIONS, QUEUE_PROGRESS_LOG_KEEP_OPTIONS, QUEUE_REFRESH_INTERVAL_OPTIONS_MS,
};

use crate::events::{NotificationLevel, UiCommand};
use crate::pages::queue::QueueBridge;
use crate::pages::{sub_nav, sub_nav_panel};
use crate::state::{AppState, SettingsPage, SETTINGS_NAV};
use crate::theme::{sanitize_scale, Theme};
use crate::widgets::{self, ListAction, RowLabel};

/// 改动后自动保存的静默期（秒）。
const AUTOSAVE_DELAY: f64 = 1.2;
/// 脏标记在 egui 临时数据中的键。
const DIRTY_KEY: &str = "ffmpegfreeui-rs-settings-dirty-since";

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

/// 3FUI `任务失败自动删除输出文件` 三态（`Form_v6_设置_功能设定.Designer.vb:175-177`）：
/// 0=删除到回收站（默认）/1=彻底删除/2=什么都不做。
const FAILED_OUTPUT_DELETE_OPTIONS: [(FailedOutputDelete, &str); 3] = [
    (FailedOutputDelete::RecycleBin, "删除到回收站"),
    (FailedOutputDelete::Permanently, "彻底删除"),
    (FailedOutputDelete::DoNothing, "什么都不做"),
];

/// 3FUI `是否启用提示音` 二态（`Form_v6_设置_功能设定.Designer.vb:611-612`），默认启用。
const SOUND_OPTIONS: [(bool, &str); 2] = [(true, "启用提示音"), (false, "禁用提示音")];

/// 3FUI `有任务时系统状态` 三态（`Form_v6_设置_功能设定.Designer.vb:665-667`），默认索引 0。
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

/// 3FUI `是否自动重置参数面板到第一个页面` 二态（`Form_v6_设置_功能设定.Designer.vb:503-504`），
/// 默认索引 0 = 不要自动重置页面。
const PANEL_RESET_OPTIONS: [(PanelResetOnReturn, &str); 2] = [
    (PanelResetOnReturn::KeepCurrent, "不要自动重置页面"),
    (PanelResetOnReturn::Overview, "自动切到参数总览"),
];

/// 3FUI `任务名称混淆` 三态（`Form_v6_设置_功能设定.Designer.vb:448-450`），默认索引 0。
const TASK_NAME_OPTIONS: [(TaskNameObfuscation, &str); 3] = [
    (TaskNameObfuscation::None, "默认"),
    (TaskNameObfuscation::Neko, "我请来了喵喵星神"),
    (TaskNameObfuscation::Huaqiang, "华强买瓜宇宙"),
];

/// 3FUI `独立参数面板自动切预设管理` 二态
/// （`Form_v6_设置_功能设定.Designer.vb:394-395`），默认索引 0 = 默认第一个页面。
const STANDALONE_PANEL_OPTIONS: [(bool, &str); 2] =
    [(false, "默认第一个页面"), (true, "自动切到预设管理")];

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

/// 二态/多态下拉行（3FUI 的「显示/隐藏」「启用/禁用」「保留行数」都是下拉框）。
fn row_combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &str,
    param: &str,
    tooltip: &str,
    value: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> bool {
    let mut changed = false;
    widgets::labeled_row(
        ui,
        RowLabel::new(label).param(param).tooltip(tooltip),
        |ui| {
            // 窄窗（1184 客户区）内容列较窄：下拉宽度跟随可用宽度，避免覆盖相邻控件。
            let width = width.min(ui.available_width()).max(80.0);
            changed = widgets::combo_enum_field(
                ui,
                ("settings-combo", label),
                value,
                options,
                width,
                None,
            )
            .changed();
        },
    );
    changed
}

/// 3FUI Designer 原文较长的行标签（标签列内换行显示完整文案，不用自造缩写/截断）。
fn row_combo_with_3fui_label<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &str,
    tooltip: &str,
    value: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> bool {
    let theme = crate::theme::current(ui.ctx());
    let mut changed = false;
    let row_height = theme.row_height;
    let response = ui
        .horizontal(|ui| {
            let available = ui.available_width();
            let label_width = widgets::LABEL_WIDTH.min((available - 140.0).max(80.0));
            ui.allocate_ui_with_layout(
                egui::vec2(label_width, row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    widgets::wrapped_label(
                        ui,
                        label.to_owned(),
                        ui.visuals().text_color(),
                        theme.font_body,
                    );
                },
            );
            let content_width = ui.available_width();
            ui.allocate_ui_with_layout(
                egui::vec2(content_width, row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    let width = width.min(ui.available_width()).max(80.0);
                    changed = widgets::combo_enum_field(
                        ui,
                        ("settings-combo", label),
                        value,
                        options,
                        width,
                        None,
                    )
                    .changed();
                },
            );
        })
        .response;
    response.on_hover_text(tooltip);
    changed
}

/// 3FUI 平铺分组：无卡片边框，内容直接铺在 20px 内边距的内容区（42 高行/200 标签列由
/// `widgets::labeled_row` 保证）。分组标题由调用方用 `widgets::section_title` 绘制。
fn flat_group(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    add_contents(ui);
    ui.add_space(8.0);
}

/// 3FUI 原文说明行（用于补充说明，不替代行标签）。
fn setting_note(ui: &mut egui::Ui, text: &str) {
    let theme = crate::theme::current(ui.ctx());
    widgets::wrapped_label(ui, text.to_owned(), theme.text_secondary, theme.font_small);
}

/// 设置页容器：二级导航 + 子页内容（20px 内边距）+ 保存页脚。
pub fn show(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) {
    // 旧版任意值先归一化到候选档；归一化属于设置变更，标脏以便自动保存落盘。
    let mut changed = normalize_queue_candidates(&mut state.settings);
    let theme = state.theme;
    sub_nav_panel("settings-subnav", theme.settings_nav_width, &theme).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let filter = state.nav_filter.clone();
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
    });

    let page = state.settings_page;
    let mut saved = false;
    egui::Frame::NONE
        .inner_margin(egui::Margin::same(20))
        .show(ui, |ui| {
            widgets::page_scroll(ui, ("settings-content", page), |ui| {
                let page_changed = match page {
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
            request_save(state, &ctx, cmd_tx);
            ctx.data_mut(|data| data.remove_temp::<f64>(dirty_id));
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

// ---------------------------------------------------------------------------
// 保存页脚 / 自动保存
// ---------------------------------------------------------------------------

/// 保存页脚的操作结果。
struct SaveOutcome {
    /// 页脚自身有控件变化（目前恒为 false，保留扩展位）。
    changed: bool,
    /// 点击了「立即保存」。
    saved: bool,
}

fn save_footer(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) -> SaveOutcome {
    let theme = state.theme;
    ui.add_space(8.0);
    let mut outcome = SaveOutcome {
        changed: false,
        saved: false,
    };
    flat_group(ui, |ui| {
        ui.horizontal(|ui| {
            let save = widgets::primary_button(ui, "立即保存");
            if save.clicked() {
                // ExFloatingTip：保存结果通知锚定到「立即保存」按钮。
                state.settings_save_anchor = Some(save.rect);
                request_save(state, ui.ctx(), cmd_tx);
                outcome.saved = true;
            }
            let reprobe = widgets::secondary_button(ui, "重新探测 ffmpeg");
            if reprobe.clicked() {
                state.info_at(reprobe.rect, "正在重新探测 ffmpeg 能力…");
                let _ = cmd_tx.send(UiCommand::RecheckFfmpeg);
            }
        });
        ui.add_space(4.0);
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

/// 「恢复自动探测」：只清空 ffmpeg/ffprobe/ffplay 并返回是否有变化；工作目录保持不变。
///
/// 审计 D-17：3FUI 把进程路径与工作目录作为两个独立设置，合并按钮不应连带清空工作目录。
fn restore_auto_detect_paths(paths: &mut ffmpegfreeui_rs_core::settings::PathSettings) -> bool {
    if paths.program_paths_are_empty() {
        return false;
    }
    paths.reset_program_paths();
    true
}

/// 校验 + 清理 + 应用主题 + 请求应用层保存。
fn request_save(state: &mut AppState, ctx: &egui::Context, cmd_tx: &Sender<UiCommand>) {
    sanitize_custom_encoders(state);
    let notes = state.settings.validate_and_fix();
    if !notes.is_empty() {
        // D-19：路径不可用时只提示、不清空，因此这里用中性「设置提示」而非「已自动修正」。
        state.notify(
            NotificationLevel::Warning,
            format!("设置提示：{}", notes.join("；")),
        );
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

/// 保存设置后重载队列运行时设置（3FUI「改动立即生效」，审计 D-16）。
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
// 通用行控件（返回是否变化）
// ---------------------------------------------------------------------------

/// 单行文本设置。
fn row_text(
    ui: &mut egui::Ui,
    label: &str,
    param: &str,
    tooltip: &str,
    value: &mut String,
    placeholder: &str,
) -> bool {
    let mut changed = false;
    widgets::labeled_row(
        ui,
        RowLabel::new(label).param(param).tooltip(tooltip),
        |ui| {
            changed = widgets::text_field(ui, ("settings-text", label), value, placeholder, 420.0)
                .changed();
        },
    );
    changed
}

/// 单行路径设置（带系统文件/文件夹选择器）。
fn row_path(
    ui: &mut egui::Ui,
    label: &str,
    param: &str,
    tooltip: &str,
    value: &mut String,
    placeholder: &str,
    mode: widgets::PathPickMode,
) -> bool {
    let mut changed = false;
    widgets::labeled_row(
        ui,
        RowLabel::new(label).param(param).tooltip(tooltip),
        |ui| {
            changed = widgets::path_field(
                ui,
                ("settings-path", label),
                value,
                placeholder,
                460.0,
                mode,
                label,
            )
            .changed();
        },
    );
    changed
}

/// 单行开关设置。
fn row_switch(
    ui: &mut egui::Ui,
    label: &str,
    param: &str,
    tooltip: &str,
    value: &mut bool,
) -> bool {
    let mut changed = false;
    widgets::labeled_row(
        ui,
        RowLabel::new(label).param(param).tooltip(tooltip),
        |ui| {
            changed = widgets::switch_field(ui, ("settings-switch", label), value, "").changed();
        },
    );
    changed
}

/// 百分比滑块（75% ~ 200% UI 缩放）。
fn row_scale_slider(ui: &mut egui::Ui, value: &mut f32) -> bool {
    let mut percent = f64::from(*value) * 100.0;
    let mut changed = false;
    widgets::labeled_row(
        ui,
        RowLabel::new("UI 缩放")
            .param("ui.scale")
            .tooltip("0.75 ~ 2.0；修改立即生效并自动保存"),
        |ui| {
            changed = widgets::slider_field(ui, "settings-scale", &mut percent, 75.0..=200.0, "%")
                .changed();
        },
    );
    if changed {
        *value = (percent / 100.0) as f32;
    }
    changed
}

// ---------------------------------------------------------------------------
// 界面显示
// ---------------------------------------------------------------------------

fn render_interface(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let mut changed = false;
    let mut live_changed = false;

    flat_group(ui, |ui| {
        widgets::section_title(ui, "主题与缩放");
        let mut mode = state.settings.ui.theme;
        let mut mode_changed = false;
        widgets::labeled_row(
            ui,
            RowLabel::new("主题模式")
                .param("ui.theme")
                .tooltip("跟随系统：随桌面主题自动切换；浅色模式 / 深色模式：固定使用对应外观"),
            |ui| {
                mode_changed = widgets::combo_enum_field(
                    ui,
                    "settings-theme-mode",
                    &mut mode,
                    &THEME_MODE_OPTIONS,
                    220.0,
                    None,
                )
                .changed();
            },
        );
        if mode_changed {
            state.settings.ui.theme = mode;
            changed = true;
            live_changed = true;
        }
        let scale_changed = row_scale_slider(ui, &mut state.settings.ui.scale);
        changed |= scale_changed;
        live_changed |= scale_changed;

        let animations = row_switch(
            ui,
            "界面动画",
            "ui.animations",
            "关闭后控件状态切换无过渡动画",
            &mut state.settings.ui.animations,
        );
        changed |= animations;
        live_changed |= animations;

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
            RowLabel::new("窗口边框")
                .param("ui.window_chrome")
                .tooltip("自动（推荐）：统一使用自绘标题栏；系统标题栏为可选，修改需重启后生效"),
            |ui| {
                window_chrome_changed = widgets::combo_enum_field(
                    ui,
                    "settings-window-chrome",
                    &mut window_chrome,
                    &[
                        (WindowChromeMode::Auto, "自动（推荐：统一自绘标题栏）"),
                        (WindowChromeMode::Custom, "自绘标题栏"),
                        (WindowChromeMode::System, "系统标题栏"),
                    ],
                    340.0,
                    None,
                )
                .changed();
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
        // 窗口后端：Wayland 原生的 winit 0.30 不支持文件拖放；X11/XWayland 支持。
        let mut linux_backend = state.settings.ui.linux_backend;
        let mut backend_changed = false;
        widgets::labeled_row(
            ui,
            RowLabel::new("窗口后端").param("ui.linux_backend").tooltip(
                "自动：有 Wayland 用原生；X11（XWayland）支持从文件管理器拖拽文件；修改需重启生效",
            ),
            |ui| {
                backend_changed = widgets::combo_enum_field(
                    ui,
                    "settings-linux-backend",
                    &mut linux_backend,
                    &[
                        (LinuxBackend::Auto, "自动（推荐：Wayland 原生 / 否则 X11）"),
                        (LinuxBackend::X11, "X11 / XWayland（支持拖拽文件）"),
                        (LinuxBackend::Wayland, "Wayland 原生"),
                    ],
                    340.0,
                    None,
                )
                .changed();
            },
        );
        if backend_changed {
            state.settings.ui.linux_backend = linux_backend;
            changed = true;
        }
        widgets::wrapped_label(
            ui,
            "Wayland 原生模式不支持「从文件管理器拖拽文件到窗口」（winit 0.30 的后端限制），\
             可用准备文件页的「浏览文件…/浏览文件夹…/粘贴路径」，或选择 X11 后端后重启以启用拖拽。\
             也可用环境变量 FFMPEGFREEUI_RS_BACKEND=x11|wayland|auto 覆盖；后端修改需重启后生效。",
            state.theme.text_weak,
            state.theme.font_small,
        );
    });

    flat_group(ui, |ui| {
        widgets::section_title(ui, "字体与语言");
        // D-04：3FUI `全局字体` 即时应用（`Form_v6_设置_界面显示.Designer.vb:225`、
        // `Form_v6_设置_界面显示.vb:29-31` → `字体控制.更新所有控件字体属性()`）。
        let font_changed = row_text(
            ui,
            "全局字体",
            "ui.font",
            "留空使用捆绑的 HarmonyOS Sans SC；输入系统已安装的字体族名（fontconfig，如 Noto Sans CJK SC）后立即应用，找不到时回退捆绑字体",
            &mut state.settings.ui.font,
            "留空 = 捆绑字体",
        );
        changed |= font_changed;
        if font_changed {
            crate::theme::install_fonts(ui.ctx(), &state.settings.ui.font);
        }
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

    if live_changed {
        apply_live_theme(state, ui.ctx());
    }
    changed
}

// ---------------------------------------------------------------------------
// 功能设定（ffmpeg 路径 + 能力探测状态）
// ---------------------------------------------------------------------------

fn render_behavior(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) -> bool {
    let mut changed = false;

    flat_group(ui, |ui| {
        widgets::section_title(ui, "ffmpeg 可执行文件");
        changed |= row_path(
            ui,
            "ffmpeg 路径",
            "paths.ffmpeg",
            "留空：程序目录 → PATH → 常见系统路径自动探测",
            &mut state.settings.paths.ffmpeg,
            "留空 = 自动探测（如 /usr/bin/ffmpeg）",
            widgets::PathPickMode::File,
        );
        changed |= row_path(
            ui,
            "ffprobe 路径",
            "paths.ffprobe",
            "留空：取 ffmpeg 同目录/自动探测",
            &mut state.settings.paths.ffprobe,
            "留空 = 自动探测",
            widgets::PathPickMode::File,
        );
        changed |= row_path(
            ui,
            "ffplay 路径",
            "paths.ffplay",
            "留空：自动探测；缺失仅影响调试播放器",
            &mut state.settings.paths.ffplay,
            "留空 = 自动探测",
            widgets::PathPickMode::File,
        );
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let reprobe = widgets::secondary_button(ui, "重新探测 ffmpeg");
            if reprobe.clicked() {
                state.info_at(reprobe.rect, "正在重新探测 ffmpeg 能力…");
                let _ = cmd_tx.send(UiCommand::RecheckFfmpeg);
            }
            if widgets::secondary_button(ui, "恢复自动探测").clicked() {
                // D-17：只清 ffmpeg/ffprobe/ffplay，保留工作目录（3FUI 是独立设置项）。
                if restore_auto_detect_paths(&mut state.settings.paths) {
                    let _ = cmd_tx.send(UiCommand::RecheckFfmpeg);
                    changed = true;
                }
            }
            if state.capabilities_probing {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(
                    egui::RichText::new("正在后台探测…")
                        .size(state.theme.font_small)
                        .color(state.theme.text_secondary),
                );
            }
        });
    });

    flat_group(ui, |ui| {
        widgets::section_title(ui, "工作目录与日志");
        changed |= row_path(
            ui,
            "工作目录",
            "paths.work_dir",
            "填写后作为 ffmpeg/ffprobe/ffplay 子进程的工作目录；留空 = 不指定（子进程继承程序当前目录），\
             不是输入文件所在目录",
            &mut state.settings.paths.work_dir,
            "留空 = 不指定工作目录",
            widgets::PathPickMode::Folder,
        );
    });

    // 3FUI `Form_v6_设置_功能设定` 的 4 项行为设置（U6a 补齐）。行标签逐字用
    // HtmlColorLabel2/5/6/7 的 Text；顺序按 Designer y 坐标（Panel1 → Panel5 → Panel6 → Panel7）：
    // 工作目录（Panel2, y=41）之后是系统状态（y=93）→ 自动重置（y=219）→ 任务名称混淆（y=261）
    // → 独立参数面板切预设（y=303），之后才是日志三项（y=387/429/471）。
    flat_group(ui, |ui| {
        widgets::section_title(ui, "任务与参数面板");
        changed |= row_combo_with_3fui_label(
            ui,
            "有任务时系统要保持什么状态",
            "有任务时系统保持状态：阻止系统休眠（默认）/ 阻止显示器超时关闭 / 默认状态（不推荐）",
            &mut state.settings.behavior.system_state_while_running,
            &SYSTEM_STATE_OPTIONS,
            200.0,
        );
        changed |= row_combo_with_3fui_label(
            ui,
            "从主选项卡切回参数面板是否需要重置到第一个页面",
            "切回参数面板的页面：不要自动重置页面（默认）/ 自动切到参数总览",
            &mut state.settings.behavior.reset_panel_on_return,
            &PANEL_RESET_OPTIONS,
            200.0,
        );
        changed |= row_combo_with_3fui_label(
            ui,
            "你这任务正经吗？",
            "任务名称混淆方式：默认 / 我请来了喵喵星神（整名替换为「喵」）/ 华强买瓜宇宙（随机台词）；入队时套用",
            &mut state.settings.behavior.task_name_obfuscation,
            &TASK_NAME_OPTIONS,
            200.0,
        );
        changed |= row_combo_with_3fui_label(
            ui,
            "打开独立参数面板时要自动切到预设管理吗？",
            "打开独立参数面板时：默认第一个页面 / 自动切到预设管理",
            &mut state
                .settings
                .behavior
                .open_standalone_panel_in_preset_manager,
            &STANDALONE_PANEL_OPTIONS,
            200.0,
        );
        setting_note(
            ui,
            "任务名称混淆在任务加入队列时套用；处理器核心在「性能调度」页设置。",
        );
    });

    flat_group(ui, |ui| {
        widgets::section_title(ui, "编码队列日志");
        // 3FUI `编码队列项底部显示最新日志`（`Form_v6_设置_功能设定.Designer.vb:322,340-341`）。
        changed |= row_combo(
            ui,
            "编码队列项底部显示最新日志",
            "queue.show_latest_log",
            "队列页任务名称下方显示最新一行原始日志（默认「显示」）",
            &mut state.settings.queue.show_latest_log,
            &SHOW_HIDE_OPTIONS,
            200.0,
        );
        // 3FUI `编码队列任务日志保留行数`（`:212,230-233`）。
        changed |= row_combo(
            ui,
            "编码队列任务日志保留行数",
            "queue.log_keep",
            "任务日志窗口保留的总行数软上限（默认「保留 500 行」）；超限时只裁进度行，非进度日志永不裁剪",
            &mut state.settings.queue.log_keep,
            &LOG_KEEP_OPTIONS,
            200.0,
        );
        // 3FUI 6.6.2 `每个编码任务的进度日志保留条数`（默认关闭；非进度日志不受影响）。
        changed |= row_combo(
            ui,
            "每个编码任务的进度日志保留条数",
            "queue.progress_log_keep",
            "每个任务单独保留的进度日志条数（默认「关闭」）；非进度日志永不裁剪",
            &mut state.settings.queue.progress_log_keep,
            &PROGRESS_LOG_KEEP_OPTIONS,
            200.0,
        );
        // 3FUI 行标签原文（`Form_v6_设置_功能设定.Designer.vb:268,286-287`），不缩写。
        changed |= row_combo_with_3fui_label(
            ui,
            "编码队列任务日志窗口底部显示当前任务性能计数器",
            "任务日志窗口底部显示当前任务性能计数器（默认「显示」）",
            &mut state.settings.queue.log_performance,
            &SHOW_HIDE_OPTIONS,
            200.0,
        );
        // 3FUI 关闭窗口时只有「确认退出」这一种选择（`功能/其他初始化.vb:166-179`）：
        // 运行中/暂停任务 > 0 时询问是否退出，确认后不停止任务；队列持久化由重启恢复。
        // 3FUI 没有面向用户的「退出时清除所有任务」设置（FormMain_v6.vb:6 的私有 flag 在
        // :170 被无条件置 False，因此 :159 的停止分支永不执行），ffmpegfreeui-rs 也不提供该设置。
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

    // 诊断信息放最后：与 3FUI 功能设定页的「行为设置在上、诊断信息不占首屏」一致。
    flat_group(ui, |ui| {
        widgets::section_title(ui, "ffmpeg 能力探测");
        render_capabilities(state, ui);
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
        ui.horizontal(|ui| {
            widgets::chip(ui, "探测失败", theme.error);
            widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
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
    flat_group(ui, |ui| {
        widgets::section_title(ui, "队列");
        // 3FUI `处理器核心`（`Form_v6_设置_性能调度.Designer.vb:243-278,324`；
        // 行标签原文「处理器核心   任务处理器里的处理器相关性，仅对新任务生效」）。
        // 同一行右侧为 `ModernTextBox2`（100×32）+ `HtmlColorLabel6`
        // （Designer:215-232,242-256）：「短文本框：输入 ?~? 然后 Enter 来快速填写」。
        // 3FUI 6.5.2 没有任何该文本框的 TextChanged/KeyDown handler（全仓仅 Designer 引用），
        // 因此这里同样只复刻 UI 占位，不臆造快速填写逻辑（报告「仅 UI」白名单）。
        let quick_fill_id = egui::Id::unique("settings-processor-quick-fill");
        let mut quick_fill = ui
            .data_mut(|data| data.get_temp::<String>(quick_fill_id))
            .unwrap_or_default();
        widgets::labeled_row(
            ui,
            RowLabel::new("处理器核心")
                .param("queue.processor_affinity")
                .tooltip(
                    "指定处理器核心：逗号分隔 CPU 序号（如 0,2,4）；留空 = 不限制；\
                     仅对新任务生效。ffmpegfreeui-rs 用 taskset 绑定队列引擎启动的每个新 \
                     ffmpeg/ffprobe 子进程；集成工具页的抽流/比特率/质量评测使用独立进程，\
                     不受此项影响。",
                ),
            |ui| {
                changed = widgets::text_field(
                    ui,
                    ("settings-text-short", "处理器核心"),
                    &mut state.settings.queue.processor_affinity,
                    "",
                    200.0,
                )
                .changed();
                ui.add_space(10.0);
                let _ = widgets::text_field(ui, "processor-quick-fill", &mut quick_fill, "", 100.0);
                ui.label(
                    egui::RichText::new("短文本框：输入 ?~? 然后 Enter 来快速填写")
                        .size(state.theme.font_small)
                        .color(state.theme.text_secondary),
                )
                .on_hover_text("该快速填写功能为界面占位，尚未接入实际逻辑");
            },
        );
        ui.data_mut(|data| data.insert_temp(quick_fill_id, quick_fill));
        setting_note(ui, "任务处理器里的处理器相关性，仅对新任务生效");
        // 3FUI `自动开始数量` 10 档（`Form_v6_设置_性能调度.Designer.vb:131,161-170,189`）；
        // 说明原文：「视频建议 1，音频或图片可以尝试按照 CPU 核心数量」。
        changed |= row_combo(
            ui,
            "自动开始数量",
            "queue.concurrency",
            "同时自动开始/运行的任务数（默认「同时进行 1 个任务」；\
             手动开始可绕过该上限）",
            &mut state.settings.queue.concurrency,
            &AUTO_START_COUNT_OPTIONS,
            200.0,
        );
        setting_note(ui, "视频建议 1，音频或图片可以尝试按照 CPU 核心数量");
        changed |= row_switch(
            ui,
            "自动开始",
            "queue.auto_start",
            "队列中有任务时自动开始处理（受自动开始数量约束）",
            &mut state.settings.queue.auto_start,
        );
        // 3FUI `编码队列刷新速度` 5 档下拉（默认索引 2 = 1s）；
        // 说明文案原文（`Form_v6_设置_性能调度.Designer.vb:127`）：
        // 「低性能设备可以降低来节约不必要的开支」。
        changed |= row_combo(
            ui,
            "编码队列刷新速度",
            "queue.refresh_interval_ms",
            "编码队列界面刷新速度（默认「默认速度（1s）」）",
            &mut state.settings.queue.refresh_interval_ms,
            &REFRESH_INTERVAL_OPTIONS,
            200.0,
        );
        setting_note(ui, "低性能设备可以降低来节约不必要的开支");
    });

    flat_group(ui, |ui| {
        widgets::section_title(ui, "提示音与失败输出");
        // 3FUI `是否启用提示音`（`Form_v6_设置_功能设定.Designer.vb:593,611-612`；
        // `功能/编码队列_v6.vb:760-767` 全部完成/出错时播放）。
        changed |= row_combo(
            ui,
            "是否启用提示音",
            "behavior.play_finished_sound",
            "全部任务完成后播放提示音：有任务出错时播放错误音，否则播放完成音（默认启用）",
            &mut state.settings.behavior.play_finished_sound,
            &SOUND_OPTIONS,
            200.0,
        );
        // 3FUI 行标签原文（`Form_v6_设置_功能设定.Designer.vb:157,175-177`），不缩写；
        // 语义 `功能/编码任务_v6.vb:860-884`（仅 .mp4、排除输入文件）。
        changed |= row_combo_with_3fui_label(
            ui,
            "任务失败或手动停止时是否删除报废 MP4",
            "0=删除到回收站（默认）/1=彻底删除/2=什么都不做；仅处理本任务本次创建的 .mp4 输出",
            &mut state.settings.behavior.failed_output_delete,
            &FAILED_OUTPUT_DELETE_OPTIONS,
            200.0,
        );
    });
    changed
}

// ---------------------------------------------------------------------------
// 高级（自定义编码器 / 数据目录 / 缓存）
// ---------------------------------------------------------------------------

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
            if exists && widgets::danger_button(ui, "清除缓存文件").clicked() {
                match std::fs::remove_file(&cache_path) {
                    Ok(()) => {
                        let _ = cmd_tx.send(UiCommand::Notify {
                            level: NotificationLevel::Success,
                            text: "已清除 ffmpeg 能力探测缓存".to_owned(),
                        });
                    }
                    Err(error) => {
                        let _ = cmd_tx.send(UiCommand::Notify {
                            level: NotificationLevel::Error,
                            text: format!("清除缓存失败：{error}"),
                        });
                    }
                }
            }
        });
    });
    changed
}

/// 自定义视频编码器列表编辑。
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
        egui::ScrollArea::vertical()
            .id_salt("custom-encoders-scroll")
            .max_height(360.0)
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
                            );
                            changed |= row_text(
                                ui,
                                "命令行名",
                                "command_name",
                                "传给 ffmpeg -c:v 的名称（如 libx264、h264_vaapi）",
                                &mut encoder.command_name,
                                "例如 h264_vaapi",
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
                                        150.0,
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
            let content = text_x(&output, "主题与缩放").expect("界面显示页应有「主题与缩放」");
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
        // 3FUI `Form_v6_设置_功能设定.Designer.vb:376,430,485,647`（HtmlColorLabel 文案逐字）
        // 与 Items（:394-395,448-450,503-504,665-667）；默认均索引 0。
        let (state, texts) = render_settings_texts(SettingsPage::Behavior, |_| {});
        assert_has_text(&texts, "有任务时系统要保持什么状态");
        assert_has_text(&texts, "阻止系统休眠（默认）");
        assert_has_text(&texts, "从主选项卡切回参数面板是否需要重置到第一个页面");
        assert_has_text(&texts, "不要自动重置页面");
        assert_has_text(&texts, "你这任务正经吗？");
        assert_has_text(&texts, "默认");
        assert_has_text(&texts, "打开独立参数面板时要自动切到预设管理吗？");
        assert_has_text(&texts, "默认第一个页面");
        assert_eq!(
            state.settings.behavior.system_state_while_running,
            ffmpegfreeui_rs_core::settings::SystemStateWhileRunning::PreventSleep
        );
        assert_eq!(
            state.settings.behavior.reset_panel_on_return,
            ffmpegfreeui_rs_core::settings::PanelResetOnReturn::KeepCurrent
        );
        assert_eq!(
            state.settings.behavior.task_name_obfuscation,
            ffmpegfreeui_rs_core::settings::TaskNameObfuscation::None
        );
        assert!(
            !state
                .settings
                .behavior
                .open_standalone_panel_in_preset_manager
        );

        // 非默认值应显示 3FUI 候选文案（顺序：默认 → 非默认）。
        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |state| {
            state.settings.behavior.system_state_while_running =
                ffmpegfreeui_rs_core::settings::SystemStateWhileRunning::PreventDisplaySleep;
            state.settings.behavior.reset_panel_on_return =
                ffmpegfreeui_rs_core::settings::PanelResetOnReturn::Overview;
            state.settings.behavior.task_name_obfuscation =
                ffmpegfreeui_rs_core::settings::TaskNameObfuscation::Huaqiang;
            state
                .settings
                .behavior
                .open_standalone_panel_in_preset_manager = true;
        });
        assert_has_text(&texts, "阻止显示器超时关闭");
        assert_has_text(&texts, "自动切到参数总览");
        assert_has_text(&texts, "华强买瓜宇宙");
        assert_has_text(&texts, "自动切到预设管理");
    }

    #[test]
    fn behavior_settings_follow_3fui_designer_y_order_and_close_note_is_factual() {
        // 3FUI `Form_v6_设置_功能设定.Designer.vb` 的 Panel y 坐标：
        // 工作目录 41 → 系统状态 93 → 自动重置 219 → 名称混淆 261 → 独立参数面板 303
        // → 最新日志 387 → 日志保留 429 → 性能计数器 471。
        let positions = render_settings_positions(SettingsPage::Behavior, |_| {});
        let y = |needle: &str| {
            positions
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, y)| *y)
                .unwrap_or_else(|| panic!("设置页缺少文案「{needle}」：{positions:#?}"))
        };
        let work_dir = y("工作目录");
        let behavior_title = y("任务与参数面板");
        let system_state = y("有任务时系统要保持什么状态");
        let reset_panel = y("从主选项卡切回参数面板是否需要重置到第一个页面");
        let task_name = y("你这任务正经吗？");
        let standalone = y("打开独立参数面板时要自动切到预设管理吗？");
        let latest_log = y("编码队列项底部显示最新日志");
        let close_note = y("关闭行为");
        assert!(
            work_dir < behavior_title
                && behavior_title < system_state
                && system_state < reset_panel
                && reset_panel < task_name
                && task_name < standalone
                && standalone < latest_log
                && latest_log < close_note,
            "4 项必须位于工作目录之后、日志/关闭行为之前（3FUI y 序）：\
             work_dir={work_dir}, behavior_title={behavior_title}, system={system_state}, \
             reset={reset_panel}, name={task_name}, standalone={standalone}, \
             latest_log={latest_log}, close={close_note}"
        );

        // D-22：3FUI 只有 Yes/No 确认退出（`功能/其他初始化.vb:166-179`），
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
        // 3FUI `ModernTextBox2` 100×32 +「短文本框…」提示（Designer:215,242-256）；
        // 6.5.2 无 handler，ffmpegfreeui-rs 只复刻 UI（报告记录「仅 UI」）。
        assert_has_text(&texts, "短文本框：输入 ?~? 然后 Enter 来快速填写");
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

        // 旧版越界值（0/11）归一化到 1/10，避免下拉「（未知）」并触发自动保存。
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
        // 审查 W3-3：行标签必须逐字用 3FUI Designer 原文，不得自造缩写。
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
        // D-12：3FUI 无「日志写入文件」，该行必须删除。
        assert!(
            !texts.iter().any(|text| text.contains("日志写入文件")),
            "死设置「日志写入文件」不应再出现：{texts:#?}"
        );
    }

    #[test]
    fn schedule_page_renders_3fui_refresh_speed_sound_and_failed_delete() {
        // 3FUI `Form_v6_设置_性能调度.Designer.vb:97-101,127`；
        // `Form_v6_设置_功能设定.Designer.vb:157,175-177,593,611-612`（文案逐字）。
        let (state, texts) = render_settings_texts(SettingsPage::Schedule, |_| {});
        assert_has_text(&texts, "编码队列刷新速度");
        assert_has_text(&texts, "默认速度（1s）");
        assert_has_text(&texts, "低性能设备可以降低来节约不必要的开支");
        assert_has_text(&texts, "是否启用提示音");
        assert_has_text(&texts, "启用提示音");
        // 审查 W3-3：失败输出删除行标签逐字用 3FUI Designer 原文，不缩写。
        assert_has_text(&texts, "任务失败或手动停止时是否删除报废 MP4");
        assert!(
            !texts.iter().any(|text| text.as_str() == "失败输出删除"),
            "不应使用自造缩写行标签「失败输出删除」：{texts:#?}"
        );
        assert_has_text(&texts, "删除到回收站");
        assert_eq!(state.settings.queue.refresh_interval_ms, 1000);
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
        // 审查 W3-3 Minor：打开设置页时的旧值归一化必须标脏，由自动保存落盘。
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
        // 第二帧：静默期（1.2s）已过 → 自动保存一次。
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
        // D-04：3FUI「全局字体」即时应用（`Form_v6_设置_界面显示.vb:29-31`）。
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
    fn restore_auto_detect_paths_keeps_work_dir() {
        // D-17：「恢复自动探测」只清三个进程路径，不得连带清空工作目录。
        let mut paths = ffmpegfreeui_rs_core::settings::PathSettings {
            ffmpeg: "/opt/ffmpeg/ffmpeg".to_owned(),
            ffprobe: "/opt/ffmpeg/ffprobe".to_owned(),
            ffplay: "/opt/ffmpeg/ffplay".to_owned(),
            work_dir: "/data/work".to_owned(),
        };
        assert!(restore_auto_detect_paths(&mut paths));
        assert!(paths.ffmpeg.is_empty() && paths.ffprobe.is_empty() && paths.ffplay.is_empty());
        assert_eq!(paths.work_dir, "/data/work", "工作目录应保留");
        // 已是自动探测状态时不产生“变更”，避免无意义的重探测/自动保存。
        assert!(!restore_auto_detect_paths(&mut paths));
    }

    #[test]
    fn settings_footer_has_no_selfmade_autosave_status_chip() {
        // D-18：自动保存保留，但不再显示自造的“有未保存改动/已保存”状态 chip。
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
    fn work_dir_copy_matches_3fui_inherit_cwd_semantics() {
        // D-38：3FUI 工作目录是子进程 WorkingDirectory；留空 = 不指定（继承程序当前目录），
        // 不是“输入文件所在目录”。
        let (_, texts) = render_settings_texts(SettingsPage::Behavior, |_| {});
        assert_has_text(&texts, "留空 = 不指定工作目录");
        for wrong in ["留空使用输入文件目录", "留空 = 输入文件所在目录"] {
            assert!(
                !texts.iter().any(|text| text.contains(wrong)),
                "工作目录文案不应再写「{wrong}」：{texts:#?}"
            );
        }
    }

    #[test]
    fn window_chrome_auto_label_matches_custom_titlebar_implementation() {
        // D-05：Auto 实现恒为自绘标题栏，选项文案不应再写“Wayland 系统 / X11 自绘”。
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
}
