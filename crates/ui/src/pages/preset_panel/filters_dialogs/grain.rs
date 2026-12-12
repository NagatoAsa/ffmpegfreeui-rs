//! 胶片颗粒弹窗（noise 三种 + libplacebo 片源元数据）。
//!
//! 参数控件逐项对齐 3FUI `Form_v6_参数面板_胶片颗粒.vb` 的
//! `配置胶片颗粒参数（序号, 参数名称文本, 最小值, 最大值, 默认值, 小数位数, 步进）`。

use ffmpegfreeui_rs_core::preset::{FilmGrainMethod, PresetV6};

use crate::widgets::{self, ParamSliderSpec};

use super::{master_switch, record_layout};

/// 3FUI `Form_v6_参数面板_胶片颗粒.Designer.vb:294-298` 原文（首项为空）。
const METHOD_OPTIONS: [(FilmGrainMethod, &str); 5] = [
    (FilmGrainMethod::NotSelected, ""),
    (
        FilmGrainMethod::NoiseAllPlanesDynamicUniform,
        "noise - 全平面动态均匀颗粒",
    ),
    (
        FilmGrainMethod::NoiseLumaDynamic,
        "noise - 亮度为主动态颗粒",
    ),
    (FilmGrainMethod::NoiseSoftAverage, "noise - 柔和平均颗粒"),
    (
        FilmGrainMethod::LibplaceboApplyFilmGrainMetadata,
        "libplacebo - 应用片源胶片颗粒元数据",
    ),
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

const SEED_PARAM: ParamField = param(
    "随机种子 all_seed 默认 -1 自动随机",
    -1.0,
    2_147_483_647.0,
    -1.0,
    0,
    1.0,
);

/// `Form_v6_参数面板_胶片颗粒.vb` `Case 1`(noise=alls)。
const ALL_PLANES_PARAMS: [ParamField; 2] = [
    param(
        "颗粒强度 all_strength 默认 6，范围 0~100",
        0.0,
        100.0,
        6.0,
        0,
        1.0,
    ),
    SEED_PARAM,
];

/// `Form_v6_参数面板_胶片颗粒.vb` `Case 2`(noise=c0s/c1s/c2s)。
const LUMA_DYNAMIC_PARAMS: [ParamField; 3] = [
    param(
        "亮度颗粒强度 c0_strength 默认 6，范围 0~100",
        0.0,
        100.0,
        6.0,
        0,
        1.0,
    ),
    param(
        "色度颗粒强度 c1/c2_strength 默认 2，范围 0~100",
        0.0,
        100.0,
        2.0,
        0,
        1.0,
    ),
    SEED_PARAM,
];

/// `Form_v6_参数面板_胶片颗粒.vb` `Case 3`（noise=alls + 柔和平均）。
const SOFT_AVERAGE_PARAMS: [ParamField; 2] = [
    param(
        "柔和颗粒强度 all_strength 默认 5，范围 0~100",
        0.0,
        100.0,
        5.0,
        0,
        1.0,
    ),
    SEED_PARAM,
];

/// `Form_v6_参数面板_胶片颗粒.vb` `Case 4`（libplacebo 固定 true）。
const LIBPLACEBO_PARAMS: [ParamField; 1] = [param(
    "应用片源 film grain 元数据 固定 true",
    1.0,
    1.0,
    1.0,
    0,
    1.0,
)];

fn params(method: FilmGrainMethod) -> &'static [ParamField] {
    match method {
        FilmGrainMethod::NoiseAllPlanesDynamicUniform => &ALL_PLANES_PARAMS,
        FilmGrainMethod::NoiseLumaDynamic => &LUMA_DYNAMIC_PARAMS,
        FilmGrainMethod::NoiseSoftAverage => &SOFT_AVERAGE_PARAMS,
        FilmGrainMethod::LibplaceboApplyFilmGrainMetadata => &LIBPLACEBO_PARAMS,
        FilmGrainMethod::NotSelected | FilmGrainMethod::Unknown(_) => &[],
    }
}

fn is_enabled(preset: &PresetV6) -> bool {
    preset.video_film_grain_method != FilmGrainMethod::NotSelected
}

/// 当前方式对应的 4 个参数字段（libplacebo 只用第 1 个）。
fn param_fields(preset: &mut PresetV6) -> [&mut String; 4] {
    [
        &mut preset.video_film_grain_param1,
        &mut preset.video_film_grain_param2,
        &mut preset.video_film_grain_param3,
        &mut preset.video_film_grain_param4,
    ]
}

fn clear_params(preset: &mut PresetV6) {
    for field in param_fields(preset) {
        field.clear();
    }
}

