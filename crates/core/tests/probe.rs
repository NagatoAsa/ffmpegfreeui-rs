//! Task 17：ffprobe 模型与解析的跨模块测试（fixtures 来自真实 ffprobe 输出）。
//!
//! fixture 文件均由本机 `ffprobe 8.1.3` 对真实媒体运行后精简/原样静态提交：
//! - `probe_media_info.json`：`-show_format -show_streams -show_chapters -of json`（AV1+AAC 的 mkv）
//! - `probe_chapters_tags.json`：章节/字幕/附件/中文字段（mpeg4+aac+srt+txt 附件的 mkv）
//! - `probe_packets_compact.txt`：`-show_packets ... -of compact=p=0:nk=0` 真实输出（含 side_data 行、N/A 时长）
//! - `probe_duration_stdout.txt`：`-show_entries format=duration -of default=noprint_wrappers=1:nokey=1`

use std::io::Cursor;
use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::probe::commands::{
    duration_args, media_info_args, packets_args, streams_for_extract_args,
};
use ffmpegfreeui_rs_core::probe::{
    parse_duration_seconds_stdout, parse_ffmpeg_duration_line, parse_media_info_json,
    parse_packet_compact_line, parse_packets_compact, parse_rate,
};

fn fixture_text(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("读取 fixture 失败 {}: {e}", path.display()))
}

#[test]
fn parse_media_info_basic() {
    let media = parse_media_info_json(&fixture_text("probe_media_info.json"))
        .expect("应能解析真实 ffprobe JSON");

    assert_eq!(media.streams.len(), 2);
    assert!(media.chapters.is_empty());

    // format 的数值字段在 ffprobe JSON 里是字符串，必须兼容。
    assert_eq!(media.format.format_name, "matroska,webm");
    assert_eq!(media.format.format_long_name, "Matroska / WebM");
    assert_eq!(media.format.duration, Some(3.023));
    assert_eq!(media.format.size, Some(87_102));
    assert_eq!(media.format.bit_rate, Some(230_504));
    assert_eq!(media.format.start_time, Some(0.0));
    assert!(media.format.tags.contains_key("ENCODER"));
    assert!(media.format.filename.ends_with("sample.mkv"));

    // 视频流。
    let video = media.primary_video().expect("应有主视频流");
    assert_eq!(video.index, 0);
    assert_eq!(video.codec_type, "video");
    assert_eq!(video.codec_name.as_deref(), Some("av1"));
    assert_eq!(
        video.codec_long_name.as_deref(),
        Some("Alliance for Open Media AV1")
    );
    assert_eq!(video.width, Some(320));
    assert_eq!(video.height, Some(240));
    assert!((video.fps.expect("应有帧率") - 25.0).abs() < 1e-9);
    assert_eq!(video.r_frame_rate.as_deref(), Some("25/1"));
    assert!(!video.disposition_default);
    assert!(video.tags.contains_key("DURATION"));

    // 音频流：sample_rate 是字符串；帧率 0/0 应映射为 None。
    let audio = media.primary_audio().expect("应有主音频流");
    assert_eq!(audio.index, 1);
    assert_eq!(audio.codec_type, "audio");
    assert_eq!(audio.codec_name.as_deref(), Some("aac"));
    assert_eq!(audio.sample_rate, Some(44_100));
    assert_eq!(audio.channels, Some(1));
    assert_eq!(audio.channel_layout.as_deref(), Some("mono"));
    assert_eq!(audio.fps, None);

    assert_eq!(media.video_streams().count(), 1);
    assert_eq!(media.audio_streams().count(), 1);
    assert_eq!(media.subtitle_streams().count(), 0);
    assert_eq!(media.attachment_streams().count(), 0);
    assert_eq!(media.duration_seconds(), Some(3.023));
}

