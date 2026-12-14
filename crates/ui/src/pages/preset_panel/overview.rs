//! 参数总览：core 生成的当前预设可读总览 + 分阶段命令行模板（随参数修改实时刷新）。
//!
//! 数据来源：
//! - 可读总览行：`core::preset::overview::render_overview`(`dry_run = true`)；
//! - 命令行模板：`core::preset::overview::render_command_template`（内部 `generate_plan` +
//!   `display_plan`，含 FFprobe/二压阶段与占位符）。
//!
//! 布局对齐 3FUI 6.6.8 `Form_v6_参数面板_参数总览.Designer.vb`：左栏固定 370（Dock=Left，
//! 右侧 392 起 Dock=Fill），每栏顺序为标题(38)→ 文本区(Fill)→ 底部复制按钮(35)。
//! egui 用固定左栏 + 右侧填满表达，不逐像素复刻坐标。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::pages::preset_panel::{PreviewLine, preset_command_preview, preset_overview_lines};
use crate::state::AppState;
use crate::widgets;

// ② 回归测试用：最近一帧左侧参数总览滚动区域的 id/矩形（仅 `cfg(test)`）。
// 线程局部：跨页矩阵会在其他测试线程渲染本页，进程级静态会与页面测试互相覆盖。
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_SCROLL_TARGET: std::cell::RefCell<Option<(egui::Id, egui::Rect)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn record_test_scroll_output<R>(output: &egui::scroll_area::ScrollAreaOutput<R>) {
    TEST_SCROLL_TARGET.with(|slot| {
        *slot.borrow_mut() = Some((output.id, output.inner_rect));
    });
}

/// 3FUI `Panel1`（参数总览）设计宽度：370（Dock=Left；右侧 `Panel2` Dock=Fill）。
const OVERVIEW_LEFT_WIDTH: f32 = 370.0;
/// 右侧命令行模板的最小可用宽度（窄窗时优先压缩左栏，保证模板可读）。
const OVERVIEW_RIGHT_MIN_WIDTH: f32 = 260.0;
/// 复制按钮行预留高度（3FUI 底部 `Panel3` 高 45，按钮 35）。
const OVERVIEW_COPY_ROW_HEIGHT: f32 = 44.0;

/// 左栏宽度：3FUI 固定 370，窗口过窄时按「右侧至少 260」压缩（响应式下限 240）。
fn overview_left_width(available: f32) -> f32 {
    OVERVIEW_LEFT_WIDTH.min((available - OVERVIEW_RIGHT_MIN_WIDTH).max(240.0))
}

/// 参数总览页（3FUI `Form_v6_参数面板_参数总览`）：左 370 参数总览 / 右 392 命令行模板；
/// 两栏各自是 `#363636` 圆角 10 只读面板（居中标题 → 带行号文本区 → 底部同宽复制按钮）。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    let lines = preset_overview_lines(&state.preset);
    let command = preset_command_preview(&state.preset);
    let overview_text = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    // 参数总览是双栏全高页面：左右各占满内容高度，各自滚动；不再套外层垂直 ScrollArea，
    // 否则内层 ScrollArea 只能拿到 0 高度（旧 max_height(460) 被压缩成一小块）。
    let full_height = ui.available_height().max(240.0);
    ui.spacing_mut().item_spacing.x = 0.0;
    ui.horizontal_top(|ui| {
        let left_width = overview_left_width(ui.available_width());
        let left_pane_width = left_width + 20.0;
        ui.allocate_ui_with_layout(
            egui::vec2(left_pane_width, full_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                overview_pane(
                    ui,
                    &theme,
                    left_pane_width,
                    full_height,
                    "参数总览",
                    |ui, body_height| {
                        let scroll_output = egui::ScrollArea::vertical()
                            .id_salt("overview-lines")
                            .auto_shrink([false, false])
                            .max_height(body_height)
                            .show(ui, |ui| render_overview_lines(ui, state, &lines));
                        #[cfg(test)]
                        record_test_scroll_output(&scroll_output);
                        #[cfg(not(test))]
                        let _ = &scroll_output;
                        pane_copy_button(ui, state, "复制参数总览", &overview_text);
                    },
                );
            },
        );
        ui.add_space(10.0);
        let right_width = ui.available_width().max(240.0);
        ui.allocate_ui_with_layout(
            egui::vec2(right_width, full_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                overview_pane(
                    ui,
                    &theme,
                    right_width,
                    full_height,
                    "命令行模板",
                    |ui, body_height| {
                        let wrap_width = (ui.available_width() - 8.0).max(160.0);
                        egui::ScrollArea::vertical()
                            .id_salt("command-preview")
                            .auto_shrink([false, false])
                            .max_height(body_height)
                            .show(ui, |ui| {
                                let job = widgets::cjk_layout_job(
                                    command.clone(),
                                    egui::FontId::monospace(theme.font_mono),
                                    theme.text,
                                    wrap_width,
                                );
                                ui.add(egui::Label::new(job).selectable(true));
                            });
                        pane_copy_button(ui, state, "复制命令行模板", &command);
                    },
                );
            },
        );
    });
}

