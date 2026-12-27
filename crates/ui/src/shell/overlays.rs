//! 主题应用与浮层（通知/错误/信息/引导/确认模态）——原生 `app.rs` 与浏览器壳共用。
//!
//! 退出确认（`ConfirmAction::Quit*`）属于桌面生命周期：原生 `app.rs` 负责分派；浏览器壳
//! 必须用 [`web_confirm`]（丢弃且不渲染退出动作），不得构造退出确认。

use eframe::egui;
use ffmpegfreeui_rs_core::settings::NoticeSnoozeSpan;

use crate::events::{ConfirmAction, ConfirmDialog, NoticeSnoozeChoice, request_open_task_log};
use crate::state::{AppState, Page};
use crate::theme::Theme;
use crate::widgets;

/// 应用主题（启动/设置变化/系统主题变化后调用）。
///
/// 截图模式关闭动画，保证首帧就是稳定终态（入场动画不污染截图验收）；浏览器
/// `AppState::screenshot` 恒为 `None`，动画跟随界面设置。
pub fn apply_theme(ctx: &egui::Context, state: &mut AppState) -> Theme {
    let mut theme = Theme::for_mode_ctx(ctx, state.settings.ui.theme);
    theme.animations = state.settings.ui.animations && state.screenshot.is_none();
    state.theme = theme;
    theme.apply(ctx, state.scale);
    ctx.request_repaint();
    theme
}

/// 绘制通知浮层；返回设置是否因「不再提示」而变化（调用方负责持久化）。
pub fn show_notifications(ctx: &egui::Context, state: &mut AppState) -> bool {
    let suppressed_notices = widgets::show_notifications(ctx, &mut state.notifications);
    apply_suppressed_notices(state, suppressed_notices)
}

/// 展示阻塞式错误模态、信息模态与报错新手引导（错误/信息/确认模态优先，不叠加）。
///
/// 返回设置是否因引导免打扰选择而变化（调用方负责持久化）。
pub fn show_error_dialogs(ctx: &egui::Context, state: &mut AppState) -> bool {
    let mut settings_changed = false;

    // Critical 错误模态（阻塞式，「确定」；任务失败弹窗另有「查看日志」）；
    // 文案由 app 事件逐字传入。
    if let Some(dialog) = state.error_dialog.clone()
        && let Some(action) = widgets::show_error_modal_action(ctx, &dialog)
    {
        state.dismiss_error_dialog();
        if action == widgets::ErrorModalAction::ViewLog
            && let Some(task_id) = dialog.task_id
        {
            // 打开失败任务的日志：切到队列页，由队列页下一帧选中任务并激活日志 Tab。
            state.page = Page::Queue;
            request_open_task_log(task_id);
        }
    }

    // 信息模态（`-test` 的「哔哔」；阻塞式，单「确定」）。
    if let Some(dialog) = state.message_dialog.clone()
        && widgets::show_message_modal(ctx, &dialog).is_some()
    {
        state.dismiss_message_dialog();
    }

    // 报错新手引导（3 个免打扰档 + 关闭）：错误/信息/确认模态优先，避免同时叠加多个模态。
    if state.error_dialog.is_none()
        && state.message_dialog.is_none()
        && state.confirm.is_none()
        && let Some(guide) = state.notice_guide.clone()
        && let Some(choice) = widgets::show_error_guide_modal(ctx, &guide)
    {
        state.dismiss_error_guide();
        settings_changed = apply_notice_guide_choice(state, &guide.key, choice);
    }

    settings_changed
}

/// 共享确认模态（含桌面退出确认；Web 壳必须改用 [`web_confirm`]）。
pub fn show_confirm(ctx: &egui::Context, dialog: &ConfirmDialog) -> Option<bool> {
    widgets::show_confirm_modal(ctx, dialog)
}

/// 浏览器壳是否允许构造/渲染该确认动作：桌面退出/停服类动作一律丢弃。
#[must_use]
pub fn confirm_action_allowed(action: ConfirmAction) -> bool {
    !action.is_quit()
}

/// Web 安全确认模态：`ConfirmAction::Quit*` 被丢弃（既不渲染也不返回），其它确认正常。
pub fn web_confirm(ctx: &egui::Context, dialog: &ConfirmDialog) -> Option<bool> {
    if !confirm_action_allowed(dialog.action) {
        return None;
    }
    show_confirm(ctx, dialog)
}

/// 把用户点「不再提示」的通知 key 写入设置；返回设置是否有变化。
///
/// 持久化由调用方负责，避免在展示路径里重复保存。
pub fn apply_suppressed_notices(state: &mut AppState, keys: Vec<String>) -> bool {
    let mut changed = false;
    for key in keys {
        changed |= state.settings.suppress_notice(&key);
        // 永久免打扰后清理同 key 的定时项，避免设置里留下无意义条目。
        changed |= state.settings.clear_notice_snooze(&key);
    }
    changed
}

/// 应用报错引导的免打扰选择：今日/本月写定时免打扰，永久写 `suppressed_notices`。
///
/// 返回设置是否发生变化（`Close` 恒为 false），由调用方负责持久化。
pub fn apply_notice_guide_choice(
    state: &mut AppState,
    key: &str,
    choice: NoticeSnoozeChoice,
) -> bool {
    match choice {
        NoticeSnoozeChoice::Close => false,
        NoticeSnoozeChoice::Today => state.settings.snooze_notice(key, NoticeSnoozeSpan::Today),
        NoticeSnoozeChoice::ThisMonth => state
            .settings
            .snooze_notice(key, NoticeSnoozeSpan::ThisMonth),
        NoticeSnoozeChoice::Forever => {
            let suppressed = state.settings.suppress_notice(key);
            // 永久免打扰后不再保留同一 key 的临时截止时间，避免设置里积累无意义条目。
            let cleared = state.settings.clear_notice_snooze(key);
            suppressed || cleared
        }
    }
}
