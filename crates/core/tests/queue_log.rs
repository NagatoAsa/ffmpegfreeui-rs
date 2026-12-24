//! 有界任务日志缓冲集成测试：有界任务日志缓冲（节流 / 分类 / 版本 / 裁剪 / 快照模式 / 高亮）。
//!
//! 语义对照 3FUI `编码任务_v6` 与 `FFmpeg输出语法高亮器_v6`。

use std::time::Duration;

use ffmpegfreeui_rs_core::queue::diagnostics::{self, DiagnosticSession};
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

/// 高亮长度守卫按 UTF-16 代码单元计数（对应上游 `String.Length`），
/// 位置在错误整行判定之后、warning 整行判定之前。
#[test]
fn highlight_16k_boundary_utf16() {
    const LIMIT: usize = 16 * 1024;

    assert!(highlight_spans("").is_empty(), "空文本不应产生片段");

    // 恰好 16K 个 ASCII 单元仍高亮；多一个单元则整行不再生成片段。
    let prefix = "Input #0 ";
    let exact_ascii = format!("{prefix}{}", "a".repeat(LIMIT - prefix.len()));
    assert_eq!(exact_ascii.encode_utf16().count(), LIMIT);
    assert!(has_span(
        &highlight_spans(&exact_ascii),
        &exact_ascii,
        TokenKind::Input,
        "Input"
    ));
    let over_ascii = format!("{exact_ascii}a");
    assert_eq!(over_ascii.encode_utf16().count(), LIMIT + 1);
    assert!(
        highlight_spans(&over_ascii).is_empty(),
        "超过 16 KiB 的 ASCII 行不应再生成高亮片段"
    );

    // 超长 warning 行在守卫之后判定，故无片段；超长错误行仍整行错误色（错误判定在前）。
    let over_warning = format!("warning {}", "a".repeat(LIMIT));
    assert!(highlight_spans(&over_warning).is_empty());
    let over_error = format!("Error while decoding {}", "a".repeat(LIMIT));
    assert_eq!(
        highlight_spans(&over_error),
        vec![ColorSpan {
            start: 0,
            len: over_error.len(),
            kind: TokenKind::Error,
        }]
    );

    // BMP 字符按 1 个 UTF-16 单元计：16K 个 CJK 单元仍高亮，多一个则不高亮。
    let cjk_exact = format!("{prefix}{}", "中".repeat(LIMIT - prefix.len()));
    assert_eq!(cjk_exact.encode_utf16().count(), LIMIT);
    assert!(has_span(
        &highlight_spans(&cjk_exact),
        &cjk_exact,
        TokenKind::Input,
        "Input"
    ));
    let cjk_over = format!("{cjk_exact}中");
    assert_eq!(cjk_over.encode_utf16().count(), LIMIT + 1);
    assert!(highlight_spans(&cjk_over).is_empty());

    // 非 BMP（emoji）按 2 个 UTF-16 单元计：8192 个 emoji 为 16384 单元仍高亮。
    let emoji_prefix = "Input #0";
    assert_eq!(emoji_prefix.encode_utf16().count(), 8);
    let emoji_exact = format!("{emoji_prefix}{}", "😀".repeat((LIMIT - 8) / 2));
    assert_eq!(emoji_exact.encode_utf16().count(), LIMIT);
    assert!(has_span(
        &highlight_spans(&emoji_exact),
        &emoji_exact,
        TokenKind::Input,
        "Input"
    ));
    let emoji_over = format!("{emoji_exact}😀");
    assert_eq!(emoji_over.encode_utf16().count(), LIMIT + 2);
    assert!(highlight_spans(&emoji_over).is_empty());
}

