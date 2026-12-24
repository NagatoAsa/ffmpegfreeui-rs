//! 分段编码的命令生成、合并与预览计划。
//!
//! - [`scan_probe_stage`] / [`validate_segment_stage`]：ffprobe 扫描与结构校验阶段；
//! - [`segment_encode_stage`] / [`segment_encode_command`]：单段视频重编码命令；
//! - [`generate_merge_plan`]：最终 concat 合并阶段（视频 `-c:v:0 copy`，音频在合并时一次处理）；
//! - [`generate_preview_plan`]：面板/队列共用的阶段模板（占位符不执行）。
//!
//! 复用的既有能力：解码参数、视频白名单滤镜片段构建（`filters::build_filter_item`）、
//! 视频编码参数（`encoders::video_codec_args`）、引号/argv 切分（`args`）以及合并阶段
//! 的滤镜图/附加输入/容器能力（`graph`/`extras`/`generate_merge_stage`）；不另拼一套参数。

use std::path::Path;

use crate::command::args::{Placeholders, quote_windows, tokenize_windows};
use crate::command::encoders::{decode_args, video_codec_args};
use crate::command::filters::build_filter_item;
use crate::command::graph::clean_linear_fragment;
use crate::command::{
    CommandPlan, CommandStage, GeneratedStage, ProcessProgram, generate_merge_stage, generate_plan,
    probe_duration_command,
};
use crate::preset::normalize::normalize;
use crate::preset::{FilterIdentifier, FilterStreamType, PresetV6};
use crate::segment::{SegmentError, SegmentIndex, SegmentSpan, conflict, enabled, format_f6};

/// 分段视频允许的滤镜标识符（视频白名单；目标流必须为视频）。
///
/// 冲突检查已经拒绝其它滤镜；命令生成仍做防御性复核，绝不静默生成非法链。
fn segment_video_filter_allowed(identifier: FilterIdentifier) -> bool {
    matches!(
        identifier,
        FilterIdentifier::Crop
            | FilterIdentifier::Scale
            | FilterIdentifier::Sharpen
            | FilterIdentifier::Flip
            | FilterIdentifier::ColorConvert
            | FilterIdentifier::ColorAdjust
            | FilterIdentifier::PixelFormatPreconvert
    )
}

/// 防御性拒绝：`SegmentError` 尚未提供冲突变体；
/// 正常调用方已在启动/校验时执行 [`conflict`]，此处仅保证“冲突预设返回错误而非非法命令”。
fn defensive_reject() -> SegmentError {
    SegmentError::InvalidIndex
}

fn ffprobe_stage(display: String, note: &str) -> GeneratedStage {
    GeneratedStage {
        stage: CommandStage::ProbeDuration,
        program: ProcessProgram::Ffprobe,
        argv: tokenize_windows(&display).unwrap_or_default(),
        display,
        filter_graph: String::new(),
        map_args: String::new(),
        output_filter_args: String::new(),
        needs_duration: false,
        note: note.to_owned(),
    }
}

/// 原片扫描阶段（3FUI `分段探测参数`）：ffprobe 读取视频包 PTS、帧率、起始时间与时长。
pub fn scan_probe_stage(input: &Path) -> GeneratedStage {
    let input_text = input.to_string_lossy().into_owned();
    let display = format!(
        "-v error -select_streams v:0 -show_entries packet=pts_time:stream=r_frame_rate:format=start_time,duration -of default=nw=1 {}",
        quote_windows(&input_text)
    );
    ffprobe_stage(display, "检查原片帧时间戳")
}

/// 分段结构校验阶段：ffprobe 读取段内包的 PTS、时基与 extradata 哈希。
pub fn validate_segment_stage(segment_file: &Path) -> GeneratedStage {
    let segment_text = segment_file.to_string_lossy().into_owned();
    let display = format!(
        "-v error -select_streams v:0 -show_entries packet=pts:stream=time_base,extradata_hash -show_data_hash sha256 -of default=nw=1 {}",
        quote_windows(&segment_text)
    );
    ffprobe_stage(display, "核对分段帧数和时间戳")
}

/// 构建分段阶段的视频滤镜链（`setpts=PTS-STARTPTS` + 排序系统中的视频白名单滤镜）。
fn segment_video_filters(
    preset: &PresetV6,
    input_text: &str,
    target_text: &str,
) -> Result<Vec<String>, SegmentError> {
    let mut fragments: Vec<String> = Vec::new();
    for item in &preset.filter_order {
        if item.target_stream_type == FilterStreamType::Audio {
            // 音频滤镜不进入分段视频链；合并阶段才处理。
            continue;
        }
        if item.target_stream_type != FilterStreamType::Video {
            // 目标流未设定/未知：视为非法链，防御性拒绝。
            return Err(defensive_reject());
        }
        if item.is_custom || !segment_video_filter_allowed(item.filter_identifier) {
            return Err(defensive_reject());
        }
        if let Some(fragment) = build_filter_item(preset, item, input_text, target_text, false) {
            let cleaned = clean_linear_fragment(&fragment);
            if !cleaned.is_empty() {
                fragments.push(cleaned);
            }
        }
    }
    Ok(fragments)
}

