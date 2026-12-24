//! 10 个命令生成黄金快照（display + argv）。
//!
//! 快照文件位于 `tests/golden/<name>.txt`，首次运行缺失时生成 `<name>.txt.new` 并失败，
//! 人工复核（对照 3FUI 规则/附录 B）后重命名为正式快照再提交。

#![allow(clippy::field_reassign_with_default)] // 快照用例里逐个设置字段更直观

use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::command::segment::{
    generate_merge_plan, generate_preview_plan, scan_probe_stage, segment_encode_stage,
    validate_segment_stage,
};
use ffmpegfreeui_rs_core::command::{CommandPlan, CommandStage, ProcessProgram, generate_plan};
use ffmpegfreeui_rs_core::preset::overview::render_command_template_with_programs;
use ffmpegfreeui_rs_core::preset::{
    AttachmentItem, AttachmentOption, AttachmentType, ChapterOption, ChapterSource, EditMethod,
    FilterIdentifier, FilterOrderItem, FilterStreamType, FlipMirror, MetadataItem, MetadataOption,
    OutputFileParamUsage, PresetV6, QualityControlMode, SubtitleAlignment, SubtitleBorderStyle,
    SubtitleBurnFilter, SubtitleColor, SubtitleOperation, SubtitleSource, VideoEncoderType,
};
use ffmpegfreeui_rs_core::segment::{SegmentIndex, SegmentSpan, layout};

fn input_path() -> PathBuf {
    PathBuf::from("/videos/输入 测试.mp4")
}

fn output_path(name: &str) -> PathBuf {
    PathBuf::from(format!("/outputs/输出 测试.{name}"))
}

fn base_video() -> PresetV6 {
    let mut preset = PresetV6::default();
    preset.video_encoder_type = VideoEncoderType::Video;
    preset.video_encoder_codec = "libx264".to_owned();
    preset.video_encoder_category = "H.264/AVC".to_owned();
    preset
}

fn custom_item(content: &str, stream_type: FilterStreamType) -> FilterOrderItem {
    FilterOrderItem {
        filter_identifier: if stream_type == FilterStreamType::Audio {
            FilterIdentifier::CustomAudioFilter
        } else {
            FilterIdentifier::CustomVideoFilter
        },
        target_stream_type: stream_type,
        is_custom: true,
        custom_filter_content: content.to_owned(),
        ..FilterOrderItem::default()
    }
}

fn render_plan(plan: &CommandPlan) -> String {
    let mut out = String::new();
    for (index, stage) in plan.stages.iter().enumerate() {
        let stage_name = match stage.stage {
            CommandStage::NormalSingle => "普通单次",
            CommandStage::ProbeDuration => "FFprobe获取时长",
            CommandStage::TwoPassFirst => "二次编码第一遍",
            CommandStage::TwoPassSecond => "二次编码第二遍",
            CommandStage::Unknown(_) => "未知",
        };
        let program = match stage.program {
            ffmpegfreeui_rs_core::command::ProcessProgram::Ffmpeg => "ffmpeg",
            ffmpegfreeui_rs_core::command::ProcessProgram::Ffprobe => "ffprobe",
        };
        out.push_str(&format!("== stage {index}: {stage_name} ({program}) ==\n"));
        out.push_str(&format!("needs_duration: {}\n", stage.needs_duration));
        if !stage.note.is_empty() {
            out.push_str(&format!("note: {}\n", stage.note));
        }
        out.push_str(&format!("display: {}\n", stage.display));
        out.push_str("argv:\n");
        for argument in &stage.argv {
            out.push_str(&format!("  {argument:?}\n"));
        }
        out.push_str(&format!("filter_graph: {:?}\n", stage.filter_graph));
        out.push_str(&format!("map_args: {:?}\n", stage.map_args));
        out.push_str(&format!(
            "output_filter_args: {:?}\n\n",
            stage.output_filter_args
        ));
    }
    out
}

