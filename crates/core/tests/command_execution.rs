//! 命令生成真实 ffmpeg 执行集成测试。
//!
//! 用 lavfi 现场生成 2 秒短视频，把 [`generate_plan`] 生成的 argv 交给真实 ffmpeg/ffprobe 执行，
//! 断言退出码、输出存在性与 ffprobe 可见的关键参数（时长/分辨率/流数/章节/附件）。
//!
//! 环境变量：
//! - `FFMPEGFREEUI_RS_TEST_FFMPEG=1`：强制要求本机 ffmpeg 可用（缺失则测试失败）；
//! - 未设置且找不到 ffmpeg / 所需编码器缺失：测试打印原因并跳过（返回成功）。

#![allow(clippy::field_reassign_with_default)] // 测试预设构造时逐个设置字段更直观

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::command::{CommandPlan, GeneratedStage, ProcessProgram, generate_plan};
use ffmpegfreeui_rs_core::preset::{
    AttachmentItem, AttachmentOption, AttachmentType, ChapterOption, ChapterSource, CommandStage,
    EditMethod, FilterIdentifier, FilterOrderItem, FilterStreamType, MetadataItem, MetadataOption,
    OutputFileParamUsage, PresetV6, QualityControlMode, SubtitleBurnFilter, SubtitleFormat,
    SubtitleSource, VideoEncoderType,
};

const FORCE_ENV: &str = "FFMPEGFREEUI_RS_TEST_FFMPEG";
const VIDEO_ENCODER: &str = "libsvtav1";
const AUDIO_ENCODER_ID: &str = "aac.native";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间早于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-exec-{tag}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn forced() -> bool {
    std::env::var(FORCE_ENV)
        .map(|value| value == "1")
        .unwrap_or(false)
}

fn find_in_path(tool: &str) -> Option<PathBuf> {
    if let Some(explicit) =
        std::env::var_os(format!("FFMPEGFREEUI_RS_{}_PATH", tool.to_uppercase()))
    {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path_var) {
        let candidate = directory.join(tool);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn tool(name: &str) -> Option<PathBuf> {
    static CACHE: OnceLock<std::sync::Mutex<std::collections::HashMap<String, Option<PathBuf>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = cache.lock().expect("工具路径缓存锁");
    guard
        .entry(name.to_owned())
        .or_insert_with(|| find_in_path(name))
        .clone()
}

fn ffmpeg() -> Option<PathBuf> {
    match tool("ffmpeg") {
        Some(path) => Some(path),
        None => {
            let message = format!("跳过：未找到 ffmpeg（设置 {FORCE_ENV}=1 可强制要求）");
            if forced() {
                panic!("{message}");
            }
            eprintln!("[command_execution] {message}");
            None
        }
    }
}

fn ffprobe() -> Option<PathBuf> {
    match tool("ffprobe") {
        Some(path) => Some(path),
        None => {
            let message = "跳过：未找到 ffprobe（设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 可强制要求）";
            if forced() {
                panic!("{message}");
            }
            eprintln!("[command_execution] {message}");
            None
        }
    }
}

fn encoder_available(ffmpeg: &Path, encoder: &str) -> bool {
    static CACHE: OnceLock<std::sync::Mutex<std::collections::HashMap<String, bool>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = cache.lock().expect("编码器缓存锁");
    if let Some(available) = guard.get(encoder) {
        return *available;
    }
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
        .expect("执行 ffmpeg -encoders");
    let listing = String::from_utf8_lossy(&output.stdout);
    let available = listing
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(encoder));
    guard.insert(encoder.to_owned(), available);
    if !available {
        let message = format!("跳过：本机 ffmpeg 缺少编码器 {encoder}");
        if forced() {
            panic!("{message}");
        }
        eprintln!("[command_execution] {message}");
    }
    available
}

fn filter_available(ffmpeg: &Path, filter: &str) -> bool {
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .output()
        .expect("执行 ffmpeg -filters");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(filter))
}

fn require_video_tools() -> Option<(PathBuf, PathBuf)> {
    let ffmpeg = ffmpeg()?;
    let ffprobe = ffprobe()?;
    if !encoder_available(&ffmpeg, VIDEO_ENCODER) || !encoder_available(&ffmpeg, "aac") {
        return None;
    }
    Some((ffmpeg, ffprobe))
}

