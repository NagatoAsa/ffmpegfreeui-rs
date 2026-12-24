//! 3FUI 内置滤镜构造器。
//!
//! 每个构造器直接返回 ffmpeg 滤镜片段（`Option<String>`，未配置/未选择 → `None`），
//! 公式逐项对齐 3FUI v6.2.42 的 `预设区段_画面帧_v6.vb`、`预设区段_画面效果字幕_v6.vb`、
//! `预设区段_质量色彩音频_v6.vb`、`预设命令行滤镜图_v6.vb`（只读参考）。
//!
//! 纯函数约定：本模块不做「转译模式」路径处理（3FUI 中该逻辑依赖全局设置），
//! 也不做输入文件/输出文件存在性探测之外的副作用；`dry_run` 为真时烧字幕按 3FUI
//! 预览模式返回占位字符（不访问文件系统）。

use crate::preset::{
    EditMethod, FilterIdentifier, FilterOrderItem, PresetV6, SrPanel, SubtitleBurnFilter,
    SubtitleColor, SubtitleFormat, SubtitleSource,
};

/// 3FUI 命令行占位符：输入文件（`输入占位符`）。
pub const INPUT_PLACEHOLDER: &str = "<输入文件>";
/// 3FUI 命令行占位符：输出文件（`输出占位符`）。
pub const OUTPUT_PLACEHOLDER: &str = "<输出文件>";
/// 3FUI 预览模式下外部字幕的占位文本（`<字幕文件 | 预览模式专用字符>`）。
pub const PREVIEW_SUBTITLE_FILE: &str = "<字幕文件 | 预览模式专用字符>";

fn is_blank(value: &str) -> bool {
    value.trim().is_empty()
}

fn some_if_not_empty(value: String) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

/// `JoinNonEmpty`：跳过空白值后以分隔符连接（保留原始值）。
fn join_non_empty(delimiter: &str, values: &[&str]) -> String {
    values
        .iter()
        .filter(|value| !is_blank(value))
        .copied()
        .collect::<Vec<_>>()
        .join(delimiter)
}

/// `JoinNamed`：`key=value` 连接，空白值跳过。
fn join_named(delimiter: &str, pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .filter(|(_, value)| !is_blank(value))
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(delimiter)
}

/// `构造命名滤镜`：无选项时只输出滤镜名（3FUI `TrimEnd("=")` 语义）。
fn named_filter(name: &str, pairs: &[(&str, &str)]) -> String {
    let options = join_named(":", pairs);
    if options.is_empty() {
        name.to_owned()
    } else {
        format!("{name}={options}")
    }
}

/// 缩放滤镜（复刻 `构造缩放滤镜`）：`scale=w:h[:flags=…]` / `scale_cuda=w=:h=:interp_algo=…`。
pub fn scale_filter(preset: &PresetV6) -> Option<String> {
    let scale_name = preset
        .video_resolution_auto_scale_filter
        .trim()
        .to_lowercase();
    let use_cuda = scale_name == "scale_cuda";
    let mut algorithm = preset
        .video_resolution_auto_scale_algorithm
        .trim()
        .to_owned();
    if use_cuda
        && !["nearest", "bilinear", "bicubic", "lanczos"]
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&algorithm))
    {
        algorithm.clear();
    }
    let algorithm_opt = if algorithm.is_empty() {
        String::new()
    } else if use_cuda {
        format!(":interp_algo={algorithm}")
    } else {
        format!(":flags={algorithm}")
    };

    if !preset.video_resolution.is_empty() {
        let resolution = preset.video_resolution.trim().replace('X', "x");
        if use_cuda && resolution.contains('x') {
            let dimensions: Vec<&str> = resolution.split('x').collect();
            if dimensions.len() >= 2 {
                return Some(format!(
                    "scale_cuda=w={}:h={}{algorithm_opt}",
                    dimensions[0], dimensions[1]
                ));
            }
        }
        return Some(format!(
            "scale={}{algorithm_opt}",
            resolution.replace('x', ":")
        ));
    }

    let width = preset.video_resolution_auto_width.as_str();
    let height = preset.video_resolution_auto_height.as_str();
    if width.is_empty() && height.is_empty() {
        return None;
    }
    let width = if width.is_empty() { "-2" } else { width };
    let height = if height.is_empty() { "-2" } else { height };
    if use_cuda {
        Some(format!("scale_cuda=w={width}:h={height}{algorithm_opt}"))
    } else {
        Some(format!("scale={width}:{height}{algorithm_opt}"))
    }
}

/// 裁剪滤镜（复刻 `构造裁剪滤镜`）。
pub fn crop_filter(preset: &PresetV6) -> Option<String> {
    let value = preset.video_resolution_crop_params.trim();
    if value.is_empty() {
        None
    } else {
        Some(format!("crop={value}"))
    }
}

/// 抽帧滤镜（复刻 `构造抽帧滤镜`）。
pub fn mpdecimate_filter(preset: &PresetV6) -> Option<String> {
    let mut options = Vec::new();
    for (name, value) in [
        ("max", preset.video_mpdecimate_max.as_str()),
        ("keep", preset.video_mpdecimate_keep.as_str()),
        ("hi", preset.video_mpdecimate_hi.as_str()),
        ("lo", preset.video_mpdecimate_lo.as_str()),
        ("frac", preset.video_mpdecimate_frac.as_str()),
    ] {
        if !value.is_empty() {
            options.push(format!("{name}={value}"));
        }
    }
    if options.is_empty() {
        None
    } else {
        Some(format!("mpdecimate={}", options.join(":")))
    }
}

/// 插帧选项归一（复刻 `标准化插帧选项值`）：显示文本或参数值均可识别，未知文本原样保留。
fn normalize_interp_option(value: &str, options: &[(&str, &str)]) -> String {
    let text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    for (display, option_value) in options {
        if text == *display || text.eq_ignore_ascii_case(option_value) {
            return (*option_value).to_owned();
        }
    }
    text.to_owned()
}

const INTERP_MODE_OPTIONS: &[(&str, &str)] = &[("两帧加权平均", "blend"), ("运动补偿插值", "mci")];
const INTERP_ME_MODE_OPTIONS: &[(&str, &str)] =
    &[("双向运动估计", "bidir"), ("双侧运动估计", "bilat")];
const INTERP_ME_ALGORITHM_OPTIONS: &[(&str, &str)] = &[
    ("穷举搜索", "esa"),
    ("三步搜索", "tss"),
    ("二维对数搜索", "tdls"),
    ("新三步搜索", "ntss"),
    ("四步搜索", "fss"),
    ("菱形搜索", "ds"),
    ("基于 Hexagon", "hexbs"),
    ("增强的预测区域", "epzs"),
    ("不均匀多六边形", "umh"),
];
const INTERP_MC_MODE_OPTIONS: &[(&str, &str)] =
    &[("重叠块运动补偿", "obmc"), ("加权 obmc", "aobmc")];

/// 插帧滤镜（复刻 `构造插帧滤镜`）。
pub fn minterpolate_filter(preset: &PresetV6) -> Option<String> {
    if preset.video_interp_target_fps.is_empty() {
        return None;
    }
    let mut options = vec![format!("fps={}", preset.video_interp_target_fps)];
    let mode = normalize_interp_option(&preset.video_interp_mode, INTERP_MODE_OPTIONS);
    let me_mode = normalize_interp_option(&preset.video_interp_me_mode, INTERP_ME_MODE_OPTIONS);
    let me = normalize_interp_option(
        &preset.video_interp_me_algorithm,
        INTERP_ME_ALGORITHM_OPTIONS,
    );
    let mc_mode = normalize_interp_option(&preset.video_interp_mc_mode, INTERP_MC_MODE_OPTIONS);
    if !mode.is_empty() {
        options.push(format!("mi_mode={mode}"));
    }
    if !me_mode.is_empty() {
        options.push(format!("me_mode={me_mode}"));
    }
    if !me.is_empty() {
        options.push(format!("me={me}"));
    }
    if !mc_mode.is_empty() {
        options.push(format!("mc_mode={mc_mode}"));
    }
    if preset.video_interp_variable_block {
        options.push("vsbmc=1".to_owned());
    }
    if !preset.video_interp_block_size.is_empty() {
        options.push(format!("mb_size={}", preset.video_interp_block_size));
    }
    if !preset.video_interp_search_range.is_empty() {
        options.push(format!("search_param={}", preset.video_interp_search_range));
    }
    if !preset.video_interp_scene_change_strength.is_empty() {
        options.push(format!(
            "scd_threshold={}",
            preset.video_interp_scene_change_strength
        ));
    }
    Some(format!("minterpolate={}", options.join(":")))
}