/// 快照断言：缺失时写 `.new` 并失败（INSTA-free）。
fn assert_golden(name: &str, actual: &str) {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    std::fs::create_dir_all(&directory).expect("创建快照目录");
    let path = directory.join(format!("{name}.txt"));
    if path.exists() {
        // Windows 上 git 可能把快照转成 CRLF；生成器始终写 LF，比较前统一行尾。
        let expected = std::fs::read_to_string(&path)
            .expect("读取黄金快照")
            .replace("\r\n", "\n");
        assert_eq!(
            actual,
            expected,
            "命令快照不匹配：{}（若为预期变更请删除并重新生成复核）",
            path.display()
        );
        return;
    }
    let generated = directory.join(format!("{name}.txt.new"));
    std::fs::write(&generated, actual).expect("写入 .new 快照");
    panic!(
        "缺少黄金快照 {}，已生成 {}；请人工复核后重命名为 .txt",
        path.display(),
        generated.display()
    );
}

fn check(name: &str, preset: &PresetV6, output: &str) {
    let plan = generate_plan(preset, &input_path(), &output_path(output), Some(60.0), "");
    assert_golden(name, &render_plan(&plan));
}

#[test]
fn b1_minimal() {
    // 最简：正常单次 + x264 medium CRF23 + aac 192k。
    let mut preset = base_video();
    preset.video_encoder_preset = "medium".to_owned();
    preset.video_quality_control_mode = QualityControlMode::Crf;
    preset.video_quality_param_name = "crf".to_owned();
    preset.video_quality_value = "23".to_owned();
    preset.audio_encoder_id = "aac.native".to_owned();
    preset.audio_bitrate = "192k".to_owned();
    check("b1_minimal", &preset, "mp4");
}

#[test]
fn b2_linear_filter() {
    // 线性滤镜：scale 进入 -filter:v，映射仍为 -map 0:v:0?。
    let mut preset = base_video();
    preset.video_encoder_preset = "slow".to_owned();
    preset.video_quality_control_mode = QualityControlMode::Crf;
    preset.video_quality_param_name = "crf".to_owned();
    preset.video_quality_value = "20".to_owned();
    preset.video_resolution = "1280:720".to_owned();
    preset.video_resolution_auto_scale_algorithm = "lanczos".to_owned();
    check("b2_linear_filter", &preset, "mkv");
}

#[test]
fn b3_two_pass() {
    // 二压：TPE + 基础码率 → pass1（-an + -f null -）+ pass2。
    let mut preset = base_video();
    preset.video_encoder_preset = "slow".to_owned();
    preset.video_quality_control_mode = QualityControlMode::Tpe;
    preset.video_bitrate_base = "4000k".to_owned();
    check("b3_two_pass", &preset, "mkv");
}

#[test]
fn b4_discard_output() {
    // 丢弃输出：正常单次但输出目标写 -f null -。
    let mut preset = base_video();
    preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
    check("b4_discard_output", &preset, "mkv");
}

#[test]
fn b5_full_filtergraph() {
    // 完整图：自定义滤镜含 []; 结构 → -filter_complex + [vout] 标签映射。
    let mut preset = base_video();
    preset.video_encoder_preset = "medium".to_owned();
    preset.filter_order = vec![custom_item(
        "split=2[a][b];[a]scale=1280:-2[v1];[b]scale=640:-2[v2]",
        FilterStreamType::Video,
    )];
    check("b5_full_filtergraph", &preset, "mkv");
}

#[test]
fn b6_keep_audio() {
    // 保留其他音频：-map 0:a? + 负映射 + -c:a copy，再编码主音频。
    let mut preset = base_video();
    preset.audio_encoder_id = "aac.native".to_owned();
    preset.audio_bitrate = "192k".to_owned();
    preset.stream_keep_other_audio = true;
    check("b6_keep_audio", &preset, "mkv");
}