#[test]
fn parse_chapters_and_tags() {
    let media = parse_media_info_json(&fixture_text("probe_chapters_tags.json"))
        .expect("应能解析带章节/附件的 JSON");

    // format 全局中文标签。
    assert_eq!(
        media.format.tags.get("title").map(String::as_str),
        Some("示例章节媒体")
    );
    assert_eq!(
        media.format.tags.get("ARTIST").map(String::as_str),
        Some("ffmpegfreeui-rs 测试")
    );

    // 章节。
    assert_eq!(media.chapters.len(), 2);
    let first = &media.chapters[0];
    assert_eq!(first.id, Some(1));
    assert_eq!(first.title(), Some("第一章 开场"));
    assert_eq!(first.start_time, Some(0.0));
    assert_eq!(first.end_time, Some(1.0));
    let second = &media.chapters[1];
    assert_eq!(second.id, Some(2));
    assert_eq!(second.title(), Some("第二章 结束"));
    assert_eq!(second.start_time, Some(1.0));
    assert_eq!(second.end_time, Some(3.0));
    assert_eq!(second.time_base.as_deref(), Some("1/1000000000"));

    // 四种流类型齐全。
    assert_eq!(media.video_streams().count(), 1);
    assert_eq!(media.audio_streams().count(), 1);
    assert_eq!(media.subtitle_streams().count(), 1);
    assert_eq!(media.attachment_streams().count(), 1);

    // 附件流：codec_name 缺失，filename/mimetype 来自 tags。
    let attachment = media.attachment_streams().next().unwrap();
    assert_eq!(attachment.index, 3);
    assert_eq!(attachment.codec_name, None);
    assert_eq!(attachment.attachment_filename.as_deref(), Some("notes.txt"));
    assert_eq!(
        attachment.attachment_mimetype.as_deref(),
        Some("text/plain")
    );
    assert_eq!(attachment.duration, Some(3.023));
}

#[test]
fn parse_media_info_tolerates_bom_and_missing_sections() {
    let json = "\u{feff}{\"format\":{\"format_name\":\"matroska,webm\"}}";
    let media = parse_media_info_json(json).expect("缺 streams/chapters 时应使用默认空集合");
    assert_eq!(media.format.format_name, "matroska,webm");
    assert!(media.streams.is_empty());
    assert!(media.chapters.is_empty());
    assert_eq!(media.duration_seconds(), None);

    let err = parse_media_info_json("这不是 JSON").unwrap_err();
    assert!(
        err.to_string().contains("JSON"),
        "错误消息应为中文可读: {err}"
    );
}

#[test]
fn parse_duration_stdout_formats() {
    // 3FUI `提取FFprobe时长`：逐行 Trim 后 TryParse 为 Double 且 > 0，转字符串 "0.###"。
    let fixture = fixture_text("probe_duration_stdout.txt");
    let secs = parse_duration_seconds_stdout(&fixture).expect("真实 fixture 应能解析");
    assert!((secs - 3.023).abs() < 1e-9);
    assert_eq!(format!("{secs:.3}"), "3.023");

    assert_eq!(parse_duration_seconds_stdout("3.023000\n"), Some(3.023));
    assert_eq!(parse_duration_seconds_stdout(" 12.5 \r\n"), Some(12.5));
    assert_eq!(parse_duration_seconds_stdout("60"), Some(60.0));
    // 多行时取第一个有效正数（ffprobe 正常只输出一行）。
    assert_eq!(parse_duration_seconds_stdout("\nN/A\n42.5\n"), Some(42.5));

    // 3FUI 语义：<= 0、非有限值、无法解析 → None。
    assert_eq!(parse_duration_seconds_stdout("0\n"), None);
    assert_eq!(parse_duration_seconds_stdout("0.000000\n"), None);
    assert_eq!(parse_duration_seconds_stdout("-1.5\n"), None);
    assert_eq!(parse_duration_seconds_stdout("N/A\n"), None);
    assert_eq!(parse_duration_seconds_stdout("inf\n"), None);
    assert_eq!(parse_duration_seconds_stdout("NaN\n"), None);
    assert_eq!(parse_duration_seconds_stdout(""), None);
}

