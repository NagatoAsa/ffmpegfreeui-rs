//! 一级导航与壳框架（原生 `app.rs` 与浏览器 Web 壳共用）。
//!
//! 浏览器壳只能显示产品/版本、连接/SSE 状态与刷新/重连/登出（登录页只显示密码与
//! 提交）；窗口最小化/最大化/关闭、应用退出、停止服务等桌面动作不属于这里的模型。

use eframe::egui;

use crate::state::{AppState, NavEntry, Page};
use crate::theme::Theme;
use crate::widgets;

/// Web 顶栏条目（浏览器壳按此模型渲染，原生策略测试锁定无窗口/退出/停服动作）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebTopbarItem {
    /// 产品名。
    Product,
    /// 版本（WebUI 版本号）。
    Version,
    /// 服务连接/健康状态。
    ServiceStatus,
    /// SSE 连接状态。
    SseStatus,
    /// 刷新远端数据。
    Refresh,
    /// 重新连接 SSE。
    Reconnect,
    /// 结束当前浏览器会话（登出，不停止服务）。
    Logout,
}

impl WebTopbarItem {
    /// 全部顶栏条目（渲染顺序）。
    pub const ALL: &'static [WebTopbarItem] = &[
        WebTopbarItem::Product,
        WebTopbarItem::Version,
        WebTopbarItem::ServiceStatus,
        WebTopbarItem::SseStatus,
        WebTopbarItem::Refresh,
        WebTopbarItem::Reconnect,
        WebTopbarItem::Logout,
    ];

    /// 条目可见文案（状态类为前缀，Shell 追加动态值）。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            WebTopbarItem::Product => ffmpegfreeui_rs_core::PRODUCT_NAME,
            WebTopbarItem::Version => "WebUI",
            WebTopbarItem::ServiceStatus => "服务",
            WebTopbarItem::SseStatus => "SSE",
            WebTopbarItem::Refresh => "刷新",
            WebTopbarItem::Reconnect => "重连",
            WebTopbarItem::Logout => "登出",
        }
    }

    /// 可点击条目的 e2e 锚点名（`topbar.*`）；状态类条目没有锚点。
    #[must_use]
    pub fn anchor(self) -> Option<&'static str> {
        match self {
            WebTopbarItem::Refresh => Some("topbar.refresh"),
            WebTopbarItem::Reconnect => Some("topbar.reconnect"),
            WebTopbarItem::Logout => Some("topbar.logout"),
            WebTopbarItem::Product
            | WebTopbarItem::Version
            | WebTopbarItem::ServiceStatus
            | WebTopbarItem::SseStatus => None,
        }
    }
}

/// Web 顶栏模型（唯一渲染顺序/文案来源；不允许窗口/退出/停服动作）。
pub const WEB_TOPBAR_MODEL: &[WebTopbarItem] = WebTopbarItem::ALL;

/// 登录页控件（未登录时只显示密码输入与提交；没有窗口/退出/停服控件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebLoginControl {
    /// 密码输入框（服务密码；`--web-no-auth` 可留空提交）。
    Password,
    /// 登录提交按钮。
    Submit,
}

impl WebLoginControl {
    /// 全部登录页控件（渲染顺序）。
    pub const ALL: &'static [WebLoginControl] =
        &[WebLoginControl::Password, WebLoginControl::Submit];

    /// 控件可见文案。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            WebLoginControl::Password => "密码",
            WebLoginControl::Submit => "登录",
        }
    }

    /// e2e 锚点名（`login.*`）。
    #[must_use]
    pub fn anchor(self) -> &'static str {
        match self {
            WebLoginControl::Password => "login.password",
            WebLoginControl::Submit => "login.submit",
        }
    }
}

/// 登录页模型（仅密码与提交；生产壳据此渲染）。
pub const WEB_LOGIN_MODEL: &[WebLoginControl] = WebLoginControl::ALL;

/// 共享侧栏使用的 egui 稳定 ID（原生保持历史 ID；Web 壳独立）。
#[derive(Debug, Clone, Copy)]
pub struct SidebarIds {
    /// 侧栏 `Panel::left` id。
    pub panel: &'static str,
    /// 导航滚动区 id salt。
    pub scroll: &'static str,
    /// 浏览器 Web 壳侧栏（不显示桌面专属的调试播放器）。
    pub is_web: bool,
}

/// 原生桌面侧栏 ID（与抽取前完全一致）。
pub const NATIVE_SIDEBAR_IDS: SidebarIds = SidebarIds {
    panel: "ffmpegfreeui-rs-sidebar",
    scroll: "ffmpegfreeui-rs-main-nav",
    is_web: false,
};

/// 浏览器 Web 壳侧栏 ID。
pub const WEB_SIDEBAR_IDS: SidebarIds = SidebarIds {
    panel: "ffmpegfreeui-rs-web-sidebar",
    scroll: "ffmpegfreeui-rs-web-main-nav",
    is_web: true,
};