#[test]
fn subtitle_burn() {
    // 字幕烧录：内嵌字幕流 → subtitles=filename='...':stream_index=... + force_style。
    let mut preset = base_video();
    preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
    preset.subtitle_source = SubtitleSource::EmbeddedStream;
    preset.subtitle_embedded_stream = "2".to_owned();
    preset.subtitle_style_name = "微软雅黑".to_owned();
    preset.subtitle_style_size = 36.0;
    preset.subtitle_border_style = SubtitleBorderStyle::BackgroundBox;
    preset.subtitle_primary_color = SubtitleColor {
        is_set: true,
        a: 255,
        r: 255,
        g: 0,
        b: 0,
    };
    preset.subtitle_alignment = SubtitleAlignment::BottomCenter;
    check("subtitle_burn", &preset, "mkv");
}

#[test]
fn color_dual_track() {
    // 色彩双轨：处理方式「写入元数据并转换」→ 滤镜（libplacebo）+ 编码元数据参数都出现。
    let mut preset = base_video();
    preset.color_process_mode = "写入元数据并转换".to_owned();
    preset.color_matrix = "bt709".to_owned();
    preset.color_primaries = "bt2020".to_owned();
    preset.color_range = "有限范围".to_owned();
    check("color_dual_track", &preset, "mkv");
}

#[test]
fn metadata_chapters_attachments() {
    // 元数据/章节/附件桶。
    let mut preset = base_video();
    preset.metadata_option = MetadataOption::Keep;
    preset.metadata_items = vec![MetadataItem {
        field_name: "title".to_owned(),
        value: "演示 标题".to_owned(),
    }];
    preset.chapter_option = ChapterOption::Keep;
    preset.chapter_source = ChapterSource::TextFile;
    preset.chapter_file_path = "/videos/chapters.txt".to_owned();
    preset.attachment_option = AttachmentOption::Keep;
    preset.attachment_items = vec![AttachmentItem {
        attachment_type: AttachmentType::FontFile,
        file_path: "/videos/font.ttf".to_owned(),
    }];
    check("metadata_chapters_attachments", &preset, "mkv");
}

#[test]
fn custom_full_command() {
    // 完全自己写：短路所有桶，原样替换占位符。
    let mut preset = PresetV6::default();
    preset.custom_full_command =
        "-hide_banner -y -i \"<InputFile>\" -c copy \"<OutputFile>\"".to_owned();
    check("custom_full_command", &preset, "mkv");
}

// ---------------------------------------------------------------------------
// 分段命令 / 合并命令 / 预览计划快照
// ---------------------------------------------------------------------------

fn segment_ready_preset() -> PresetV6 {
    let mut preset = base_video();
    preset.video_encoder_preset = "medium".to_owned();
    preset.video_quality_control_mode = QualityControlMode::Crf;
    preset.video_quality_param_name = "crf".to_owned();
    preset.video_quality_value = "23".to_owned();
    preset.audio_encoder_id = "aac.native".to_owned();
    preset.audio_bitrate = "192k".to_owned();
    preset.video_segment_minutes = 1;
    preset
}

fn segment_index() -> SegmentIndex {
    SegmentIndex {
        numerator: 10,
        denominator: 1,
        total_frames: 1250,
        duration_seconds: 125.0,
        codec_header: None,
        checksums: Vec::new(),
    }
}

fn segment_spans() -> Vec<SegmentSpan> {
    layout(&segment_index(), 1).expect("10fps 1250 帧按 1 分钟应得到 3 段")
}

fn assert_stage_golden(name: &str, stage: ffmpegfreeui_rs_core::command::GeneratedStage) {
    assert_golden(
        name,
        &render_plan(&CommandPlan {
            stages: vec![stage],
        }),
    );
}

