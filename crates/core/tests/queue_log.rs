//! 有界任务日志缓冲集成测试：有界任务日志缓冲（节流 / 分类 / 版本 / 裁剪 / 快照模式 / 高亮）。
//!
//! 语义对照 3FUI `编码任务_v6` 与 `FFmpeg输出语法高亮器_v6`。

use std::time::Duration;

use ffmpegfreeui_rs_core::queue::log::{
    ColorSpan, LineKind, LogBuffer, LogCategory, LogMode, TokenKind, classify_line,
    highlight_spans, is_error_output, is_warning_output,
};

/// 判断某片段是否等于给定文本（辅助断言）。
fn has_span(spans: &[ColorSpan], line: &str, kind: TokenKind, needle: &str) -> bool {
    spans
        .iter()
        .any(|span| span.kind == kind && line.get(span.start..span.end()) == Some(needle))
}

#[test]
fn progress_logs_throttled_but_errors_not() {
    let mut buffer = LogBuffer::with_throttle(500, Duration::from_millis(30));
    let stage = "编码";
    let stats =
        "frame=    1 fps=25 q=23.0 size=100kB time=00:00:01.00 bitrate=100.0kbits/s speed=1x";

    // 第一条进度日志不会被节流。
    buffer.append(stage, stats, false);
    assert_eq!(buffer.len(), 1);
    assert_eq!(
        buffer.latest().expect("有日志").category,
        LogCategory::Progress
    );

    // 节流窗口内的第二条进度日志被丢弃（版本号不增加）。
    buffer.append(
        stage,
        "frame=    2 fps=25 q=23.0 size=200kB time=00:00:02.00 bitrate=100.0kbits/s speed=1x",
        false,
    );
    assert_eq!(
        buffer.len(),
        1,
        "1s 内（此处缩短为 30ms）的进度日志应被节流"
    );
    assert_eq!(buffer.version, 1);

    // 错误日志永不节流，且即使形似进度也归为错误类别。
    buffer.append(
        stage,
        "Error while decoding stream #0:0: Invalid data found when processing input",
        false,
    );
    assert_eq!(buffer.len(), 2);
    let error = buffer.latest().expect("有日志").clone();
    assert!(error.is_error);
    assert_eq!(error.category, LogCategory::Error);

    // 普通输出不受进度节流影响。
    buffer.append(stage, "Output #0, mp4, to 'out.mp4':", false);
    assert_eq!(buffer.len(), 3);

    // 节流窗口过去后，进度日志恢复记录。
    std::thread::sleep(Duration::from_millis(40));
    buffer.append(
        stage,
        "frame=    3 fps=25 q=23.0 size=300kB time=00:00:03.00 bitrate=100.0kbits/s speed=1x",
        false,
    );
    assert_eq!(buffer.len(), 4);
}

#[test]
fn truncation_keeps_nonprogress_entries() {
    // 软上限：超限只删除最旧的进度条目，非进度条目永不删除。
    let mut buffer = LogBuffer::with_throttle(3, Duration::ZERO);
    assert_eq!(buffer.limit(), 3);

    for _ in 0..5 {
        buffer.append("编码", "[ffmpegfreeui-rs] 系统消息", false);
    }
    assert_eq!(buffer.len(), 5, "只有非进度条目时允许超过软上限");
    assert_eq!(buffer.progress_count(), 0);
    assert_eq!(buffer.structure_version, 0, "未发生裁剪时结构版本不变");

    let structure_before = buffer.structure_version;
    for index in 0..4 {
        buffer.append(
            "编码",
            format!("frame= {index} fps=25 time=00:00:0{index}.00 speed=1x"),
            false,
        );
    }
    // 9 条中上限 3：删除 4 条进度，剩 5 条系统消息（全部非进度，全部保留）。
    assert_eq!(buffer.len(), 5);
    assert_eq!(buffer.progress_count(), 0);
    assert!(
        buffer
            .entries
            .iter()
            .all(|entry| entry.category == LogCategory::System)
    );
    assert!(buffer.structure_version > structure_before);
    assert_eq!(
        buffer.entries.front().expect("有日志").text,
        "[ffmpegfreeui-rs] 系统消息"
    );

    // 纯进度条目超限：删除最旧的进度，保留最新的。
    let mut buffer = LogBuffer::with_throttle(3, Duration::ZERO);
    for index in 0..5 {
        buffer.append(
            "编码",
            format!("frame= {index} fps=25 time=00:00:0{index}.00 speed=1x"),
            false,
        );
    }
    assert_eq!(buffer.len(), 3);
    assert_eq!(buffer.progress_count(), 3);
    assert!(
        buffer
            .entries
            .back()
            .expect("有日志")
            .text
            .contains("frame= 4")
    );
    assert_eq!(buffer.structure_version, 2, "两次裁剪 → 结构版本 +2");
}