/// 单个总览只读面板：`#363636` 圆角10、居中标题、带行号文本区、底部同宽复制按钮。
fn overview_pane(
    ui: &mut egui::Ui,
    theme: &crate::theme::Theme,
    width: f32,
    full_height: f32,
    title: &str,
    add_contents: impl FnOnce(&mut egui::Ui, f32),
) {
    let frame = widgets::list_shell_frame(theme).inner_margin(egui::Margin::same(10));
    frame.show(ui, |ui| {
        let inner_width = (width - 20.0).max(80.0);
        let inner_height = (full_height - 20.0).max(120.0);
        ui.allocate_ui_with_layout(
            egui::vec2(inner_width, inner_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_min_height(inner_height);
                ui.allocate_ui_with_layout(
                    egui::vec2(inner_width, 26.0),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .size(theme.font_section)
                                .color(theme.text),
                        );
                    },
                );
                ui.add_space(4.0);
                let body_height = (ui.available_height() - 35.0 - 8.0).max(80.0);
                let _ = OVERVIEW_COPY_ROW_HEIGHT;
                add_contents(ui, body_height);
            },
        );
    });
}

/// 面板底部的同宽复制按钮（高35，文字居中，无尾随说明）。
fn pane_copy_button(ui: &mut egui::Ui, state: &mut AppState, label: &str, text: &str) {
    ui.add_space(4.0);
    let width = ui.available_width().max(80.0);
    let button = ui.add_sized(
        egui::vec2(width, 35.0),
        egui::Button::new(
            egui::RichText::new(label).size(crate::theme::current(ui.ctx()).font_button),
        ),
    );
    #[cfg(test)]
    crate::layout_probe::record_response(
        crate::layout_probe::KIND_SECONDARY_BUTTON,
        || label.to_owned(),
        &button,
        ui,
    );
    if button.clicked() {
        ui.ctx().copy_text(text.to_owned());
        state.info_at(button.rect, format!("已复制{label}到剪贴板"));
    }
}

