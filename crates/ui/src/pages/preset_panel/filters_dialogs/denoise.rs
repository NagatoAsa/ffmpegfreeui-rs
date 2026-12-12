//! 传统降噪弹窗(hqdn3d / nlmeans / atadenoise / bm3d / bilateral_cuda)。
//!
//! 参数控件逐项对齐 3FUI `Form_v6_参数面板_降噪.vb` 的
//! `配置降噪参数（序号, 参数名称文本, 最小值, 最大值, 默认值, 小数位数, 步进）`：
//! 每种方式显示 3~4 条滑块行，标签原文、范围/默认值/步长/小数位均来自代码后置。

use ffmpegfreeui_rs_core::preset::{DenoiseMethod, PresetV6};

use crate::widgets::{self, ParamSliderSpec};

use super::{master_switch, record_layout};

/// 3FUI `Form_v6_参数面板_降噪.Designer.vb:299-304` 原文（首项为空）。
const METHOD_OPTIONS: [(DenoiseMethod, &str); 6] = [
    (DenoiseMethod::NotSelected, ""),
    (DenoiseMethod::Hqdn3d, "hqdn3d - 时空域降噪，适合普通噪声"),
    (
        DenoiseMethod::Nlmeans,
        "nlmeans - 高级降噪，效果更好速度更慢",
    ),
    (DenoiseMethod::Atadenoise, "atadenoise - 轻量级时间域降噪"),
    (DenoiseMethod::Bm3d, "bm3d - 高质量降噪，适合严重噪声"),
    (
        DenoiseMethod::BilateralCuda,
        "bilateral_cuda - CUDA 加速双边滤波（需要专门编译的 ffmpeg）",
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

/// `Form_v6_参数面板_降噪.vb` `Case 1`（hqdn3d；位置参数 = ls:cs:lt:ct）。
const HQDN3D_PARAMS: [ParamField; 4] = [
    param("亮度空间强度 luma_spatial 默认 4", 0.0, 10.0, 4.0, 1, 0.1),
    param("色度空间强度 chroma_spatial 默认 3", 0.0, 10.0, 3.0, 1, 0.1),
    param("亮度时间强度 luma_tmp 默认 6", 0.0, 12.0, 6.0, 1, 0.1),
    param("色度时间强度 chroma_tmp 默认 4.5", 0.0, 12.0, 4.5, 1, 0.1),
];

/// `Form_v6_参数面板_降噪.vb` `Case 2`(nlmeans)。
const NLMEANS_PARAMS: [ParamField; 4] = [
    param("降噪强度 s (strength) 默认 1.0", 1.0, 10.0, 1.0, 1, 0.1),
    param(
        "参考像素块大小 p (patch size) 默认 7，须奇数",
        0.0,
        11.0,
        7.0,
        0,
        1.0,
    ),
    param(
        "色度参考像素块大小 pc 默认 0，须奇数",
        0.0,
        11.0,
        0.0,
        0,
        1.0,
    ),
    param(
        "搜索半径 r (research size) 默认 15",
        0.0,
        21.0,
        15.0,
        0,
        1.0,
    ),
];

/// `Form_v6_参数面板_降噪.vb` `Case 3`(atadenoise)。
const ATADENOISE_PARAMS: [ParamField; 4] = [
    param("亮度静态帧加权 0a 默认 0.02", 0.0, 0.3, 0.02, 2, 0.01),
    param("亮度动态帧加权 0b 默认 0.04", 0.0, 0.3, 0.04, 2, 0.01),
    param("色度静态加权 1a 默认 0.02", 0.0, 0.3, 0.02, 2, 0.01),
    param("色度动态加权 1b 默认 0.04", 0.0, 0.3, 0.04, 2, 0.01),
];

/// `Form_v6_参数面板_降噪.vb` `Case 4`(bm3d)。
const BM3D_PARAMS: [ParamField; 4] = [
    param("噪声强度 sigma 默认 1", 0.0, 30.0, 1.0, 1, 0.1),
    param("块大小 block 默认 16", 8.0, 32.0, 16.0, 0, 1.0),
    param("块步长 bstep 默认 4", 1.0, 8.0, 4.0, 0, 1.0),
    param("相似块数量 group 默认 1", 1.0, 32.0, 1.0, 0, 1.0),
];

/// `Form_v6_参数面板_降噪.vb` `Case 5`（bilateral_cuda，仅 3 参数）。
const BILATERAL_CUDA_PARAMS: [ParamField; 3] = [
    param("空间 sigma sigmaS 默认 0.1", 0.1, 10.0, 0.1, 1, 0.1),
    param("范围 sigma sigmaR 默认 0.1", 0.1, 10.0, 0.1, 1, 0.1),
    param("邻域窗口大小 window_size 默认 1", 1.0, 31.0, 1.0, 0, 1.0),
];

fn params(method: DenoiseMethod) -> &'static [ParamField] {
    match method {
        DenoiseMethod::Hqdn3d => &HQDN3D_PARAMS,
        DenoiseMethod::Nlmeans => &NLMEANS_PARAMS,
        DenoiseMethod::Atadenoise => &ATADENOISE_PARAMS,
        DenoiseMethod::Bm3d => &BM3D_PARAMS,
        DenoiseMethod::BilateralCuda => &BILATERAL_CUDA_PARAMS,
        DenoiseMethod::NotSelected | DenoiseMethod::Unknown(_) => &[],
    }
}

fn is_enabled(preset: &PresetV6) -> bool {
    preset.video_denoise_method != DenoiseMethod::NotSelected
}

/// 当前方式对应的 4 个参数字段（bilateral_cuda 只用前 3 个）。
fn param_fields(preset: &mut PresetV6) -> [&mut String; 4] {
    [
        &mut preset.video_denoise_param1,
        &mut preset.video_denoise_param2,
        &mut preset.video_denoise_param3,
        &mut preset.video_denoise_param4,
    ]
}

fn clear_params(preset: &mut PresetV6) {
    for field in param_fields(preset) {
        field.clear();
    }
}

/// 写入指定方式各字段的 spec 默认值。
fn seed_params(preset: &mut PresetV6, method: DenoiseMethod) {
    for (field, param) in param_fields(preset).into_iter().zip(params(method)) {
        *field = param.spec.default_text();
    }
}

/// 切换方式（3FUI `MCB_滤镜选择_SelectedIndexChanged`）：清空旧字段并写入新方式默认值。
fn switch_method(preset: &mut PresetV6, method: DenoiseMethod) {
    preset.video_denoise_method = method;
    clear_params(preset);
    seed_params(preset, method);
}

/// 旧预设/导入预设字段为空时补当前方式默认值，避免命令取 ffmpeg 默认而非 3FUI 默认。
fn ensure_defaults(preset: &mut PresetV6) {
    let method = preset.video_denoise_method;
    if method == DenoiseMethod::NotSelected {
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
        preset.video_denoise_method = DenoiseMethod::NotSelected;
        clear_params(preset);
    } else if preset.video_denoise_method == DenoiseMethod::NotSelected {
        switch_method(preset, DenoiseMethod::Hqdn3d);
    }
}

/// 渲染降噪弹窗内容（草稿 preset）。
///
/// 3FUI（`Form_v6_参数面板_降噪.Designer.vb`）：总开关 → `MCB_滤镜选择`
/// （`Dock=Fill`，544×32）→ 参数 1..N 的 `ExcellentTrackBar` 滑块（各 544×50，
/// 标签 27 高在上方）；没有分组标题。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    ensure_defaults(preset);
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-denoise-enable",
        "降噪总开关 / 勾选才会启用",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        let method = widgets::combo_enum_field(
            ui,
            "dialog-denoise-method",
            &mut preset.video_denoise_method,
            &METHOD_OPTIONS,
            ui.available_width(),
            Some("传统降噪滤镜方式"),
        );
        record_layout("combo", "滤镜选择", None, &method.response);
        if method.changed() {
            let method = preset.video_denoise_method;
            switch_method(preset, method);
        }
        let method = preset.video_denoise_method;
        for (index, (field, param)) in param_fields(preset)
            .into_iter()
            .zip(params(method))
            .enumerate()
        {
            let response = widgets::param_slider_row(
                ui,
                ("dialog-denoise-param", index),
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
        // 3FUI `Form_v6_参数面板_降噪.Designer.vb:299-304`。
        assert_eq!(
            METHOD_OPTIONS,
            [
                (DenoiseMethod::NotSelected, ""),
                (DenoiseMethod::Hqdn3d, "hqdn3d - 时空域降噪，适合普通噪声"),
                (
                    DenoiseMethod::Nlmeans,
                    "nlmeans - 高级降噪，效果更好速度更慢"
                ),
                (DenoiseMethod::Atadenoise, "atadenoise - 轻量级时间域降噪"),
                (DenoiseMethod::Bm3d, "bm3d - 高质量降噪，适合严重噪声"),
                (
                    DenoiseMethod::BilateralCuda,
                    "bilateral_cuda - CUDA 加速双边滤波（需要专门编译的 ffmpeg）"
                ),
            ]
        );
        assert_eq!(METHOD_OPTIONS[0].1, "");
    }

    #[test]
    fn sliders_match_3fui_code_behind_ranges_defaults_and_labels() {
        // `Form_v6_参数面板_降噪.vb` `MCB_滤镜选择_SelectedIndexChanged`。
        let hqdn3d = params(DenoiseMethod::Hqdn3d);
        assert_eq!(hqdn3d.len(), 4);
        assert_eq!(hqdn3d[0].label, "亮度空间强度 luma_spatial 默认 4");
        assert_eq!(hqdn3d[1].label, "色度空间强度 chroma_spatial 默认 3");
        assert_eq!(hqdn3d[2].label, "亮度时间强度 luma_tmp 默认 6");
        assert_eq!(hqdn3d[3].label, "色度时间强度 chroma_tmp 默认 4.5");
        assert_eq!(hqdn3d[3].spec, ParamSliderSpec::new(0.0, 12.0, 4.5, 1, 0.1));

        let nlmeans = params(DenoiseMethod::Nlmeans);
        assert_eq!(
            nlmeans[1].label,
            "参考像素块大小 p (patch size) 默认 7，须奇数"
        );
        assert_eq!(
            nlmeans[1].spec,
            ParamSliderSpec::new(0.0, 11.0, 7.0, 0, 1.0)
        );
        assert_eq!(nlmeans[3].label, "搜索半径 r (research size) 默认 15");

        let atadenoise = params(DenoiseMethod::Atadenoise);
        assert_eq!(atadenoise[0].label, "亮度静态帧加权 0a 默认 0.02");
        assert_eq!(
            atadenoise[0].spec,
            ParamSliderSpec::new(0.0, 0.3, 0.02, 2, 0.01)
        );

        let bm3d = params(DenoiseMethod::Bm3d);
        assert_eq!(bm3d[0].label, "噪声强度 sigma 默认 1");
        assert_eq!(bm3d[1].spec, ParamSliderSpec::new(8.0, 32.0, 16.0, 0, 1.0));

        let bilateral = params(DenoiseMethod::BilateralCuda);
        assert_eq!(bilateral.len(), 3);
        assert_eq!(bilateral[2].label, "邻域窗口大小 window_size 默认 1");
        assert_eq!(
            bilateral[2].spec,
            ParamSliderSpec::new(1.0, 31.0, 1.0, 0, 1.0)
        );

        assert!(params(DenoiseMethod::NotSelected).is_empty());
    }

    #[test]
    fn layout_is_switch_then_wide_method_combo_then_sliders() {
        // Designer：总开关 → MCB_滤镜选择(Fill)→ 参数滑块（标签在上、滑块满宽）。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        switch_method(&mut preset, DenoiseMethod::Hqdn3d);
        let summary = tests_support::summary(&tests_support::trace(
            FilterDialogKind::Denoise,
            &mut preset,
            584.0,
        ));
        assert_eq!(
            summary[0],
            ("switch", "降噪总开关 / 勾选才会启用".to_owned(), None)
        );
        assert_eq!(summary[1], ("combo", "滤镜选择".to_owned(), None));
        assert_eq!(summary.len(), 2 + params(DenoiseMethod::Hqdn3d).len());
        for (entry, param) in summary[2..].iter().zip(params(DenoiseMethod::Hqdn3d)) {
            assert_eq!(entry.0, "slider");
            assert_eq!(entry.1, param.label);
        }
    }

    #[test]
    fn enable_roundtrip_resets_method_and_params() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        set_enabled(&mut preset, true);
        assert_eq!(preset.video_denoise_method, DenoiseMethod::Hqdn3d);
        assert_eq!(preset.video_denoise_param1, "4.0");
        assert_eq!(preset.video_denoise_param4, "4.5");
        set_enabled(&mut preset, false);
        assert_eq!(preset.video_denoise_method, DenoiseMethod::NotSelected);
        assert!(preset.video_denoise_param1.is_empty());
    }

    #[test]
    fn switching_method_resets_old_values_and_seeds_new_defaults() {
        let mut preset = PresetV6::default();
        preset.video_denoise_method = DenoiseMethod::Nlmeans;
        preset.video_denoise_param1 = "9".to_owned();
        preset.video_denoise_param2 = "5".to_owned();
        preset.video_denoise_param3 = "3".to_owned();
        preset.video_denoise_param4 = "21".to_owned();

        let cases = [
            (DenoiseMethod::Hqdn3d, ["4.0", "3.0", "6.0", "4.5"]),
            (DenoiseMethod::Nlmeans, ["1.0", "7", "0", "15"]),
            (DenoiseMethod::Atadenoise, ["0.02", "0.04", "0.02", "0.04"]),
            (DenoiseMethod::Bm3d, ["1.0", "16", "4", "1"]),
            (DenoiseMethod::BilateralCuda, ["0.1", "0.1", "1", ""]),
            (DenoiseMethod::NotSelected, ["", "", "", ""]),
        ];
        for (method, expected) in cases {
            switch_method(&mut preset, method);
            assert_eq!(preset.video_denoise_method, method);
            assert_eq!(
                [
                    preset.video_denoise_param1.as_str(),
                    preset.video_denoise_param2.as_str(),
                    preset.video_denoise_param3.as_str(),
                    preset.video_denoise_param4.as_str(),
                ],
                expected,
                "方式 {method:?} 切换后字段"
            );
        }
        // 命令生成使用 3FUI 默认值，而不是缺省 ffmpeg 默认（nlmeans pc 不再为空）。
        switch_method(&mut preset, DenoiseMethod::Nlmeans);
        let command = ffmpegfreeui_rs_core::command::filters::denoise_filter(&preset)
            .expect("nlmeans 方式应生成滤镜");
        assert_eq!(command, "nlmeans=s=1.0:p=7:pc=0:r=15");
    }
    #[test]
    fn renders_multiple_methods_headless() {
        let cases: [(DenoiseMethod, &str, &str); 5] = [
            (
                DenoiseMethod::Hqdn3d,
                "hqdn3d - 时空域降噪，适合普通噪声",
                "亮度空间强度 luma_spatial 默认 4",
            ),
            (
                DenoiseMethod::Nlmeans,
                "nlmeans - 高级降噪，效果更好速度更慢",
                "降噪强度 s (strength) 默认 1.0",
            ),
            (
                DenoiseMethod::Atadenoise,
                "atadenoise - 轻量级时间域降噪",
                "亮度静态帧加权 0a 默认 0.02",
            ),
            (
                DenoiseMethod::Bm3d,
                "bm3d - 高质量降噪，适合严重噪声",
                "噪声强度 sigma 默认 1",
            ),
            (
                DenoiseMethod::BilateralCuda,
                "bilateral_cuda - CUDA 加速双边滤波（需要专门编译的 ffmpeg）",
                "空间 sigma sigmaS 默认 0.1",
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
