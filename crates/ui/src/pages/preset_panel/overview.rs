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

/// 3FUI `Panel1`（参数总览）设计宽度基准：370；实际控件含原版约 390 宽的外沿。
const OVERVIEW_LEFT_WIDTH: f32 = 370.0;
/// 右侧命令行模板的最小设计宽度（窄窗时优先压缩左栏，保证模板可读）。
const OVERVIEW_RIGHT_MIN_WIDTH: f32 = 260.0;
/// 两栏间距（页底色，不是任何表面的一部分）。
const OVERVIEW_PANE_GAP: f32 = 10.0;
/// 透明页顶到标题行的上留白、标题行高、标题到文本控件间距。
const OVERVIEW_PANE_TOP_GAP: f32 = 6.0;
const OVERVIEW_TITLE_HEIGHT: f32 = 26.0;
const OVERVIEW_TITLE_EDITOR_GAP: f32 = 7.0;
/// 文本控件到外置复制按钮的页底间隔。
const OVERVIEW_EDITOR_BUTTON_GAP: f32 = 10.0;
/// 外置复制按钮高度（3FUI `ModernButton`）。
const OVERVIEW_COPY_BUTTON_HEIGHT: f32 = 35.0;
/// 文本控件内部留白：上下 8/10、右 10；左正文还在槽右另留 `OVERVIEW_LINE_NUMBER_GAP`。
const OVERVIEW_EDITOR_TOP_PADDING: f32 = 8.0;
const OVERVIEW_EDITOR_BOTTOM_PADDING: f32 = 10.0;
const OVERVIEW_EDITOR_RIGHT_PADDING: f32 = 10.0;
const OVERVIEW_EDITOR_LEFT_PADDING: f32 = 10.0;
/// 总览与命令行模板所有视觉行（含 CJK 自动换行续行）统一节距（3FUI LineHeight=20）。
const OVERVIEW_VISUAL_LINE_HEIGHT: f32 = 20.0;
/// 3FUI 参数总览行号槽宽（默认约 29px）；多位行号按 egui 实测宽度继续扩宽。
const OVERVIEW_LINE_NUMBER_GUTTER_WIDTH: f32 = 29.0;
/// 行号在槽内左右保留的最小内边距。
const OVERVIEW_LINE_NUMBER_H_PADDING: f32 = 4.0;
/// 行号槽右缘与正文首行之间的固定间隔（原版约 10px）。
const OVERVIEW_LINE_NUMBER_GAP: f32 = 10.0;

/// 左栏宽度：3FUI 固定 370，窗口过窄时按「右侧至少 260」压缩（响应式下限 240）。
fn overview_left_width(available: f32) -> f32 {
    OVERVIEW_LEFT_WIDTH.min((available - OVERVIEW_RIGHT_MIN_WIDTH).max(240.0))
}

/// 参数总览页（3FUI `Form_v6_参数面板_参数总览`）：透明页面底上左右两栏；
/// 标题直接在页底，只有只读文本控件自身是圆角 10 独立表面，复制按钮外置在控件下方 10px。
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
    let available_width = ui.available_width().max(1.0);
    ui.spacing_mut().item_spacing.x = 0.0;
    ui.spacing_mut().item_spacing.y = 0.0;
    ui.horizontal_top(|ui| {
        let right_floor = (available_width * 0.3).min(96.0);
        let left_pane_width = (overview_left_width(available_width) + 20.0)
            .min((available_width - OVERVIEW_PANE_GAP - right_floor).max(1.0));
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
                    |ui, editor_rect| {
                        show_overview_lines_editor(ui, theme, editor_rect, &lines);
                    },
                );
                ui.add_space(OVERVIEW_EDITOR_BUTTON_GAP);
                pane_copy_button(ui, state, "复制参数总览", &overview_text, left_pane_width);
            },
        );
        ui.add_space(OVERVIEW_PANE_GAP);
        let right_width = ui.available_width().max(1.0);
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
                    |ui, editor_rect| {
                        show_command_preview_editor(ui, theme, editor_rect, &command);
                    },
                );
                ui.add_space(OVERVIEW_EDITOR_BUTTON_GAP);
                pane_copy_button(ui, state, "复制命令行模板", &command, right_width);
            },
        );
    });
}

/// 单个透明栏：页底上居中标题 → 独立文本控件矩形（由调用方绘制表面与内容）。
fn overview_pane(
    ui: &mut egui::Ui,
    theme: &crate::theme::Theme,
    width: f32,
    full_height: f32,
    title: &str,
    add_contents: impl FnOnce(&mut egui::Ui, egui::Rect),
) {
    ui.add_space(OVERVIEW_PANE_TOP_GAP);
    ui.allocate_ui_with_layout(
        egui::vec2(width, OVERVIEW_TITLE_HEIGHT),
        egui::Layout::top_down(egui::Align::Center),
        |ui| {
            ui.set_min_height(OVERVIEW_TITLE_HEIGHT);
            ui.label(
                egui::RichText::new(title)
                    .size(theme.font_section)
                    .color(theme.text),
            );
        },
    );
    ui.add_space(OVERVIEW_TITLE_EDITOR_GAP);
    let reserved = OVERVIEW_PANE_TOP_GAP
        + OVERVIEW_TITLE_HEIGHT
        + OVERVIEW_TITLE_EDITOR_GAP
        + OVERVIEW_EDITOR_BUTTON_GAP
        + OVERVIEW_COPY_BUTTON_HEIGHT;
    let editor_height = (full_height - reserved).max(60.0);
    let (editor_rect, _) = ui.allocate_exact_size(
        egui::vec2(width.max(1.0), editor_height),
        egui::Sense::hover(),
    );
    add_contents(ui, editor_rect);
}

