//! 进度解析集成测试：ffmpeg 进度解析与展示公式。
//!
//! fixture 均为真实 ffmpeg 输出片段（本机 ffmpeg 8.1.3 stderr / `-progress` 管道）。
//! 语义对照 3FUI `编码进度_v6`。

use ffmpegfreeui_rs_core::preset::EditMethod;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::queue::progress::{
    ClipInfo, ClipMethod, MediaDurationHint, ProgressParser, calculate_effective_total,
    calculate_eta_text, extract_duration_seconds, format_bitrate, format_compact_time,
    format_efficiency, format_estimate_size, format_size, is_progress_line, parse_time_seconds,
};

/// 老式 stderr stats 行（真实形状：`\r` 结尾、多空格、行尾空白）。
const LEGACY_STATS_LINE: &str = "frame=  100 fps= 25 q=23.0 size=    1024kB time=00:00:30.00 bitrate= 279.6kbits/s speed=2.5x    ";

/// ffmpeg 输入信息里的 Duration 行。
const DURATION_LINE: &str = "  Duration: 00:02:00.00, start: 0.000000, bitrate: 1000 kb/s";

/// 计算剪辑总时长的辅助函数。
fn clip_total(
    method: ClipMethod,
    start: &str,
    end: &str,
    media: Option<f64>,
    progress: f64,
) -> f64 {
    calculate_effective_total(Some(&ClipInfo::new(method, start, end)), media, progress)
}

#[test]
fn parses_legacy_stats_line() {
    let mut parser = ProgressParser::new();
    parser.set_media_duration_hint(MediaDurationHint::Seconds(120.0));

    assert!(parser.parse_line(LEGACY_STATS_LINE));
    let progress = parser.progress();
    assert_eq!(progress.total_seconds, 120.0);
    assert_eq!(progress.current_seconds, 30.0);
    assert_eq!(progress.percent, 0.25);
    assert_eq!(progress.percent_text, "25.0%");
    assert_eq!(progress.size_kb, 1024);
    assert_eq!(progress.size_text, "1 MB");
    // 1024 KB / 0.25 = 4096 KB = 4 MB
    assert_eq!(progress.estimate_text, "4 MB");
    assert_eq!(progress.size_display(), "1 MB - 4 MB");
    assert_eq!(progress.quality, "23");
    assert_eq!(progress.bitrate, 279.6);
    assert_eq!(progress.bitrate_text, "280 kbps");
    // (120 - 30) / 2.5 = 36 秒
    assert_eq!(progress.eta_text, "36s");
    assert_eq!(progress.speed, 2.5);
    assert_eq!(progress.speed_text, "250%");
    assert!(!progress.finished);

    // ffmpeg 进度行以 `\r` 结尾：解析器必须与 `\n` 一致地处理。
    let mut parser = ProgressParser::new();
    parser.set_media_duration_hint(MediaDurationHint::Seconds(120.0));
    assert!(parser.parse_line(
        "frame=  150 fps= 25 q=-1.0 size=  2048kB time=00:01:00.00 bitrate= 279.6kbits/s speed=2x\r"
    ));
    assert_eq!(parser.progress().current_seconds, 60.0);
    assert_eq!(parser.progress().percent, 0.5);
    assert_eq!(parser.progress().percent_text, "50.0%");
    assert_eq!(parser.progress().eta_text, "30s");
}

#[test]
fn duration_line_is_fallback_total_and_not_progress_line() {
    assert_eq!(extract_duration_seconds(DURATION_LINE), Some(120.0));
    assert!(!is_progress_line(DURATION_LINE));

    let mut parser = ProgressParser::new();
    assert!(parser.parse_line(DURATION_LINE));
    assert_eq!(parser.progress().total_seconds, 120.0);
    assert_eq!(parser.progress().percent, 0.0);
    assert!(parser.progress().percent_text.is_empty());

    // Duration: 行里若同时带 `bitrate: xxx kb/s` 也不会误当进度（正则要求 `bitrate=`）。
    assert_eq!(parser.progress().bitrate_text, "");
}

