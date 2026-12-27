//! Web 壳共享渲染。
//!
//! 登录页、检会话页、顶栏与应用外壳（侧栏/内容页/媒体流选择器）的 egui UI 统一在
//! 本模块实现；`crates/ui-web` 只提供 Web 状态、会话/SSE/传输/适配器/浏览器桥，
//! 逐帧把当前视图与状态注入这里。视觉与 e2e 锚点（`login.*`/`topbar.*`）保持与
//! 迁移前一致；登录页沿用原生/中性文案（不展示浏览器会话、开发参数或浏览器存储等
//! Web 专属说明）；本模块不依赖 `ui-web`，也不含任何浏览器/窗口/退出控件。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::pages;
use crate::state::AppState;
use crate::theme::Theme;

use super::nav;

/// 浏览器壳当前视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebShellView {
    /// `/auth/session` 尚未完成。
    Checking,
    /// 未登录：只渲染登录页。
    Login,
    /// 已登录：顶栏 + 侧栏 + 页面内容。
    App,
}

/// 顶栏状态（由 Web 壳从 `WebStatus` 映射注入；格式化后的健康摘要与 SSE 状态文案）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebTopbarStatus {
    /// `/healthz` 成功摘要（如 `ok v0.11.0`）。
    pub health: Option<String>,
    /// `/healthz` 失败文本（已经按顶栏宽度截断）。
    pub health_error: Option<String>,
    /// SSE 状态标签（`SseStatus::label()`）。
    pub sse_status: String,
    /// 已收到的 SSE 事件数。
    pub sse_events: u64,
    /// 刷新请求进行中（禁用「刷新」）。
    pub refresh_in_flight: bool,
}

/// 顶栏点击产生的动作；由 Web 壳执行刷新/重连/登出及会话清理。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WebTopbarActions {
    /// 刷新远端数据。
    pub refresh: bool,
    /// 重新连接 SSE。
    pub reconnect: bool,
    /// 结束当前浏览器会话（不停止服务）。
    pub logout: bool,
}

/// 检会话页：产品/版本 + 加载指示。
pub fn show_checking(ui: &mut egui::Ui, theme: &Theme) {
    egui::CentralPanel::default()
        .frame(nav::content_frame(theme, 20.0))
        .show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                ui.label(
                    egui::RichText::new(ffmpegfreeui_rs_core::PRODUCT_NAME)
                        .size(26.0)
                        .strong()
                        .color(theme.text_strong),
                );
                ui.label(
                    egui::RichText::new(format!("WebUI · v{}", ffmpegfreeui_rs_core::VERSION))
                        .size(13.0)
                        .color(theme.text_weak),
                );
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("正在检查会话…").color(theme.text));
                });
            });
        });
}

/// 登录页：仅密码输入 + 提交（无顶栏/导航/窗口/退出/停服控件）。
///
/// 可见文案保持中性/原生风格：标题、密码标签/占位、登录按钮与服务端错误；
/// 不显示浏览器会话、`--web-no-auth` 或浏览器存储等 Web 专属说明。
///
/// 返回 `true` 表示用户请求提交登录；密码缓冲由调用方拥有并在提交/清理时处理。
pub fn show_login_page(
    ui: &mut egui::Ui,
    theme: &Theme,
    password: &mut String,
    login_in_flight: bool,
    auth_error: Option<&str>,
) -> bool {
    let mut submit = false;
    egui::CentralPanel::default()
        .frame(nav::content_frame(theme, 20.0))
        .show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(70.0);
                ui.label(
                    egui::RichText::new(ffmpegfreeui_rs_core::PRODUCT_NAME)
                        .size(26.0)
                        .strong()
                        .color(theme.text_strong),
                );
                ui.label(
                    egui::RichText::new(format!("WebUI · v{}", ffmpegfreeui_rs_core::VERSION))
                        .size(13.0)
                        .color(theme.text_weak),
                );
                ui.add_space(16.0);
                egui::Frame::NONE
                    .fill(theme.card_elevated)
                    .stroke(egui::Stroke::new(1.0, theme.border))
                    .corner_radius(egui::CornerRadius::same(theme.radius_dialog))
                    .inner_margin(egui::Margin::same(22))
                    .show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.label(
                            egui::RichText::new("登录")
                                .size(theme.font_title)
                                .strong()
                                .color(theme.text_strong),
                        );
                        ui.add_space(8.0);
                        // Controls come from the shared login model: exactly a
                        // password field and a submit button.
                        for control in nav::WEB_LOGIN_MODEL {
                            match control {
                                nav::WebLoginControl::Password => {
                                    ui.label(
                                        egui::RichText::new(control.label())
                                            .size(theme.font_small)
                                            .color(theme.text),
                                    );
                                    let response = ui.add(
                                        egui::TextEdit::singleline(password)
                                            .password(true)
                                            .hint_text("请输入密码")
                                            .desired_width(f32::INFINITY)
                                            .frame(crate::widgets::plain_text_edit_frame(
                                                theme,
                                                egui::Margin::symmetric(10, 5),
                                            )),
                                    );
                                    #[cfg(feature = "e2e")]
                                    crate::e2e::record_control(control.anchor(), response.rect);
                                    if response.lost_focus()
                                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                                    {
                                        submit = true;
                                    }
                                }
                                nav::WebLoginControl::Submit => {
                                    ui.add_space(8.0);
                                    let button = ui.add_enabled(
                                        !login_in_flight,
                                        egui::Button::new(control.label())
                                            .min_size(egui::vec2(360.0, 32.0)),
                                    );
                                    #[cfg(feature = "e2e")]
                                    crate::e2e::record_control(control.anchor(), button.rect);
                                    if button.clicked() {
                                        submit = true;
                                    }
                                }
                            }
                        }
                        if login_in_flight {
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("登录中…");
                            });
                        }
                        if let Some(error) = auth_error {
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(error)
                                    .size(theme.font_small)
                                    .color(theme.error),
                            );
                        }
                    });
            });
        });
    submit && !login_in_flight
}