/// 共享一级导航包含的页面（`NAV` 顺序；与桌面主页面集合一致）。
#[must_use]
pub fn sidebar_pages() -> Vec<Page> {
    crate::state::NAV
        .iter()
        .filter_map(|entry| match entry {
            NavEntry::Page(page) => Some(*page),
            NavEntry::Section(_) | NavEntry::Separator => None,
        })
        .collect()
}

/// 页面是否出现在给定壳的一级侧栏/导航中（Web 不显示调试播放器）。
#[must_use]
pub fn page_available(page: Page, is_web: bool) -> bool {
    !is_web || page.available_on_web()
}

/// 给定壳的一级侧栏页面集合（`is_web = true` 时排除调试播放器）。
#[must_use]
pub fn sidebar_pages_for(is_web: bool) -> Vec<Page> {
    sidebar_pages()
        .into_iter()
        .filter(|page| page_available(*page, is_web))
        .collect()
}

/// 页面中文标题（浏览器壳用于文档标题等）。
#[must_use]
pub fn page_title(page: Page) -> &'static str {
    page.title()
}

/// 一级导航显示文本：编码队列有进行中任务（运行/暂停/断开）时显示 `编码队列 (N)`。
///
/// 3FUI `FormMain_v6.vb:142-145`：`编码队列` 选项卡文本按 `获取进行中任务数量` 追加计数。
#[must_use]
pub fn nav_label(page: Page, running_or_paused: usize) -> String {
    if page == Page::Queue && running_or_paused > 0 {
        format!("编码队列 ({running_or_paused})")
    } else {
        page.title().to_owned()
    }
}

/// 一级侧栏边框（深色实色 token；浅色保留半透明背景 token）。
pub fn sidebar_frame(theme: &Theme) -> egui::Frame {
    let fill = if theme.is_light() {
        theme.translucent_panel()
    } else {
        theme.bg_nav_primary
    };
    egui::Frame::NONE
        .fill(fill)
        .inner_margin(egui::Margin::same(10))
}

/// 页面画布壳体（深色实色 `bg`；浅色保留半透明画布 token）。`padding` 为页面内容总边距。
pub fn content_frame(theme: &Theme, padding: f32) -> egui::Frame {
    let margin = if padding <= 0.0 {
        egui::Margin::ZERO
    } else {
        egui::Margin::same(padding as i8)
    };
    let fill = if theme.is_light() {
        theme.bg_translucent
    } else {
        theme.bg
    };
    egui::Frame::NONE.fill(fill).inner_margin(margin)
}

/// 页面内容区总内边距。
///
/// - 起始页 15；
/// - 队列 0：工具条/表格自带内边距；
/// - 参数面板 / 集成工具 / 软件设置 0：导航贴窗口左缘，内容区由页面内部提供 20px 内边距；
/// - 其余 20。
#[must_use]
pub fn page_content_padding(page: Page) -> f32 {
    match page {
        Page::Start => 15.0,
        Page::Queue | Page::ParameterPanel | Page::Tools | Page::Settings => 0.0,
        _ => 20.0,
    }
}

/// 左侧一级导航：搜索框 + 分组 + 分隔线 + 页面项 + 选中条。
///
/// `running_or_paused` 为进行中任务数量（只追加到编码队列项）；原生与浏览器壳共用
/// 同一布局/文案，egui ID 由 `ids` 区分。
pub fn sidebar(ui: &mut egui::Ui, state: &mut AppState, running_or_paused: usize, ids: SidebarIds) {
    let theme = state.theme;
    let filter = state.nav_filter.clone();
    egui::Panel::left(ids.panel)
        .exact_size(theme.sidebar_width)
        .resizable(false)
        .show_separator_line(false)
        .frame(sidebar_frame(&theme))
        .show(ui, |ui| {
            // 3FUI：搜索框 180×30 @ (10,10)，然后 10px 间距后首项 y=50。
            ui.spacing_mut().item_spacing.y = 0.0;
            widgets::search_field(
                ui,
                "nav-search",
                &mut state.nav_filter,
                "搜索选项卡标题",
                180.0,
            );
            ui.add_space(10.0);
            let nav_scroll = egui::ScrollArea::vertical()
                .id_salt(ids.scroll)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for entry in crate::state::NAV {
                        match *entry {
                            NavEntry::Section(text) => widgets::nav_section(ui, text),
                            NavEntry::Separator => widgets::nav_separator(ui),
                            NavEntry::Page(page) => {
                                if !page_available(page, ids.is_web) {
                                    continue;
                                }
                                if crate::state::nav_filter_matches(&filter, page.title()) {
                                    let title = nav_label(page, running_or_paused);
                                    let response =
                                        widgets::nav_item(ui, &title, page == state.page);
                                    #[cfg(feature = "e2e")]
                                    crate::e2e::record_control(
                                        &format!("nav.{}", page.id()),
                                        response.rect,
                                    );
                                    if response.clicked() {
                                        state.navigate(page);
                                    }
                                }
                            }
                        }
                    }
                });
            crate::wheel::record_scroll_target(
                ui,
                &nav_scroll,
                crate::wheel::TargetKind::Rows,
                theme.item_height,
            );
        });
}

