//! 解码设置：硬件解码方式、解码线程、硬件输出格式与硬件参数。
//!
//! 逐字对齐 3FUI 6.5.2 `Form_v6_参数面板_解码参数`：四个分组标题/说明使用
//! `HCL_解码器标题`、`HCL_CPU解码线程数说明`、`HCL_解码数据格式标题`、
//! `HCL_硬件解码设备标题` 原文，三个下拉框均为可编辑下拉(`Editable = True`)，
//! 候选表与顺序按 Designer 原样。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;

/// `-hwaccel` 候选（3FUI `MCB_硬件加速解码方式.Items`，Designer:347-356，逐字且顺序一致）。
const HWACCEL_OPTIONS: &[&str] = &[
    "", "d3d11va", "d3d12va", "cuda", "qsv", "amf", "vulkan", "dxva2", "vaapi", "opencl",
];

/// `-hwaccel_output_format` 候选（3FUI `MCB_硬件解码输出格式.Items`，Designer:227-232）。
const HWACCEL_OUTPUT_FORMATS: &[&str] = &["", "nv12", "yuv420p", "p010", "d3d11", "cuda"];

/// 硬件解码设备参数名候选（3FUI `MCB_硬件解码设备参数名.Items`，Designer:167-170）。
const HWACCEL_PARAM_NAMES: &[&str] = &["", "-hwaccel_device", "-init_hw_device", "-qsv_device"];

/// 分组标题 / 说明（Designer:395、resx `HCL_硬件加速解码说明.Text`、:316、:271、:257、:196）。
///
/// 文案按语义重写：不复刻上游的调侃句，只保留“不确定就别选、
/// 选错可能跑不起来”的操作提示。
const TITLE_DECODER: &str = "解码器";
const NOTE_DECODER: &str =
    "不确定用途时保持默认即可；随意选择可能导致无法运行，请先确认本机 ffmpeg 与该硬件组合受支持";
const NOTE_HWACCEL: &str = "不选 = CPU，cuda = NVIDIA，qsv = Intel，amf = AMD";
const TITLE_THREADS: &str = "CPU 解码线程数";
const NOTE_THREADS: &str = "不一定有效，通常没必要指定";
const TITLE_OUTPUT_FORMAT: &str = "解码数据格式";
const NOTE_OUTPUT_FORMAT: &str = "编解码都是 CPU 不需要考虑，通常没必要指定";
const NOTE_OUTPUT_FORMAT_HINT: &str = "比如 I卡解码 + N卡编码 这样的情况，或者是 GPU 专属流程";
const TITLE_HW_DEVICE: &str = "硬件加速解码设备";
const NOTE_HW_DEVICE: &str = "如果安装了多张同品牌显卡可以指定卡";
const BUTTON_GPU_INDEX: &str = "查看当前系统的显卡索引";

/// 3FUI `MB_查看当前系统的显卡索引` 按钮宽（Designer 220×32）。
const GPU_INDEX_BUTTON_WIDTH: f32 = 220.0;

/// 3FUI `MCB_硬件加速解码方式` 宽 150。
const HWACCEL_COMBO_WIDTH: f32 = 150.0;
/// 3FUI `MTB_CPU解码线程数` 宽 100。
const HWACCEL_THREADS_WIDTH: f32 = 100.0;
/// 3FUI `MCB_硬件解码输出格式` / `MCB_硬件解码设备参数名` / `MTB_硬件解码设备参数值` 宽 220。
const HWACCEL_DETAIL_WIDTH: f32 = 220.0;

/// 测试用：显卡索引按钮矩形（宽度断言）。
#[cfg(test)]
pub(crate) static TEST_GPU_INDEX_BUTTON_RECT: std::sync::Mutex<Option<egui::Rect>> =
    std::sync::Mutex::new(None);

/// 3FUI `HCL_*` 分组标题（标题 + 小号说明）。
fn group_heading(ui: &mut egui::Ui, title: &str, note: &str) {
    let _ = widgets::inline_title_description(ui, title, note);
}

/// 字符串候选转 `editable_combo` 需要的 `Vec<String>`。
fn combo_options(options: &[&str]) -> Vec<String> {
    options.iter().map(|value| (*value).to_owned()).collect()
}

