//! 编码参数生成：视频/音频/解码/质量控制/二次编码。
//!
//! 逐段复刻 3FUI v6.2.42：
//! - `预设区段_输出解码编码_v6.vb`：`生成解码参数`、`生成编码参数`、`添加按流视频编码参数`、
//!   `添加按流视频附加参数`、`添加按流音频编码参数`、`添加按流音频附加参数`、`添加编码器参数`、
//!   `应用输出流选择器`；
//! - `预设区段_质量色彩音频_v6.vb`：`生成质量参数`（CRF/CQP/VBR/CBR/TPE、AMF/NVENC `-rc`
//!   分支、`-rc` 显式检测、比特率四参数）、`生成色彩元数据参数`；
//! - `预设命令行核心_v6.vb`：`生成二次编码日志路径`（SHA-256 短哈希 passlog）。
//!
//! 纯函数：全部返回 `Vec<String>` 命令片段（每个片段是用空格分隔的完整参数，例如
//! `-c:v:0 libx264`、`-crf:v:0 23`），由命令总装按九桶顺序拼接。
//!
//! 引号规则复用 `command::args::quote_windows`（3FUI `Q()` 语义）。

use std::path::Path;

use sha2::{Digest, Sha256};

use crate::encoder::{AudioEncoderData, VideoEncoderData, find_audio_encoder, find_video_encoder};
use crate::preset::{CommandStage, PresetV6, QualityControlMode};

/// 规范 FFmpeg 参数名（VB `规范FFmpeg参数名`）：空→空，无前导 `-` 时补上。
pub fn normalize_ffmpeg_param(param_name: &str) -> String {
    let value = param_name.trim();
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with('-') {
        value.to_owned()
    } else {
        format!("-{value}")
    }
}

/// 把输出流选择器注入参数名（VB `应用输出流选择器`）。
///
/// 规则：在参数名「首个冒号处」插入 `:<选择器>`（如 `-preset` + `v:0` → `-preset:v:0`、
/// `-profile:a` + `a:0` → `-profile:a:0`）；选择器为空时原样返回参数名。
pub fn apply_output_selector(param_name: &str, output_stream_selector: &str) -> String {
    if param_name.trim().is_empty() {
        return String::new();
    }
    let param = normalize_ffmpeg_param(param_name);
    if output_stream_selector.trim().is_empty() {
        return param;
    }
    let (head, tail) = match param.find(' ') {
        Some(space) => (&param[..space], &param[space..]),
        None => (param.as_str(), ""),
    };
    match head.find(':') {
        Some(colon) => format!("{}:{}{}", &head[..colon], output_stream_selector, tail),
        None => format!("{head}:{output_stream_selector}{tail}"),
    }
}

/// 规范输出流选择器列表（VB `规范输出流选择器列表`）：去空、大小写不敏感去重、保序。
///
/// `empty_means_global = true` 时空列表返回 `[""]`（表示全局参数）。
pub fn normalize_selector_list(selectors: &[String], empty_means_global: bool) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for selector in selectors {
        if selector.trim().is_empty() {
            continue;
        }
        let selector = selector.as_str();
        if result
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(selector))
        {
            continue;
        }
        result.push(selector.to_owned());
    }
    if result.is_empty() && empty_means_global {
        result.push(String::new());
    }
    result
}

/// 解码参数（VB `生成解码参数`）：`-hwaccel`/`-threads`/`-hwaccel_output_format`/硬件参数。
pub fn decode_args(preset: &PresetV6) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    push_simple_param(&mut parts, "-hwaccel", &preset.decode_decoder);
    push_simple_param(&mut parts, "-threads", &preset.decode_cpu_threads);
    push_simple_param(
        &mut parts,
        "-hwaccel_output_format",
        &preset.decode_data_format,
    );
    // 3FUI `生成解码参数` 的硬件参数对用 `<> ""` 判空（不 trim）；保持同样的边缘语义。
    if !preset.decode_hw_param_name.is_empty() && !preset.decode_hw_param_value.is_empty() {
        parts.push(format!(
            "{} {}",
            normalize_ffmpeg_param(&preset.decode_hw_param_name),
            preset.decode_hw_param_value
        ));
    }
    parts
}

/// 视频编码参数（VB `生成编码参数` 的视频部分 + `添加按流视频附加参数`）。
///
/// `selectors` 是输出流选择器列表（`v:0`/`v:1`…，空列表表示全局形式）。
/// `want_video` = 请求视频输出（决定是否写编码器附加参数）；`from_filter` = 视频来自滤镜
/// （复制流时跳过 `-c:v`）。
///
/// 说明：质量控制参数与阶段相关，单独由 [`quality_args`] 生成（按阶段调用）。
pub fn video_codec_args(
    preset: &PresetV6,
    selectors: &[String],
    want_video: bool,
    from_filter: bool,
    stage: CommandStage,
) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let resolved = find_video_encoder(&preset.video_encoder_codec);
    let encoder = resolved.data();

    // 编码器选择：禁用 → -vn；复制流 + 滤镜 → 不写 -c:v（交给 ffmpeg 默认编码器）。
    if !encoder.command_name.trim().is_empty() {
        if encoder.is_disabled {
            parts.push("-vn".to_owned());
        } else if encoder.is_copy && from_filter {
            // 保持 3FUI 行为：过滤后的流不能直接复制，不写编码器参数。
        } else {
            let targets = normalize_selector_list(selectors, false);
            if targets.is_empty() {
                parts.push(format!("-c:v {}", encoder.command_name));
            } else {
                for target in targets {
                    parts.push(format!("-c:{target} {}", encoder.command_name));
                }
            }
        }
    }

    if !want_video || encoder.is_disabled {
        return parts;
    }

    let targets = normalize_selector_list(selectors, true);
    let is_copy = encoder.is_copy;
    for target in &targets {
        if !is_copy {
            push_encoder_param(
                &mut parts,
                &encoder.preset.arg,
                &preset.video_encoder_preset,
                target,
            );
            push_encoder_param(
                &mut parts,
                &encoder.profile.arg,
                &preset.video_encoder_profile,
                target,
            );
            push_encoder_param(
                &mut parts,
                &encoder.tune.arg,
                &preset.video_encoder_tune,
                target,
            );
            if let Some(picture) = &encoder.picture_quality {
                push_encoder_param(
                    &mut parts,
                    &picture.arg,
                    &preset.video_encoder_image_quality,
                    target,
                );
            }
        }
        if !is_copy {
            push_simple_selector_param(&mut parts, "-r", &preset.video_frame_rate, target);
            let frame_rate_mode = normalize_frame_rate_mode(&preset.video_frame_rate_mode);
            push_simple_selector_param(&mut parts, "-fps_mode", &frame_rate_mode, target);
            push_simple_selector_param(&mut parts, "-pix_fmt", &preset.color_pixel_format, target);
        }
        // 色彩元数据在复制流时也保留（3FUI 行为）。
        parts.extend(color_metadata_args(preset, target));
        if !is_copy {
            push_simple_selector_param(&mut parts, "-gpu", &preset.video_encoder_gpu, target);
            push_simple_selector_param(
                &mut parts,
                "-threads",
                &preset.video_encoder_threads,
                target,
            );
            // 3FUI 在每目标循环内追加质量参数（多流顺序：t0 附加 → t0 质量 → t1 …）。
            push_quality_args_for_target(&mut parts, preset, encoder, stage, target);
        }
    }
    parts
}