/// 生成 2 秒 testsrc2 + sine 输入文件。
fn prepare_input(ffmpeg: &Path, dir: &Path, name: &str, audio_streams: usize) -> PathBuf {
    let path = dir.join(name);
    let mut command = Command::new(ffmpeg);
    command.args([
        "-hide_banner",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=25:duration=2",
    ]);
    for index in 1..=audio_streams {
        command
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg(format!("sine=frequency={}:duration=2", 440 + index * 220));
    }
    command.args(["-c:v", VIDEO_ENCODER, "-preset", "10", "-crf", "50"]);
    command.args(["-map", "0:v:0"]);
    for index in 0..audio_streams {
        command.arg("-map").arg(format!("{}:a:0", index + 1));
    }
    command.args(["-c:a", "aac", "-b:a", "96k", "-shortest"]);
    command.arg(&path);
    let output = command.output().expect("生成测试输入");
    assert!(
        output.status.success(),
        "生成测试输入失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

fn base_preset() -> PresetV6 {
    let mut preset = PresetV6::default();
    preset.video_encoder_type = VideoEncoderType::Video;
    preset.video_encoder_category = "AV1".to_owned();
    preset.video_encoder_codec = VIDEO_ENCODER.to_owned();
    preset.video_encoder_preset = "10".to_owned();
    preset.video_quality_control_mode = QualityControlMode::Crf;
    preset.video_quality_param_name = "crf".to_owned();
    preset.video_quality_value = "50".to_owned();
    preset.audio_encoder_id = AUDIO_ENCODER_ID.to_owned();
    preset.audio_bitrate = "96k".to_owned();
    preset.output_container = ".mkv".to_owned();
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

fn run_stage(program: ProcessProgram, stage: &GeneratedStage) -> std::process::Output {
    let executable = match program {
        ProcessProgram::Ffmpeg => tool("ffmpeg").expect("ffmpeg"),
        ProcessProgram::Ffprobe => tool("ffprobe").expect("ffprobe"),
    };
    Command::new(executable)
        .args(&stage.argv)
        .output()
        .unwrap_or_else(|error| panic!("执行命令失败：{error}；display={}", stage.display))
}

fn run_plan(plan: &CommandPlan) {
    for (index, stage) in plan.stages.iter().enumerate() {
        let output = run_stage(stage.program, stage);
        assert!(
            output.status.success(),
            "阶段 {index} 执行失败（exit={:?}）\n命令：{}\nstderr：\n{}",
            output.status.code(),
            stage.display,
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn probe_json(ffprobe: &Path, file: &Path) -> serde_json::Value {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-show_chapters",
            "-of",
            "json",
        ])
        .arg(file)
        .output()
        .expect("执行 ffprobe");
    assert!(
        output.status.success(),
        "ffprobe 失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("解析 ffprobe JSON")
}

fn stream_count(probe: &serde_json::Value, kind: &str) -> usize {
    probe
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .map(|streams| {
            streams
                .iter()
                .filter(|stream| {
                    stream.get("codec_type").and_then(serde_json::Value::as_str) == Some(kind)
                })
                .count()
        })
        .unwrap_or(0)
}

fn duration_of(probe: &serde_json::Value) -> f64 {
    probe
        .get("format")
        .and_then(|format| format.get("duration"))
        .and_then(serde_json::Value::as_str)
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0)
}

fn video_frame_count(ffprobe: &Path, file: &Path) -> u64 {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "default=nokey=1:noprint_wrappers=1",
        ])
        .arg(file)
        .output()
        .expect("执行 ffprobe 数帧");
    assert!(
        output.status.success(),
        "ffprobe 数帧失败：{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .expect("解析帧数")
}

fn first_stream(probe: &serde_json::Value, kind: &str) -> serde_json::Value {
    probe
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .and_then(|streams| {
            streams.iter().find(|stream| {
                stream.get("codec_type").and_then(serde_json::Value::as_str) == Some(kind)
            })
        })
        .cloned()
        .unwrap_or(serde_json::Value::Null)
}

#[test]
fn exec_minimal_transcode_mkv_and_mp4() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    for container in ["mkv", "mp4"] {
        let dir = TempDir::new(&format!("minimal-{container}"));
        let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
        let output = dir.path().join(format!("output.{container}"));
        let mut preset = base_preset();
        if container == "mp4" {
            preset.output_container = ".mp4".to_owned();
        }
        let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
        assert_eq!(plan.len(), 1);
        run_plan(&plan);
        assert!(output.is_file(), "输出不存在：{}", output.display());
        let probe = probe_json(&ffprobe, &output);
        assert_eq!(stream_count(&probe, "video"), 1);
        assert_eq!(stream_count(&probe, "audio"), 1);
        assert!(
            (duration_of(&probe) - 2.0).abs() < 0.3,
            "时长异常：{}",
            duration_of(&probe)
        );
        let video = first_stream(&probe, "video");
        assert_eq!(video["width"], serde_json::json!(320));
        assert_eq!(video["height"], serde_json::json!(240));
    }
}

#[test]
fn exec_trim_filter_mode() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("trim");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let output = dir.path().join("trimmed.mkv");
    let mut preset = base_preset();
    preset.clip_method = EditMethod::TrimFilter;
    preset.clip_start = "00:00:00.5".to_owned();
    preset.clip_end = "00:00:01.5".to_owned();
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    let duration = duration_of(&probe);
    assert!(
        (duration - 1.0).abs() < 0.25,
        "trim 后时长应约 1 秒，实际 {duration}"
    );
}

#[test]
fn exec_cut_both_ends_uses_input_seek() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("cut");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let output = dir.path().join("cut.mkv");
    let mut preset = base_preset();
    preset.clip_method = EditMethod::CutBothEnds;
    preset.clip_start = "00:00:00.5".to_owned();
    preset.clip_end = "00:00:01.5".to_owned();
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    assert_eq!(plan.len(), 1);
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    let duration = duration_of(&probe);
    assert!(
        (duration - 1.0).abs() < 0.25,
        "掐头去尾后时长应约 1 秒，实际 {duration}"
    );
}