#[test]
fn versions_increase_on_append_and_structure() {
    let mut buffer = LogBuffer::default();
    assert_eq!(buffer.version, 0);
    assert_eq!(buffer.structure_version, 0);

    buffer.append("编码", "普通输出一行", false);
    assert_eq!(buffer.version, 1);
    assert_eq!(buffer.structure_version, 0);
    let first = buffer.latest().expect("有日志").clone();
    assert_eq!(first.seq, 1);
    assert_eq!(first.category, LogCategory::Output);
    assert_eq!(first.time_text().len(), 8, "时间文本应为 HH:MM:SS");
    assert_eq!(first.time_text().as_bytes()[2], b':');

    buffer.append_system("编码", "[ffmpegfreeui-rs] 任务开始");
    assert_eq!(buffer.version, 2);
    assert_eq!(buffer.structure_version, 0);
    let second = buffer.latest().expect("有日志").clone();
    assert_eq!(second.seq, 2);
    assert_eq!(second.category, LogCategory::System);

    // 空文本被忽略（不增加版本/序号）。
    buffer.append("编码", "", false);
    assert_eq!(buffer.version, 2);
    assert_eq!(buffer.len(), 2);

    // 清空：数据版本 +1、结构版本 +1，序号保持单调。
    buffer.clear();
    assert!(buffer.is_empty());
    assert_eq!(buffer.version, 3);
    assert_eq!(buffer.structure_version, 1);
    buffer.append("编码", "清空后的新日志", false);
    assert_eq!(buffer.latest().expect("有日志").seq, 3);
}

#[test]
fn snapshot_modes_filter_correctly() {
    let mut buffer = LogBuffer::with_throttle(100, Duration::ZERO);
    buffer.append_system("编码", "[ffmpegfreeui-rs] 任务开始");
    buffer.append("编码", "Output #0, mp4, to 'out.mp4':", false);
    buffer.append(
        "编码",
        "frame= 10 fps=25 q=23.0 size=1kB time=00:00:01.00 bitrate=100.0kbits/s speed=1x",
        false,
    );
    buffer.append("二次编码 1/2", "Error: not supported", false);
    buffer.append(
        "二次编码 1/2",
        "frame= 20 fps=25 q=23.0 size=2kB time=00:00:02.00 bitrate=100.0kbits/s speed=1x",
        false,
    );
    buffer.append_system("二次编码 1/2", "[ffmpegfreeui-rs] 开始阶段：二次编码 1/2");
    assert_eq!(buffer.len(), 6);

    assert_eq!(buffer.snapshot(LogMode::All).entries.len(), 6);
    assert_eq!(buffer.snapshot(LogMode::NonProgress).entries.len(), 4);
    assert_eq!(buffer.snapshot(LogMode::ErrorsOnly).entries.len(), 1);

    // 当前阶段：最近一次追加所属阶段 = 二次编码 1/2。
    let current = buffer.snapshot(LogMode::CurrentStage);
    assert_eq!(current.entries.len(), 3);
    assert!(
        current
            .entries
            .iter()
            .all(|entry| entry.stage == "二次编码 1/2")
    );

    // 显式指定阶段：All 模式忽略阶段参数（与 3FUI 筛选逻辑一致）。
    assert_eq!(
        buffer
            .snapshot_for_stage(LogMode::All, Some("编码"))
            .entries
            .len(),
        6
    );
    assert_eq!(
        buffer
            .snapshot_for_stage(LogMode::CurrentStage, Some("编码"))
            .entries
            .len(),
        3
    );
    assert_eq!(
        buffer
            .snapshot_for_stage(LogMode::CurrentStage, Some("不存在的阶段"))
            .entries
            .len(),
        0
    );

    // 快照携带版本信息；文本拼接按模式过滤。
    let snapshot = buffer.snapshot(LogMode::All);
    assert_eq!(snapshot.version, buffer.version);
    assert_eq!(snapshot.structure_version, buffer.structure_version);
    assert!(
        buffer
            .text_for(LogMode::ErrorsOnly)
            .contains("not supported")
    );
    assert!(!buffer.text_for(LogMode::NonProgress).contains("frame="));
    assert!(
        buffer
            .text_for(LogMode::NonProgress)
            .contains("[ffmpegfreeui-rs] 任务开始")
    );

    // 队列页底部日志行取最近一条非进度日志。
    assert_eq!(
        buffer.latest_non_progress().expect("有非进度日志").text,
        "[ffmpegfreeui-rs] 开始阶段：二次编码 1/2"
    );

    // LogMode 的 3FUI 数值映射。
    assert_eq!(LogMode::All.as_i32(), 0);
    assert_eq!(LogMode::NonProgress.as_i32(), 1);
    assert_eq!(LogMode::ErrorsOnly.as_i32(), 2);
    assert_eq!(LogMode::CurrentStage.as_i32(), 3);
    assert_eq!(LogMode::from_i32(2), LogMode::ErrorsOnly);
    assert_eq!(LogMode::from_i32(99), LogMode::All);
}

