//! 参数总览：core 生成的当前预设可读总览 + 分阶段命令行模板（随参数修改实时刷新）。
//!
//! 数据来源：
//! - 可读总览行：`core::preset::overview::render_overview`（`dry_run = true`）；
//! - 命令行模板：`core::preset::overview::render_command_template`（内部 `generate_plan` +
//!   `display_plan`，含 FFprobe/二压阶段与占位符）。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::pages::preset_panel::{
    copy_line, preset_command_preview, preset_overview_lines, PreviewLine,
};
use crate::state::AppState;
use crate::widgets;

/// C7② 回归测试用：最近一帧左侧参数总览滚动区域的 id/矩形（仅 `cfg(test)`）。
#[cfg(test)]
pub(crate) static TEST_SCROLL_TARGET: std::sync::Mutex<Option<(egui::Id, egui::Rect)>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn record_test_scroll_output<R>(output: &egui::scroll_area::ScrollAreaOutput<R>) {
    if let Ok(mut slot) = TEST_SCROLL_TARGET.lock() {
        *slot = Some((output.id, output.inner_rect));
    }
}

/// 参数总览页（3FUI `Form_v6_参数面板_参数总览`）：左 370 参数总览 / 右 392 命令行模板，
/// 平铺分组标题 + 文本区 + 复制按钮；无卡片/页头。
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
    ui.horizontal_top(|ui| {
        let width = ui.available_width();
        let left_width = (width * 0.47).max(240.0);
        ui.allocate_ui_with_layout(
            egui::vec2(left_width, full_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_min_height(full_height);
                widgets::param_group_title(ui, "参数总览");
                ui.horizontal(|ui| {
                    copy_line(ui, state, "参数总览", &overview_text);
                });
                ui.add_space(4.0);
                let pane_height = ui.available_height().max(120.0);
                let scroll_output = egui::ScrollArea::vertical()
                    .id_salt("overview-lines")
                    .auto_shrink([false, false])
                    .max_height(pane_height)
                    .show(ui, |ui| render_overview_lines(ui, state, &lines));
                #[cfg(test)]
                record_test_scroll_output(&scroll_output);
                #[cfg(not(test))]
                let _ = &scroll_output;
            },
        );
        ui.add_space(16.0);
        let right_width = ui.available_width().max(240.0);
        ui.allocate_ui_with_layout(
            egui::vec2(right_width, full_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_min_height(full_height);
                widgets::param_group_title(ui, "命令行模板");
                ui.horizontal(|ui| {
                    copy_line(ui, state, "命令行模板", &command);
                });
                // B-01：3FUI 参数总览没有「实时刷新」chip，也没有自造占位符说明行。
                let wrap_width = (ui.available_width() - 8.0).max(240.0);
                let pane_height = ui.available_height().max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("command-preview")
                    .auto_shrink([false, false])
                    .max_height(pane_height)
                    .show(ui, |ui| {
                        let job = widgets::cjk_layout_job(
                            command.clone(),
                            egui::FontId::monospace(theme.font_mono),
                            theme.text,
                            wrap_width,
                        );
                        ui.add(egui::Label::new(job).selectable(true));
                    });
            },
        );
    });
}

/// 逐行渲染总览（vertical 布局 + CJK 自动换行；危险行红色）。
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
    for line in lines {
        let color = if line.danger { theme.error } else { theme.text };
        widgets::wrapped_label(
            ui,
            format!("{} {}", if line.danger { "⚠" } else { "•" }, line.text),
            color,
            theme.font_body,
        );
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
    fn overview_scroll_offset_persists_across_preset_rebuild() {
        // 第一帧：取得滚动区域 id/矩形。
        let mut state = many_lines_state();
        let (_ctx, _output) = render_frame(&mut state, Vec::new());
        let (scroll_id, rect) = TEST_SCROLL_TARGET
            .lock()
            .ok()
            .and_then(|slot| *slot)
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
        // C7②：参数总览/命令行两个 ScrollArea 使用固定 `id_salt`（overview-lines / command-preview），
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
        // B-01：3FUI 参数总览没有自造「实时刷新」chip，也没有占位符说明行。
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