/// 音频编码参数（VB `生成编码参数` 的音频部分 + `添加按流音频附加参数`）。
///
/// `want_audio` 决定是否写比特率/质量/采样格式/采样率；二次编码第一遍跳过
/// 音频编码并统一追加 `-an`（与 3FUI 一致）。
pub fn audio_codec_args(
    preset: &PresetV6,
    selectors: &[String],
    want_audio: bool,
    from_filter: bool,
) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let audio = find_audio_encoder(&preset.audio_encoder_id);
    if let Some(audio) = audio {
        if audio.is_disabled {
            parts.push("-an".to_owned());
            return parts;
        }
        // 复制流 + 滤镜：不写 -c:a。
        if audio.is_copy && from_filter {
            return parts;
        }

        let targets = normalize_selector_list(selectors, true);
        for target in &targets {
            if !audio.command_name.trim().is_empty() {
                parts.push(format!(
                    "{} {}",
                    apply_output_selector("-c:a", target),
                    audio.command_name
                ));
            }
            if audio.is_copy {
                continue;
            }
            parts.extend(audio_default_extra_args(audio, target));
        }
    }

    // 3FUI `预设区段_输出解码编码_v6.vb:390-402`：音频编码器为空/未知时仍写
    // `-b:a`/质量参数/`-sample_fmt`/`-ar`；编码器禁用或复制流时跳过。
    if !want_audio || audio.is_some_and(|data| data.is_copy) {
        return parts;
    }
    let targets = normalize_selector_list(selectors, true);
    for target in &targets {
        push_simple_selector_param(&mut parts, "-b:a", &preset.audio_bitrate, target);
        push_encoder_param(
            &mut parts,
            &preset.audio_quality_param_name,
            &preset.audio_quality_value,
            target,
        );
        push_encoder_param(
            &mut parts,
            &preset.audio_quality_param_name2,
            &preset.audio_quality_value2,
            target,
        );
        push_simple_selector_param(&mut parts, "-sample_fmt", &preset.audio_bit_depth, target);
        push_simple_selector_param(&mut parts, "-ar", &preset.audio_sample_rate, target);
    }
    parts
}

/// 音频编码器「默认附加参数」（VB `添加音频编码器默认参数`，真正写命令）。
fn audio_default_extra_args(audio: &AudioEncoderData, target: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for param in &audio.extra_default_params {
        let name = apply_output_selector(&param.arg, target);
        if name.is_empty() {
            continue;
        }
        if param.default.trim().is_empty() {
            parts.push(name);
        } else {
            parts.push(format!("{name} {}", param.default));
        }
    }
    parts
}

/// 视频质量控制参数（VB `生成质量参数`）：CRF/CQP/VBR/CBR/TPE + AMF/NVENC `-rc` 分支 +
/// 比特率四参数 + 进阶参数集。
///
/// `encoder` 用于识别 `_amf` / `_nvenc` 硬件编码器；`selectors` 为空表示全局形式。
/// `want_video == false`（未请求视频输出）、编码器禁用或复制流时返回空
/// （3FUI `预设区段_输出解码编码_v6.vb:335-359`）。
pub fn quality_args(
    preset: &PresetV6,
    encoder: &VideoEncoderData,
    stage: CommandStage,
    selectors: &[String],
    want_video: bool,
) -> Vec<String> {
    if !want_video || encoder.is_copy || encoder.is_disabled {
        return Vec::new();
    }
    let mut parts: Vec<String> = Vec::new();
    for target in normalize_selector_list(selectors, true) {
        push_quality_args_for_target(&mut parts, preset, encoder, stage, &target);
    }
    parts
}

