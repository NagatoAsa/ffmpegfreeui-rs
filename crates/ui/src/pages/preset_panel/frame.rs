//! 视频参数 | 画面帧：分辨率、帧率、插帧与滤镜按钮组。
//!
//! 逐项对齐 3FUI 6.6.8 `Form_v6_参数面板_画面帧.Designer.vb` / `.vb`：
//! - 分辨率/帧率均为可编辑下拉(3FUI `ModernComboBox.Editable = True`)；
//! - 缩放滤镜与缩放算法的候选表随滤镜切换（CPU / CUDA 两套）；
//! - 页面顺序：分辨率 → 帧率（指定帧率 → 强调帧率模式）→ 插帧按钮行
//!   （CPU 简易插帧 → NV FRUC 插帧 → 抽帧设置）→ 增强（三行按钮）→ 内容（烧录字幕）；
//!   注意 6.6.8 Designer 帧率行左→右是「指定帧率」在前、「强调帧率模式」在后；
//!   与本文顺序相反，按源码为准
//! - 分辨率四行按 3FUI `Panel2/Panel9/Panel1/Panel4` 并排：直接指定 + 说明 / 缩放滤镜 +
//!   说明 / 宽·高·算法三列 / 裁剪按钮 + crop + 说明；输入宽 150、滤镜 310；
//! - 常驻标签使用上游 `PrefixText` 语义（缩放滤镜 / 宽度 / 高度 / 算法 /
//!   强调帧率模式 / 指定帧率），不依赖水印；
//! - 不渲染 3FUI 不存在的页头说明、配置状态标记与按钮 tooltip。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;

use super::filters_dialogs::{self, FilterDialogKind};
use super::inline_text::{self, NamedAccent, Piece};
use super::prefixed_field;

/// 帧率模式下拉显示文本（3FUI `MCB_强调帧率模式` 的 Items）。
const FRAME_RATE_MODE_CFR: &str = "固定帧率 CFR";
const FRAME_RATE_MODE_VFR: &str = "动态帧率 VFR";
const FRAME_RATE_WARNING: &str = "收藏内容切勿抽帧！";
const DIRECT_RESOLUTION_NOTE: &str = "批量任务通常不使用直接指定的方式";
const SCALE_FILTER_NOTE: &str = "更推荐在这里用滤镜缩放";
const CROP_NOTE: &str = "默认将裁剪的滤镜放在缩放之前";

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

/// 3FUI `MCB_宽度缩放` 候选(Designer:789-792)。
const AUTO_WIDTH_OPTIONS: &[&str] = &["", "iw", "iw/2", "iw*2"];

/// 3FUI `MCB_高度缩放` 候选(Designer:748-751)。
const AUTO_HEIGHT_OPTIONS: &[&str] = &["", "ih", "ih/2", "ih*2"];

/// 3FUI `MCB_指定缩放滤镜` 显示文本 → 预设值。
const SCALE_FILTER_CPU: &str = "默认 CPU scale";
const SCALE_FILTER_CUDA: &str = "NVIDIA 专用 scale_cuda";
/// 3FUI `MCB_指定缩放滤镜` 的 Items(Designer:850-852)。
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

/// 插帧按钮行（3FUI 6.6.8 顺序：CPU 简易插帧 → NV FRUC 插帧 → 抽帧设置）。
const INTERP_BUTTONS: [(&str, FilterDialogKind); 3] = [
    ("CPU 简易插帧", FilterDialogKind::Interp),
    ("NV FRUC 插帧", FilterDialogKind::Fruc),
    ("抽帧设置", FilterDialogKind::FrameExtract),
];

/// 「增强」组三行（3FUI 6.6.8 顺序）：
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

/// 「内容」组（3FUI 6.6.8：内容组只剩烧录字幕）。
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

/// 3FUI `更新缩放滤镜交互`：滤镜 → 算法候选列表(`.vb:34-38`)。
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

/// 一个滤镜按钮组（3FUI `HCL_画面增强标题` / `HCL_画面内容标题` + 多行按钮）。
fn filter_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _theme: crate::theme::Theme,
    title: &str,
    subtitle: &str,
    button_rows: &[&[(&str, FilterDialogKind)]],
) {
    widgets::param_flat_card(ui, |ui| {
        widgets::inline_title_description(ui, title, subtitle);
        ui.add_space(0.0);
        for row in button_rows {
            multi_column_row(ui, |ui| {
                for (label, kind) in *row {
                    let response = widgets::toolbar_button(ui, label, 150.0);
                    crate::pages::tools::record_anchor(
                        response.rect,
                        &format!("param.frame.filter.{label}"),
                    );
                    if response.clicked() {
                        filters_dialogs::open(state, *kind);
                    }
                }
            });
        }
    });
}