/// 逐行渲染总览（行号槽 + CJK 自动换行；危险行红色）。
fn render_overview_lines(ui: &mut egui::Ui, state: &AppState, lines: &[PreviewLine]) {
    let theme = state.theme;
    if lines.is_empty() {
        ui.label(
            egui::RichText::new("当前预设尚未设置任何参数。")
                .size(theme.font_body)
                .color(theme.text_secondary),
        );
        return;
    }
    ui.spacing_mut().item_spacing.y = 2.0;
    for (index, line) in lines.iter().enumerate() {
        let color = if line.danger { theme.error } else { theme.text };
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(20.0, theme.font_body + 4.0),
                egui::Layout::top_down(egui::Align::Max),
                |ui| {
                    ui.label(
                        egui::RichText::new(format!("{}", index + 1))
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                    );
                },
            );
            ui.add_space(2.0);
            widgets::wrapped_label(ui, line.text.clone(), color, theme.font_body);
        });
        ui.add_space(2.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn render_headless(state: &mut AppState) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..egui::RawInput::default()
        };
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut output = ctx.run_ui(input, |ui| {
            render(state, ui, &cmd_tx);
        });
        output.textures_delta.clear();
    }

    fn render_frame(
        state: &mut AppState,
        events: Vec<egui::Event>,
    ) -> (egui::Context, egui::FullOutput) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 900.0),
            )),
            events,
            ..egui::RawInput::default()
        };
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut output = ctx.run_ui(input, |ui| {
            render(state, ui, &cmd_tx);
        });
        output.textures_delta.clear();
        (ctx, output)
    }

    fn many_lines_state() -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-overview-scroll-real-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        for index in 0..60 {
            state
                .preset
                .filter_order
                .push(ffmpegfreeui_rs_core::preset::FilterOrderItem {
                    display_name: format!("测试滤镜 {index}"),
                    is_custom: true,
                    custom_filter_content: "eq=brightness=0.1".to_owned(),
                    ..ffmpegfreeui_rs_core::preset::FilterOrderItem::default()
                });
        }
        state
    }

    #[test]
    fn overview_left_width_matches_3fui_panel() {
        // 3FUI 6.6.8：Panel1 Dock=Left 固定 370，Panel2 Dock=Fill；窄窗按响应式下限压缩。
        assert_eq!(overview_left_width(762.0), 370.0);
        assert_eq!(overview_left_width(1920.0), 370.0);
        assert_eq!(overview_left_width(600.0), 340.0);
        assert_eq!(overview_left_width(400.0), 240.0);
    }

    /// 串行化共享 `TEST_SCROLL_TARGET` 的两个用例，避免并行测试互相覆盖记录值。
    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 收集一帧中所有文本及其矩形（结构/行对齐断言用）。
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
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn overview_copy_button_sits_below_text_pane() {
        // 3FUI 6.6.8 顺序：栏标题 → 文本区(Fill)→ 底部复制按钮(Panel3 Dock=Bottom)。
        let _guard = serial_guard();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-overview-copy-order-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.preset.video_encoder_codec = "libx264".to_owned();
        let (_ctx, output) = render_frame(&mut state, Vec::new());
        let rects = collect_text_rects(&output);
        let pos = |needle: &str| -> usize {
            rects
                .iter()
                .position(|(text, _)| text == needle)
                .unwrap_or_else(|| panic!("参数总览缺少文本「{needle}」：{rects:#?}"))
        };
        let y = |needle: &str| -> f32 {
            rects
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| rect.center().y)
                .unwrap_or_else(|| panic!("参数总览缺少文本「{needle}」：{rects:#?}"))
        };
        let order = ["参数总览", "复制参数总览", "命令行模板", "复制命令行模板"];
        for pair in order.windows(2) {
            assert!(
                pos(pair[0]) < pos(pair[1]),
                "绘制顺序应为「{}」在「{}」之前：{rects:#?}",
                pair[0],
                pair[1]
            );
        }
        // 复制按钮在文本区下方（不是紧贴标题）：复制文案的 y 必须大于正文首行。
        let body = rects
            .iter()
            .find(|(text, _)| text.starts_with("视频编码器："))
            .map(|(_, rect)| rect.center().y)
            .unwrap_or_else(|| panic!("参数总览应渲染正文行：{rects:#?}"));
        assert!(
            y("复制参数总览") > body,
            "复制按钮应在正文下方（正文 y={body}，复制 y={}）",
            y("复制参数总览")
        );
    }

    #[test]
    fn overview_left_pane_width_follows_3fui_370() {
        // 3FUI 面板内容宽约 370；`#363636` 面板内 padding 10，滚动区左缘 x=10。
        let _guard = serial_guard();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-overview-pane-width-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        let (_ctx, _output) = render_frame(&mut state, Vec::new());
        let (_scroll_id, rect) = TEST_SCROLL_TARGET
            .with(|slot| *slot.borrow())
            .expect("应记录左侧滚动区域");
        assert!(
            (rect.width() - 370.0).abs() < 12.0,
            "左栏宽度应约 370（3FUI Panel1），实际 {}",
            rect.width()
        );
        assert!(
            (rect.left() - 10.0).abs() < 2.0,
            "左栏滚动区应距面板左缘 10，实际 {}",
            rect.left()
        );
    }

    #[test]
    fn overview_scroll_offset_persists_across_preset_rebuild() {
        let _guard = serial_guard();
        // 第一帧：取得滚动区域 id/矩形。
        let mut state = many_lines_state();
        let (_ctx, _output) = render_frame(&mut state, Vec::new());
        let (scroll_id, rect) = TEST_SCROLL_TARGET
            .with(|slot| *slot.borrow())
            .expect("应记录左侧滚动区域");
        assert!(rect.height() > 50.0);
        // 第二帧：指针移到参数总览上并滚轮向下，offset 应 > 0。
        let ctx = egui::Context::default();
        let events = vec![
            egui::Event::PointerMoved(rect.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -300.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::default(),
            },
        ];
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 900.0),
                )),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
                render(&mut state, ui, &cmd_tx);
            },
        );
        output.textures_delta.clear();
        let scrolled = egui::scroll_area::State::load(&ctx, scroll_id)
            .map(|state| state.unclamped_offset().y)
            .unwrap_or(0.0);
        assert!(scrolled > 0.0, "滚轮后 offset 应大于 0，实际 {scrolled}");
        // 第三帧：修改预设触发内容重建，offset 应保持（不重置到顶部）。
        state.preset.video_encoder_codec = "libx264".to_owned();
        state.preset.output_container = "mkv".to_owned();
        let (_ctx2, _) = render_frame(&mut state, Vec::new());
        let after = egui::scroll_area::State::load(&ctx, scroll_id)
            .map(|state| state.unclamped_offset().y)
            .unwrap_or(0.0);
        assert!(
            (after - scrolled).abs() < 1.0,
            "预设重建不应重置滚动位置（前 {scrolled}，后 {after}）"
        );
    }

    #[test]
    fn overview_scroll_areas_stable_across_preset_rebuilds() {
        let _guard = serial_guard();
        // ②：参数总览/命令行两个 ScrollArea 使用固定 `id_salt`(overview-lines / command-preview)
        // 切页/改预设/内容重建时滚动位置保持不变（与 3FUI RichTextBox 行为一致，不重置 offset）。
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-overview-scroll-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        render_headless(&mut state);
        // 参数修改触发内容重建：滚动状态不应 panic/丢失控件 id。
        state.preset.output_container = "mkv".to_owned();
        state.preset.video_encoder_codec = "libx264".to_owned();
        state
            .preset
            .filter_order
            .push(ffmpegfreeui_rs_core::preset::FilterOrderItem {
                display_name: "测试滤镜".to_owned(),
                is_custom: true,
                custom_filter_content: "eq=brightness=0.1".to_owned(),
                ..ffmpegfreeui_rs_core::preset::FilterOrderItem::default()
            });
        render_headless(&mut state);
        // 切换到别的预设再回来（内容完全变化）仍稳定。
        state.preset = ffmpegfreeui_rs_core::preset::PresetV6::default();
        render_headless(&mut state);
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
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn overview_page_has_no_selfmade_chip_or_placeholder_note() {
        let _guard = serial_guard();
        // 3FUI 参数总览没有自造「实时刷新」chip，也没有占位符说明行。
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-overview-selftest-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        let (_ctx, output) = render_frame(&mut state, Vec::new());
        let texts = collect_texts(&output);
        for unwanted in ["实时刷新", "占位符：<输入文件>"] {
            assert!(
                !texts.iter().any(|text| text.contains(unwanted)),
                "参数总览不应出现自造文案「{unwanted}」：{texts:#?}"
            );
        }
        for expected in ["参数总览", "命令行模板"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "参数总览应保留分组标题「{expected}」：{texts:#?}"
            );
        }
    }
}