#[test]
fn segment_scan_and_validate_stages_are_ffprobe() {
    let scan = scan_probe_stage(&input_path());
    assert_eq!(scan.stage, CommandStage::ProbeDuration);
    assert_eq!(scan.program, ProcessProgram::Ffprobe);
    assert_eq!(scan.note, "检查原片帧时间戳");
    assert_eq!(
        scan.display,
        "-v error -select_streams v:0 -show_entries packet=pts_time:stream=r_frame_rate:format=start_time,duration -of default=nw=1 \"/videos/输入 测试.mp4\""
    );

    let validate = validate_segment_stage(Path::new("/outputs/输出 测试/.3fui-ABC/000000.mp4"));
    assert_eq!(validate.stage, CommandStage::ProbeDuration);
    assert_eq!(validate.program, ProcessProgram::Ffprobe);
    assert_eq!(validate.note, "核对分段帧数和时间戳");
    assert_eq!(
        validate.display,
        "-v error -select_streams v:0 -show_entries packet=pts:stream=time_base,extradata_hash -show_data_hash sha256 -of default=nw=1 \"/outputs/输出 测试/.3fui-ABC/000000.mp4\""
    );
}

#[test]
fn segment_encode_basic_snapshot() {
    let spans = segment_spans();
    let stage = segment_encode_stage(
        &segment_ready_preset(),
        &input_path(),
        Path::new("/outputs/输出 测试/.3fui-ABC/000000.mp4"),
        &spans[0],
        &segment_index(),
    )
    .expect("分段命令应生成成功");
    assert_eq!(stage.stage, CommandStage::NormalSingle);
    assert_eq!(stage.program, ProcessProgram::Ffmpeg);
    assert_eq!(stage.note, "视频分段");
    assert_stage_golden("segment_basic", stage);
}

#[test]
fn segment_encode_filters_decode_custom_later_span_snapshot() {
    let mut preset = segment_ready_preset();
    preset.video_encoder_preset = "slow".to_owned();
    preset.video_resolution = "1280:720".to_owned();
    preset.video_resolution_auto_scale_algorithm = "lanczos".to_owned();
    preset.video_flip_mirror = FlipMirror::Horizontal;
    preset.loudnorm_target_enabled = true;
    preset.loudnorm_target = "-23".to_owned();
    preset.audio_channels = "stereo".to_owned();
    preset.decode_decoder = "cuda".to_owned();
    preset.decode_cpu_threads = "4".to_owned();
    preset.decode_data_format = "cuda".to_owned();
    preset.custom_video_params = "-crf 20".to_owned();
    preset.custom_audio_params = "-ar 48000".to_owned();

    let spans = segment_spans();
    let stage = segment_encode_stage(
        &preset,
        &input_path(),
        Path::new("/outputs/输出 测试/.3fui-ABC/000001.mp4"),
        &spans[1],
        &segment_index(),
    )
    .expect("分段命令应生成成功");
    let rendered = render_plan(&CommandPlan {
        stages: vec![stage],
    });
    assert_golden("segment_filters_decode_custom", &rendered);
    // 段命令只含视频编码；音频滤镜/音频编码参数/自定义音频参数/解码参数之外的输出参数不进入。
    assert!(rendered.contains("-ss 59.950000"));
    assert!(rendered.contains("setpts=PTS-STARTPTS,scale=1280:720:flags=lanczos,hflip"));
    assert!(rendered.contains("-hwaccel cuda -threads 4 -hwaccel_output_format cuda"));
    assert!(rendered.contains("-crf 20"));
    assert!(!rendered.contains("loudnorm"));
    assert!(!rendered.contains("aformat"));
    assert!(!rendered.contains("-b:a"));
    assert!(!rendered.contains("-ar 48000"));
    assert!(rendered.contains("-frames:v 600"));
    assert!(rendered.contains("-r 10/1"));
    assert!(rendered.contains("-video_track_timescale 10"));
    assert!(rendered.contains("-an -sn -dn -map_chapters -1"));
}