/// 单目标视频质量控制参数（供 [`video_codec_args`] 在每目标循环内调用）。
fn push_quality_args_for_target(
    parts: &mut Vec<String>,
    preset: &PresetV6,
    encoder: &VideoEncoderData,
    stage: CommandStage,
    target: &str,
) {
    let mode = normalize_quality_mode(preset.video_quality_control_mode);
    let is_amf = is_amf_encoder(&encoder.name);
    let is_nvenc = is_nvenc_encoder(&encoder.name);
    let explicit_rc = has_explicit_rate_control(&preset.video_quality_advanced_params);
    let two_pass_stage = matches!(
        stage,
        CommandStage::TwoPassFirst | CommandStage::TwoPassSecond
    );
    match mode {
        QualityControlMode::Crf => {
            push_video_quality_param_with_default(parts, preset, "crf", target);
        }
        QualityControlMode::Cqp => {
            if is_amf {
                if !explicit_rc {
                    push_encoder_param(parts, "-rc", "cqp", target);
                }
            } else {
                push_nvenc_rate_control(parts, is_nvenc, explicit_rc, &mode, target);
                push_video_quality_param_with_default(parts, preset, "qp", target);
            }
        }
        QualityControlMode::Vbr | QualityControlMode::Cbr => {
            push_nvenc_rate_control(parts, is_nvenc, explicit_rc, &mode, target);
            push_video_quality_param(parts, preset, "", target);
        }
        QualityControlMode::Tpe => {
            if !two_pass_stage && !two_pass_bitrate_available(preset) {
                push_video_quality_param(parts, preset, "", target);
            }
        }
        QualityControlMode::NotSelected | QualityControlMode::Unknown(_) => {
            push_video_quality_param(parts, preset, "", target);
        }
    }
    // 四个码率输入值独立于质量控制方式，非空即写入
    // （3FUI `预设区段_质量色彩音频_v6.vb:150-154`，二压阶段同样全写）。
    push_simple_selector_param(parts, "-b:v", &preset.video_bitrate_base, target);
    push_simple_selector_param(parts, "-minrate", &preset.video_bitrate_min, target);
    push_simple_selector_param(parts, "-maxrate", &preset.video_bitrate_max, target);
    push_simple_selector_param(parts, "-bufsize", &preset.video_bitrate_buffer, target);
    // 3FUI 在每目标循环内 AddRaw 进阶参数集（多流时重复，照抄）。
    let advanced = normalize_command_line(&preset.video_quality_advanced_params);
    if !advanced.is_empty() {
        parts.push(advanced);
    }
}

/// 二次编码参数（VB `生成编码参数` 的 pass 部分）：`-pass 1|2` + `-passlogfile Q(path)`。
///
/// `preset` 仅为接口对称保留（二压判定由调用方完成）。
pub fn second_pass_args(
    _preset: &PresetV6,
    input: &Path,
    output: &Path,
    stage: CommandStage,
) -> Vec<String> {
    let pass = match stage {
        CommandStage::TwoPassFirst => "1",
        CommandStage::TwoPassSecond => "2",
        _ => return Vec::new(),
    };
    vec![
        format!("-pass {pass}"),
        format!("-passlogfile {}", quote_3fui(&passlog_path(input, output))),
    ]
}

/// 二次编码日志路径（VB `生成二次编码日志路径`）：
/// `输入目录/ffmpegfreeui-rs-passlog-<输入词干>-<sha256(input|output) 前 6 字节 hex>`，
/// 输入为空或占位符时退化为当前目录相对名（无目录/词干）。
pub fn passlog_path(input: &Path, output: &Path) -> String {
    let source = input.to_string_lossy().into_owned();
    let target = output.to_string_lossy().into_owned();
    let token = sha256_short_token(&format!("{source}|{target}"));
    let source = source.trim();
    if source.is_empty() || (source.starts_with('<') && source.ends_with('>')) {
        return format!("ffmpegfreeui-rs-passlog-{token}");
    }
    let directory = path_directory_keep_separator(source);
    let directory = if directory.is_empty() {
        std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        directory
    };
    let mut base_name = path_file_stem_keep_separator(source);
    base_name = sanitize_passlog_file_name(&base_name);
    let file_name = format!("ffmpegfreeui-rs-passlog-{base_name}-{token}");
    if directory.is_empty() {
        file_name
    } else {
        join_keep_separator(&directory, &file_name, source)
    }
}

/// 视频质量控制方式标准化（VB `标准化视频全局质量控制方式`）：数值 3 视为 VBR；
/// 未知值视为未选择。
fn normalize_quality_mode(mode: QualityControlMode) -> QualityControlMode {
    match mode {
        QualityControlMode::Unknown(3) => QualityControlMode::Vbr,
        QualityControlMode::Unknown(_) => QualityControlMode::NotSelected,
        other => other,
    }
}

/// `_nvenc` 结尾判定（VB `是NVENC编码器`，大小写不敏感）。
fn is_nvenc_encoder(encoder_name: &str) -> bool {
    encoder_name.trim().to_lowercase().ends_with("_nvenc")
}

/// `_amf` 结尾判定（VB `是AMF编码器`，大小写不敏感）。
fn is_amf_encoder(encoder_name: &str) -> bool {
    encoder_name.trim().to_lowercase().ends_with("_amf")
}

/// 进阶参数集里是否已显式设置 `-rc`（VB `已显式设置码率控制`）。
fn has_explicit_rate_control(advanced_params: &str) -> bool {
    let lower = advanced_params.to_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0usize;
    while let Some(found) = lower[index..].find("-rc") {
        let start = index + found;
        let before_ok = start == 0 || bytes[start - 1].is_ascii_whitespace();
        if before_ok {
            let mut end = start + 3;
            if end < bytes.len() && bytes[end] == b':' {
                end += 1;
                while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                    end += 1;
                }
            }
            let after_ok = end >= bytes.len() || bytes[end].is_ascii_whitespace();
            if after_ok {
                return true;
            }
        }
        index = start + 3;
        if index >= lower.len() {
            break;
        }
    }
    false
}

/// NVENC 自动码率控制参数（VB `添加NVENC码率控制参数`）。
fn push_nvenc_rate_control(
    parts: &mut Vec<String>,
    is_nvenc: bool,
    explicit_rc: bool,
    mode: &QualityControlMode,
    target: &str,
) {
    if !is_nvenc || explicit_rc {
        return;
    }
    let value = match mode {
        QualityControlMode::Cqp => "constqp",
        QualityControlMode::Vbr => "vbr",
        QualityControlMode::Cbr => "cbr",
        _ => return,
    };
    push_encoder_param(parts, "-rc", value, target);
}

