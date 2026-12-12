//! 平滑断层弹窗(deband / gradfun / libplacebo)。
//!
//! 参数控件逐项对齐 3FUI `Form_v6_参数面板_平滑断层.vb` 的
//! `配置平滑断层参数（序号, 参数名称文本, 最小值, 最大值, 默认值, 小数位数, 步进）`：
//! 每个方式是 2~4 条滑块行，标签原文、范围/默认值/步长/小数位均来自代码后置。

use ffmpegfreeui_rs_core::preset::{DebandMethod, PresetV6};

use crate::widgets::{self, ParamSliderSpec};

use super::{master_switch, record_layout};

/// 3FUI `Form_v6_参数面板_平滑断层.Designer.vb:294-298` 原文（首项为空）。
const METHOD_OPTIONS: [(DebandMethod, &str); 5] = [
    (DebandMethod::NotSelected, ""),
    (DebandMethod::DebandStandard, "deband - 标准去色带"),
    (DebandMethod::DebandStrong, "deband - 强力去色带"),
    (DebandMethod::GradfunFast, "gradfun - 快速渐变平滑"),
    (
        DebandMethod::LibplaceboGpuDebandGrain,
        "libplacebo - GPU 去色带加颗粒",
    ),
];

/// 一条 3FUI 参数滑块（标签原文 + 滑块规格）。
struct ParamField {
    label: &'static str,
    spec: ParamSliderSpec,
}

/// 3FUI 方向滑块原文范围(-6.28~6.28)，不是 TAU 近似值。
#[allow(clippy::approx_constant)]
const DIRECTION_MIN: f64 = -6.28;
/// 3FUI 方向滑块原文范围(-6.28~6.28)，不是 TAU 近似值。
#[allow(clippy::approx_constant)]
const DIRECTION_MAX: f64 = 6.28;

const fn param(
    label: &'static str,
    min: f64,
    max: f64,
    default: f64,
    decimals: usize,
    step: f64,
) -> ParamField {
    ParamField {
        label,
        spec: ParamSliderSpec::new(min, max, default, decimals, step),
    }
}

/// `Form_v6_参数面板_平滑断层.vb` `Case 1`。
const DEBAND_STANDARD_PARAMS: [ParamField; 4] = [
    param(
        "阈值 1thr/2thr/3thr 默认 0.020，范围 0.00003~0.5",
        0.00003,
        0.5,
        0.02,
        3,
        0.001,
    ),
    param(
        "采样范围 range 默认 16，可按画面尺寸提高",
        1.0,
        128.0,
        16.0,
        0,
        1.0,
    ),
    param(
        "方向 direction 默认 0，范围 -6.28~6.28",
        DIRECTION_MIN,
        DIRECTION_MAX,
        0.0,
        2,
        0.01,
    ),
    param("平面耦合 coupling 默认 0，0/1", 0.0, 1.0, 0.0, 0, 1.0),
];

/// `Form_v6_参数面板_平滑断层.vb` `Case 2`（强力）。
const DEBAND_STRONG_PARAMS: [ParamField; 4] = [
    param(
        "强力阈值 1thr/2thr/3thr 默认 0.035，范围 0.00003~0.5",
        0.00003,
        0.5,
        0.035,
        3,
        0.001,
    ),
    param(
        "强力采样范围 range 默认 32，可按画面尺寸提高",
        1.0,
        256.0,
        32.0,
        0,
        1.0,
    ),
    param(
        "方向 direction 默认 0，范围 -6.28~6.28",
        DIRECTION_MIN,
        DIRECTION_MAX,
        0.0,
        2,
        0.01,
    ),
    param("平面耦合 coupling 默认 1，0/1", 0.0, 1.0, 1.0, 0, 1.0),
];

/// `Form_v6_参数面板_平滑断层.vb` `Case 3`(gradfun)。
const GRADFUN_PARAMS: [ParamField; 2] = [
    param(
        "平滑强度 strength 默认 1.2，范围 0.51~64",
        0.51,
        64.0,
        1.2,
        2,
        0.01,
    ),
    param(
        "渐变拟合半径 radius 默认 16，范围 4~32",
        4.0,
        32.0,
        16.0,
        0,
        1.0,
    ),
];