/// 键名正则更新为 `^\s{2,}([A-Za-z0-9_.-][A-Za-z0-9_. -]*):`（无尾部 `\s*`）。
#[test]
fn highlight_key_name_regex_cases() {
    let line = "  key: value";
    assert!(has_span(
        &highlight_spans(line),
        line,
        TokenKind::Key,
        "key"
    ));

    // 冒号前空格属于键名捕获，不再被尾部 \s* 吃掉。
    let line = "  key : value";
    let spans = highlight_spans(line);
    assert!(
        has_span(&spans, line, TokenKind::Key, "key "),
        "冒号前空格应包含在键名捕获中：{spans:?}"
    );

    // 首字符允许 . 和 -，后续允许空格、点、下划线、连字符与字母数字。
    let line = "  .hidden: v";
    assert!(has_span(
        &highlight_spans(line),
        line,
        TokenKind::Key,
        ".hidden"
    ));
    let line = "  a b: v";
    assert!(has_span(
        &highlight_spans(line),
        line,
        TokenKind::Key,
        "a b"
    ));
    let line = "  a-b_c.d: v";
    assert!(has_span(
        &highlight_spans(line),
        line,
        TokenKind::Key,
        "a-b_c.d"
    ));

    // 不足两个前导空白、或首字符不在允许集合内 → 不产生键名片段。
    let line = " key: v";
    assert!(!has_span(
        &highlight_spans(line),
        line,
        TokenKind::Key,
        "key"
    ));
    let line = "-bad: v";
    assert!(
        highlight_spans(line)
            .iter()
            .all(|span| span.kind != TokenKind::Key)
    );
    let line = "  /bad: v";
    assert!(
        highlight_spans(line)
            .iter()
            .all(|span| span.kind != TokenKind::Key)
    );
}