/// 写视频质量参数（VB `添加视频质量参数`）：参数名与值都必须显式非空，否则跳过。
fn push_video_quality_param(
    parts: &mut Vec<String>,
    preset: &PresetV6,
    default_name: &str,
    target: &str,
) {
    if preset.video_quality_param_name.trim().is_empty()
        || preset.video_quality_value.trim().is_empty()
    {
        return;
    }
    // 兼容调用方传入默认名（CRF/CQP 分支不用此函数，但保留统一入口）。
    let name = if preset.video_quality_param_name.trim().is_empty() {
        default_name
    } else {
        preset.video_quality_param_name.trim()
    };
    if name.is_empty() {
        return;
    }
    push_encoder_param(parts, name, &preset.video_quality_value, target);
}

/// 写视频质量参数（模式默认名回退版，VB CRF/CQP 分支）：值为空则跳过；
/// 参数名为空时用默认名 `crf`/`qp`。
fn push_video_quality_param_with_default(
    parts: &mut Vec<String>,
    preset: &PresetV6,
    default_name: &str,
    target: &str,
) {
    if preset.video_quality_value.trim().is_empty() {
        return;
    }
    let raw_name = preset.video_quality_param_name.trim();
    let name = if raw_name.is_empty() {
        default_name
    } else {
        raw_name
    };
    if name.is_empty() {
        return;
    }
    push_encoder_param(parts, name, &preset.video_quality_value, target);
}

/// 二次编码基础码率是否有效（VB `二次编码基础码率有效`）。
fn two_pass_bitrate_available(preset: &PresetV6) -> bool {
    !preset.video_bitrate_base.trim().is_empty()
}

/// 色彩元数据参数（VB `生成色彩元数据参数`）：处理方式为「写入元数据并转换」或
/// 「仅写入元数据」时，输出 `-colorspace/-color_primaries/-color_trc/-color_range`。
fn color_metadata_args(preset: &PresetV6, target: &str) -> Vec<String> {
    let mode = preset.color_process_mode.trim();
    if mode != "写入元数据并转换" && mode != "仅写入元数据" {
        return Vec::new();
    }
    let mut parts: Vec<String> = Vec::new();
    for (param, value) in [
        ("-colorspace", normalize_color_value(&preset.color_matrix)),
        (
            "-color_primaries",
            normalize_color_value(&preset.color_primaries),
        ),
        ("-color_trc", normalize_color_value(&preset.color_transfer)),
        ("-color_range", normalize_color_range(&preset.color_range)),
    ] {
        push_simple_selector_param(&mut parts, param, &value, target);
    }
    parts
}

/// 色彩值标准化（VB `标准化色彩值`，不允许 auto）：空/auto → 空。
fn normalize_color_value(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        String::new()
    } else {
        raw.to_owned()
    }
}

/// 色彩范围标准化（VB `标准化色彩范围`）：tv/limited/有限 → tv；pc/full/全范围 → pc。
fn normalize_color_range(value: &str) -> String {
    let raw = normalize_color_value(value);
    if raw.is_empty() {
        return raw;
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("tv") || raw.contains("有限") || lower.contains("limited") {
        return "tv".to_owned();
    }
    if lower.starts_with("pc") || raw.contains("全范围") || lower.contains("full") {
        return "pc".to_owned();
    }
    raw
}

/// 帧率模式标准化（VB `标准化帧率模式`）：CFR/VFR → 小写；其他 → 空。
fn normalize_frame_rate_mode(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "cfr" | "固定帧率 cfr" => "cfr".to_owned(),
        "vfr" | "动态帧率 vfr" => "vfr".to_owned(),
        _ => String::new(),
    }
}

/// 写带流选择器的简单参数（`-r:v:0 24` 形式）；值为空则跳过。
fn push_simple_selector_param(
    parts: &mut Vec<String>,
    param_name: &str,
    value: &str,
    target: &str,
) {
    if param_name.trim().is_empty() || value.trim().is_empty() {
        return;
    }
    parts.push(format!(
        "{} {}",
        apply_output_selector(param_name, target),
        value
    ));
}

/// 写无选择器的参数（VB `生成解码参数` 片段）：参数名/值为**空串**才跳过。
///
/// 3FUI 该处用 `<> ""` 判空（不 trim），纯空格值会原样写出；与
/// [`push_encoder_param`]（VB `添加编码器参数` 用 `String.IsNullOrWhiteSpace`）不同。
fn push_simple_param(parts: &mut Vec<String>, param_name: &str, value: &str) {
    if param_name.is_empty() || value.is_empty() {
        return;
    }
    parts.push(format!("{} {}", normalize_ffmpeg_param(param_name), value));
}

/// 写编码器参数（VB `添加编码器参数`）：参数名/值为空则跳过，参数名注入流选择器。
fn push_encoder_param(parts: &mut Vec<String>, param_name: &str, value: &str, target: &str) {
    if param_name.trim().is_empty() || value.trim().is_empty() {
        return;
    }
    parts.push(format!(
        "{} {}",
        apply_output_selector(param_name, target),
        value
    ));
}

/// 复刻 3FUI `Q()`：`<...>` 占位符原样；其余加双引号且只转义 `"`。
fn quote_3fui(value: &str) -> String {
    crate::command::args::quote_windows(value)
}

/// 规范命令行换行（VB `规范命令行换行`）：去首尾空白、CR/LF 折叠为空格。
fn normalize_command_line(value: &str) -> String {
    value.trim().replace("\r\n", " ").replace(['\n', '\r'], " ")
}

/// SHA-256 前 6 字节转 12 位小写十六进制（VB `短路径哈希`）。
fn sha256_short_token(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut token = String::with_capacity(12);
    for byte in &digest[..6] {
        token.push_str(&format!("{byte:02x}"));
    }
    token
}