/// 左侧只读文本控件：圆角表面 + 固定整高行号槽（chrome 不随内容滚动）+ 滚动正文。
fn show_overview_lines_editor(
    ui: &mut egui::Ui,
    theme: crate::theme::Theme,
    editor_rect: egui::Rect,
    lines: &[PreviewLine],
) {
    let radius = theme.corner_lg();
    ui.painter()
        .rect_filled(editor_rect, radius, theme.list_surface);
    let font_id = egui::FontId::proportional(theme.font_body);
    let gutter_width = overview_number_gutter_width(ui, lines.len(), &font_id, theme.text);
    let gutter_rect = overview_gutter_rect(editor_rect, gutter_width);
    ui.painter().with_clip_rect(editor_rect).rect_filled(
        gutter_rect,
        overview_gutter_corners(&theme),
        overview_line_number_gutter_fill(&theme),
    );
    let margin = egui::Margin {
        left: margin_px(gutter_width + OVERVIEW_LINE_NUMBER_GAP),
        right: margin_px(OVERVIEW_EDITOR_RIGHT_PADDING),
        top: margin_px(OVERVIEW_EDITOR_TOP_PADDING),
        bottom: margin_px(OVERVIEW_EDITOR_BOTTOM_PADDING),
    };
    let mut editor_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("overview-lines-editor")
            .max_rect(editor_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    editor_ui.set_clip_rect(editor_rect);
    let scroll_output = egui::ScrollArea::vertical()
        .id_salt("overview-lines")
        .auto_shrink([false, false])
        .max_width(editor_rect.width().max(1.0))
        .max_height(editor_rect.height().max(1.0))
        .content_margin(margin)
        .show(&mut editor_ui, |ui| {
            render_overview_lines(ui, &theme, lines, gutter_rect.left(), gutter_width);
        });
    #[cfg(test)]
    record_test_scroll_output(&scroll_output);
    #[cfg(not(test))]
    let _ = &scroll_output;
}

/// 右侧只读命令行模板控件：独立圆角表面 + 等宽文本（无行号、无槽）。
fn show_command_preview_editor(
    ui: &mut egui::Ui,
    theme: crate::theme::Theme,
    editor_rect: egui::Rect,
    command: &str,
) {
    ui.painter()
        .rect_filled(editor_rect, theme.corner_lg(), theme.list_surface);
    let margin = egui::Margin {
        left: margin_px(OVERVIEW_EDITOR_LEFT_PADDING),
        right: margin_px(OVERVIEW_EDITOR_RIGHT_PADDING),
        top: margin_px(OVERVIEW_EDITOR_TOP_PADDING),
        bottom: margin_px(OVERVIEW_EDITOR_BOTTOM_PADDING),
    };
    let mut editor_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("command-preview-editor")
            .max_rect(editor_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    editor_ui.set_clip_rect(editor_rect);
    egui::ScrollArea::vertical()
        .id_salt("command-preview")
        .auto_shrink([false, false])
        .max_width(editor_rect.width().max(1.0))
        .max_height(editor_rect.height().max(1.0))
        .content_margin(margin)
        .show(&mut editor_ui, |ui| {
            let wrap_width = ui.available_width().max(1.0);
            let job = overview_text_job(
                command.to_owned(),
                egui::FontId::monospace(theme.font_mono),
                theme.text,
                wrap_width,
                OVERVIEW_VISUAL_LINE_HEIGHT,
            );
            ui.add(egui::Label::new(job).selectable(true));
        });
}

/// 把逻辑像素内留白收敛到 egui `Margin` 的整数点值。
fn margin_px(value: f32) -> i8 {
    value.round().clamp(0.0, f32::from(i8::MAX)) as i8
}

/// 左文本控件内的固定行号槽矩形：贴左/顶/底，右侧直边。
fn overview_gutter_rect(editor_rect: egui::Rect, gutter_width: f32) -> egui::Rect {
    egui::Rect::from_min_max(
        editor_rect.min,
        egui::pos2(
            (editor_rect.left() + gutter_width).min(editor_rect.right()),
            editor_rect.bottom(),
        ),
    )
}

/// 行号槽只随文本控件左缘裁左上/左下圆角，右上/右下保持直角。
fn overview_gutter_corners(theme: &crate::theme::Theme) -> egui::CornerRadius {
    let radius = theme.corner_lg();
    egui::CornerRadius {
        nw: radius.nw,
        ne: 0,
        sw: radius.sw,
        se: 0,
    }
}

/// 面板底部的同宽复制按钮（高35，文字居中，位于文本控件外、间隔为页底色）。
fn pane_copy_button(ui: &mut egui::Ui, state: &mut AppState, label: &str, text: &str, width: f32) {
    let theme = state.theme;
    let button = ui
        .scope(|ui| {
            // 原版按钮只叠在页底一次：深色为实色 #363636，不能把 α40 的控件色再叠到面板上。
            ui.visuals_mut().widgets.inactive.weak_bg_fill = theme.list_surface;
            ui.add_sized(
                egui::vec2(width.max(1.0), OVERVIEW_COPY_BUTTON_HEIGHT),
                egui::Button::new(egui::RichText::new(label).size(theme.font_button)),
            )
        })
        .inner;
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

/// 绘制滚动层内的行号与正文（CJK 自动换行；危险行红色）。
///
/// 行号槽底由视口固定 chrome 单独绘制；这里只画随滚动移动的数字/正文，
/// 两者共用 20px 视觉行高，每个逻辑行只在首视觉行放一个行号。
fn render_overview_lines(
    ui: &mut egui::Ui,
    theme: &crate::theme::Theme,
    lines: &[PreviewLine],
    gutter_left: f32,
    gutter_width: f32,
) {
    if lines.is_empty() {
        ui.label(
            egui::RichText::new("当前预设尚未设置任何参数。")
                .size(theme.font_body)
                .color(theme.text_secondary),
        );
        return;
    }
    let font_id = egui::FontId::proportional(theme.font_body);
    let line_height = OVERVIEW_VISUAL_LINE_HEIGHT;
    let number_color = theme.text;
    let content_width = ui.available_width().max(1.0);
    let body_galleys = lines
        .iter()
        .map(|line| {
            let color = if line.danger { theme.error } else { theme.text };
            let job = overview_text_job(
                line.text.clone(),
                font_id.clone(),
                color,
                content_width,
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
        .sum::<f32>();
    let (content_rect, _) = ui.allocate_exact_size(
        egui::vec2(content_width, content_height),
        egui::Sense::hover(),
    );
    let origin = content_rect.min;
    let mut y = origin.y;
    for (line, (number, body)) in lines
        .iter()
        .zip(number_galleys.iter().zip(body_galleys.iter()))
    {
        let color = if line.danger { theme.error } else { theme.text };
        let number_x = gutter_left + (gutter_width - number.size().x).max(0.0) * 0.5;
        ui.painter()
            .galley(egui::pos2(number_x, y), number.clone(), number_color);
        ui.painter()
            .galley(egui::pos2(origin.x, y), body.clone(), color);
        y += body.size().y;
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

    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEST_CASE: AtomicUsize = AtomicUsize::new(0);

    fn themed_state(tag: &str, theme: crate::theme::Theme) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-overview-{tag}-{}-{}",
            std::process::id(),
            NEXT_TEST_CASE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.theme = theme;
        state
    }

    /// 收集一帧中所有文本及其矩形（旧结构/顺序断言用）。
    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    text.galley.rect.translate(text.pos.to_vec2()),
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
        // 3FUI 顺序：栏标题 → 独立文本控件 → 下方外置复制按钮。
        let _guard = serial_guard();
        let mut state = themed_state("copy-order", crate::theme::Theme::dark());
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
    fn overview_scroll_offset_persists_across_preset_rebuild() {
        let _guard = serial_guard();
        // 第一帧：取得左侧滚动区域 id/矩形。
        let mut state = many_lines_state();
        let (_ctx, _output) = render_frame(&mut state, Vec::new());
        let (scroll_id, rect) = TEST_SCROLL_TARGET
            .with(|slot| *slot.borrow())
            .expect("应记录左侧滚动区域");
        assert!(rect.height() > 50.0);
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
        let mut state = themed_state("scroll-stable", crate::theme::Theme::dark());
        render_headless(&mut state);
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
        let mut state = themed_state("selftest", crate::theme::Theme::dark());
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
        row_rects: Vec<egui::Rect>,
        row_count: usize,
        color: egui::Color32,
        font_id: egui::FontId,
        clip_rect: egui::Rect,
    }

    #[derive(Debug, Clone)]
    struct RenderedOverviewRect {
        rect: egui::Rect,
        fill: egui::Color32,
        corner_radius: egui::CornerRadius,
        clip_rect: egui::Rect,
    }

    #[derive(Debug, Clone)]
    struct RenderedOverview {
        texts: Vec<RenderedOverviewText>,
        rects: Vec<RenderedOverviewRect>,
    }

    impl RenderedOverview {
        fn rects_with_fill(&self, fill: egui::Color32) -> Vec<&RenderedOverviewRect> {
            self.rects.iter().filter(|rect| rect.fill == fill).collect()
        }

        fn editor_surfaces(&self, theme: &crate::theme::Theme) -> Vec<&RenderedOverviewRect> {
            self.rects
                .iter()
                .filter(|rect| {
                    rect.fill == theme.list_surface
                        && rect.corner_radius == theme.corner_lg()
                        && rect.rect.height() > 100.0
                })
                .collect()
        }

        fn buttons(&self) -> Vec<&RenderedOverviewRect> {
            self.rects
                .iter()
                .filter(|rect| (rect.rect.height() - OVERVIEW_COPY_BUTTON_HEIGHT).abs() <= 0.5)
                .collect()
        }

        fn text(&self, needle: &str) -> &RenderedOverviewText {
            self.texts
                .iter()
                .find(|text| text.text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{:#?}", self.texts))
        }
    }

    fn collect_rendered_overview(output: &egui::FullOutput) -> RenderedOverview {
        fn walk(
            shape: &egui::Shape,
            clip_rect: egui::Rect,
            texts: &mut Vec<RenderedOverviewText>,
            rects: &mut Vec<RenderedOverviewRect>,
        ) {
            match shape {
                egui::Shape::Text(text) => {
                    let Some(first_section) = text.galley.job.sections.first() else {
                        return;
                    };
                    let rows = text
                        .galley
                        .rows
                        .iter()
                        .map(|row| row.rect().translate(text.pos.to_vec2()))
                        .collect::<Vec<_>>();
                    let Some(first_row) = rows.first().copied() else {
                        return;
                    };
                    let color = text
                        .override_text_color
                        .unwrap_or(first_section.format.color);
                    texts.push(RenderedOverviewText {
                        text: text.galley.text().to_owned(),
                        content_rect: text.galley.rect.translate(text.pos.to_vec2()),
                        first_row_rect: first_row,
                        row_rects: rows,
                        row_count: text.galley.rows.len(),
                        color,
                        font_id: first_section.format.font_id.clone(),
                        clip_rect,
                    });
                }
                egui::Shape::Rect(rect) if rect.fill.a() > 0 => {
                    rects.push(RenderedOverviewRect {
                        rect: rect.rect,
                        fill: rect.fill,
                        corner_radius: rect.corner_radius,
                        clip_rect,
                    });
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, clip_rect, texts, rects);
                    }
                }
                _ => {}
            }
        }

        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, clipped.clip_rect, &mut texts, &mut rects);
        }
        RenderedOverview { texts, rects }
    }

    fn full_page_frame(
        ctx: &egui::Context,
        state: &mut AppState,
        width: f32,
        height: f32,
        events: Vec<egui::Event>,
    ) -> RenderedOverview {
        let theme = state.theme;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, height),
            )),
            events,
            ..egui::RawInput::default()
        };
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut output = ctx.run_ui(input, |ui| {
            ui.painter()
                .rect_filled(ui.max_rect(), egui::CornerRadius::ZERO, theme.bg);
            render(state, ui, &cmd_tx);
        });
        output.textures_delta.clear();
        collect_rendered_overview(&output)
    }

    fn render_full_page(
        theme: crate::theme::Theme,
        state: &mut AppState,
        width: f32,
        height: f32,
    ) -> RenderedOverview {
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let _warmup = full_page_frame(&ctx, state, width, height, Vec::new());
        full_page_frame(&ctx, state, width, height, Vec::new())
    }

    fn render_left_editor_headless(
        theme: crate::theme::Theme,
        lines: &[PreviewLine],
        width: f32,
        height: f32,
    ) -> RenderedOverview {
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, height),
            )),
            ..egui::RawInput::default()
        };
        let run = || {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                ui.painter()
                    .rect_filled(ui.max_rect(), egui::CornerRadius::ZERO, theme.bg);
                show_overview_lines_editor(
                    ui,
                    theme,
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height)),
                    lines,
                );
            });
            output.textures_delta.clear();
            collect_rendered_overview(&output)
        };
        let _first = run();
        run()
    }

    fn top_fill_at(frame: &RenderedOverview, point: egui::Pos2) -> egui::Color32 {
        let mut fill = egui::Color32::TRANSPARENT;
        for shape in &frame.rects {
            if shape.rect.contains(point) {
                fill = shape.fill;
            }
        }
        fill
    }

    fn assert_close(actual: f32, expected: f32, tolerance: f32, message: &str) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{message}：实际 {actual}，期望 {expected} ±{tolerance}"
        );
    }

    #[test]
    fn overview_page_uses_transparent_shell_and_independent_controls() {
        for (theme_name, theme) in [
            ("dark", crate::theme::Theme::dark()),
            ("light", crate::theme::Theme::light()),
        ] {
            let mut state = themed_state(theme_name, theme);
            let frame = render_full_page(theme, &mut state, 750.0, 618.0);
            let mut editors = frame.editor_surfaces(&theme);
            assert_eq!(
                editors.len(),
                2,
                "{theme_name} 应恰有两个独立文本控件圆角表面：{:#?}",
                frame.rects
            );
            editors.sort_by(|left, right| left.rect.left().total_cmp(&right.rect.left()));
            let left_editor = editors[0];
            let right_editor = editors[1];

            let expected_top =
                OVERVIEW_PANE_TOP_GAP + OVERVIEW_TITLE_HEIGHT + OVERVIEW_TITLE_EDITOR_GAP;
            let expected_height =
                618.0 - expected_top - OVERVIEW_EDITOR_BUTTON_GAP - OVERVIEW_COPY_BUTTON_HEIGHT;
            assert_close(left_editor.rect.left(), 0.0, 0.6, "左文本控件左缘");
            assert_close(left_editor.rect.width(), 390.0, 1.0, "左文本控件宽");
            assert_close(right_editor.rect.left(), 400.0, 1.0, "右文本控件左缘");
            assert_close(right_editor.rect.width(), 350.0, 1.0, "右文本控件宽");
            assert_close(right_editor.rect.right(), 750.0, 0.6, "右文本控件右缘");
            for editor in [left_editor, right_editor] {
                assert_close(editor.rect.top(), expected_top, 0.6, "文本控件顶");
                assert_close(editor.rect.height(), expected_height, 1.0, "文本控件高");
                assert_eq!(editor.corner_radius, theme.corner_lg());
                assert_eq!(editor.fill, theme.list_surface);
            }

            let gutter_fill = overview_line_number_gutter_fill(&theme);
            let gutters = frame.rects_with_fill(gutter_fill);
            assert_eq!(
                gutters.len(),
                1,
                "{theme_name} 只允许左文本控件有一条行号槽，右栏不得有槽：{:#?}",
                frame.rects
            );
            let gutter = gutters[0];
            assert_close(
                gutter.rect.left(),
                left_editor.rect.left(),
                0.5,
                "槽贴控件左缘",
            );
            assert_close(gutter.rect.top(), left_editor.rect.top(), 0.5, "槽贴控件顶");
            assert_close(
                gutter.rect.bottom(),
                left_editor.rect.bottom(),
                0.5,
                "槽贴控件底",
            );
            assert_close(
                gutter.rect.width(),
                OVERVIEW_LINE_NUMBER_GUTTER_WIDTH,
                0.5,
                "槽宽 29",
            );
            let expected_corners = overview_gutter_corners(&theme);
            assert_eq!(gutter.corner_radius, expected_corners);
            assert_eq!(gutter.corner_radius.ne, 0);
            assert_eq!(gutter.corner_radius.se, 0);
            assert_eq!(gutter.clip_rect, left_editor.rect);
            if theme_name == "dark" {
                assert_eq!(gutter.fill, egui::Color32::from_rgb(80, 80, 80));
                assert_eq!(left_editor.fill, egui::Color32::from_rgb(54, 54, 54));
            } else {
                assert!(
                    gutter.fill.r() < theme.list_surface.r()
                        && gutter.fill.r() > theme.list_header_separator.r(),
                    "浅色槽应为中间色：{:?}",
                    gutter.fill
                );
                assert_ne!(gutter.fill, left_editor.fill);
            }

            let mut buttons = frame.buttons();
            assert_eq!(
                buttons.len(),
                2,
                "{theme_name} 应有两个外置复制按钮：{:#?}",
                frame.rects
            );
            buttons.sort_by(|left, right| left.rect.left().total_cmp(&right.rect.left()));
            for (button, editor, label) in [
                (buttons[0], left_editor, "复制参数总览"),
                (buttons[1], right_editor, "复制命令行模板"),
            ] {
                assert_close(
                    button.rect.left(),
                    editor.rect.left(),
                    0.5,
                    "按钮左缘=控件左缘",
                );
                assert_close(
                    button.rect.right(),
                    editor.rect.right(),
                    0.5,
                    "按钮右缘=控件右缘",
                );
                assert_close(
                    button.rect.width(),
                    editor.rect.width(),
                    0.6,
                    "按钮宽=控件宽",
                );
                assert_close(
                    button.rect.top() - editor.rect.bottom(),
                    OVERVIEW_EDITOR_BUTTON_GAP,
                    0.6,
                    "控件底与按钮顶之间 10px 页底缝",
                );
                assert_eq!(button.corner_radius, theme.corner_lg());
                assert_eq!(button.fill, theme.list_surface);
                assert_eq!(button.fill.a(), 255, "按钮应为单层实色，避免二次叠加");
                let composited = theme.bg.blend(button.fill);
                assert_eq!(
                    composited, theme.list_surface,
                    "{theme_name}「{label}」应为单层 list_surface 填充"
                );
                if theme_name == "dark" {
                    assert_eq!(button.fill, egui::Color32::from_rgb(54, 54, 54));
                }
                assert_ne!(
                    composited,
                    egui::Color32::from_rgb(81, 81, 81),
                    "按钮不得在整栏大卡上二次提亮为 #515151"
                );
            }
            let list_surface_rects = frame.rects_with_fill(theme.list_surface);
            assert_eq!(
                list_surface_rects.len(),
                4,
                "{theme_name} list_surface 只应覆盖两个文本控件与两个按钮自身：{list_surface_rects:#?}"
            );

            for (title, editor) in [("参数总览", left_editor), ("命令行模板", right_editor)]
            {
                let title_text = frame.text(title);
                assert_close(
                    title_text.content_rect.center().x,
                    editor.rect.center().x,
                    1.0,
                    "标题 x 中心=对应控件中心",
                );
                assert!(title_text.content_rect.bottom() < editor.rect.top());
                for shape in list_surface_rects.iter().copied() {
                    assert!(
                        !shape.rect.intersects(title_text.content_rect),
                        "{theme_name} 标题「{title}」不应落在 list_surface 矩形内：标题 {:?}，矩形 {:?}",
                        title_text.content_rect,
                        shape.rect
                    );
                }
            }
            for button in buttons.iter().copied() {
                for shape in list_surface_rects.iter().copied() {
                    let own_button_surface = shape.rect == button.rect && shape.fill == button.fill;
                    if !own_button_surface {
                        assert!(
                            !shape.rect.intersects(button.rect),
                            "{theme_name} 按钮不应嵌在其它 list_surface 大卡中：按钮 {:?}，矩形 {:?}",
                            button.rect,
                            shape.rect
                        );
                    }
                }
            }
            // 页底采样：标题中心、编辑器/按钮间隙、两栏间隙都必须仍是页面底色。
            let left_title = frame.text("参数总览");
            assert_eq!(
                top_fill_at(&frame, left_title.content_rect.center()),
                theme.bg,
                "{theme_name} 标题背后必须是页底"
            );
            assert_eq!(
                top_fill_at(
                    &frame,
                    egui::pos2(
                        left_editor.rect.center().x,
                        left_editor.rect.bottom() + OVERVIEW_EDITOR_BUTTON_GAP * 0.5
                    )
                ),
                theme.bg,
                "{theme_name} 文本控件与按钮之间必须是 10px 页底缝"
            );
            assert_eq!(
                top_fill_at(
                    &frame,
                    egui::pos2(
                        left_editor.rect.right() + OVERVIEW_PANE_GAP * 0.5,
                        left_editor.rect.center().y
                    )
                ),
                theme.bg,
                "{theme_name} 两栏之间必须是页底"
            );
            assert_eq!(
                top_fill_at(
                    &frame,
                    egui::pos2(
                        left_editor.rect.left() + 8.0,
                        left_editor.rect.bottom() - 40.0
                    )
                ),
                gutter_fill,
                "{theme_name} 空白处整高槽应仍为槽色"
            );
            assert_eq!(
                top_fill_at(&frame, right_editor.rect.center()),
                theme.list_surface,
                "{theme_name} 右栏应只有 list_surface 文本控件表面"
            );
        }
    }

    #[test]
    fn overview_line_numbers_align_with_first_body_row_and_use_20px_rows() {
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
        let editor_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(390.0, 534.0));
        for (_theme_name, theme) in [
            ("dark", crate::theme::Theme::dark()),
            ("light", crate::theme::Theme::light()),
        ] {
            let frame = render_left_editor_headless(theme, &lines, 390.0, 534.0);
            let gutter_fill = overview_line_number_gutter_fill(&theme);
            let gutters = frame.rects_with_fill(gutter_fill);
            assert_eq!(gutters.len(), 1);
            let gutter = gutters[0];
            assert_eq!(gutter.rect, overview_gutter_rect(editor_rect, 29.0));
            assert_eq!(gutter.corner_radius, overview_gutter_corners(&theme));
            assert_close(gutter.rect.top(), editor_rect.top(), 0.5, "槽顶=控件顶");
            assert_close(
                gutter.rect.bottom(),
                editor_rect.bottom(),
                0.5,
                "槽底=控件底",
            );
            assert_eq!(frame.texts.len(), lines.len() * 2);
            for (index, line) in lines.iter().enumerate() {
                let number = frame.text(&(index + 1).to_string());
                let body = frame.text(&line.text);
                assert_eq!(number.row_count, 1);
                assert_eq!(number.color, theme.text);
                assert_eq!(
                    body.color,
                    if line.danger { theme.error } else { theme.text }
                );
                assert_eq!(number.clip_rect, editor_rect);
                assert_eq!(body.clip_rect, editor_rect);
                assert_close(
                    number.first_row_rect.center().y,
                    body.first_row_rect.center().y,
                    0.5,
                    "行号中心与首行正文中心共轴",
                );
                assert_close(
                    number.first_row_rect.bottom(),
                    body.first_row_rect.bottom(),
                    0.5,
                    "行号底线与首行正文底线共轴",
                );
                assert_close(
                    number.content_rect.center().x,
                    gutter.rect.center().x,
                    0.5,
                    "行号在槽内水平居中",
                );
                assert!(number.content_rect.left() >= gutter.rect.left() + 4.0 - 0.5);
                assert!(number.content_rect.right() <= gutter.rect.right() - 4.0 + 0.5);
                assert_close(
                    body.first_row_rect.left(),
                    editor_rect.left() + 29.0 + OVERVIEW_LINE_NUMBER_GAP,
                    0.6,
                    "正文左缘=控件左+槽宽+10",
                );
                if index == 0 {
                    assert_close(
                        body.first_row_rect.top(),
                        editor_rect.top() + OVERVIEW_EDITOR_TOP_PADDING,
                        0.6,
                        "首行有 8px 内上留白",
                    );
                    assert!(body.first_row_rect.top() > editor_rect.top() + 5.0);
                }
                if index == 1 || index == 2 {
                    assert!(body.row_count >= 2, "长项应自动换行");
                }
                for pair in body.row_rects.windows(2) {
                    assert_close(
                        pair[1].top() - pair[0].top(),
                        OVERVIEW_VISUAL_LINE_HEIGHT,
                        0.6,
                        "续行也使用 20px 视觉行距",
                    );
                }
                if index > 0 {
                    let previous = frame.text(&lines[index - 1].text);
                    assert_close(
                        body.first_row_rect.top() - previous.row_rects.last().unwrap().top(),
                        OVERVIEW_VISUAL_LINE_HEIGHT,
                        0.6,
                        "普通逻辑行间距同样为 20px，不额外加 4px",
                    );
                    assert_close(
                        body.first_row_rect.top(),
                        previous.content_rect.bottom(),
                        0.6,
                        "逻辑行紧接前一项最后视觉行",
                    );
                    assert_close(
                        number.first_row_rect.top(),
                        body.first_row_rect.top(),
                        0.5,
                        "行号与正文一起滚动",
                    );
                }
            }
        }
    }

    #[test]
    fn overview_empty_content_keeps_fixed_full_height_gutter() {
        let editor_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(390.0, 534.0));
        for (theme_name, theme) in [
            ("dark", crate::theme::Theme::dark()),
            ("light", crate::theme::Theme::light()),
        ] {
            let frame = render_left_editor_headless(theme, &[], 390.0, 534.0);
            let gutter_fill = overview_line_number_gutter_fill(&theme);
            let gutters = frame.rects_with_fill(gutter_fill);
            assert_eq!(gutters.len(), 1, "{theme_name} 空内容仍应有整高槽");
            let gutter = gutters[0];
            assert_eq!(gutter.rect, overview_gutter_rect(editor_rect, 29.0));
            assert_eq!(gutter.rect.height(), editor_rect.height());
            assert_eq!(gutter.corner_radius, overview_gutter_corners(&theme));
            assert_eq!(
                frame.text("当前预设尚未设置任何参数。").content_rect.left(),
                { editor_rect.left() + 29.0 + OVERVIEW_LINE_NUMBER_GAP }
            );
            assert!(
                !frame
                    .texts
                    .iter()
                    .any(|text| text.text.parse::<usize>().is_ok()),
                "空内容不应凭空绘制行号"
            );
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
        let theme = crate::theme::Theme::dark();
        let frame = render_left_editor_headless(theme, &lines, 390.0, 1200.0);
        let gutter = frame
            .rects_with_fill(overview_line_number_gutter_fill(&theme))
            .into_iter()
            .next()
            .expect("应绘制行号槽底");
        let number_105 = frame.text("105");
        let measured_gutter = (number_105.content_rect.width().ceil()
            + 2.0 * OVERVIEW_LINE_NUMBER_H_PADDING)
            .max(OVERVIEW_LINE_NUMBER_GUTTER_WIDTH);
        assert_close(
            gutter.rect.width(),
            measured_gutter,
            0.6,
            "槽宽按最宽行号实测",
        );
        assert!(gutter.rect.width() > OVERVIEW_LINE_NUMBER_GUTTER_WIDTH);
        assert_close(gutter.rect.height(), 1200.0, 0.5, "扩宽槽仍为整控件高度");
        assert_eq!(gutter.corner_radius, overview_gutter_corners(&theme));
        let first_body = frame.text(&lines[0].text);
        let expected_body_left = gutter.rect.right() + OVERVIEW_LINE_NUMBER_GAP;
        assert_close(
            first_body.content_rect.left(),
            expected_body_left,
            0.6,
            "正文从实测槽右+10起排",
        );
        for line in &lines {
            let body = frame.text(&line.text);
            assert_close(
                body.content_rect.left(),
                expected_body_left,
                0.6,
                "各行正文左缘统一",
            );
        }
        assert!(number_105.content_rect.right() <= gutter.rect.right() + 0.5);
    }

    #[test]
    fn overview_long_scroll_keeps_chrome_fixed_and_clips_inside_editor() {
        let _guard = serial_guard();
        let theme = crate::theme::Theme::dark();
        let mut state = many_lines_state();
        state.theme = theme;
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let lines = preset_overview_lines(&state.preset);
        let initial = full_page_frame(&ctx, &mut state, 750.0, 618.0, Vec::new());
        let (scroll_id, _rect) = TEST_SCROLL_TARGET
            .with(|slot| *slot.borrow())
            .expect("应记录左侧滚动区域");
        let editors = initial.editor_surfaces(&theme);
        assert_eq!(editors.len(), 2);
        let left_editor = editors
            .iter()
            .min_by(|left, right| left.rect.left().total_cmp(&right.rect.left()))
            .expect("应存在左文本控件")
            .rect;
        let gutter_fill = overview_line_number_gutter_fill(&theme);
        let initial_gutter = initial
            .rects_with_fill(gutter_fill)
            .into_iter()
            .next()
            .expect("应绘制固定槽")
            .rect;
        assert_eq!(initial_gutter.bottom(), left_editor.bottom());
        let first_number_before = initial.text("1").first_row_rect.top();
        let first_body_before = initial.text(&lines[0].text).first_row_rect.top();

        let events = vec![
            egui::Event::PointerMoved(left_editor.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -300.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::default(),
            },
        ];
        let _wheel_frame = full_page_frame(&ctx, &mut state, 750.0, 618.0, events);
        let mut scrolled = full_page_frame(&ctx, &mut state, 750.0, 618.0, Vec::new());
        for _ in 0..30 {
            scrolled = full_page_frame(&ctx, &mut state, 750.0, 618.0, Vec::new());
        }
        let offset = egui::scroll_area::State::load(&ctx, scroll_id)
            .map(|state| state.unclamped_offset().y)
            .unwrap_or(0.0);
        assert!(offset > 0.0, "滚轮后 offset 应大于 0，实际 {offset}");
        let scrolled_gutter = scrolled
            .rects_with_fill(gutter_fill)
            .into_iter()
            .next()
            .expect("滚动后仍应只有一条固定槽")
            .rect;
        assert_eq!(
            scrolled_gutter, initial_gutter,
            "槽 chrome 不得随内容 origin 移动"
        );
        let editors_after = scrolled.editor_surfaces(&theme);
        let left_after = editors_after
            .iter()
            .min_by(|left, right| left.rect.left().total_cmp(&right.rect.left()))
            .expect("滚动后左控件")
            .rect;
        assert_eq!(left_after, left_editor, "滚动时文本控件视口矩形不变");
        let number_shift = first_number_before - scrolled.text("1").first_row_rect.top();
        let body_shift = first_body_before - scrolled.text(&lines[0].text).first_row_rect.top();
        assert_close(number_shift, offset, 0.75, "数字随 offset 移动");
        assert_close(body_shift, offset, 0.75, "正文与数字等位移");
        assert_close(number_shift, body_shift, 0.5, "数字/正文滚动位移相等");

        let wheel_bottom = vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -100_000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::default(),
        }];
        let mut bottom = full_page_frame(&ctx, &mut state, 750.0, 618.0, Vec::new());
        for _ in 0..4 {
            bottom = full_page_frame(&ctx, &mut state, 750.0, 618.0, wheel_bottom.clone());
        }
        for _ in 0..30 {
            bottom = full_page_frame(&ctx, &mut state, 750.0, 618.0, Vec::new());
        }
        let bottom_offset = egui::scroll_area::State::load(&ctx, scroll_id)
            .map(|state| state.unclamped_offset().y)
            .unwrap_or(0.0);
        assert!(bottom_offset > offset, "应继续滚动到底部");
        let bottom_gutter = bottom
            .rects_with_fill(gutter_fill)
            .into_iter()
            .next()
            .expect("底部仍应有固定槽");
        assert_eq!(bottom_gutter.rect, initial_gutter);
        assert_eq!(bottom_gutter.corner_radius, overview_gutter_corners(&theme));
        assert!(bottom_gutter.rect.bottom() <= left_editor.bottom() + 0.5);
        assert_eq!(gutter_fill, egui::Color32::from_rgb(80, 80, 80));
        let last_line = lines.last().expect("应有多行总览");
        let last_body = bottom.text(&last_line.text);
        let last_row_bottom = last_body.row_rects.last().expect("末行应有视觉行").bottom();
        assert_close(
            last_row_bottom,
            left_editor.bottom() - OVERVIEW_EDITOR_BOTTOM_PADDING,
            1.0,
            "滚到底时末行止于控件底内 10px，不伸出圆角底",
        );
        for line in &lines {
            let body = bottom.text(&line.text);
            assert!(body.clip_rect.min.x >= left_editor.left() - 0.5);
            assert!(body.clip_rect.max.x <= left_editor.right() + 0.5);
            assert!(body.clip_rect.min.y >= left_editor.top() - 0.5);
            assert!(body.clip_rect.max.y <= left_editor.bottom() + 0.5);
        }
        let last_number = bottom.text(&lines.len().to_string());
        assert!(last_number.clip_rect.min.x >= left_editor.left() - 0.5);
        assert!(last_number.clip_rect.max.y <= left_editor.bottom() + 0.5);
    }

    #[test]
    fn overview_right_preview_is_monospace_without_gutter_and_wraps_at_20px() {
        for (theme_name, theme) in [
            ("dark", crate::theme::Theme::dark()),
            ("light", crate::theme::Theme::light()),
        ] {
            let mut state = themed_state(&format!("preview-{theme_name}"), theme);
            state.preset.custom_full_command = "ffmpeg -hide_banner -y -i <输入文件> -vf eq=brightness=0.1:contrast=1.1:saturation=1.1:gamma=1.05 -frames:v 999999 -q:v 2 <输出文件>".to_owned();
            let command = preset_command_preview(&state.preset);
            let frame = render_full_page(theme, &mut state, 750.0, 618.0);
            let mut editors = frame.editor_surfaces(&theme);
            editors.sort_by(|left, right| left.rect.left().total_cmp(&right.rect.left()));
            let right_editor = editors[1].rect;
            let preview = frame.text(&command);
            assert_eq!(preview.font_id.family, egui::FontFamily::Monospace);
            assert_close(
                preview.first_row_rect.left(),
                right_editor.left() + OVERVIEW_EDITOR_LEFT_PADDING,
                0.6,
                "右栏首行左内 10px",
            );
            assert_close(
                preview.first_row_rect.top(),
                right_editor.top() + OVERVIEW_EDITOR_TOP_PADDING,
                0.6,
                "右栏首行上内 8px",
            );
            for pair in preview.row_rects.windows(2) {
                assert_close(
                    pair[1].top() - pair[0].top(),
                    OVERVIEW_VISUAL_LINE_HEIGHT,
                    0.6,
                    "右栏自动换行也统一 20px 视觉行距",
                );
            }
            assert!(
                preview.row_count >= 2,
                "{theme_name} 350 宽右栏应自动换行：文本宽 {}，字体 {:?}",
                preview.content_rect.width(),
                preview.font_id
            );
            assert_eq!(
                frame
                    .rects_with_fill(overview_line_number_gutter_fill(&theme))
                    .len(),
                1
            );
            assert!(
                !frame
                    .texts
                    .iter()
                    .any(|text| text.clip_rect.center().x > right_editor.left()
                        && text.text.parse::<usize>().is_ok()),
                "右栏不得绘制行号"
            );
        }
    }

    #[test]
    fn overview_narrow_pages_do_not_overflow_horizontally() {
        let _guard = serial_guard();
        for width in [600.0_f32, 420.0, 360.0] {
            let theme = crate::theme::Theme::dark();
            let mut state = themed_state(&format!("narrow-{}", width as u32), theme);
            let frame = render_full_page(theme, &mut state, width, 618.0);
            let mut editors = frame.editor_surfaces(&theme);
            assert_eq!(editors.len(), 2, "窄窗 {width} 仍应有两个文本控件");
            editors.sort_by(|left, right| left.rect.left().total_cmp(&right.rect.left()));
            let left_editor = editors[0].rect;
            let right_editor = editors[1].rect;
            assert!(left_editor.left() >= -0.5);
            assert!(left_editor.right() < right_editor.left());
            assert!(right_editor.right() <= width + 0.5);
            assert!(right_editor.width() > 40.0);
            for shape in &frame.rects {
                assert!(
                    shape.rect.left() >= -0.5 && shape.rect.right() <= width + 0.5,
                    "窄窗 {width} 矩形越界：{:?}",
                    shape.rect
                );
            }
            for text in &frame.texts {
                assert!(
                    text.content_rect.left() >= -0.5 && text.content_rect.right() <= width + 0.5,
                    "窄窗 {width} 文本「{}」越界：{:?}",
                    text.text,
                    text.content_rect
                );
            }
            let gutter = frame
                .rects_with_fill(overview_line_number_gutter_fill(&theme))
                .into_iter()
                .next()
                .expect("窄窗仍应保留左槽");
            assert_close(gutter.rect.left(), left_editor.left(), 0.5, "窄窗槽贴左");
            assert_close(
                gutter.rect.bottom(),
                left_editor.bottom(),
                0.5,
                "窄窗槽整高",
            );
            assert!(gutter.rect.right() < left_editor.right());
        }
    }
}
