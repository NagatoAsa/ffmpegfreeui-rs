//! 视频参数 | 画面帧：分辨率、帧率、插帧与滤镜按钮组。
//!
//! 逐项对齐 3FUI 6.6.8 `Form_v6_参数面板_画面帧.Designer.vb` / `.vb`（C13/C16）：
//! - 分辨率/帧率均为可编辑下拉（3FUI `ModernComboBox.Editable = True`）；
//! - 缩放滤镜与缩放算法的候选表随滤镜切换（CPU / CUDA 两套）；
//! - 页面顺序：分辨率 → 帧率（强调帧率模式 → 指定帧率）→ 插帧按钮行
//!   （CPU 简易插帧 → NV FRUC 插帧 → 抽帧设置）→ 增强（三行按钮）→ 内容（烧录字幕）；
//! - 常驻标签使用上游 `PrefixText` 语义（缩放滤镜 / 宽度 / 高度 / 算法 /
//!   强调帧率模式 / 指定帧率），不依赖水印；
//! - 不渲染 3FUI 不存在的页头说明、配置状态标记与按钮 tooltip（B-40）。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;
use crate::widgets::RowLabel;

use super::filters_dialogs::{self, FilterDialogKind};

/// 帧率模式下拉显示文本（3FUI `MCB_强调帧率模式` 的 Items）。
const FRAME_RATE_MODE_CFR: &str = "固定帧率 CFR";
const FRAME_RATE_MODE_VFR: &str = "动态帧率 VFR";

/// 3FUI `MCB_直接指定分辨率` 候选（Designer:934-939；可编辑，无空项）。
const RESOLUTION_OPTIONS: &[&str] = &[
    "1024x576",
    "1280x720",
    "1600x900",
    "1920x1080",
    "2560x1440",
    "3840x2160",
];

/// 3FUI `MCB_直接指定帧率` 候选（Designer:536-546；可编辑，首项为空）。
const FRAME_RATE_OPTIONS: &[&str] = &[
    "", "15", "23.97", "24", "25", "30", "50", "59.94", "60", "90", "120",
];

/// 3FUI `MCB_宽度缩放` 候选（Designer:789-792）。
const AUTO_WIDTH_OPTIONS: &[&str] = &["", "iw", "iw/2", "iw*2"];

/// 3FUI `MCB_高度缩放` 候选（Designer:748-751）。
const AUTO_HEIGHT_OPTIONS: &[&str] = &["", "ih", "ih/2", "ih*2"];

/// 3FUI `MCB_指定缩放滤镜` 显示文本 → 预设值。
const SCALE_FILTER_CPU: &str = "默认 CPU scale";
const SCALE_FILTER_CUDA: &str = "NVIDIA 专用 scale_cuda";
/// 3FUI `MCB_指定缩放滤镜` 的 Items（Designer:850-852）。
const SCALE_FILTER_ITEMS: &[&str] = &["", SCALE_FILTER_CPU, SCALE_FILTER_CUDA];

/// 3FUI `CPU缩放算法列表`（`Form_v6_参数面板_画面帧.vb:6-9`，首项为空表示不指定）。
const CPU_SCALE_ALGORITHMS: &[&str] = &[
    "",
    "lanczos",
    "bilinear",
    "fast_bilinear",
    "bicubic",
    "neighbor",
    "area",
    "bicublin",
    "gauss",
    "sinc",
    "spline",
];

/// 3FUI `CUDA缩放算法列表`（`.vb:10-12`，首项为空表示不指定）。
const CUDA_SCALE_ALGORITHMS: &[&str] = &["", "lanczos", "bilinear", "nearest", "bicubic"];

/// 插帧按钮行（3FUI 6.6.8 顺序：CPU 简易插帧 → NV FRUC 插帧 → 抽帧设置；C16）。
const INTERP_BUTTONS: [(&str, FilterDialogKind); 3] = [
    ("CPU 简易插帧", FilterDialogKind::Interp),
    ("NV FRUC 插帧", FilterDialogKind::Fruc),
    ("抽帧设置", FilterDialogKind::FrameExtract),
];