/// 高亮片段始终按起始位置排序、互不重叠、位于字符边界且不越界；任意文本不 panic。
#[test]
fn highlight_spans_are_non_overlapping() {
    let lines = [
        "  Stream #0:0: Video: h264 (High), yuv420p, 1920x1080, 30 fps",
        "ffmpeg -hide_banner -i '输入 文件 😀.mkv' -c:v libx264 -crf 23 out.mp4",
        "  Duration: 00:02:00.00, start: 0.000000, bitrate: 1000 kb/s",
        "frame= 10 fps=25 time=00:00:01.00 speed=1x",
        "Input #0, mov,mp4, from '😀 中文.mkv':",
        "  key : value",
        "[ffmpegfreeui-rs] 执行：ffmpeg -y",
        "",
        "😀😀😀",
        "\u{0}😀\r\n\t -a --b=中文: 1x",
    ];
    for line in lines {
        let spans = highlight_spans(line);
        for pair in spans.windows(2) {
            assert!(
                pair[0].start <= pair[1].start,
                "片段未按起始位置排序：{pair:?}"
            );
            assert!(pair[0].end() <= pair[1].start, "片段重叠：{pair:?}");
        }
        for span in &spans {
            assert!(span.len > 0, "片段长度必须大于 0：{span:?}");
            let end = span.start + span.len;
            assert!(end <= line.len(), "片段越界：{span:?} / {line:?}");
            assert!(
                line.is_char_boundary(span.start),
                "片段起点不在字符边界：{span:?}"
            );
            assert!(line.is_char_boundary(end), "片段终点不在字符边界：{span:?}");
        }
    }

    // 密集片段（大量选项/数字）仍保持有序、不重叠，且覆盖长度不超过原文。
    let dense = (0..500)
        .map(|index| format!(" -opt{index} {index}"))
        .collect::<String>();
    let spans = highlight_spans(&dense);
    assert!(spans.len() >= 500, "密集行应生成大量片段：{}", spans.len());
    for pair in spans.windows(2) {
        assert!(pair[0].end() <= pair[1].start);
    }
    let covered: usize = spans.iter().map(|span| span.len).sum();
    assert!(covered <= dense.len());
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

/// 日志层 `is_error_output` 委托诊断分类器；系统前缀四类错误行整行判错。
#[test]
fn error_classifier_delegates_to_diagnostics_and_system_error_lines() {
    let lines = [
        "Invalid argument",
        "No space left on device",
        "Error while decoding",
        "Could not open file",
        "Error while frobnicating",
        "Input #0, mov,mp4, from 'Invalid argument.mp4':",
        "  title : Cannot find color",
        "[error] Invalid argument",
        "[error] novel text",
        "[warning] No space left on device",
        "warning: deprecated pixel format",
        "[info] Invalid argument",
        "[ffmpegfreeui-rs] 任务开始",
        "[ffmpegfreeui-rs] 阶段 编码 退出码 1",
        "[ffmpegfreeui-rs] 处理建议：x",
        "[ffmpegfreeui-rs] 关键日志：x",
        "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长",
        "everything is fine",
        "",
    ];
    for line in lines {
        assert_eq!(
            is_error_output(line),
            diagnostics::is_error_output(line),
            "日志层必须委托诊断分类器：{line:?}"
        );
    }

    for line in [
        "Invalid argument",
        "Error while decoding",
        "Could not open file",
        "Error while frobnicating",
        "[error] Invalid argument",
        "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长",
        "[ffmpegfreeui-rs] 处理建议：x",
        "[ffmpegfreeui-rs] 关键日志：x",
        "[ffmpegfreeui-rs] 阶段 编码 退出码 1",
    ] {
        assert!(is_error_output(line), "应判错：{line:?}");
    }
    for line in [
        "everything is fine",
        "Input #0, mov,mp4, from 'Invalid argument.mp4':",
        "Stream #0:0: Video: h264, yuv420p, Invalid argument",
        "  title : Cannot find color",
        "[error] novel text",
        "[warning] No space left on device",
        "warning: deprecated pixel format",
        "[info] Invalid argument",
        "[ffmpegfreeui-rs] 任务开始",
        "[ffmpegfreeui-rs] 阶段 编码 完成",
        "",
        "   ",
    ] {
        assert!(!is_error_output(line), "不应判错：{line:?}");
    }

    // 系统错误行整行 Error 着色，不单独改按系统前缀着色。
    for line in [
        "[ffmpegfreeui-rs] 阶段 编码 退出码 1",
        "[ffmpegfreeui-rs] 关键日志：Invalid argument",
        "[ffmpegfreeui-rs] 处理建议：建议",
        "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长",
    ] {
        assert_eq!(classify_line(line), LineKind::Error);
        assert_eq!(
            highlight_spans(line),
            vec![ColorSpan {
                start: 0,
                len: line.len(),
                kind: TokenKind::Error,
            }]
        );
    }
    assert_eq!(
        classify_line("[ffmpegfreeui-rs] 任务开始"),
        LineKind::System
    );
    assert!(has_span(
        &highlight_spans("[ffmpegfreeui-rs] 任务开始"),
        "[ffmpegfreeui-rs] 任务开始",
        TokenKind::System,
        "[ffmpegfreeui-rs]"
    ));
    assert_eq!(
        classify_line("  title : Cannot find color"),
        LineKind::Output
    );
}

/// 引擎进程输出走权威分类入口：保留诊断结论，不再被无状态分类器二次改写。
#[test]
fn append_process_uses_authoritative_diagnostic_decision() {
    let mut buffer = LogBuffer::with_throttle(100, Duration::ZERO);

    // 诊断给出“非错误”时即使文本本身命中句式也保持 Output。
    buffer.append_process("编码", "Invalid argument", false);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::Output);
    assert!(!entry.is_error);
    assert!(is_error_output("Invalid argument"), "无状态分类仍会判错");

    // 权威结论为错误时归为 Error。
    buffer.append_process("编码", "Invalid argument", true);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::Error);
    assert!(entry.is_error);

    // 系统前缀行：权威结论为 false 时保持 System，为 true 时为 Error。
    buffer.append_process("编码", "[ffmpegfreeui-rs] 处理建议：x", false);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::System);
    assert!(!entry.is_error);
    buffer.append_process("编码", "[ffmpegfreeui-rs] 处理建议：x", true);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::Error);
    assert!(entry.is_error);
    buffer.append_process("编码", "[ffmpegfreeui-rs] 任务开始", false);
    assert_eq!(buffer.latest().expect("日志").category, LogCategory::System);

    // 普通输出、进度行与空文本。
    buffer.append_process("编码", "普通输出", false);
    assert_eq!(buffer.latest().expect("日志").category, LogCategory::Output);
    buffer.append_process("编码", "frame= 1 fps=25 time=00:00:01.00 speed=1x", false);
    let progress = buffer.latest().expect("日志").clone();
    assert_eq!(progress.category, LogCategory::Progress);
    assert!(!progress.is_error);
    let len_before = buffer.len();
    buffer.append_process("编码", "", true);
    assert_eq!(buffer.len(), len_before, "空文本应被忽略");

    // 进度行被显式判为错误时归为 Error（进度判定不覆盖错误结论）。
    buffer.append_process("编码", "frame= 2 fps=25 time=00:00:02.00 speed=1x", true);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::Error);
    assert!(entry.is_error);

    // 有状态延迟确认：Link 行单独看不是错误，但会话确认后必须按错误写入。
    let mut session = DiagnosticSession::new();
    assert!(session.accept(
        "Impossible to convert between the formats supported by the filter 'a' and the filter 'b'"
    ));
    let link = "Link 'Parsed_scale_cuda_0' 1920x1080";
    assert!(!diagnostics::is_error_output(link));
    let link_is_error = session.accept(link);
    assert!(link_is_error, "延迟合并后的 Link 行应为错误");
    buffer.append_process("编码", link, link_is_error);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::Error);
    assert!(entry.is_error);
}