/// 写入指定方式各字段的 spec 默认值。
fn seed_params(preset: &mut PresetV6, method: FilmGrainMethod) {
    for (field, param) in param_fields(preset).into_iter().zip(params(method)) {
        *field = param.spec.default_text();
    }
}

/// 切换方式（3FUI `MCB_滤镜选择_SelectedIndexChanged`）：清空旧字段并写入新方式默认值。
fn switch_method(preset: &mut PresetV6, method: FilmGrainMethod) {
    preset.video_film_grain_method = method;
    clear_params(preset);
    seed_params(preset, method);
}

/// 旧预设/导入预设字段为空时补当前方式默认值，避免命令取 ffmpeg 默认而非 3FUI 默认。
fn ensure_defaults(preset: &mut PresetV6) {
    let method = preset.video_film_grain_method;
    if method == FilmGrainMethod::NotSelected {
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
        preset.video_film_grain_method = FilmGrainMethod::NotSelected;
        clear_params(preset);
    } else if preset.video_film_grain_method == FilmGrainMethod::NotSelected {
        switch_method(preset, FilmGrainMethod::NoiseSoftAverage);
    }
}

/// 渲染胶片颗粒弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_胶片颗粒.Designer.vb`）：总开关 → `MCB_滤镜选择`
/// （`Dock=Fill`，544×32）→ 参数 1..N 的 `ExcellentTrackBar` 滑块（各 544×50，
/// 标签 27 高在上方）；没有分组标题。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    ensure_defaults(preset);
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-grain-enable",
        "胶片颗粒总开关 / 勾选才会启用",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        let method = widgets::combo_enum_field(
            ui,
            "dialog-grain-method",
            &mut preset.video_film_grain_method,
            &METHOD_OPTIONS,
            ui.available_width(),
            Some("胶片颗粒滤镜方式"),
        );
        record_layout("combo", "滤镜选择", None, &method.response);
        if method.changed() {
            let method = preset.video_film_grain_method;
            switch_method(preset, method);
        }
        let method = preset.video_film_grain_method;
        for (index, (field, param)) in param_fields(preset)
            .into_iter()
            .zip(params(method))
            .enumerate()
        {
            let response = widgets::param_slider_row(
                ui,
                ("dialog-grain-param", index),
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
        // 3FUI `Form_v6_参数面板_胶片颗粒.Designer.vb:294-298`。
        assert_eq!(
            METHOD_OPTIONS,
            [
                (FilmGrainMethod::NotSelected, ""),
                (
                    FilmGrainMethod::NoiseAllPlanesDynamicUniform,
                    "noise - 全平面动态均匀颗粒"
                ),
                (
                    FilmGrainMethod::NoiseLumaDynamic,
                    "noise - 亮度为主动态颗粒"
                ),
                (FilmGrainMethod::NoiseSoftAverage, "noise - 柔和平均颗粒"),
                (
                    FilmGrainMethod::LibplaceboApplyFilmGrainMetadata,
                    "libplacebo - 应用片源胶片颗粒元数据"
                ),
            ]
        );
    }

    #[test]
    fn sliders_match_3fui_code_behind_ranges_defaults_and_labels() {
        // `Form_v6_参数面板_胶片颗粒.vb` `MCB_滤镜选择_SelectedIndexChanged`。
        let all_planes = params(FilmGrainMethod::NoiseAllPlanesDynamicUniform);
        assert_eq!(all_planes.len(), 2);
        assert_eq!(
            all_planes[0].label,
            "颗粒强度 all_strength 默认 6，范围 0~100"
        );
        assert_eq!(
            all_planes[1].spec,
            ParamSliderSpec::new(-1.0, 2_147_483_647.0, -1.0, 0, 1.0)
        );
        assert_eq!(all_planes[1].label, "随机种子 all_seed 默认 -1 自动随机");

        let luma = params(FilmGrainMethod::NoiseLumaDynamic);
        assert_eq!(luma.len(), 3);
        assert_eq!(
            luma[1].label,
            "色度颗粒强度 c1/c2_strength 默认 2，范围 0~100"
        );
        assert_eq!(luma[1].spec, ParamSliderSpec::new(0.0, 100.0, 2.0, 0, 1.0));

        let soft = params(FilmGrainMethod::NoiseSoftAverage);
        assert_eq!(
            soft[0].label,
            "柔和颗粒强度 all_strength 默认 5，范围 0~100"
        );
        assert_eq!(soft[1].label, "随机种子 all_seed 默认 -1 自动随机");

        let libplacebo = params(FilmGrainMethod::LibplaceboApplyFilmGrainMetadata);
        assert_eq!(libplacebo[0].label, "应用片源 film grain 元数据 固定 true");
        assert!(!libplacebo[0].spec.is_adjustable());
        assert_eq!(
            libplacebo[0].spec,
            ParamSliderSpec::new(1.0, 1.0, 1.0, 0, 1.0)
        );

        assert!(params(FilmGrainMethod::NotSelected).is_empty());
    }

    #[test]
    fn layout_is_switch_then_wide_method_combo_then_sliders() {
        // Designer：总开关 → MCB_滤镜选择(Fill)→ 参数滑块（标签在上、滑块满宽）。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        switch_method(&mut preset, FilmGrainMethod::NoiseSoftAverage);
        let summary = tests_support::summary(&tests_support::trace(
            FilterDialogKind::Grain,
            &mut preset,
            584.0,
        ));
        assert_eq!(
            summary[0],
            ("switch", "胶片颗粒总开关 / 勾选才会启用".to_owned(), None)
        );
        assert_eq!(summary[1], ("combo", "滤镜选择".to_owned(), None));
        assert_eq!(
            summary.len(),
            2 + params(FilmGrainMethod::NoiseSoftAverage).len()
        );
        for (entry, param) in summary[2..]
            .iter()
            .zip(params(FilmGrainMethod::NoiseSoftAverage))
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
        assert_eq!(
            preset.video_film_grain_method,
            FilmGrainMethod::NoiseSoftAverage
        );
        assert_eq!(preset.video_film_grain_param1, "5");
        assert_eq!(preset.video_film_grain_param2, "-1");
        set_enabled(&mut preset, false);
        assert_eq!(preset.video_film_grain_method, FilmGrainMethod::NotSelected);
        assert!(preset.video_film_grain_param1.is_empty());
    }

    #[test]
    fn switching_method_resets_old_values_and_seeds_new_defaults() {
        let mut preset = PresetV6::default();
        preset.video_film_grain_method = FilmGrainMethod::NoiseAllPlanesDynamicUniform;
        preset.video_film_grain_param1 = "42".to_owned();
        preset.video_film_grain_param2 = "7".to_owned();
        preset.video_film_grain_param3 = "9".to_owned();
        preset.video_film_grain_param4 = "9".to_owned();

        let cases = [
            (
                FilmGrainMethod::NoiseAllPlanesDynamicUniform,
                ["6", "-1", "", ""],
            ),
            (FilmGrainMethod::NoiseLumaDynamic, ["6", "2", "-1", ""]),
            (FilmGrainMethod::NoiseSoftAverage, ["5", "-1", "", ""]),
            (
                FilmGrainMethod::LibplaceboApplyFilmGrainMetadata,
                ["1", "", "", ""],
            ),
            (FilmGrainMethod::NotSelected, ["", "", "", ""]),
        ];
        for (method, expected) in cases {
            switch_method(&mut preset, method);
            assert_eq!(preset.video_film_grain_method, method);
            assert_eq!(
                [
                    preset.video_film_grain_param1.as_str(),
                    preset.video_film_grain_param2.as_str(),
                    preset.video_film_grain_param3.as_str(),
                    preset.video_film_grain_param4.as_str(),
                ],
                expected,
                "方式 {method:?} 切换后字段"
            );
        }
        // 回归：柔和平均强度空字段会让命令取 ffmpeg 默认 0。
        switch_method(&mut preset, FilmGrainMethod::NoiseSoftAverage);
        let command = ffmpegfreeui_rs_core::command::filters::film_grain_filter(&preset)
            .expect("柔和平均方式应生成 noise 滤镜");
        assert_eq!(command, "noise=alls=5:allf=t+a+u:all_seed=-1");
    }
    #[test]
    fn renders_each_method_including_libplacebo() {
        let cases: [(FilmGrainMethod, &str, &str); 4] = [
            (
                FilmGrainMethod::NoiseAllPlanesDynamicUniform,
                "noise - 全平面动态均匀颗粒",
                "颗粒强度 all_strength 默认 6，范围 0~100",
            ),
            (
                FilmGrainMethod::NoiseLumaDynamic,
                "noise - 亮度为主动态颗粒",
                "亮度颗粒强度 c0_strength 默认 6，范围 0~100",
            ),
            (
                FilmGrainMethod::NoiseSoftAverage,
                "noise - 柔和平均颗粒",
                "柔和颗粒强度 all_strength 默认 5，范围 0~100",
            ),
            (
                FilmGrainMethod::LibplaceboApplyFilmGrainMetadata,
                "libplacebo - 应用片源胶片颗粒元数据",
                "应用片源 film grain 元数据 固定 true",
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