/// 3FUI 6.6.8 画面帧页各控件宽度（`Form_v6_参数面板_画面帧.Designer.vb`）。
/// 直接指定分辨率 150、缩放滤镜 310、宽/高/算法各 150、裁剪按钮/输入 150、
/// 指定帧率 150、强调帧率模式 310。
const RESOLUTION_COMBO_WIDTH: f32 = 150.0;
const SCALE_FILTER_COMBO_WIDTH: f32 = 310.0;
const SCALE_DIMENSION_WIDTH: f32 = 150.0;
const SCALE_ALGORITHM_WIDTH: f32 = 150.0;
const CROP_BUTTON_WIDTH: f32 = 150.0;
const CROP_FIELD_WIDTH: f32 = 150.0;
const FRAME_RATE_WIDTH: f32 = 150.0;
const FRAME_RATE_MODE_WIDTH: f32 = 310.0;

/// 测试用：画面裁剪按钮 / 强调帧率模式下拉矩形（行对齐断言）。
#[cfg(test)]
pub(crate) static TEST_CROP_BUTTON_RECT: std::sync::Mutex<Option<egui::Rect>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
pub(crate) static TEST_FRAME_RATE_MODE_RECT: std::sync::Mutex<Option<egui::Rect>> =
    std::sync::Mutex::new(None);

/// 3FUI 行内说明（`HCL_*` 弱化小字）。
fn inline_note(
    ui: &mut egui::Ui,
    theme: crate::theme::Theme,
    text: &str,
    color: egui::Color32,
) -> egui::Response {
    inline_text::rich_line(
        ui,
        vec![Piece::body(text, color, &theme).with_size(theme.font_body)],
    )
}

/// 3FUI 42px 参数行：行内并排多列（间距 10；窄窗自动换行，不撑出视口）。
/// 上游每行是一个 `ModernPanel`（高 42），控件间距由 `JustEmptyControl` 固定为 10。
fn multi_column_row(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    let theme = crate::theme::current(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        // 行内「标签 → 控件」与「控件 → 标签」统一走 token（此前写死 10）。
        ui.spacing_mut().item_spacing.x = widgets::FORM_LABEL_GAP;
        ui.set_min_height(theme.row_height);
        add_contents(ui);
    });
}