#[test]
fn segment_encode_rejects_conflicting_presets() {
    let spans = segment_spans();
    let target = PathBuf::from("/outputs/输出 测试/.3fui-ABC/000000.mp4");
    let build = |preset: &PresetV6| {
        segment_encode_stage(preset, &input_path(), &target, &spans[0], &segment_index())
    };

    let mut fixed_rate = segment_ready_preset();
    fixed_rate.video_frame_rate = "30".to_owned();
    assert!(build(&fixed_rate).is_err(), "固定帧率冲突应拒绝");

    let mut custom_full = segment_ready_preset();
    custom_full.custom_full_command = "-i <输入文件> <输出文件>".to_owned();
    assert!(build(&custom_full).is_err(), "完全自己写冲突应拒绝");

    let mut bad_filter = segment_ready_preset();
    bad_filter.video_mpdecimate_max = "8".to_owned();
    assert!(build(&bad_filter).is_err(), "非白名单滤镜应拒绝");

    assert!(build(&segment_ready_preset()).is_ok());
}

#[test]
fn merge_audio_filter_custom_params_snapshot() {
    let mut preset = segment_ready_preset();
    preset.output_container = ".mp4".to_owned();
    preset.output_mp4_faststart = true;
    preset.video_resolution = "1280:720".to_owned();
    preset.loudnorm_target_enabled = true;
    preset.loudnorm_target = "-23".to_owned();
    preset.custom_audio_params = "-ar 48000".to_owned();
    preset.custom_video_params = "-crf 20".to_owned();

    let plan = generate_merge_plan(
        &preset,
        &input_path(),
        &output_path("mp4"),
        Path::new("/outputs/输出 测试/.3fui-ABC/video.ffconcat"),
        "",
    );
    assert_eq!(plan.len(), 1);
    assert_eq!(plan.stages[0].stage, CommandStage::NormalSingle);
    assert_eq!(plan.stages[0].program, ProcessProgram::Ffmpeg);
    assert_eq!(plan.stages[0].note, "");
    let rendered = render_plan(&plan);
    assert_golden("merge_audio_filter_custom", &rendered);
    assert!(rendered.contains("-c:v:0 copy"));
    assert!(rendered.contains("-map 1:v:0"));
    assert!(rendered.contains("-filter:a \"loudnorm=I=-23\""));
    assert!(rendered.contains("-c:a:0 aac"));
    assert!(rendered.contains("-ar 48000"));
    assert!(rendered.contains("-movflags +faststart"));
    // 合并阶段：视频白名单滤镜不重复；无视频编码器/视频附加参数/自定义视频参数。
    assert!(!rendered.contains("scale="));
    assert!(!rendered.contains("-c:v:0 libx264"));
    assert!(!rendered.contains("-preset:v:0"));
    assert!(!rendered.contains("-crf 20"));
    // 无分段阶段专属参数、无二压/探测、无 -xerror。
    assert!(!rendered.contains("-xerror"));
    assert!(!rendered.contains("-ss "));
    assert!(!rendered.contains("-r "));
    assert!(!rendered.contains("-frames:v"));
    assert!(!rendered.contains("-video_track_timescale"));
    assert!(!rendered.contains("-pass "));
    assert!(!rendered.contains("show_entries"));
}

