//! 编码器基准测试命令生成。
//!
//! 行为对齐上游 6.6.8 `视频编码器基准测试_v6.生成测试命令` 与
//! `预设命令行核心_v6.生成命令行（基准测试视频源:=…）`：
//! - 主输入替换为 `-f lavfi -i "testsrc2=size=WxH:rate=30"`（不带时长，靠超时终止）；
//! - 固定前置 `-nostdin -loglevel error -nostats -stats_period 0.1 -progress pipe:1`；
//! - 强制仅视频：滤镜图不连接音频/字幕、编码参数不生成音频、输出前追加 `-an`；
//! - 强制丢弃输出：`-f null -`（Windows 上游为 `NUL`，跨平台统一用 `-`）；
//! - 跳过四类自定义位置参数（开头/之前/之后/最后）与完全自己写模式；
//! - 解码参数只保留参数名为 `-init_hw_device` / `-filter_hw_device` 的硬件初始化项；
//! - 章节/元数据/附件/自动混流字幕/剪辑/帧服务器不参与；
//! - 保留编码器选择、质量参数、预设/配置文件/场景优化、像素格式、视频滤镜/缩放等参数。
//!
//! 本模块只克隆预设做修改，不写回用户当前预设。

use std::path::Path;

use crate::command::{GenerateOptions, GeneratedStage, generate_plan_with_options};
use crate::encoder::find_video_encoder;
use crate::preset::{
    AttachmentOption, ChapterOption, ChapterSource, CommandStage, EditMethod, MetadataOption,
    OutputFileParamUsage, PresetV6, SubtitleBurnFilter, SubtitleOperation, SubtitleSource,
};

/// 合成源帧率（上游固定 `rate=30`）。
pub const BENCHMARK_SOURCE_FPS: u32 = 30;

/// 基准测试固定前置参数（顺序与上游一致，位于 `-hide_banner -y` 之前）。
pub const BENCHMARK_LEADING_PARAMS: &str =
    "-nostdin -loglevel error -nostats -stats_period 0.1 -progress pipe:1";

/// 基准测试允许保留的解码硬件初始化参数名（其余解码参数不生成）。
pub const BENCHMARK_HW_INIT_PARAM_NAMES: [&str; 2] = ["-init_hw_device", "-filter_hw_device"];

/// 生成基准测试命令阶段。
///
/// `width`/`height` 为测试分辨率(`testsrc2=size=WxH`)。编码器必须存在且不是
/// 「复制流 / 禁用视频」；否则返回简体中文错误（不启动进程）。
///
/// 返回的阶段固定为 [`CommandStage::NormalSingle`]（基准测试不做二次编码/时长探测）。
pub fn generate_benchmark_stage(
    preset: &PresetV6,
    width: u32,
    height: u32,
) -> Result<GeneratedStage, String> {
    if width == 0 || height == 0 {
        return Err(format!(
            "基准测试分辨率非法：{width}×{height}，宽和高都必须大于 0。"
        ));
    }
    validate_benchmark_encoder(preset)?;

    let mut working = preset.clone();
    clear_for_benchmark(&mut working);

    let source = format!("testsrc2=size={width}x{height}:rate={BENCHMARK_SOURCE_FPS}");
    let plan = generate_plan_with_options(
        &working,
        Path::new(&source),
        Path::new("benchmark.out"),
        None,
        "",
        &GenerateOptions {
            video_only: true,
            force_single_stage: true,
            input_format: Some("lavfi".to_owned()),
        },
    );

    let mut stage = plan
        .stages
        .into_iter()
        .find(|stage| stage.stage == CommandStage::NormalSingle)
        .ok_or_else(|| "无法生成基准测试命令（未产生单次编码阶段）。".to_owned())?;
    stage.note = "基准测试：仅视频、丢弃输出，首帧后按 10 秒窗口统计。".to_owned();
    Ok(stage)
}

/// 校验当前视频编码器是否可用于基准测试（存在且不是复制流/禁用视频）。
fn validate_benchmark_encoder(preset: &PresetV6) -> Result<(), String> {
    let resolved = find_video_encoder(&preset.video_encoder_codec);
    let encoder = resolved.data();
    if preset.video_encoder_codec.trim().is_empty() || encoder.command_name.trim().is_empty() {
        return Err("请先选择要测试的视频或图片编码器。".to_owned());
    }
    if encoder.is_copy {
        return Err("当前编码器是「复制流」，不进行编码，无法用于基准测试。".to_owned());
    }
    if encoder.is_disabled {
        return Err("当前编码器是「禁用视频」，不进行编码，无法用于基准测试。".to_owned());
    }
    Ok(())
}