/// 清理二次编码日志文件名（VB `清理二次编码日志文件名`）：trim + Windows 非法字符替换，
/// 空 → `input`。
fn sanitize_passlog_file_name(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for ch in value.trim().chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            result.push('_');
        } else {
            result.push(ch);
        }
    }
    if result.is_empty() {
        "input".to_owned()
    } else {
        result
    }
}

/// 最后路径分隔符索引（VB `最后路径分隔符索引`）：`/` 与 `\` 都算。
fn last_separator_index(value: &str) -> Option<usize> {
    let forward = value.rfind('/');
    let backward = value.rfind('\\');
    match (forward, backward) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// 保持分隔符风格的目录（VB `获取路径目录保持分隔符`）。
fn path_directory_keep_separator(value: &str) -> String {
    match last_separator_index(value) {
        None => String::new(),
        Some(0) => value[..1].to_owned(),
        Some(index) => value[..index].to_owned(),
    }
}

/// 保持分隔符风格的文件词干（VB `获取路径文件名不含扩展名保持分隔符`）。
fn path_file_stem_keep_separator(value: &str) -> String {
    let file_name = match last_separator_index(value) {
        None => value,
        Some(index) if index + 1 >= value.len() => "",
        Some(index) => &value[index + 1..],
    };
    match file_name.rfind('.') {
        Some(0) | None => file_name.to_owned(),
        Some(dot) => file_name[..dot].to_owned(),
    }
}

/// 合并目录与文件名并保持分隔符风格（VB `合并路径保持分隔符`）。
fn join_keep_separator(directory: &str, file_name: &str, style_source: &str) -> String {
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
        '/'
    } else {
        '\\'
    };
    format!("{directory}{separator}{file_name}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造 3FUI 预设，可读性更好。

    use super::*;
    use crate::encoder::find_builtin_video_encoder;
    use crate::preset::{CommandStage, PresetV6};
    use std::path::Path;

    fn target(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| (*value).to_owned()).collect()
    }

    fn x264() -> &'static crate::encoder::VideoEncoderData {
        find_builtin_video_encoder("libx264").expect("内置 libx264")
    }

    #[test]
    fn video_quality_branches() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_quality_control_mode = crate::preset::QualityControlMode::Crf;
        preset.video_quality_param_name = "-crf".to_owned();
        preset.video_quality_value = "23".to_owned();

        // CRF：参数名带流选择器；空选择器时全局。
        assert_eq!(
            quality_args(
                &preset,
                x264(),
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            ),
            vec!["-crf:v:0 23"]
        );
        assert_eq!(
            quality_args(&preset, x264(), CommandStage::NormalSingle, &[], true),
            vec!["-crf 23"]
        );
        // 参数名为空时按模式回退默认名 -crf。
        preset.video_quality_param_name = String::new();
        assert_eq!(
            quality_args(
                &preset,
                x264(),
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            ),
            vec!["-crf:v:0 23"]
        );

        // 未请求视频输出 / 复制流 / 禁用 → 不写质量控制参数。
        assert!(
            quality_args(
                &preset,
                x264(),
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                false
            )
            .is_empty()
        );
        let copy = find_builtin_video_encoder("copy").expect("内置 copy");
        assert!(
            quality_args(
                &preset,
                copy,
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            )
            .is_empty()
        );
        let disabled = find_builtin_video_encoder("-vn").expect("内置禁用");
        assert!(
            quality_args(
                &preset,
                disabled,
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            )
            .is_empty()
        );

        // CQP + NVENC：自动补 -rc constqp，再写 -qp（模式回退默认名）。
        let nvenc = find_builtin_video_encoder("av1_nvenc").expect("内置 av1_nvenc");
        preset.video_encoder_codec = "av1_nvenc".to_owned();
        preset.video_quality_control_mode = crate::preset::QualityControlMode::Cqp;
        preset.video_quality_param_name = "-qp".to_owned();
        preset.video_quality_value = "30".to_owned();
        assert_eq!(
            quality_args(
                &preset,
                nvenc,
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            ),
            vec!["-rc:v:0 constqp", "-qp:v:0 30"]
        );

        // 进阶参数里已显式写 -rc 时不再自动补。
        preset.video_quality_advanced_params = "-rc:v:0 vbr -cq 28".to_owned();
        assert_eq!(
            quality_args(
                &preset,
                nvenc,
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            ),
            vec!["-qp:v:0 30", "-rc:v:0 vbr -cq 28"]
        );
        preset.video_quality_advanced_params = String::new();

        // AMF CQP：-rc cqp（不带 qp 默认写在质量控制值里）。
        let amf = find_builtin_video_encoder("av1_amf").expect("内置 av1_amf");
        preset.video_encoder_codec = "av1_amf".to_owned();
        preset.video_quality_param_name = String::new();
        preset.video_quality_value = String::new();
        assert_eq!(
            quality_args(
                &preset,
                amf,
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            ),
            vec!["-rc:v:0 cqp"]
        );

        // VBR/CBR：NVENC 自动补 -rc，并追加比特率四参数。
        let nvenc = find_builtin_video_encoder("h264_nvenc").expect("内置 h264_nvenc");
        preset.video_encoder_codec = "h264_nvenc".to_owned();
        preset.video_quality_control_mode = crate::preset::QualityControlMode::Vbr;
        preset.video_quality_param_name = "-cq".to_owned();
        preset.video_quality_value = "28".to_owned();
        preset.video_bitrate_base = "4000k".to_owned();
        preset.video_bitrate_min = "2000k".to_owned();
        preset.video_bitrate_max = "8000k".to_owned();
        preset.video_bitrate_buffer = "16000k".to_owned();
        assert_eq!(
            quality_args(
                &preset,
                nvenc,
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            ),
            vec![
                "-rc:v:0 vbr",
                "-cq:v:0 28",
                "-b:v:0 4000k",
                "-minrate:v:0 2000k",
                "-maxrate:v:0 8000k",
                "-bufsize:v:0 16000k",
            ]
        );
        preset.video_quality_control_mode = crate::preset::QualityControlMode::Cbr;
        assert!(
            quality_args(
                &preset,
                nvenc,
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            )
            .contains(&"-rc:v:0 cbr".to_owned())
        );

        // TPE + 基础码率：二压阶段不写质量参数，但 min/max/bufsize 仍按 3FUI 全写。
        preset.video_quality_control_mode = crate::preset::QualityControlMode::Tpe;
        preset.video_quality_param_name = "-crf".to_owned();
        preset.video_quality_value = "20".to_owned();
        let args = quality_args(
            &preset,
            x264(),
            CommandStage::TwoPassFirst,
            &target(&["v:0"]),
            true,
        );
        assert!(!args.iter().any(|arg| arg.starts_with("-crf")));
        assert!(args.contains(&"-b:v:0 4000k".to_owned()));
        assert!(args.contains(&"-minrate:v:0 2000k".to_owned()));
        assert!(args.contains(&"-maxrate:v:0 8000k".to_owned()));
        assert!(args.contains(&"-bufsize:v:0 16000k".to_owned()));
        assert_eq!(
            quality_args(
                &preset,
                x264(),
                CommandStage::TwoPassSecond,
                &target(&["v:0"]),
                true
            ),
            args
        );
        // 基础码率有效时（可二压）普通单次也不写质量参数（3FUI 行为）。
        let normal = quality_args(
            &preset,
            x264(),
            CommandStage::NormalSingle,
            &target(&["v:0"]),
            true,
        );
        assert!(!normal.contains(&"-crf:v:0 20".to_owned()));
        assert!(normal.contains(&"-minrate:v:0 2000k".to_owned()));
        assert!(normal.contains(&"-maxrate:v:0 8000k".to_owned()));
        // 基础码率无效时回退写质量参数。
        preset.video_bitrate_base = String::new();
        let fallback = quality_args(
            &preset,
            x264(),
            CommandStage::NormalSingle,
            &target(&["v:0"]),
            true,
        );
        assert!(fallback.contains(&"-crf:v:0 20".to_owned()));
        preset.video_bitrate_base = "4000k".to_owned();

        // 未知/未选择：直接写用户填写参数名（空名则什么都不写）。
        preset.video_quality_control_mode = crate::preset::QualityControlMode::NotSelected;
        preset.video_quality_param_name = "-global_quality".to_owned();
        preset.video_quality_value = "25".to_owned();
        preset.video_bitrate_base = String::new();
        preset.video_bitrate_min = String::new();
        preset.video_bitrate_max = String::new();
        preset.video_bitrate_buffer = String::new();
        preset.video_quality_advanced_params = "-x264-params aq-mode=3".to_owned();
        assert_eq!(
            quality_args(
                &preset,
                x264(),
                CommandStage::NormalSingle,
                &target(&["v:0"]),
                true
            ),
            vec!["-global_quality:v:0 25", "-x264-params aq-mode=3"]
        );
    }

    #[test]
    fn audio_codec_args_and_default_extra_params() {
        let mut preset = PresetV6::default();
        preset.audio_encoder_id = "aac.fdk.he".to_owned();

        // HE-AAC：命令行名 + 数据库默认附加参数（真正写命令）。
        assert_eq!(
            audio_codec_args(&preset, &target(&["a:0"]), false, false),
            vec!["-c:a:0 libfdk_aac", "-profile:a:0 aac_he"]
        );
        assert_eq!(
            audio_codec_args(&preset, &[], false, false),
            vec!["-c:a libfdk_aac", "-profile:a aac_he"]
        );

        // want_audio：追加 -b:a/-sample_fmt/-ar 与两个质量参数（带选择器）。
        preset.audio_bitrate = "128k".to_owned();
        preset.audio_quality_param_name = "-q:a".to_owned();
        preset.audio_quality_value = "1.2".to_owned();
        preset.audio_quality_param_name2 = "-vbr".to_owned();
        preset.audio_quality_value2 = "4".to_owned();
        preset.audio_bit_depth = "s16".to_owned();
        preset.audio_sample_rate = "48000".to_owned();
        assert_eq!(
            audio_codec_args(&preset, &target(&["a:0"]), true, false),
            vec![
                "-c:a:0 libfdk_aac",
                "-profile:a:0 aac_he",
                "-b:a:0 128k",
                "-q:a:0 1.2",
                "-vbr:a:0 4",
                "-sample_fmt:a:0 s16",
                "-ar:a:0 48000",
            ]
        );

        // 复制流：只写 -c:a copy，不写附加参数。
        preset.audio_encoder_id = "audio.copy".to_owned();
        assert_eq!(
            audio_codec_args(&preset, &target(&["a:0"]), true, false),
            vec!["-c:a:0 copy"]
        );
        // 复制流 + 来自滤镜：不写 -c:a（交给 ffmpeg 默认编码器），与 3FUI 一致。
        assert!(audio_codec_args(&preset, &target(&["a:0"]), true, true).is_empty());

        // 禁用 → -an。
        preset.audio_encoder_id = "audio.disable".to_owned();
        assert_eq!(
            audio_codec_args(&preset, &target(&["a:0"]), true, false),
            vec!["-an"]
        );

        // 未知私有 ID：不生成 -c:a，但仍写音频附加参数（3FUI 390-402）。
        preset.audio_encoder_id = "audio.unknown".to_owned();
        assert_eq!(
            audio_codec_args(&preset, &target(&["a:0"]), true, false),
            vec![
                "-b:a:0 128k",
                "-q:a:0 1.2",
                "-vbr:a:0 4",
                "-sample_fmt:a:0 s16",
                "-ar:a:0 48000",
            ]
        );
        // 空编码器 ID 同理（None 仍写附加参数）。
        preset.audio_encoder_id = String::new();
        assert_eq!(
            audio_codec_args(&preset, &target(&["a:0"]), true, false),
            vec![
                "-b:a:0 128k",
                "-q:a:0 1.2",
                "-vbr:a:0 4",
                "-sample_fmt:a:0 s16",
                "-ar:a:0 48000",
            ]
        );
        // 未请求音频输出 → 空。
        assert!(audio_codec_args(&preset, &target(&["a:0"]), false, false).is_empty());
    }

    #[test]
    fn video_codec_args_preset_profile_and_copy_boundaries() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_encoder_preset = "slower".to_owned();
        preset.video_encoder_profile = "high".to_owned();
        preset.video_encoder_tune = "film".to_owned();
        preset.video_frame_rate = "24000/1001".to_owned();
        preset.video_frame_rate_mode = "固定帧率 cfr".to_owned();
        preset.color_pixel_format = "yuv420p".to_owned();
        preset.color_process_mode = "仅写入元数据".to_owned();
        preset.color_matrix = "bt709".to_owned();
        preset.color_primaries = "bt709".to_owned();
        preset.color_transfer = "bt709".to_owned();
        preset.color_range = "tv".to_owned();
        preset.video_encoder_gpu = "0".to_owned();
        preset.video_encoder_threads = "8".to_owned();

        let expected = vec![
            "-c:v:0 libx264",
            "-preset:v:0 slower",
            "-profile:v:0 high",
            "-tune:v:0 film",
            "-r:v:0 24000/1001",
            "-fps_mode:v:0 cfr",
            "-pix_fmt:v:0 yuv420p",
            "-colorspace:v:0 bt709",
            "-color_primaries:v:0 bt709",
            "-color_trc:v:0 bt709",
            "-color_range:v:0 tv",
            "-gpu:v:0 0",
            "-threads:v:0 8",
        ];
        assert_eq!(
            video_codec_args(
                &preset,
                &target(&["v:0"]),
                true,
                false,
                CommandStage::NormalSingle,
            ),
            expected
        );
        // want_video = false 只写编码器选择。
        assert_eq!(
            video_codec_args(
                &preset,
                &target(&["v:0"]),
                false,
                false,
                CommandStage::NormalSingle,
            ),
            vec!["-c:v:0 libx264"]
        );
        // 无选择器：全局形式（参数名保持数据库写法，如 -profile:v）。
        let global = video_codec_args(&preset, &[], true, false, CommandStage::NormalSingle);
        assert_eq!(
            global[..3].to_vec(),
            vec!["-c:v libx264", "-preset slower", "-profile:v high"]
        );

        // 图片质量参数（按编码器数据库的参数名）。
        let mut image = PresetV6::default();
        image.video_encoder_codec = "png".to_owned();
        image.video_encoder_image_quality = "6".to_owned();
        assert_eq!(
            video_codec_args(
                &image,
                &target(&["v:0"]),
                true,
                false,
                CommandStage::NormalSingle,
            ),
            vec!["-c:v:0 png", "-compression_level:v:0 6"]
        );

        // 复制流：不写编码器附加参数，但保留色彩元数据；复制流+滤镜不写 -c:v。
        let mut copy = PresetV6::default();
        copy.video_encoder_codec = "copy".to_owned();
        copy.video_encoder_preset = "slower".to_owned();
        copy.color_process_mode = "写入元数据并转换".to_owned();
        copy.color_matrix = "bt709".to_owned();
        copy.color_range = "pc".to_owned();
        assert_eq!(
            video_codec_args(
                &copy,
                &target(&["v:0"]),
                true,
                false,
                CommandStage::NormalSingle,
            ),
            vec![
                "-c:v:0 copy",
                "-colorspace:v:0 bt709",
                "-color_range:v:0 pc"
            ]
        );
        assert_eq!(
            video_codec_args(
                &copy,
                &target(&["v:0"]),
                true,
                true,
                CommandStage::NormalSingle,
            ),
            vec!["-colorspace:v:0 bt709", "-color_range:v:0 pc"]
        );

        // 禁用 → -vn，附加参数全部跳过。
        let mut disabled = PresetV6::default();
        disabled.video_encoder_codec = "-vn".to_owned();
        disabled.video_encoder_preset = "slower".to_owned();
        assert_eq!(
            video_codec_args(
                &disabled,
                &target(&["v:0"]),
                true,
                false,
                CommandStage::NormalSingle,
            ),
            vec!["-vn"]
        );

        // 未知名称 → 自定义编码器命令行名为空，不写 -c:v（3FUI 行为）。
        let mut custom = PresetV6::default();
        custom.video_encoder_codec = "h264_vaapi".to_owned();
        assert_eq!(
            video_codec_args(&custom, &[], true, false, CommandStage::NormalSingle,),
            Vec::<String>::new()
        );

        // 色彩值 auto 视为空；帧率模式未知则省略。
        let mut color = PresetV6::default();
        color.video_encoder_codec = "libx264".to_owned();
        color.color_process_mode = "仅写入元数据".to_owned();
        color.color_matrix = "auto".to_owned();
        color.color_primaries = "bt2020".to_owned();
        color.video_frame_rate_mode = "未知模式".to_owned();
        assert_eq!(
            video_codec_args(
                &color,
                &target(&["v:0"]),
                true,
                false,
                CommandStage::NormalSingle,
            ),
            vec!["-c:v:0 libx264", "-color_primaries:v:0 bt2020"]
        );
    }

    #[test]
    fn per_target_quality_order_matches_3fui() {
        // 质量参数在每目标循环内（t0 附加 → t0 质量 → t1 附加 → t1 质量）。
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_encoder_preset = "slow".to_owned();
        preset.video_quality_control_mode = crate::preset::QualityControlMode::Crf;
        preset.video_quality_param_name = "crf".to_owned();
        preset.video_quality_value = "23".to_owned();
        assert_eq!(
            video_codec_args(
                &preset,
                &target(&["v:0", "v:1"]),
                true,
                false,
                CommandStage::NormalSingle,
            ),
            vec![
                "-c:v:0 libx264",
                "-c:v:1 libx264",
                "-preset:v:0 slow",
                "-crf:v:0 23",
                "-preset:v:1 slow",
                "-crf:v:1 23",
            ]
        );
    }

    #[test]
    fn decode_args_match_3fui() {
        let mut preset = PresetV6::default();
        preset.decode_decoder = "cuda".to_owned();
        preset.decode_cpu_threads = "4".to_owned();
        preset.decode_data_format = "cuda".to_owned();
        preset.decode_hw_param_name = "hwaccel_device".to_owned();
        preset.decode_hw_param_value = "0".to_owned();
        assert_eq!(
            decode_args(&preset),
            vec![
                "-hwaccel cuda",
                "-threads 4",
                "-hwaccel_output_format cuda",
                "-hwaccel_device 0",
            ]
        );

        // 只有参数名/值成对出现才写；解码器为空则省略。
        preset.decode_hw_param_value = String::new();
        preset.decode_decoder = String::new();
        assert_eq!(
            decode_args(&preset),
            vec!["-threads 4", "-hwaccel_output_format cuda"]
        );

        // 3FUI `生成解码参数` 用 `<> ""` 判空（不 trim），纯空格值原样写出
        // 纯空格解码器不会静默变成“自动”。此处锁定与 3FUI 一致的边缘语义。
        let mut whitespace = PresetV6::default();
        whitespace.decode_decoder = " ".to_owned();
        whitespace.decode_cpu_threads = "  ".to_owned();
        whitespace.decode_data_format = "\t".to_owned();
        whitespace.decode_hw_param_name = " hwaccel_device".to_owned();
        whitespace.decode_hw_param_value = " ".to_owned();
        assert_eq!(
            decode_args(&whitespace),
            vec![
                "-hwaccel  ",
                "-threads   ",
                "-hwaccel_output_format \t",
                "-hwaccel_device  ",
            ],
            "纯空格值应与 3FUI 一样原样写出，而不是被 trim 掉"
        );
    }

    #[test]
    fn second_pass_passlog_path() {
        let input = Path::new("/videos/输入 测试.mp4");
        let output = Path::new("/outputs/输出 测试.mkv");

        let first = second_pass_args(
            &PresetV6::default(),
            input,
            output,
            CommandStage::TwoPassFirst,
        );
        assert_eq!(first.len(), 2);
        assert_eq!(first[0], "-pass 1");
        let quoted = first[1]
            .strip_prefix("-passlogfile ")
            .expect("-passlogfile 片段");
        assert!(
            quoted.starts_with('"') && quoted.ends_with('"'),
            "passlog 路径需加引号"
        );
        let path = &quoted[1..quoted.len() - 1];
        assert!(
            path.starts_with("/videos/ffmpegfreeui-rs-passlog-输入 测试-"),
            "passlog 路径形状不符: {path}"
        );
        let token = path.rsplit('-').next().unwrap();
        assert_eq!(token.len(), 12, "sha256 前 6 字节 = 12 位 hex");
        assert!(
            token
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );

        let second = second_pass_args(
            &PresetV6::default(),
            input,
            output,
            CommandStage::TwoPassSecond,
        );
        assert_eq!(second[0], "-pass 2");
        // 两遍的 passlog 路径必须一致。
        assert_eq!(second[1], first[1]);

        // 非二压阶段不写 pass 参数。
        assert!(
            second_pass_args(
                &PresetV6::default(),
                input,
                output,
                CommandStage::NormalSingle
            )
            .is_empty()
        );
        assert!(
            second_pass_args(
                &PresetV6::default(),
                input,
                output,
                CommandStage::ProbeDuration
            )
            .is_empty()
        );

        // 输入为占位符/空：passlog 落在当前目录的相对名字（无目录前缀）。
        let placeholder = second_pass_args(
            &PresetV6::default(),
            Path::new("<InputFile>"),
            Path::new("<OutputFile>"),
            CommandStage::TwoPassFirst,
        );
        let quoted = placeholder[1].strip_prefix("-passlogfile ").unwrap();
        assert!(quoted.starts_with("\"ffmpegfreeui-rs-passlog-"));
        assert!(quoted.ends_with('"'));

        // 文件名非法字符替换为下划线。
        let sanitized = second_pass_args(
            &PresetV6::default(),
            Path::new("/videos/a<b>.mp4"),
            Path::new("/outputs/o.mkv"),
            CommandStage::TwoPassFirst,
        );
        assert!(
            sanitized[1].contains("ffmpegfreeui-rs-passlog-a_b_-"),
            "非法字符应替换: {}",
            sanitized[1]
        );
    }

    #[test]
    fn selector_helpers_match_3fui() {
        assert_eq!(normalize_ffmpeg_param("preset"), "-preset");
        assert_eq!(normalize_ffmpeg_param(" -preset "), "-preset");
        assert_eq!(normalize_ffmpeg_param(""), "");
        assert_eq!(apply_output_selector("-preset", "v:0"), "-preset:v:0");
        assert_eq!(apply_output_selector("-profile:a", "a:0"), "-profile:a:0");
        assert_eq!(apply_output_selector("-c:a", "a:1"), "-c:a:1");
        assert_eq!(apply_output_selector("-crf", ""), "-crf");
        // 未知/空参数名。
        assert_eq!(apply_output_selector("", "v:0"), "");
        // 选择器列表去空、去重（大小写不敏感）、保持顺序。
        assert_eq!(
            normalize_selector_list(&target(&["v:0", "V:0", "v:1", ""]), true),
            vec!["v:0".to_owned(), "v:1".to_owned()]
        );
        assert_eq!(normalize_selector_list(&[], true), vec![String::new()]);
        assert!(normalize_selector_list(&[], false).is_empty());
    }
}