#[test]
fn exec_clip_bare_seconds_and_mm_ss() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("clip-time-semantics");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    for (method, tag, start, end) in [
        (EditMethod::CutBothEnds, "cut-bare", "0.5", "1.5"),
        (EditMethod::CutBothEnds, "cut-clock", "0:01", "0:02"),
        (EditMethod::TrimFilter, "trim-bare", "0.5", "1.5"),
        (EditMethod::TrimFilter, "trim-clock", "0:01", "0:02"),
    ] {
        let output = dir.path().join(format!("{tag}.mkv"));
        let mut preset = base_preset();
        preset.clip_method = method;
        preset.clip_start = start.to_owned();
        preset.clip_end = end.to_owned();
        let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
        run_plan(&plan);
        let probe = probe_json(&ffprobe, &output);
        let duration = duration_of(&probe);
        assert!(
            (duration - 1.0).abs() < 0.25,
            "{tag}: 新时间语义裁剪后时长应约 1 秒，实际 {duration}"
        );
    }
}

#[test]
fn exec_clip_end_clamped_to_duration() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("clip-clamp");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let output = dir.path().join("clamped.mkv");
    let mut preset = base_preset();
    preset.clip_method = EditMethod::CutBothEnds;
    preset.clip_start = "0.5".to_owned();
    preset.clip_end = "5".to_owned();
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    assert_eq!(plan.len(), 1);
    assert!(
        plan.stages[0].display.contains("-t 1.5"),
        "出点应按媒体总时长封顶：{}",
        plan.stages[0].display
    );
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    let duration = duration_of(&probe);
    assert!(
        (duration - 1.5).abs() < 0.25,
        "封顶后时长应约 1.5 秒，实际 {duration}"
    );
}

#[test]
fn exec_remove_middle_keeps_frame_at_end() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("remove-middle");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let input_frames = video_frame_count(&ffprobe, &input);
    assert_eq!(input_frames, 50, "testsrc2 2 秒 25fps 输入应有 50 帧");
    let output = dir.path().join("removed.mkv");
    let mut preset = base_preset();
    preset.clip_method = EditMethod::RemoveMiddle;
    preset.clip_start = "0.48".to_owned();
    preset.clip_end = "0.52".to_owned();
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    let output_frames = video_frame_count(&ffprobe, &output);
    assert_eq!(
        output_frames,
        input_frames - 1,
        "剔除中间左闭右开应仅剔除 1 帧（旧 not(between) 会剔除 2 帧）"
    );
}