/// 顶栏：产品/版本、服务/SSE 状态、刷新/重连/登出（无窗口/退出/停服）。
pub fn show_topbar(ui: &mut egui::Ui, theme: &Theme, status: &WebTopbarStatus) -> WebTopbarActions {
    let mut actions = WebTopbarActions::default();
    egui::Panel::top("ffmpegfreeui-rs-web-topbar")
        .exact_size(44.0)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            egui::Frame::NONE
                .fill(theme.titlebar)
                .inner_margin(egui::Margin::symmetric(10, 6)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                for item in nav::WEB_TOPBAR_MODEL {
                    match item {
                        nav::WebTopbarItem::Product => {
                            ui.label(
                                egui::RichText::new(item.label())
                                    .strong()
                                    .size(15.0)
                                    .color(theme.text),
                            );
                        }
                        nav::WebTopbarItem::Version => {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} v{}",
                                    item.label(),
                                    ffmpegfreeui_rs_core::VERSION
                                ))
                                .size(12.0)
                                .color(theme.text_weak),
                            );
                            ui.separator();
                        }
                        nav::WebTopbarItem::ServiceStatus => {
                            let health_text = service_status_text(
                                item.label(),
                                status.health.as_deref(),
                                status.health_error.as_deref(),
                            );
                            ui.label(health_text);
                        }
                        nav::WebTopbarItem::SseStatus => {
                            ui.label(format!(
                                "{} {}（{} 事件）",
                                item.label(),
                                status.sse_status,
                                status.sse_events
                            ));
                        }
                        nav::WebTopbarItem::Refresh
                        | nav::WebTopbarItem::Reconnect
                        | nav::WebTopbarItem::Logout => {}
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for item in nav::WEB_TOPBAR_MODEL.iter().rev() {
                        if item.anchor().is_none() {
                            continue;
                        }
                        let enabled = !matches!(
                            item,
                            nav::WebTopbarItem::Refresh if status.refresh_in_flight
                        );
                        let button = ui.add_enabled(enabled, egui::Button::new(item.label()));
                        #[cfg(feature = "e2e")]
                        if let Some(anchor) = item.anchor() {
                            crate::e2e::record_control(anchor, button.rect);
                        }
                        if button.clicked() {
                            match item {
                                nav::WebTopbarItem::Refresh => actions.refresh = true,
                                nav::WebTopbarItem::Reconnect => actions.reconnect = true,
                                nav::WebTopbarItem::Logout => actions.logout = true,
                                nav::WebTopbarItem::Product
                                | nav::WebTopbarItem::Version
                                | nav::WebTopbarItem::ServiceStatus
                                | nav::WebTopbarItem::SseStatus => {}
                            }
                        }
                    }
                });
            });
        });
    actions
}

/// 页面内容区（共享页面渲染）。
fn show_content(ui: &mut egui::Ui, state: &mut AppState, cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    let padding = nav::page_content_padding(state.page);
    egui::CentralPanel::default()
        .frame(nav::content_frame(&theme, padding))
        .show(ui, |ui| {
            pages::render_page(state.page, state, ui, cmd_tx);
        });
}

/// 应用外壳：顶栏 + 一级侧栏 + 当前页面 + 跨页媒体流选择器。
///
/// 返回顶栏动作；刷新/重连/登出与浏览器会话/SSE 处理仍由 Web 壳执行。
pub fn show_app(
    ui: &mut egui::Ui,
    state: &mut AppState,
    cmd_tx: &Sender<UiCommand>,
    status: &WebTopbarStatus,
    running_or_paused: usize,
) -> WebTopbarActions {
    let theme = state.theme;
    let actions = show_topbar(ui, &theme, status);
    nav::sidebar(ui, state, running_or_paused, nav::WEB_SIDEBAR_IDS);
    show_content(ui, state, cmd_tx);
    // 跨页媒体流选择器（原生 `app.rs` 每帧渲染；浏览器壳同样渲染）。
    let ctx = ui.ctx().clone();
    pages::preset_panel::stream_selector::show(state, &ctx, cmd_tx);
    actions
}

/// 顶栏「服务」状态文本（共享格式化，便于测试与原生/Web 对齐）。
#[must_use]
pub fn service_status_text(
    label: &str,
    health: Option<&str>,
    health_error: Option<&str>,
) -> String {
    match (health, health_error) {
        (Some(health), _) => format!("{label} {health}"),
        (None, Some(error)) => format!("{label}异常：{error}"),
        (None, None) => format!("{label}检查中…"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_status_text_formats_health_error_and_loading() {
        assert_eq!(
            service_status_text("服务", Some("ok v0.11.0"), Some("ignored")),
            "服务 ok v0.11.0"
        );
        assert_eq!(
            service_status_text("服务", None, Some("连接被拒绝")),
            "服务异常：连接被拒绝"
        );
        assert_eq!(service_status_text("服务", None, None), "服务检查中…");
    }

    #[test]
    fn topbar_actions_default_to_no_action() {
        let actions = WebTopbarActions::default();
        assert!(!actions.refresh && !actions.reconnect && !actions.logout);
        assert_ne!(WebShellView::Checking, WebShellView::App);
    }
}