/// 解码设置页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-decode", |ui| {
        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_DECODER, NOTE_DECODER);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                for (text, color) in [
                    ("不选 = ", theme.text_description),
                    ("CPU", theme.error),
                    ("，", theme.text_description),
                    ("cuda = ", theme.text_description),
                    ("NVIDIA", theme.running),
                    ("，", theme.text_description),
                    ("qsv = ", theme.text_description),
                    ("Intel", theme.completed),
                    ("，", theme.text_description),
                    ("amf = ", theme.text_description),
                    ("AMD", theme.error),
                ] {
                    ui.label(egui::RichText::new(text).size(theme.font_body).color(color));
                }
            })
            .response
            .on_hover_text(NOTE_HWACCEL);
            ui.add_space(2.0);
            let hwaccel_options = combo_options(HWACCEL_OPTIONS);
            if widgets::editable_combo(
                ui,
                "decode-hwaccel",
                &mut state.preset.decode_decoder,
                &hwaccel_options,
                HWACCEL_COMBO_WIDTH,
                "-hwaccel",
            )
            .changed()
            {
                state.preset_modified = true;
            }

            group_heading(ui, TITLE_THREADS, NOTE_THREADS);
            widgets::text_field(
                ui,
                "decode-threads",
                &mut state.preset.decode_cpu_threads,
                "-threads",
                HWACCEL_THREADS_WIDTH,
            );

            group_heading(ui, TITLE_OUTPUT_FORMAT, NOTE_OUTPUT_FORMAT);
            widgets::wrapped_label(
                ui,
                NOTE_OUTPUT_FORMAT_HINT,
                theme.text_secondary,
                theme.font_small,
            );
            ui.add_space(4.0);
            let output_format_options = combo_options(HWACCEL_OUTPUT_FORMATS);
            if widgets::editable_combo(
                ui,
                "decode-data-format",
                &mut state.preset.decode_data_format,
                &output_format_options,
                HWACCEL_DETAIL_WIDTH,
                "-hwaccel_output_format",
            )
            .changed()
            {
                state.preset_modified = true;
            }

            group_heading(ui, TITLE_HW_DEVICE, NOTE_HW_DEVICE);
            let param_name_options = combo_options(HWACCEL_PARAM_NAMES);
            if widgets::editable_combo(
                ui,
                "decode-hw-param-name",
                &mut state.preset.decode_hw_param_name,
                &param_name_options,
                HWACCEL_DETAIL_WIDTH,
                "选择参数",
            )
            .changed()
            {
                state.preset_modified = true;
            }
            ui.add_space(4.0);
            widgets::text_field(
                ui,
                "decode-hw-param-value",
                &mut state.preset.decode_hw_param_value,
                "?",
                HWACCEL_DETAIL_WIDTH,
            );

            ui.add_space(8.0);
            let gpu_button = widgets::toolbar_button(ui, BUTTON_GPU_INDEX, GPU_INDEX_BUTTON_WIDTH);
            #[cfg(test)]
            if crate::layout_probe::is_enabled()
                && let Ok(mut slot) = TEST_GPU_INDEX_BUTTON_RECT.lock()
            {
                *slot = Some(gpu_button.rect);
            }
            if gpu_button.clicked() {
                let hwaccels = state
                    .capabilities
                    .as_ref()
                    .map(|capabilities| {
                        let mut list: Vec<&str> =
                            capabilities.hwaccels.iter().map(String::as_str).collect();
                        list.sort_unstable();
                        list.join(", ")
                    })
                    .unwrap_or_else(|| "（ffmpeg 能力探测未完成）".to_owned());
                state.info(format!("本机 ffmpeg 支持的硬件加速方式：{hwaccels}"));
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    #[test]
    fn hwaccel_options_match_3fui_designer_order() {
        assert_eq!(
            HWACCEL_OPTIONS,
            [
                "", "d3d11va", "d3d12va", "cuda", "qsv", "amf", "vulkan", "dxva2", "vaapi",
                "opencl",
            ]
        );
    }

    #[test]
    fn hwaccel_output_formats_match_3fui_designer() {
        assert_eq!(
            HWACCEL_OUTPUT_FORMATS,
            ["", "nv12", "yuv420p", "p010", "d3d11", "cuda"]
        );
    }

    #[test]
    fn hwaccel_param_names_match_3fui_designer() {
        assert_eq!(
            HWACCEL_PARAM_NAMES,
            ["", "-hwaccel_device", "-init_hw_device", "-qsv_device"]
        );
    }

    #[test]
    fn group_texts_cover_3fui_sections_without_upstream_mockery() {
        assert_eq!(TITLE_DECODER, "解码器");
        // 说明文案中性化，不复刻上游调侃句。
        assert!(NOTE_DECODER.contains("保持默认"));
        assert!(NOTE_DECODER.contains("无法运行"));
        for banned in ["总有人", "死磕", "非要选"] {
            assert!(
                !NOTE_DECODER.contains(banned),
                "解码页说明不应复刻上游调侃措辞「{banned}」"
            );
        }
        assert_eq!(
            NOTE_HWACCEL,
            "不选 = CPU，cuda = NVIDIA，qsv = Intel，amf = AMD"
        );
        assert_eq!(TITLE_THREADS, "CPU 解码线程数");
        assert_eq!(NOTE_THREADS, "不一定有效，通常没必要指定");
        assert_eq!(TITLE_OUTPUT_FORMAT, "解码数据格式");
        assert_eq!(
            NOTE_OUTPUT_FORMAT,
            "编解码都是 CPU 不需要考虑，通常没必要指定"
        );
        assert_eq!(
            NOTE_OUTPUT_FORMAT_HINT,
            "比如 I卡解码 + N卡编码 这样的情况，或者是 GPU 专属流程"
        );
        assert_eq!(TITLE_HW_DEVICE, "硬件加速解码设备");
        assert_eq!(NOTE_HW_DEVICE, "如果安装了多张同品牌显卡可以指定卡");
        assert_eq!(BUTTON_GPU_INDEX, "查看当前系统的显卡索引");
    }

    /// 收集一帧中文本及其矩形（结构/行断言用）。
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

    /// 串行化共享静态槽位的布局用例（cargo 测试默认并行，多个 render 会互相覆盖）。
    fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 一帧的解码页探针：文本位置 + 控件记录。
    struct DecodeProbe {
        rects: Vec<(String, egui::Rect)>,
        records: Vec<crate::layout_probe::ControlRecord>,
    }

    /// 无头渲染两帧，返回文本矩形与探针记录。
    fn render_probe() -> DecodeProbe {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-decode-layout-test")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let _probe = crate::layout_probe::enable();
        let mut probe = DecodeProbe {
            rects: Vec::new(),
            records: Vec::new(),
        };
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| render(&mut state, ui, &cmd_tx));
            probe.rects = collect_text_rects(&output);
            probe.records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        probe
    }

    #[test]
    fn decode_control_widths_match_3fui_668() {
        let _guard = serial_guard();
        // 3FUI 6.6.8 Designer：-hwaccel 150、-threads 100、其余硬件参数 220、
        // 「查看当前系统的显卡索引」按钮 220×32。
        assert_eq!(
            (
                HWACCEL_COMBO_WIDTH,
                HWACCEL_THREADS_WIDTH,
                HWACCEL_DETAIL_WIDTH,
                GPU_INDEX_BUTTON_WIDTH
            ),
            (150.0, 100.0, 220.0, 220.0)
        );
        let probe = render_probe();
        let records = &probe.records;
        let control = |kind: &'static str, needle: &str| -> egui::Rect {
            records
                .iter()
                .find(|record| record.kind == kind && record.label.contains(needle))
                .map(|record| record.rect)
                .unwrap_or_else(|| {
                    panic!(
                        "缺少控件「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        let hwaccel = control(crate::layout_probe::KIND_EDITABLE_COMBO, "decode-hwaccel");
        let threads = control(crate::layout_probe::KIND_TEXT_FIELD, "decode-threads");
        let output_format = control(
            crate::layout_probe::KIND_EDITABLE_COMBO,
            "decode-data-format",
        );
        let param_name = control(
            crate::layout_probe::KIND_EDITABLE_COMBO,
            "decode-hw-param-name",
        );
        let param_value = control(
            crate::layout_probe::KIND_TEXT_FIELD,
            "decode-hw-param-value",
        );
        for (label, rect, expected) in [
            ("-hwaccel", hwaccel, HWACCEL_COMBO_WIDTH),
            ("-threads", threads, HWACCEL_THREADS_WIDTH),
            (
                "-hwaccel_output_format",
                output_format,
                HWACCEL_DETAIL_WIDTH,
            ),
            ("参数名", param_name, HWACCEL_DETAIL_WIDTH),
            ("参数值", param_value, HWACCEL_DETAIL_WIDTH),
        ] {
            assert!(
                (rect.width() - expected).abs() < 2.5,
                "{label} 宽度应为 {expected}，实际 {}",
                rect.width()
            );
        }
        let button = TEST_GPU_INDEX_BUTTON_RECT
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .expect("应记录显卡索引按钮");
        assert!(
            (button.width() - GPU_INDEX_BUTTON_WIDTH).abs() < 1.0,
            "显卡索引按钮宽应为 220，实际 {}",
            button.width()
        );
    }

    #[test]
    fn decode_page_order_matches_3fui_668() {
        let _guard = serial_guard();
        let probe = render_probe();
        let texts: Vec<&str> = probe.rects.iter().map(|(text, _)| text.as_str()).collect();
        let pos = |needle: &str| -> usize {
            texts
                .iter()
                .position(|text| *text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        let order = [
            "解码器",
            "CPU 解码线程数",
            "解码数据格式",
            "硬件加速解码设备",
            "查看当前系统的显卡索引",
        ];
        for pair in order.windows(2) {
            assert!(
                pos(pair[0]) < pos(pair[1]),
                "顺序应为「{}」在「{}」之前",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn renders_decode_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-decode-ui-test")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
    }
}