/// NV FRUC 滤镜（复刻 `构造NVFRUC滤镜`）：perf/grid 白名单过滤。
pub fn fruc_vulkan_filter(preset: &PresetV6) -> Option<String> {
    if is_blank(&preset.video_nv_fruc_target_fps) {
        return None;
    }
    let mut options = vec![format!("fps={}", preset.video_nv_fruc_target_fps.trim())];
    let perf = preset.video_nv_fruc_quality_speed.trim().to_lowercase();
    if ["slow", "medium", "fast"].contains(&perf.as_str()) {
        options.push(format!("perf={perf}"));
    }
    let grid = preset.video_nv_fruc_grid_size.trim().to_lowercase();
    if ["auto", "1", "2", "4", "8"].contains(&grid.as_str()) {
        options.push(format!("grid={grid}"));
    }
    Some(format!("fruc_vulkan={}", options.join(":")))
}

/// 动态模糊滤镜（复刻 `构造动态模糊滤镜`）：tmix。
pub fn tmix_filter(preset: &PresetV6) -> Option<String> {
    if preset.video_tmix_frames.is_empty() {
        return None;
    }
    let mut options = vec![format!("frames={}", preset.video_tmix_frames)];
    if !preset.video_tmix_weights.is_empty() {
        options.push(format!("weights={}", preset.video_tmix_weights));
    }
    if !preset.video_tmix_scale.is_empty() {
        options.push(format!("scale={}", preset.video_tmix_scale));
    }
    if !preset.video_tmix_planes.is_empty() {
        options.push(format!("planes={}", preset.video_tmix_planes));
    }
    Some(format!("tmix={}", options.join(":")))
}

fn sr_panel_filter(panel: &SrPanel) -> Option<String> {
    let mut options = Vec::new();
    if !panel.target_width.is_empty() {
        options.push(format!("w={}", panel.target_width));
    }
    if !panel.target_height.is_empty() {
        options.push(format!("h={}", panel.target_height));
    }
    if !panel.upscale_algorithm.is_empty() {
        options.push(format!("upscaler={}", panel.upscale_algorithm));
    }
    if !panel.downscale_algorithm.is_empty() {
        options.push(format!("downscaler={}", panel.downscale_algorithm));
    }
    if !panel.antiringing_strength.is_empty() {
        options.push(format!("antiringing={}", panel.antiringing_strength));
    }
    if !panel.shader_path.is_empty() {
        options.push(format!(
            "custom_shader_path='{}'",
            escape_subtitle_value(&panel.shader_path)
        ));
    }
    if options.is_empty() {
        None
    } else {
        Some(format!("libplacebo={}", options.join(":")))
    }
}

/// 超分滤镜（复刻 `构造超分滤镜`）：策略组优先于直接面板，多个 libplacebo 以 `,` 连接。
pub fn libplacebo_superres_filter(preset: &PresetV6) -> Option<String> {
    let panels: Vec<&SrPanel> = if !preset.video_sr_strategy_group.is_empty() {
        preset.video_sr_strategy_group.iter().collect()
    } else {
        vec![&preset.video_sr_direct_panel]
    };
    let fragments: Vec<String> = panels
        .iter()
        .filter_map(|panel| sr_panel_filter(panel))
        .collect();
    if fragments.is_empty() {
        None
    } else {
        Some(fragments.join(","))
    }
}

/// 降噪滤镜（复刻 `构造降噪滤镜`）。
pub fn denoise_filter(preset: &PresetV6) -> Option<String> {
    let p1 = preset.video_denoise_param1.as_str();
    let p2 = preset.video_denoise_param2.as_str();
    let p3 = preset.video_denoise_param3.as_str();
    let p4 = preset.video_denoise_param4.as_str();
    let result = match preset.video_denoise_method {
        crate::preset::DenoiseMethod::Hqdn3d => {
            let values = join_non_empty(":", &[p1, p2, p3, p4]);
            if values.is_empty() {
                "hqdn3d".to_owned()
            } else {
                format!("hqdn3d={values}")
            }
        }
        crate::preset::DenoiseMethod::Nlmeans => {
            named_filter("nlmeans", &[("s", p1), ("p", p2), ("pc", p3), ("r", p4)])
        }
        crate::preset::DenoiseMethod::Atadenoise => named_filter(
            "atadenoise",
            &[("0a", p1), ("0b", p2), ("1a", p3), ("1b", p4)],
        ),
        crate::preset::DenoiseMethod::Bm3d => named_filter(
            "bm3d",
            &[("sigma", p1), ("block", p2), ("bstep", p3), ("group", p4)],
        ),
        crate::preset::DenoiseMethod::BilateralCuda => named_filter(
            "bilateral_cuda",
            &[("sigmaS", p1), ("sigmaR", p2), ("window_size", p3)],
        ),
        _ => return None,
    };
    Some(result)
}

/// 锐化滤镜（复刻 `构造锐化滤镜`）。
pub fn sharpen_filter(preset: &PresetV6) -> Option<String> {
    let p1 = preset.video_sharpen_param1.as_str();
    let p2 = preset.video_sharpen_param2.as_str();
    let p3 = preset.video_sharpen_param3.as_str();
    let result = match preset.video_sharpen_method {
        crate::preset::SharpenMethod::Cas => {
            named_filter("cas", &[("strength", p1), ("planes", p2)])
        }
        crate::preset::SharpenMethod::Unsharp => {
            let values = join_non_empty(":", &[p1, p2, p3]);
            if values.is_empty() {
                "unsharp".to_owned()
            } else {
                format!("unsharp={values}")
            }
        }
        _ => return None,
    };
    Some(result)
}

/// 胶片颗粒 noise 滤镜（复刻 `构造胶片颗粒滤镜` 的 3 种 noise 变体）。
pub fn noise_film_filter(preset: &PresetV6) -> Option<String> {
    let p1 = preset.video_film_grain_param1.as_str();
    let p2 = preset.video_film_grain_param2.as_str();
    let p3 = preset.video_film_grain_param3.as_str();
    let result = match preset.video_film_grain_method {
        crate::preset::FilmGrainMethod::NoiseAllPlanesDynamicUniform => named_filter(
            "noise",
            &[
                ("alls", p1),
                ("allf", if !p1.is_empty() { "t+u" } else { "" }),
                ("all_seed", p2),
            ],
        ),
        crate::preset::FilmGrainMethod::NoiseLumaDynamic => named_filter(
            "noise",
            &[
                ("c0s", p1),
                ("c0f", if !p1.is_empty() { "t+u" } else { "" }),
                ("c1s", p2),
                ("c1f", if !p2.is_empty() { "t+u" } else { "" }),
                ("c2s", p2),
                ("c2f", if !p2.is_empty() { "t+u" } else { "" }),
                ("all_seed", p3),
            ],
        ),
        crate::preset::FilmGrainMethod::NoiseSoftAverage => named_filter(
            "noise",
            &[
                ("alls", p1),
                ("allf", if !p1.is_empty() { "t+a+u" } else { "" }),
                ("all_seed", p2),
            ],
        ),
        _ => return None,
    };
    Some(result)
}

/// libplacebo 应用片源胶片颗粒元数据（`libplacebo=apply_filmgrain=true`）。
pub fn libplacebo_grain_filter(preset: &PresetV6) -> Option<String> {
    if preset.video_film_grain_method
        == crate::preset::FilmGrainMethod::LibplaceboApplyFilmGrainMetadata
    {
        Some("libplacebo=apply_filmgrain=true".to_owned())
    } else {
        None
    }
}

/// 胶片颗粒滤镜分发（noise 变体或 libplacebo 元数据）。
pub fn film_grain_filter(preset: &PresetV6) -> Option<String> {
    libplacebo_grain_filter(preset).or_else(|| noise_film_filter(preset))
}

/// 平滑断层滤镜（复刻 `构造平滑断层滤镜`）。
pub fn deband_filter(preset: &PresetV6) -> Option<String> {
    let p1 = preset.video_deband_param1.as_str();
    let p2 = preset.video_deband_param2.as_str();
    let p3 = preset.video_deband_param3.as_str();
    let p4 = preset.video_deband_param4.as_str();
    match preset.video_deband_method {
        crate::preset::DebandMethod::DebandStandard | crate::preset::DebandMethod::DebandStrong => {
            Some(named_filter(
                "deband",
                &[
                    ("1thr", p1),
                    ("2thr", p1),
                    ("3thr", p1),
                    ("range", p2),
                    ("direction", p3),
                    ("blur", "1"),
                    ("coupling", p4),
                ],
            ))
        }
        crate::preset::DebandMethod::GradfunFast => gradfun_filter(preset),
        crate::preset::DebandMethod::LibplaceboGpuDebandGrain => libplacebo_deband_filter(preset),
        _ => None,
    }
}

