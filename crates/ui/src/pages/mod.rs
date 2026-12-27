//! 页面实现：主页面、设置子页、参数面板子页与集成工具子页。
//!
//! 本模块提供页面路由 [`render_page`]、二级导航 [`sub_nav`] 与调试用控件演示页
//! [`render_widgets_demo`]；各页面内容由对应子模块实现。

pub mod about;
pub mod monitor;
#[cfg(not(target_arch = "wasm32"))]
pub mod player;
#[cfg(target_arch = "wasm32")]
pub mod player_web;
pub mod prepare;
pub mod preset_panel;
pub mod probe_page;
pub mod queue;
pub mod queue_log;
pub mod queue_view_params;
pub mod settings;
pub mod settings_ffmpeg_versions;
pub mod settings_queue_recovery;
pub mod start;
pub mod tools;

use std::sync::mpsc::Sender;

use eframe::egui;

/// 播放器页（原生 `player` / Web `player_web`）共享的布局与视觉 token。
///
/// 两页结构一致（顶部 42 高工具行：两个 80×32 按钮 + 32 高进度条/信息条；下方黑底
/// 视口），共享一份常量与文案避免复制；平台差异（进度条 vs 只读信息条等）保留在各自
/// 页面内。
pub(crate) mod player_shared {
    use eframe::egui;

    /// 工具行按钮宽 80（3FUI `MB_打开`/`MB_关闭` Size 80×32）。
    pub(crate) const TOOLBAR_BUTTON_WIDTH: f32 = 80.0;
    /// 工具行按钮/条间距 10（3FUI `JustEmptyControl` Width 10）。
    pub(crate) const TOOLBAR_BUTTON_GAP: f32 = 10.0;
    /// 工具行底部留白 10（3FUI `Panel2.Padding = (0,0,0,10)`；行高合计 42）。
    pub(crate) const TOOLBAR_BOTTOM_PAD: f32 = 10.0;
    /// 进度条/信息条高度 32（与工具行按钮同高，3FUI `ExcellentProgressBar1` Height 32）。
    pub(crate) const BAR_HEIGHT: f32 = 32.0;
    /// 视频区黑底（播放画面周边统一黑底，不随深浅主题变化）。
    pub(crate) const VIDEO_BG: egui::Color32 = egui::Color32::BLACK;
    /// 空状态标题颜色（黑底上的浅灰，深浅主题都清晰）。
    pub(crate) const EMPTY_TITLE_COLOR: egui::Color32 = egui::Color32::from_rgb(232, 232, 232);
    /// 空状态提示颜色。
    pub(crate) const EMPTY_HINT_COLOR: egui::Color32 = egui::Color32::from_rgb(154, 154, 154);
    /// 未打开视频空态标题。
    pub(crate) const EMPTY_TITLE: &str = "未打开视频";
    /// 未打开视频空态提示（原生与 Web 共用；Web 不实现拖放，空态文案仍沿用原生）。
    pub(crate) const EMPTY_HINT: &str = "点击「打开」选择媒体文件，或把文件拖到这里";
    /// 已开始播放但首帧未到时的提示。
    pub(crate) const LOADING_TITLE: &str = "正在加载画面…";
    /// 首帧未到时的说明。
    pub(crate) const LOADING_HINT: &str = "首帧解码完成后会显示在这里";
    /// 工具行「打开」按钮文案。
    pub(crate) const OPEN_BUTTON_TEXT: &str = "打开";
    /// 工具行「关闭」按钮文案。
    pub(crate) const CLOSE_BUTTON_TEXT: &str = "关闭";
    /// 播放结束通知文案。
    pub(crate) const PLAY_ENDED_TEXT: &str = "播放结束";
    /// 播放失败的统一中文通知（原生与 Web 共用；`name` 为媒体名，`message` 为原因）。
    pub(crate) fn play_error_message(name: &str, message: &str) -> String {
        format!("无法播放 {name}：{message}")
    }
}

use crate::events::{ConfirmDialog, UiCommand};
use crate::state::{AppState, NavEntry, Page};
use crate::widgets;

/// 页面内容区 padding（起始 15、队列 0、性能监控 10、其余 20）。
#[must_use]
pub fn content_padding(page: Page) -> f32 {
    match page {
        Page::Start => 15.0,
        Page::Queue => 0.0,
        Page::Monitor => 10.0,
        _ => 20.0,
    }
}