/// `Form_v6_参数面板_平滑断层.vb` `Case 4`(libplacebo)。
const LIBPLACEBO_PARAMS: [ParamField; 4] = [
    param(
        "迭代次数 deband_iterations 默认 1，范围 0~16",
        0.0,
        16.0,
        1.0,
        0,
        1.0,
    ),
    // 3FUI `Form_v6_参数面板_平滑断层.vb:46-48` 省略可选参数：
    // `配置平滑断层参数` 默认 `小数位数=1, 步进=0.1`（见 :71）。
    param(
        "阈值 deband_threshold 默认 4，范围 0~1024",
        0.0,
        1024.0,
        4.0,
        1,
        0.1,
    ),
    param(
        "半径 deband_radius 默认 16，范围 0~1024",
        0.0,
        1024.0,
        16.0,
        1,
        0.1,
    ),
    param(
        "补偿颗粒 deband_grain 默认 6，范围 0~1024",
        0.0,
        1024.0,
        6.0,
        1,
        0.1,
    ),
];

fn params(method: DebandMethod) -> &'static [ParamField] {
    match method {
        DebandMethod::DebandStandard => &DEBAND_STANDARD_PARAMS,
        DebandMethod::DebandStrong => &DEBAND_STRONG_PARAMS,
        DebandMethod::GradfunFast => &GRADFUN_PARAMS,
        DebandMethod::LibplaceboGpuDebandGrain => &LIBPLACEBO_PARAMS,
        DebandMethod::NotSelected | DebandMethod::Unknown(_) => &[],
    }
}

fn is_enabled(preset: &PresetV6) -> bool {
    preset.video_deband_method != DebandMethod::NotSelected
}

/// 当前方式对应的 4 个参数字段。
fn param_fields(preset: &mut PresetV6) -> [&mut String; 4] {
    [
        &mut preset.video_deband_param1,
        &mut preset.video_deband_param2,
        &mut preset.video_deband_param3,
        &mut preset.video_deband_param4,
    ]
}

fn clear_params(preset: &mut PresetV6) {
    for field in param_fields(preset) {
        field.clear();
    }
}

/// 写入指定方式各字段的 spec 默认值。
fn seed_params(preset: &mut PresetV6, method: DebandMethod) {
    for (field, param) in param_fields(preset).into_iter().zip(params(method)) {
        *field = param.spec.default_text();
    }
}

/// 切换方式（3FUI `MCB_滤镜选择_SelectedIndexChanged`）：清空旧字段并写入新方式默认值。
fn switch_method(preset: &mut PresetV6, method: DebandMethod) {
    preset.video_deband_method = method;
    clear_params(preset);
    seed_params(preset, method);
}

/// 旧预设/导入预设字段为空时补当前方式默认值，避免命令取 ffmpeg 默认而非 3FUI 默认。
fn ensure_defaults(preset: &mut PresetV6) {
    let method = preset.video_deband_method;
    if method == DebandMethod::NotSelected {
        return;
    }
    for (field, param) in param_fields(preset).into_iter().zip(params(method)) {
        if field.trim().is_empty() {
            *field = param.spec.default_text();
        }
    }
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.video_deband_method = DebandMethod::NotSelected;
        clear_params(preset);
    } else if preset.video_deband_method == DebandMethod::NotSelected {
        switch_method(preset, DebandMethod::DebandStandard);
    }
}