#[test]
fn classification_and_highlight_spans() {
    // 错误关键字 / 告警关键字。
    assert!(is_error_output("Could not open file"));
    assert!(is_error_output("Nothing was written into output file"));
    assert!(!is_error_output("everything is fine"));
    assert!(is_warning_output("Warning: deprecated pixel format"));
    assert!(!is_warning_output("normal output line"));

    // 行级分类。
    assert_eq!(classify_line(""), LineKind::Empty);
    assert_eq!(classify_line("   "), LineKind::Empty);
    assert_eq!(classify_line("Conversion failed!"), LineKind::Error);
    assert_eq!(
        classify_line("warning: deprecated pixel format used"),
        LineKind::Warning
    );
    assert_eq!(
        classify_line("[ffmpegfreeui-rs] 任务开始"),
        LineKind::System
    );
    assert_eq!(
        classify_line("frame= 10 fps=25 time=00:00:01.00 bitrate=100.0kbits/s speed=1x"),
        LineKind::Progress
    );
    assert_eq!(
        classify_line("Output #0, mp4, to 'out.mp4':"),
        LineKind::Output
    );

    // 错误行整行红色片段。
    let line = "Conversion failed!";
    assert_eq!(
        highlight_spans(line),
        vec![ColorSpan {
            start: 0,
            len: line.len(),
            kind: TokenKind::Error,
        }]
    );
    // 告警行整行黄色片段。
    let line = "deprecated pixel format used";
    assert_eq!(
        highlight_spans(line),
        vec![ColorSpan {
            start: 0,
            len: line.len(),
            kind: TokenKind::Warning,
        }]
    );

    // 流信息行：流编号 + 流类型 + 像素格式 + 分辨率。
    let line = "  Stream #0:0: Video: h264 (High), yuv420p, 1920x1080, 30 fps";
    let spans = highlight_spans(line);
    assert!(has_span(
        &spans,
        line,
        TokenKind::StreamNumber,
        "Stream #0:0"
    ));
    assert!(has_span(&spans, line, TokenKind::StreamType, "Video:"));
    assert!(has_span(&spans, line, TokenKind::Format, "h264"));
    assert!(has_span(&spans, line, TokenKind::Format, "yuv420p"));
    assert!(has_span(&spans, line, TokenKind::Value, "1920x1080"));
    assert_non_overlapping(&spans);

    // 命令行：选项 + 引号路径。
    let line = "ffmpeg -hide_banner -y -i 'input 文件.mp4'";
    let spans = highlight_spans(line);
    assert!(has_span(&spans, line, TokenKind::Option, "-hide_banner"));
    assert!(has_span(&spans, line, TokenKind::Option, "-y"));
    assert!(has_span(&spans, line, TokenKind::Option, "-i"));
    assert!(has_span(&spans, line, TokenKind::Path, "'input 文件.mp4'"));
    assert_non_overlapping(&spans);

    // Input 标题 + 引号路径。
    let line = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'input.mp4':";
    let spans = highlight_spans(line);
    assert!(has_span(&spans, line, TokenKind::Input, "Input"));
    assert!(has_span(&spans, line, TokenKind::Path, "'input.mp4'"));
    assert_non_overlapping(&spans);

    // Duration 行：键名 + 时间数值。
    let line = "  Duration: 00:02:00.00, start: 0.000000, bitrate: 1000 kb/s";
    let spans = highlight_spans(line);
    assert!(
        spans.iter().any(|span| span.kind == TokenKind::Key
            && line
                .get(span.start..span.end())
                .is_some_and(|value| value.starts_with("Duration"))),
        "Duration 键名应有 Key 片段：{spans:?}"
    );
    assert!(has_span(&spans, line, TokenKind::Value, "00:02:00.00"));
    assert!(has_span(&spans, line, TokenKind::Key, "start:"));
    assert_non_overlapping(&spans);

    // 进度行：进度键值对。
    let line = "frame= 10 fps=25 time=00:00:01.00 speed=1x";
    let spans = highlight_spans(line);
    assert!(has_span(
        &spans,
        line,
        TokenKind::Progress,
        "time=00:00:01.00"
    ));
    assert!(has_span(&spans, line, TokenKind::Progress, "speed=1x"));
    assert_non_overlapping(&spans);

    // `[ffmpegfreeui-rs]` 系统消息片段。
    let line = "[ffmpegfreeui-rs] 执行：ffmpeg -hide_banner -y";
    let spans = highlight_spans(line);
    assert!(has_span(
        &spans,
        line,
        TokenKind::System,
        "[ffmpegfreeui-rs]"
    ));
    assert!(has_span(&spans, line, TokenKind::Option, "-hide_banner"));
    assert_non_overlapping(&spans);
}

/// 片段必须有序且互不重叠（UI 着色依赖该不变式）。
fn assert_non_overlapping(spans: &[ColorSpan]) {
    for pair in spans.windows(2) {
        assert!(pair[0].end() <= pair[1].start, "片段重叠或未排序：{pair:?}");
    }
    for span in spans {
        assert!(span.len > 0, "片段长度必须大于 0：{span:?}");
    }
}