#[test]
fn parses_progress_pipe_lines() {
    let mut parser = ProgressParser::new();
    parser.set_effective_total(100.0);

    // out_time_us 是微秒。
    assert!(parser.parse_line("out_time_us=25000000"));
    assert_eq!(parser.progress().current_seconds, 25.0);
    assert_eq!(parser.progress().percent, 0.25);
    assert_eq!(parser.progress().percent_text, "25.0%");

    // total_size 是字节，进度对象存 KB。
    assert!(parser.parse_line("total_size=512000"));
    assert_eq!(parser.progress().size_kb, 500);
    assert_eq!(parser.progress().size_text, "500 KB");
    assert_eq!(parser.progress().estimate_text, "2 MB");

    assert!(parser.parse_line("bitrate=1500.0kbits/s"));
    assert_eq!(parser.progress().bitrate, 1500.0);
    assert_eq!(parser.progress().bitrate_text, "1500 kbps");

    assert!(parser.parse_line("speed=2x"));
    assert_eq!(parser.progress().speed, 2.0);
    assert_eq!(parser.progress().speed_text, "200%");
    assert_eq!(parser.progress().eta_text, "37s"); // (100 - 25) / 2 = 37.5 → 向下取整

    assert!(parser.parse_line("progress=continue"));
    assert!(!parser.progress().finished);
    assert!(parser.parse_line("progress=end"));
    assert!(parser.progress().finished);

    // out_time 支持时钟文本；out_time_ms 与 out_time_us 一样是微秒（3FUI 历史兼容）。
    assert!(parser.parse_line("out_time=00:00:50.000000"));
    assert_eq!(parser.progress().current_seconds, 50.0);
    assert!(parser.parse_line("out_time_ms=75000000"));
    assert_eq!(parser.progress().current_seconds, 75.0);
    assert_eq!(parser.progress().percent, 0.75);

    // 非进度输出行不识别（`stream_0_0_q=` 会被 `q=` 规则识别为质量字段，但本身不是进度行）。
    assert!(!parser.parse_line("Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'input.mp4':"));
}

#[test]
fn percent_clamped_and_eta_bounded() {
    // 当前时间超过总时长 → 百分比 clamp 到 1，且不再显示预估大小。
    let mut parser = ProgressParser::new();
    parser.set_effective_total(10.0);
    assert!(parser.parse_line("size=100kB time=00:00:20.00 bitrate=100kbits/s speed=1x"));
    assert_eq!(parser.progress().percent, 1.0);
    assert_eq!(parser.progress().percent_text, "100.0%");
    assert!(parser.progress().estimate_text.is_empty());

    // 速度过低（< 0.01）不显示 ETA；恢复可用速度后 ETA 重新出现。
    let mut parser = ProgressParser::new();
    parser.set_effective_total(3600.0);
    assert!(parser.parse_line("time=00:00:10.00"));
    assert!(parser.parse_line("speed=0.0001x"));
    assert!(parser.progress().eta_text.is_empty());
    assert!(parser.parse_line("speed=1x"));
    assert_eq!(parser.progress().eta_text, "59m50s");

    // ETA 公式对异常值必须有界：NaN/Inf/负/零速度都应返回空文本。
    assert!(calculate_eta_text(100.0, 10.0, f64::NAN).is_empty());
    assert!(calculate_eta_text(100.0, 10.0, f64::INFINITY).is_empty());
    assert!(calculate_eta_text(100.0, 10.0, -1.0).is_empty());
    assert!(calculate_eta_text(100.0, 10.0, 0.0).is_empty());
    assert!(calculate_eta_text(0.0, 10.0, 1.0).is_empty());
    assert_eq!(calculate_eta_text(100.0, 10.0, 1.0), "1m30s");
    assert_eq!(calculate_eta_text(100.0, 100.0, 2.0), "0s");
}

