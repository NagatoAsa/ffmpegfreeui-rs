//! 阶段化命令总装（Task 15）：九桶顺序 + `CommandPlan` API。
//!
//! 复刻 3FUI v6.2.42 `预设命令行核心_v6.vb` 的 `生成阶段化命令行` / `生成命令行`：
//! - 阶段：普通单次 / FFprobe 获取时长 / 二次编码第一遍 / 第二遍；
//! - 调度：完全自己写短路 → 剪辑需 ffprobe → 可二压则 pass1+pass2，否则普通单次；
//! - 命令九桶顺序：前置 → `-hide_banner -y` → 输入前（剪辑输入侧+解码）→ 主输入 →
//!   主输入后（之前参数）→ 额外输入（章节/自动混流字幕/封面/附件）→ 输出前（剪辑输出侧、
//!   `-filter_complex`、映射、输出滤镜、编码参数、`-an`、元数据章节附件、之后参数）→
//!   输出目标（正常/不附加/丢弃）→ 输出后（最后参数）；
//! - 输出目标三态：正常写 `Q(输出)`；不附加不写；丢弃用 `-f null NUL`（Unix 改为 `-f null -`）。

pub mod args;
pub mod benchmark;
pub mod encoders;
pub mod extras;
pub mod filters;
pub mod frameserver;
pub mod graph;
pub mod naming;
pub mod output;

pub use crate::preset::CommandStage;
pub use benchmark::generate_benchmark_stage;

use std::path::Path;

use crate::command::args::{tokenize_windows, Placeholders};
use crate::command::encoders::{audio_codec_args, decode_args, second_pass_args, video_codec_args};
use crate::command::extras::build_extras;
use crate::command::filters::format_seconds;
use crate::command::graph::{build_graph_with_io, output_container_suffix};
use crate::command::naming::without_extension_keep_separator;
use crate::encoder::container::capabilities;
use crate::encoder::{find_audio_encoder, find_video_encoder};
use crate::preset::normalize::normalize;
use crate::preset::{
    EditMethod, OutputFileParamUsage, PresetV6, QualityControlMode, VideoEncoderType,
};

/// 命令执行程序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessProgram {
    /// `ffmpeg`。
    Ffmpeg,
    /// `ffprobe`（仅获取时长阶段）。
    Ffprobe,
}

/// 生成的一个命令阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedStage {
    /// 阶段。
    pub stage: CommandStage,
    /// 执行程序。
    pub program: ProcessProgram,
    /// 参数显示文本（与 3FUI 逐字符兼容；不含程序名）。
    pub display: String,
    /// 参数数组（由 display 按 Windows 规则切分；不含程序名）。
    pub argv: Vec<String>,
    /// 滤镜图（`-filter_complex` 内容，空串表示无）。
    pub filter_graph: String,
    /// 映射参数（单空格连接后的文本）。
    pub map_args: String,
    /// 输出滤镜参数（`-filter:v`/`-filter:a`）。
    pub output_filter_args: String,
    /// 是否需要媒体总时长（剪辑/二压提示）。
    pub needs_duration: bool,
    /// 阶段说明/降级原因。
    pub note: String,
}

/// 阶段化命令计划。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandPlan {
    /// 阶段列表（按执行顺序）。
    pub stages: Vec<GeneratedStage>,
}

impl CommandPlan {
    /// 是否为空计划。
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    /// 阶段数量。
    pub fn len(&self) -> usize {
        self.stages.len()
    }
}

/// 命令生成附加选项（普通输出使用 [`GenerateOptions::default`]）。
///
/// 基准测试等特殊场景不改变用户预设，只在生成时覆盖少量行为（[`generate_benchmark_stage`]）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerateOptions {
    /// 强制仅视频：滤镜图不连接音频/字幕，编码参数不生成音频，输出前追加 `-an`。
    pub video_only: bool,
    /// 强制单次阶段：不插入 FFprobe 获取时长 / 二次编码阶段（基准测试固定单次）。
    pub force_single_stage: bool,
    /// 主输入格式：在 `-i` 前写 `-f <格式>`（基准测试用 `lavfi`）。
    pub input_format: Option<String>,
}