#[test]
fn parse_ffmpeg_duration_line_formats() {
    assert_eq!(
        parse_ffmpeg_duration_line("  Duration: 00:00:03.02, start: 0.000000, bitrate: 230 kb/s"),
        Some(3.02)
    );
    assert_eq!(
        parse_ffmpeg_duration_line("Duration: 01:02:03.456, start: 0.0, bitrate: 1 kb/s"),
        Some(3723.456)
    );
    assert_eq!(
        parse_ffmpeg_duration_line("Duration: 00:00:10.00"),
        Some(10.0)
    );
    assert_eq!(
        parse_ffmpeg_duration_line("  Duration: N/A, bitrate: N/A"),
        None
    );
    assert_eq!(
        parse_ffmpeg_duration_line("frame= 10 time=00:00:01.00 bitrate= 1.0kbits/s"),
        None
    );
    assert_eq!(parse_ffmpeg_duration_line(""), None);
}

#[test]
fn packets_compact_streams_rows() {
    let text = fixture_text("probe_packets_compact.txt");
    let rows: Vec<_> = parse_packets_compact(Cursor::new(text)).collect();
    assert_eq!(
        rows.len(),
        24,
        "fixture 共 24 行（含带 side_data 的音频首包）"
    );

    // 首个音频包：pts/dts 为负、duration_time=N/A、带 K 关键帧与 side_data 尾巴。
    let first = &rows[0];
    assert_eq!(first.stream_index, 1);
    assert_eq!(first.pts_time, Some(-0.023));
    assert_eq!(first.dts_time, Some(-0.023));
    assert_eq!(first.duration_time, None);
    assert_eq!(first.size, 258);
    assert_eq!(first.flags, "K__");
    assert!(first.is_keyframe());
    assert_eq!(first.timestamp(), Some(-0.023));

    // 首个视频包。
    let video = &rows[1];
    assert_eq!(video.stream_index, 0);
    assert_eq!(video.pts_time, Some(0.0));
    assert_eq!(video.duration_time, Some(0.04));
    assert_eq!(video.size, 4004);
    assert!(video.is_keyframe());

    // 非关键帧。
    let non_key = &rows[4];
    assert_eq!(non_key.stream_index, 0);
    assert_eq!(non_key.flags, "___");
    assert!(!non_key.is_keyframe());
    assert_eq!(non_key.size, 8016);

    // 聚合口径自检：fixture 共 24 包 = 视频 9 + 音频 15。
    assert_eq!(rows.iter().filter(|p| p.stream_index == 0).count(), 9);
    assert_eq!(rows.iter().filter(|p| p.stream_index == 1).count(), 15);
}

#[test]
fn packet_line_pts_falls_back_to_dts_and_rejects_invalid() {
    // pts 缺失/非法时回退 dts。
    let packet =
        parse_packet_compact_line("stream_index=0|dts_time=1.500000|size=10|flags=K_").unwrap();
    assert_eq!(packet.stream_index, 0);
    assert_eq!(packet.pts_time, None);
    assert_eq!(packet.dts_time, Some(1.5));
    assert_eq!(packet.timestamp(), Some(1.5));
    assert_eq!(packet.duration_time, None);
    assert!(packet.is_keyframe());

    // pts 非法（N/A）同样回退 dts。
    let packet =
        parse_packet_compact_line("stream_index=1|pts_time=N/A|dts_time=2|size=3").unwrap();
    assert_eq!(packet.pts_time, None);
    assert_eq!(packet.timestamp(), Some(2.0));

    // 无 stream_index 或 size → 丢弃。
    assert!(parse_packet_compact_line("pts_time=1.0|size=10").is_none());
    assert!(parse_packet_compact_line("stream_index=0|pts_time=1.0").is_none());
    assert!(parse_packet_compact_line("stream_index=x|pts_time=1.0|size=10").is_none());
    assert!(parse_packet_compact_line("").is_none());
    assert!(parse_packet_compact_line("Duration: 00:00:03.02").is_none());

    // 无时间戳仍可解析（工具侧自行决定是否跳过），时间戳接口返回 None。
    let no_ts = parse_packet_compact_line("stream_index=2|size=99|flags=__").unwrap();
    assert_eq!(no_ts.timestamp(), None);
    assert_eq!(no_ts.size, 99);
}

#[test]
fn parse_rate_formats() {
    assert_eq!(parse_rate("25/1"), Some(25.0));
    let ntsc = parse_rate("30000/1001").unwrap();
    assert!((ntsc - 29.970_029_970_029_97).abs() < 1e-9);
    assert_eq!(parse_rate("0/0"), None);
    assert_eq!(parse_rate("0/1"), None);
    assert_eq!(parse_rate("1/0"), None);
    assert_eq!(parse_rate("24"), Some(24.0));
    assert_eq!(parse_rate("23.976"), Some(23.976));
    assert_eq!(parse_rate("N/A"), None);
    assert_eq!(parse_rate(""), None);
}