/// gradfun 快速渐变平滑（仅 `gradfun_快速渐变平滑` 方式）。
pub fn gradfun_filter(preset: &PresetV6) -> Option<String> {
    if preset.video_deband_method != crate::preset::DebandMethod::GradfunFast {
        return None;
    }
    Some(named_filter(
        "gradfun",
        &[
            ("strength", preset.video_deband_param1.as_str()),
            ("radius", preset.video_deband_param2.as_str()),
        ],
    ))
}

/// libplacebo GPU 去色带加颗粒（仅 `libplacebo_GPU去色带加颗粒` 方式）。
pub fn libplacebo_deband_filter(preset: &PresetV6) -> Option<String> {
    if preset.video_deband_method != crate::preset::DebandMethod::LibplaceboGpuDebandGrain {
        return None;
    }
    Some(named_filter(
        "libplacebo",
        &[
            ("deband", "true"),
            ("deband_iterations", preset.video_deband_param1.as_str()),
            ("deband_threshold", preset.video_deband_param2.as_str()),
            ("deband_radius", preset.video_deband_param3.as_str()),
            ("deband_grain", preset.video_deband_param4.as_str()),
        ],
    ))
}

/// 扫描方式滤镜（复刻 `构造扫描方式滤镜`，含多滤镜固定串）。
pub fn interlace_filter(preset: &PresetV6) -> Option<String> {
    use crate::preset::ScanMethod;
    let text = match preset.video_scan_method {
        ScanMethod::YadifFrameAutoSpatial | ScanMethod::PalStandardDeinterlace => {
            "yadif=mode=send_frame:parity=auto:deint=all"
        }
        ScanMethod::YadifFrameTffSpatial => "yadif=mode=send_frame:parity=tff:deint=all",
        ScanMethod::YadifFrameBffSpatial => "yadif=mode=send_frame:parity=bff:deint=all",
        ScanMethod::TinterlaceTop => "tinterlace=mode=interleave_top",
        ScanMethod::TinterlaceBottom => "tinterlace=mode=interleave_bottom",
        ScanMethod::NtscStandardIvTc => "fieldmatch,yadif=deint=interlaced,decimate",
        ScanMethod::NtscPureInterlaced | ScanMethod::PalStandardDeinterlaceDouble => {
            "yadif=mode=send_field:parity=auto:deint=all"
        }
        ScanMethod::NtscAutoPulldownTo25 => "pullup=jl=1:jr=1,fps=25",
        ScanMethod::PalHighQualityDeinterlace => "bwdif=mode=send_frame:parity=auto:deint=all",
        ScanMethod::PalHighQualityDeinterlaceDouble => {
            "bwdif=mode=send_field:parity=auto:deint=all"
        }
        ScanMethod::YadifCudaAuto => "yadif_cuda=mode=send_frame:parity=auto:deint=all",
        ScanMethod::BwdifCudaAuto => "bwdif_cuda=mode=send_frame:parity=auto:deint=all",
        _ => return None,
    };
    Some(text.to_owned())
}

/// 画面翻转滤镜（复刻 `构造翻转滤镜`）：角度与镜像以 `,` 连接。
pub fn flip_filter(preset: &PresetV6) -> Option<String> {
    use crate::preset::{FlipMirror, FlipRotation};
    let mut filters: Vec<&str> = Vec::new();
    match preset.video_flip_rotation {
        FlipRotation::Clockwise90 => filters.push("transpose=1"),
        FlipRotation::Clockwise180 => filters.extend(["transpose=1", "transpose=1"]),
        FlipRotation::Clockwise270 => filters.extend(["transpose=1", "transpose=1", "transpose=1"]),
        FlipRotation::CounterClockwise90 => filters.push("transpose=2"),
        FlipRotation::CounterClockwise180 => filters.extend(["transpose=2", "transpose=2"]),
        FlipRotation::CounterClockwise270 => {
            filters.extend(["transpose=2", "transpose=2", "transpose=2"])
        }
        _ => {}
    }
    match preset.video_flip_mirror {
        FlipMirror::Horizontal => filters.push("hflip"),
        FlipMirror::Vertical => filters.push("vflip"),
        _ => {}
    }
    if filters.is_empty() {
        None
    } else {
        Some(filters.join(","))
    }
}

/// 像素格式预先转换（复刻 `构造像素格式预先转换滤镜`）：`format=<像素格式>`。
pub fn format_convert_filter(preset: &PresetV6) -> Option<String> {
    let value = preset.color_pixel_format_preconvert.trim();
    if value.is_empty() {
        None
    } else {
        Some(format!("format={value}"))
    }
}

/// 像素格式预先转换（[`format_convert_filter`] 的语义化别名）。
pub fn pixel_format_preconvert_filter(preset: &PresetV6) -> Option<String> {
    format_convert_filter(preset)
}

pub(crate) fn normalized_color_value(value: &str) -> String {
    let raw = value.trim();
    if raw.eq_ignore_ascii_case("auto") {
        String::new()
    } else {
        raw.to_owned()
    }
}

