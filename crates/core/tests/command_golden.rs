//! Task 16：10 个命令生成黄金快照（display + argv）。
//!
//! 快照文件位于 `tests/golden/<name>.txt`，首次运行缺失时生成 `<name>.txt.new` 并失败，
//! 人工复核（对照 3FUI 规则/research 附录 B）后重命名为正式快照再提交。

#![allow(clippy::field_reassign_with_default)] // 快照用例里逐个设置字段更直观

use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::command::{generate_plan, CommandPlan, CommandStage};
use ffmpegfreeui_rs_core::preset::{
    AttachmentItem, AttachmentOption, AttachmentType, ChapterOption, ChapterSource,
    FilterIdentifier, FilterOrderItem, FilterStreamType, MetadataItem, MetadataOption,
    OutputFileParamUsage, PresetV6, QualityControlMode, SubtitleAlignment, SubtitleBorderStyle,
    SubtitleBurnFilter, SubtitleColor, SubtitleSource, VideoEncoderType,
};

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
    // B1 最简：正常单次 + x264 medium CRF23 + aac 192k。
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
    // B2 线性滤镜：scale 进入 -filter:v，映射仍为 -map 0:v:0?。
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
    // B3 二压：TPE + 基础码率 → pass1（-an + -f null -）+ pass2。
    let mut preset = base_video();
    preset.video_encoder_preset = "slow".to_owned();
    preset.video_quality_control_mode = QualityControlMode::Tpe;
    preset.video_bitrate_base = "4000k".to_owned();
    check("b3_two_pass", &preset, "mkv");
}

#[test]
fn b4_discard_output() {
    // B4 丢弃输出：正常单次但输出目标写 -f null -。
    let mut preset = base_video();
    preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
    check("b4_discard_output", &preset, "mkv");
}

#[test]
fn b5_full_filtergraph() {
    // B5 完整图：自定义滤镜含 []; 结构 → -filter_complex + [vout] 标签映射。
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
    // B6 保留其他音频：-map 0:a? + 负映射 + -c:a copy，再编码主音频。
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
