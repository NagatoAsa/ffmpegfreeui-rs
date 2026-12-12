//! 解码设置：硬件解码方式、解码线程、硬件输出格式与硬件参数。
//!
//! 逐字对齐 3FUI 6.5.2 `Form_v6_参数面板_解码参数`：四个分组标题/说明使用
//! `HCL_解码器标题`、`HCL_CPU解码线程数说明`、`HCL_解码数据格式标题`、
//! `HCL_硬件解码设备标题` 原文，三个下拉框均为可编辑下拉（`Editable = True`），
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
const TITLE_DECODER: &str = "解码器";
const NOTE_DECODER: &str = "本页如果不知道选什么就不要选   总有人他非要选然后跑不起来还死磕";
const NOTE_HWACCEL: &str = "不选 = CPU，cuda = NVIDIA，qsv = Intel，amf = AMD";
const TITLE_THREADS: &str = "CPU 解码线程数";
const NOTE_THREADS: &str = "不一定有效，通常没必要指定";
const TITLE_OUTPUT_FORMAT: &str = "解码数据格式";
const NOTE_OUTPUT_FORMAT: &str = "编解码都是 CPU 不需要考虑，通常没必要指定";
const NOTE_OUTPUT_FORMAT_HINT: &str = "比如 I卡解码 + N卡编码 这样的情况，或者是 GPU 专属流程";
const TITLE_HW_DEVICE: &str = "硬件加速解码设备";
const NOTE_HW_DEVICE: &str = "如果安装了多张同品牌显卡可以指定卡";
const BUTTON_GPU_INDEX: &str = "查看当前系统的显卡索引";

/// 3FUI `HCL_*` 分组标题（标题 + 小号说明）。
fn group_heading(ui: &mut egui::Ui, title: &str, note: &str) {
    let theme = crate::theme::current(ui.ctx());
    let _ = widgets::param_group_title(ui, title);
    if !note.is_empty() {
        widgets::wrapped_label(ui, note, theme.text_secondary, theme.font_small);
    }
}

/// 字符串候选转 `editable_combo` 需要的 `Vec<String>`。
fn combo_options(options: &[&str]) -> Vec<String> {
    options.iter().map(|value| (*value).to_owned()).collect()
}

/// 解码设置页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-decode", |ui| {
        widgets::param_page_title(ui, "解码设置", "");

        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_DECODER, NOTE_DECODER);
            widgets::wrapped_label(ui, NOTE_HWACCEL, theme.text_secondary, theme.font_small);
            ui.add_space(4.0);
            let hwaccel_options = combo_options(HWACCEL_OPTIONS);
            if widgets::editable_combo(
                ui,
                "decode-hwaccel",
                &mut state.preset.decode_decoder,
                &hwaccel_options,
                150.0,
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
                100.0,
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
                220.0,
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
                220.0,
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
                220.0,
            );

            ui.add_space(8.0);
            if widgets::secondary_button(ui, BUTTON_GPU_INDEX).clicked() {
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
    fn group_texts_match_3fui_designer() {
        assert_eq!(TITLE_DECODER, "解码器");
        assert!(NOTE_DECODER.contains("本页如果不知道选什么就不要选"));
        assert!(NOTE_DECODER.contains("总有人他非要选然后跑不起来还死磕"));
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