/// 「增强」组三行（3FUI 6.6.8 顺序；C16）：
/// 传统降噪 → 着色器超分；传统锐化 → 动态模糊 → 胶片颗粒；
/// 扫描方式 → 画面翻转 → 平滑断层。
const ENHANCE_BUTTON_ROWS: [&[(&str, FilterDialogKind)]; 3] = [
    &[
        ("传统降噪", FilterDialogKind::Denoise),
        ("着色器超分", FilterDialogKind::Superres),
    ],
    &[
        ("传统锐化", FilterDialogKind::Sharpen),
        ("动态模糊", FilterDialogKind::MotionBlur),
        ("胶片颗粒", FilterDialogKind::Grain),
    ],
    &[
        ("扫描方式", FilterDialogKind::Interlace),
        ("画面翻转", FilterDialogKind::Flip),
        ("平滑断层", FilterDialogKind::Deband),
    ],
];

/// 「内容」组（3FUI 6.6.8：内容组只剩烧录字幕；C16）。
const CONTENT_BUTTON_ROWS: [&[(&str, FilterDialogKind)]; 1] =
    [&[("烧录字幕", FilterDialogKind::BurnSubtitles)]];

/// 预设值 → 3FUI 下拉显示文本。
fn frame_rate_mode_display(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "cfr" => FRAME_RATE_MODE_CFR,
        "vfr" => FRAME_RATE_MODE_VFR,
        _ => "",
    }
}

/// 3FUI 下拉显示文本 → 预设值（3FUI `预设区段_画面帧_v6.vb` 存 cfr/vfr）。
fn frame_rate_mode_value(display: &str) -> &'static str {
    match display {
        FRAME_RATE_MODE_CFR => "cfr",
        FRAME_RATE_MODE_VFR => "vfr",
        _ => "",
    }
}

/// 预设值 → 3FUI `MCB_指定缩放滤镜` 显示文本（未知/空值显示为空项）。
fn scale_filter_display(value: &str) -> &'static str {
    match value.trim().to_ascii_lowercase().as_str() {
        "scale" => SCALE_FILTER_CPU,
        "scale_cuda" => SCALE_FILTER_CUDA,
        _ => "",
    }
}

/// 3FUI `MCB_指定缩放滤镜` 显示文本 → 预设值（core 只识别 scale / scale_cuda）。
fn scale_filter_value(display: &str) -> &'static str {
    match display {
        SCALE_FILTER_CPU => "scale",
        SCALE_FILTER_CUDA => "scale_cuda",
        _ => "",
    }
}

/// 3FUI `更新缩放滤镜交互`：滤镜 → 算法候选列表（`.vb:34-38`）。
fn scale_algorithm_options(filter: &str) -> &'static [&'static str] {
    if filter.trim().eq_ignore_ascii_case("scale_cuda") {
        CUDA_SCALE_ALGORITHMS
    } else {
        CPU_SCALE_ALGORITHMS
    }
}

/// 当前算法是否仍在候选列表中（`.vb:41`，大小写不敏感）。
fn scale_algorithm_supported(filter: &str, algorithm: &str) -> bool {
    scale_algorithm_options(filter)
        .iter()
        .any(|option| option.eq_ignore_ascii_case(algorithm))
}

/// `.vb:41-46`：切换滤镜后保留仍受支持的算法文本，否则清空。
fn reconcile_scale_algorithm(filter: &str, algorithm: &str) -> String {
    if scale_algorithm_supported(filter, algorithm) {
        algorithm.to_owned()
    } else {
        String::new()
    }
}

fn owned(options: &[&str]) -> Vec<String> {
    options.iter().map(|value| (*value).to_owned()).collect()
}

/// 3FUI 说明文字的弱化显示（HCL_* HtmlColorLabel 的移植形态）。
fn note(ui: &mut egui::Ui, theme: crate::theme::Theme, text: &str) {
    widgets::wrapped_label(ui, text, theme.text_weak, theme.font_small);
}

/// 带 3FUI `ToolTipText` 原文的说明文字。
fn note_with_tooltip(ui: &mut egui::Ui, theme: crate::theme::Theme, text: &str, tooltip: &str) {
    widgets::wrapped_label(ui, text, theme.text_weak, theme.font_small).on_hover_text(tooltip);
}