/// 生成阶段化命令计划（3FUI `生成阶段化命令行`）。
///
/// `duration_secs` 为已探测到的媒体总时长（秒）；`None` 时会按 3FUI 规则决定是否插入
/// FFprobe 阶段（掐头去尾/剔除中间需要总时长）。
pub fn generate_plan(
    preset: &PresetV6,
    input: &Path,
    output: &Path,
    duration_secs: Option<f64>,
    script_suffix: &str,
) -> CommandPlan {
    generate_plan_with_options(
        preset,
        input,
        output,
        duration_secs,
        script_suffix,
        &GenerateOptions::default(),
    )
}

/// 生成阶段化命令计划（可覆盖视频 only / 单阶段 / 输入格式等特殊场景行为）。
pub fn generate_plan_with_options(
    preset: &PresetV6,
    input: &Path,
    output: &Path,
    duration_secs: Option<f64>,
    script_suffix: &str,
    options: &GenerateOptions,
) -> CommandPlan {
    let mut working = preset.clone();
    normalize(&mut working);
    let input_text = input.to_string_lossy().into_owned();
    let output_text = output.to_string_lossy().into_owned();
    let duration_text = duration_secs.map(format_seconds).unwrap_or_default();
    let mut stages: Vec<GeneratedStage> = Vec::new();

    if !working.custom_full_command.trim().is_empty() {
        stages.push(generate_stage(
            &working,
            &input_text,
            &output_text,
            &duration_text,
            script_suffix,
            CommandStage::NormalSingle,
            options,
        ));
        return CommandPlan { stages };
    }

    let needs_duration = matches!(
        working.clip_method,
        EditMethod::CutBothEnds | EditMethod::RemoveMiddle
    ) && duration_text.trim().is_empty();
    if needs_duration && !options.force_single_stage {
        stages.push(generate_stage(
            &working,
            &input_text,
            &output_text,
            &duration_text,
            script_suffix,
            CommandStage::ProbeDuration,
            options,
        ));
    }

    if can_two_pass(&working) && !options.force_single_stage {
        stages.push(generate_stage(
            &working,
            &input_text,
            &output_text,
            &duration_text,
            script_suffix,
            CommandStage::TwoPassFirst,
            options,
        ));
        stages.push(generate_stage(
            &working,
            &input_text,
            &output_text,
            &duration_text,
            script_suffix,
            CommandStage::TwoPassSecond,
            options,
        ));
    } else {
        stages.push(generate_stage(
            &working,
            &input_text,
            &output_text,
            &duration_text,
            script_suffix,
            CommandStage::NormalSingle,
            options,
        ));
    }
    CommandPlan { stages }
}

/// FFprobe 获取时长命令（3FUI 固定形式）。
///
/// `needs_duration = false`：本阶段本身就是“获取时长”的实现，不再要求外层先取得时长
/// （审计 A-13；该字段此前误置 true，仅透传到 `needs_media_duration` 且无消费方）。
pub fn probe_duration_command(input: &Path) -> GeneratedStage {
    let input_text = input.to_string_lossy().into_owned();
    let display = format!(
        "-v error -show_entries format=duration -of default=noprint_wrappers=1:nokey=1 {}",
        quote_value(&input_text)
    );
    staged(
        CommandStage::ProbeDuration,
        ProcessProgram::Ffprobe,
        display,
        false,
        "获取媒体总时长",
    )
}

/// 展示计划文本：每阶段一行 `程序名 参数`，阶段之间空行分隔（3FUI `生成命令行展示文本`）。
pub fn display_plan(plan: &CommandPlan, ffmpeg_display: &str, ffprobe_display: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for stage in &plan.stages {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        let program = match stage.program {
            ProcessProgram::Ffmpeg => ffmpeg_display,
            ProcessProgram::Ffprobe => ffprobe_display,
        };
        lines.push(format!("{program} {}", stage.display).trim_end().to_owned());
    }
    lines.join("\n")
}