#[test]
fn exec_precise_seek_uses_seconds_for_decode_back() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("precise-seek");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let output = dir.path().join("precise.mkv");
    let mut preset = base_preset();
    preset.clip_method = EditMethod::PreciseSeek;
    preset.clip_start = "0:01".to_owned();
    preset.clip_decode_seconds = "0.5".to_owned();
    preset.clip_end = "0:02".to_owned();
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    assert_eq!(plan.len(), 1);
    assert!(
        plan.stages[0].display.contains("-ss 0.5 -to 1.5"),
        "空降精剪输出前参数错误：{}",
        plan.stages[0].display
    );
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    let duration = duration_of(&probe);
    assert!(
        (duration - 1.0).abs() < 0.25,
        "空降精剪后时长应约 1 秒，实际 {duration}"
    );
}

#[test]
fn exec_scale_and_subtitle_burn() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    if !filter_available(&ffmpeg, "subtitles") {
        eprintln!("[command_execution] 跳过：ffmpeg 缺少 subtitles/libass 滤镜");
        return;
    }
    let dir = TempDir::new("scale-subtitle");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let subtitle = dir.path().join("字幕 test.srt");
    std::fs::write(
        &subtitle,
        "1\n00:00:00,000 --> 00:00:01,000\n第一行字幕\n\n2\n00:00:01,000 --> 00:00:02,000\nsecond line\n",
    )
    .expect("写测试字幕");
    let output = dir.path().join("scaled.mkv");
    let mut preset = base_preset();
    preset.video_resolution = "160:120".to_owned();
    preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
    preset.subtitle_source = SubtitleSource::ExternalFile;
    preset.subtitle_external_folder = dir.path().to_string_lossy().into_owned();
    preset.subtitle_external_file_name = "字幕 test".to_owned();
    preset.subtitle_format_priority = vec![SubtitleFormat::Srt];
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    let video = first_stream(&probe, "video");
    assert_eq!(video["width"], serde_json::json!(160), "缩放未生效");
    assert_eq!(video["height"], serde_json::json!(120), "缩放未生效");
}

#[test]
fn exec_two_pass_tpe() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("two-pass");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let output = dir.path().join("twopass.mkv");
    let mut preset = base_preset();
    preset.video_quality_control_mode = QualityControlMode::Tpe;
    preset.video_quality_param_name.clear();
    preset.video_quality_value.clear();
    preset.video_bitrate_base = "300k".to_owned();
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    assert_eq!(plan.len(), 2, "TPE + 基础码率应生成两阶段");
    assert_eq!(plan.stages[0].stage, CommandStage::TwoPassFirst);
    assert_eq!(plan.stages[1].stage, CommandStage::TwoPassSecond);
    run_plan(&plan);
    assert!(output.is_file());
    let probe = probe_json(&ffprobe, &output);
    assert!(duration_of(&probe) > 1.5);
}

#[test]
fn exec_keep_other_audio_streams() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("keep-audio");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 2);
    let output = dir.path().join("keep.mkv");
    let mut preset = base_preset();
    preset.stream_keep_other_audio = true;
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    assert_eq!(stream_count(&probe, "video"), 1);
    assert_eq!(
        stream_count(&probe, "audio"),
        2,
        "保留其他音频流应输出 2 条音频"
    );
}

#[test]
fn exec_multi_output_filter_graph() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("multi-output");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let output = dir.path().join("multi.mkv");
    let mut preset = base_preset();
    preset.filter_order = vec![custom_item(
        "split=2[a][b];[a]scale=160:120[v1];[b]scale=80:60[v2]",
        FilterStreamType::Video,
    )];
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    assert_eq!(stream_count(&probe, "video"), 2, "完整图应输出 2 条视频流");
}

