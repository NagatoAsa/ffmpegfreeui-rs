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
/// 3FUI 参数总览行号槽宽（默认约 29px）；多位行号按 egui 实测宽度继续扩宽。
const OVERVIEW_LINE_NUMBER_GUTTER_WIDTH: f32 = 29.0;
/// 行号在槽内左右保留的最小内边距。
const OVERVIEW_LINE_NUMBER_H_PADDING: f32 = 4.0;
/// 行号槽右缘与正文首行之间的固定间隔（原版约 10px）。
const OVERVIEW_LINE_NUMBER_GAP: f32 = 10.0;
/// 相邻逻辑行之间的垂直间隔（续行仍使用正文自身行高，不额外加段间距）。
const OVERVIEW_LINE_GAP: f32 = 4.0;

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

/// 统一总览行号与正文的字体度量：两者共用字号、行高与顶对齐语义，
/// 避免独立控件因默认 `TextFormat::valign` / 字号不同产生轴线漂移。
fn overview_text_job(
    text: impl Into<String>,
    font_id: egui::FontId,
    color: egui::Color32,
    wrap_width: f32,
    line_height: f32,
) -> egui::text::LayoutJob {
    let mut job = widgets::cjk_layout_job(text, font_id, color, wrap_width);
    for section in &mut job.sections {
        section.format.valign = egui::Align::TOP;
        section.format.line_height = Some(line_height);
    }
    job
}

/// 总览行号槽底色：深色按审计原值 #505050，浅色在列表底与分隔色间取可读中间色。
fn overview_line_number_gutter_fill(theme: &crate::theme::Theme) -> egui::Color32 {
    if theme.is_light() {
        theme
            .list_surface
            .lerp_to_gamma(theme.list_header_separator, 0.25)
    } else {
        theme.list_header_separator
    }
}

