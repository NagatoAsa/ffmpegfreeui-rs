//! shell policy tests (native): the shared browser-shell model and the
//! extracted `ui::shell` helpers must never expose desktop window controls,
//! app exit, service stop, or desktop quit-confirmation actions.

use ffmpegfreeui_rs_ui::events::{ConfirmAction, ConfirmDialog};
use ffmpegfreeui_rs_ui::shell::nav::{
    self, WEB_LOGIN_MODEL, WEB_TOPBAR_MODEL, WebLoginControl, WebTopbarItem,
};
use ffmpegfreeui_rs_ui::shell::overlays;
use ffmpegfreeui_rs_ui::shell::web;
use ffmpegfreeui_rs_ui::state::Page;
use ffmpegfreeui_rs_ui::theme::Theme;

/// Labels a browser shell must never show for window/exit/service lifecycle.
const FORBIDDEN_LABELS: &[&str] = &[
    "最小化",
    "最大化",
    "关闭窗口",
    "关闭应用",
    "退出程序",
    "退出应用",
    "退出登录",
    "停止服务",
    "停服",
    "结束服务",
    "退出",
];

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

fn render_confirm(dialog: &ConfirmDialog) -> Vec<String> {
    let ctx = egui::Context::default();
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
            ui.label("背景");
            let _ = overlays::web_confirm(ui.ctx(), dialog);
        });
        texts = collect_texts(&output);
        output.drop_without_applying_deltas();
    }
    texts
}

fn render_login(
    password: &mut String,
    login_in_flight: bool,
    auth_error: Option<&str>,
) -> Vec<String> {
    let ctx = egui::Context::default();
    let theme = Theme::dark();
    theme.apply(&ctx, 1.0);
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
            let _ = web::show_login_page(ui, &theme, password, login_in_flight, auth_error);
        });
        texts = collect_texts(&output);
        output.drop_without_applying_deltas();
    }
    texts
}

#[test]
fn web_topbar_model_has_no_window_exit_stop_actions() {
    // The Web top bar model is the single source of truth for the browser
    // top-bar items; it contains session/connection controls only.
    assert!(WEB_TOPBAR_MODEL.contains(&WebTopbarItem::Refresh));
    assert!(WEB_TOPBAR_MODEL.contains(&WebTopbarItem::Reconnect));
    assert!(WEB_TOPBAR_MODEL.contains(&WebTopbarItem::Logout));
    assert!(WEB_TOPBAR_MODEL.contains(&WebTopbarItem::Product));
    assert!(WEB_TOPBAR_MODEL.contains(&WebTopbarItem::Version));
    assert!(WEB_TOPBAR_MODEL.contains(&WebTopbarItem::ServiceStatus));
    assert!(WEB_TOPBAR_MODEL.contains(&WebTopbarItem::SseStatus));

    for item in WEB_TOPBAR_MODEL {
        let label = item.label();
        for forbidden in FORBIDDEN_LABELS {
            assert!(
                !label.contains(forbidden),
                "Web 顶栏模型不得包含窗口/退出/停服语义「{forbidden}」：{}",
                item.label()
            );
        }
        if let Some(anchor) = item.anchor() {
            assert!(
                matches!(
                    anchor,
                    "topbar.refresh" | "topbar.reconnect" | "topbar.logout"
                ),
                "Web 顶栏只有刷新/重连/登出锚点，实际：{anchor}"
            );
            assert!(anchor.starts_with("topbar."));
        }
    }

    // Action items are exactly the three session/connection controls.
    let actions: Vec<&'static str> = WEB_TOPBAR_MODEL
        .iter()
        .filter_map(|item| item.anchor())
        .collect();
    assert_eq!(
        actions,
        vec!["topbar.refresh", "topbar.reconnect", "topbar.logout"]
    );
}

#[test]
fn web_confirm_quit_actions_are_dropped() {
    for action in [ConfirmAction::Quit, ConfirmAction::QuitIgnoreSaveError] {
        assert!(
            !overlays::confirm_action_allowed(action),
            "{action:?} must be dropped by the browser shell"
        );
        let dialog = ConfirmDialog::new("确认退出", "确认退出吗？", action);
        let texts = render_confirm(&dialog);
        assert!(
            !texts.iter().any(|text| text.contains("确认退出")),
            "Web 壳不得渲染退出确认模态（{action:?}）：{texts:#?}"
        );
    }

    // Non-quit confirmations are still rendered by the shared helper.
    assert!(overlays::confirm_action_allowed(ConfirmAction::FreeMemory));
    assert!(overlays::confirm_action_allowed(
        ConfirmAction::SuppressQueueSelfRecoveryNotice
    ));
    assert!(overlays::confirm_action_allowed(ConfirmAction::None));
    let dialog = ConfirmDialog::new("清理内存", "清理图像缓存？", ConfirmAction::FreeMemory);
    let texts = render_confirm(&dialog);
    assert!(
        texts.iter().any(|text| text.contains("清理内存")),
        "非退出确认模态应正常渲染：{texts:#?}"
    );
}