/// 渲染平滑断层弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_平滑断层.Designer.vb`）：总开关 → `MCB_滤镜选择`
/// （`Dock=Fill`，544×32）→ 参数 1..4 的 `ExcellentTrackBar` 滑块（各 544×50，
/// 标签 27 高在上方）；没有分组标题。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    ensure_defaults(preset);
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-deband-enable",
        "平滑断层总开关 / 勾选才会启用",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        let method = widgets::combo_enum_field(
            ui,
            "dialog-deband-method",
            &mut preset.video_deband_method,
            &METHOD_OPTIONS,
            ui.available_width(),
            Some("去色带滤镜方式"),
        );
        record_layout("combo", "滤镜选择", None, &method.response);
        if method.changed() {
            let method = preset.video_deband_method;
            switch_method(preset, method);
        }
        let method = preset.video_deband_method;
        for (index, (field, param)) in param_fields(preset)
            .into_iter()
            .zip(params(method))
            .enumerate()
        {
            let response = widgets::param_slider_row(
                ui,
                ("dialog-deband-param", index),
                field,
                param.spec,
                param.label,
            );
            record_layout("slider", param.label, None, &response.response);
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn method_options_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_平滑断层.Designer.vb:294-298`。
        assert_eq!(
            METHOD_OPTIONS,
            [
                (DebandMethod::NotSelected, ""),
                (DebandMethod::DebandStandard, "deband - 标准去色带"),
                (DebandMethod::DebandStrong, "deband - 强力去色带"),
                (DebandMethod::GradfunFast, "gradfun - 快速渐变平滑"),
                (
                    DebandMethod::LibplaceboGpuDebandGrain,
                    "libplacebo - GPU 去色带加颗粒"
                ),
            ]
        );
    }

    #[test]
    fn sliders_match_3fui_code_behind_ranges_defaults_and_labels() {
        // `Form_v6_参数面板_平滑断层.vb` `MCB_滤镜选择_SelectedIndexChanged`。
        let standard = params(DebandMethod::DebandStandard);
        assert_eq!(standard.len(), 4);
        assert_eq!(
            standard[0].label,
            "阈值 1thr/2thr/3thr 默认 0.020，范围 0.00003~0.5"
        );
        assert_eq!(
            standard[0].spec,
            ParamSliderSpec::new(0.00003, 0.5, 0.02, 3, 0.001)
        );
        assert_eq!(
            standard[1].label,
            "采样范围 range 默认 16，可按画面尺寸提高"
        );
        assert_eq!(
            standard[2].spec,
            ParamSliderSpec::new(DIRECTION_MIN, DIRECTION_MAX, 0.0, 2, 0.01)
        );
        assert_eq!(standard[3].label, "平面耦合 coupling 默认 0，0/1");

        let strong = params(DebandMethod::DebandStrong);
        assert_eq!(strong[0].spec.default, 0.035);
        assert_eq!(
            strong[1].spec,
            ParamSliderSpec::new(1.0, 256.0, 32.0, 0, 1.0)
        );
        assert_eq!(strong[3].label, "平面耦合 coupling 默认 1，0/1");

        let gradfun = params(DebandMethod::GradfunFast);
        assert_eq!(gradfun[0].label, "平滑强度 strength 默认 1.2，范围 0.51~64");
        assert_eq!(
            gradfun[1].spec,
            ParamSliderSpec::new(4.0, 32.0, 16.0, 0, 1.0)
        );

        let libplacebo = params(DebandMethod::LibplaceboGpuDebandGrain);
        assert_eq!(
            libplacebo[0].label,
            "迭代次数 deband_iterations 默认 1，范围 0~16"
        );
        // 3FUI :46-48 省略可选参数 → 小数位=1、步进=0.1（默认参数见 :71）
        // 旧实现 0/1.0 会把 float 参数限成整数。
        assert_eq!(
            libplacebo[1].spec,
            ParamSliderSpec::new(0.0, 1024.0, 4.0, 1, 0.1)
        );
        assert_eq!(
            libplacebo[2].spec,
            ParamSliderSpec::new(0.0, 1024.0, 16.0, 1, 0.1)
        );
        assert_eq!(
            libplacebo[3].spec,
            ParamSliderSpec::new(0.0, 1024.0, 6.0, 1, 0.1)
        );
        assert_eq!(
            libplacebo[3].label,
            "补偿颗粒 deband_grain 默认 6，范围 0~1024"
        );
        assert!(params(DebandMethod::NotSelected).is_empty());
    }

    #[test]
    fn layout_is_switch_then_wide_method_combo_then_four_sliders() {
        // Designer：总开关 → MCB_滤镜选择(Fill)→ 参数1..4（标签在上、滑块满宽）。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        switch_method(&mut preset, DebandMethod::DebandStandard);
        let summary = tests_support::summary(&tests_support::trace(
            FilterDialogKind::Deband,
            &mut preset,
            584.0,
        ));
        assert_eq!(
            summary[0],
            ("switch", "平滑断层总开关 / 勾选才会启用".to_owned(), None)
        );
        assert_eq!(summary[1], ("combo", "滤镜选择".to_owned(), None));
        assert_eq!(
            summary.len(),
            2 + params(DebandMethod::DebandStandard).len()
        );
        for (entry, param) in summary[2..]
            .iter()
            .zip(params(DebandMethod::DebandStandard))
        {
            assert_eq!(entry.0, "slider");
            assert_eq!(entry.1, param.label);
        }
    }

    #[test]
    fn enable_roundtrip_resets_method_and_params() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        set_enabled(&mut preset, true);
        assert_eq!(preset.video_deband_method, DebandMethod::DebandStandard);
        assert_eq!(preset.video_deband_param1, "0.020");
        assert_eq!(preset.video_deband_param2, "16");
        set_enabled(&mut preset, false);
        assert_eq!(preset.video_deband_method, DebandMethod::NotSelected);
        assert!(preset.video_deband_param1.is_empty());
    }

    #[test]
    fn switching_method_resets_old_values_and_seeds_new_defaults() {
        let mut preset = PresetV6::default();
        preset.video_deband_method = DebandMethod::DebandStandard;
        preset.video_deband_param1 = "0.1".to_owned();
        preset.video_deband_param2 = "8".to_owned();
        preset.video_deband_param3 = "1".to_owned();
        preset.video_deband_param4 = "1".to_owned();

        let cases = [
            (DebandMethod::DebandStrong, ["0.035", "32", "0.00", "1"]),
            (DebandMethod::GradfunFast, ["1.20", "16", "", ""]),
            (
                DebandMethod::LibplaceboGpuDebandGrain,
                ["1", "4.0", "16.0", "6.0"],
            ),
            (DebandMethod::DebandStandard, ["0.020", "16", "0.00", "0"]),
            (DebandMethod::NotSelected, ["", "", "", ""]),
        ];
        for (method, expected) in cases {
            switch_method(&mut preset, method);
            assert_eq!(preset.video_deband_method, method);
            assert_eq!(
                [
                    preset.video_deband_param1.as_str(),
                    preset.video_deband_param2.as_str(),
                    preset.video_deband_param3.as_str(),
                    preset.video_deband_param4.as_str(),
                ],
                expected,
                "方式 {method:?} 切换后字段"
            );
        }
    }

    #[test]
    fn ensure_defaults_fills_only_empty_fields_for_existing_presets() {
        let mut preset = PresetV6::default();
        preset.video_deband_method = DebandMethod::LibplaceboGpuDebandGrain;
        preset.video_deband_param2 = "12.5".to_owned();
        ensure_defaults(&mut preset);
        assert_eq!(preset.video_deband_param1, "1");
        assert_eq!(preset.video_deband_param2, "12.5");
        assert_eq!(preset.video_deband_param3, "16.0");
        assert_eq!(preset.video_deband_param4, "6.0");
        // 命令生成不再落到 ffmpeg 默认：4 个参数都显式写出。
        let command = ffmpegfreeui_rs_core::command::filters::deband_filter(&preset)
            .expect("libplacebo 方式应生成滤镜");
        assert!(command.contains("deband_threshold=12.5"), "{command}");
        assert!(command.contains("deband_iterations=1"), "{command}");
    }
    #[test]
    fn renders_each_method_including_libplacebo() {
        let cases: [(DebandMethod, &str, &str); 4] = [
            (
                DebandMethod::DebandStandard,
                "deband - 标准去色带",
                "阈值 1thr/2thr/3thr 默认 0.020，范围 0.00003~0.5",
            ),
            (
                DebandMethod::DebandStrong,
                "deband - 强力去色带",
                "强力阈值 1thr/2thr/3thr 默认 0.035，范围 0.00003~0.5",
            ),
            (
                DebandMethod::GradfunFast,
                "gradfun - 快速渐变平滑",
                "平滑强度 strength 默认 1.2，范围 0.51~64",
            ),
            (
                DebandMethod::LibplaceboGpuDebandGrain,
                "libplacebo - GPU 去色带加颗粒",
                "阈值 deband_threshold 默认 4，范围 0~1024",
            ),
        ];
        for (method, method_label, param_label) in cases {
            let mut preset = PresetV6::default();
            switch_method(&mut preset, method);
            let texts = rendered_texts(&mut preset);
            assert!(
                texts.iter().any(|text| text == method_label),
                "未渲染方式 {method_label}：{texts:?}"
            );
            assert!(
                texts.iter().any(|text| text == param_label),
                "未渲染参数标签 {param_label}：{texts:?}"
            );
        }
    }

    fn rendered_texts(preset: &mut PresetV6) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(900.0, 900.0),
        ));
        let mut output = ctx.run_ui(raw, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| show(ui, preset));
        });
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        texts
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
}