/// 以 egui 实测的最宽行号确定统一行号槽宽；各行共享同一槽宽，正文左缘不随编号位数跳动。
fn overview_number_gutter_width(
    ui: &egui::Ui,
    line_count: usize,
    font_id: &egui::FontId,
    color: egui::Color32,
) -> f32 {
    let widest = (1..=line_count)
        .map(|number| {
            ui.painter()
                .layout_no_wrap(number.to_string(), font_id.clone(), color)
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    (widest.ceil() + 2.0 * OVERVIEW_LINE_NUMBER_H_PADDING).max(OVERVIEW_LINE_NUMBER_GUTTER_WIDTH)
}

/// 自绘总览行列（#505050 行号槽 + CJK 自动换行；危险行红色）。
///
/// 槽底与正文分开绘制并延伸到视口底部；行号与正文首行共用字号/行高，
/// 每个逻辑行只在首行垂直轴线上居中放一个行号，续行不新增编号。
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
    let font_id = egui::FontId::proportional(theme.font_body);
    let line_height = ui.fonts_mut(|fonts| fonts.row_height(&font_id));
    let number_color = theme.text;
    let gutter_width = overview_number_gutter_width(ui, lines.len(), &font_id, number_color);
    let content_width = ui.available_width().max(1.0);
    let body_width = (content_width - gutter_width - OVERVIEW_LINE_NUMBER_GAP).max(1.0);
    let body_galleys = lines
        .iter()
        .map(|line| {
            let color = if line.danger { theme.error } else { theme.text };
            let job = overview_text_job(
                line.text.clone(),
                font_id.clone(),
                color,
                body_width,
                line_height,
            );
            ui.painter().layout_job(job)
        })
        .collect::<Vec<_>>();
    let number_galleys = (1..=lines.len())
        .map(|number| {
            let job = overview_text_job(
                number.to_string(),
                font_id.clone(),
                number_color,
                f32::INFINITY,
                line_height,
            );
            ui.painter().layout_job(job)
        })
        .collect::<Vec<_>>();
    let content_height = body_galleys
        .iter()
        .map(|galley| galley.size().y)
        .sum::<f32>()
        + OVERVIEW_LINE_GAP * lines.len().saturating_sub(1) as f32;
    let (content_rect, _) = ui.allocate_exact_size(
        egui::vec2(content_width, content_height),
        egui::Sense::hover(),
    );
    let origin = content_rect.min;
    let gutter_rect = egui::Rect::from_min_size(
        origin,
        egui::vec2(gutter_width, content_height.max(ui.clip_rect().height())),
    );
    ui.painter().rect_filled(
        gutter_rect,
        egui::CornerRadius::ZERO,
        overview_line_number_gutter_fill(&theme),
    );
    let mut y = origin.y;
    for (line, (number, body)) in lines
        .iter()
        .zip(number_galleys.iter().zip(body_galleys.iter()))
    {
        let color = if line.danger { theme.error } else { theme.text };
        let number_x = origin.x + (gutter_width - number.size().x).max(0.0) * 0.5;
        ui.painter()
            .galley(egui::pos2(number_x, y), number.clone(), number_color);
        ui.painter().galley(
            egui::pos2(origin.x + gutter_width + OVERVIEW_LINE_NUMBER_GAP, y),
            body.clone(),
            color,
        );
        y += body.size().y + OVERVIEW_LINE_GAP;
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

    #[derive(Debug, Clone)]
    struct RenderedOverviewText {
        text: String,
        content_rect: egui::Rect,
        first_row_rect: egui::Rect,
        row_count: usize,
        color: egui::Color32,
    }

    #[derive(Debug, Clone)]
    struct RenderedOverviewGutter {
        rect: egui::Rect,
        fill: egui::Color32,
    }

    #[derive(Debug, Clone)]
    struct RenderedOverview {
        texts: Vec<RenderedOverviewText>,
        gutters: Vec<RenderedOverviewGutter>,
    }

    fn collect_rendered_overview(output: &egui::FullOutput) -> RenderedOverview {
        fn walk(
            shape: &egui::Shape,
            texts: &mut Vec<RenderedOverviewText>,
            gutters: &mut Vec<RenderedOverviewGutter>,
        ) {
            match shape {
                egui::Shape::Text(text) => {
                    let Some(first_row) = text.galley.rows.first() else {
                        return;
                    };
                    let color = text.override_text_color.unwrap_or_else(|| {
                        text.galley
                            .job
                            .sections
                            .first()
                            .map_or(text.fallback_color, |section| section.format.color)
                    });
                    texts.push(RenderedOverviewText {
                        text: text.galley.text().to_owned(),
                        content_rect: text.galley.rect.translate(text.pos.to_vec2()),
                        first_row_rect: first_row.rect().translate(text.pos.to_vec2()),
                        row_count: text.galley.rows.len(),
                        color,
                    });
                }
                egui::Shape::Rect(rect) if rect.fill.a() > 0 => {
                    gutters.push(RenderedOverviewGutter {
                        rect: rect.rect,
                        fill: rect.fill,
                    });
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, texts, gutters);
                    }
                }
                _ => {}
            }
        }

        let mut texts = Vec::new();
        let mut gutters = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts, &mut gutters);
        }
        RenderedOverview { texts, gutters }
    }

    fn render_overview_lines_headless(
        theme: crate::theme::Theme,
        lines: &[PreviewLine],
        width: f32,
        height: f32,
    ) -> RenderedOverview {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT_CASE: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-overview-lines-{}-{}",
            std::process::id(),
            NEXT_CASE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.theme = theme;
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width + 40.0, height),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_min_width(width);
                    ui.set_max_width(width);
                    render_overview_lines(ui, &state, lines);
                },
            );
        });
        output.textures_delta.clear();
        collect_rendered_overview(&output)
    }

    #[test]
    fn overview_line_numbers_align_with_first_body_row_axis() {
        let lines = vec![
            PreviewLine::normal("普通首行参数：视频编码器软件编码"),
            PreviewLine::danger(
                "危险首行：未指定输出后缀或输出容器，常规输出文件可能无法生成正确扩展名，这条较长警告用于确认真实自动换行时只有首行配一个行号。",
            ),
            PreviewLine::normal(
                "普通长行：这是一段用于验证中文自动换行的说明，包含足够多文字来确保在窄栏内产生续行，并且续行旁绝不能出现额外行号。",
            ),
            PreviewLine::normal("末尾普通行：像素格式与色彩参数"),
        ];

        for (theme_name, theme) in [
            ("dark", crate::theme::Theme::dark()),
            ("light", crate::theme::Theme::light()),
        ] {
            let frame = render_overview_lines_headless(theme, &lines, 280.0, 360.0);
            let rendered = &frame.texts;
            assert_eq!(
                rendered.len(),
                lines.len() * 2,
                "{theme_name} 模式应仅绘制每行一个行号与一个正文 galley：{rendered:#?}"
            );
            let gutter_fill = overview_line_number_gutter_fill(&theme);
            let gutter = frame
                .gutters
                .iter()
                .find(|gutter| gutter.fill == gutter_fill)
                .unwrap_or_else(|| panic!("{theme_name} 模式应绘制行号槽底：{:#?}", frame.gutters));
            assert!(
                (gutter.rect.width() - OVERVIEW_LINE_NUMBER_GUTTER_WIDTH).abs() <= 0.5,
                "{theme_name} 模式默认单行号槽宽应约 29px，实际 {}",
                gutter.rect.width()
            );
            assert!(
                gutter.rect.bottom() >= 360.0 - 0.5,
                "{theme_name} 模式短内容行号槽底应延伸到视口底部：槽 {:?}",
                gutter.rect
            );
            if theme_name == "dark" {
                assert_eq!(gutter.fill, egui::Color32::from_rgb(80, 80, 80));
            } else {
                assert!(
                    gutter.fill.r() < theme.list_surface.r()
                        && gutter.fill.r() > theme.list_header_separator.r(),
                    "浅色行号槽应比列表底深且保持可读中间色：{:?}",
                    gutter.fill
                );
            }

            for (index, line) in lines.iter().enumerate() {
                let number_text = (index + 1).to_string();
                let numbers = rendered
                    .iter()
                    .filter(|item| item.text == number_text)
                    .collect::<Vec<_>>();
                assert_eq!(
                    numbers.len(),
                    1,
                    "{theme_name} 模式第 {} 行应恰有一个行号：{rendered:#?}",
                    index + 1
                );
                let number = numbers[0];
                let body = rendered
                    .iter()
                    .find(|item| item.text == line.text)
                    .unwrap_or_else(|| panic!("{theme_name} 模式缺少正文「{}」", line.text));

                assert_eq!(number.row_count, 1);
                assert_eq!(number.color, theme.text);
                assert_eq!(
                    body.color,
                    if line.danger { theme.error } else { theme.text },
                    "{theme_name} 模式第 {} 行颜色",
                    index + 1
                );
                if index == 1 || index == 2 {
                    assert!(
                        body.row_count >= 2,
                        "{theme_name} 模式第 {} 行应自动换行，实际行数 {}",
                        index + 1,
                        body.row_count
                    );
                }
                let center_delta =
                    (number.first_row_rect.center().y - body.first_row_rect.center().y).abs();
                let bottom_delta =
                    (number.first_row_rect.bottom() - body.first_row_rect.bottom()).abs();
                assert!(
                    center_delta <= 0.5,
                    "{theme_name} 模式第 {} 行行号首行中心 {} 与正文首行中心 {} 未对齐",
                    index + 1,
                    number.first_row_rect.center().y,
                    body.first_row_rect.center().y
                );
                assert!(
                    bottom_delta <= 0.5,
                    "{theme_name} 模式第 {} 行行号首行底线 {} 与正文首行底线 {} 未对齐",
                    index + 1,
                    number.first_row_rect.bottom(),
                    body.first_row_rect.bottom()
                );
                assert!(
                    (number.content_rect.center().x - gutter.rect.center().x).abs() <= 0.5,
                    "{theme_name} 模式第 {} 行行号应在槽内水平居中：行号 {:?}，槽 {:?}",
                    index + 1,
                    number.content_rect,
                    gutter.rect
                );
                assert!(
                    number.content_rect.left()
                        >= gutter.rect.left() + OVERVIEW_LINE_NUMBER_H_PADDING - 0.5
                        && number.content_rect.right()
                            <= gutter.rect.right() - OVERVIEW_LINE_NUMBER_H_PADDING + 0.5,
                    "{theme_name} 模式第 {} 行行号不应贴出槽边：行号 {:?}，槽 {:?}",
                    index + 1,
                    number.content_rect,
                    gutter.rect
                );
                let gap = body.first_row_rect.left() - gutter.rect.right();
                assert!(
                    (gap - OVERVIEW_LINE_NUMBER_GAP).abs() <= 0.5,
                    "{theme_name} 模式第 {} 行槽右到正文的实测间隔应约 {}，实际 {gap}",
                    index + 1,
                    OVERVIEW_LINE_NUMBER_GAP
                );
                if index > 0 {
                    let previous_body = rendered
                        .iter()
                        .find(|item| item.text == lines[index - 1].text)
                        .expect("上一行正文应存在");
                    assert!(
                        body.first_row_rect.top() >= previous_body.content_rect.bottom() - 0.5,
                        "{theme_name} 模式第 {} 行正文首行应在前一行全部续行之后",
                        index + 1
                    );
                }
            }
        }
    }

    #[test]
    fn overview_line_number_gutter_widens_for_multi_digit_numbers() {
        let lines = (0..105)
            .map(|index| {
                if index == 104 {
                    PreviewLine::danger("末尾危险参数行，用于确认三位数行号仍保留右侧槽位。")
                } else {
                    PreviewLine::normal(
                        "普通参数说明行，用于确认多位行号扩宽后各行正文左缘保持一致。",
                    )
                }
            })
            .collect::<Vec<_>>();
        let frame =
            render_overview_lines_headless(crate::theme::Theme::dark(), &lines, 260.0, 3000.0);
        let rendered = &frame.texts;
        let gutter = frame
            .gutters
            .iter()
            .find(|gutter| {
                gutter.fill == overview_line_number_gutter_fill(&crate::theme::Theme::dark())
            })
            .expect("应绘制行号槽底");
        let body_lefts = rendered
            .iter()
            .filter(|item| item.text.parse::<usize>().is_err())
            .map(|item| item.content_rect.left())
            .collect::<Vec<_>>();
        assert_eq!(body_lefts.len(), 105);
        let first_body_left = rendered
            .iter()
            .find(|item| item.text == lines[0].text)
            .expect("首行正文应存在")
            .content_rect
            .left();
        let number_105 = rendered
            .iter()
            .find(|item| item.text == "105")
            .expect("应渲染第 105 行行号");
        let measured_gutter = (number_105.content_rect.width().ceil()
            + 2.0 * OVERVIEW_LINE_NUMBER_H_PADDING)
            .max(OVERVIEW_LINE_NUMBER_GUTTER_WIDTH);
        assert!(
            (gutter.rect.width() - measured_gutter).abs() <= 0.5,
            "槽宽应按最宽行号实测确定：槽 {}，期望 {measured_gutter}",
            gutter.rect.width()
        );
        assert!(
            gutter.rect.width() > OVERVIEW_LINE_NUMBER_GUTTER_WIDTH,
            "三位数行号实测宽度超过基础槽时应扩宽：槽 {}",
            gutter.rect.width()
        );
        assert!(
            body_lefts
                .iter()
                .all(|left| (left - first_body_left).abs() <= 0.5),
            "所有行的正文左缘应共用同一实测槽宽：{body_lefts:?}"
        );
        assert!(
            (first_body_left - gutter.rect.right() - OVERVIEW_LINE_NUMBER_GAP).abs() <= 0.5,
            "正文应从实测槽右留出 {} 起排：槽 {:?}，正文左缘 {first_body_left}",
            OVERVIEW_LINE_NUMBER_GAP,
            gutter.rect
        );
        assert!(
            number_105.content_rect.right() <= gutter.rect.right() + 0.5,
            "最宽行号不应越出槽底：行号 {:?}，槽 {:?}",
            number_105.content_rect,
            gutter.rect
        );
    }
}