fn staged(
    stage: CommandStage,
    program: ProcessProgram,
    display: String,
    needs_duration: bool,
    note: &str,
) -> GeneratedStage {
    GeneratedStage {
        stage,
        program,
        argv: tokenize_windows(&display).unwrap_or_default(),
        display,
        filter_graph: String::new(),
        map_args: String::new(),
        output_filter_args: String::new(),
        needs_duration,
        note: note.to_owned(),
    }
}

fn quote_value(value: &str) -> String {
    crate::command::args::quote_windows(value)
}

fn normalize_command_newlines(value: &str) -> String {
    value.trim().replace("\r\n", " ").replace(['\n', '\r'], " ")
}

fn can_two_pass(preset: &PresetV6) -> bool {
    if preset.video_quality_control_mode.normalized() != QualityControlMode::Tpe {
        return false;
    }
    if preset.video_bitrate_base.trim().is_empty() {
        return false;
    }
    if preset.video_encoder_type == VideoEncoderType::Image {
        return false;
    }
    let resolved_video = find_video_encoder(&preset.video_encoder_codec);
    let encoder = resolved_video.data();
    !(encoder.is_copy || encoder.is_disabled)
}

fn generate_stage(
    preset: &PresetV6,
    input_file: &str,
    output_file: &str,
    duration_text: &str,
    script_suffix: &str,
    stage: CommandStage,
    options: &GenerateOptions,
) -> GeneratedStage {
    if stage == CommandStage::ProbeDuration {
        return probe_duration_command(Path::new(input_file));
    }
    if !preset.custom_full_command.trim().is_empty() {
        let placeholders = Placeholders {
            input: input_file,
            output: output_file,
            duration: duration_text,
            preview: false,
        };
        let display = normalize_command_newlines(&placeholders.apply(&preset.custom_full_command));
        return GeneratedStage {
            argv: tokenize_windows(&display).unwrap_or_default(),
            display,
            ..staged(stage, ProcessProgram::Ffmpeg, String::new(), false, "")
        };
    }

    let placeholders = Placeholders {
        input: input_file,
        output: output_file,
        duration: duration_text,
        preview: false,
    };
    let mut note = String::new();
    let mut stage = stage;

    // 二压阶段的前置条件不满足时降级为普通单次（3FUI 行为）。
    if matches!(
        stage,
        CommandStage::TwoPassFirst | CommandStage::TwoPassSecond
    ) {
        let mut fallback_note: Option<&str> = None;
        if preset.video_bitrate_base.trim().is_empty() {
            fallback_note = Some("二次编码需要填写基础码率，已按普通单次生成。");
        } else {
            let resolved_video = find_video_encoder(&preset.video_encoder_codec);
            let encoder = resolved_video.data();
            if preset.video_encoder_type == VideoEncoderType::Image
                || encoder.is_copy
                || encoder.is_disabled
            {
                fallback_note = Some(
                    "二次编码需要实际重编码视频流，当前视频编码设置不适用，已按普通单次生成。",
                );
            }
        }
        if let Some(message) = fallback_note {
            note = message.to_owned();
            stage = CommandStage::NormalSingle;
        }
    }

    let clip = generate_clip_parameters(preset, stage, duration_text);
    let mut leading: Vec<String> = Vec::new();
    let mut input_before: Vec<String> = Vec::new();
    let mut input_after: Vec<String> = Vec::new();
    let mut extra_inputs: Vec<String> = Vec::new();
    let mut output_before: Vec<String> = Vec::new();
    let mut output_after: Vec<String> = Vec::new();

    push_clean(
        &mut leading,
        &placeholders.apply(&preset.custom_leading_params),
    );
    push_clean(
        &mut input_after,
        &placeholders.apply(&preset.custom_before_input_params),
    );
    push_clean(
        &mut output_after,
        &placeholders.apply(&preset.custom_trailing_params),
    );
    push_clean(&mut input_before, &clip.input_before);
    push_clean(&mut input_before, &decode_args(preset).join(" "));
    let main_input = generate_main_input(
        preset,
        input_file,
        script_suffix,
        options.input_format.as_deref(),
    );
    let video_only = stage == CommandStage::TwoPassFirst || options.video_only;

    let graph = build_graph_with_io(preset, video_only, input_file, output_file, false);
    push_clean(&mut output_before, &clip.output_before);
    if !graph.graph.is_empty() {
        output_before.push(format!("-filter_complex {}", quote_value(&graph.graph)));
    }
    push_clean(&mut output_before, &graph.map_args.join(" "));
    push_clean(&mut output_before, &graph.output_filter_args.join(" "));

    let mut encoding: Vec<String> = Vec::new();
    encoding.extend(video_codec_args(
        preset,
        &graph.video_selectors,
        graph.requests.video,
        graph.from_filter.video,
        stage,
    ));
    if !preset.custom_video_params.trim().is_empty() {
        encoding.push(placeholders.apply(&preset.custom_video_params));
    }
    if !video_only {
        encoding.extend(audio_codec_args(
            preset,
            &graph.audio_selectors,
            graph.requests.audio,
            graph.from_filter.audio,
        ));
    }
    if !preset.custom_audio_params.trim().is_empty() {
        encoding.push(placeholders.apply(&preset.custom_audio_params));
    }
    encoding.extend(second_pass_args(
        preset,
        Path::new(input_file),
        Path::new(output_file),
        stage,
    ));
    push_clean(&mut output_before, &encoding.join(" "));
    if video_only {
        output_before.push("-an".to_owned());
    }

    if !video_only {
        let mut extras = build_extras(
            preset,
            input_file,
            output_file,
            graph.counts.video,
            graph.counts.subtitle,
        );
        if extras.explicit_map && graph.map_args.is_empty() {
            let suffix = output_container_suffix(preset, output_file);
            let caps = capabilities(&suffix);
            let resolved_video = find_video_encoder(&preset.video_encoder_codec);
            let video_encoder = resolved_video.data();
            let audio_encoder = find_audio_encoder(&preset.audio_encoder_id);
            let add_video = !video_encoder.is_disabled && caps.default_map_main_video;
            let add_audio =
                !audio_encoder.is_some_and(|data| data.is_disabled) && caps.default_map_main_audio;
            if add_video {
                output_before.push("-map 0:v:0?".to_owned());
            }
            if add_audio {
                output_before.push("-map 0:a:0?".to_owned());
            }
            if extras.cover_count > 0 {
                extras.renumber_cover_video_streams(if add_video { 1 } else { 0 });
            }
            if extras.autosub_count > 0 {
                extras.renumber_autosub_streams(0);
            }
        }
        extra_inputs.extend(extras.extra_inputs);
        output_before.extend(extras.output_args);
    }
    // 3FUI `预设命令行核心_v6.vb:192-195`：非丢弃输出、勾选 MP4 索引前置且容器为 `.mp4`
    // 时在「输出前」桶追加 `-movflags +faststart`（位于附加片段之后、之后参数之前）。
    let discard_output = stage == CommandStage::TwoPassFirst
        || preset.output_file_param_usage == OutputFileParamUsage::DeclareDiscardOutput;
    if !discard_output
        && preset.output_mp4_faststart
        && preset.output_container.trim().to_lowercase() == ".mp4"
    {
        output_before.push("-movflags +faststart".to_owned());
    }
    push_clean(
        &mut output_before,
        &placeholders.apply(&preset.custom_after_params),
    );

    // 输出目标三态。
    let mut command: Vec<String> = Vec::new();
    command.extend(leading.into_iter().filter(|item| !item.trim().is_empty()));
    command.push("-hide_banner".to_owned());
    command.push("-y".to_owned());
    command.extend(
        input_before
            .into_iter()
            .filter(|item| !item.trim().is_empty()),
    );
    command.extend(
        main_input
            .into_iter()
            .filter(|item| !item.trim().is_empty()),
    );
    command.extend(
        input_after
            .into_iter()
            .filter(|item| !item.trim().is_empty()),
    );
    command.extend(
        extra_inputs
            .into_iter()
            .filter(|item| !item.trim().is_empty()),
    );
    command.extend(
        output_before
            .into_iter()
            .filter(|item| !item.trim().is_empty()),
    );
    if discard_output {
        // 3FUI 写 `-f null NUL`；Unix 用 `-f null -`。
        command.push("-f null".to_owned());
        command.push("-".to_owned());
    } else if preset.output_file_param_usage != OutputFileParamUsage::NoAttach {
        command.push(quote_value(output_file));
    }
    command.extend(
        output_after
            .into_iter()
            .filter(|item| !item.trim().is_empty()),
    );

    let display = command
        .iter()
        .filter(|item| !item.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    GeneratedStage {
        argv: tokenize_windows(&display).unwrap_or_default(),
        display,
        filter_graph: graph.graph,
        map_args: graph.map_args.join(" "),
        output_filter_args: graph.output_filter_args.join(" "),
        needs_duration: clip.needs_duration,
        note,
        ..staged(stage, ProcessProgram::Ffmpeg, String::new(), false, "")
    }
}

fn push_clean(target: &mut Vec<String>, value: &str) {
    let trimmed = normalize_command_newlines(value);
    if !trimmed.is_empty() {
        target.push(trimmed);
    }
}

/// 主输入参数（AviSynth / VapourSynth / 普通文件）。
///
/// `input_format` 非空时强制 `<格式>` 输入（基准测试：`-f lavfi -i <源>`），
/// 此时不使用帧服务器脚本（与 3FUI 基准测试主输入替换一致）。
fn generate_main_input(
    preset: &PresetV6,
    input_file: &str,
    script_suffix: &str,
    input_format: Option<&str>,
) -> Vec<String> {
    if let Some(format) = input_format
        .map(str::trim)
        .filter(|format| !format.is_empty())
    {
        return vec![
            "-f".to_owned(),
            format.to_owned(),
            "-i".to_owned(),
            quote_value(input_file),
        ];
    }
    if preset.frameserver_use_avisynth && !preset.frameserver_avs_script.trim().is_empty() {
        return vec![
            "-i".to_owned(),
            quote_value(&derive_script_path(input_file, ".avs", script_suffix)),
        ];
    }
    if preset.frameserver_use_vapoursynth && !preset.frameserver_vpy_script.trim().is_empty() {
        let ext = vapoursynth_script_extension(&preset.frameserver_vpy_script);
        return vec![
            "-f vapoursynth".to_owned(),
            "-i".to_owned(),
            quote_value(&derive_script_path(input_file, &ext, script_suffix)),
        ];
    }
    vec!["-i".to_owned(), quote_value(input_file)]
}

/// VapourSynth 脚本模板扩展名（3FUI `Path.GetExtension(脚本文件)`：只看文件名，不看目录）。
///
/// 目录名里的点不参与判断（`/a.b/script` → 空 → 回退 `.vpy`）；没有扩展名时同样回退 `.vpy`。
pub fn vapoursynth_script_extension(script_file: &str) -> String {
    let file_name = crate::command::naming::file_name_keep_separator(script_file.trim());
    let extension = std::path::Path::new(&file_name)
        .extension()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    if extension.trim().is_empty() {
        ".vpy".to_owned()
    } else {
        format!(".{extension}")
    }
}

/// 派生帧服务器脚本路径（3FUI `派生脚本路径`）。
pub fn derive_script_path(input_file: &str, extension: &str, script_suffix: &str) -> String {
    // 3FUI `清理二次编码日志文件名`：空后缀回退 `input`（所以空后缀脚本名是 `.input.avs`）。
    let suffix = crate::command::naming::sanitize_passlog_file_name(script_suffix.trim());
    let suffix_part = format!(".{suffix}");
    let extension = if extension.trim().is_empty() {
        ".vpy"
    } else {
        extension
    };
    if input_file == crate::command::filters::INPUT_PLACEHOLDER || input_file == "<InputFile>" {
        return format!("<InputFileWithOutExtension>{suffix_part}{extension}");
    }
    let stem = without_extension_keep_separator(input_file);
    if stem.trim().is_empty() {
        return String::new();
    }
    format!("{stem}{suffix_part}{extension}")
}

/// 剪辑参数片段（3FUI `剪辑参数片段`）。
struct ClipParameters {
    input_before: String,
    output_before: String,
    needs_duration: bool,
}

fn generate_clip_parameters(
    preset: &PresetV6,
    _stage: CommandStage,
    duration_text: &str,
) -> ClipParameters {
    let mut clip = ClipParameters {
        input_before: String::new(),
        output_before: String::new(),
        needs_duration: false,
    };
    let start = preset.clip_start.trim().to_owned();
    let end = preset.clip_end.trim().to_owned();
    if start.is_empty() && end.is_empty() {
        return clip;
    }
    match preset.clip_method {
        EditMethod::Rough => clip.input_before = regular_clip(&start, &end),
        EditMethod::PreciseFromStart => clip.output_before = regular_clip(&start, &end),
        EditMethod::PreciseSeek => {
            let start_seconds = crate::command::filters::parse_time_seconds_public(&start);
            let decode_back = crate::command::filters::parse_time_seconds_public(
                preset.clip_decode_seconds.trim(),
            );
            if let (Some(start_seconds), Some(decode_back)) = (start_seconds, decode_back) {
                if decode_back > 0.0 {
                    let input_seek = (start_seconds - decode_back).max(0.0);
                    let output_start = start_seconds - input_seek;
                    clip.input_before = format!("-ss {}", format_seconds(input_seek));
                    let mut output_parts = vec![format!("-ss {}", format_seconds(output_start))];
                    if !end.is_empty() {
                        if let Some(end_seconds) =
                            crate::command::filters::parse_time_seconds_public(&end)
                        {
                            output_parts.push(format!(
                                "-to {}",
                                format_seconds((end_seconds - input_seek).max(0.0))
                            ));
                        } else {
                            output_parts.push(format!("-to {end}"));
                        }
                    }
                    clip.output_before = output_parts.join(" ");
                    return clip;
                }
            }
            clip.input_before = regular_clip(&start, &end);
        }
        EditMethod::CutBothEnds => {
            clip.needs_duration = true;
            clip.input_before = cut_both_ends(&start, &end, duration_text);
        }
        EditMethod::RemoveMiddle => clip.needs_duration = true,
        _ => {}
    }
    clip
}

fn regular_clip(start: &str, end: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !start.is_empty() {
        parts.push(format!("-ss {start}"));
    }
    if !end.is_empty() {
        parts.push(format!("-to {end}"));
    }
    parts.join(" ")
}

/// 3FUI `生成掐头去尾参数`。
fn cut_both_ends(start: &str, end: &str, _duration_text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !start.is_empty() {
        parts.push(format!("-ss {start}"));
    }
    let start_seconds = crate::command::filters::parse_time_seconds_public(start);
    if !end.is_empty() {
        if let Some(end_seconds) = crate::command::filters::parse_time_seconds_public(end) {
            if let Some(start_seconds) = start_seconds {
                parts.push(format!(
                    "-t {}",
                    format_seconds((end_seconds - start_seconds).max(0.0))
                ));
            } else {
                parts.push(format!("-t {}", format_seconds(end_seconds.max(0.0))));
            }
        } else {
            parts.push(format!("-t {end}"));
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use super::*;

    fn path(value: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(value)
    }

    #[test]
    fn plan_minimal_normal_stage_order() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/输入 测试.mp4"),
            &path("/outputs/输出 测试.mkv"),
            None,
            "",
        );
        assert_eq!(plan.len(), 1);
        let stage = &plan.stages[0];
        assert_eq!(stage.stage, CommandStage::NormalSingle);
        assert_eq!(stage.program, ProcessProgram::Ffmpeg);
        let display = &stage.display;
        let banner = display.find("-hide_banner -y").expect("固定桶");
        let input = display.find("-i ").expect("主输入");
        let output = display.rfind("/outputs/输出 测试.mkv").expect("输出目标");
        assert!(banner < input && input < output, "九桶顺序错误：{display}");
        assert!(display.ends_with("\"/outputs/输出 测试.mkv\""));
        assert_eq!(stage.argv.first().map(String::as_str), Some("-hide_banner"));
        assert!(stage.filter_graph.is_empty());
    }

    #[test]
    fn plan_custom_full_overrides_everything() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_resolution = "1920:1080".to_owned();
        preset.custom_full_command = "-custom -i <InputFile>\n<OutputFile>".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            None,
            "",
        );
        assert_eq!(plan.len(), 1);
        let display = &plan.stages[0].display;
        assert_eq!(display, "-custom -i /videos/in.mp4 /outputs/out.mkv");
        assert_eq!(
            plan.stages[0].argv,
            vec!["-custom", "-i", "/videos/in.mp4", "/outputs/out.mkv"]
        );
        assert!(plan.stages[0].filter_graph.is_empty());
    }

    #[test]
    fn plan_two_pass_when_tpe_and_bitrate() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_quality_control_mode = QualityControlMode::Tpe;
        preset.video_bitrate_base = "4000k".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            None,
            "",
        );
        assert_eq!(plan.len(), 2);
        assert_eq!(plan.stages[0].stage, CommandStage::TwoPassFirst);
        assert_eq!(plan.stages[1].stage, CommandStage::TwoPassSecond);
        let first = &plan.stages[0].display;
        assert!(first.contains("-pass 1"), "{first}");
        assert!(first.contains("-passlogfile "), "{first}");
        assert!(first.contains("-an"), "{first}");
        assert!(first.ends_with("-f null -"), "{first}");
        assert!(plan.stages[1].display.contains("-pass 2"));
        // 第一遍不生成音频编码参数
        assert!(!first.contains("-c:a"));
    }

    #[test]
    fn plan_ffprobe_stage_for_trim_modes() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.clip_method = EditMethod::CutBothEnds;
        preset.clip_start = "00:00:10".to_owned();
        preset.clip_end = "00:00:20".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            None,
            "",
        );
        assert_eq!(plan.len(), 2);
        assert_eq!(plan.stages[0].stage, CommandStage::ProbeDuration);
        assert_eq!(plan.stages[0].program, ProcessProgram::Ffprobe);
        assert!(plan.stages[0]
            .display
            .starts_with("-v error -show_entries format=duration"));
        // A-13：probe 阶段本身即“获取时长”，不应再要求外层提供时长。
        assert!(
            !plan.stages[0].needs_duration,
            "FFprobe 获取时长阶段 needs_duration 必须为 false"
        );
        let normal = &plan.stages[1].display;
        assert!(normal.contains("-ss 00:00:10"), "{normal}");
        assert!(normal.contains("-t 10"), "{normal}");

        // 已有总时长时不再插 FFprobe 阶段
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            Some(120.5),
            "",
        );
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.stages[0].stage, CommandStage::NormalSingle);
    }

    #[test]
    fn plan_discard_output_uses_null_sink() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            None,
            "",
        );
        let display = &plan.stages[0].display;
        assert!(display.contains("-f null -"), "{display}");
        assert!(!display.contains("/outputs/out.mkv"), "{display}");

        // 不附加：不写输出目标
        preset.output_file_param_usage = OutputFileParamUsage::NoAttach;
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            None,
            "",
        );
        assert!(!plan.stages[0].display.contains("/outputs/out.mkv"));
    }

    #[test]
    fn faststart_only_for_mp4_normal_output() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.output_container = ".mp4".to_owned();
        preset.output_mp4_faststart = true;
        preset.custom_after_params = "-custom-after".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mp4"),
            Some(60.0),
            "",
        );
        let display = &plan.stages[0].display;
        let faststart = display
            .find("-movflags +faststart")
            .expect("应写 faststart");
        assert!(faststart < display.find("-custom-after").unwrap());
        assert!(faststart < display.find("/outputs/out.mp4").unwrap());

        // 大小写不敏感；无点后缀（mp4）不触发（3FUI 只比较 ".mp4"）。
        preset.output_container = ".MP4".to_owned();
        let display = &generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.MP4"),
            Some(60.0),
            "",
        )
        .stages[0]
            .display;
        assert!(display.contains("-movflags +faststart"));
        preset.output_container = "mp4".to_owned();
        let display = &generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mp4"),
            Some(60.0),
            "",
        )
        .stages[0]
            .display;
        assert!(!display.contains("-movflags +faststart"));

        // 未勾选 / 丢弃输出 → 无 faststart。
        preset.output_container = ".mp4".to_owned();
        preset.output_mp4_faststart = false;
        let display = &generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mp4"),
            Some(60.0),
            "",
        )
        .stages[0]
            .display;
        assert!(!display.contains("-movflags +faststart"));
        preset.output_mp4_faststart = true;
        preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
        let display = &generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mp4"),
            Some(60.0),
            "",
        )
        .stages[0]
            .display;
        assert!(!display.contains("-movflags +faststart"));

        // 二压第一遍丢弃输出 → 无 faststart；第二遍有。
        preset.output_file_param_usage = OutputFileParamUsage::Normal;
        preset.video_quality_control_mode = QualityControlMode::Tpe;
        preset.video_bitrate_base = "3000k".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mp4"),
            Some(60.0),
            "",
        );
        assert_eq!(plan.len(), 2);
        assert!(!plan.stages[0].display.contains("-movflags +faststart"));
        assert!(plan.stages[1].display.contains("-movflags +faststart"));
    }

    #[test]
    fn vapoursynth_extension_uses_file_name_only() {
        assert_eq!(
            vapoursynth_script_extension("/scripts/a.b/template"),
            ".vpy"
        );
        assert_eq!(
            vapoursynth_script_extension("/scripts/a.b/template.vpy"),
            ".vpy"
        );
        assert_eq!(vapoursynth_script_extension("template.custom"), ".custom");
        assert_eq!(vapoursynth_script_extension(""), ".vpy");

        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.frameserver_use_vapoursynth = true;
        preset.frameserver_vpy_script = "/scripts/a.b/template".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            Some(60.0),
            "",
        );
        let display = &plan.stages[0].display;
        assert!(display.contains("-f vapoursynth"), "{display}");
        assert!(display.contains("/videos/in.input.vpy"), "{display}");
        assert!(!display.contains(".b/template"), "{display}");
    }

    #[test]
    fn display_plan_joins_stages_with_blank_lines() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.clip_method = EditMethod::CutBothEnds;
        preset.clip_start = "10".to_owned();
        preset.clip_end = "20".to_owned();
        let plan = generate_plan(
            &preset,
            &path("/videos/in.mp4"),
            &path("/outputs/out.mkv"),
            None,
            "",
        );
        let text = display_plan(&plan, "ffmpeg", "ffprobe");
        assert!(text.contains("\n\n"), "{text}");
        assert!(text.starts_with("ffprobe -v error"), "{text}");
    }
}