/// 生成单段重编码命令（3FUI `视频分段命令`）。
///
/// `seek`/`frames`/`frame_rate`/`timescale` 为文本参数，便于预览传入占位符
/// （`<起点秒>`/`<帧数>`/`<帧率>`/`<时间基分母>`）；实际执行由
/// [`segment_encode_stage`] 按布局填入真实值。
pub fn segment_encode_command(
    preset: &PresetV6,
    input: &Path,
    target: &Path,
    seek: &str,
    frames: &str,
    frame_rate: &str,
    timescale: &str,
) -> Result<GeneratedStage, SegmentError> {
    let mut working = preset.clone();
    normalize(&mut working);
    if conflict(&working).is_some() {
        return Err(defensive_reject());
    }

    let input_text = input.to_string_lossy().into_owned();
    let target_text = target.to_string_lossy().into_owned();
    let video_filters = segment_video_filters(&working, &input_text, &target_text)?;
    let mut filters: Vec<String> = vec!["setpts=PTS-STARTPTS".to_owned()];
    filters.extend(video_filters);
    let vf = quote_windows(&filters.join(","));

    let placeholders = Placeholders {
        input: &input_text,
        output: &target_text,
        duration: "",
        preview: false,
    };
    // 仅视频编码参数：复用现有视频编码参数 + 自定义视频参数（已过分段黑名单）。
    let mut encoding = video_codec_args(
        &working,
        &["v:0".to_owned()],
        true,
        true,
        CommandStage::NormalSingle,
    );
    if !working.custom_video_params.trim().is_empty() {
        encoding.push(placeholders.apply(&working.custom_video_params));
    }

    let mut parts: Vec<String> = vec![
        "-hide_banner".to_owned(),
        "-y".to_owned(),
        "-xerror".to_owned(),
        format!("-ss {seek}"),
    ];
    let decode = decode_args(&working).join(" ");
    if !decode.trim().is_empty() {
        parts.push(decode);
    }
    parts.push(format!("-i {}", quote_windows(&input_text)));
    parts.push("-map 0:v:0".to_owned());
    parts.push("-an -sn -dn -map_chapters -1".to_owned());
    parts.push(format!("-vf {vf}"));
    let encoded = encoding.join(" ");
    if !encoded.trim().is_empty() {
        parts.push(encoded);
    }
    parts.push(format!("-r {frame_rate}"));
    parts.push(format!("-frames:v {frames}"));
    parts.push(format!("-video_track_timescale {timescale}"));
    parts.push(quote_windows(&target_text));
    let display = parts.join(" ");

    Ok(GeneratedStage {
        stage: CommandStage::NormalSingle,
        program: ProcessProgram::Ffmpeg,
        argv: tokenize_windows(&display).unwrap_or_default(),
        display,
        filter_graph: String::new(),
        map_args: "-map 0:v:0".to_owned(),
        output_filter_args: String::new(),
        needs_duration: false,
        note: "视频分段".to_owned(),
    })
}

/// 生成单段重编码阶段：按布局跨度与索引填入 seek/帧数/帧率/时间基。
pub fn segment_encode_stage(
    preset: &PresetV6,
    input: &Path,
    target: &Path,
    span: &SegmentSpan,
    index: &SegmentIndex,
) -> Result<GeneratedStage, SegmentError> {
    if index.numerator == 0 || index.denominator == 0 {
        return Err(SegmentError::InvalidFrameRate);
    }
    if span.last_frame <= span.first_frame {
        return Err(SegmentError::SegmentTooShort);
    }
    let seek = format_f6(span.seek_seconds);
    let frames = (span.last_frame - span.first_frame).to_string();
    let frame_rate = format!("{}/{}", index.numerator, index.denominator);
    let timescale = index.numerator.to_string();
    segment_encode_command(
        preset,
        input,
        target,
        &seek,
        &frames,
        &frame_rate,
        &timescale,
    )
}

/// 生成最终合并计划：单阶段普通单次。
pub fn generate_merge_plan(
    preset: &PresetV6,
    input: &Path,
    output: &Path,
    concat_manifest: &Path,
    script_suffix: &str,
) -> CommandPlan {
    CommandPlan {
        stages: vec![generate_merge_stage(
            preset,
            input,
            output,
            concat_manifest,
            script_suffix,
        )],
    }
}

/// 生成预览计划。
///
/// 分段关闭或存在冲突：与现有 [`generate_plan`] 等价（含时长/二压/剪辑等原逻辑）；
/// 启用且无冲突：`[时长探测] + 原片扫描 + 分段模板 + 合并模板`。
/// 占位符（`<分段>.mp4`/`<分段清单>.ffconcat`/`<起点秒>` 等）原样保留，不执行。
pub fn generate_preview_plan(
    preset: &PresetV6,
    input: &Path,
    output: &Path,
    duration_secs: Option<f64>,
    script_suffix: &str,
) -> CommandPlan {
    if !enabled(preset) || conflict(preset).is_some() {
        return generate_plan(preset, input, output, duration_secs, script_suffix);
    }

    let input_text = input.to_string_lossy().into_owned();
    let output_text = output.to_string_lossy().into_owned();
    let mut stages: Vec<GeneratedStage> = Vec::new();
    if preset.video_segment_min_minutes > 0 {
        stages.push(probe_duration_command(input));
    }
    stages.push(scan_probe_stage(input));
    match segment_encode_command(
        preset,
        input,
        Path::new("<分段>.mp4"),
        "<起点秒>",
        "<帧数>",
        "<帧率>",
        "<时间基分母>",
    ) {
        Ok(stage) => stages.push(stage),
        Err(_) => {
            // 理论不可达（conflict 已通过）；防御性回退普通计划，不输出非法分段模板。
            return generate_plan(preset, input, output, duration_secs, script_suffix);
        }
    }
    stages.push(generate_merge_stage(
        preset,
        Path::new(&input_text),
        Path::new(&output_text),
        Path::new("<分段清单>.ffconcat"),
        script_suffix,
    ));
    CommandPlan { stages }
}