/// 原生关于页快捷键（桌面文案保持不变）。
pub const ABOUT_SHORTCUTS_NATIVE: &[(&str, &str)] = &[
    ("Enter", "队列页：开始选中任务"),
    ("Delete", "队列页/准备文件页：移除选中项"),
    ("Space", "队列页：暂停 / 恢复选中任务"),
    ("Ctrl+C", "复制命令行 / 选中的参数总览文本"),
    ("Esc", "关闭确认模态 / 弹窗"),
];

/// 浏览器关于页快捷键：不含桌面退出/退出确认语义。
pub const ABOUT_SHORTCUTS_WEB: &[(&str, &str)] = &[
    ("Enter", "队列页：开始选中任务"),
    ("Delete", "队列页/准备文件页：移除选中项"),
    ("Space", "队列页：暂停 / 恢复选中任务"),
    ("Ctrl+C", "复制命令行 / 选中的参数总览文本"),
    ("Esc", "关闭弹窗 / 对话框"),
];

/// 关于页快捷键列表（`is_web = true` 时去掉桌面退出语义）。
#[must_use]
pub fn about_shortcuts(is_web: bool) -> &'static [(&'static str, &'static str)] {
    if is_web {
        ABOUT_SHORTCUTS_WEB
    } else {
        ABOUT_SHORTCUTS_NATIVE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_frames_use_solid_dark_tokens_and_keep_light_background_bleed() {
        let dark = crate::theme::Theme::dark();
        assert_eq!(
            sidebar_frame(&dark).fill,
            egui::Color32::from_rgb(0x30, 0x30, 0x30)
        );
        assert_eq!(
            dark.bg_nav_secondary,
            egui::Color32::from_rgb(0x24, 0x24, 0x24)
        );
        assert_eq!(
            content_frame(&dark, 0.0).fill,
            egui::Color32::from_rgb(0x18, 0x18, 0x18)
        );
        assert_eq!(sidebar_frame(&dark).fill.a(), 255, "深色一级栏必须实色");
        assert_eq!(dark.bg_nav_secondary.a(), 255, "深色二级栏必须实色");
        assert_eq!(content_frame(&dark, 20.0).fill.a(), 255, "深色画布必须实色");
        assert_eq!(
            content_frame(&dark, 20.0).inner_margin,
            egui::Margin::same(20)
        );
        assert_eq!(content_frame(&dark, 0.0).inner_margin, egui::Margin::ZERO);

        // 浅色背景图是既有功能：保留显式半透明面板/画布 token 透出，不套用深色实色。
        let light = crate::theme::Theme::light();
        assert_eq!(sidebar_frame(&light).fill, light.translucent_panel());
        assert_eq!(content_frame(&light, 20.0).fill, light.bg_translucent);
        assert!(sidebar_frame(&light).fill.a() < 255);
        assert!(content_frame(&light, 20.0).fill.a() < 255);
        assert_eq!(light.bg_nav_secondary.a(), 255);
    }

    #[test]
    fn nav_label_appends_running_queue_count() {
        // 3FUI `FormMain_v6.vb:142-145` 给「编码队列」选项卡追加进行中任务数量；
        // Agent 智能体在本移植不存在，因此不显示该计数。
        assert_eq!(nav_label(Page::Queue, 0), "编码队列");
        assert_eq!(nav_label(Page::Queue, 3), "编码队列 (3)");
        assert_eq!(nav_label(Page::Start, 3), "起始页面");
        // 其它页面标题不追加计数。
        for page in [Page::Prepare, Page::ParameterPanel, Page::Settings] {
            assert_eq!(nav_label(page, 9), page.title());
        }
    }

    #[test]
    fn page_content_padding_matches_u4_skeleton() {
        // 起始页 15；队列 0；带二级导航的页面 0（导航贴窗口左缘，内容区在页面内部加 20）；
        // 其余页面 20。
        assert_eq!(page_content_padding(Page::Start), 15.0);
        assert_eq!(page_content_padding(Page::Queue), 0.0);
        for page in [Page::ParameterPanel, Page::Tools, Page::Settings] {
            assert_eq!(page_content_padding(page), 0.0, "{page:?}");
        }
        for page in [
            Page::Prepare,
            Page::Probe,
            Page::Player,
            Page::Monitor,
            Page::About,
        ] {
            assert_eq!(page_content_padding(page), 20.0, "{page:?}");
        }
    }
}