/// 主页面路由：按 [`Page`] 分发到各页面模块。
pub fn render_page(
    page: Page,
    state: &mut AppState,
    ui: &mut egui::Ui,
    cmd_tx: &Sender<UiCommand>,
) {
    match page {
        Page::Start => start::render(state, ui, cmd_tx),
        Page::Queue => queue::render(state, ui, cmd_tx),
        Page::Prepare => prepare::render(state, ui, cmd_tx),
        Page::ParameterPanel => preset_panel::show(state, ui, cmd_tx),
        #[cfg(not(target_arch = "wasm32"))]
        Page::Probe => probe_page::render(state, ui, cmd_tx),
        #[cfg(target_arch = "wasm32")]
        Page::Probe => probe_page::render(state, ui, cmd_tx),
        #[cfg(not(target_arch = "wasm32"))]
        Page::Player => player::render(state, ui, cmd_tx),
        #[cfg(target_arch = "wasm32")]
        Page::Player => player_web::render(state, ui, cmd_tx),
        Page::Monitor => monitor::render(state, ui, cmd_tx),
        Page::Tools => tools::show(state, ui, cmd_tx),
        Page::Settings => settings::show(state, ui, cmd_tx),
        Page::About => about::render(state, ui, cmd_tx),
        Page::WidgetsDemo => render_widgets_demo(state, ui),
    }
}

