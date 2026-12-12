//! 传统锐化弹窗(cas / unsharp)。
//!
//! 参数控件逐项对齐 3FUI `Form_v6_参数面板_锐化.vb` 的
//! `配置锐化参数（序号, 参数名称文本, 最小值, 最大值, 默认值, 小数位数, 步进）`。

use ffmpegfreeui_rs_core::preset::{PresetV6, SharpenMethod};

use crate::widgets::{self, ParamSliderSpec};

use super::{master_switch, record_layout};

/// 3FUI `Form_v6_参数面板_锐化.Designer.vb:243-245` 原文（首项为空）。
const METHOD_OPTIONS: [(SharpenMethod, &str); 3] = [
    (SharpenMethod::NotSelected, ""),
    (SharpenMethod::Cas, "cas - 自适应对比度锐化"),
    (SharpenMethod::Unsharp, "unsharp - 传统反遮罩锐化"),
];

/// 一条 3FUI 参数滑块（标签原文 + 滑块规格）。
struct ParamField {
    label: &'static str,
    spec: ParamSliderSpec,
}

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

/// `Form_v6_参数面板_锐化.vb` `Case 1`(cas)。
const CAS_PARAMS: [ParamField; 2] = [
    param(
        "锐化强度 strength 默认 0，建议 0.20~0.35",
        0.0,
        1.0,
        0.25,
        2,
        0.01,
    ),
    param(
        "处理颜色平面 planes 默认 7，1/2/4 分别对应前三个平面",
        0.0,
        15.0,
        7.0,
        0,
        1.0,
    ),
];

/// `Form_v6_参数面板_锐化.vb` `Case 2`(unsharp)。
const UNSHARP_PARAMS: [ParamField; 3] = [
    param(
        "横向矩阵尺寸 luma_msize_x 默认 5，范围 3~23",
        3.0,
        23.0,
        5.0,
        0,
        1.0,
    ),
    param(
        "纵向矩阵尺寸 luma_msize_y 默认 5，范围 3~23",
        3.0,
        23.0,
        5.0,
        0,
        1.0,
    ),
    param(
        "锐化强度 luma_amount 默认 1，范围 -2~5",
        -2.0,
        5.0,
        1.0,
        1,
        0.1,
    ),
];

fn params(method: SharpenMethod) -> &'static [ParamField] {
    match method {
        SharpenMethod::Cas => &CAS_PARAMS,
        SharpenMethod::Unsharp => &UNSHARP_PARAMS,
        SharpenMethod::NotSelected | SharpenMethod::Unknown(_) => &[],
    }
}

fn is_enabled(preset: &PresetV6) -> bool {
    preset.video_sharpen_method != SharpenMethod::NotSelected
}

/// 当前方式对应的 3 个参数字段（unsharp 用满，cas 只用前 2 个）。
fn param_fields(preset: &mut PresetV6) -> [&mut String; 3] {
    [
        &mut preset.video_sharpen_param1,
        &mut preset.video_sharpen_param2,
        &mut preset.video_sharpen_param3,
    ]
}

fn clear_params(preset: &mut PresetV6) {
    for field in param_fields(preset) {
        field.clear();
    }
}

/// 写入指定方式各字段的 spec 默认值。
fn seed_params(preset: &mut PresetV6, method: SharpenMethod) {
    for (field, param) in param_fields(preset).into_iter().zip(params(method)) {
        *field = param.spec.default_text();
    }
}

/// 切换方式（3FUI `MCB_滤镜选择_SelectedIndexChanged`）：清空旧字段并写入新方式默认值。
fn switch_method(preset: &mut PresetV6, method: SharpenMethod) {
    preset.video_sharpen_method = method;
    clear_params(preset);
    seed_params(preset, method);
}

/// 旧预设/导入预设字段为空时补当前方式默认值，避免命令取 ffmpeg 默认而非 3FUI 默认。
fn ensure_defaults(preset: &mut PresetV6) {
    let method = preset.video_sharpen_method;
    if method == SharpenMethod::NotSelected {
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
        preset.video_sharpen_method = SharpenMethod::NotSelected;
        clear_params(preset);
    } else if preset.video_sharpen_method == SharpenMethod::NotSelected {
        switch_method(preset, SharpenMethod::Cas);
    }
}