pub(crate) fn normalized_color_range(value: &str) -> String {
    let raw = normalized_color_value(value);
    if raw.is_empty() {
        return raw;
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("tv") || raw.contains("有限") || lower.contains("limited") {
        "tv".to_owned()
    } else if lower.starts_with("pc") || raw.contains("全范围") || lower.contains("full") {
        "pc".to_owned()
    } else {
        raw
    }
}

fn color_matrix_value(value: &str) -> String {
    let raw = normalized_color_value(value);
    if raw.eq_ignore_ascii_case("rgb") {
        "gbr".to_owned()
    } else {
        raw
    }
}

fn color_filter_name(preset: &PresetV6) -> String {
    let choice = preset.color_filter_choice.trim();
    if !choice.is_empty() {
        return choice.to_owned();
    }
    if !normalized_color_value(&preset.color_primaries).is_empty()
        || !normalized_color_value(&preset.color_transfer).is_empty()
        || !normalized_color_range(&preset.color_range).is_empty()
        || !normalized_color_value(&preset.color_tonemap_algorithm).is_empty()
    {
        "libplacebo".to_owned()
    } else if !color_matrix_value(&preset.color_matrix).is_empty() {
        "colorspace".to_owned()
    } else {
        "libplacebo".to_owned()
    }
}

fn color_conversion_disabled(preset: &PresetV6) -> bool {
    preset.color_process_mode.trim() == "仅写入元数据"
}

/// colorspace 滤镜（`space/primaries/trc/range`）。
pub fn colorspace_filter(preset: &PresetV6) -> Option<String> {
    if color_conversion_disabled(preset) {
        return None;
    }
    let mut options = Vec::new();
    let matrix = color_matrix_value(&preset.color_matrix);
    let primaries = normalized_color_value(&preset.color_primaries);
    let transfer = normalized_color_value(&preset.color_transfer);
    let range = normalized_color_range(&preset.color_range);
    if !matrix.is_empty() {
        options.push(format!("space={matrix}"));
    }
    if !primaries.is_empty() {
        options.push(format!("primaries={primaries}"));
    }
    if !transfer.is_empty() {
        options.push(format!("trc={transfer}"));
    }
    if !range.is_empty() {
        options.push(format!("range={range}"));
    }
    if options.is_empty() {
        None
    } else {
        Some(format!("colorspace={}", options.join(":")))
    }
}

/// zscale 滤镜（`matrix/primaries/transfer/range`）。
pub fn zscale_filter(preset: &PresetV6) -> Option<String> {
    if color_conversion_disabled(preset) {
        return None;
    }
    let mut options = Vec::new();
    let matrix = color_matrix_value(&preset.color_matrix);
    let primaries = normalized_color_value(&preset.color_primaries);
    let transfer = normalized_color_value(&preset.color_transfer);
    let range = normalized_color_range(&preset.color_range);
    if !matrix.is_empty() {
        options.push(format!("matrix={matrix}"));
    }
    if !primaries.is_empty() {
        options.push(format!("primaries={primaries}"));
    }
    if !transfer.is_empty() {
        options.push(format!("transfer={transfer}"));
    }
    if !range.is_empty() {
        options.push(format!("range={range}"));
    }
    if options.is_empty() {
        None
    } else {
        Some(format!("zscale={}", options.join(":")))
    }
}

/// libplacebo 色彩转换滤镜（`colorspace/color_primaries/color_trc/range/tonemapping`）。
pub fn libplacebo_color_filter(preset: &PresetV6) -> Option<String> {
    if color_conversion_disabled(preset) {
        return None;
    }
    let mut options = Vec::new();
    let matrix = color_matrix_value(&preset.color_matrix);
    let primaries = normalized_color_value(&preset.color_primaries);
    let transfer = normalized_color_value(&preset.color_transfer);
    let range = normalized_color_range(&preset.color_range);
    let tonemap = normalized_color_value(&preset.color_tonemap_algorithm);
    if !matrix.is_empty() {
        options.push(format!("colorspace={matrix}"));
    }
    if !primaries.is_empty() {
        options.push(format!("color_primaries={primaries}"));
    }
    if !transfer.is_empty() {
        options.push(format!("color_trc={transfer}"));
    }
    if !range.is_empty() {
        options.push(format!("range={range}"));
    }
    if !tonemap.is_empty() {
        options.push(format!("tonemapping={tonemap}"));
    }
    if options.is_empty() {
        None
    } else {
        Some(format!("libplacebo={}", options.join(":")))
    }
}

/// 色彩转换滤镜（复刻 `构造色彩转换滤镜`：处理方式/滤镜选择双轨 + `auto` 丢弃 + `rgb→gbr`）。
pub fn color_convert_filter(preset: &PresetV6) -> Option<String> {
    if color_conversion_disabled(preset) {
        return None;
    }
    let filter_name = color_filter_name(preset);
    match filter_name.to_lowercase().as_str() {
        "colorspace" => colorspace_filter(preset),
        "zscale" => zscale_filter(preset),
        "libplacebo" => libplacebo_color_filter(preset),
        _ => {
            // 自定义滤镜名：使用通用 matrix/primaries/transfer/range 键
            let mut options = Vec::new();
            let matrix = color_matrix_value(&preset.color_matrix);
            let primaries = normalized_color_value(&preset.color_primaries);
            let transfer = normalized_color_value(&preset.color_transfer);
            let range = normalized_color_range(&preset.color_range);
            if !matrix.is_empty() {
                options.push(format!("matrix={matrix}"));
            }
            if !primaries.is_empty() {
                options.push(format!("primaries={primaries}"));
            }
            if !transfer.is_empty() {
                options.push(format!("transfer={transfer}"));
            }
            if !range.is_empty() {
                options.push(format!("range={range}"));
            }
            if options.is_empty() {
                None
            } else {
                Some(format!("{filter_name}={}", options.join(":")))
            }
        }
    }
}

/// 调色滤镜（复刻 `构造调色滤镜`）：eq。
pub fn eq_filter(preset: &PresetV6) -> Option<String> {
    let mut options = Vec::new();
    if preset.color_adjust_brightness_enabled && !preset.color_brightness.is_empty() {
        options.push(format!("brightness={}", preset.color_brightness));
    }
    if preset.color_adjust_contrast_enabled && !preset.color_contrast.is_empty() {
        options.push(format!("contrast={}", preset.color_contrast));
    }
    if preset.color_adjust_saturation_enabled && !preset.color_saturation.is_empty() {
        options.push(format!("saturation={}", preset.color_saturation));
    }
    if preset.color_adjust_gamma_enabled && !preset.color_gamma.is_empty() {
        options.push(format!("gamma={}", preset.color_gamma));
    }
    if options.is_empty() {
        None
    } else {
        Some(format!("eq={}", options.join(":")))
    }
}

/// 响度标准化滤镜（复刻 `构造响度滤镜`）：loudnorm。
pub fn loudnorm_filter(preset: &PresetV6) -> Option<String> {
    let mut options = Vec::new();
    if preset.loudnorm_target_enabled && !preset.loudnorm_target.is_empty() {
        options.push(format!("I={}", preset.loudnorm_target));
    }
    if preset.loudnorm_range_enabled && !preset.loudnorm_range.is_empty() {
        options.push(format!("LRA={}", preset.loudnorm_range));
    }
    if preset.loudnorm_peak_enabled && !preset.loudnorm_peak.is_empty() {
        options.push(format!("TP={}", preset.loudnorm_peak));
    }
    if options.is_empty() {
        None
    } else {
        Some(format!("loudnorm={}", options.join(":")))
    }
}

/// 音频声道格式转换（`aformat=channel_layouts=`）。
pub fn aformat_filter(preset: &PresetV6) -> Option<String> {
    if preset.audio_channels.is_empty() {
        None
    } else {
        Some(format!("aformat=channel_layouts={}", preset.audio_channels))
    }
}

/// 共享 FFmpeg 时间解析入口（纯数字秒 / `mm:ss` / `hh:mm:ss`），实现见 [`crate::ffmpeg_time`]。
pub fn parse_time_seconds_public(value: &str) -> Option<f64> {
    crate::ffmpeg_time::parse_time_seconds(value)
}

/// 3FUI `FormatSeconds`：`0.######`（最多 6 位小数、去掉尾随 0）。
pub fn format_seconds(seconds: f64) -> String {
    if !seconds.is_finite() {
        return "0".to_owned();
    }
    let negative = seconds < 0.0;
    let mut text = format!("{:.6}", seconds.abs());
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text.is_empty() || text == "0" {
        "0".to_owned()
    } else if negative {
        format!("-{text}")
    } else {
        text
    }
}

/// 3FUI `转换Trim时间值`：时间文本 → 秒（`0.######`）；无法解析且含 `:` 时视为非法。
pub fn convert_trim_time_value(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return String::new();
    }
    if let Some(seconds) = crate::ffmpeg_time::parse_time_seconds(raw) {
        return format_seconds(seconds);
    }
    if raw.contains(':') {
        return String::new();
    }
    raw.to_owned()
}

/// Trim 滤镜（复刻 `构造Trim滤镜`，含「剔除中间」→ select/aselect 分支）。
pub fn trim_filter(preset: &PresetV6, audio: bool) -> Option<String> {
    match preset.clip_method {
        EditMethod::RemoveMiddle => select_filter(preset, audio),
        EditMethod::TrimFilter => {
            let start = convert_trim_time_value(&preset.clip_start);
            let end = convert_trim_time_value(&preset.clip_end);
            let mut options = Vec::new();
            if !start.is_empty() {
                options.push(format!("start={start}"));
            }
            if !end.is_empty() {
                options.push(format!("end={end}"));
            }
            if options.is_empty() {
                return None;
            }
            if audio {
                Some(format!("atrim={},asetpts=PTS-STARTPTS", options.join(":")))
            } else {
                Some(format!("trim={},setpts=PTS-STARTPTS", options.join(":")))
            }
        }
        _ => None,
    }
}

/// select/aselect 滤镜（复刻 `构造剔除中间滤镜`：双端左闭右开，仅出点保留恰在出点的帧）。
pub fn select_filter(preset: &PresetV6, audio: bool) -> Option<String> {
    if preset.clip_method != EditMethod::RemoveMiddle {
        return None;
    }
    let start = convert_trim_time_value(&preset.clip_start);
    let end = convert_trim_time_value(&preset.clip_end);
    if start.is_empty() && end.is_empty() {
        return None;
    }
    let expression = if !start.is_empty() && !end.is_empty() {
        format!("lt(t,{start})+gte(t,{end})")
    } else if !start.is_empty() {
        format!("lt(t,{start})")
    } else {
        format!("gte(t,{end})")
    };
    if audio {
        Some(format!("aselect='{expression}',asetpts=N/SR/TB"))
    } else {
        Some(format!("select='{expression}',setpts=N/FRAME_RATE/TB"))
    }
}

fn last_path_separator(value: &str) -> Option<usize> {
    value.rfind(['/', '\\'])
}

fn directory_preserving(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    match last_path_separator(value) {
        None => String::new(),
        Some(0) => value[..1].to_owned(),
        Some(index) => value[..index].to_owned(),
    }
}

fn file_name_preserving(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    match last_path_separator(value) {
        None => value.to_owned(),
        Some(index) if index >= value.len() - 1 => String::new(),
        Some(index) => value[index + 1..].to_owned(),
    }
}

fn file_name_without_extension_preserving(value: &str) -> String {
    let name = file_name_preserving(value);
    if name.is_empty() {
        return name;
    }
    match name.rfind('.') {
        Some(0) | None => name,
        Some(index) => name[..index].to_owned(),
    }
}

fn without_extension_preserving(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let directory = directory_preserving(value);
    let name = file_name_without_extension_preserving(value);
    if name.is_empty() {
        return String::new();
    }
    merge_path_preserving(&directory, &name, value)
}

fn merge_path_preserving(directory: &str, file_name: &str, style_source: &str) -> String {
    if directory.is_empty() {
        return file_name.to_owned();
    }
    if file_name.is_empty() {
        return directory.to_owned();
    }
    if directory.ends_with('/') || directory.ends_with('\\') {
        return format!("{directory}{file_name}");
    }
    let separator = if style_source.contains('/') && !style_source.contains('\\') {
        "/"
    } else {
        "\\"
    };
    format!("{directory}{separator}{file_name}")
}

/// 3FUI `将路径转换为FFmpeg滤镜接受的格式`（滤镜层路径转义，处理 UNC/盘符/反斜杠）。
pub fn convert_filter_path(path: &str) -> String {
    if path.is_empty() {
        return path.to_owned();
    }
    if let Some(rest) = path.strip_prefix("\\\\") {
        return format!("\\\\{}", rest.replace('\\', "\\\\"));
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        let drive = &path[..1];
        let rest = &path[2..];
        return format!("{drive}\\:{}", rest.replace('\\', "\\\\"));
    }
    path.replace('\\', "\\\\")
}