/// 一个滤镜按钮组（3FUI `HCL_画面增强标题` / `HCL_画面内容标题` + 多行按钮）。
fn filter_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    theme: crate::theme::Theme,
    title: &str,
    subtitle: &str,
    button_rows: &[&[(&str, FilterDialogKind)]],
) {
    widgets::param_flat_card(ui, |ui| {
        widgets::param_group_title(ui, title);
        note(ui, theme, subtitle);
        ui.add_space(4.0);
        for row in button_rows {
            ui.horizontal_wrapped(|ui| {
                for (label, kind) in *row {
                    if widgets::toolbar_button(ui, label, 150.0).clicked() {
                        filters_dialogs::open(state, *kind);
                    }
                }
            });
        }
    });
}

/// 画面帧页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-frame", |ui| {
        // ---- 分辨率 ----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "分辨率");
            note(ui, theme, "推荐在滤镜里单独缩放");

            widgets::labeled_row(ui, RowLabel::new("直接指定"), |ui| {
                let mut value = state.preset.video_resolution.clone();
                let options = owned(RESOLUTION_OPTIONS);
                let response = widgets::editable_combo(
                    ui,
                    "video-resolution",
                    &mut value,
                    &options,
                    240.0,
                    "如 1920x1080",
                );
                if response.changed() {
                    state.preset.video_resolution = value;
                    state.preset_modified = true;
                }
            });
            note_with_tooltip(
                ui,
                theme,
                "批量任务通常不使用直接指定的方式",
                "同时设置直接指定分辨率与滤镜缩放时，滤镜链可能重复缩放；批量任务通常二者只用一种。",
            );

            ui.separator();

            widgets::labeled_row(ui, RowLabel::new("缩放滤镜"), |ui| {
                let mut display =
                    scale_filter_display(&state.preset.video_resolution_auto_scale_filter)
                        .to_owned();
                let response = widgets::combo_field(
                    ui,
                    "scale-filter",
                    &mut display,
                    SCALE_FILTER_ITEMS,
                    260.0,
                    None,
                );
                if response.changed() {
                    let filter = scale_filter_value(&display).to_owned();
                    let algorithm = reconcile_scale_algorithm(
                        &filter,
                        &state.preset.video_resolution_auto_scale_algorithm,
                    );
                    state.preset.video_resolution_auto_scale_filter = filter;
                    state.preset.video_resolution_auto_scale_algorithm = algorithm;
                    state.preset_modified = true;
                }
            });
            note_with_tooltip(
                ui,
                theme,
                "更推荐在这里用滤镜缩放",
                "宽度和高度可以只填一个，另一个按原视频比例自动缩放；不选滤镜时使用 CPU scale，scale_cuda 需要对应硬件与滤镜链支持。",
            );

            ui.separator();

            widgets::labeled_row(ui, RowLabel::new("宽度"), |ui| {
                let mut value = state.preset.video_resolution_auto_width.clone();
                let options = owned(AUTO_WIDTH_OPTIONS);
                let response = widgets::editable_combo(
                    ui,
                    "resolution-auto-width",
                    &mut value,
                    &options,
                    200.0,
                    "如 iw",
                );
                if response.changed() {
                    state.preset.video_resolution_auto_width = value;
                    state.preset_modified = true;
                }
            });
            widgets::labeled_row(ui, RowLabel::new("高度"), |ui| {
                let mut value = state.preset.video_resolution_auto_height.clone();
                let options = owned(AUTO_HEIGHT_OPTIONS);
                let response = widgets::editable_combo(
                    ui,
                    "resolution-auto-height",
                    &mut value,
                    &options,
                    200.0,
                    "如 ih",
                );
                if response.changed() {
                    state.preset.video_resolution_auto_height = value;
                    state.preset_modified = true;
                }
            });

            // 3FUI `.vb:35-39`：未选滤镜时仍按 CPU 列表；审计 B-33 要求无滤镜时禁用。
            let filter_name = state.preset.video_resolution_auto_scale_filter.clone();
            let algorithm_options = owned(scale_algorithm_options(&filter_name));
            let algorithm_enabled = !filter_name.trim().is_empty();
            ui.add_enabled_ui(algorithm_enabled, |ui| {
                widgets::labeled_row(ui, RowLabel::new("算法"), |ui| {
                    let mut value = state.preset.video_resolution_auto_scale_algorithm.clone();
                    let response = widgets::editable_combo(
                        ui,
                        "scale-algorithm",
                        &mut value,
                        &algorithm_options,
                        240.0,
                        "如 lanczos",
                    );
                    if response.changed() {
                        state.preset.video_resolution_auto_scale_algorithm = value;
                        state.preset_modified = true;
                    }
                });
            });

            ui.separator();

            ui.horizontal(|ui| {
                if widgets::secondary_button(ui, "画面裁剪交互").clicked() {
                    filters_dialogs::open(state, FilterDialogKind::Crop);
                }
                widgets::text_field(
                    ui,
                    "crop-params",
                    &mut state.preset.video_resolution_crop_params,
                    "crop",
                    260.0,
                );
                note(ui, theme, "默认将裁剪的滤镜放在缩放之前");
            });
        });
        ui.add_space(10.0);

        // ---- 帧率（C16：强调帧率模式 → 指定帧率 → 插帧按钮行）----
        widgets::param_flat_card(ui, |ui| {
            widgets::param_group_title(ui, "帧率");
            note(ui, theme, "收藏内容切勿抽帧！");

            widgets::labeled_row(ui, RowLabel::new("强调帧率模式"), |ui| {
                let mut display =
                    frame_rate_mode_display(&state.preset.video_frame_rate_mode).to_owned();
                let options = ["", FRAME_RATE_MODE_CFR, FRAME_RATE_MODE_VFR];
                let response = widgets::combo_field(
                    ui,
                    "frame-rate-mode",
                    &mut display,
                    &options,
                    220.0,
                    None,
                );
                if response.changed() {
                    state.preset.video_frame_rate_mode = frame_rate_mode_value(&display).to_owned();
                    state.preset_modified = true;
                }
            });
            widgets::labeled_row(ui, RowLabel::new("指定帧率"), |ui| {
                let mut value = state.preset.video_frame_rate.clone();
                let options = owned(FRAME_RATE_OPTIONS);
                let response =
                    widgets::editable_combo(ui, "frame-rate", &mut value, &options, 220.0, "如 60");
                if response.changed() {
                    state.preset.video_frame_rate = value;
                    state.preset_modified = true;
                }
            });

            ui.separator();
            // 插帧按钮行（3FUI 6.6.8 顺序：CPU 简易插帧 → NV FRUC 插帧 → 抽帧设置）。
            ui.horizontal_wrapped(|ui| {
                for (label, kind) in INTERP_BUTTONS {
                    if widgets::toolbar_button(ui, label, 150.0).clicked() {
                        filters_dialogs::open(state, kind);
                    }
                }
            });
        });
        ui.add_space(10.0);

        // ---- 滤镜按钮组（C16：增强在前、内容在后）----
        filter_group(
            ui,
            state,
            theme,
            "增强",
            "专业需求请考虑行业软件或 AI 软件",
            &ENHANCE_BUTTON_ROWS,
        );
        ui.add_space(10.0);
        filter_group(
            ui,
            state,
            theme,
            "内容",
            "专业需求请用剪辑和特效软件",
            &CONTENT_BUTTON_ROWS,
        );
    });
    filters_dialogs::show(ui.ctx(), state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_state() -> AppState {
        let root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-frame-test-{}", std::process::id()));
        AppState::new(DataPaths::from_root(root), Settings::default())
    }

    #[test]
    fn frame_rate_mode_maps_to_3fui_values() {
        // 3FUI `MCB_强调帧率模式` 显示中文，存 cfr/vfr。
        assert_eq!(frame_rate_mode_display("cfr"), FRAME_RATE_MODE_CFR);
        assert_eq!(frame_rate_mode_display("vfr"), FRAME_RATE_MODE_VFR);
        assert_eq!(frame_rate_mode_display(""), "");
        assert_eq!(frame_rate_mode_value(FRAME_RATE_MODE_CFR), "cfr");
        assert_eq!(frame_rate_mode_value(FRAME_RATE_MODE_VFR), "vfr");
        assert_eq!(frame_rate_mode_value(""), "");
    }

    #[test]
    fn frame_rate_options_match_3fui_designer() {
        // Designer:536-546，逐字（含首项空字符串）。
        assert_eq!(
            FRAME_RATE_OPTIONS,
            &["", "15", "23.97", "24", "25", "30", "50", "59.94", "60", "90", "120"]
        );
    }

    #[test]
    fn resolution_options_match_3fui_designer() {
        // Designer:934-939，可编辑下拉，无空项。
        assert_eq!(
            RESOLUTION_OPTIONS,
            &[
                "1024x576",
                "1280x720",
                "1600x900",
                "1920x1080",
                "2560x1440",
                "3840x2160"
            ]
        );
    }

    #[test]
    fn auto_scale_options_match_3fui_designer() {
        assert_eq!(AUTO_WIDTH_OPTIONS, &["", "iw", "iw/2", "iw*2"]);
        assert_eq!(AUTO_HEIGHT_OPTIONS, &["", "ih", "ih/2", "ih*2"]);
    }

    #[test]
    fn scale_filter_maps_between_display_and_stored_values() {
        // Designer:850-852 显示文本；core 只识别 scale / scale_cuda。
        assert_eq!(
            SCALE_FILTER_ITEMS,
            &["", "默认 CPU scale", "NVIDIA 专用 scale_cuda"]
        );
        assert_eq!(scale_filter_display("scale"), "默认 CPU scale");
        assert_eq!(scale_filter_display("scale_cuda"), "NVIDIA 专用 scale_cuda");
        assert_eq!(scale_filter_display(""), "");
        assert_eq!(scale_filter_display("zscale"), "");
        assert_eq!(scale_filter_value("默认 CPU scale"), "scale");
        assert_eq!(scale_filter_value("NVIDIA 专用 scale_cuda"), "scale_cuda");
        assert_eq!(scale_filter_value(""), "");
    }

    #[test]
    fn scale_algorithm_lists_follow_3fui_filter_rules() {
        // `.vb:6-9`：空项 + 10 个 CPU 算法。
        assert_eq!(CPU_SCALE_ALGORITHMS.len(), 11);
        assert_eq!(
            CPU_SCALE_ALGORITHMS,
            &[
                "",
                "lanczos",
                "bilinear",
                "fast_bilinear",
                "bicubic",
                "neighbor",
                "area",
                "bicublin",
                "gauss",
                "sinc",
                "spline"
            ]
        );
        // `.vb:10-12`：空项 + 4 个 CUDA 算法（nearest 而非 fast_bilinear）。
        assert_eq!(CUDA_SCALE_ALGORITHMS.len(), 5);
        assert_eq!(
            CUDA_SCALE_ALGORITHMS,
            &["", "lanczos", "bilinear", "nearest", "bicubic"]
        );
        // `.vb:34-38`：只有 scale_cuda 使用 CUDA 列表，其余（含空滤镜）用 CPU 列表。
        assert_eq!(scale_algorithm_options("scale_cuda"), CUDA_SCALE_ALGORITHMS);
        assert_eq!(scale_algorithm_options("SCALE_CUDA"), CUDA_SCALE_ALGORITHMS);
        assert_eq!(scale_algorithm_options("scale"), CPU_SCALE_ALGORITHMS);
        assert_eq!(scale_algorithm_options(""), CPU_SCALE_ALGORITHMS);
    }

    #[test]
    fn scale_algorithm_reconciles_on_filter_switch() {
        // `.vb:41-46`：列表里有的保留原文本，没有的清空。
        assert_eq!(reconcile_scale_algorithm("scale", "sinc"), "sinc");
        assert_eq!(reconcile_scale_algorithm("scale", "LANCZOS"), "LANCZOS");
        assert_eq!(
            reconcile_scale_algorithm("scale_cuda", "nearest"),
            "nearest"
        );
        assert_eq!(reconcile_scale_algorithm("scale_cuda", "sinc"), "");
        assert_eq!(reconcile_scale_algorithm("scale", "experimental"), "");
        assert_eq!(reconcile_scale_algorithm("", "bicubic"), "bicubic");
    }

    #[test]
    fn filter_button_groups_match_3fui_668_order() {
        // C16（6.6.8）：插帧行顺序、增强三行、内容组只剩烧录字幕。
        let interp: Vec<&str> = INTERP_BUTTONS.iter().map(|(label, _)| *label).collect();
        assert_eq!(interp, ["CPU 简易插帧", "NV FRUC 插帧", "抽帧设置"]);
        assert_eq!(INTERP_BUTTONS[0].1, FilterDialogKind::Interp);
        assert_eq!(INTERP_BUTTONS[1].1, FilterDialogKind::Fruc);
        assert_eq!(INTERP_BUTTONS[2].1, FilterDialogKind::FrameExtract);

        let enhance: Vec<Vec<&str>> = ENHANCE_BUTTON_ROWS
            .iter()
            .map(|row| row.iter().map(|(label, _)| *label).collect())
            .collect();
        assert_eq!(
            enhance,
            [
                vec!["传统降噪", "着色器超分"],
                vec!["传统锐化", "动态模糊", "胶片颗粒"],
                vec!["扫描方式", "画面翻转", "平滑断层"],
            ]
        );
        assert_eq!(ENHANCE_BUTTON_ROWS[0][1].1, FilterDialogKind::Superres);
        assert_eq!(ENHANCE_BUTTON_ROWS[1][1].1, FilterDialogKind::MotionBlur);
        assert_eq!(ENHANCE_BUTTON_ROWS[2][2].1, FilterDialogKind::Deband);

        let content: Vec<&str> = CONTENT_BUTTON_ROWS
            .iter()
            .flat_map(|row| row.iter().map(|(label, _)| *label))
            .collect();
        assert_eq!(content, ["烧录字幕"]);
        assert_eq!(CONTENT_BUTTON_ROWS[0][0].1, FilterDialogKind::BurnSubtitles);

        // 全部 13 个滤镜入口都应仍可从页面打开（12 个按钮 + 画面裁剪单独入口）。
        let mut kinds: Vec<FilterDialogKind> = INTERP_BUTTONS
            .iter()
            .map(|(_, kind)| *kind)
            .chain(
                ENHANCE_BUTTON_ROWS
                    .iter()
                    .flat_map(|row| row.iter().map(|(_, kind)| *kind)),
            )
            .chain(
                CONTENT_BUTTON_ROWS
                    .iter()
                    .flat_map(|row| row.iter().map(|(_, kind)| *kind)),
            )
            .collect();
        kinds.push(FilterDialogKind::Crop);
        kinds.sort_by_key(|kind| *kind as u8);
        kinds.dedup();
        assert_eq!(kinds.len(), FilterDialogKind::ALL.len());
    }

    /// 收集一帧中所有文本形状的文本（结构断言用）。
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

    #[test]
    fn frame_page_structure_follows_668_order() {
        // C16：页面绘制顺序与 6.6.8 规格一致（分辨率 → 帧率 → 插帧 → 增强 → 内容）。
        let mut state = test_state();
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 1600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                render(&mut state, ui, &tx);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        let pos = |needle: &str| -> usize {
            texts
                .iter()
                .position(|text| text == needle)
                .unwrap_or_else(|| panic!("画面帧页缺少文本「{needle}」：{texts:#?}"))
        };
        let order = [
            "分辨率",
            "直接指定",
            "缩放滤镜",
            "宽度",
            "高度",
            "算法",
            "画面裁剪交互",
            "帧率",
            "强调帧率模式",
            "指定帧率",
            "CPU 简易插帧",
            "NV FRUC 插帧",
            "抽帧设置",
            "增强",
            "传统降噪",
            "着色器超分",
            "传统锐化",
            "动态模糊",
            "胶片颗粒",
            "扫描方式",
            "画面翻转",
            "平滑断层",
            "内容",
            "烧录字幕",
        ];
        for pair in order.windows(2) {
            assert!(
                pos(pair[0]) < pos(pair[1]),
                "绘制顺序应为「{}」在「{}」之前：{texts:#?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn frame_page_renders_headless_without_panic() {
        let mut state = test_state();
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                render(&mut state, ui, &tx);
            });
            output.textures_delta.clear();
        }
        assert!(!state.preset_modified);
    }
}