#[test]
fn merge_extras_cover_index_and_concat_index_snapshot() {
    let mut preset = segment_ready_preset();
    preset.output_container = ".mp4".to_owned();
    preset.output_mp4_faststart = true;
    preset.stream_subtitle_map = vec!["0".to_owned()];
    preset.stream_subtitle_operation = SubtitleOperation::ToMovText;
    preset.metadata_option = MetadataOption::Keep;
    preset.chapter_option = ChapterOption::Keep;
    preset.chapter_source = ChapterSource::TextFile;
    preset.chapter_file_path = "/videos/chapters.txt".to_owned();
    preset.stream_auto_mux_srt = true;
    preset.stream_auto_mux_ass = true;
    preset.attachment_items = vec![AttachmentItem {
        attachment_type: AttachmentType::Mp4Cover,
        file_path: "/covers/cover.png".to_owned(),
    }];

    let plan = generate_merge_plan(
        &preset,
        Path::new("<输入文件>"),
        Path::new("<输出文件>"),
        Path::new("<分段清单>.ffconcat"),
        "",
    );
    assert_eq!(plan.len(), 1);
    let rendered = render_plan(&plan);
    assert_golden("merge_extras_cover", &rendered);
    assert!(rendered.contains("-map 5:v:0"));
    assert!(rendered.contains("-c:v:1 copy"));
    assert!(rendered.contains("-disposition:v:1 attached_pic"));
    assert!(rendered.contains("-map 2:0?"));
    assert!(rendered.contains("-map 3:0?"));
    assert!(rendered.contains("-map 4:v:0?"));
    assert!(rendered.contains("-map 0:s:0?"));
    assert!(rendered.contains("-c:s mov_text"));
    assert!(rendered.contains("-c:s:1 mov_text"));
    assert!(rendered.contains("-c:s:2 mov_text"));
    assert!(rendered.contains("-f concat -safe 0 -i \"<分段清单>.ffconcat\""));
    assert!(rendered.contains("-map_metadata 1"));
    assert!(rendered.contains("-map_chapters 1"));
    assert!(rendered.contains("-movflags +faststart"));
    assert!(plan.stages[0].display.ends_with("<输出文件>"));
}

#[test]
fn merge_preserves_other_audio_and_subtitle_mappings_from_input_zero() {
    let mut preset = segment_ready_preset();
    preset.output_container = ".mkv".to_owned();
    preset.stream_keep_other_audio = true;
    preset.stream_subtitle_map = vec!["0".to_owned()];
    preset.stream_subtitle_operation = SubtitleOperation::Copy;
    let plan = generate_merge_plan(
        &preset,
        &input_path(),
        &output_path("mkv"),
        Path::new("/outputs/输出 测试/.3fui-ABC/video.ffconcat"),
        "",
    );
    let display = &plan.stages[0].display;
    assert!(display.contains("-map 1:v:0"));
    assert!(display.contains("-map 0:a?"));
    assert!(display.contains("-c:a copy"));
    assert!(display.contains("-map 0:s:0?"));
    assert!(display.contains("-c:s copy"));
    assert!(display.contains("-c:v:0 copy"));
    assert!(display.ends_with("\"/outputs/输出 测试.mkv\""));
}

#[test]
fn merge_mkv_attachment_snapshot() {
    let mut preset = segment_ready_preset();
    preset.output_container = ".mkv".to_owned();
    preset.metadata_option = MetadataOption::Clear;
    preset.metadata_items = vec![MetadataItem {
        field_name: "title".to_owned(),
        value: "合并 测试".to_owned(),
    }];
    preset.chapter_option = ChapterOption::Keep;
    preset.attachment_option = AttachmentOption::Keep;
    preset.attachment_items = vec![AttachmentItem {
        attachment_type: AttachmentType::FontFile,
        file_path: "/videos/font.ttf".to_owned(),
    }];

    let plan = generate_merge_plan(
        &preset,
        &input_path(),
        &output_path("mkv"),
        Path::new("/outputs/输出 测试/.3fui-ABC/video.ffconcat"),
        "",
    );
    assert_eq!(plan.len(), 1);
    let rendered = render_plan(&plan);
    assert_golden("merge_mkv_attachment", &rendered);
    assert!(rendered.contains("-map 1:v:0"));
    assert!(rendered.contains("-c:v:0 copy"));
    assert!(rendered.contains("-map_metadata -1"));
    assert!(rendered.contains("-metadata \"title=合并 测试\""));
    assert!(rendered.contains("-map_chapters 0"));
    assert!(rendered.contains("-map 0:t? -c:t copy"));
    assert!(rendered.contains("-attach \"/videos/font.ttf\""));
    assert!(
        rendered.contains("-f concat -safe 0 -i \"/outputs/输出 测试/.3fui-ABC/video.ffconcat\"")
    );
    assert!(
        plan.stages[0]
            .display
            .ends_with("\"/outputs/输出 测试.mkv\"")
    );
}