/// 3FUI `转义字幕滤镜值`：占位符原样返回，否则滤镜路径转义后再转义单引号。
pub fn escape_subtitle_value(value: &str) -> String {
    if value.starts_with('<') && value.ends_with('>') {
        return value.to_owned();
    }
    convert_filter_path(value).replace('\'', "\\'")
}

fn is_input_placeholder(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed == INPUT_PLACEHOLDER || trimmed == "<InputFile>"
}

/// 3FUI `应用自定义参数通配字符串`：按固定顺序替换输入/输出路径占位符。
pub fn apply_custom_placeholders(value: &str, input_file: &str, output_file: &str) -> String {
    let input_path = input_file.to_owned();
    let output_path = output_file.to_owned();
    let input_is_placeholder = is_input_placeholder(&input_path);
    let input_without_extension = if input_is_placeholder {
        "<InputFileWithOutExtension>".to_owned()
    } else {
        without_extension_preserving(&input_path)
    };
    let input_path_only = if input_is_placeholder {
        "<InputFilePath>".to_owned()
    } else {
        directory_preserving(&input_path)
    };
    let input_file_name = if input_is_placeholder {
        "<InputFileName>".to_owned()
    } else {
        file_name_preserving(&input_path)
    };
    let input_name_without_extension = if input_is_placeholder {
        "<InputFileNameWithOutExtension>".to_owned()
    } else {
        file_name_without_extension_preserving(&input_path)
    };
    let escaped_without_extension = if input_is_placeholder {
        "<\\InputFileWithOutExtension>".to_owned()
    } else {
        convert_filter_path(&input_without_extension)
    };
    let escaped_path = if input_is_placeholder {
        "<\\InputFilePath>".to_owned()
    } else {
        convert_filter_path(&input_path_only)
    };

    value
        .replace("<\\InputFileWithOutExtension>", &escaped_without_extension)
        .replace("<\\InputFilePath>", &escaped_path)
        .replace("<InputFileWithOutExtension>", &input_without_extension)
        .replace(
            "<InputFileNameWithOutExtension>",
            &input_name_without_extension,
        )
        .replace("<InputFilePath>", &input_path_only)
        .replace("<InputFileName>", &input_file_name)
        .replace("<InputFile>", &input_path)
        .replace("<OutputFile>", &output_path)
        .replace(INPUT_PLACEHOLDER, &input_path)
        .replace(OUTPUT_PLACEHOLDER, &output_path)
}

/// 3FUI `字幕颜色已设置`（`预设面板总览_兼容性_v6.vb:119-122`）：
/// `已设置 OrElse A<>255 OrElse R<>0 OrElse G<>0 OrElse B<>0`。
pub fn subtitle_color_is_set(color: &SubtitleColor) -> bool {
    color.is_set || color.a != 255 || color.r != 0 || color.g != 0 || color.b != 0
}

fn color_channel(value: i32) -> i32 {
    value.clamp(0, 255)
}

/// `添加字幕颜色样式`：ASS 颜色顺序为 `&HAABBGGRR`。
fn add_subtitle_color_style(styles: &mut Vec<String>, name: &str, color: &SubtitleColor) {
    if !subtitle_color_is_set(color) {
        return;
    }
    styles.push(format!(
        "{name}=&H{:02X}{:02X}{:02X}{:02X}",
        color_channel(color.a),
        color_channel(color.b),
        color_channel(color.g),
        color_channel(color.r)
    ));
}

/// 3FUI `解析外部字幕文件`：按格式优先级探测候选文件；预览模式返回占位字符。
fn resolve_external_subtitle(preset: &PresetV6, input_file: &str, dry_run: bool) -> String {
    if dry_run || is_input_placeholder(input_file) || input_file.trim().is_empty() {
        return PREVIEW_SUBTITLE_FILE.to_owned();
    }
    let position = if is_blank(&preset.subtitle_external_folder) {
        directory_preserving(input_file)
    } else {
        preset.subtitle_external_folder.clone()
    };
    let name = if is_blank(&preset.subtitle_external_file_name) {
        file_name_without_extension_preserving(input_file)
    } else {
        preset.subtitle_external_file_name.clone()
    };
    if is_blank(&name) {
        return String::new();
    }

    let mut formats: Vec<SubtitleFormat> = Vec::new();
    for format in &preset.subtitle_format_priority {
        if *format != SubtitleFormat::NotSelected && !formats.contains(format) {
            formats.push(*format);
        }
    }
    if formats.is_empty() {
        formats.extend([
            SubtitleFormat::Srt,
            SubtitleFormat::Ass,
            SubtitleFormat::Ssa,
        ]);
    }
    for format in formats {
        let extension = format.as_3fui_name().to_lowercase();
        let file_name = format!("{name}.{extension}");
        let candidate = if is_blank(&position) {
            file_name
        } else {
            merge_path_preserving(&position, &file_name, &position)
        };
        if std::path::Path::new(&candidate).is_file() {
            return candidate;
        }
    }
    String::new()
}

fn path_extension(value: &str) -> String {
    let name = file_name_preserving(value);
    match name.rfind('.') {
        Some(index) if index + 1 < name.len() => name[index..].to_lowercase(),
        _ => String::new(),
    }
}

/// `获取烧字幕滤镜名`：`ass`/`subtitles` 的选择规则。
fn subtitle_filter_name(
    preset: &PresetV6,
    subtitle_file: &str,
    need_embedded_stream: bool,
    need_force_style: bool,
) -> String {
    if preset.subtitle_burn_filter != SubtitleBurnFilter::Ass {
        return "subtitles".to_owned();
    }
    if need_embedded_stream || need_force_style {
        return "subtitles".to_owned();
    }
    let extension = path_extension(subtitle_file);
    if extension == ".ass" || extension == ".ssa" {
        return "ass".to_owned();
    }
    if is_input_placeholder(subtitle_file) || extension.is_empty() {
        return "ass".to_owned();
    }
    "subtitles".to_owned()
}

/// 烧录字幕滤镜（复刻 `构造烧字幕滤镜`，含 force_style/颜色/外部字幕探测）。
pub fn burn_subtitles_filter(preset: &PresetV6, input_file: &str, dry_run: bool) -> Option<String> {
    if !preset.subtitle_custom_filter.is_empty() {
        let applied = apply_custom_placeholders(
            &preset.subtitle_custom_filter,
            input_file,
            OUTPUT_PLACEHOLDER,
        );
        return some_if_not_empty(applied.trim().to_owned());
    }
    if preset.subtitle_burn_filter == SubtitleBurnFilter::NotSelected {
        return None;
    }

    let mut parameters: Vec<String> = Vec::new();
    let mut styles: Vec<String> = Vec::new();
    let mut subtitle_file = String::new();
    let mut need_embedded_stream = false;
    let mut has_source = false;

    if preset.subtitle_source == SubtitleSource::ExternalFile {
        subtitle_file = resolve_external_subtitle(preset, input_file, dry_run);
        if !subtitle_file.is_empty() {
            has_source = true;
            parameters.push(format!(
                "filename='{}'",
                escape_subtitle_value(&subtitle_file)
            ));
        }
    }
    if preset.subtitle_source == SubtitleSource::EmbeddedStream
        && !preset.subtitle_embedded_stream.is_empty()
    {
        need_embedded_stream = true;
        has_source = true;
        parameters.push(format!("filename='{}'", escape_subtitle_value(input_file)));
        parameters.push(format!("stream_index={}", preset.subtitle_embedded_stream));
    }
    if !has_source {
        return None;
    }

    if !preset.subtitle_fonts_dir.is_empty() {
        parameters.push(format!(
            "fontsdir='{}'",
            escape_subtitle_value(&preset.subtitle_fonts_dir)
        ));
    }
    if !preset.subtitle_style_name.is_empty() {
        styles.push(format!("FontName={}", preset.subtitle_style_name));
    }
    if preset.subtitle_style_size != 0.0 {
        styles.push(format!("FontSize={}", preset.subtitle_style_size));
    }
    if preset.subtitle_style_bold {
        styles.push("Bold=-1".to_owned());
    }
    if preset.subtitle_style_italic {
        styles.push("Italic=-1".to_owned());
    }
    if preset.subtitle_style_underline {
        styles.push("Underline=-1".to_owned());
    }
    if preset.subtitle_style_strikeout {
        styles.push("StrikeOut=-1".to_owned());
    }
    match preset.subtitle_border_style {
        crate::preset::SubtitleBorderStyle::OutlineShadow => {
            styles.push("BorderStyle=1".to_owned())
        }
        crate::preset::SubtitleBorderStyle::BackgroundBox => {
            styles.push("BorderStyle=3".to_owned())
        }
        _ => {}
    }
    if !preset.subtitle_outline_width.is_empty() {
        styles.push(format!("Outline={}", preset.subtitle_outline_width));
    }
    if !preset.subtitle_shadow_distance.is_empty() {
        styles.push(format!("Shadow={}", preset.subtitle_shadow_distance));
    }
    add_subtitle_color_style(&mut styles, "PrimaryColour", &preset.subtitle_primary_color);
    add_subtitle_color_style(
        &mut styles,
        "SecondaryColour",
        &preset.subtitle_secondary_color,
    );
    add_subtitle_color_style(&mut styles, "OutlineColour", &preset.subtitle_outline_color);
    add_subtitle_color_style(&mut styles, "BackColour", &preset.subtitle_background_color);
    if preset.subtitle_alignment != crate::preset::SubtitleAlignment::NotSelected {
        styles.push(format!("Alignment={}", preset.subtitle_alignment.as_i32()));
    }
    if !preset.subtitle_margin_vertical.is_empty() {
        styles.push(format!("MarginV={}", preset.subtitle_margin_vertical));
    }
    if !preset.subtitle_margin_left.is_empty() {
        styles.push(format!("MarginL={}", preset.subtitle_margin_left));
    }
    if !preset.subtitle_margin_right.is_empty() {
        styles.push(format!("MarginR={}", preset.subtitle_margin_right));
    }
    if !preset.subtitle_spacing.is_empty() {
        styles.push(format!("Spacing={}", preset.subtitle_spacing));
    }
    if !preset.subtitle_line_spacing.is_empty() {
        styles.push(format!("LineSpacing={}", preset.subtitle_line_spacing));
    }
    if !preset.subtitle_extra_style.is_empty() {
        styles.push(preset.subtitle_extra_style.clone());
    }
    if !styles.is_empty() {
        parameters.push(format!(
            "force_style='{}'",
            styles.join(",").replace('\'', "\\'")
        ));
    }

    let name = subtitle_filter_name(
        preset,
        &subtitle_file,
        need_embedded_stream,
        !styles.is_empty(),
    );
    if parameters.is_empty() {
        Some(name)
    } else {
        Some(format!("{name}={}", parameters.join(":")))
    }
}