#[test]
fn exec_metadata_chapters_attachments() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("metadata");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let chapters = dir.path().join("chapters.txt");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1000\ntitle=第一章\n",
    )
    .expect("写章节文件");
    let attachment = dir.path().join("note.txt");
    std::fs::write(&attachment, "ffmpegfreeui-rs attachment test\n").expect("写附件文件");
    let output = dir.path().join("with-extras.mkv");
    let mut preset = base_preset();
    preset.metadata_option = MetadataOption::Keep;
    preset.metadata_items = vec![MetadataItem {
        field_name: "title".to_owned(),
        value: "执行测试 标题".to_owned(),
    }];
    preset.chapter_option = ChapterOption::Keep;
    preset.chapter_source = ChapterSource::TextFile;
    preset.chapter_file_path = chapters.to_string_lossy().into_owned();
    preset.attachment_option = AttachmentOption::Keep;
    preset.attachment_items = vec![AttachmentItem {
        attachment_type: AttachmentType::TextFile,
        file_path: attachment.to_string_lossy().into_owned(),
    }];
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    let probe = probe_json(&ffprobe, &output);
    let chapter_count = probe
        .get("chapters")
        .and_then(serde_json::Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    assert!(chapter_count >= 1, "章节未写入：{probe}");
    let title = probe
        .get("format")
        .and_then(|format| format.get("tags"))
        .and_then(|tags| tags.get("title"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    assert_eq!(title, "执行测试 标题");
    assert!(
        stream_count(&probe, "attachment") >= 1,
        "附件未写入：{probe}"
    );
}

#[test]
fn exec_discard_output_uses_null_sink() {
    let Some((ffmpeg, _ffprobe)) = require_video_tools() else {
        return;
    };
    let dir = TempDir::new("discard");
    let input = prepare_input(&ffmpeg, dir.path(), "input.mkv", 1);
    let output = dir.path().join("should-not-exist.mkv");
    let mut preset = base_preset();
    preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    assert!(!output.exists(), "丢弃输出模式下不应生成输出文件");
}

#[test]
fn exec_special_paths_with_spaces_and_chinese() {
    let Some((ffmpeg, ffprobe)) = require_video_tools() else {
        return;
    };
    let root = TempDir::new("paths");
    let directory = root.path().join("测试 目录");
    std::fs::create_dir_all(&directory).expect("创建中文目录");
    let input = prepare_input(&ffmpeg, &directory, "输入 视频.mkv", 1);
    let output = directory.join("输出 视频.mkv");
    let preset = base_preset();
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    run_plan(&plan);
    assert!(output.is_file(), "含空格/中文路径输出不存在");
    let probe = probe_json(&ffprobe, &output);
    assert_eq!(stream_count(&probe, "video"), 1);
}

#[test]
fn exec_two_pass_tpe_with_rate_range_keeps_3fui_rate_params() {
    //  回归：3FUI 在二压两遍都写 minrate/maxrate/bufsize（码率参数独立于质量控制方式）。
    // 旧实现的自创 会在二压阶段静默丢弃它们，这里锁定 3FUI 行为。
    // 注意：部分编码器（如 libsvtav1）可能在运行时拒绝 `-maxrate` + `-b:v`，这属于
    // 用户配置/编码器限制，3FUI 不会静默改命令（必要时由 UI 警告）。
    let mut preset = base_preset();
    preset.video_quality_control_mode = QualityControlMode::Tpe;
    preset.video_quality_param_name.clear();
    preset.video_quality_value.clear();
    preset.video_bitrate_base = "300k".to_owned();
    preset.video_bitrate_min = "200k".to_owned();
    preset.video_bitrate_max = "500k".to_owned();
    preset.video_bitrate_buffer = "1000k".to_owned();
    let dir = TempDir::new("two-pass-range");
    let input = dir.path().join("input.mkv");
    let output = dir.path().join("twopass-range.mkv");
    let plan = generate_plan(&preset, &input, &output, Some(2.0), "");
    assert_eq!(plan.len(), 2);
    for stage in &plan.stages {
        assert!(
            stage.display.contains("-minrate:v:0 200k"),
            "二压阶段应写 -minrate：{}",
            stage.display
        );
        assert!(
            stage.display.contains("-maxrate:v:0 500k"),
            "二压阶段应写 -maxrate：{}",
            stage.display
        );
        assert!(
            stage.display.contains("-bufsize:v:0 1000k"),
            "二压阶段应写 -bufsize：{}",
            stage.display
        );
        assert!(stage.display.contains("-b:v:0 300k"));
    }
}