/// 画面帧页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-frame", |ui| {
        // ---- 分辨率（3FUI `Panel2` / `Panel9` / `Panel1` / `Panel4` 四行）----
        widgets::param_flat_card(ui, |ui| {
            widgets::inline_title_description(ui, "分辨率", "推荐在滤镜里单独缩放");

            // 直接指定分辨率(150)+ 行内说明(Fill)。
            multi_column_row(ui, |ui| {
                let mut value = state.preset.video_resolution.clone();
                let options = owned(RESOLUTION_OPTIONS);
                let response = widgets::editable_combo(
                    ui,
                    "video-resolution",
                    &mut value,
                    &options,
                    RESOLUTION_COMBO_WIDTH,
                    "直接指定",
                );
                if response.changed() {
                    state.preset.video_resolution = value;
                    state.preset_modified = true;
                }
                inline_note(
                    ui,
                    theme,
                    DIRECT_RESOLUTION_NOTE,
                    inline_text::named(&theme, NamedAccent::Goldenrod),
                )
                .on_hover_text(
                    "同时设置直接指定分辨率与滤镜缩放时，滤镜链可能重复缩放；批量任务通常二者只用一种。",
                );
            });
            ui.add_space(0.0);

            // 缩放滤镜(310)+ 行内说明(Fill)。
            multi_column_row(ui, |ui| {
                let mut display =
                    scale_filter_display(&state.preset.video_resolution_auto_scale_filter)
                        .to_owned();
                let response = prefixed_field::prefixed_select(
                    ui,
                    "scale-filter",
                    "缩放滤镜",
                    inline_text::named(&theme, NamedAccent::Orange),
                    &mut display,
                    SCALE_FILTER_ITEMS,
                    SCALE_FILTER_COMBO_WIDTH,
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
                inline_note(
                    ui,
                    theme,
                    SCALE_FILTER_NOTE,
                    inline_text::named(&theme, NamedAccent::OliveDrab),
                )
                .on_hover_text(
                    "宽度和高度可以只填一个，另一个按原视频比例自动缩放；不选滤镜时使用 CPU scale，scale_cuda 需要对应硬件与滤镜链支持。",
                );
            });
            ui.add_space(0.0);

            // 宽度 / 高度 / 算法三列同一行（各 150）。
            let filter_name = state.preset.video_resolution_auto_scale_filter.clone();
            let algorithm_options = scale_algorithm_options(&filter_name).to_vec();
            let algorithm_enabled = !filter_name.trim().is_empty();
            multi_column_row(ui, |ui| {
                let mut value = state.preset.video_resolution_auto_width.clone();
                let options = owned(AUTO_WIDTH_OPTIONS);
                let response = prefixed_field::prefixed_editable(
                    ui,
                    "resolution-auto-width",
                    "宽度",
                    inline_text::named(&theme, NamedAccent::Orange),
                    &mut value,
                    &options,
                    SCALE_DIMENSION_WIDTH,
                    "",
                );
                if response.changed() {
                    state.preset.video_resolution_auto_width = value;
                    state.preset_modified = true;
                }

                let mut value = state.preset.video_resolution_auto_height.clone();
                let options = owned(AUTO_HEIGHT_OPTIONS);
                let response = prefixed_field::prefixed_editable(
                    ui,
                    "resolution-auto-height",
                    "高度",
                    inline_text::named(&theme, NamedAccent::Orange),
                    &mut value,
                    &options,
                    SCALE_DIMENSION_WIDTH,
                    "",
                );
                if response.changed() {
                    state.preset.video_resolution_auto_height = value;
                    state.preset_modified = true;
                }

                // 3FUI `.vb:35-39`：未选滤镜时仍按 CPU 列表 要求无滤镜时禁用。
                ui.add_enabled_ui(algorithm_enabled, |ui| {
                    let mut value = state.preset.video_resolution_auto_scale_algorithm.clone();
                    let response = prefixed_field::prefixed_select(
                        ui,
                        "scale-algorithm",
                        "算法",
                        inline_text::named(&theme, NamedAccent::Orange),
                        &mut value,
                        &algorithm_options,
                        SCALE_ALGORITHM_WIDTH,
                        None,
                    );
                    if response.changed() {
                        state.preset.video_resolution_auto_scale_algorithm = value;
                        state.preset_modified = true;
                    }
                });
            });
            ui.add_space(0.0);

            // 画面裁剪交互(150)+ crop(150)+ 行内说明(Fill)。
            multi_column_row(ui, |ui| {
                let crop_button = widgets::toolbar_button(ui, "画面裁剪交互", CROP_BUTTON_WIDTH);
                crate::pages::tools::record_anchor(crop_button.rect, "param.frame.crop");
                #[cfg(test)]
                if let Ok(mut slot) = TEST_CROP_BUTTON_RECT.lock() {
                    *slot = Some(crop_button.rect);
                }
                if crop_button.clicked() {
                    filters_dialogs::open(state, FilterDialogKind::Crop);
                }
                widgets::text_field(
                    ui,
                    "crop-params",
                    &mut state.preset.video_resolution_crop_params,
                    "crop",
                    CROP_FIELD_WIDTH,
                );
                inline_note(
                    ui,
                    theme,
                    CROP_NOTE,
                    inline_text::named(&theme, NamedAccent::MediumPurple),
                );
            });
        });
        ui.add_space(4.0);

        // ---- 帧率（3FUI `Panel3`：指定帧率 150 → 强调帧率模式 310 同一行）----
        widgets::param_flat_card(ui, |ui| {
            inline_text::heading_toned(ui, "帧率", FRAME_RATE_WARNING, theme.text_description);

            multi_column_row(ui, |ui| {
                let mut value = state.preset.video_frame_rate.clone();
                let options = owned(FRAME_RATE_OPTIONS);
                let response = prefixed_field::prefixed_editable(
                    ui,
                    "frame-rate",
                    "指定帧率",
                    inline_text::named(&theme, NamedAccent::Orange),
                    &mut value,
                    &options,
                    FRAME_RATE_WIDTH,
                    "",
                );
                if response.changed() {
                    state.preset.video_frame_rate = value;
                    state.preset_modified = true;
                }

                let mut display =
                    frame_rate_mode_display(&state.preset.video_frame_rate_mode).to_owned();
                let options = ["", FRAME_RATE_MODE_CFR, FRAME_RATE_MODE_VFR];
                let response = prefixed_field::prefixed_select(
                    ui,
                    "frame-rate-mode",
                    "强调帧率模式",
                    inline_text::named(&theme, NamedAccent::Orange),
                    &mut display,
                    &options,
                    FRAME_RATE_MODE_WIDTH,
                    None,
                );
                #[cfg(test)]
                if let Ok(mut slot) = TEST_FRAME_RATE_MODE_RECT.lock() {
                    *slot = Some(response.response.rect);
                }
                if response.changed() {
                    state.preset.video_frame_rate_mode = frame_rate_mode_value(&display).to_owned();
                    state.preset_modified = true;
                }
            });

            ui.add_space(0.0);
            // 插帧按钮行（3FUI 6.6.8 顺序：CPU 简易插帧 → NV FRUC 插帧 → 抽帧设置）。
            multi_column_row(ui, |ui| {
                for (label, kind) in INTERP_BUTTONS {
                    if widgets::toolbar_button(ui, label, 150.0).clicked() {
                        filters_dialogs::open(state, kind);
                    }
                }
            });
        });
        ui.add_space(2.0);

        // ---- 滤镜按钮组（增强在前、内容在后）----
        filter_group(
            ui,
            state,
            theme,
            "增强",
            "专业需求请考虑行业软件或 AI 软件",
            &ENHANCE_BUTTON_ROWS,
        );
        ui.add_space(2.0);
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
            &[
                "", "15", "23.97", "24", "25", "30", "50", "59.94", "60", "90", "120"
            ]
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
        // (6.6.8)：插帧行顺序、增强三行、内容组只剩烧录字幕。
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
        // 页面绘制顺序与 6.6.8 规格一致（分辨率 → 帧率 → 插帧 → 增强 → 内容）。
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
                .position(|text| text == needle || text.starts_with(needle))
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
            "指定帧率",
            "强调帧率模式",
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
    fn resolution_and_frame_rows_match_3fui_668() {
        // 3FUI 6.6.8：分辨率四行并排（直接指定 150 / 缩放滤镜 310 / 宽高算法各 150 /
        // 裁剪按钮 150 + crop 150）；帧率行 指定帧率 150 + 强调帧率模式 310。
        assert_eq!(
            (
                RESOLUTION_COMBO_WIDTH,
                SCALE_FILTER_COMBO_WIDTH,
                SCALE_DIMENSION_WIDTH,
                SCALE_ALGORITHM_WIDTH
            ),
            (150.0, 310.0, 150.0, 150.0)
        );
        assert_eq!((CROP_BUTTON_WIDTH, CROP_FIELD_WIDTH), (150.0, 150.0));
        assert_eq!((FRAME_RATE_WIDTH, FRAME_RATE_MODE_WIDTH), (150.0, 310.0));

        let _probe = crate::layout_probe::enable();
        let mut state = test_state();
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut records = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&mut state, ui, &tx));
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let combo = |needle: &str| -> egui::Rect {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_EDITABLE_COMBO
                        && record.label.contains(needle)
                })
                .map(|record| record.rect)
                .unwrap_or_else(|| {
                    panic!(
                        "缺少下拉「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        let resolution = combo("video-resolution");
        assert!((resolution.width() - RESOLUTION_COMBO_WIDTH).abs() < 2.5);
        let width = combo("resolution-auto-width");
        let height = combo("resolution-auto-height");
        let algorithm = combo("scale-algorithm");
        for (name, rect) in [("宽度", width), ("高度", height), ("算法", algorithm)] {
            assert!(
                (rect.width() - SCALE_DIMENSION_WIDTH).abs() < 2.5,
                "{name} 控件宽应为 150，实际 {}",
                rect.width()
            );
            assert!(
                (rect.top() - width.top()).abs() < 1.0,
                "{name} 应与宽/高/算法同处一行"
            );
        }
        assert!(width.left() < height.left());
        assert!(height.left() < algorithm.left());
        let crop = records
            .iter()
            .find(|record| {
                record.kind == crate::layout_probe::KIND_TEXT_FIELD
                    && record.label.contains("crop-params")
            })
            .map(|record| record.rect)
            .expect("应记录裁剪输入框");
        assert!((crop.width() - CROP_FIELD_WIDTH).abs() < 2.5);
        let crop_button = TEST_CROP_BUTTON_RECT
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .expect("应记录画面裁剪按钮");
        assert!((crop_button.width() - CROP_BUTTON_WIDTH).abs() < 1.0);
        assert!(
            (crop_button.center().y - crop.center().y).abs() < 8.0,
            "裁剪按钮与 crop 输入框应同处一行"
        );
        assert!(crop_button.right() < crop.left());
        let frame_rate = combo("frame-rate");
        assert!((frame_rate.width() - FRAME_RATE_WIDTH).abs() < 2.5);
        let mode = TEST_FRAME_RATE_MODE_RECT
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .expect("应记录强调帧率模式下拉");
        assert!(
            (mode.width() - FRAME_RATE_MODE_WIDTH).abs() < 2.5,
            "强调帧率模式应为 310，实际 {}",
            mode.width()
        );
        assert!(
            (mode.center().y - frame_rate.center().y).abs() < 8.0,
            "指定帧率与强调帧率模式应同处一行：frame_rate={frame_rate:?} mode={mode:?}"
        );
        assert!(
            frame_rate.right() < mode.left(),
            "帧率行左→右顺序：frame_rate={frame_rate:?} mode={mode:?}"
        );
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

    #[derive(Debug, Clone)]
    struct TextGeometry {
        text: String,
        rect: egui::Rect,
        rows: usize,
        row_lefts: Vec<f32>,
        colors: Vec<egui::Color32>,
        first_row_baselines: Vec<(char, f32)>,
    }

    fn collect_text_geometry(output: &egui::FullOutput) -> Vec<TextGeometry> {
        fn walk(shape: &egui::Shape, out: &mut Vec<TextGeometry>) {
            match shape {
                egui::Shape::Text(text) => {
                    let mut colors = Vec::new();
                    for section in &text.galley.job.sections {
                        if !colors.contains(&section.format.color) {
                            colors.push(section.format.color);
                        }
                    }
                    let first_row_baselines = text
                        .galley
                        .rows
                        .first()
                        .map(|placed| {
                            placed
                                .row
                                .glyphs
                                .iter()
                                .map(|glyph| (glyph.chr, text.pos.y + placed.pos.y + glyph.pos.y))
                                .collect()
                        })
                        .unwrap_or_default();
                    out.push(TextGeometry {
                        text: text.galley.text().to_owned(),
                        rect: egui::Rect::from_min_size(text.pos, text.galley.size()),
                        rows: text.galley.rows.len(),
                        row_lefts: text.galley.rows.iter().map(|row| row.pos.x).collect(),
                        colors,
                        first_row_baselines,
                    });
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn render_frame_geometry(content_width: f32) -> Vec<TextGeometry> {
        let mut state = test_state();
        state.preset.video_resolution_auto_scale_filter = "scale".to_owned();
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut geometry = Vec::new();
        for _ in 0..2 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 1800.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 1800.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &tx),
                );
            });
            geometry = collect_text_geometry(&output);
            output.textures_delta.clear();
        }
        geometry
    }

    fn text_starting_with<'a>(texts: &'a [TextGeometry], prefix: &str) -> &'a TextGeometry {
        texts
            .iter()
            .find(|text| text.text.starts_with(prefix))
            .unwrap_or_else(|| panic!("缺少以「{prefix}」开头的文本：{texts:#?}"))
    }

    impl TextGeometry {
        fn first_row_baseline_of(&self, ch: char) -> f32 {
            self.first_row_baselines
                .iter()
                .find(|(glyph, _)| *glyph == ch)
                .map(|(_, baseline)| *baseline)
                .unwrap_or_else(|| panic!("首行缺少字形「{ch}」：{:?}", self.first_row_baselines))
        }
    }

    /// 回归（用户反馈）：帧率标题与警告必须在同一文字流内按基线对齐；
    /// 行标签恢复 Orange，说明恢复 Goldenrod / OliveDrab / MediumPurple；
    /// 窄窗只换行、不挤出右缘。
    #[test]
    fn frame_headings_labels_and_notes_share_axes_and_keep_copy_clean() {
        let _probe = crate::layout_probe::enable();
        let theme = crate::theme::Theme::dark();
        let wide = render_frame_geometry(1200.0);
        let resolution = text_starting_with(&wide, "分辨率");
        let frame_rate = text_starting_with(&wide, "帧率");
        assert_eq!(
            frame_rate.text, "帧率收藏内容切勿抽帧！",
            "标题与小号警告应在同一富文本布局中，不夹杂多余空格/换行"
        );
        assert_eq!(frame_rate.rows, 1, "宽窗标题与说明应同一行且基线一致");
        let title_baseline = frame_rate.first_row_baseline_of('帧');
        let note_baseline = frame_rate.first_row_baseline_of('收');
        assert!(
            (title_baseline - note_baseline).abs() <= 1.0,
            "同一 galley 中标题(13pt)与说明(10pt)首行字形基线应 <=1px：{title_baseline} vs {note_baseline}"
        );
        assert!(
            (frame_rate.rect.left() - resolution.rect.left()).abs() <= 0.5,
            "帧率标题应与其它分组标题共用左轴：{} vs {}",
            frame_rate.rect.left(),
            resolution.rect.left()
        );

        let direct = text_starting_with(&wide, "直接指定");
        assert!(
            direct.colors.contains(&theme.watermark),
            "直接指定分辨率是弱化水印而非 Orange 前缀：{:?}",
            direct.colors
        );
        for label in [
            "缩放滤镜",
            "宽度",
            "高度",
            "算法",
            "指定帧率",
            "强调帧率模式",
        ] {
            let row_label = text_starting_with(&wide, label);
            assert!(
                row_label
                    .colors
                    .contains(&inline_text::named(&theme, NamedAccent::Orange)),
                "控件内前缀「{label}」应保留 Orange 高亮：{:?}",
                row_label.colors
            );
        }
        for label in ["缩放滤镜", "宽度", "指定帧率"] {
            let row_label = text_starting_with(&wide, label);
            assert!(
                (row_label.rect.left() - direct.rect.left()).abs() <= 4.0,
                "各分组首控件内的前缀应从相同左内边距起笔：{} vs {}",
                row_label.rect.left(),
                direct.rect.left()
            );
        }
        let width = text_starting_with(&wide, "宽度");
        let height = text_starting_with(&wide, "高度");
        let algorithm = text_starting_with(&wide, "算法");
        assert!(
            width.rect.left() < height.rect.left() && height.rect.left() < algorithm.rect.left()
        );
        assert!(
            (width.rect.center().y - height.rect.center().y).abs() <= 3.0
                && (height.rect.center().y - algorithm.rect.center().y).abs() <= 3.0,
            "宽/高/算法应保持同一行三列：{:?} {:?} {:?}",
            width.rect,
            height.rect,
            algorithm.rect
        );
        let notes = [
            (
                "批量任务通常不使用直接指定的方式",
                inline_text::named(&theme, NamedAccent::Goldenrod),
            ),
            (
                "更推荐在这里用滤镜缩放",
                inline_text::named(&theme, NamedAccent::OliveDrab),
            ),
            (
                "默认将裁剪的滤镜放在缩放之前",
                inline_text::named(&theme, NamedAccent::MediumPurple),
            ),
        ];
        for (copy, color) in notes {
            let note = text_starting_with(&wide, copy);
            assert_eq!(note.text, copy, "说明文案不得出现额外空格或换行");
            assert!(
                note.colors.contains(&color),
                "说明「{copy}」应保留语义色：{:?} 不含 {color:?}",
                note.colors
            );
        }

        // 窄窗换行在独立的标题布局上验证，避免整页固定宽控件的最小宽度
        // 反向撑宽容器而掩盖标题自身是否可换行。
        let narrow_width = 140.0;
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut narrow_heading = None;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(narrow_width, 300.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(narrow_width, 300.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        let _ = inline_text::heading_toned(
                            ui,
                            "帧率",
                            FRAME_RATE_WARNING,
                            theme.text_description,
                        );
                    },
                );
            });
            let texts = collect_text_geometry(&output);
            output.textures_delta.clear();
            narrow_heading = Some(text_starting_with(&texts, "帧率").clone());
        }
        let narrow_heading = narrow_heading.expect("应渲染窄窗帧率标题");
        assert_eq!(narrow_heading.text, "帧率收藏内容切勿抽帧！");
        assert!(
            narrow_heading.rows >= 2,
            "窄窗中警告应换到标题下方而不是被挤出视口"
        );
        assert!(
            narrow_heading.rect.right() <= narrow_width + 0.5,
            "窄窗标题不得溢出右缘：{:?}",
            narrow_heading.rect
        );
        for row_left in &narrow_heading.row_lefts {
            assert!(
                row_left.abs() <= 0.5,
                "换行后的说明应与标题共用左轴，实际行左缘 {row_left}"
            );
        }
    }
}