/// 按滤镜标识符构造内置滤镜片段（自定义滤镜/音频重采样/未知标识符返回 `None`）。
///
/// `input_file` 同时用于内嵌字幕流文件名占位符替换；`dry_run` 为真时烧字幕不做文件探测。
pub fn build_builtin_filter(
    preset: &PresetV6,
    identifier: FilterIdentifier,
    input_file: &str,
    _output_file: &str,
    dry_run: bool,
) -> Option<String> {
    match identifier {
        FilterIdentifier::Crop => crop_filter(preset),
        FilterIdentifier::Scale => scale_filter(preset),
        FilterIdentifier::FrameDrop => mpdecimate_filter(preset),
        FilterIdentifier::FrameInterp => minterpolate_filter(preset),
        FilterIdentifier::NvFruc => fruc_vulkan_filter(preset),
        FilterIdentifier::MotionBlur => tmix_filter(preset),
        FilterIdentifier::SuperResolution => libplacebo_superres_filter(preset),
        FilterIdentifier::Denoise => denoise_filter(preset),
        FilterIdentifier::Sharpen => sharpen_filter(preset),
        FilterIdentifier::FilmGrain => film_grain_filter(preset),
        FilterIdentifier::Deband => deband_filter(preset),
        FilterIdentifier::Scan => interlace_filter(preset),
        FilterIdentifier::Flip => flip_filter(preset),
        FilterIdentifier::SubtitleBurn => burn_subtitles_filter(preset, input_file, dry_run),
        FilterIdentifier::PixelFormatPreconvert => format_convert_filter(preset),
        FilterIdentifier::ColorConvert => color_convert_filter(preset),
        FilterIdentifier::ColorAdjust => eq_filter(preset),
        FilterIdentifier::AudioLoudnorm => loudnorm_filter(preset),
        FilterIdentifier::AudioFormatConvert => aformat_filter(preset),
        _ => None,
    }
}

/// 预览模式（占位符输入、不做文件探测）下构造内置视频滤镜片段。
pub fn build_builtin_video_filter(
    preset: &PresetV6,
    identifier: FilterIdentifier,
) -> Option<String> {
    build_builtin_filter(
        preset,
        identifier,
        INPUT_PLACEHOLDER,
        OUTPUT_PLACEHOLDER,
        true,
    )
}

/// 自定义滤镜项 → 片段（占位符替换后去除首尾空白；空内容返回 `None`）。
pub fn build_custom_filter(
    item: &FilterOrderItem,
    input_file: &str,
    output_file: &str,
) -> Option<String> {
    let applied = apply_custom_placeholders(&item.custom_filter_content, input_file, output_file);
    some_if_not_empty(applied.trim().to_owned())
}