#[test]
fn probe_commands_match_3fui_args() {
    assert_eq!(
        media_info_args("/媒体/输入 测试.mkv"),
        vec![
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-show_chapters",
            "-of",
            "json",
            "/媒体/输入 测试.mkv",
        ]
    );
    assert_eq!(
        packets_args("a.mkv"),
        vec![
            "-v",
            "error",
            "-show_packets",
            "-show_entries",
            "packet=stream_index,pts_time,dts_time,duration_time,size,flags",
            "-of",
            "compact=p=0:nk=0",
            "a.mkv",
        ]
    );
    let extract = streams_for_extract_args("b.mkv");
    assert_eq!(extract.first().map(String::as_str), Some("-v"));
    assert_eq!(
        extract[3],
        "format=duration:stream=index,codec_type,codec_name,codec_long_name,width,height,r_frame_rate,avg_frame_rate,bit_rate,sample_rate,channels,channel_layout:stream_tags=language,title,filename,mimetype"
    );
    assert_eq!(extract.last().map(String::as_str), Some("b.mkv"));
    assert_eq!(
        duration_args("c.mkv"),
        vec![
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "c.mkv",
        ]
    );
    // Path 版本同样可用。
    assert_eq!(media_info_args(Path::new("d.mkv")).last().unwrap(), "d.mkv");
}

// ---------------------------------------------------------------------------
// 真实环境测试：找不到 ffprobe / 测试媒体时跳过（不失败），报告中说明。
// ---------------------------------------------------------------------------

fn find_in_path(program: &str) -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var("FFMPEGFREEUI_RS_FFPROBE") {
        if !override_path.trim().is_empty() {
            let p = PathBuf::from(override_path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn locate_test_media() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("FFMPEGFREEUI_RS_TEST_MEDIA") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    // crates/core → 项目根 → test-media/sample.mkv
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-media/sample.mkv");
    if candidate.is_file() {
        return Some(candidate);
    }
    None
}

#[test]
fn real_ffprobe_roundtrip_if_available() {
    let Some(ffprobe) = find_in_path("ffprobe") else {
        eprintln!("[跳过] 未找到 ffprobe，跳过真实探测测试");
        return;
    };
    let Some(media_path) = locate_test_media() else {
        eprintln!("[跳过] 未找到 test-media/sample.mkv，跳过真实探测测试");
        return;
    };

    let output = std::process::Command::new(&ffprobe)
        .args(media_info_args(&media_path))
        .output()
        .expect("运行 ffprobe 失败");
    assert!(
        output.status.success(),
        "ffprobe 退出码非 0: {:?}",
        output.status
    );
    let media = parse_media_info_json(&String::from_utf8_lossy(&output.stdout))
        .expect("解析真实 ffprobe 输出");
    assert!(media.primary_video().is_some(), "真实媒体应解析出视频流");
    assert!(media.duration_seconds().unwrap_or(0.0) > 0.0);

    // 时长命令 stdout 解析。
    let output = std::process::Command::new(&ffprobe)
        .args(duration_args(&media_path))
        .output()
        .expect("运行 ffprobe 时长命令失败");
    let duration = parse_duration_seconds_stdout(&String::from_utf8_lossy(&output.stdout))
        .expect("真实 ffprobe 时长 stdout 应可解析");
    assert!(duration > 0.0);

    // 包 compact 流式解析（真实文件带 side_data 等尾巴）。
    let output = std::process::Command::new(&ffprobe)
        .args(packets_args(&media_path))
        .output()
        .expect("运行 ffprobe 包命令失败");
    let rows: Vec<_> = parse_packets_compact(Cursor::new(output.stdout)).collect();
    assert!(!rows.is_empty(), "真实媒体应解析出包");
    assert!(rows.iter().any(|p| p.stream_index == 0));
    assert!(rows.iter().all(|p| p.size > 0 || p.flags.contains('_')));
}