#[test]
fn clip_total_duration_modes() {
    // 未知剪辑方法：不调整。
    assert_eq!(
        clip_total(ClipMethod::Unknown, "10", "70", Some(100.0), 0.0),
        100.0
    );

    // 掐头去尾。
    assert_eq!(
        clip_total(ClipMethod::CutBothEnds, "10", "70", Some(100.0), 0.0),
        60.0
    );
    assert_eq!(
        clip_total(ClipMethod::CutBothEnds, "10", "", Some(100.0), 0.0),
        90.0
    );
    // 出点超过总时长时 clamp 到总时长。
    assert_eq!(
        clip_total(ClipMethod::CutBothEnds, "10", "200", Some(100.0), 0.0),
        90.0
    );

    // 剔除中间。
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "10", "70", Some(100.0), 0.0),
        40.0
    );
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "10", "", Some(100.0), 0.0),
        10.0
    );
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "", "70", Some(100.0), 0.0),
        30.0
    );

    // 其它剪辑方法（粗剪/精剪/Trim 滤镜）：按输出侧公式。
    assert_eq!(
        clip_total(ClipMethod::Other, "10", "70", Some(100.0), 0.0),
        60.0
    );
    assert_eq!(
        clip_total(ClipMethod::Other, "", "70", Some(100.0), 0.0),
        70.0
    );
    assert_eq!(
        clip_total(ClipMethod::Other, "10", "", Some(100.0), 0.0),
        90.0
    );
    assert_eq!(
        clip_total(ClipMethod::Other, "", "", Some(100.0), 0.0),
        100.0
    );

    // 支持 H:MM:SS 文本。
    assert_eq!(
        clip_total(
            ClipMethod::CutBothEnds,
            "0:00:10",
            "0:01:10",
            Some(120.0),
            0.0
        ),
        60.0
    );

    // 媒体总时长未知时用进度对象已有总时长兜底。
    assert_eq!(
        clip_total(ClipMethod::CutBothEnds, "10", "40", None, 50.0),
        30.0
    );
    assert_eq!(
        clip_total(ClipMethod::CutBothEnds, "10", "40", None, 0.0),
        0.0
    );

    // 无剪辑信息 / 未剪辑。
    assert_eq!(calculate_effective_total(None, Some(100.0), 0.0), 100.0);
    assert_eq!(calculate_effective_total(None, None, 25.0), 25.0);
    assert_eq!(calculate_effective_total(None, None, 0.0), 0.0);

    // 由 3FUI 兼容预设构造 ClipInfo（引擎路径）。
    let mut preset = PresetV6::default();
    assert_eq!(ClipInfo::from_preset(&preset).method, ClipMethod::Unknown);
    preset.clip_method = EditMethod::CutBothEnds;
    preset.clip_start = "00:00:10".to_owned();
    preset.clip_end = "00:01:10".to_owned();
    let info = ClipInfo::from_preset(&preset);
    assert_eq!(info.method, ClipMethod::CutBothEnds);
    assert_eq!(
        calculate_effective_total(Some(&info), Some(120.0), 0.0),
        60.0
    );
}

#[test]
fn progress_total_remove_middle_formula() {
    // 剔除中间双端：removed = max(0, min(出点, 总时长) - 入点)，total = 总时长 - removed。
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "10", "200", Some(100.0), 0.0),
        10.0
    );
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "150", "200", Some(100.0), 0.0),
        100.0
    );
    // 仅入点：min(总时长, max(0, 入点))。
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "150", "", Some(100.0), 0.0),
        100.0
    );
    // 仅出点：max(0, 总时长 - max(0, 出点))。
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "", "200", Some(100.0), 0.0),
        0.0
    );

    // 其它方法：出点先封顶到总时长，再 max(0, 出点 - 入点)。
    assert_eq!(
        clip_total(ClipMethod::Other, "10", "200", Some(100.0), 0.0),
        90.0
    );
    assert_eq!(
        clip_total(ClipMethod::Other, "", "200", Some(100.0), 0.0),
        100.0
    );
    assert_eq!(
        clip_total(ClipMethod::Other, "150", "200", Some(100.0), 0.0),
        0.0
    );

    // 新时间语义纳入总时长计算：1:30=90 秒、2:00=120 秒。
    assert_eq!(
        clip_total(ClipMethod::CutBothEnds, "1:30", "2:00", Some(100.0), 0.0),
        10.0
    );
    assert_eq!(
        clip_total(ClipMethod::RemoveMiddle, "1:30", "2:00", Some(100.0), 0.0),
        90.0
    );
    assert_eq!(
        clip_total(ClipMethod::Other, "1:30", "2:00", Some(100.0), 0.0),
        10.0
    );
}