/// 克隆预设后按基准测试口径清理（不修改用户当前预设）。
fn clear_for_benchmark(preset: &mut PresetV6) {
    // 1. 自定义参数：四类位置参数全部跳过（上游基准测试分支不写）；完全自己写模式旁路。
    //    视频自定义参数（`自定义参数_视频参数`）属于视频参数，上游保留。
    preset.custom_full_command.clear();
    preset.custom_leading_params = BENCHMARK_LEADING_PARAMS.to_owned();
    preset.custom_before_input_params.clear();
    preset.custom_after_params.clear();
    preset.custom_trailing_params.clear();
    preset.custom_audio_params.clear();

    // 2. 输出：丢弃输出、关闭 MP4 索引前置（丢弃输出本来也不会写 faststart）。
    preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
    preset.output_mp4_faststart = false;

    // 3. 音频：整体旁路（视频 only 已在生成阶段跳过音频编码参数，这里再禁用音频编码器）。
    preset.audio_encoder_id = "audio.disable".to_owned();
    preset.audio_bitrate.clear();
    preset.audio_quality_param_name.clear();
    preset.audio_quality_value.clear();
    preset.audio_quality_param_name2.clear();
    preset.audio_quality_value2.clear();
    preset.audio_channels.clear();
    preset.audio_bit_depth.clear();
    preset.audio_sample_rate.clear();
    preset.loudnorm_target_enabled = false;
    preset.loudnorm_target.clear();
    preset.loudnorm_range_enabled = false;
    preset.loudnorm_range.clear();
    preset.loudnorm_peak_enabled = false;
    preset.loudnorm_peak.clear();
    preset.custom_audio_filters.clear();

    // 4. 流控制：视频参数只应用到主视频流 0:v:0，不保留其他视频/音频/字幕流。
    preset.stream_video_map = vec!["0:v:0".to_owned()];
    preset.stream_keep_other_video = false;
    preset.stream_audio_map.clear();
    preset.stream_keep_other_audio = false;
    preset.stream_subtitle_map.clear();
    preset.stream_keep_other_subtitle = false;
    preset.stream_subtitle_operation = SubtitleOperation::NotSelected;

    // 5. 字幕：不烧录任何字幕（输入文件/外部字幕在 testsrc2 输入下不存在）。
    preset.subtitle_burn_filter = SubtitleBurnFilter::NotSelected;
    preset.subtitle_source = SubtitleSource::NotSelected;
    preset.subtitle_custom_filter.clear();
    preset.subtitle_external_file_name.clear();
    preset.subtitle_external_folder.clear();
    preset.subtitle_embedded_stream.clear();

    // 6. 附加内容：章节/元数据/附件/自动混流字幕全部不生成。
    preset.metadata_option = MetadataOption::NotSelected;
    preset.metadata_items.clear();
    preset.chapter_option = ChapterOption::NotSelected;
    preset.chapter_source = ChapterSource::NotSelected;
    preset.chapter_file_path.clear();
    preset.attachment_option = AttachmentOption::NotSelected;
    preset.attachment_items.clear();
    preset.stream_auto_mux_srt = false;
    preset.stream_auto_mux_ass = false;
    preset.stream_auto_mux_ssa = false;
    preset.stream_auto_mux_to_movtext = false;

    // 7. 剪辑 / 帧服务器：不参与基准测试。
    preset.clip_method = EditMethod::UnknownMethod;
    preset.clip_start.clear();
    preset.clip_end.clear();
    preset.clip_decode_seconds.clear();
    preset.frameserver_use_avisynth = false;
    preset.frameserver_use_vapoursynth = false;
    preset.frameserver_avs_script.clear();
    preset.frameserver_vpy_script.clear();

    // 8. 解码覆盖：只保留硬件初始化参数(-init_hw_device / -filter_hw_device)。
    preset.decode_decoder.clear();
    preset.decode_cpu_threads.clear();
    preset.decode_data_format.clear();
    let hw_name = crate::command::encoders::normalize_ffmpeg_param(&preset.decode_hw_param_name);
    let keep_hw_init = BENCHMARK_HW_INIT_PARAM_NAMES.contains(&hw_name.as_str())
        && !preset.decode_hw_param_value.trim().is_empty();
    if !keep_hw_init {
        preset.decode_hw_param_name.clear();
        preset.decode_hw_param_value.clear();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use super::*;
    use crate::preset::QualityControlMode;

    fn test_preset(codec: &str) -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = codec.to_owned();
        preset
    }

    #[test]
    fn software_encoder_command_shape() {
        let mut preset = test_preset("libx264");
        preset.video_quality_control_mode = QualityControlMode::Crf;
        preset.video_quality_value = "23".to_owned();
        preset.video_encoder_preset = "slow".to_owned();
        preset.custom_video_params = "-tune zerolatency".to_owned();
        let stage = generate_benchmark_stage(&preset, 1280, 720).expect("应生成命令");

        assert_eq!(stage.stage, CommandStage::NormalSingle);
        let display = &stage.display;
        assert!(display.starts_with("-nostdin -loglevel error"), "{display}");
        assert!(display.contains("-nostats"), "{display}");
        assert!(display.contains("-stats_period 0.1"), "{display}");
        assert!(display.contains("-progress pipe:1"), "{display}");
        assert!(display.contains("-hide_banner -y"), "{display}");
        assert!(
            display.contains("-f lavfi -i \"testsrc2=size=1280x720:rate=30\""),
            "{display}"
        );
        assert!(display.contains("-c:v:0 libx264"), "{display}");
        assert!(display.contains("-preset:v:0 slow"), "{display}");
        assert!(display.contains("-crf"), "{display}");
        assert!(display.contains("-tune zerolatency"), "{display}");
        assert!(display.ends_with("-an -f null -"), "{display}");
        assert!(!display.contains("benchmark.out"), "{display}");
        assert!(!display.contains("-movflags +faststart"), "{display}");
        // argv 与 display 一致（执行用）。
        assert_eq!(stage.argv.first().map(String::as_str), Some("-nostdin"));
        assert!(
            stage
                .argv
                .iter()
                .any(|arg| arg == "testsrc2=size=1280x720:rate=30")
        );
        assert_eq!(stage.argv.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn hardware_encoders_keep_only_hw_init_decode_params() {
        for codec in ["h264_qsv", "hevc_qsv", "h264_nvenc"] {
            let mut preset = test_preset(codec);
            preset.decode_decoder = "qsv".to_owned();
            preset.decode_cpu_threads = "4".to_owned();
            preset.decode_data_format = "qsv".to_owned();
            preset.decode_hw_param_name = "-init_hw_device".to_owned();
            preset.decode_hw_param_value = "qsv=hw".to_owned();
            let display = generate_benchmark_stage(&preset, 1920, 1080)
                .expect("应生成命令")
                .display;
            assert!(display.contains("-init_hw_device qsv=hw"), "{display}");
            assert!(!display.contains("-hwaccel "), "{display}");
            assert!(!display.contains("-hwaccel_output_format"), "{display}");
            // 解码线程数不是硬件初始化参数，不生成（编码线程参数未设置）。
            assert!(!display.contains("-threads"), "{display}");
        }

        // -filter_hw_device 同样保留。
        let mut preset = test_preset("hevc_nvenc");
        preset.decode_hw_param_name = "-filter_hw_device".to_owned();
        preset.decode_hw_param_value = "vaapi".to_owned();
        let display = generate_benchmark_stage(&preset, 1280, 720)
            .expect("应生成命令")
            .display;
        assert!(display.contains("-filter_hw_device vaapi"), "{display}");

        // 非硬件初始化参数名 → 参数值一并清掉。
        preset.decode_hw_param_name = "-threads".to_owned();
        preset.decode_hw_param_value = "8".to_owned();
        let display = generate_benchmark_stage(&preset, 1280, 720)
            .expect("应生成命令")
            .display;
        assert!(!display.contains("-threads 8"), "{display}");
    }

    #[test]
    fn custom_params_extras_and_audio_are_cleared() {
        let mut preset = test_preset("libx264");
        preset.custom_full_command = "-custom-full <InputFile> <OutputFile>".to_owned();
        preset.custom_before_input_params = "-custom-before".to_owned();
        preset.custom_after_params = "-custom-after".to_owned();
        preset.custom_trailing_params = "-custom-trailing".to_owned();
        preset.custom_audio_params = "-custom-audio".to_owned();
        preset.audio_encoder_id = "aac.fdk".to_owned();
        preset.audio_bitrate = "192k".to_owned();
        preset.output_mp4_faststart = true;
        preset.output_container = ".mp4".to_owned();
        preset.clip_method = EditMethod::CutBothEnds;
        preset.clip_start = "00:00:05".to_owned();
        preset.clip_end = "00:00:10".to_owned();
        preset.frameserver_use_avisynth = true;
        preset.frameserver_avs_script = "/scripts/a.avs".to_owned();
        preset.metadata_option = MetadataOption::Keep;
        preset.chapter_option = ChapterOption::Clear;
        preset.attachment_option = AttachmentOption::Keep;
        preset.stream_keep_other_video = true;
        preset.stream_keep_other_audio = true;
        preset.stream_auto_mux_srt = true;

        let display = generate_benchmark_stage(&preset, 1280, 720)
            .expect("应生成命令")
            .display;
        for marker in [
            "-custom-full",
            "-custom-before",
            "-custom-after",
            "-custom-trailing",
            "-custom-audio",
            "-movflags +faststart",
            "-map_metadata",
            "-map_chapters",
            "-map 0:t?",
            "-c:a",
            "-ss ",
            "-f lavfi -i \"/scripts/a.avs\"",
        ] {
            assert!(!display.contains(marker), "不应包含 {marker}：{display}");
        }
        assert!(display.contains("-f lavfi -i \"testsrc2="), "{display}");
        assert!(display.ends_with("-an -f null -"), "{display}");
    }

    #[test]
    fn video_filters_and_encoder_gpu_threads_are_retained() {
        let mut preset = test_preset("libx264");
        preset.video_resolution = "640:360".to_owned();
        preset.video_encoder_gpu = "1".to_owned();
        preset.video_encoder_threads = "4".to_owned();
        let stage = generate_benchmark_stage(&preset, 1280, 720).expect("应生成命令");
        assert!(
            stage.filter_graph.to_lowercase().contains("scale")
                || stage.output_filter_args.to_lowercase().contains("scale"),
            "视频缩放滤镜应保留：graph={} out={} display={}",
            stage.filter_graph,
            stage.output_filter_args,
            stage.display
        );
        assert!(stage.display.contains("-gpu:v:0 1"), "{}", stage.display);
        assert!(
            stage.display.contains("-threads:v:0 4"),
            "{}",
            stage.display
        );
        // 视频 only：不生成音频滤镜/音频编码参数。
        assert!(!stage.display.contains("-filter:a"), "{}", stage.display);
        assert!(!stage.display.contains("-c:a"), "{}", stage.display);
    }

    #[test]
    fn video_only_filter_graph_skips_subtitle_burn() {
        let mut preset = test_preset("libx264");
        preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        preset.subtitle_source = SubtitleSource::ExternalFile;
        preset.subtitle_external_file_name = "字幕.ass".to_owned();
        let stage = generate_benchmark_stage(&preset, 1280, 720).expect("应生成命令");
        assert!(stage.filter_graph.is_empty(), "{}", stage.filter_graph);
        assert!(
            !stage.display.contains("-filter_complex"),
            "{}",
            stage.display
        );
    }

    #[test]
    fn copy_and_disabled_encoders_are_rejected() {
        let copy =
            generate_benchmark_stage(&test_preset("copy"), 1280, 720).expect_err("复制流应报错");
        assert!(copy.contains("复制流"), "{copy}");

        let disabled =
            generate_benchmark_stage(&test_preset("-vn"), 1280, 720).expect_err("禁用视频应报错");
        assert!(disabled.contains("禁用视频"), "{disabled}");

        let missing = generate_benchmark_stage(&PresetV6::default(), 1280, 720)
            .expect_err("未选择编码器应报错");
        assert!(missing.contains("请先选择"), "{missing}");

        let unknown = generate_benchmark_stage(&test_preset("not-a-real-encoder"), 1280, 720)
            .expect_err("未知编码器应报错");
        assert!(unknown.contains("请先选择"), "{unknown}");
    }

    #[test]
    fn invalid_resolution_is_rejected() {
        let error =
            generate_benchmark_stage(&test_preset("libx264"), 0, 720).expect_err("0 宽应报错");
        assert!(error.contains("分辨率非法"), "{error}");
    }

    #[test]
    fn tpe_bitrate_preset_stays_single_stage() {
        // 普通输出遇到 TPE+码率会生成两遍；基准测试必须固定单次。
        let mut preset = test_preset("libx264");
        preset.video_quality_control_mode = QualityControlMode::Tpe;
        preset.video_bitrate_base = "4000k".to_owned();
        let stage = generate_benchmark_stage(&preset, 1280, 720).expect("应生成命令");
        assert_eq!(stage.stage, CommandStage::NormalSingle);
        assert!(!stage.display.contains("-pass 1"), "{}", stage.display);
        assert!(!stage.display.contains("-pass 2"), "{}", stage.display);
    }

    #[test]
    fn user_preset_is_not_modified() {
        let mut preset = test_preset("libx264");
        preset.custom_after_params = "-user-after".to_owned();
        preset.output_file_param_usage = OutputFileParamUsage::Normal;
        let snapshot = preset.clone();
        let _ = generate_benchmark_stage(&preset, 1280, 720).expect("应生成命令");
        assert_eq!(preset, snapshot);
    }

    #[test]
    fn ordinary_output_plan_keeps_default_behavior() {
        // 增加 options 参数后，普通调用行为不变：仍可生成二次编码两阶段。
        let mut preset = test_preset("libx264");
        preset.video_quality_control_mode = QualityControlMode::Tpe;
        preset.video_bitrate_base = "4000k".to_owned();
        let plan = crate::command::generate_plan(
            &preset,
            Path::new("/videos/in.mp4"),
            Path::new("/outputs/out.mkv"),
            None,
            "",
        );
        assert_eq!(plan.len(), 2);
        assert_eq!(plan.stages[0].stage, CommandStage::TwoPassFirst);
        assert_eq!(plan.stages[1].stage, CommandStage::TwoPassSecond);
    }
}
