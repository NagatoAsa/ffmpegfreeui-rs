//! 设置子页「编码队列自恢复」（3FUI 6.6.11 `Form_v6_设置_编码队列自恢复`）。
//!
//! 页面职责：
//! - 下拉开关（默认「启用（强烈推荐）」；另一项「禁用（强烈警告）」）；
//! - 说明代价（频繁写盘、SSD 建议、缓存占用/写入量量级）、恢复限制与强警示；
//! - 选项改变立即持久化并下发引擎 `SetSelfRecovery`（由设置保存链
//!   `SaveSettings → QueueWiring::reload_settings` 完成）；不提供“稍后重启生效”；
//! - Web/WASM：`ApplyQueueSelfRecovery` 经 `SettingsBackend::set_self_recovery`
//!   → `PUT /api/v1/queue/recovery`（`If-Match`）落盘并下发引擎；页面只修改
//!   内存值并触发保存命令，不写本地 `Settings.json`；
//! - 页面布局复用 `settings.rs` 的 `flat_group`/`settings_row`/`setting_note`/`settings_combo`
//!   约定与共享 `widgets::*` 控件，不新建平行设置控件。

use eframe::egui;

use crate::state::AppState;
use crate::widgets;

use super::settings::{flat_group, setting_note, settings_combo_anchored, settings_row};

/// 自恢复开关下拉选项（索引 0 = 启用，默认；索引 1 = 禁用）。
///
/// 文案必须保留“强烈推荐/强烈警告”的语义与顺序（不得弱化为中性“开启/关闭”）。
pub const QUEUE_RECOVERY_OPTIONS: [(bool, &str); 2] =
    [(true, "启用（强烈推荐）"), (false, "禁用（强烈警告）")];

/// 编码队列自恢复页渲染结果：交给设置页保存链。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueRecoveryOutcome {
    /// 设置（`settings.queue.self_recovery_enabled`）是否发生变化。
    pub changed: bool,
    /// 选项改变要求立即保存（不等 1.2s 静默期；崩溃/强杀后开关状态不回退）。
    pub save_requested: bool,
}

/// 渲染「编码队列自恢复」设置页。
///
/// 选项变化只修改 `state.settings.queue.self_recovery_enabled` 并返回
/// [`QueueRecoveryOutcome::save_requested`]；实际持久化与服务开关切换由设置页保存链
/// （`UiCommand::SaveSettings → persist_settings → QueueBridge::reload_settings →
/// QueueWiring::reload_settings → QueueCommand::SetSelfRecovery`）完成；Web 端由
/// `UiCommand::ApplyQueueSelfRecovery` → `SettingsBackend::set_self_recovery` 完成。
pub fn render(state: &mut AppState, ui: &mut egui::Ui) -> QueueRecoveryOutcome {
    let mut outcome = QueueRecoveryOutcome::default();
    let theme = state.theme;

    flat_group(ui, |ui| {
        widgets::section_title(ui, "编码队列自恢复机制");
        setting_note(
            ui,
            "在遭遇断电、进程被强制结束、意外退出时保留全部任务，以便下次启动时恢复。",
        );
        ui.add_space(8.0);

        let mut enabled = state.settings.queue.self_recovery_enabled;
        let mut changed = false;
        let _ = settings_row(ui, |ui| {
            changed = settings_combo_anchored(
                ui,
                "编码队列自恢复机制",
                "recovery.toggle",
                &mut enabled,
                &QUEUE_RECOVERY_OPTIONS,
                200.0,
            );
        });
        if changed {
            state.settings.queue.self_recovery_enabled = enabled;
            outcome.changed = true;
            outcome.save_requested = true;
        }

        ui.add_space(8.0);
        setting_note(
            ui,
            "此功能的代价是需要较频繁地向硬盘写入数据。建议把程序放在快速、稳定的固态硬盘（SSD）上，\
             以便随时保存最新变化。任务数量达到几万、且预设基本相同时，队列缓存占用约 1 MB；\
             同时执行 1 个任务时，每秒写入量低于 1 kbps。",
        );
        setting_note(
            ui,
            "重启后仍存活的旧进程退出时，队列会重新检查可自动开始的任务。旧任务会显示为“已停止”，\
             无法据此判断原任务是否成功，请检查输出文件。任务日志不随队列保存，中断的编码无法从断点续跑。",
        );
        ui.add_space(8.0);
        widgets::wrapped_label(
            ui,
            "强烈不推荐关闭！关闭后会立即停止保存并删除已有的队列恢复缓存（当前内存队列仍会保留）；\
             若此时突然断电或进程被强杀，已配置的队列将无法恢复。重新开启时会从当前内存队列重建缓存。"
                .to_owned(),
            theme.error,
            theme.font_body,
        );
    });

    outcome
}