/// 二级导航（参数面板 210 / 设置 200 / 集成工具 210 共用）。
///
/// 返回被点击的子页；分组说明与分隔线始终显示，页面项按搜索过滤。
pub fn sub_nav<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    entries: &[NavEntry<T>],
    current: T,
    filter: &str,
    title_of: impl Fn(T) -> &'static str,
) -> Option<T> {
    let mut clicked = None;
    let scroll_output = egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 3FUI ModernTabListControl 项间距 0（覆盖全局 item_spacing.y=6），
            // 参数/设置/工具二级导航节距回到 32。
            ui.spacing_mut().item_spacing.y = 0.0;
            for entry in entries {
                match *entry {
                    NavEntry::Section(text) => widgets::nav_section(ui, text),
                    NavEntry::Separator => widgets::nav_separator(ui),
                    NavEntry::Page(page) => {
                        let title = title_of(page);
                        if state_filter_matches(filter, title) {
                            let response = widgets::nav_item(ui, title, page == current);
                            #[cfg(feature = "e2e")]
                            crate::e2e::record_control(&format!("subnav.{title}"), response.rect);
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

/// 二级导航过滤（对说明项/分隔线不生效）。
#[must_use]
pub fn state_filter_matches(filter: &str, title: &str) -> bool {
    crate::state::nav_filter_matches(filter, title)
}

/// 二级导航左侧面板的通用样式（半透明背景 + 上下留白 10px）。
pub fn sub_nav_panel(
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    width: f32,
    theme: &crate::theme::Theme,
) -> egui::Panel {
    egui::Panel::left(id_salt)
        .exact_size(width)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            egui::Frame::NONE
                .fill(theme.bg_nav_secondary)
                .inner_margin(egui::Margin::symmetric(8, 10)),
        )
}

// ---------------------------------------------------------------------------
// 控件演示页（调试/验收页）
// ---------------------------------------------------------------------------

/// 演示表格数据：任务名称 / 状态 / 进度 / 效率。
const DEMO_ROWS: &[(&str, &str, &str, &str)] = &[
    ("样例任务 01 —— 动画电影片段.mkv", "运行中", "42.0%", "1.8x"),
    ("样例任务 02 —— 纪录片素材.mkv", "已完成", "100.0%", "—"),
    (
        "示例 带很长的中文任务名称用于测试表格单元格截断与省略显示.mp4",
        "未处理",
        "0.0%",
        "—",
    ),
    ("记录 04 —— 家庭录像.mkv", "错误", "13.4%", "0.4x"),
    ("记录 05 —— 会议录制.mkv", "已暂停", "67.2%", "1.1x"),
];

/// 控件演示页：表单控件、表格、通知、模态、列表与中文换行/截断的调试/验收示例。
pub fn render_widgets_demo(state: &mut AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    let mut pending_notice: Option<(crate::events::NotificationLevel, String)> = None;

    widgets::page_scroll(ui, "widgets-demo", |ui| {
        widgets::page_header(
            ui,
            "控件演示",
            "通用表单控件、数据表格、通知/确认模态、可编辑列表与中文换行截断示例。\
             正式页面复用这些控件，本页用于外观与交互验收。",
        );

        // ---- 表单控件 ----
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "表单控件");
            widgets::labeled_row(
                ui,
                widgets::RowLabel::new("文本输入")
                    .param("--text")
                    .tooltip("单行文本输入框，带水印与圆角"),
                |ui| {
                    widgets::text_field(ui, "demo-text", &mut state.demo.text, "请输入文本", 260.0);
                },
            );
            widgets::labeled_row(
                ui,
                widgets::RowLabel::new("下拉选择")
                    .tooltip("下拉框：选中值显示在框内，空值显示「（空）」"),
                |ui| {
                    let items = ["libsvtav1", "libx264", "libx265", "h264_nvenc", ""];
                    widgets::combo_field(
                        ui,
                        "demo-combo",
                        &mut state.demo.combo,
                        &items,
                        220.0,
                        Some("选择本机可用的视频编码器"),
                    );
                },
            );
            widgets::labeled_row(ui, "复选框", |ui| {
                widgets::checkbox_field(ui, "启用快速预设", &mut state.demo.checkbox);
            });
            widgets::labeled_row(ui, "开关", |ui| {
                widgets::switch_field(ui, "demo-switch", &mut state.demo.switch, "保留元数据");
            });
            widgets::labeled_row(
                ui,
                widgets::RowLabel::new("滑块").tooltip("数值滑块（当前以 CRF 为例）"),
                |ui| {
                    widgets::slider_field(
                        ui,
                        "demo-slider",
                        &mut state.demo.slider,
                        0.0..=51.0,
                        "CRF",
                    );
                },
            );
            widgets::labeled_row(ui, "多行文本", |ui| {
                widgets::multiline_field(
                    ui,
                    "demo-multiline",
                    &mut state.demo.multiline,
                    3,
                    520.0,
                    "输入多行内容",
                );
            });
        });
        ui.add_space(10.0);

        // ---- 数据表格 ----
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "数据表格（egui_extras::TableBuilder）");
            ui.label(
                egui::RichText::new(
                    "表头 40px、透明底、2px 底部分隔线；选中行白 80/255；双击行可触发回调。",
                )
                .size(theme.font_small)
                .color(theme.text_secondary),
            );
            ui.add_space(6.0);
            let columns = [
                widgets::TableColumn::remainder("任务名称"),
                widgets::TableColumn::fixed("状态", 90.0),
                widgets::TableColumn::fixed("进度", 90.0),
                widgets::TableColumn::fixed("效率", 80.0),
            ];
            let mut selected = state.demo.table_selected;
            let outcome = widgets::dyn_table(
                ui,
                "demo-table",
                &columns,
                DEMO_ROWS.len(),
                theme.table_row_height,
                selected,
                |index, row| {
                    let (name, status_text, progress, speed) = DEMO_ROWS[index];
                    row.col(|ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(name).size(theme.font_body))
                                .truncate(),
                        );
                    });
                    row.col(|ui| {
                        let color = demo_status_color(&theme, status_text);
                        ui.label(
                            egui::RichText::new(status_text)
                                .size(theme.font_body)
                                .color(color),
                        );
                    });
                    row.col(|ui| {
                        ui.label(
                            egui::RichText::new(progress)
                                .size(theme.font_body)
                                .color(theme.text),
                        );
                    });
                    row.col(|ui| {
                        ui.label(
                            egui::RichText::new(speed)
                                .size(theme.font_body)
                                .color(theme.text_secondary),
                        );
                    });
                },
            );
            if outcome.background_clicked {
                selected = None;
            }
            if let Some(index) = outcome
                .clicked
                .or(outcome.double_clicked)
                .or(outcome.keyboard_move)
            {
                selected = Some(index);
            }
            state.demo.table_selected = selected;
            if let Some(index) = outcome.double_clicked.or(outcome.activated) {
                pending_notice = Some((
                    crate::events::NotificationLevel::Info,
                    format!("双击了表格行：{}", DEMO_ROWS[index].0),
                ));
            }
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(format!(
                    "当前选中行：{}",
                    selected.map(|index| DEMO_ROWS[index].0).unwrap_or("（无）")
                ))
                .size(theme.font_small)
                .color(theme.text_secondary),
            );
        });
        ui.add_space(10.0);

        // ---- 通知 / 确认模态 ----
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "通知 / 浮动提示 / 确认模态");
            ui.horizontal_wrapped(|ui| {
                if widgets::secondary_button(ui, "信息通知").clicked() {
                    pending_notice = Some((
                        crate::events::NotificationLevel::Info,
                        "这是一条信息通知（右上角标题栏下方浮动提示，2 秒后自动消失）。".to_owned(),
                    ));
                }
                if widgets::secondary_button(ui, "成功通知").clicked() {
                    pending_notice = Some((
                        crate::events::NotificationLevel::Success,
                        "编码任务已完成：输出文件已写入目标目录。".to_owned(),
                    ));
                }
                if widgets::danger_button(ui, "错误通知").clicked() {
                    pending_notice = Some((
                        crate::events::NotificationLevel::Error,
                        "错误：未找到 ffmpeg，请在「设置 → FFmpeg 版本管理」中为相关功能指定路径。"
                            .to_owned(),
                    ));
                }
                if widgets::primary_button(ui, "打开确认模态").clicked() {
                    state.demo.modal_demo = true;
                }
            });
        });
        ui.add_space(10.0);

        // ---- 可编辑列表 + 中文截断 ----
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "可编辑列表 / 中文截断");
            ui.horizontal(|ui| {
                if widgets::secondary_button(ui, "添加一项").clicked() {
                    state
                        .demo
                        .list
                        .push(format!("自定义参数 {}", state.demo.list.len() + 1));
                }
                ui.label(
                    egui::RichText::new("↑ / ↓ 调整顺序，× 删除；选中行白 80/255。")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
            });
            ui.add_space(4.0);
            let mut selected = state.demo.list_selected;
            let outcome =
                widgets::editable_list(ui, "demo-list", &mut state.demo.list, &mut selected, 160.0);
            state.demo.list_selected = selected;
            handle_list_action(
                &mut state.demo.list,
                &mut state.demo.list_selected,
                outcome.action,
            );
            ui.add_space(8.0);
            let long_text = "这是一段很长的中文说明文字，用于验证自动截断（省略号）与 CJK 断行，\
不会溢出容器也不会显示为方块。";
            let ellipsized = widgets::ellipsize(ui, long_text, 320.0, None);
            ui.label(
                egui::RichText::new(format!("截断演示（320px）：{ellipsized}"))
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            ui.add_space(4.0);
            widgets::wrapped_label(ui, long_text, theme.text, theme.font_body);
        });
        ui.add_space(10.0);

        // ---- 状态色 ----
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "语义色 / 状态标记");
            ui.horizontal_wrapped(|ui| {
                widgets::chip(ui, "未处理", theme.text_secondary);
                widgets::chip(ui, "处理中", theme.running);
                widgets::chip(ui, "已暂停", theme.paused);
                widgets::chip(ui, "已完成", theme.completed);
                widgets::chip(ui, "错误", theme.error);
                widgets::chip(ui, "强调", theme.accent);
            });
        });
    });

    if let Some((level, text)) = pending_notice {
        state.notify(level, text);
    }

    // 确认模态（演示）。
    if state.demo.modal_demo {
        let dialog = ConfirmDialog {
            title: "清理内存".to_owned(),
            message: "将释放 egui 纹理缓存与字体布局缓存，界面会短暂重新布局。确定继续吗？"
                .to_owned(),
            confirm_text: "清理".to_owned(),
            cancel_text: "取消".to_owned(),
            danger: false,
            action: crate::events::ConfirmAction::FreeMemory,
        };
        if let Some(confirmed) = widgets::show_confirm_modal(ui.ctx(), &dialog) {
            state.demo.modal_demo = false;
            if confirmed {
                state.info("已清理界面缓存（演示）。");
            }
        }
    }
}