#[test]
fn merge_defensive_single_stage_ignores_conflicting_sections() {
    let mut preset = segment_ready_preset();
    preset.output_container = ".mp4".to_owned();
    preset.output_file_param_usage = OutputFileParamUsage::NoAttach;
    let plan = generate_merge_plan(
        &preset,
        &input_path(),
        &output_path("mp4"),
        Path::new("/outputs/输出 测试/.3fui-ABC/video.ffconcat"),
        "",
    );
    assert!(
        plan.stages[0]
            .display
            .ends_with("\"/outputs/输出 测试.mp4\"")
    );
    assert!(!plan.stages[0].display.contains("-f null"));

    // 丢弃输出、二压、剪辑探测、完全自己写都被合并生成防御性忽略。
    preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
    preset.video_quality_control_mode = QualityControlMode::Tpe;
    preset.video_bitrate_base = "4000k".to_owned();
    preset.clip_method = EditMethod::CutBothEnds;
    preset.clip_start = "1".to_owned();
    preset.clip_end = "2".to_owned();
    preset.custom_full_command = "-i <输入文件> <输出文件>".to_owned();
    preset.custom_leading_params = "-loglevel debug".to_owned();
    let plan = generate_merge_plan(
        &preset,
        &input_path(),
        &output_path("mp4"),
        Path::new("/outputs/输出 测试/.3fui-ABC/video.ffconcat"),
        "",
    );
    assert_eq!(plan.len(), 1);
    let stage = &plan.stages[0];
    assert_eq!(stage.stage, CommandStage::NormalSingle);
    assert!(stage.display.starts_with("-hide_banner -y -i "));
    assert!(stage.display.ends_with("\"/outputs/输出 测试.mp4\""));
    assert!(!stage.display.contains("-pass"));
    assert!(!stage.display.contains("show_entries"));
    assert!(!stage.display.contains("-ss "));
    assert!(!stage.display.contains("-t "));
    assert!(!stage.display.contains("-loglevel debug"));
    assert!(!stage.display.contains("-f null"));
}

#[test]
fn preview_segment_disabled_and_conflict_fall_back_to_generate_plan() {
    let mut disabled = base_video();
    disabled.clip_method = EditMethod::CutBothEnds;
    disabled.clip_start = "10".to_owned();
    disabled.clip_end = "20".to_owned();
    let expected = generate_plan(
        &disabled,
        &input_path(),
        &output_path("mp4"),
        Some(60.0),
        "",
    );
    let actual = generate_preview_plan(
        &disabled,
        &input_path(),
        &output_path("mp4"),
        Some(60.0),
        "",
    );
    assert_eq!(actual, expected, "分段关闭时必须与非分段计划逐字一致");

    let mut conflict = segment_ready_preset();
    conflict.clip_method = EditMethod::CutBothEnds;
    conflict.clip_start = "10".to_owned();
    conflict.clip_end = "20".to_owned();
    let expected = generate_plan(
        &conflict,
        &input_path(),
        &output_path("mp4"),
        Some(60.0),
        "",
    );
    let actual = generate_preview_plan(
        &conflict,
        &input_path(),
        &output_path("mp4"),
        Some(60.0),
        "",
    );
    assert_eq!(actual, expected, "分段冲突时必须回退普通计划");
    assert!(
        actual
            .stages
            .iter()
            .all(|stage| !stage.display.contains("<分段>")),
        "回退普通计划不得出现分段占位符"
    );
}