/// 排序项 → 滤镜片段（自定义项走占位符替换，内置项走 [`build_builtin_filter`]）。
pub fn build_filter_item(
    preset: &PresetV6,
    item: &FilterOrderItem,
    input_file: &str,
    output_file: &str,
    dry_run: bool,
) -> Option<String> {
    if item.is_custom || item.filter_identifier.is_custom() {
        build_custom_filter(item, input_file, output_file)
    } else {
        build_builtin_filter(
            preset,
            item.filter_identifier,
            input_file,
            output_file,
            dry_run,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::{
        DebandMethod, DenoiseMethod, EditMethod, FilmGrainMethod, FilterOrderItem, FlipMirror,
        FlipRotation, PresetV6, ScanMethod, SharpenMethod, SrPanel, SubtitleAlignment,
        SubtitleBorderStyle, SubtitleBurnFilter, SubtitleColor, SubtitleFormat, SubtitleSource,
    };

    fn base() -> PresetV6 {
        PresetV6::default()
    }

    #[test]
    fn scale_filter_matches_3fui() {
        let mut preset = base();
        preset.video_resolution = "1920X1080".to_owned();
        preset.video_resolution_auto_scale_algorithm = "lanczos".to_owned();
        assert_eq!(
            scale_filter(&preset).as_deref(),
            Some("scale=1920:1080:flags=lanczos")
        );

        // scale_cuda + 合法算法
        preset.video_resolution_auto_scale_filter = "scale_cuda".to_owned();
        assert_eq!(
            scale_filter(&preset).as_deref(),
            Some("scale_cuda=w=1920:h=1080:interp_algo=lanczos")
        );

        // scale_cuda 只接受 4 种插值算法，非法值丢弃
        preset.video_resolution_auto_scale_algorithm = "bicubic2".to_owned();
        assert_eq!(
            scale_filter(&preset).as_deref(),
            Some("scale_cuda=w=1920:h=1080")
        );

        // 自动宽高：缺省补 -2
        preset.video_resolution.clear();
        preset.video_resolution_auto_width = "1280".to_owned();
        preset.video_resolution_auto_height = String::new();
        preset.video_resolution_auto_scale_filter = "scale".to_owned();
        preset.video_resolution_auto_scale_algorithm.clear();
        assert_eq!(scale_filter(&preset).as_deref(), Some("scale=1280:-2"));

        // 两者都空 → None
        preset.video_resolution_auto_width.clear();
        assert_eq!(scale_filter(&preset), None);
    }

    #[test]
    fn crop_and_mpdecimate_and_tmix_filters() {
        let mut preset = base();
        preset.video_resolution_crop_params = " 1280:720:0:0 ".to_owned();
        assert_eq!(crop_filter(&preset).as_deref(), Some("crop=1280:720:0:0"));

        preset.video_mpdecimate_max = "8".to_owned();
        preset.video_mpdecimate_keep = "0.5".to_owned();
        preset.video_mpdecimate_hi = "768".to_owned();
        assert_eq!(
            mpdecimate_filter(&preset).as_deref(),
            Some("mpdecimate=max=8:keep=0.5:hi=768")
        );

        let mut tmix = base();
        tmix.video_tmix_frames = "3".to_owned();
        tmix.video_tmix_weights = "1 1 1".to_owned();
        tmix.video_tmix_planes = "0".to_owned();
        assert_eq!(
            tmix_filter(&tmix).as_deref(),
            Some("tmix=frames=3:weights=1 1 1:planes=0")
        );
        assert_eq!(tmix_filter(&base()), None);
    }

    #[test]
    fn minterpolate_and_fruc_filters() {
        let mut preset = base();
        preset.video_interp_target_fps = "60".to_owned();
        preset.video_interp_mode = "运动补偿插值".to_owned();
        preset.video_interp_me_mode = "双向运动估计".to_owned();
        preset.video_interp_me_algorithm = "增强的预测区域".to_owned();
        preset.video_interp_mc_mode = "加权 obmc".to_owned();
        preset.video_interp_variable_block = true;
        preset.video_interp_block_size = "16".to_owned();
        preset.video_interp_search_range = "32".to_owned();
        preset.video_interp_scene_change_strength = "0.1".to_owned();
        assert_eq!(
            minterpolate_filter(&preset).as_deref(),
            Some(
                "minterpolate=fps=60:mi_mode=mci:me_mode=bidir:me=epzs:mc_mode=aobmc:vsbmc=1:mb_size=16:search_param=32:scd_threshold=0.1"
            )
        );
        // 未设置目标帧率 → None
        assert_eq!(minterpolate_filter(&base()), None);

        let mut fruc = base();
        fruc.video_nv_fruc_target_fps = "120".to_owned();
        fruc.video_nv_fruc_quality_speed = "medium".to_owned();
        fruc.video_nv_fruc_grid_size = "4".to_owned();
        assert_eq!(
            fruc_vulkan_filter(&fruc).as_deref(),
            Some("fruc_vulkan=fps=120:perf=medium:grid=4")
        );
        // 非法 perf/grid 丢弃
        fruc.video_nv_fruc_quality_speed = "ultra".to_owned();
        fruc.video_nv_fruc_grid_size = "3".to_owned();
        assert_eq!(
            fruc_vulkan_filter(&fruc).as_deref(),
            Some("fruc_vulkan=fps=120")
        );
    }

    #[test]
    fn superres_uses_strategy_group_first_and_escapes_shader_path() {
        let mut preset = base();
        preset.video_sr_direct_panel = SrPanel {
            target_width: "3840".to_owned(),
            ..SrPanel::default()
        };
        preset.video_sr_strategy_group = vec![SrPanel {
            target_height: "2160".to_owned(),
            upscale_algorithm: "ewa_lanczos".to_owned(),
            shader_path: "C:\\shaders\\a.glsl".to_owned(),
            ..SrPanel::default()
        }];
        assert_eq!(
            libplacebo_superres_filter(&preset).as_deref(),
            Some(
                "libplacebo=h=2160:upscaler=ewa_lanczos:custom_shader_path='C\\:\\\\shaders\\\\a.glsl'"
            )
        );

        // 策略组为空时回退直接面板
        preset.video_sr_strategy_group.clear();
        assert_eq!(
            libplacebo_superres_filter(&preset).as_deref(),
            Some("libplacebo=w=3840")
        );
        assert_eq!(libplacebo_superres_filter(&base()), None);
    }

    #[test]
    fn denoise_sharpen_film_grain_deband_filters() {
        let mut preset = base();
        preset.video_denoise_method = DenoiseMethod::Hqdn3d;
        preset.video_denoise_param1 = "4".to_owned();
        preset.video_denoise_param2 = "3".to_owned();
        preset.video_denoise_param3 = String::new();
        preset.video_denoise_param4 = "4.5".to_owned();
        assert_eq!(denoise_filter(&preset).as_deref(), Some("hqdn3d=4:3:4.5"));

        preset.video_denoise_method = DenoiseMethod::Nlmeans;
        preset.video_denoise_param3 = "pc".to_owned();
        assert_eq!(
            denoise_filter(&preset).as_deref(),
            Some("nlmeans=s=4:p=3:pc=pc:r=4.5")
        );

        preset.video_denoise_method = DenoiseMethod::BilateralCuda;
        assert_eq!(
            denoise_filter(&preset).as_deref(),
            Some("bilateral_cuda=sigmaS=4:sigmaR=3:window_size=pc")
        );

        let mut sharpen = base();
        sharpen.video_sharpen_method = SharpenMethod::Cas;
        sharpen.video_sharpen_param1 = "0.5".to_owned();
        assert_eq!(
            sharpen_filter(&sharpen).as_deref(),
            Some("cas=strength=0.5")
        );

        let mut grain = base();
        grain.video_film_grain_method = FilmGrainMethod::NoiseAllPlanesDynamicUniform;
        grain.video_film_grain_param1 = "10".to_owned();
        grain.video_film_grain_param2 = "7".to_owned();
        assert_eq!(
            noise_film_filter(&grain).as_deref(),
            Some("noise=alls=10:allf=t+u:all_seed=7")
        );
        grain.video_film_grain_method = FilmGrainMethod::LibplaceboApplyFilmGrainMetadata;
        assert_eq!(
            libplacebo_grain_filter(&grain).as_deref(),
            Some("libplacebo=apply_filmgrain=true")
        );
        assert_eq!(
            film_grain_filter(&grain).as_deref(),
            Some("libplacebo=apply_filmgrain=true")
        );

        let mut deband = base();
        deband.video_deband_method = DebandMethod::DebandStandard;
        deband.video_deband_param1 = "16".to_owned();
        deband.video_deband_param2 = "48".to_owned();
        deband.video_deband_param3 = "0".to_owned();
        deband.video_deband_param4 = "16".to_owned();
        assert_eq!(
            deband_filter(&deband).as_deref(),
            Some("deband=1thr=16:2thr=16:3thr=16:range=48:direction=0:blur=1:coupling=16")
        );

        deband.video_deband_method = DebandMethod::GradfunFast;
        assert_eq!(
            gradfun_filter(&deband).as_deref(),
            Some("gradfun=strength=16:radius=48")
        );
    }

    #[test]
    fn interlace_and_flip_filters() {
        let mut preset = base();
        preset.video_scan_method = ScanMethod::NtscStandardIvTc;
        assert_eq!(
            interlace_filter(&preset).as_deref(),
            Some("fieldmatch,yadif=deint=interlaced,decimate")
        );
        preset.video_scan_method = ScanMethod::PalHighQualityDeinterlaceDouble;
        assert_eq!(
            interlace_filter(&preset).as_deref(),
            Some("bwdif=mode=send_field:parity=auto:deint=all")
        );

        preset.video_flip_rotation = FlipRotation::Clockwise180;
        preset.video_flip_mirror = FlipMirror::Vertical;
        assert_eq!(
            flip_filter(&preset).as_deref(),
            Some("transpose=1,transpose=1,vflip")
        );

        preset.video_flip_rotation = FlipRotation::NotSelected;
        preset.video_flip_mirror = FlipMirror::Horizontal;
        assert_eq!(flip_filter(&preset).as_deref(), Some("hflip"));
    }

    #[test]
    fn burn_subtitles_formula_with_force_style() {
        let mut preset = base();
        preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        preset.subtitle_source = SubtitleSource::ExternalFile;
        preset.subtitle_external_file_name = "sub".to_owned();
        preset.subtitle_style_name = "微软雅黑".to_owned();
        preset.subtitle_style_size = 36.0;
        preset.subtitle_style_bold = true;
        preset.subtitle_border_style = SubtitleBorderStyle::BackgroundBox;
        preset.subtitle_primary_color = SubtitleColor {
            is_set: true,
            a: 255,
            r: 255,
            g: 0,
            b: 0,
        };
        preset.subtitle_alignment = SubtitleAlignment::BottomCenter;
        preset.subtitle_format_priority = vec![SubtitleFormat::Ass];

        // dry_run：外部字幕解析为 3FUI 预览占位字符（不做文件系统探测）
        let filter = burn_subtitles_filter(&preset, INPUT_PLACEHOLDER, true).expect("烧字幕滤镜");
        assert_eq!(
            filter,
            "subtitles=filename='<字幕文件 | 预览模式专用字符>':force_style='FontName=微软雅黑,FontSize=36,Bold=-1,BorderStyle=3,PrimaryColour=&HFF0000FF,Alignment=2'"
        );

        // 自己写滤镜取代所有设置：直接占位符替换
        preset.subtitle_custom_filter = "subtitles=filename=<InputFile>".to_owned();
        assert_eq!(
            burn_subtitles_filter(&preset, "C:\\in\\a.mp4", true).as_deref(),
            Some("subtitles=filename=C:\\in\\a.mp4")
        );

        // 未选择滤镜 → None
        let mut none = base();
        none.subtitle_burn_filter = SubtitleBurnFilter::NotSelected;
        assert_eq!(burn_subtitles_filter(&none, INPUT_PLACEHOLDER, true), None);
    }

    #[test]
    fn subtitle_color_is_set_uses_five_conditions() {
        let default = SubtitleColor::default();
        assert!(!subtitle_color_is_set(&default));
        for color in [
            SubtitleColor {
                is_set: true,
                ..default.clone()
            },
            SubtitleColor {
                a: 254,
                ..default.clone()
            },
            SubtitleColor {
                r: 1,
                ..default.clone()
            },
            SubtitleColor {
                g: 1,
                ..default.clone()
            },
            SubtitleColor {
                b: 1,
                ..default.clone()
            },
        ] {
            assert!(subtitle_color_is_set(&color), "5 条件任一命中即视为已设置");
        }

        // 已设置=false 但 R<>0 时仍写颜色样式。
        let mut preset = base();
        preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        preset.subtitle_source = SubtitleSource::EmbeddedStream;
        preset.subtitle_embedded_stream = "2".to_owned();
        preset.subtitle_primary_color = SubtitleColor {
            r: 255,
            ..SubtitleColor::default()
        };
        let filter = burn_subtitles_filter(&preset, INPUT_PLACEHOLDER, true).expect("烧字幕滤镜");
        assert!(filter.contains("PrimaryColour=&HFF0000FF"), "{filter}");
    }

    #[test]
    fn color_filters_dual_track_and_auto_dropping() {
        let mut preset = base();
        preset.color_process_mode = "仅写入元数据".to_owned();
        preset.color_primaries = "bt2020".to_owned();
        assert_eq!(color_convert_filter(&preset), None);

        preset.color_process_mode = "写入元数据并转换".to_owned();
        assert_eq!(
            color_convert_filter(&preset).as_deref(),
            Some("libplacebo=color_primaries=bt2020")
        );

        // auto 视为空
        preset.color_primaries = "auto".to_owned();
        assert_eq!(color_convert_filter(&preset), None);

        // 矩阵系数决定 colorspace；rgb → gbr（仅滤镜侧）
        preset.color_primaries.clear();
        preset.color_matrix = "rgb".to_owned();
        assert_eq!(
            color_convert_filter(&preset).as_deref(),
            Some("colorspace=space=gbr")
        );

        // 显式指定滤镜选择
        preset.color_filter_choice = "zscale".to_owned();
        preset.color_matrix = "bt709".to_owned();
        preset.color_range = "tv".to_owned();
        assert_eq!(
            zscale_filter(&preset).as_deref(),
            Some("zscale=matrix=bt709:range=tv")
        );

        preset.color_filter_choice = "libplacebo".to_owned();
        preset.color_tonemap_algorithm = "hable".to_owned();
        assert_eq!(
            libplacebo_color_filter(&preset).as_deref(),
            Some("libplacebo=colorspace=bt709:range=tv:tonemapping=hable")
        );

        let mut eq = base();
        eq.color_adjust_brightness_enabled = true;
        eq.color_brightness = "0.1".to_owned();
        eq.color_adjust_contrast_enabled = true;
        eq.color_contrast = "1.2".to_owned();
        assert_eq!(
            eq_filter(&eq).as_deref(),
            Some("eq=brightness=0.1:contrast=1.2")
        );

        let mut fmt = base();
        fmt.color_pixel_format_preconvert = "yuv420p10le".to_owned();
        assert_eq!(
            format_convert_filter(&fmt).as_deref(),
            Some("format=yuv420p10le")
        );

        let mut loud = base();
        loud.loudnorm_target_enabled = true;
        loud.loudnorm_target = "-24".to_owned();
        loud.loudnorm_range_enabled = true;
        loud.loudnorm_range = "7".to_owned();
        assert_eq!(
            loudnorm_filter(&loud).as_deref(),
            Some("loudnorm=I=-24:LRA=7")
        );

        let mut aformat = base();
        aformat.audio_channels = "stereo".to_owned();
        assert_eq!(
            aformat_filter(&aformat).as_deref(),
            Some("aformat=channel_layouts=stereo")
        );
    }

    #[test]
    fn trim_and_select_filters() {
        let mut preset = base();
        preset.clip_method = EditMethod::TrimFilter;
        preset.clip_start = "00:00:10".to_owned();
        preset.clip_end = "00:00:20".to_owned();
        assert_eq!(
            trim_filter(&preset, false).as_deref(),
            Some("trim=start=10:end=20,setpts=PTS-STARTPTS")
        );
        assert_eq!(
            trim_filter(&preset, true).as_deref(),
            Some("atrim=start=10:end=20,asetpts=PTS-STARTPTS")
        );

        preset.clip_method = EditMethod::RemoveMiddle;
        assert_eq!(
            select_filter(&preset, false).as_deref(),
            Some("select='lt(t,10)+gte(t,20)',setpts=N/FRAME_RATE/TB")
        );
        assert_eq!(
            trim_filter(&preset, true).as_deref(),
            Some("aselect='lt(t,10)+gte(t,20)',asetpts=N/SR/TB")
        );

        preset.clip_method = EditMethod::Rough;
        assert_eq!(trim_filter(&preset, false), None);
    }

    #[test]
    fn remove_middle_uses_left_closed_right_open() {
        let mut preset = base();
        preset.clip_method = EditMethod::RemoveMiddle;

        // 仅出点：保留恰在出点的帧（gte）。
        preset.clip_start.clear();
        preset.clip_end = "00:00:10".to_owned();
        assert_eq!(
            select_filter(&preset, false).as_deref(),
            Some("select='gte(t,10)',setpts=N/FRAME_RATE/TB")
        );
        assert_eq!(
            select_filter(&preset, true).as_deref(),
            Some("aselect='gte(t,10)',asetpts=N/SR/TB")
        );

        // 仅入点：保留恰在入点的帧（lt 前段）。
        preset.clip_start = "10".to_owned();
        preset.clip_end.clear();
        assert_eq!(
            select_filter(&preset, false).as_deref(),
            Some("select='lt(t,10)',setpts=N/FRAME_RATE/TB")
        );

        // 双端使用 FFmpeg 时间语义：`1:30`=90 秒、`2:00`=120 秒。
        preset.clip_start = "1:30".to_owned();
        preset.clip_end = "2:00".to_owned();
        assert_eq!(
            select_filter(&preset, false).as_deref(),
            Some("select='lt(t,90)+gte(t,120)',setpts=N/FRAME_RATE/TB")
        );

        // 两端原文本非空但转换后均空：不生成非法滤镜表达式。
        preset.clip_start = "1:60".to_owned();
        preset.clip_end = "1:60:00".to_owned();
        assert_eq!(select_filter(&preset, false), None);
        assert_eq!(trim_filter(&preset, true), None);
    }

    #[test]
    fn convert_trim_time_value_uses_ffmpeg_time_semantics() {
        assert_eq!(convert_trim_time_value("1:30"), "90");
        assert_eq!(convert_trim_time_value("1:60"), "");
        assert_eq!(convert_trim_time_value("abc"), "abc");
        assert_eq!(convert_trim_time_value("-5"), "-5");
        assert_eq!(convert_trim_time_value("00:00:10"), "10");
        assert_eq!(convert_trim_time_value("1.5"), "1.5");
        assert_eq!(convert_trim_time_value("1e2"), "100");
        assert_eq!(convert_trim_time_value("90:00"), "5400");

        let mut preset = base();
        preset.clip_method = EditMethod::TrimFilter;
        preset.clip_start = "1:30".to_owned();
        preset.clip_end = "2:00".to_owned();
        assert_eq!(
            trim_filter(&preset, false).as_deref(),
            Some("trim=start=90:end=120,setpts=PTS-STARTPTS")
        );
    }

    #[test]
    fn placeholder_substitution_matches_3fui_order() {
        let value = "<\\InputFilePath>|<InputFile>|<InputFileName>|<OutputFile>|<输入文件>";
        assert_eq!(
            apply_custom_placeholders(value, "C:\\in\\a.mp4", "C:\\out\\b.mkv"),
            "C\\:\\\\in|C:\\in\\a.mp4|a.mp4|C:\\out\\b.mkv|C:\\in\\a.mp4"
        );
    }

    #[test]
    fn build_dispatcher_maps_identifiers() {
        let mut preset = base();
        preset.video_resolution = "1920:1080".to_owned();
        preset.audio_channels = "stereo".to_owned();
        assert_eq!(
            build_builtin_video_filter(&preset, FilterIdentifier::Scale).as_deref(),
            Some("scale=1920:1080")
        );
        assert_eq!(
            build_builtin_filter(
                &preset,
                FilterIdentifier::AudioFormatConvert,
                INPUT_PLACEHOLDER,
                OUTPUT_PLACEHOLDER,
                true
            )
            .as_deref(),
            Some("aformat=channel_layouts=stereo")
        );
        assert_eq!(
            build_builtin_video_filter(&preset, FilterIdentifier::AudioResample),
            None
        );
        assert_eq!(
            build_builtin_video_filter(&preset, FilterIdentifier::Unset),
            None
        );
        // 自定义滤镜项：内容走占位符替换
        let item = FilterOrderItem {
            filter_identifier: FilterIdentifier::CustomVideoFilter,
            is_custom: true,
            custom_filter_content: "hflip".to_owned(),
            ..FilterOrderItem::default()
        };
        assert_eq!(
            build_custom_filter(&item, INPUT_PLACEHOLDER, OUTPUT_PLACEHOLDER).as_deref(),
            Some("hflip")
        );
    }
}