/// 旧入口：`append` 仍自动分类；`append_system` 的显式类别不得被误升级。
#[test]
fn legacy_append_auto_classifies_but_append_system_stays_explicit() {
    let mut buffer = LogBuffer::with_throttle(100, Duration::ZERO);
    buffer.append_system("编码", "[ffmpegfreeui-rs] 处理建议：x");
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::System);
    assert!(!entry.is_error);

    buffer.append("编码", "[ffmpegfreeui-rs] 处理建议：x", false);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::Error);
    assert!(entry.is_error);

    buffer.append("编码", "Invalid argument", false);
    let entry = buffer.latest().expect("日志").clone();
    assert_eq!(entry.category, LogCategory::Error);
    assert!(entry.is_error);
}

/// 仅错误模式随新分类：包含原始错误行与系统三条错误行，不含元数据/警告/进度/系统普通行。
#[test]
fn errors_only_and_system_error_lines_follow_new_classifier() {
    let mut buffer = LogBuffer::with_throttle(100, Duration::ZERO);
    buffer.append_process(
        "编码",
        "Input #0, mov,mp4, from 'Invalid argument.mp4':",
        false,
    );
    buffer.append_process("编码", "Error while decoding", true);
    buffer.append_process("编码", "[warning] Invalid argument", false);
    buffer.append_process("编码", "[ffmpegfreeui-rs] 任务开始", false);
    buffer.append_process("编码", "[ffmpegfreeui-rs] 阶段 编码 退出码 1", true);
    buffer.append_process("编码", "[ffmpegfreeui-rs] 关键日志：Invalid argument", true);
    buffer.append_process("编码", "[ffmpegfreeui-rs] 处理建议：建议", true);
    buffer.append_process("编码", "frame= 1 fps=25 time=00:00:01.00 speed=1x", false);
    buffer.append_process("编码", "普通输出", false);

    let errors = buffer.snapshot(LogMode::ErrorsOnly);
    let texts: Vec<&str> = errors
        .entries
        .iter()
        .map(|entry| entry.text.as_str())
        .collect();
    assert_eq!(
        texts,
        vec![
            "Error while decoding",
            "[ffmpegfreeui-rs] 阶段 编码 退出码 1",
            "[ffmpegfreeui-rs] 关键日志：Invalid argument",
            "[ffmpegfreeui-rs] 处理建议：建议",
        ]
    );
    assert!(
        errors
            .entries
            .iter()
            .all(|entry| entry.is_error && entry.category == LogCategory::Error)
    );
    assert!(
        !buffer
            .text_for(LogMode::ErrorsOnly)
            .contains("Invalid argument.mp4")
    );
    assert!(
        !buffer
            .text_for(LogMode::ErrorsOnly)
            .contains("[warning] Invalid argument")
    );
}

/// 权威入口保留进度节流、错误不节流与单行截断上限。
#[test]
fn append_process_preserves_throttle_and_truncation() {
    let mut buffer = LogBuffer::with_throttle(100, Duration::from_millis(50));
    buffer.append_process("编码", "frame= 1 fps=25 time=00:00:01.00 speed=1x", false);
    buffer.append_process("编码", "frame= 2 fps=25 time=00:00:02.00 speed=1x", false);
    assert_eq!(
        buffer.snapshot(LogMode::Progress).entries.len(),
        1,
        "进度行仍受节流"
    );
    buffer.append_process("编码", "Error while decoding", true);
    assert_eq!(
        buffer.snapshot(LogMode::ErrorsOnly).entries.len(),
        1,
        "错误行不受进度节流"
    );

    let long = format!("Error while decoding {}", "中".repeat(16 * 1024 + 10));
    buffer.append_process("编码", &long, true);
    let latest = buffer.latest().expect("日志").clone();
    assert_eq!(latest.text.chars().count(), 16 * 1024);
    assert!(latest.text.ends_with('…'));
    assert_eq!(latest.category, LogCategory::Error);
    assert!(latest.is_error);
}