#[test]
fn preview_segment_min_zero_three_stage_snapshot() {
    let preset = segment_ready_preset();
    let plan = generate_preview_plan(
        &preset,
        Path::new("<输入文件>"),
        Path::new("<输出文件>"),
        None,
        "",
    );
    assert_eq!(plan.len(), 3);
    assert_golden("preview_segment_min0", &render_plan(&plan));

    assert_eq!(plan.stages[0].stage, CommandStage::ProbeDuration);
    assert_eq!(plan.stages[0].program, ProcessProgram::Ffprobe);
    assert_eq!(plan.stages[0].note, "检查原片帧时间戳");

    assert_eq!(plan.stages[1].stage, CommandStage::NormalSingle);
    assert_eq!(plan.stages[1].program, ProcessProgram::Ffmpeg);
    assert_eq!(plan.stages[1].note, "视频分段");
    assert!(
        plan.stages[1]
            .display
            .contains("-vf \"setpts=PTS-STARTPTS\"")
    );
    assert!(plan.stages[1].display.contains("-ss <起点秒>"));
    assert!(plan.stages[1].display.contains("-frames:v <帧数>"));
    assert!(plan.stages[1].display.contains("-r <帧率>"));
    assert!(
        plan.stages[1]
            .display
            .contains("-video_track_timescale <时间基分母>")
    );
    assert!(plan.stages[1].display.contains("-i <输入文件>"));
    assert!(plan.stages[1].display.contains("\"<分段>.mp4\""));

    assert_eq!(plan.stages[2].stage, CommandStage::NormalSingle);
    assert_eq!(plan.stages[2].program, ProcessProgram::Ffmpeg);
    assert_eq!(plan.stages[2].note, "");
    assert!(
        plan.stages[2]
            .display
            .contains("-f concat -safe 0 -i \"<分段清单>.ffconcat\"")
    );
    assert!(plan.stages[2].display.contains("-map 1:v:0"));
    assert!(plan.stages[2].display.contains("-c:v:0 copy"));
    assert!(plan.stages[2].display.ends_with("<输出文件>"));
}

#[test]
fn preview_segment_min_positive_four_stage_snapshot() {
    let mut preset = segment_ready_preset();
    preset.video_segment_min_minutes = 10;
    let plan = generate_preview_plan(
        &preset,
        Path::new("<输入文件>"),
        Path::new("<输出文件>"),
        None,
        "",
    );
    assert_eq!(plan.len(), 4);
    assert_golden("preview_segment_min10", &render_plan(&plan));
    assert_eq!(plan.stages[0].stage, CommandStage::ProbeDuration);
    assert_eq!(plan.stages[0].program, ProcessProgram::Ffprobe);
    assert_eq!(plan.stages[0].note, "获取媒体总时长");
    assert!(
        plan.stages[0]
            .display
            .starts_with("-v error -show_entries format=duration")
    );
    assert_eq!(plan.stages[1].note, "检查原片帧时间戳");
    assert_eq!(plan.stages[2].note, "视频分段");
    assert_eq!(plan.stages[3].note, "");
}

#[test]
fn command_template_uses_segment_preview_plan() {
    let preset = segment_ready_preset();
    let text = render_command_template_with_programs(
        &preset,
        "<输入文件>",
        "<输出文件>",
        "",
        "ffmpeg",
        "ffprobe",
    );
    assert!(text.contains("ffprobe -v error -select_streams v:0"));
    assert!(text.contains("\"<分段>.mp4\""));
    assert!(text.contains("-map 1:v:0"));
    assert!(text.contains("-c:v:0 copy"));
    assert_eq!(text.matches("ffprobe ").count(), 1);

    let mut minimum = preset.clone();
    minimum.video_segment_min_minutes = 10;
    let text = render_command_template_with_programs(
        &minimum,
        "<输入文件>",
        "<输出文件>",
        "",
        "ffmpeg",
        "ffprobe",
    );
    assert!(text.contains("format=duration"));
    assert_eq!(text.matches("ffprobe ").count(), 2);

    // 分段关闭时保持原有普通计划（与旧模板一致）。
    let mut disabled = base_video();
    disabled.clip_method = EditMethod::CutBothEnds;
    disabled.clip_start = "10".to_owned();
    disabled.clip_end = "20".to_owned();
    let expected = render_command_template_with_programs(
        &disabled,
        "<输入文件>",
        "<输出文件>",
        "",
        "ffmpeg",
        "ffprobe",
    );
    assert!(!expected.contains("<分段>"));
    assert_eq!(expected.matches("ffprobe ").count(), 1);
}