/// 渲染锐化弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_锐化.Designer.vb`）：总开关 → `MCB_滤镜选择`
/// （`Dock=Fill`，544×32）→ 参数 1..N 的 `ExcellentTrackBar` 滑块（各 544×50，
/// 标签 27 高在上方）；没有分组标题。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    ensure_defaults(preset);
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-sharpen-enable",
        "锐化总开关 / 勾选才会启用",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        let method = widgets::combo_enum_field(
            ui,
            "dialog-sharpen-method",
            &mut preset.video_sharpen_method,
            &METHOD_OPTIONS,
            ui.available_width(),
            Some("锐化滤镜方式"),
        );
        record_layout("combo", "滤镜选择", None, &method.response);
        if method.changed() {
            let method = preset.video_sharpen_method;
            switch_method(preset, method);
        }
        let method = preset.video_sharpen_method;
        for (index, (field, param)) in param_fields(preset)
            .into_iter()
            .zip(params(method))
            .enumerate()
        {
            let response = widgets::param_slider_row(
                ui,
                ("dialog-sharpen-param", index),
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
        // 3FUI `Form_v6_参数面板_锐化.Designer.vb:243-245`。
        assert_eq!(
            METHOD_OPTIONS,
            [
                (SharpenMethod::NotSelected, ""),
                (SharpenMethod::Cas, "cas - 自适应对比度锐化"),
                (SharpenMethod::Unsharp, "unsharp - 传统反遮罩锐化"),
            ]
        );
    }

    #[test]
    fn sliders_match_3fui_code_behind_ranges_defaults_and_labels() {
        // `Form_v6_参数面板_锐化.vb` `MCB_滤镜选择_SelectedIndexChanged`。
        let cas = params(SharpenMethod::Cas);
        assert_eq!(cas.len(), 2);
        assert_eq!(cas[0].label, "锐化强度 strength 默认 0，建议 0.20~0.35");
        assert_eq!(cas[0].spec, ParamSliderSpec::new(0.0, 1.0, 0.25, 2, 0.01));
        assert_eq!(
            cas[1].label,
            "处理颜色平面 planes 默认 7，1/2/4 分别对应前三个平面"
        );
        assert_eq!(cas[1].spec, ParamSliderSpec::new(0.0, 15.0, 7.0, 0, 1.0));

        let unsharp = params(SharpenMethod::Unsharp);
        assert_eq!(unsharp.len(), 3);
        assert_eq!(
            unsharp[0].label,
            "横向矩阵尺寸 luma_msize_x 默认 5，范围 3~23"
        );
        assert_eq!(
            unsharp[0].spec,
            ParamSliderSpec::new(3.0, 23.0, 5.0, 0, 1.0)
        );
        assert_eq!(unsharp[2].label, "锐化强度 luma_amount 默认 1，范围 -2~5");
        assert_eq!(
            unsharp[2].spec,
            ParamSliderSpec::new(-2.0, 5.0, 1.0, 1, 0.1)
        );

        assert!(params(SharpenMethod::NotSelected).is_empty());
    }

    #[test]
    fn layout_is_switch_then_wide_method_combo_then_sliders() {
        // Designer：总开关 → MCB_滤镜选择(Fill)→ 参数滑块（标签在上、滑块满宽）。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        switch_method(&mut preset, SharpenMethod::Cas);
        let summary = tests_support::summary(&tests_support::trace(
            FilterDialogKind::Sharpen,
            &mut preset,
            584.0,
        ));
        assert_eq!(
            summary[0],
            ("switch", "锐化总开关 / 勾选才会启用".to_owned(), None)
        );
        assert_eq!(summary[1], ("combo", "滤镜选择".to_owned(), None));
        assert_eq!(summary.len(), 2 + params(SharpenMethod::Cas).len());
        for (entry, param) in summary[2..].iter().zip(params(SharpenMethod::Cas)) {
            assert_eq!(entry.0, "slider");
            assert_eq!(entry.1, param.label);
        }
    }

    #[test]
    fn enable_roundtrip_resets_method_and_params() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        set_enabled(&mut preset, true);
        assert_eq!(preset.video_sharpen_method, SharpenMethod::Cas);
        assert_eq!(preset.video_sharpen_param1, "0.25");
        assert_eq!(preset.video_sharpen_param2, "7");
        set_enabled(&mut preset, false);
        assert_eq!(preset.video_sharpen_method, SharpenMethod::NotSelected);
        assert!(preset.video_sharpen_param1.is_empty());
    }

    #[test]
    fn switching_method_resets_old_values_and_seeds_new_defaults() {
        let mut preset = PresetV6::default();
        preset.video_sharpen_method = SharpenMethod::Unsharp;
        preset.video_sharpen_param1 = "9".to_owned();
        preset.video_sharpen_param2 = "9".to_owned();
        preset.video_sharpen_param3 = "3.5".to_owned();

        let cases = [
            (SharpenMethod::Cas, ["0.25", "7", ""]),
            (SharpenMethod::Unsharp, ["5", "5", "1.0"]),
            (SharpenMethod::NotSelected, ["", "", ""]),
        ];
        for (method, expected) in cases {
            switch_method(&mut preset, method);
            assert_eq!(preset.video_sharpen_method, method);
            assert_eq!(
                [
                    preset.video_sharpen_param1.as_str(),
                    preset.video_sharpen_param2.as_str(),
                    preset.video_sharpen_param3.as_str(),
                ],
                expected,
                "方式 {method:?} 切换后字段"
            );
        }
        // 回归：CAS 空字段不再让命令取 ffmpeg 默认 strength=0。
        switch_method(&mut preset, SharpenMethod::Cas);
        let command = ffmpegfreeui_rs_core::command::filters::sharpen_filter(&preset)
            .expect("CAS 方式应生成滤镜");
        assert_eq!(command, "cas=strength=0.25:planes=7");
    }
    #[test]
    fn renders_both_methods_headless() {
        let cases: [(SharpenMethod, &str, &str); 2] = [
            (
                SharpenMethod::Cas,
                "cas - 自适应对比度锐化",
                "锐化强度 strength 默认 0，建议 0.20~0.35",
            ),
            (
                SharpenMethod::Unsharp,
                "unsharp - 传统反遮罩锐化",
                "横向矩阵尺寸 luma_msize_x 默认 5，范围 3~23",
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