fn demo_status_color(theme: &crate::theme::Theme, status: &str) -> egui::Color32 {
    match status {
        "运行中" => theme.running,
        "已完成" => theme.completed,
        "已暂停" => theme.paused,
        "错误" => theme.error,
        _ => theme.text_secondary,
    }
}

fn handle_list_action(
    list: &mut Vec<String>,
    selected: &mut Option<usize>,
    action: Option<widgets::ListAction>,
) {
    match action {
        Some(widgets::ListAction::MoveUp(index)) if index > 0 => {
            list.swap(index, index - 1);
            *selected = Some(index - 1);
        }
        Some(widgets::ListAction::MoveDown(index)) if index + 1 < list.len() => {
            list.swap(index, index + 1);
            *selected = Some(index + 1);
        }
        Some(widgets::ListAction::Remove(index)) if index < list.len() => {
            list.remove(index);
            *selected = if list.is_empty() {
                None
            } else {
                Some(index.min(list.len() - 1))
            };
        }
        Some(widgets::ListAction::Select(index)) => *selected = Some(index),
        _ => {}
    }
}

#[cfg(test)]
mod light_render_tests {
    use super::*;
    use crate::state::{Page, ParamPage, SettingsPage, ToolsPage};
    use crate::theme::Theme;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    /// 收集本帧文本（验证浅色渲染确实产出了控件）。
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
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    fn render_light_page(tag: &str, setup: impl FnOnce(&mut AppState)) -> Vec<String> {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-u5-light-{}-{tag}",
            std::process::id()
        ));
        // 修复 H：使用真实的 Light Settings（而非默认 Dark Settings + state.theme 混合）
        // 页面读取的 `state.settings.ui.theme` 与渲染主题必须一致。
        let mut settings = Settings::default();
        settings.ui.theme = ffmpegfreeui_rs_core::settings::ThemeMode::Light;
        let mut state = AppState::new(DataPaths::from_root(root), settings);
        setup(&mut state);
        let theme = Theme::for_mode(state.settings.ui.theme);
        state.theme = theme;
        assert!(state.settings.ui.theme == ffmpegfreeui_rs_core::settings::ThemeMode::Light);
        assert!(theme.is_light());
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440.0, 1600.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_page(state.page, &mut state, ui, &cmd_tx);
                });
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        assert!(
            crate::theme::current(&ctx).is_light(),
            "{tag}: 渲染后当前主题应为浅色"
        );
        assert!(!texts.is_empty(), "{tag}: 浅色页面应渲染出文本");
        texts
    }

    #[test]
    fn light_start_page_renders_headless() {
        let texts = render_light_page("start", |state| state.page = Page::Start);
        // 起始页三栏：文档与资源 / 版本与数据 / 最近更新。
        assert!(texts.iter().any(|text| text.contains("文档与资源")));
        assert!(texts.iter().any(|text| text.contains("最近更新")));
        assert!(texts.iter().any(|text| text.contains("版本与数据")));
        assert!(texts.iter().any(|text| text.contains("FFmpeg 版本管理")));
        assert!(!texts.iter().any(|text| text.contains("ffmpeg 已就绪")));
    }

    #[test]
    fn start_and_about_pages_hide_global_ffmpeg_status() {
        use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths, FfmpegVersion};
        // 即使全局能力探测有结果（就绪/单一版本/路径/错误），起始页与关于页也不得展示。
        for (tag, page) in [("start", Page::Start), ("about", Page::About)] {
            let texts = render_light_page(tag, |state| {
                state.page = page;
                state.capabilities = Some(FfmpegCapabilities {
                    version: FfmpegVersion::new(9, 9, 9),
                    raw_version: "ffmpeg version 9.9.9".to_owned(),
                    encoders: Default::default(),
                    filters: Default::default(),
                    hwaccels: Default::default(),
                    formats: Default::default(),
                    probed_at: 1,
                    executable: std::path::PathBuf::from("/global/ffmpeg"),
                });
                state.ffmpeg_paths = Some(FfmpegPaths {
                    ffmpeg: std::path::PathBuf::from("/global/ffmpeg"),
                    ffprobe: std::path::PathBuf::from("/global/ffprobe"),
                    ffplay: None,
                });
                state.capabilities_error = Some("全局探测错误".to_owned());
                state.capabilities_probing = true;
            });
            for forbidden in [
                "ffmpeg 已就绪",
                "ffmpeg 未就绪",
                "ffmpeg 状态",
                "ffmpeg 路径",
                "重新探测 ffmpeg",
                "正在探测 ffmpeg",
                "9.9.9",
                "/global/ffmpeg",
                "全局探测错误",
            ] {
                assert!(
                    !texts.iter().any(|text| text.contains(forbidden)),
                    "{tag} 页不应出现全局 ffmpeg 状态/单一版本/路径「{forbidden}」：{texts:#?}"
                );
            }
            assert!(
                texts.iter().any(|text| text.contains("FFmpeg 版本管理")),
                "{tag} 页应指向「FFmpeg 版本管理」：{texts:#?}"
            );
        }
    }

    #[test]
    fn light_queue_page_renders_headless() {
        let texts = render_light_page("queue", |state| state.page = Page::Queue);
        assert!(texts.iter().any(|text| text.contains("任务名称")));
    }

    #[test]
    fn light_settings_interface_page_renders_headless() {
        let texts = render_light_page("settings", |state| {
            state.page = Page::Settings;
            state.settings_page = SettingsPage::Interface;
        });
        assert!(texts.iter().any(|text| text.contains("主题模式")));
        assert!(texts.iter().any(|text| text.contains("浅色模式")));
    }

    #[test]
    fn light_param_quality_page_renders_headless() {
        let texts = render_light_page("param-quality", |state| {
            state.page = Page::ParameterPanel;
            state.param_page = ParamPage::Quality;
        });
        assert!(!texts.is_empty());
    }

    #[test]
    fn light_tools_quality_page_renders_headless() {
        let texts = render_light_page("tools-quality", |state| {
            state.page = Page::Tools;
            state.tools_page = ToolsPage::Quality;
        });
        assert!(!texts.is_empty());
    }

    #[test]
    fn old_functional_settings_path_copy_removed() {
        // v0.11.0：旧功能设定路径文案全部迁移到「设置 → FFmpeg 版本管理」/功能分配。
        let old_copy = [
            ["设置 → ", "功能设定"].concat(),
            ["设置→", "功能设定"].concat(),
            ["软件设置 → ", "功能设定"].concat(),
            ["软件设置→", "功能设定"].concat(),
        ];
        for (name, source) in [
            ("start.rs", include_str!("start.rs")),
            (
                "preset_panel/video_encoder.rs",
                include_str!("preset_panel/video_encoder.rs"),
            ),
            (
                "preset_panel/filters_dialogs/crop.rs",
                include_str!("preset_panel/filters_dialogs/crop.rs"),
            ),
            (
                "preset_panel/filters_dialogs/mod.rs",
                include_str!("preset_panel/filters_dialogs/mod.rs"),
            ),
            ("queue.rs", include_str!("queue.rs")),
            ("settings.rs", include_str!("settings.rs")),
            ("mod.rs", include_str!("mod.rs")),
        ] {
            for needle in &old_copy {
                assert!(
                    !source.contains(needle.as_str()),
                    "{name} 仍包含旧功能设定路径文案：{needle}"
                );
            }
        }
        // 新文案指向 FFmpeg 版本管理/功能分配。
        assert!(include_str!("queue.rs").contains("FFmpeg 版本管理"));
        assert!(include_str!("preset_panel/video_encoder.rs").contains("FFmpeg 版本管理"));
        assert!(include_str!("preset_panel/filters_dialogs/crop.rs").contains("FFmpeg 版本管理"));
    }
    #[test]
    fn player_shared_copy_matches_native_player() {
        use super::player_shared;
        // 原生与 Web 播放器共用同一份按钮/空态/加载/结束/错误文案，禁止页面另造文案。
        assert_eq!(player_shared::OPEN_BUTTON_TEXT, "打开");
        assert_eq!(player_shared::CLOSE_BUTTON_TEXT, "关闭");
        assert_eq!(player_shared::EMPTY_TITLE, "未打开视频");
        assert_eq!(
            player_shared::EMPTY_HINT,
            "点击「打开」选择媒体文件，或把文件拖到这里"
        );
        assert_eq!(player_shared::LOADING_TITLE, "正在加载画面…");
        assert_eq!(player_shared::LOADING_HINT, "首帧解码完成后会显示在这里");
        assert_eq!(player_shared::PLAY_ENDED_TEXT, "播放结束");
        assert_eq!(
            player_shared::play_error_message("clip.webm", "不支持的媒体格式"),
            "无法播放 clip.webm：不支持的媒体格式"
        );
    }
}