#[test]
fn progress_time_parsing_follows_shared_ffmpeg_semantics() {
    assert_eq!(parse_time_seconds("10"), Some(10.0));
    assert_eq!(parse_time_seconds("1:30"), Some(90.0));
    assert_eq!(parse_time_seconds("90:00"), Some(5400.0));
    assert_eq!(parse_time_seconds("90:00:00"), Some(324_000.0));
    assert_eq!(parse_time_seconds("1:60:00"), None);
    assert_eq!(parse_time_seconds("1:60"), None);
    assert_eq!(parse_time_seconds("-1"), None);
    assert_eq!(parse_time_seconds("NaN"), None);
    assert_eq!(parse_time_seconds(""), None);
    assert_eq!(parse_time_seconds("   "), None);
}

#[test]
fn size_estimate_only_between_0_and_1() {
    let mut parser = ProgressParser::new();
    parser.set_effective_total(100.0);

    // 只有 size、没有 time：百分比为 0 → 显示当前大小但无预估。
    assert!(parser.parse_line("size=512kB"));
    assert_eq!(parser.progress().size_kb, 512);
    assert_eq!(parser.progress().size_text, "512 KB");
    assert!(parser.progress().estimate_text.is_empty());
    assert_eq!(parser.progress().size_display(), "512 KB");

    // 百分比 50% → 512 / 0.5 = 1024 KB = 1 MB。
    assert!(parser.parse_line("time=00:00:50.00"));
    assert_eq!(parser.progress().estimate_text, "1 MB");
    assert_eq!(parser.progress().size_display(), "512 KB - 1 MB");

    // 百分比到达 100% → 预估消失。
    assert!(parser.parse_line("time=00:01:40.00"));
    assert_eq!(parser.progress().estimate_text, "");
    assert_eq!(parser.progress().size_display(), "512 KB");
}

#[test]
fn display_format_helpers_match_3fui() {
    // 时间：d/h/m/s 逐级省略前导零段。
    assert_eq!(format_compact_time(0.0), "0s");
    assert_eq!(format_compact_time(61.0), "1m1s");
    assert_eq!(format_compact_time(3661.0), "1h1m1s");
    assert_eq!(format_compact_time(90061.0), "1d1h1m1s");
    assert_eq!(format_compact_time(f64::NAN), "");
    assert_eq!(format_compact_time(-1.0), "");

    // 大小：当前大小 GB F2 / MB F0；预估大小 GB F1。
    assert_eq!(format_size(512), "512 KB");
    assert_eq!(format_size(1024), "1 MB");
    assert_eq!(format_size(1536 * 1024), "1.50 GB");
    assert_eq!(format_estimate_size(1536 * 1024), "1.5 GB");

    // 效率：低于 100x 用百分比。
    assert_eq!(format_efficiency(2.5), "250%");
    assert_eq!(format_efficiency(150.0), "150x");
    assert_eq!(format_efficiency(f64::NAN), "");

    // 比特率：≥10000 kbps 用 Mbps。
    assert_eq!(format_bitrate(1500.0), "1500 kbps");
    assert_eq!(format_bitrate(12500.0), "12.50 Mbps");

    // 时间文本解析：纯数字按秒；支持 H:MM:SS；无效返回 None。
    assert_eq!(parse_time_seconds("90.5"), Some(90.5));
    assert_eq!(parse_time_seconds("1:02:03"), Some(3723.0));
    assert_eq!(parse_time_seconds("0:00:00.500"), Some(0.5));
    assert_eq!(parse_time_seconds("-1"), None);
    assert_eq!(parse_time_seconds("abc"), None);
    assert_eq!(parse_time_seconds(""), None);

    // is_progress_line：stats 行 / 键值行是进度；输入信息与 Duration 行不是。
    assert!(is_progress_line(LEGACY_STATS_LINE));
    assert!(is_progress_line("out_time_us=12345"));
    assert!(is_progress_line("frame=1"));
    assert!(!is_progress_line(
        "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'input.mp4':"
    ));
    assert!(!is_progress_line(DURATION_LINE));
    assert!(!is_progress_line("   "));
}