#[test]
fn web_shell_nav_pages_match_app_pages() {
    // Desktop renders the full primary page set; Web hides the desktop-only
    // debug player page (and its deep link falls back).
    let pages = nav::sidebar_pages();
    assert_eq!(pages, Page::ALL.to_vec());
    let web_pages = nav::sidebar_pages_for(true);
    assert_eq!(
        web_pages,
        Page::ALL
            .iter()
            .copied()
            .filter(|page| *page != Page::Player)
            .collect::<Vec<_>>(),
        "Web 侧栏不得显示调试播放器"
    );
    assert!(web_pages.contains(&Page::About));
    assert!(!nav::page_available(Page::Player, true));
    assert!(nav::page_available(Page::Player, false));
    assert!(!Page::Player.available_on_web());
    assert!(Page::Queue.available_on_web());
    for page in Page::ALL {
        assert_eq!(nav::page_title(*page), page.title());
        assert!(
            pages.contains(page),
            "Web/原生共享导航必须包含页面 {}",
            page.id()
        );
    }
    // Sidebar labels keep the running-queue count only on the queue entry.
    assert_eq!(nav::nav_label(Page::Queue, 0), "编码队列");
    assert_eq!(nav::nav_label(Page::Queue, 2), "编码队列 (2)");
    assert_eq!(nav::nav_label(Page::About, 5), "关于");
}

#[test]
fn web_login_form_has_password_and_submit_only() {
    assert_eq!(
        WEB_LOGIN_MODEL,
        &[WebLoginControl::Password, WebLoginControl::Submit]
    );
    assert_eq!(WebLoginControl::Password.anchor(), "login.password");
    assert_eq!(WebLoginControl::Submit.anchor(), "login.submit");
    assert_eq!(WebLoginControl::Submit.label(), "登录");
    for control in WEB_LOGIN_MODEL {
        let label = control.label();
        for forbidden in FORBIDDEN_LABELS {
            assert!(
                !label.contains(forbidden),
                "登录页控件不得包含窗口/退出/停服语义「{forbidden}」：{label}"
            );
        }
        let anchor = control.anchor();
        assert!(
            anchor == "login.password" || anchor == "login.submit",
            "登录页只有密码与提交两个控件，实际：{anchor}"
        );
    }
}

#[test]
fn web_login_page_copy_stays_neutral_and_native() {
    // / 视觉一致：登录页只保留标题、密码标签/占位、登录按钮与服务端错误；
    // 不出现浏览器会话、开发参数或浏览器存储等 Web 专属说明，也不回显密码明文。
    let mut password = String::new();
    let texts = render_login(&mut password, false, None);
    let joined = texts.join("\n");
    assert!(
        texts.iter().any(|text| text == "登录"),
        "登录页应保留「登录」标题/按钮：{texts:#?}"
    );
    assert!(
        texts.iter().any(|text| text == "密码"),
        "登录页应保留「密码」标签：{texts:#?}"
    );
    assert!(
        texts.iter().any(|text| text == "请输入密码"),
        "密码输入框应使用中性占位文案「请输入密码」：{texts:#?}"
    );
    for forbidden in [
        "浏览器",
        "会话",
        "存储",
        "刷新页面",
        "服务密码",
        "--web-no-auth",
        "web-no-auth",
        "Web 端",
        "Web端",
        "Web 版",
        "仅桌面生效",
    ] {
        assert!(
            !joined.contains(forbidden),
            "登录页不得出现 Web 专属/开发说明「{forbidden}」：{texts:#?}"
        );
    }

    // 服务端错误照常显示，且登录页仍只渲染中性文案。
    let mut password = String::new();
    let texts = render_login(&mut password, false, Some("密码错误，请重试"));
    assert!(
        texts.iter().any(|text| text == "密码错误，请重试"),
        "登录页应保留服务端错误文案：{texts:#?}"
    );
    assert!(
        !texts.join("\n").contains("浏览器"),
        "带错误时也不得出现浏览器专属说明：{texts:#?}"
    );

    // 密码缓冲只作为输入值，不出现在渲染文本中（不得回显 secret）。
    let mut password = "login-secret-sentinel".to_owned();
    let texts = render_login(&mut password, false, None);
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("login-secret-sentinel")),
        "登录页不得回显密码明文：{texts:#?}"
    );
}

#[test]
fn about_shortcuts_on_web_do_not_include_exit() {
    let web = nav::about_shortcuts(true);
    let native = nav::about_shortcuts(false);
    assert!(!web.is_empty());
    assert_eq!(native, nav::ABOUT_SHORTCUTS_NATIVE);
    for (key, action) in web {
        for forbidden in [
            "退出",
            "关闭窗口",
            "关闭应用",
            "停止服务",
            "停服",
            "确认模态",
            "Alt+F4",
            "Quit",
        ] {
            assert!(
                !key.contains(forbidden) && !action.contains(forbidden),
                "Web 关于页快捷键不得包含桌面退出语义「{forbidden}」：{key} → {action}"
            );
        }
    }
    // Desktop semantics stay unchanged (native about page keeps its wording).
    assert!(
        native
            .iter()
            .any(|(_, action)| action.contains("关闭确认模态 / 弹窗"))
    );
    assert!(web.iter().any(|(key, _)| *key == "Esc"));
}
